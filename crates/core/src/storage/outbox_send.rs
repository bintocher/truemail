//! Очередь отправки письма: приём письма в очередь, окно отмены, захват
//! операции работником, отмена, неопределённый итог и возврат отменённого
//! письма в композер (specs/undo-send.md).
//!
//! Тело и вложения лежат в хранилище больших объектов, а в данных операции
//! остаются только ссылки: очередь перечитывается на каждом проходе работника,
//! и письмо предельного размера давало бы порядка 35 МБ строки (S-006).

use super::Db;
use crate::Result;
use crate::backend::{OutgoingAttachment, OutgoingMessage};
use crate::model::*;
use crate::storage::repo::{
    OutboxOperation, TakeawayActor, TakeawayMessage, TakeawayOutcome, TakeawayTarget,
    infer_missing_folder_role, queue_takeaway_operation, resolve_role_folder,
};

#[derive(sqlx::FromRow)]
struct DraftSource {
    account_id: i64,
    folder_id: i64,
    uid: i64,
    remote_path: String,
    remote_id: Option<String>,
    raw_blob_ref: Option<String>,
}

/// Как долго операция отправки считается захваченной работником. То же число,
/// что и у остальных видов операций; в автоматический захват операция отправки
/// в состоянии передачи всё равно не попадает (S-026).
const SEND_LEASE: &str = "+2 minutes";

/// Отсрочка, которую получает операция, не дошедшая до обращения к серверу из-за
/// недоступности сети. Попытку такой отказ не расходует (S-028).
const NETWORK_RETRY_SECONDS: i64 = 60;

impl Db {
    /// Длительность окна отмены. Несохранённое значение означает значение
    /// первого запуска из настроек (S-011).
    pub async fn undo_send_seconds(&self) -> Result<i64> {
        let limits = self.limit_set();
        let stored = self.setting(UNDO_SEND_SETTING).await?;
        Ok(stored
            .and_then(|value| value.trim().parse::<i64>().ok())
            .filter(|value| validate_undo_seconds(*value, &limits).is_ok())
            .unwrap_or_else(|| limits.get(LIMIT_UNDO_SEND_DEFAULT)))
    }

    /// Сохранить длительность окна отмены. Границы проверяет ядро независимо от
    /// интерфейса (S-012, S-013).
    pub async fn set_undo_send_seconds(&self, value: i64) -> Result<i64> {
        let value =
            validate_undo_seconds(value, &self.limit_set()).map_err(crate::Error::AccountConfig)?;
        self.set_setting(UNDO_SEND_SETTING, &value.to_string())
            .await?;
        Ok(value)
    }

    /// Принять письмо в очередь отправки. Запись операции, ключа запроса и
    /// ссылок на большие объекты выполняется одной неделимой операцией (S-008);
    /// при её отказе большие объекты стираются, чтобы не остаться мусором.
    pub async fn queue_outgoing_send(
        &self,
        account_id: i64,
        message: OutgoingMessage,
        origin: &str,
        request_key: Option<String>,
        undo_seconds: i64,
    ) -> Result<SendQueued> {
        self.queue_send(
            account_id,
            message,
            origin,
            request_key,
            (undo_seconds, None),
            None,
        )
        .await
    }

    /// Отложенная отправка по времени: передача начинается в заданное время, а
    /// окно отмены поверх него не добавляется - пользователь уже выбрал время
    /// сам (S-055). Отменить такую операцию можно из раздела "Исходящие", пока
    /// она не перешла в состояние передачи (S-056).
    #[cfg(test)]
    pub(crate) async fn queue_scheduled_send(
        &self,
        account_id: i64,
        message: OutgoingMessage,
        send_at: &str,
    ) -> Result<SendQueued> {
        self.queue_scheduled_composer_send(account_id, message, send_at, None)
            .await
    }

    pub async fn queue_scheduled_composer_send(
        &self,
        account_id: i64,
        message: OutgoingMessage,
        send_at: &str,
        request_key: Option<String>,
    ) -> Result<SendQueued> {
        self.queue_send(
            account_id,
            message,
            SEND_ORIGIN_SCHEDULED,
            request_key,
            (0, Some(send_at)),
            None,
        )
        .await
    }

    pub async fn queue_draft_send(
        &self,
        account_id: i64,
        message: OutgoingMessage,
        request_key: Option<String>,
        draft_id: i64,
        send_at: Option<&str>,
    ) -> Result<SendQueued> {
        let (origin, undo) = if send_at.is_some() {
            (SEND_ORIGIN_SCHEDULED, 0)
        } else {
            (SEND_ORIGIN_ORDINARY, self.undo_send_seconds().await?)
        };
        self.queue_send(
            account_id,
            message,
            origin,
            request_key,
            (undo, send_at),
            Some(draft_id),
        )
        .await
    }

