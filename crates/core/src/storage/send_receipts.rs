use super::Db;
use crate::{Error, Result, model::SendPayload};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

pub(super) const RECEIPT_DIR: &str = ".send-confirmations";

struct Receipt {
    operation_id: i64,
    body_ref: String,
    raw: Option<Vec<u8>>,
}

fn receipt_name(id: i64) -> String {
    format!("{id}.receipt")
}

fn receipt_id(name: &str) -> Option<i64> {
    name.strip_suffix(".receipt")?
        .parse()
        .ok()
        .filter(|id| *id > 0)
}

#[cfg(any(windows, test))]
pub(super) fn owned_receipt_name(name: &str) -> bool {
    receipt_id(name).is_some()
        || name
            .strip_suffix(".tmp")
            .and_then(|name| name.split_once('-'))
            .is_some_and(|(id, nonce)| {
                id.parse::<i64>().is_ok_and(|id| id > 0) && uuid::Uuid::parse_str(nonce).is_ok()
            })
}

fn receipt_aad(id: i64) -> String {
    format!("truemail:send-confirmation:{id}")
}

#[cfg(unix)]
fn publish_receipt_file(temporary: &Path, target: &Path, directory: &Path) -> std::io::Result<()> {
    fs::rename(temporary, target)?;
    fs::File::open(directory)?.sync_all()?;
    // При первой отправке записать также появление каталога подтверждений.
    if let Some(parent) = directory.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(windows)]
fn publish_receipt_file(temporary: &Path, target: &Path, directory: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let directory = directory.canonicalize()?;
    let wide = |path: &Path| {
        directory
            .join(path.file_name().unwrap_or_default())
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>()
    };
    let old_name = wide(temporary);
    let new_name = wide(target);
    // Обе строки завершены нулём и действительны до завершения системного вызова.
    if unsafe {
        MoveFileExW(
            old_name.as_ptr(),
            new_name.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

impl Db {
    /// Зарегистрировать ответ сервера до записи SQLCipher. Файл остаётся в том
    /// же архиве, пока очередь не сможет сохранить подтверждение доставки.
    pub(crate) async fn save_send_receipt(
        &self,
        operation_id: i64,
        payload: &SendPayload,
        raw: Option<&[u8]>,
    ) -> Result<()> {
        let directory = self.blobs.receipt_dir();
        let crypto = self.crypto.clone();
        let mut bytes = format!("{}\n", payload.body_ref).into_bytes();
        bytes.push(u8::from(raw.is_some()));
        if let Some(raw) = raw {
            bytes.extend_from_slice(raw);
        }
        self.message_file_task(move || {
            let encrypted =
                crypto.encrypt_with_aad(&bytes, receipt_aad(operation_id).as_bytes())?;
            fs::create_dir_all(&directory)?;
            let temporary = directory.join(format!("{operation_id}-{}.tmp", uuid::Uuid::new_v4()));
            let target = directory.join(receipt_name(operation_id));
            let result = (|| {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temporary)?;
                file.write_all(&encrypted)?;
                file.sync_all()?;
                drop(file);
                publish_receipt_file(&temporary, &target, &directory)
            })();
            if result.is_err() {
                let _ = fs::remove_file(&temporary);
            }
            Ok(result?)
        })
        .await
    }

    pub(crate) async fn remove_send_receipt(&self, operation_id: i64) -> bool {
        let path = self.blobs.receipt_dir().join(receipt_name(operation_id));
        if let Err(error) = self
            .message_file_task(move || match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            })
            .await
        {
            tracing::warn!(
                operation_id,
                code = error.code(),
                "подтверждение доставки будет очищено позже"
            );
            return false;
        }
        true
    }

    pub(crate) async fn recover_send_receipts(
        &self,
        account_id: Option<i64>,
    ) -> Result<(Vec<i64>, usize)> {
        let directory = self.blobs.receipt_dir();
        let files = match self
            .message_file_task(move || receipt_files(&directory))
            .await
        {
            Ok(files) => files,
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "не удалось прочитать каталог подтверждений отправки"
                );
                return Ok((Vec::new(), 0));
            }
        };
        let mut protected = Vec::new();
        let mut restored = 0;
        for operation_id in files {
            let row: Option<(i64, String, String, String)> = sqlx::query_as(
                "SELECT account_id, op_kind, status, payload FROM outbox_ops WHERE id=?",
            )
            .bind(operation_id)
            .fetch_optional(&self.pool)
            .await?;
            let Some((owner, kind, status, stored)) = row else {
                self.remove_send_receipt(operation_id).await;
                continue;
            };
            if account_id.is_some_and(|id| id != owner) {
                continue;
            }
            let receipt = match self.read_send_receipt(operation_id).await {
                Ok(receipt) => receipt,
                Err(error) => {
                    tracing::warn!(
                        operation_id,
                        code = error.code(),
                        "не удалось прочитать подтверждение доставки"
                    );
                    if matches!(error, Error::Crypto(_) | Error::Other(_)) {
                        if status == "processing" {
                            self.mark_send_uncertain(
                                operation_id,
                                "Подтверждение доставки повреждено. Проверьте раздел Отправленные.",
                            )
                            .await?;
                            restored += 1;
                        }
                    } else {
                        protected.push(operation_id);
                    }
                    continue;
                }
            };
            if let Ok(payload) = serde_json::from_str::<SendPayload>(&stored)
                && payload.body_ref == receipt.body_ref
            {
                match self
                    .finish_send_receipt(receipt, &kind, &status, &stored)
                    .await
                {
                    Ok(()) => {
                        crate::account::record_send_history(self, owner, &payload).await;
                        if self.remove_send_receipt(operation_id).await || kind == "send" {
                            restored += 1;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            operation_id,
                            code = error.code(),
                            "подтверждение доставки ожидает записи"
                        );
                        protected.push(operation_id);
                    }
                }
            } else {
                self.remove_send_receipt(operation_id).await;
            }
        }
        Ok((protected, restored))
    }

    async fn finish_send_receipt(
        &self,
        receipt: Receipt,
        kind: &str,
        status: &str,
        stored: &str,
    ) -> Result<()> {
        let id = receipt.operation_id;
        let Some(raw) = receipt.raw else {
            return self.complete_send_operation(id).await;
        };
        if kind == "send" {
            if status != "processing" {
                let updated = sqlx::query(
                    "UPDATE outbox_ops SET status='processing', cancel_until=NULL
                    WHERE id=? AND op_kind='send' AND payload=?",
                )
                .bind(id)
                .bind(stored)
                .execute(&self.write_pool)
                .await?;
                if updated.rows_affected() != 1 {
                    return Err(Error::Other(
                        "Операция изменилась во время восстановления подтверждения".into(),
                    ));
                }
            }
            self.convert_send_to_sent_append(id, &raw).await?;
        }
        // Если процесс остановился сразу после записи подтверждения, дозапись
        // копии получает очередь. Получателю уже подтверждённое письмо не уйдёт.
        sqlx::query("UPDATE outbox_ops SET status='retry', next_attempt_at=datetime('now')
            WHERE id=? AND op_kind='append_sent' AND status='processing' AND next_attempt_at IS NULL")
            .bind(id).execute(&self.write_pool).await?;
        Ok(())
    }

    async fn read_send_receipt(&self, id: i64) -> Result<Receipt> {
        let directory = self.blobs.receipt_dir();
        let crypto = self.crypto.clone();
        self.message_file_task(move || {
            let encrypted = fs::read(directory.join(receipt_name(id)))?;
            let decoded = crypto.decrypt_with_aad(&encrypted, receipt_aad(id).as_bytes())?;
            let invalid = || Error::Other("Не удалось разобрать подтверждение доставки".into());
            let Some(split) = decoded.iter().position(|byte| *byte == b'\n') else {
                return Err(invalid());
            };
            let body_ref = std::str::from_utf8(&decoded[..split])
                .map_err(|_| invalid())?
                .to_owned();
            let raw = match &decoded[split + 1..] {
                [0] => None,
                [1, data @ ..] if !data.is_empty() => Some(data.to_vec()),
                _ => return Err(invalid()),
            };
            Ok(Receipt {
                operation_id: id,
                body_ref,
                raw,
            })
        })
        .await
    }
}

fn receipt_files(directory: &Path) -> Result<Vec<i64>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(id) = entry.file_name().to_str().and_then(receipt_id)
        {
            ids.push(id);
        }
    }
    Ok(ids)
}