    pub async fn draft_already_submitted(&self, draft_id: i64) -> Result<bool> {
        let reference: Option<Option<String>> =
            sqlx::query_scalar("SELECT raw_blob_ref FROM messages WHERE id=?")
                .bind(draft_id)
                .fetch_optional(&self.pool)
                .await?;
        let version = match reference.flatten() {
            Some(reference) => self.draft_version(reference).await.ok(),
            None => None,
        };
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM draft_submissions WHERE draft_id=?
                    AND (? IS NULL OR version=?))",
        )
        .bind(draft_id)
        .bind(&version)
        .bind(&version)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn draft_version(&self, reference: String) -> Result<String> {
        use base64::Engine as _;
        use sha2::{Digest, Sha256};
        let blobs = self.blobs.clone();
        self.message_file_task(move || {
            Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(Sha256::digest(blobs.get(&reference)?)))
        })
        .await
    }

    /// Общий приём письма в очередь. Срок передачи известен до записи и
    /// попадает в ту же строку: письмо, созданное с немедленным сроком и
    /// перенесённое вторым запросом, работник успевал бы забрать между ними, а
    /// отказ второго запроса отправил бы его немедленно (S-008, S-055).
    async fn queue_send(
        &self,
        account_id: i64,
        message: OutgoingMessage,
        origin: &str,
        request_key: Option<String>,
        timing: (i64, Option<&str>),
        draft_id: Option<i64>,
    ) -> Result<SendQueued> {
        let (undo_seconds, send_at) = timing;
        // S-005: адресаты проверяются до записи операции, поэтому непригодный
        // адрес не создаёт ожидающего письма вовсе.
        crate::backend::validate_outgoing(&message)?;
        // Границы окна отмены проверяются по происхождению письма: выбор
        // пользователя ограничен ими, а письмо без окна проходит с нулём при
        // любом наименьшем окне (S-013, S-055, S-057, S-059).
        let undo_seconds = validate_send_undo_seconds(origin, undo_seconds, &self.limit_set())
            .map_err(crate::Error::AccountConfig)?;
        if let Some(key) = request_key.as_deref()
            && let Some(existing) = self.existing_send_request(account_id, key).await?
        {
            return Ok(existing);
        }
        // Большие объекты пишутся до неделимой записи: файл писателя базы не
        // держит, а неудачная запись их стирает.
        let payload = self.write_outgoing_payload(message).await?;
        let queued = async {
            let editor_key = request_key.as_deref().filter(|_| matches!(origin, SEND_ORIGIN_ORDINARY | SEND_ORIGIN_SCHEDULED));
            let _editor = if editor_key.is_some() { Some(self.composer_files_lock.lock().await) } else { None };
            let mut tx = self.begin_write().await?;
            let draft = if let Some(id)=draft_id {
                let source: DraftSource=sqlx::query_as(
                    "SELECT m.account_id,m.folder_id,m.uid,f.remote_path,m.remote_id,m.raw_blob_ref
                     FROM messages m JOIN folders f ON f.id=m.folder_id
                     WHERE m.id=? AND (m.draft=1 OR f.role='drafts')",
                ).bind(id).fetch_optional(&mut *tx).await?.ok_or_else(|| {
                    crate::Error::AccountConfig("Черновик больше недоступен. Обновите папку перед отправкой".into())
                })?;
                if source.account_id!=account_id {
                    return Err(crate::Error::AccountConfig("Отправитель должен совпадать с ящиком черновика".into()));
                }
                let version=self.draft_version(source.raw_blob_ref.clone().ok_or_else(|| {
                    crate::Error::AccountConfig("Сначала загрузите содержимое черновика".into())
                })?).await?;
                let exists:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM draft_submissions WHERE draft_id=? AND version=?)")
                    .bind(id).bind(&version).fetch_one(&mut *tx).await?;
                if exists {return Err(crate::Error::Other("Эта версия черновика уже поставлена в очередь отправки".into()));}
                Some((id,source,version))
            } else {None};
            let (operation_id, cancel_until) = insert_send_operation(
                &mut tx,
                account_id,
                &payload,
                origin,
                request_key.as_deref(),
                undo_seconds,
                send_at,
            )
            .await?;
            if let Some(key) = editor_key {
                self.retire_composer_version(&mut tx, account_id, key).await?;
            }
            let mut draft_cleanup_failed=false;
            if let Some((id,source,version))=draft {
                sqlx::query("INSERT INTO draft_submissions(draft_id,account_id,version,operation_id) VALUES(?,?,?,?)")
                    .bind(id).bind(source.account_id).bind(version).bind(operation_id)
                    .execute(&mut *tx).await?;
                infer_missing_folder_role(&mut tx,source.account_id,"trash").await?;
                draft_cleanup_failed=true;
                if let Some((target_id,path))=resolve_role_folder(&mut tx,source.account_id,"trash").await? {
                    let message=TakeawayMessage { id, account_id:source.account_id,folder_id:source.folder_id,
                        uid:source.uid,remote_path:source.remote_path,remote_id:source.remote_id };
                    match queue_takeaway_operation(&mut tx,&message,&TakeawayTarget::Folder{id:target_id,path},
                        TakeawayActor::Stage,None,0).await? {
                        TakeawayOutcome::Queued(cleanup) => {
                            sqlx::query("UPDATE draft_submissions SET cleanup_operation_id=? WHERE operation_id=?")
                                .bind(cleanup).bind(operation_id).execute(&mut *tx).await?;
                            draft_cleanup_failed=false;
                        }
                        TakeawayOutcome::Unchanged => draft_cleanup_failed=false,
                        _ => {}
                    }
                }
                if draft_cleanup_failed {
                    sqlx::query("UPDATE draft_submissions SET cleanup_failed=1 WHERE operation_id=?")
                        .bind(operation_id).execute(&mut *tx).await?;
                }
                if let Some(key) = request_key.as_deref() {
                    sqlx::query("UPDATE send_request_keys SET draft_recorded=1, draft_cleanup_failed=? WHERE request_key=? AND account_id=?")
                        .bind(draft_cleanup_failed).bind(key).bind(account_id).execute(&mut *tx).await?;
                }
            }
            tx.commit().await?;
            Ok::<SendQueued, crate::Error>(SendQueued {
                operation_id,
                account_id,
                status: SEND_STATUS_PENDING.to_owned(),
                cancel_until,
                undo_seconds,
                duplicate: false,
                operation_removed: false,
                draft_recorded: draft_id.is_some(),
                draft_cleanup_failed,
            })
        }
        .await;
        let error = match queued {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        // S-003: письмо не принято, значит и большие объекты остаться не должны
        // - иначе каждая неудачная отправка оставляла бы в хранилище тело
        // письма без ссылки на него.
        self.release_mail_blobs(payload.blob_refs()).await;
        // S-053: два одновременных нажатия с одним ключом доходят до записи оба,
        // и второе спотыкается об уникальный ключ. Ответ ему - уже созданная
        // операция, а не ошибка.
        if is_request_key_conflict(&error)
            && let Some(key) = request_key.as_deref()
            && let Some(existing) = self.existing_send_request(account_id, key).await?
        {
            return Ok(existing);
        }
        Err(error)
    }

    /// Ранее созданная операция того же запроса (S-053).
    async fn existing_send_request(
        &self,
        account_id: i64,
        request_key: &str,
    ) -> Result<Option<SendQueued>> {
        let row: Option<(i64, String, String, bool, bool, bool)> = sqlx::query_as(
            "SELECT k.operation_id, coalesce(k.cancel_until,''), k.outcome,
                    k.draft_recorded, k.draft_cleanup_failed,
                    k.outcome<>'sent' AND NOT EXISTS (
                       SELECT 1 FROM outbox_ops o WHERE o.id=k.operation_id
                         AND o.request_key=k.request_key AND o.account_id=k.account_id
                    )
               FROM send_request_keys k WHERE k.request_key=? AND k.account_id=?",
        )
        .bind(request_key)
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(
                operation_id,
                cancel_until,
                status,
                draft_recorded,
                draft_cleanup_failed,
                operation_removed,
            )| SendQueued {
                operation_id,
                account_id,
                status,
                cancel_until,
                undo_seconds: 0,
                duplicate: true,
                operation_removed,
                draft_recorded,
                draft_cleanup_failed,
            },
        ))
    }

    /// Захватить одну готовую операцию отправки. Операции отправки берутся по
    /// одной и переводятся в состояние передачи непосредственно перед
    /// обращением к серверу: при захвате пачкой последнее письмо пачки
    /// показывалось бы начавшим передачу и его отмена отклонялась бы неверно
    /// (S-025). Состояние передачи в захват не попадает ни при каком сроке:
    /// иначе аварийное завершение во время передачи отправило бы письмо второй
    /// раз (S-026).
    /// Новые письма идут раньше свежих повторов. Повтор, готовый больше
    /// минуты, возвращается в общий порядок, чтобы поток новых писем его не блокировал.
    pub async fn claim_send_operation(&self, account_id: i64) -> Result<Option<OutboxOperation>> {
        let row: Option<OutboxOperationRow> = sqlx::query_as(
            "UPDATE outbox_ops
                SET status='processing', next_attempt_at=datetime('now', ?)
              WHERE id = (
                SELECT id FROM outbox_ops
                 WHERE account_id=? AND op_kind='send' AND status IN ('pending','retry')
                   AND coalesce(cancel_until, created_at) <= datetime('now')
                   AND coalesce(next_attempt_at, created_at) <= datetime('now')
                 ORDER BY (status='retry' AND coalesce(next_attempt_at, created_at) > datetime('now','-1 minute')),
                          id LIMIT 1)
              RETURNING id, account_id, message_id, op_kind, payload, attempts",
        )
        .bind(SEND_LEASE)
        .bind(account_id)
        .fetch_optional(&self.write_pool)
        .await?;
        Ok(row.map(Into::into))
    }

    /// Перевести операции, застигнутые аварийным завершением в состоянии
    /// передачи, в неопределённый итог (S-027). Выполняется при запуске: решение
    /// о повторе остаётся за пользователем.
    pub async fn recover_sending_operations(&self) -> Result<i64> {
        let (protected, _) = self.recover_send_receipts(None).await?;
        let result = sqlx::query(
            "UPDATE outbox_ops
                SET status='uncertain', next_attempt_at=NULL,
                    last_error=CASE WHEN op_kind='append_sent'
                        THEN 'программа завершилась во время сохранения копии в Отправленных, итог неизвестен'
                        ELSE 'программа завершилась во время передачи письма, итог неизвестен' END
              WHERE op_kind IN ('send','append_sent') AND status='processing'
                AND id NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&protected)?)
        .execute(&self.write_pool)
        .await?;
        Ok(result.rows_affected() as i64)
    }

    /// Отменить отправку. Отмена и захват работником спорят за одну строку:
    /// одно условное изменение решает спор без гонки (S-037, S-038).
    pub async fn cancel_send_operation(
        &self,
        account_id: i64,
        operation_id: i64,
    ) -> Result<CancelSendOutcome> {
        let mut tx = self.begin_write().await?;
        let changed = sqlx::query(
            "UPDATE outbox_ops SET status='cancelled', next_attempt_at=NULL
              WHERE id=? AND account_id=? AND op_kind='send'
                AND status IN ('pending','retry')",
        )
        .bind(operation_id)
        .bind(account_id)
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() == 1 {
            release_unsent_draft(&mut tx, operation_id).await?;
            tx.commit().await?;
            return Ok(CancelSendOutcome::Cancelled);
        }
        let status: Option<(String,)> =
            sqlx::query_as("SELECT status FROM outbox_ops WHERE id=? AND account_id=?")
                .bind(operation_id)
                .bind(account_id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(match status.as_ref().map(|(value,)| value.as_str()) {
            Some(SEND_STATUS_PROCESSING) => CancelSendOutcome::AlreadySending,
            // S-064: неопределённый итог называется неопределённым, а отказ -
            // отказом. Прежде любое состояние, кроме передачи, объявлялось
            // отправленным письмом, включая повторное нажатие на уже
            // отменённой операции.
            Some(SEND_STATUS_UNCERTAIN) => CancelSendOutcome::Uncertain,
            Some(SEND_STATUS_FAILED) => CancelSendOutcome::AlreadyFailed,
            Some(SEND_STATUS_CANCELLED) => CancelSendOutcome::AlreadyCancelled,
            // Письма в очереди уже нет: сервер подтвердил принятие, и обещать
            // отзыв у получателей программа не вправе (S-044).
            _ => CancelSendOutcome::AlreadySent,
        })
    }

    /// Раздел "Исходящие": операции отправки выбранного ящика. Строится по
    /// данным очереди, строки в таблице папок для него не заводится (S-022).
    pub async fn list_outbox_sends(
        &self,
        account_id: Option<i64>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<OutboxSendEntry>> {
        let rows: Vec<OutboxSendListRow> = sqlx::query_as(
            "SELECT o.id, o.account_id, a.email, a.enabled, o.send_origin, o.op_kind, o.status, o.payload,
                    o.cancel_until, o.next_attempt_at, o.attempts, o.last_error, o.created_at
               FROM outbox_ops o JOIN accounts a ON a.id=o.account_id
              WHERE o.op_kind IN ('send','append_sent')
                AND (? IS NULL OR o.account_id = ?)
                -- S-058: служебное письмо программы показывается пользователю
                -- только тогда, когда с ним что-то не так.
                AND (coalesce(o.send_origin, 'ordinary') <> 'automatic'
                     OR o.status IN ('failed','uncertain') OR o.op_kind='append_sent')
              ORDER BY o.id DESC LIMIT ? OFFSET ?",
        )
        .bind(account_id)
        .bind(account_id)
        .bind(limit.clamp(1, 100))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Отменённое письмо целиком: адресаты, тема, оформленное тело и все
    /// вложения (S-040). Операция при этом остаётся на месте: неудачный возврат
    /// в композер не должен потерять письмо.
    pub async fn cancelled_send_message(
        &self,
        account_id: i64,
        operation_id: i64,
    ) -> Result<CancelledSendMessage> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT payload, status FROM outbox_ops
              WHERE id=? AND account_id=? AND op_kind='send'",
        )
        .bind(operation_id)
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((payload, status)) = row else {
            return Err(crate::Error::Other(
                "письмо уже не в очереди отправки".into(),
            ));
        };
        if status != SEND_STATUS_CANCELLED {
            return Err(crate::Error::Other(
                "вернуть в композер можно только отменённое письмо".into(),
            ));
        }
        let payload = self.read_send_payload(operation_id, &payload).await?;
        let outgoing = self.outgoing_from_payload(&payload).await?;
        Ok(CancelledSendMessage {
            operation_id,
            account_id,
            from: outgoing.from,
            to: outgoing.to,
            cc: outgoing.cc,
            bcc: outgoing.bcc,
            subject: outgoing.subject,
            signature_kind: outgoing.signature_kind,
            body_text: outgoing.body_text,
            body_html: outgoing.body_html,
            attachments: outgoing
                .attachments
                .into_iter()
                .map(|item| CancelledSendAttachment {
                    filename: item.filename,
                    mime_type: item.mime_type,
                    data: item.data,
                })
                .collect(),
        })
    }

    /// Удалить операцию отправки вместе с её большими объектами. Другой копии
    /// письма у программы нет, поэтому команду даёт только пользователь (S-043).
    pub async fn delete_send_operation(&self, account_id: i64, operation_id: i64) -> Result<()> {
        // Состояние проверяется тем же изменением, которое удаляет строку:
        // между отдельным чтением и удалением работник успевает захватить
        // операцию, и письмо ушло бы уже без своих больших объектов (S-043).
        let mut tx = self.begin_write().await?;
        let status: Option<(String, String)> =
            sqlx::query_as("SELECT op_kind,status FROM outbox_ops WHERE id=? AND account_id=?")
                .bind(operation_id)
                .bind(account_id)
                .fetch_optional(&mut *tx)
                .await?;
        if status.as_ref().is_some_and(|(kind, status)| {
            kind == "send"
                && matches!(
                    status.as_str(),
                    "pending" | "retry" | "cancelled" | "failed"
                )
        }) {
            release_unsent_draft(&mut tx, operation_id).await?;
        }
        let deleted: Option<(String,)> = sqlx::query_as(
            "DELETE FROM outbox_ops
              WHERE id=? AND account_id=? AND op_kind IN ('send','append_sent')
                AND status<>'processing'
             RETURNING payload",
        )
        .bind(operation_id)
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((payload,)) = deleted else {
            return Err(crate::Error::Other(
                match status.as_ref().map(|(_, value)| value.as_str()) {
                    Some(SEND_STATUS_PROCESSING) => "отправка уже началась, удалить письмо нельзя",
                    _ => "операция отправки не найдена",
                }
                .into(),
            ));
        };
        tx.commit().await?;
        if let Ok(payload) = serde_json::from_str::<SendPayload>(&payload) {
            self.release_mail_blobs(payload.blob_refs()).await;
        }
        Ok(())
    }

    /// Закрыть успешно завершённую отправку вместе с её большими объектами.
    /// Данные операции читаются из базы: превращение в дозапись копии успело
    /// добавить в них точные байты письма, и снимок, взятый до захвата, оставил
    /// бы их в хранилище навсегда (S-010).
    pub async fn complete_send_operation(&self, operation_id: i64) -> Result<()> {
        let mut tx = self.begin_write().await?;
        let deleted: Option<(String, Option<String>, i64)> = sqlx::query_as(
            "DELETE FROM outbox_ops WHERE id=? AND op_kind IN ('send','append_sent')
             RETURNING payload, request_key, account_id",
        )
        .bind(operation_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((payload, request_key, account_id)) = deleted else {
            return Ok(());
        };
        record_confirmed_auto_reply(&mut tx, operation_id, account_id, request_key.as_deref())
            .await?;
        if let Some(key) = request_key {
            sqlx::query("UPDATE send_request_keys SET outcome='sent' WHERE request_key=? AND account_id=? AND operation_id=?")
                .bind(key)
                .bind(account_id)
                .bind(operation_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if let Ok(payload) = serde_json::from_str::<SendPayload>(&payload) {
            self.release_mail_blobs(payload.blob_refs()).await;
        }
        Ok(())
    }

    /// Ручной повтор отправки с неопределённым итогом или с окончательным
    /// отказом. Закреплённый идентификатор письма и ключ запроса сохраняются:
    /// по ключу отключение автоответа отменяет свои ещё не ушедшие письма, и
    /// без него повторённый автоответ было бы уже не остановить (S-051,
    /// out-of-office.md S-067).
    pub async fn retry_send_operation(&self, account_id: i64, operation_id: i64) -> Result<()> {
        let changed = sqlx::query(
            "UPDATE outbox_ops
                SET status='pending', attempts=0, last_error=NULL,
                    cancel_until=datetime('now'), next_attempt_at=datetime('now')
              WHERE id=? AND account_id=? AND op_kind IN ('send','append_sent')
                AND status IN ('uncertain','failed')",
        )
        .bind(operation_id)
        .bind(account_id)
        .execute(&self.write_pool)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(crate::Error::Other(
                "повторить можно только отправку с неопределённым итогом или отказом".into(),
            ));
        }
        Ok(())
    }

    /// Отказ, случившийся до обращения к серверу из-за недоступности сети или
    /// учётных данных: операция остаётся ожидающей и попытку не расходует
    /// (S-028, S-048).
    pub async fn defer_send_operation(&self, operation_id: i64, error: &str) -> Result<()> {
        let reason = crate::logging::mask_error_text(error);
        sqlx::query(
            "UPDATE outbox_ops
                SET status='retry', last_error=?, next_attempt_at=datetime('now', ?)
              WHERE id=?",
        )
        .bind(reason.chars().take(1000).collect::<String>())
        .bind(format!("+{NETWORK_RETRY_SECONDS} seconds"))
        .bind(operation_id)
        .execute(&self.write_pool)
        .await?;
        Ok(())
    }

    /// Обращение к серверу началось и оборвалось: достоверно непринятым письмо
    /// считать нельзя, потому что общий интерфейс серверного модуля не
    /// различает отказ приёма и потерянный ответ (S-049).
    pub async fn mark_send_uncertain(&self, operation_id: i64, error: &str) -> Result<()> {
        let reason = crate::logging::mask_error_text(error);
        sqlx::query(
            "UPDATE outbox_ops
                SET status='uncertain', next_attempt_at=NULL, last_error=?
              WHERE id=? AND op_kind IN ('send','append_sent')",
        )
        .bind(reason.chars().take(1000).collect::<String>())
        .bind(operation_id)
        .execute(&self.write_pool)
        .await?;
        Ok(())
    }

    /// Превратить отправку в дозапись копии в папку с ролью `sent`. Ссылки на
    /// большие объекты переходят к новой операции в той же записи, а точные
    /// байты письма кладутся в хранилище и в данные операции строкой не
    /// попадают (S-009, S-052). Выполняется сразу после подтверждения сервером,
    /// до попытки добавить копию: иначе аварийное завершение между ними
    /// оставило бы операцию отправкой и повтор ушёл бы получателю второй раз.
    pub async fn convert_send_to_sent_append(&self, operation_id: i64, raw: &[u8]) -> Result<()> {
        let (kind, payload): (String, String) =
            sqlx::query_as("SELECT op_kind,payload FROM outbox_ops WHERE id=?")
                .bind(operation_id)
                .fetch_one(&self.pool)
                .await?;
        if kind == "append_sent" {
            return Ok(());
        }
        let mut payload = self.read_send_payload(operation_id, &payload).await?;
        let raw = raw.to_vec();
        let blobs = self.blobs.clone();
        let raw_ref = self.message_file_task(move || blobs.put(&raw)).await?;
        payload.raw_ref = Some(raw_ref.clone());
        let updated = async {
            let mut tx = self.begin_write().await?;
            let updated: Option<(i64, Option<String>)> = sqlx::query_as(
                "UPDATE outbox_ops
                    SET op_kind='append_sent', payload=?, status='processing', attempts=0,
                        next_attempt_at=NULL, cancel_until=NULL, last_error=NULL
                  WHERE id=? AND op_kind='send' AND status='processing'
                  RETURNING account_id, request_key",
            )
            .bind(serde_json::to_string(&payload)?)
            .bind(operation_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((account_id, request_key)) = updated else {
                return Err(crate::Error::Other(
                    "Передача больше не владеет этой операцией".into(),
                ));
            };
            record_confirmed_auto_reply(&mut tx, operation_id, account_id, request_key.as_deref())
                .await?;
            tx.commit().await?;
            Ok(())
        }
        .await;
        let Err(error) = updated else { return Ok(()) };
        // Если запись уже зафиксирована, файл является единственной копией
        // переданных байтов. Стирать его можно только после проверки ссылки.
        match sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM outbox_ops WHERE id=? AND op_kind='append_sent'
                           AND json_extract(payload,'$.raw_ref')=?)",
        )
        .bind(operation_id)
        .bind(&raw_ref)
        .fetch_one(&self.pool)
        .await
        {
            Ok(true) => return Ok(()),
            Ok(false) => {
                self.release_mail_blobs(vec![raw_ref]).await;
            }
            Err(_) => {}
        }
        Err(error)
    }

    /// Прочитать данные операции отправки. Данные старого формата - письмо
    /// строкой - переносятся в хранилище больших объектов при первом чтении и
    /// получают закреплённый идентификатор письма (S-046).
    pub async fn read_send_payload(&self, operation_id: i64, payload: &str) -> Result<SendPayload> {
        if let Ok(parsed) = serde_json::from_str::<SendPayload>(payload)
            && parsed.version >= SEND_PAYLOAD_VERSION
        {
            return Ok(parsed);
        }
        let converted = self
            .write_outgoing_payload(serde_json::from_str(payload)?)
            .await?;
        let updated: Result<_> = async {
            Ok(sqlx::query(
                "UPDATE outbox_ops SET payload=?, fixed_message_id=coalesce(fixed_message_id, ?)
              WHERE id=? AND payload=?",
            )
            .bind(serde_json::to_string(&converted)?)
            .bind(&converted.message_id)
            .bind(operation_id)
            .bind(payload)
            .execute(&self.write_pool)
            .await?)
        }
        .await;
        if updated
            .as_ref()
            .is_ok_and(|result| result.rows_affected() == 1)
        {
            return Ok(converted);
        }
        self.release_mail_blobs(converted.blob_refs()).await;
        updated?;
        let stored: String = sqlx::query_scalar("SELECT payload FROM outbox_ops WHERE id=?")
            .bind(operation_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(serde_json::from_str(&stored)?)
    }

    async fn write_outgoing_payload(&self, message: OutgoingMessage) -> Result<SendPayload> {
        let blobs = self.blobs.clone();
        self.message_file_task(move || {
            let body = SendBody {
                body_text: message.body_text,
                body_html: message.body_html,
            };
            let body_ref = blobs.put(&serde_json::to_vec(&body)?)?;
            let message_id = message
                .message_id
                .unwrap_or_else(|| fixed_message_id(&message.from));
            let mut payload = SendPayload {
                version: SEND_PAYLOAD_VERSION,
                from: message.from,
                to: message.to,
                cc: message.cc,
                bcc: message.bcc,
                subject: message.subject,
                signature_kind: message.signature_kind,
                message_id,
                body_ref,
                attachments: Vec::new(),
                headers: message.headers,
                raw_ref: None,
            };
            for item in message.attachments {
                match blobs.put(&item.data) {
                    Ok(blob_ref) => payload.attachments.push(SendPayloadAttachment {
                        filename: item.filename,
                        mime_type: item.mime_type,
                        blob_ref,
                        size: item.data.len() as i64,
                    }),
                    Err(error) => {
                        for reference in payload.blob_refs() {
                            let _ = blobs.remove(&reference);
                        }
                        return Err(error);
                    }
                }
            }
            Ok(payload)
        })
        .await
    }

    /// Собрать письмо операции обратно из хранилища больших объектов.
    pub async fn outgoing_from_payload(&self, payload: &SendPayload) -> Result<OutgoingMessage> {
        let payload = payload.clone();
        let blobs = self.blobs.clone();
        self.message_file_task(move || {
            let body: SendBody = serde_json::from_slice(&blobs.get(&payload.body_ref)?)?;
            let mut attachments = Vec::new();
            for item in &payload.attachments {
                attachments.push(OutgoingAttachment {
                    filename: item.filename.clone(),
                    mime_type: item.mime_type.clone(),
                    data: blobs.get(&item.blob_ref)?,
                });
            }
            Ok(OutgoingMessage {
                from: payload.from,
                to: payload.to,
                cc: payload.cc,
                bcc: payload.bcc,
                subject: payload.subject,
                signature_kind: payload.signature_kind,
                body_text: body.body_text,
                body_html: body.body_html,
                attachments,
                message_id: Some(payload.message_id),
                headers: payload.headers,
            })
        })
        .await
    }

    /// Точные байты письма, уже переданные серверу: их дозаписывает в папку с
    /// ролью `sent` операция дозаписи копии.
    pub async fn sent_append_bytes(&self, payload: &SendPayload) -> Result<Vec<u8>> {
        let reference = payload.raw_ref.clone().ok_or_else(|| {
            crate::Error::AccountConfig("у дозаписи копии нет сохранённых байтов письма".into())
        })?;
        let blobs = self.blobs.clone();
        self.message_file_task(move || blobs.get(&reference)).await
    }

    /// Сколько секунд до ближайшего письма, для которого закончится и окно
    /// отмены, и ожидание повтора (S-024).
    pub async fn next_send_wakeup_seconds(&self, account_id: i64) -> Result<Option<i64>> {
        let row: Option<(Option<f64>,)> = sqlx::query_as(
            "SELECT min((max(julianday(coalesce(cancel_until, created_at)),
                             julianday(coalesce(next_attempt_at, created_at)))
                             - julianday('now')) * 86400.0)
               FROM outbox_ops
              WHERE account_id=? AND op_kind='send' AND status IN ('pending','retry')",
        )
        .bind(account_id)
        .fetch_optional(&self.write_pool)
        .await?;
        Ok(row
            .and_then(|(seconds,)| seconds)
            .map(|seconds| seconds.ceil().max(0.0) as i64))
    }

    pub async fn uncertain_send_counts(&self) -> Result<crate::model::UncertainSendCounts> {
        let (send, sent_copy) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE op_kind='send'),
                    count(*) FILTER (WHERE op_kind='append_sent')
               FROM outbox_ops
              WHERE status='uncertain' AND op_kind IN ('send','append_sent')",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(crate::model::UncertainSendCounts { send, sent_copy })
    }

    /// Состояние окон отмены отправки на запуске программы (S-034 - S-036).
    pub async fn startup_send_state(&self) -> Result<StartupSendState> {
        // S-036: число истёкших окон отмены считается по письмам, у которых
        // это окно вообще было. Отложенная, служебная и внешняя отправка окна
        // отмены не получают, и в этом числе им не место.
        let expired = sqlx::query_scalar(
            "SELECT count(*) FROM outbox_ops
              WHERE op_kind='send' AND status IN ('pending','retry')
                AND send_origin='ordinary'
                AND coalesce(cancel_until, created_at) <= datetime('now')",
        )
        .fetch_one(&self.pool)
        .await?;
        // Незакончившиеся окна отмены восстанавливаются карточкой с фактически
        // оставшимся временем (S-034).
        let rows: Vec<(i64, i64, String, String, bool, bool)> = sqlx::query_as(
            "SELECT o.id, o.account_id, o.status, o.cancel_until,
                    d.draft_id IS NOT NULL, coalesce(d.cleanup_failed,0)
               FROM outbox_ops o
               LEFT JOIN draft_submissions d ON d.operation_id=o.id
              WHERE o.op_kind='send' AND o.status='pending' AND o.send_origin='ordinary'
                AND o.cancel_until > datetime('now')
              ORDER BY o.cancel_until",
        )
        .fetch_all(&self.pool)
        .await?;
        let draft_cleanup_warnings = sqlx::query_scalar(
            "SELECT count(*) FROM draft_submissions d JOIN outbox_ops o ON o.id=d.operation_id
             WHERE d.cleanup_failed=1 AND o.status<>'cancelled'",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(StartupSendState {
            expired,
            draft_cleanup_warnings,
            pending: rows
                .into_iter()
                .map(
                    |(
                        operation_id,
                        account_id,
                        status,
                        cancel_until,
                        draft_recorded,
                        draft_cleanup_failed,
                    )| SendQueued {
                        operation_id,
                        account_id,
                        status,
                        cancel_until,
                        undo_seconds: 0,
                        duplicate: false,
                        operation_removed: false,
                        draft_recorded,
                        draft_cleanup_failed,
                    },
                )
                .collect(),
        })
    }

    /// Немедленно отпустить письма, ждущие окна отмены: пользователь выбрал
    /// отправить их перед выходом из программы (S-031).
    ///
    /// Отбираются только письма обычного происхождения. У отложенной отправки в
    /// том же поле стоит выбранное пользователем время, и общее условие
    /// отправило бы письмо, назначенное на утро понедельника, вечером пятницы
    /// (S-055).
    pub async fn release_undo_windows(&self) -> Result<i64> {
        let result = sqlx::query(
            "UPDATE outbox_ops
                SET cancel_until=datetime('now'), next_attempt_at=datetime('now')
              WHERE op_kind='send' AND status='pending' AND send_origin='ordinary'
                AND cancel_until > datetime('now')",
        )
        .execute(&self.write_pool)
        .await?;
        Ok(result.rows_affected() as i64)
    }

    /// Удалить ключи запросов старше 30 суток пачками. Незавершённые операции
    /// это не трогает: удаляется только память о запросе (S-054).
    pub async fn purge_send_request_keys(&self) -> Result<i64> {
        let result = sqlx::query(
            "DELETE FROM send_request_keys
              WHERE request_key IN (
                SELECT k.request_key FROM send_request_keys k
                 WHERE k.created_at < datetime('now', ?) AND NOT EXISTS (
                     SELECT 1 FROM outbox_ops o WHERE o.id=k.operation_id AND o.account_id=k.account_id
                       AND o.request_key=k.request_key AND o.op_kind IN ('send','append_sent')
                 ) LIMIT ?)",
        )
        .bind(format!("-{} days", self.limit(LIMIT_REQUEST_KEY_DAYS)))
        .bind(self.limit(LIMIT_PURGE_BATCH))
        .execute(&self.write_pool)
        .await?;
        Ok(result.rows_affected() as i64)
    }

    /// Ссылки исходящих писем: сборка мусора считает их достижимыми наравне со
    /// ссылками писем, вложений, контактов и событий (S-007).
    pub(crate) async fn outgoing_blob_references(&self) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT payload FROM outbox_ops WHERE op_kind IN ('send','append_sent')",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(payload,)| serde_json::from_str::<SendPayload>(&payload).ok())
            .flat_map(|payload| payload.blob_refs())
            .collect())
    }
}

async fn record_confirmed_auto_reply(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    operation_id: i64,
    account_id: i64,
    request_key: Option<&str>,
) -> Result<()> {
    if request_key.is_some_and(|key| key.starts_with("oof:")) {
        sqlx::query("UPDATE out_of_office_replies SET state='sent' WHERE operation_id=? AND account_id=? AND state='queued'")
            .bind(operation_id)
            .bind(account_id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn release_unsent_draft(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    operation_id: i64,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM outbox_ops WHERE op_kind='move' AND status IN ('pending','retry','processing') AND id IN (
         SELECT cleanup_operation_id FROM draft_submissions WHERE operation_id=?)",
    )
    .bind(operation_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query("DELETE FROM draft_submissions WHERE operation_id=?")
        .bind(operation_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Записать операцию отправки и ключ её запроса внутри уже открытой неделимой
/// операции. Отдельная функция нужна автоответу: он проверяет окно молчания,
/// записывает запись ответа и ставит отправку одной неделимой операцией
/// (specs/out-of-office.md, S-052).
pub(crate) async fn insert_send_operation(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    account_id: i64,
    payload: &SendPayload,
    origin: &str,
    request_key: Option<&str>,
    undo_seconds: i64,
    send_at: Option<&str>,
) -> Result<(i64, String)> {
    let serialized = serde_json::to_string(payload)?;
    // S-015: срок отмены считается по длительности, действующей в момент
    // приёма, и хранится абсолютным временем. Изменение настройки после этого
    // уже назначенный срок не двигает. У отложенной отправки срок задан
    // пользователем и приходит готовым.
    let cancel_until = match send_at {
        Some(value) => value.to_owned(),
        None => {
            sqlx::query_as::<_, (String,)>("SELECT datetime('now', ?)")
                .bind(format!("+{undo_seconds} seconds"))
                .fetch_one(&mut **tx)
                .await?
                .0
        }
    };
    // Номер старой отправки может остаться на карточке отмены после удаления.
    // Следующей отправке нельзя снова выдать этот номер.
    let operation_id: i64 = sqlx::query_scalar(
        "UPDATE send_operation_sequence
            SET last_id = max(last_id, coalesce((SELECT max(id) FROM outbox_ops), 0)) + 1
          WHERE singleton=1 RETURNING last_id",
    )
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO outbox_ops(id, account_id, op_kind, payload, status, attempts,
                                next_attempt_at, request_key, fixed_message_id,
                                send_origin, cancel_until)
         VALUES(?, ?, 'send', ?, 'pending', 0, ?, ?, ?, ?, ?)",
    )
    .bind(operation_id)
    .bind(account_id)
    .bind(&serialized)
    .bind(&cancel_until)
    .bind(request_key)
    .bind(&payload.message_id)
    .bind(origin)
    .bind(&cancel_until)
    .execute(&mut **tx)
    .await?;
    if let Some(key) = request_key {
        sqlx::query(
            "INSERT INTO send_request_keys(request_key, account_id, operation_id,
                                           outcome, cancel_until)
             VALUES(?, ?, ?, 'pending', ?)",
        )
        .bind(key)
        .bind(account_id)
        .bind(operation_id)
        .bind(&cancel_until)
        .execute(&mut **tx)
        .await?;
    }
    Ok((operation_id, cancel_until))
}

/// Запись не прошла из-за уникального ключа запроса: тот же запрос уже принят
/// другим одновременным вызовом (S-053).
fn is_request_key_conflict(error: &crate::Error) -> bool {
    let crate::Error::Db(sqlx::Error::Database(database)) = error else {
        return false;
    };
    database.is_unique_violation()
}

/// Закреплённый идентификатор письма. Домен берётся из адреса отправителя:
/// идентификатор с чужим доменом отдельные серверы считают подозрительным.
pub fn fixed_message_id(from: &str) -> String {
    let domain = from
        .rsplit_once('@')
        .map(|(_, domain)| domain.trim_end_matches('>').trim())
        .filter(|domain| !domain.is_empty())
        .unwrap_or("truemail.local");
    format!("<{}@{domain}>", uuid::Uuid::new_v4())
}

/// Строка списка "Исходящие" в том виде, в каком её отдаёт база.
#[derive(sqlx::FromRow)]
struct OutboxSendListRow {
    id: i64,
    account_id: i64,
    email: String,
    enabled: i64,
    send_origin: Option<String>,
    op_kind: String,
    status: String,
    payload: String,
    cancel_until: Option<String>,
    next_attempt_at: Option<String>,
    attempts: i64,
    last_error: Option<String>,
    created_at: String,
}

impl From<OutboxSendListRow> for OutboxSendEntry {
    fn from(row: OutboxSendListRow) -> Self {
        // Данные операции старого формата тоже показываются в списке: письмо
        // отложенной отправки лежит в них целиком.
        let (subject, to, attachments) = match serde_json::from_str::<SendPayload>(&row.payload) {
            Ok(payload) => (
                payload.subject,
                payload.to,
                payload.attachments.len() as i64,
            ),
            Err(_) => match serde_json::from_str::<OutgoingMessage>(&row.payload) {
                Ok(message) => (
                    message.subject,
                    message.to,
                    message.attachments.len() as i64,
                ),
                Err(_) => (String::new(), Vec::new(), 0),
            },
        };
        Self {
            id: row.id,
            account_id: row.account_id,
            account_email: row.email,
            account_enabled: row.enabled != 0,
            origin: row
                .send_origin
                .unwrap_or_else(|| SEND_ORIGIN_ORDINARY.to_owned()),
            op_kind: row.op_kind,
            status: row.status,
            subject,
            to,
            cancel_until: row.cancel_until,
            next_attempt_at: row.next_attempt_at,
            attempts: row.attempts,
            last_error: row.last_error,
            created_at: row.created_at,
            attachments,
        }
    }
}

/// Строка захваченной операции: те же столбцы, что и у пачки остальных видов.
#[derive(sqlx::FromRow)]
struct OutboxOperationRow {
    id: i64,
    account_id: i64,
    message_id: Option<i64>,
    op_kind: String,
    payload: String,
    attempts: i64,
}

impl From<OutboxOperationRow> for OutboxOperation {
    fn from(row: OutboxOperationRow) -> Self {
        Self {
            id: row.id,
            account_id: row.account_id,
            message_id: row.message_id,
            op_kind: row.op_kind,
            payload: row.payload,
            attempts: row.attempts,
        }
    }
}
