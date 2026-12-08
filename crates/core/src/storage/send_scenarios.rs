//! Сценарные проверки очереди отправки (specs/undo-send.md).
//!
//! Каждая проверка проходит сценарий целиком по настоящему пути: настоящая
//! база с применёнными миграциями, настоящее хранилище больших объектов,
//! настоящая очередь операций и настоящая передача письма. Сервера в проверке
//! быть не может, поэтому его место занимает поддельный серверный модуль: он
//! отвечает так, как в проверяемом случае ответил бы настоящий, а проверяемый
//! код о подмене не знает.

use super::Db;
use super::repo::OutboxOperation;
use super::repo::test_storage::{TestDb, open_test_db};
use crate::backend::{
    DiscoveredFolder, FolderSyncCursor, ImapDiscovery, MailBackend, OutgoingAttachment,
    OutgoingMessage, SendFailure, SendOutcome, SendResult,
};
use crate::model::*;
use std::collections::HashMap;
use std::sync::Mutex;

async fn seed_account(db: &Db, email: &str) -> i64 {
    sqlx::query_as::<_, (i64,)>(
        "INSERT INTO accounts(uuid, email, provider, backend_kind, auth_kind)
         VALUES(?, ?, 'generic', 'imap', 'password') RETURNING id",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(email)
    .fetch_one(&db.write_pool)
    .await
    .expect("создать ящик")
    .0
}

#[tokio::test]
async fn accepted_editor_revision_stays_closed_after_reopening_storage() {
    use crate::crypto::{DatabaseKey, StorageCrypto};
    use serde_json::json;
    use std::sync::Arc;

    let path = std::env::temp_dir().join(format!("truemail-editor-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    let crypto = Arc::new(StorageCrypto::from_key([8; 32]));
    let key = DatabaseKey::from_key([9; 32]);
    let open = || Db::open_with_database_key(&path, crypto.clone(), &key);
    let db = open().await.unwrap();
    db.migrate().await.unwrap();
    let email = "editor@example.test";
    let account = seed_account(&db, email).await;
    let original =
        json!({"account_id":account,"request_key":"send-original","subject":"Первое письмо",
        "attachments":[{"id":"attachment","filename":"example.txt","data":[1,2,3]}]})
        .to_string();
    db.set_setting("composer_draft", &original).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER keep_draft BEFORE DELETE ON settings WHEN old.key='composer_draft'
                 BEGIN SELECT RAISE(FAIL, 'test cleanup failure'); END",
    )
    .execute(&db.write_pool)
    .await
    .unwrap();
    let rejected = db
        .queue_outgoing_send(
            account,
            letter(email),
            SEND_ORIGIN_ORDINARY,
            Some("send-original".into()),
            0,
        )
        .await;
    assert!(rejected.is_err());
    assert!(db.setting("composer_draft").await.unwrap().is_some());
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    sqlx::query("DROP TRIGGER keep_draft")
        .execute(&db.write_pool)
        .await
        .unwrap();

    let submitted = db
        .queue_outgoing_send(
            account,
            letter(email),
            SEND_ORIGIN_ORDINARY,
            Some("send-original".into()),
            0,
        )
        .await
        .unwrap();
    db.close().await;
    let db = open().await.unwrap();
    db.migrate().await.unwrap();
    assert!(db.setting("composer_draft").await.unwrap().is_none());
    let repeated = db
        .queue_outgoing_send(
            account,
            letter(email),
            SEND_ORIGIN_ORDINARY,
            Some("send-original".into()),
            0,
        )
        .await
        .unwrap();
    assert!(repeated.duplicate);
    assert_eq!(repeated.operation_id, submitted.operation_id);

    let next = json!({"account_id":account,"request_key":"send-edited","subject":"Правки",
        "attachments":[{"id":"attachment","filename":"example.txt"}]})
    .to_string();
    db.set_setting("composer_draft", &next).await.unwrap();
    db.set_setting("composer_draft", &original).await.unwrap();
    let restored = db.setting("composer_draft").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&restored).unwrap()["subject"],
        "Правки"
    );
    assert_eq!(
        db.composer_draft_file("attachment").await.unwrap(),
        &[1, 2, 3]
    );
    db.queue_scheduled_composer_send(
        account,
        letter(email),
        "2099-01-01 00:00:00",
        Some("send-edited".into()),
    )
    .await
    .unwrap();
    assert!(db.setting("composer_draft").await.unwrap().is_none());
    db.close().await;
    let _ = std::fs::remove_dir_all(path);
}

#[tokio::test]
async fn a_submitted_draft_keeps_its_send_and_cleanup_in_the_same_transaction() {
    let db = open_test_db("draft-submission").await;
    let account = seed_account(&db, "draft@example.test").await;
    let drafts: i64 = sqlx::query_scalar(
        "INSERT INTO folders(account_id,remote_path,display_name,role)
         VALUES(?,'Drafts','Drafts','drafts') RETURNING id",
    )
    .bind(account)
    .fetch_one(&db.write_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO folders(account_id,remote_path,display_name,role)
         VALUES(?,'Trash','Trash','trash')",
    )
    .bind(account)
    .execute(&db.write_pool)
    .await
    .unwrap();
    let reference = db.blobs.put(b"Subject: test\r\n\r\nDraft body").unwrap();
    let draft: i64 = sqlx::query_scalar(
        "INSERT INTO messages(account_id,folder_id,uid,draft,raw_blob_ref,body_fetched)
         VALUES(?,?,1,1,?,1) RETURNING id",
    )
    .bind(account)
    .bind(drafts)
    .bind(reference)
    .fetch_one(&db.write_pool)
    .await
    .unwrap();
    let queued = db
        .queue_draft_send(account, letter("draft@example.test"), None, draft, None)
        .await
        .unwrap();
    assert!(queued.draft_recorded);
    assert!(db.draft_already_submitted(draft).await.unwrap());
    assert!(
        db.queue_draft_send(account, letter("draft@example.test"), None, draft, None)
            .await
            .is_err()
    );
    let actions: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT op_kind,message_id FROM outbox_ops ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        actions,
        vec![("send".into(), None), ("move".into(), Some(draft))]
    );
    assert!(
        db.claim_outbox_operations(account, 10)
            .await
            .unwrap()
            .is_empty(),
        "очередь переноса не может убрать черновик до подтверждения отправки"
    );
    let (id, payload): (i64, String) =
        sqlx::query_as("SELECT id,payload FROM outbox_ops WHERE op_kind='move'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let mut cleanup = OutboxOperation {
        id,
        account_id: account,
        message_id: Some(draft),
        op_kind: "move".into(),
        payload,
        attempts: 0,
    };
    assert!(!db.is_user_takeaway(&cleanup).await.unwrap());
    let mut legacy: serde_json::Value = serde_json::from_str(&cleanup.payload).unwrap();
    legacy.as_object_mut().unwrap().remove("user_action");
    cleanup.payload = legacy.to_string();
    assert!(!db.is_user_takeaway(&cleanup).await.unwrap());
    // Предыдущая версия могла оставить уже захваченную уборку на диске.
    sqlx::query("UPDATE outbox_ops SET status='processing', next_attempt_at=datetime('now','-1 minute') WHERE id=?")
        .bind(id).execute(&db.write_pool).await.unwrap();
    assert_eq!(
        db.cancel_send_operation(account, queued.operation_id)
            .await
            .unwrap(),
        CancelSendOutcome::Cancelled
    );
    assert!(!db.draft_already_submitted(draft).await.unwrap());
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox_ops WHERE op_kind='move'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(pending, 0);
    db.close().await;
}

#[tokio::test]
async fn draft_cleanup_warning_survives_a_repeat_request_after_operation_removal() {
    let db = open_test_db("draft-cleanup-warning").await;
    let account = seed_account(&db, "draft@example.test").await;
    let folder: i64 = sqlx::query_scalar(
        "INSERT INTO folders(account_id,remote_path,display_name,role)
         VALUES(?,'Drafts','Drafts','drafts') RETURNING id",
    )
    .bind(account)
    .fetch_one(&db.write_pool)
    .await
    .unwrap();
    let reference = db.blobs.put(b"Subject: test\r\n\r\nDraft body").unwrap();
    let draft: i64 = sqlx::query_scalar(
        "INSERT INTO messages(account_id,folder_id,uid,draft,raw_blob_ref,body_fetched)
         VALUES(?,?,1,1,?,1) RETURNING id",
    )
    .bind(account)
    .bind(folder)
    .bind(reference)
    .fetch_one(&db.write_pool)
    .await
    .unwrap();
    let queued = db
        .queue_draft_send(
            account,
            letter("draft@example.test"),
            Some("draft-send".into()),
            draft,
            None,
        )
        .await
        .unwrap();
    assert!(queued.draft_cleanup_failed);
    assert!(db.startup_send_state().await.unwrap().pending[0].draft_cleanup_failed);
    sqlx::query("DELETE FROM outbox_ops WHERE id=?")
        .bind(queued.operation_id)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let again = db
        .queue_draft_send(
            account,
            letter("draft@example.test"),
            Some("draft-send".into()),
            draft,
            None,
        )
        .await
        .unwrap();
    assert!(again.duplicate && again.draft_recorded && again.draft_cleanup_failed);
    assert!(db.draft_already_submitted(draft).await.unwrap());
    db.close().await;
}

fn letter(from: &str) -> OutgoingMessage {
    OutgoingMessage {
        from: from.to_owned(),
        to: vec!["boss@partner.test".into()],
        cc: Vec::new(),
        bcc: vec!["secret@partner.test".into()],
        subject: "Договор".into(),
        body_text: "Текст письма".into(),
        body_html: Some("<p>Текст письма</p>".into()),
        attachments: vec![OutgoingAttachment {
            filename: "договор.pdf".into(),
            mime_type: "application/pdf".into(),
            data: vec![7_u8; 2048],
        }],
        ..Default::default()
    }
}

async fn status_of(db: &Db, operation_id: i64) -> String {
    sqlx::query_as::<_, (String,)>("SELECT status FROM outbox_ops WHERE id=?")
        .bind(operation_id)
        .fetch_one(&db.pool)
        .await
        .expect("прочитать состояние операции")
        .0
}

async fn kind_of(db: &Db, operation_id: i64) -> String {
    sqlx::query_as::<_, (String,)>("SELECT op_kind FROM outbox_ops WHERE id=?")
        .bind(operation_id)
        .fetch_one(&db.pool)
        .await
        .expect("прочитать вид операции")
        .0
}

async fn attempts_of(db: &Db, operation_id: i64) -> i64 {
    sqlx::query_as::<_, (i64,)>("SELECT attempts FROM outbox_ops WHERE id=?")
        .bind(operation_id)
        .fetch_one(&db.pool)
        .await
        .expect("прочитать число попыток")
        .0
}

/// Что ответит поддельный серверный модуль на передачу письма.
#[derive(Clone, Copy)]
enum Answer {
    /// Отказ до передачи письма: соединение не установилось.
    FailBeforeHandoff,
    /// Отказ после передачи: письмо ушло, ответа на него нет.
    FailAfterHandoff,
    HttpResponse(u16),
    Reject(crate::ErrorKind),
    /// Сервер принял письмо и сам сохранил копию.
    SavedOnServer,
    /// Сервер принял письмо, копию в папку кладёт сама программа.
    NeedsSentAppend,
}

/// Поддельный серверный модуль. Настоящий требует сервера, поэтому только так
/// проверяется весь путь передачи: чтение данных операции, обращение к модулю,
/// разбор его отказа и судьба операции после него.
struct FakeBackend {
    answer: Answer,
    /// Дозапись копии в папку с ролью `sent` отказывает.
    append_fails: bool,
    /// Вид операции, каким его видит дозапись копии: по нему проверяется, что
    /// операция стала дозаписью до обращения к серверу за копией.
    kind_seen_by_append: Mutex<Option<String>>,
    db: Db,
    sent_messages: Mutex<Vec<OutgoingMessage>>,
}

impl FakeBackend {
    fn new(db: &Db, answer: Answer) -> Self {
        Self {
            answer,
            append_fails: false,
            kind_seen_by_append: Mutex::new(None),
            db: db.clone(),
            sent_messages: Mutex::new(Vec::new()),
        }
    }

    fn failing_append(db: &Db) -> Self {
        Self {
            append_fails: true,
            ..Self::new(db, Answer::NeedsSentAppend)
        }
    }

    fn sends(&self) -> usize {
        self.sent_messages.lock().expect("переданные письма").len()
    }
}

#[async_trait::async_trait]
impl MailBackend for FakeBackend {
    fn provider_id(&self) -> &'static str {
        "fake"
    }

    async fn validate(&self, _email: &str, _credential: &str) -> crate::Result<()> {
        unimplemented!("проверка учётных данных в сценарии отправки не участвует")
    }

    async fn discover(
        &self,
        _email: &str,
        _credential: &str,
        _cursors: &HashMap<String, FolderSyncCursor>,
        _retention_days: i64,
    ) -> crate::Result<ImapDiscovery> {
        unimplemented!("синхронизация в сценарии отправки не участвует")
    }

    async fn discover_folders(
        &self,
        _email: &str,
        _credential: &str,
    ) -> crate::Result<Vec<DiscoveredFolder>> {
        unimplemented!("перечень папок в сценарии отправки не участвует")
    }

    async fn discover_inbox(
        &self,
        _email: &str,
        _credential: &str,
        _cursors: &HashMap<String, FolderSyncCursor>,
    ) -> crate::Result<ImapDiscovery> {
        unimplemented!("входящие в сценарии отправки не участвуют")
    }

    async fn apply_operation(
        &self,
        _email: &str,
        _credential: &str,
        _operation: &str,
        _payload: &str,
    ) -> crate::Result<()> {
        unimplemented!("операции увода в сценарии отправки не участвуют")
    }

    async fn create_folder(
        &self,
        _email: &str,
        _credential: &str,
        _parent_path: Option<&str>,
        _name: &str,
    ) -> crate::Result<String> {
        unimplemented!("создание папки в сценарии отправки не участвует")
    }

    async fn rename_folder(
        &self,
        _email: &str,
        _credential: &str,
        _remote_path: &str,
        _new_name: &str,
    ) -> crate::Result<String> {
        unimplemented!("переименование папки в сценарии отправки не участвует")
    }

    async fn delete_folder(
        &self,
        _email: &str,
        _credential: &str,
        _remote_path: &str,
    ) -> crate::Result<()> {
        unimplemented!("удаление папки в сценарии отправки не участвует")
    }

    async fn wait_for_change(&self, _email: &str, _credential: &str) -> crate::Result<()> {
        unimplemented!("ожидание изменений в сценарии отправки не участвует")
    }

    async fn send(&self, message: OutgoingMessage, _credential: &str) -> SendResult {
        self.sent_messages
            .lock()
            .expect("переданные письма")
            .push(message);
        match self.answer {
            Answer::FailBeforeHandoff => Err(SendFailure::before_handoff(
                crate::Error::classified_backend(
                    "fake",
                    crate::ErrorKind::NetworkUnavailable,
                    "соединение не установлено",
                ),
            )),
            Answer::FailAfterHandoff => Err(SendFailure::after_handoff(
                crate::Error::classified_backend(
                    "fake",
                    crate::ErrorKind::NetworkUnavailable,
                    "соединение оборвалось после передачи письма",
                ),
            )),
            Answer::HttpResponse(status) => Err(crate::backend::request_failure(
                crate::Error::from_http_status("fake-http", status, "ответ после запроса отправки"),
            )),
            Answer::Reject(kind) => Err(SendFailure::before_handoff(
                crate::Error::classified_backend("fake", kind, "сервер отклонил письмо"),
            )),
            Answer::SavedOnServer => Ok(SendOutcome::SavedOnServer),
            Answer::NeedsSentAppend => Ok(SendOutcome::NeedsSentAppend(b"MIME-BYTES".to_vec())),
        }
    }

    async fn append_sent(&self, _email: &str, _credential: &str, _raw: &[u8]) -> crate::Result<()> {
        let kind: Option<(String,)> = sqlx::query_as(
            "SELECT op_kind FROM outbox_ops WHERE op_kind IN ('send','append_sent') LIMIT 1",
        )
        .fetch_optional(&self.db.pool)
        .await
        .expect("прочитать вид операции");
        *self.kind_seen_by_append.lock().expect("вид операции") = kind.map(|(value,)| value);
        if self.append_fails {
            return Err(crate::Error::Other("APPEND отклонён сервером".into()));
        }
        Ok(())
    }

    async fn fetch_message_raw(
        &self,
        _email: &str,
        _credential: &str,
        _folder_path: &str,
        _uid: crate::backend::ImapUid<'_>,
        _remote_id: Option<&str>,
    ) -> crate::Result<Vec<u8>> {
        unimplemented!("докачка письма в сценарии отправки не участвует")
    }
}

/// Захватить готовое письмо и передать его поддельным серверным модулем - тем
/// же путём, каким это делает работник очереди.
async fn transmit(db: &Db, account_id: i64, email: &str, backend: &FakeBackend) -> usize {
    let operation = db
        .claim_send_operation(account_id)
        .await
        .expect("захват операции")
        .expect("письмо готово к передаче");
    crate::account::transmit_with_backend(db, email, backend, "token", &operation).await
}

#[tokio::test]
async fn delayed_sent_copy_keeps_its_owner_past_the_normal_retry_time() {
    let db = open_test_db("append-owner").await;
    let email = "sender@example.test";
    let account = seed_account(&db, email).await;
    let queued = db
        .queue_outgoing_send(account, letter(email), SEND_ORIGIN_AUTOMATIC, None, 0)
        .await
        .unwrap();
    let current = db.claim_send_operation(account).await.unwrap().unwrap();
    assert_eq!(current.id, queued.operation_id);
    db.convert_send_to_sent_append(current.id, b"MIME-BYTES")
        .await
        .unwrap();
    // Имитируем задержку ответа после SMTP и до завершения APPEND.
    sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now','-5 minutes') WHERE id=?")
        .bind(current.id)
        .execute(&db.write_pool)
        .await
        .unwrap();
    assert!(
        db.claim_outbox_operations(account, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    assert_eq!(db.recover_sending_operations().await.unwrap(), 1);
    let status: (String, String) =
        sqlx::query_as("SELECT op_kind,status FROM outbox_ops WHERE id=?")
            .bind(current.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(status, ("append_sent".to_owned(), "uncertain".to_owned()));
    let counts = db.uncertain_send_counts().await.unwrap();
    assert_eq!((counts.send, counts.sent_copy), (0, 1));
    assert!(
        db.claim_outbox_operations(account, 10)
            .await
            .unwrap()
            .is_empty()
    );
    db.retry_send_operation(account, current.id).await.unwrap();
    let counts = db.uncertain_send_counts().await.unwrap();
    assert_eq!((counts.send, counts.sent_copy), (0, 0));
    let mailbox = db
        .list_accounts()
        .await
        .unwrap()
        .into_iter()
        .find(|item| item.id == account)
        .unwrap();
    let manager = crate::account::AccountManager::new((*db).clone());
    assert!(
        manager
            .process_mail_actions(&mailbox, |_| {})
            .await
            .is_err(),
        "поддельный ящик без учётных данных должен остановиться до сети"
    );
    let pending: String = sqlx::query_scalar("SELECT status FROM outbox_ops WHERE id=?")
        .bind(current.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        pending, "pending",
        "проверка доступа не должна захватывать APPEND"
    );
    db.close().await;
}

#[tokio::test]
async fn confirmation_write_can_be_retried_without_replacing_the_accepted_copy() {
    let db = open_test_db("append-confirmation-retry").await;
    let email = "sender@example.test";
    let account = seed_account(&db, email).await;
    db.queue_outgoing_send(account, letter(email), SEND_ORIGIN_AUTOMATIC, None, 0)
        .await
        .unwrap();
    let operation = db.claim_send_operation(account).await.unwrap().unwrap();
    sqlx::query("CREATE TRIGGER reject_copy BEFORE UPDATE OF op_kind ON outbox_ops BEGIN SELECT RAISE(ABORT, 'test write failure'); END")
        .execute(&db.write_pool)
        .await
        .unwrap();
    assert!(
        db.convert_send_to_sent_append(operation.id, b"accepted MIME")
            .await
            .is_err()
    );
    assert_eq!(kind_of(&db, operation.id).await, "send");
    assert!(db.claim_send_operation(account).await.unwrap().is_none());

    sqlx::query("DROP TRIGGER reject_copy")
        .execute(&db.write_pool)
        .await
        .unwrap();
    db.convert_send_to_sent_append(operation.id, b"accepted MIME")
        .await
        .unwrap();
    db.convert_send_to_sent_append(operation.id, b"another MIME")
        .await
        .unwrap();
    let payload: String = sqlx::query_scalar("SELECT payload FROM outbox_ops WHERE id=?")
        .bind(operation.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let payload = db.read_send_payload(operation.id, &payload).await.unwrap();
    assert_eq!(kind_of(&db, operation.id).await, "append_sent");
    assert_eq!(
        db.sent_append_bytes(&payload).await.unwrap(),
        b"accepted MIME"
    );
    db.close().await;
}

#[tokio::test]
async fn send_wakeup_waits_for_retry_and_fresh_mail_goes_first() {
    let db = open_test_db("outbox-retry-wakeup").await;
    let email = "sender@example.test";
    let account = seed_account(&db, email).await;
    let delayed = db
        .queue_outgoing_send(account, letter(email), SEND_ORIGIN_AUTOMATIC, None, 0)
        .await
        .unwrap();
    assert_eq!(
        db.claim_send_operation(account).await.unwrap().unwrap().id,
        delayed.operation_id
    );
    db.defer_send_operation(delayed.operation_id, "network unavailable")
        .await
        .unwrap();
    assert!(db.next_send_wakeup_seconds(account).await.unwrap().unwrap() > 45);
    assert!(db.claim_send_operation(account).await.unwrap().is_none());

    sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now') WHERE id=?")
        .bind(delayed.operation_id)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let fresh = db
        .queue_outgoing_send(account, letter(email), SEND_ORIGIN_AUTOMATIC, None, 0)
        .await
        .unwrap();
    assert_eq!(db.next_send_wakeup_seconds(account).await.unwrap(), Some(0));
    assert_eq!(
        db.claim_send_operation(account).await.unwrap().unwrap().id,
        fresh.operation_id
    );
    sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now','-2 minutes') WHERE id=?")
        .bind(delayed.operation_id)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let another = db
        .queue_outgoing_send(account, letter(email), SEND_ORIGIN_AUTOMATIC, None, 0)
        .await
        .unwrap();
    assert_eq!(
        db.claim_send_operation(account).await.unwrap().unwrap().id,
        delayed.operation_id
    );
    assert_eq!(
        db.claim_send_operation(account).await.unwrap().unwrap().id,
        another.operation_id
    );
}

/// Окно отмены от начала до конца: письмо принято в очередь, работник его до
/// срока не берёт, пользователь отменяет, и письмо возвращается целиком - с
/// адресатами, скрытой копией, оформленным телом и вложением
/// (S-001, S-006, S-023, S-037, S-040). Заодно проверяется, что сборка мусора
/// не стирает тело ожидающего письма: иначе первый же запуск отправил бы
/// пустое письмо.
#[tokio::test]
async fn cancelled_message_returns_to_the_composer_with_everything_it_had() {
    let db: TestDb = open_test_db("send-undo").await;
    let account = seed_account(&db, "me@example.test").await;
    let queued = db
        .queue_outgoing_send(
            account,
            OutgoingMessage {
                signature_kind: Some(ComposerSignatureKind::New),
                ..letter("me@example.test")
            },
            SEND_ORIGIN_ORDINARY,
            Some("request-1".into()),
            30,
        )
        .await
        .expect("принять письмо в очередь");
    assert_eq!(queued.status, SEND_STATUS_PENDING);

    // S-023: до срока отмены работник операцию не берёт.
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват до срока")
            .is_none(),
        "письмо внутри окна отмены передаче не подлежит"
    );

    // S-007: сборка мусора выполняется при каждом запуске программы. Тело и
    // вложение ожидающего письма должны пережить её.
    let (removed, missing) = db
        .garbage_collect_blobs()
        .await
        .expect("сборка мусора хранилища");
    assert_eq!(removed, 0, "тело и вложение ожидающего письма не удаляются");
    assert!(missing.is_empty(), "ссылки исходящего письма достижимы");

    assert_eq!(
        db.cancel_send_operation(account, queued.operation_id)
            .await
            .expect("отмена отправки"),
        CancelSendOutcome::Cancelled
    );
    // S-039: отменённая операция в захват не попадает.
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват после отмены")
            .is_none()
    );

    let restored = db
        .cancelled_send_message(account, queued.operation_id)
        .await
        .expect("вернуть отменённое письмо");
    assert_eq!(restored.to, vec!["boss@partner.test".to_owned()]);
    assert_eq!(restored.bcc, vec!["secret@partner.test".to_owned()]);
    assert_eq!(restored.subject, "Договор");
    assert_eq!(restored.signature_kind, Some(ComposerSignatureKind::New));
    assert_eq!(restored.body_html.as_deref(), Some("<p>Текст письма</p>"));
    assert_eq!(restored.attachments.len(), 1);
    assert_eq!(restored.attachments[0].data.len(), 2048);

    // S-043: удаление письма стирает и его большие объекты, иначе содержимое
    // осталось бы в хранилище после явного отказа пользователя.
    db.delete_send_operation(account, queued.operation_id)
        .await
        .expect("удалить отменённое письмо");
    let (removed, _) = db
        .garbage_collect_blobs()
        .await
        .expect("сборка мусора после удаления");
    assert_eq!(removed, 0, "объекты удалённого письма стёрты сразу");
    assert!(
        db.blobs.references().expect("перечень объектов").is_empty(),
        "в хранилище не осталось ни тела, ни вложения"
    );
    db.close().await;
}

/// Программа аварийно завершилась во время передачи письма. При следующем
/// запуске операция получает неопределённый итог и второй раз сама не уходит
/// (S-026, S-027, S-050). Это тот самый случай, ради которого операция отправки
/// исключена из автоматического захвата по истёкшему сроку.
#[tokio::test]
async fn message_caught_by_a_crash_never_leaves_twice() {
    let mut db: TestDb = open_test_db("send-crash").await;
    let account = seed_account(&db, "me@example.test").await;
    let queued = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            0,
        )
        .await
        .expect("принять письмо в очередь");
    let claimed = db
        .claim_send_operation(account)
        .await
        .expect("захват операции")
        .expect("письмо готово к передаче");
    assert_eq!(claimed.id, queued.operation_id);
    assert_eq!(
        status_of(&db, queued.operation_id).await,
        SEND_STATUS_PROCESSING
    );

    // Срок захвата истёк, как это выглядит после аварийного завершения.
    sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now','-10 minutes') WHERE id=?")
        .bind(queued.operation_id)
        .execute(&db.write_pool)
        .await
        .expect("состарить срок захвата");
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват операции в состоянии передачи")
            .is_none(),
        "операция в состоянии передачи в автоматический захват не попадает"
    );

    db.reopen().await;
    assert_eq!(
        status_of(&db, queued.operation_id).await,
        SEND_STATUS_UNCERTAIN
    );
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват операции с неопределённым итогом")
            .is_none(),
        "неопределённый итог не повторяется без решения пользователя"
    );

    // S-051: пользователь решает сам, а закреплённый идентификатор письма и
    // ключ его запроса при этом сохраняются.
    let (fixed_before, key_before): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT fixed_message_id, request_key FROM outbox_ops WHERE id=?")
            .bind(queued.operation_id)
            .fetch_one(&db.pool)
            .await
            .expect("прочитать идентификаторы письма");
    db.retry_send_operation(account, queued.operation_id)
        .await
        .expect("ручной повтор");
    let (fixed_after, key_after): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT fixed_message_id, request_key FROM outbox_ops WHERE id=?")
            .bind(queued.operation_id)
            .fetch_one(&db.pool)
            .await
            .expect("прочитать идентификаторы после повтора");
    assert_eq!(fixed_before, fixed_after);
    assert_eq!(key_before, key_after, "ключ запроса повтор не обнуляет");
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват после решения пользователя")
            .is_some()
    );
    db.close().await;
}

/// Отказ передачи различается по точке, в которой он случился, а не по виду
/// ошибки: до обращения к серверу письмо ждёт повтора и попытку не расходует, а
/// после обращения итог объявляется неизвестным - сервер мог письмо принять
/// (S-028, S-048, S-049).
#[tokio::test]
async fn failure_before_the_handoff_retries_and_failure_after_it_stays_uncertain() {
    let db: TestDb = open_test_db("send-classify").await;
    let account = seed_account(&db, "me@example.test").await;
    let queued = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            0,
        )
        .await
        .expect("принять письмо в очередь");

    // Сеть недоступна сутки: письмо ждёт связи и попыток не тратит.
    let offline = FakeBackend::new(&db, Answer::FailBeforeHandoff);
    for _ in 0..12 {
        assert_eq!(transmit(&db, account, "me@example.test", &offline).await, 0);
        sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now','-1 second') WHERE id=?")
            .bind(queued.operation_id)
            .execute(&db.write_pool)
            .await
            .expect("приблизить срок следующей попытки");
    }
    assert_eq!(offline.sends(), 12);
    assert_eq!(status_of(&db, queued.operation_id).await, SEND_STATUS_RETRY);
    assert_eq!(
        attempts_of(&db, queued.operation_id).await,
        0,
        "недоступность сети попыток не расходует"
    );

    // Связь появилась, но оборвалась уже после передачи письма: повторять
    // нельзя, у получателя оказался бы второй экземпляр.
    let broken = FakeBackend::new(&db, Answer::FailAfterHandoff);
    assert_eq!(transmit(&db, account, "me@example.test", &broken).await, 0);
    assert_eq!(
        status_of(&db, queued.operation_id).await,
        SEND_STATUS_UNCERTAIN
    );
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват после неопределённого итога")
            .is_none(),
        "неопределённый итог сам собой не повторяется"
    );
    db.close().await;
}

#[tokio::test]
async fn http_server_error_after_send_does_not_schedule_a_second_delivery() {
    let db = open_test_db("send-http-unknown").await;
    let email = "me@example.test";
    let account = seed_account(&db, email).await;
    let queued = db
        .queue_outgoing_send(account, letter(email), SEND_ORIGIN_ORDINARY, None, 0)
        .await
        .unwrap();
    let backend = FakeBackend::new(&db, Answer::HttpResponse(503));

    assert_eq!(transmit(&db, account, email, &backend).await, 0);
    assert_eq!(
        status_of(&db, queued.operation_id).await,
        SEND_STATUS_UNCERTAIN
    );
    assert_eq!(db.recover_sending_operations().await.unwrap(), 0);
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    assert_eq!(backend.sends(), 1);
    db.close().await;
}

#[tokio::test]
async fn external_send_reuses_its_key_before_and_after_delivery() {
    let mut db = open_test_db("send-api-key").await;
    let email = "me@example.test";
    let account = seed_account(&db, email).await;
    let token = "tm_send_idempotency_test";
    sqlx::query("INSERT INTO api_clients(name, token_ref, token_hash, caps) VALUES('integration', 'test', ?, '[\"send\"]')")
        .bind(crate::api::token_hash(token))
        .execute(&db.write_pool)
        .await
        .unwrap();
    let server = crate::api::start_server(db.core(), 0).await.unwrap();
    let port = server.port;
    let url = format!("http://127.0.0.1:{port}/v1/tools/send");
    let http = reqwest::Client::new();
    let request = |key: &str| {
        http.post(&url).bearer_auth(token).json(&serde_json::json!({
            "account_id": account, "to": ["recipient@example.test"],
            "subject": "Письмо с ключом запроса", "request_key": key,
        }))
    };
    async fn result(request: reqwest::RequestBuilder) -> serde_json::Value {
        request
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    let (first, replay) = tokio::join!(result(request("letter-1")), result(request("letter-1")));
    assert_eq!(first["operation_id"], replay["operation_id"]);
    assert_ne!(first["duplicate"], replay["duplicate"]);
    assert_eq!(replay["status"], "pending");
    let backend = FakeBackend::new(&db, Answer::SavedOnServer);
    assert_eq!(transmit(&db, account, email, &backend).await, 1);
    let finished = result(request("letter-1")).await;
    assert_eq!(finished["operation_id"], first["operation_id"]);
    assert_eq!(finished["status"], "sent");
    assert_eq!(finished["duplicate"], true);
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    assert_eq!(backend.sends(), 1);

    let copy = result(request("letter-2")).await;
    let backend_with_failed_copy = FakeBackend::failing_append(&db);
    assert_eq!(
        transmit(&db, account, email, &backend_with_failed_copy).await,
        1
    );
    let replay = result(request("letter-2")).await;
    assert_eq!(replay["operation_id"], copy["operation_id"]);
    assert_eq!(replay["status"], "sent");
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    server.stop().await;
    db.reopen().await;
    let resumed = crate::api::start_server(db.core(), port).await.unwrap();
    for (key, operation) in [
        ("letter-1", first["operation_id"].clone()),
        ("letter-2", copy["operation_id"].clone()),
    ] {
        let receipt = result(request(key)).await;
        assert_eq!(receipt["operation_id"], operation);
        assert_eq!(receipt["status"], "sent");
        assert_eq!(receipt["duplicate"], true);
    }
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    let removed = result(request("removed-letter")).await;
    db.delete_send_operation(account, removed["operation_id"].as_i64().unwrap())
        .await
        .unwrap();
    let replay = result(request("removed-letter")).await;
    assert_eq!(replay["operation_id"], removed["operation_id"]);
    assert_eq!(replay["queued"], false);
    assert_eq!(replay["operation_removed"], true);
    let cc_only = result(http.post(&url).bearer_auth(token).json(&serde_json::json!({
        "account_id":account,"cc":["copy@example.test"],"subject":"Copy only",
    })))
    .await;
    assert_eq!(cc_only["status"], "pending");
    resumed.stop().await;
    db.close().await;
}

#[tokio::test]
async fn server_rejections_spend_attempts_and_permanent_rejection_stops() {
    let db: TestDb = open_test_db("send-server-rejection").await;
    let email = "me@example.test";
    let account = seed_account(&db, email).await;
    let queued = db
        .queue_outgoing_send(account, letter(email), SEND_ORIGIN_ORDINARY, None, 0)
        .await
        .unwrap();
    let temporary = FakeBackend::new(&db, Answer::Reject(crate::ErrorKind::ServerUnavailable));
    let pool = &db.pool;
    let backoff = |id| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT unixepoch(next_attempt_at)-unixepoch('now') FROM outbox_ops WHERE id=?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(transmit(&db, account, email, &temporary).await, 0);
    assert_eq!(status_of(&db, queued.operation_id).await, SEND_STATUS_RETRY);
    assert_eq!(attempts_of(&db, queued.operation_id).await, 1);
    let first_delay = backoff(queued.operation_id).await;
    sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now') WHERE id=?")
        .bind(queued.operation_id)
        .execute(&db.write_pool)
        .await
        .unwrap();
    assert_eq!(transmit(&db, account, email, &temporary).await, 0);
    assert!(backoff(queued.operation_id).await > first_delay);
    sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now') WHERE id=?")
        .bind(queued.operation_id)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let permanent = FakeBackend::new(&db, Answer::Reject(crate::ErrorKind::Forbidden));
    assert_eq!(transmit(&db, account, email, &permanent).await, 0);
    assert_eq!(
        status_of(&db, queued.operation_id).await,
        SEND_STATUS_FAILED
    );
    assert_eq!(attempts_of(&db, queued.operation_id).await, 3);
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    db.close().await;
}

#[tokio::test]
async fn clearing_mail_cache_keeps_unsent_mail_and_local_auxiliary_data() {
    let db = open_test_db("clear-mail-cache").await;
    let email = "me@example.test";
    let account = seed_account(&db, email).await;
    let folder: i64 = sqlx::query_scalar(
        "INSERT INTO folders(account_id,remote_path,display_name,role,sync_token,uidvalidity)
         VALUES(?,'Trash','Trash','trash','old',42) RETURNING id",
    )
    .bind(account)
    .fetch_one(&db.write_pool)
    .await
    .unwrap();
    let cached = db.blobs.put(b"cache").unwrap();
    let contact = db.blobs.put(b"contact").unwrap();
    sqlx::query("INSERT INTO contacts(display_name,vcard_ref) VALUES('Local',?)")
        .bind(&contact)
        .execute(&db.write_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO calendars(name,kind) VALUES('Local','local')")
        .execute(&db.write_pool)
        .await
        .unwrap();
    let message: i64 = sqlx::query_scalar(
        "INSERT INTO messages(account_id,folder_id,uid,raw_blob_ref,body_fetched)
         VALUES(?,?,1,?,1) RETURNING id",
    )
    .bind(account)
    .bind(folder)
    .bind(&cached)
    .fetch_one(&db.write_pool)
    .await
    .unwrap();
    let outgoing = db
        .queue_outgoing_send(account, letter(email), SEND_ORIGIN_ORDINARY, None, 0)
        .await
        .unwrap();
    for status in ["pending", "retry", "processing", "uncertain", "failed"] {
        sqlx::query("UPDATE outbox_ops SET status=? WHERE id=?")
            .bind(status)
            .bind(outgoing.operation_id)
            .execute(&db.write_pool)
            .await
            .unwrap();
        assert!(db.clear_cached_mail("all").await.is_err(), "{status}");
        assert!(db.blobs.exists(&cached), "{status}");
    }
    db.clear_cached_mail("trash_spam").await.unwrap();
    let after: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT f.sync_token,m.raw_blob_ref FROM messages m JOIN folders f ON f.id=m.folder_id
         WHERE m.id=?",
    )
    .bind(message)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(after, (None, None));
    assert!(!db.blobs.exists(&cached));
    assert_eq!(
        status_of(&db, outgoing.operation_id).await,
        SEND_STATUS_FAILED
    );
    assert!(db.blobs.exists(&contact));
    let calendars: i64 = sqlx::query_scalar("SELECT count(*) FROM calendars WHERE name='Local'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(calendars, 1);
    db.close().await;
}

/// Сервер принял письмо, а сохранение копии в папку с ролью `sent` не удалось.
/// Операция становится дозаписью копии ещё до обращения за копией, поэтому
/// аварийное завершение между подтверждением и дозаписью письма второй раз не
/// отправит; сами байты лежат в хранилище больших объектов (S-009, S-052).
#[tokio::test]
async fn delivered_message_becomes_a_copy_append_before_the_copy_is_attempted() {
    let db: TestDb = open_test_db("send-append").await;
    let account = seed_account(&db, "me@example.test").await;
    let queued = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            0,
        )
        .await
        .expect("принять письмо в очередь");
    let backend = FakeBackend::failing_append(&db);
    assert_eq!(transmit(&db, account, "me@example.test", &backend).await, 1);

    assert_eq!(
        backend
            .kind_seen_by_append
            .lock()
            .expect("вид операции")
            .as_deref(),
        Some("append_sent"),
        "к моменту дозаписи копии операция уже не отправка"
    );
    assert_eq!(kind_of(&db, queued.operation_id).await, "append_sent");
    let (payload,): (String,) = sqlx::query_as("SELECT payload FROM outbox_ops WHERE id=?")
        .bind(queued.operation_id)
        .fetch_one(&db.pool)
        .await
        .expect("прочитать операцию");
    assert!(
        !payload.contains("MIME-BYTES"),
        "байты письма в данные операции не переносятся"
    );
    let parsed: SendPayload = serde_json::from_str(&payload).expect("данные дозаписи копии");
    assert_eq!(
        db.sent_append_bytes(&parsed).await.expect("байты письма"),
        b"MIME-BYTES".to_vec()
    );
    // S-025, S-052: дозапись копии повторной отправки получателю не создаёт,
    // поэтому работник берёт её обычной пачкой, а не как отправку.
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват отправки")
            .is_none()
    );
    sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now','-1 second') WHERE id=?")
        .bind(queued.operation_id)
        .execute(&db.write_pool)
        .await
        .expect("приблизить срок повтора");
    let batch = db
        .claim_outbox_operations(account, 50)
        .await
        .expect("пачка остальных операций");
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].op_kind, "append_sent");
    let (removed, missing) = db
        .garbage_collect_blobs()
        .await
        .expect("сборка мусора хранилища");
    assert_eq!(removed, 0, "байты письма и его вложения достижимы");
    assert!(missing.is_empty());

    // Удачная дозапись копии закрывает операцию и освобождает все её объекты,
    // включая точные байты письма.
    db.complete_send_operation(queued.operation_id)
        .await
        .expect("закрыть дозапись копии");
    assert!(
        db.blobs.references().expect("перечень объектов").is_empty(),
        "после успеха хранилище письма не держит"
    );
    db.close().await;
}

#[tokio::test]
async fn accepted_smtp_delivery_recovers_after_a_persistent_database_write_failure() {
    let mut db = open_test_db("send-confirmation-recovery").await;
    let email = "owner@example.test";
    let account = seed_account(&db, email).await;
    let queued = db
        .queue_outgoing_send(account, letter(email), SEND_ORIGIN_ORDINARY, None, 0)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER reject_confirmation BEFORE UPDATE OF op_kind ON outbox_ops
                 WHEN new.op_kind='append_sent' BEGIN SELECT RAISE(FAIL,'confirmation unavailable'); END")
        .execute(&db.write_pool).await.unwrap();
    let backend = FakeBackend::failing_append(&db);
    assert_eq!(transmit(&db, account, email, &backend).await, 1);
    assert_eq!(backend.sends(), 1);
    assert_eq!(kind_of(&db, queued.operation_id).await, "send");
    db.reopen().await;
    assert_eq!(
        status_of(&db, queued.operation_id).await,
        SEND_STATUS_PROCESSING
    );
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    sqlx::query("DROP TRIGGER reject_confirmation")
        .execute(&db.write_pool)
        .await
        .unwrap();
    let (protected, restored) = db.recover_send_receipts(Some(account)).await.unwrap();
    assert!(protected.is_empty());
    assert_eq!(restored, 1);
    assert!(db.claim_send_operation(account).await.unwrap().is_none());
    let copy = db
        .claim_outbox_operations(account, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(copy.op_kind, "append_sent");
    let payload: SendPayload = serde_json::from_str(&copy.payload).unwrap();
    assert_eq!(db.sent_append_bytes(&payload).await.unwrap(), b"MIME-BYTES");
    assert_eq!(backend.sends(), 1);
    db.close().await;
}

/// Подтверждённая отправка закрывает операцию, освобождает письмо целиком и
/// записывает обращения к его адресатам вместе с их именами
/// (S-010, S-047, recipient-history.md S-009, S-038).
#[tokio::test]
async fn confirmed_send_closes_the_operation_and_records_its_recipients() {
    let db: TestDb = open_test_db("send-done").await;
    let account = seed_account(&db, "me@example.test").await;
    let named = OutgoingMessage {
        to: vec!["Борис Борисов <boss@partner.test>".into()],
        cc: vec!["copy@partner.test".into()],
        headers: vec![("X-Report-Type".into(), "weekly".into())],
        message_id: Some("<weekly-report@example.test>".into()),
        ..letter("me@example.test")
    };
    db.queue_outgoing_send(account, named.clone(), SEND_ORIGIN_ORDINARY, None, 0)
        .await
        .expect("принять письмо в очередь");
    let backend = FakeBackend::new(&db, Answer::SavedOnServer);
    assert_eq!(transmit(&db, account, "me@example.test", &backend).await, 1);
    {
        let actual = backend.sent_messages.lock().unwrap();
        assert_eq!(actual.len(), 1);
        assert_eq!(
            serde_json::to_value(&actual[0]).unwrap(),
            serde_json::to_value(&named).unwrap()
        );
    }
    let (left,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM outbox_ops WHERE op_kind IN ('send','append_sent')")
            .fetch_one(&db.pool)
            .await
            .expect("прочитать очередь");
    assert_eq!(left, 0, "успешная отправка очередь не занимает");
    assert!(
        db.blobs.references().expect("перечень объектов").is_empty(),
        "после успеха большие объекты письма освобождаются"
    );

    // recipient-history.md S-038: имя адресата лежит в самой строке адреса, и
    // без разбора история показывала бы один адрес.
    let history = db
        .list_recipient_history(account, 100, 0)
        .await
        .expect("история получателей");
    let boss = history
        .iter()
        .find(|entry| entry.address == "boss@partner.test")
        .expect("запись адресата");
    assert_eq!(boss.name, "Борис Борисов");
    assert!(
        history
            .iter()
            .any(|entry| entry.address == "secret@partner.test"),
        "скрытая копия собственной отправки тоже попадает в историю"
    );
    db.close().await;
}

/// Любой отказ после захвата операции оставляет её решённой: письмо не зависает
/// в состоянии передачи до следующего запуска, где его объявили бы
/// неопределённым итогом, хотя серверу его никто не передавал (S-027, S-048).
#[tokio::test]
async fn a_failure_after_the_claim_never_leaves_the_message_in_transmission() {
    let db: TestDb = open_test_db("send-stuck").await;
    let account = seed_account(&db, "me@example.test").await;
    let queued = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            0,
        )
        .await
        .expect("принять письмо в очередь");
    // Большого объекта тела письма больше нет: собрать письмо нечем.
    for reference in db.blobs.references().expect("перечень объектов") {
        let _ = db.blobs.remove(&reference);
    }
    let backend = FakeBackend::new(&db, Answer::SavedOnServer);
    assert_eq!(transmit(&db, account, "me@example.test", &backend).await, 0);
    assert_eq!(
        backend.sends(),
        0,
        "несобранное письмо серверу не передаётся"
    );
    assert_ne!(
        status_of(&db, queued.operation_id).await,
        SEND_STATUS_PROCESSING,
        "операция не осталась в состоянии передачи"
    );
    assert_eq!(
        db.recover_sending_operations()
            .await
            .expect("восстановление при запуске"),
        0,
        "запуску нечего восстанавливать: операция уже решена"
    );
    db.close().await;
}

/// Отмена и захват работником спорят за одну строку. Проигравшая отмена
/// получает точный отказ, а не молчаливое исчезновение действия, и настоящее
/// состояние операции называется своим именем (S-038, S-064).
#[tokio::test]
async fn cancel_that_lost_the_race_names_the_real_state() {
    let db: TestDb = open_test_db("send-race").await;
    let account = seed_account(&db, "me@example.test").await;
    let queued = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            0,
        )
        .await
        .expect("принять письмо в очередь");
    db.claim_send_operation(account)
        .await
        .expect("захват операции")
        .expect("работник успел первым");
    assert_eq!(
        db.cancel_send_operation(account, queued.operation_id)
            .await
            .expect("отмена после начала передачи"),
        CancelSendOutcome::AlreadySending
    );

    // Итог передачи неизвестен: так пользователю и говорится, а не что письмо
    // отправлено.
    db.mark_send_uncertain(queued.operation_id, "связь оборвалась")
        .await
        .expect("неопределённый итог");
    assert_eq!(
        db.cancel_send_operation(account, queued.operation_id)
            .await
            .expect("отмена письма с неизвестным итогом"),
        CancelSendOutcome::Uncertain
    );

    // Повторное нажатие на уже отменённой операции.
    sqlx::query("UPDATE outbox_ops SET status='cancelled', next_attempt_at=NULL WHERE id=?")
        .bind(queued.operation_id)
        .execute(&db.write_pool)
        .await
        .expect("отменить операцию");
    assert_eq!(
        db.cancel_send_operation(account, queued.operation_id)
            .await
            .expect("повторная отмена"),
        CancelSendOutcome::AlreadyCancelled
    );

    // Письма в очереди уже нет - сервер принял его и операция закрыта.
    sqlx::query("DELETE FROM outbox_ops WHERE id=?")
        .bind(queued.operation_id)
        .execute(&db.write_pool)
        .await
        .expect("закрыть операцию успехом");
    assert_eq!(
        db.cancel_send_operation(account, queued.operation_id)
            .await
            .expect("отмена уже отправленного письма"),
        CancelSendOutcome::AlreadySent
    );
    db.close().await;
}

/// Два одновременных нажатия "Отправить" с одним ключом запроса дают одну
/// операцию: второй вызов узнаёт о первом даже тогда, когда оба дошли до записи
/// (S-053).
#[tokio::test]
async fn two_simultaneous_presses_with_one_request_key_give_one_send() {
    let db: TestDb = open_test_db("send-idempotent").await;
    let account = seed_account(&db, "me@example.test").await;
    let first = db.queue_outgoing_send(
        account,
        letter("me@example.test"),
        SEND_ORIGIN_ORDINARY,
        Some("same-key".into()),
        0,
    );
    let second = db.queue_outgoing_send(
        account,
        letter("me@example.test"),
        SEND_ORIGIN_ORDINARY,
        Some("same-key".into()),
        0,
    );
    let (first, second) = tokio::join!(first, second);
    let first = first.expect("первое нажатие");
    let second = second.expect("второе нажатие");
    assert_eq!(
        first.operation_id, second.operation_id,
        "оба нажатия относятся к одной операции"
    );
    let (count,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM outbox_ops WHERE op_kind='send' AND account_id=?")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .expect("прочитать очередь");
    assert_eq!(count, 1, "второй отправки не появилось");
    // Объекты отвергнутого запроса в хранилище не остаются, а объекты принятого
    // письма остаются достижимыми.
    let (removed, missing) = db
        .garbage_collect_blobs()
        .await
        .expect("сборка мусора хранилища");
    assert_eq!(removed, 0, "мусора от второго нажатия нет");
    assert!(missing.is_empty(), "ссылки принятого письма достижимы");
    db.close().await;
}

/// Выход из программы внутри окна отмены отправляет только те письма, у которых
/// это окно есть. Письмо, назначенное пользователем на будущее, уходит в своё
/// время, а не вечером в пятницу вместе с остальными (S-031, S-036, S-055).
#[tokio::test]
async fn quitting_releases_undo_windows_and_leaves_the_scheduled_message_alone() {
    let db: TestDb = open_test_db("send-quit").await;
    let account = seed_account(&db, "me@example.test").await;
    let ordinary = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            30,
        )
        .await
        .expect("обычное письмо в окне отмены");
    let scheduled = db
        .queue_scheduled_send(account, letter("me@example.test"), "2099-01-01 00:00:00")
        .await
        .expect("письмо, назначенное на будущее");

    // S-036: пользователю называется число писем, ждущих именно окна отмены.
    let state = db
        .startup_send_state()
        .await
        .expect("состояние очереди при запуске");
    assert_eq!(state.pending.len(), 1, "окна отмены ждёт одно письмо");
    assert_eq!(state.pending[0].operation_id, ordinary.operation_id);
    assert_eq!(state.expired, 0, "истёкших окон отмены нет");

    assert_eq!(
        db.release_undo_windows()
            .await
            .expect("отпустить окна отмены при выходе"),
        1
    );
    let claimed = db
        .claim_send_operation(account)
        .await
        .expect("захват после выхода")
        .expect("обычное письмо уходит сейчас");
    assert_eq!(claimed.id, ordinary.operation_id);
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват отложенного письма")
            .is_none(),
        "письмо, назначенное на будущее, при выходе не уходит"
    );
    let (cancel_until,): (String,) =
        sqlx::query_as("SELECT cancel_until FROM outbox_ops WHERE id=?")
            .bind(scheduled.operation_id)
            .fetch_one(&db.pool)
            .await
            .expect("прочитать срок отложенного письма");
    assert_eq!(cancel_until, "2099-01-01 00:00:00");
    db.close().await;
}

/// Наименьшее окно отмены ограничивает выбор пользователя, а не письма, у
/// которых окна нет вовсе: отложенная отправка по времени, служебное письмо
/// программы и письмо локального интерфейса приложений уходят с нулём
/// техническим (S-055, S-057, S-059). Пока этот ноль проверялся теми же
/// границами, что и выбор пользователя, поднятое наименьшее окно отклоняло и
/// автоответ, и отправку по времени.
#[tokio::test]
async fn messages_without_an_undo_window_pass_whatever_the_minimum_is() {
    let db: TestDb = open_test_db("send-no-window").await;
    let account = seed_account(&db, "me@example.test").await;
    db.set_limit(LIMIT_UNDO_SEND_DEFAULT, 30)
        .await
        .expect("значение первого запуска");
    db.set_limit(LIMIT_UNDO_SEND_MIN, 10)
        .await
        .expect("наименьшее окно отмены");

    for origin in [SEND_ORIGIN_AUTOMATIC, SEND_ORIGIN_EXTERNAL] {
        db.queue_outgoing_send(account, letter("me@example.test"), origin, None, 0)
            .await
            .unwrap_or_else(|error| panic!("письмо происхождения {origin} отклонено: {error}"));
    }
    db.queue_scheduled_send(account, letter("me@example.test"), "2099-01-01 00:00:00")
        .await
        .expect("отправка по времени отклонена наименьшим окном");

    // Выбор пользователя наименьшее окно по-прежнему ограничивает, а обычная
    // отправка идёт на действующей длительности.
    assert!(
        db.queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            5,
        )
        .await
        .is_err(),
        "окно короче наименьшего принято у письма пользователя"
    );
    let undo = db.undo_send_seconds().await.expect("длительность окна");
    let queued = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            undo,
        )
        .await
        .expect("обычная отправка на действующей длительности");
    assert_eq!(queued.undo_seconds, 30);
    db.close().await;
}

/// Отложенная отправка получает своё время одной записью и до этого времени
/// работнику недоступна вовсе (S-008, S-055, S-056). Новые состояния очереди
/// при этом остаются только у отправки: операции увода их не принимают, иначе
/// частичное ограничение очереди перестало бы закрывать все их состояния
/// (S-030).
#[tokio::test]
async fn scheduled_send_is_written_with_its_time_at_once() {
    let db: TestDb = open_test_db("send-scheduled").await;
    let account = seed_account(&db, "me@example.test").await;
    let queued = db
        .queue_scheduled_send(account, letter("me@example.test"), "2099-01-01 00:00:00")
        .await
        .expect("отложенная отправка");
    assert_eq!(queued.cancel_until, "2099-01-01 00:00:00");
    // Промежуточного состояния с немедленным сроком у строки не было: оба срока
    // сразу указывают на выбранное пользователем время.
    let (cancel_until, next_attempt): (String, Option<String>) =
        sqlx::query_as("SELECT cancel_until, next_attempt_at FROM outbox_ops WHERE id=?")
            .bind(queued.operation_id)
            .fetch_one(&db.pool)
            .await
            .expect("прочитать сроки операции");
    assert_eq!(cancel_until, "2099-01-01 00:00:00");
    assert_eq!(next_attempt.as_deref(), Some("2099-01-01 00:00:00"));
    assert!(
        db.claim_send_operation(account)
            .await
            .expect("захват до заданного времени")
            .is_none()
    );
    assert_eq!(
        db.cancel_send_operation(account, queued.operation_id)
            .await
            .expect("отмена отложенной отправки"),
        CancelSendOutcome::Cancelled
    );

    let folder = sqlx::query_as::<_, (i64,)>(
        "INSERT INTO folders(account_id, remote_path, display_name, role)
         VALUES(?, 'INBOX', 'INBOX', 'inbox') RETURNING id",
    )
    .bind(account)
    .fetch_one(&db.write_pool)
    .await
    .expect("создать папку")
    .0;
    let message = sqlx::query_as::<_, (i64,)>(
        "INSERT INTO messages(account_id, folder_id, uid, subject, size)
         VALUES(?, ?, 1, 'письмо', 10) RETURNING id",
    )
    .bind(account)
    .bind(folder)
    .fetch_one(&db.write_pool)
    .await
    .expect("создать письмо")
    .0;
    sqlx::query(
        "INSERT INTO outbox_ops(account_id, message_id, op_kind, payload, status)
         VALUES(?, ?, 'move', '{}', 'pending')",
    )
    .bind(account)
    .bind(message)
    .execute(&db.write_pool)
    .await
    .expect("поставить операцию увода");
    let forbidden = sqlx::query(
        "UPDATE outbox_ops SET status='cancelled' WHERE op_kind='move' AND message_id=?",
    )
    .bind(message)
    .execute(&db.write_pool)
    .await;
    assert!(
        forbidden.is_err(),
        "состояние отмены операции увода схема принимать не должна"
    );
    db.close().await;
}

/// Удаление письма из раздела "Исходящие" спорит с захватом работника тем же
/// изменением, которым удаляет строку: захваченное письмо удалить нельзя, и его
/// большие объекты остаются на месте (S-043).
#[tokio::test]
async fn deleting_a_claimed_message_is_refused_and_keeps_its_blobs() {
    let db: TestDb = open_test_db("send-delete").await;
    let account = seed_account(&db, "me@example.test").await;
    let queued = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            Some("delete-claimed".into()),
            0,
        )
        .await
        .expect("принять письмо в очередь");
    db.claim_send_operation(account)
        .await
        .expect("захват операции")
        .expect("работник успел первым");
    assert!(
        db.delete_send_operation(account, queued.operation_id)
            .await
            .is_err(),
        "захваченное письмо удалить нельзя"
    );
    let (removed, missing) = db
        .garbage_collect_blobs()
        .await
        .expect("сборка мусора хранилища");
    assert_eq!(removed, 0, "объекты передаваемого письма на месте");
    assert!(missing.is_empty());
    assert_eq!(
        status_of(&db, queued.operation_id).await,
        SEND_STATUS_PROCESSING
    );

    // Письмо вернулось в очередь - теперь его можно удалить вместе с объектами.
    db.mark_send_uncertain(queued.operation_id, "связь оборвалась")
        .await
        .expect("неопределённый итог");
    db.delete_send_operation(account, queued.operation_id)
        .await
        .expect("удалить письмо");
    let replacement = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            Some("replacement".into()),
            0,
        )
        .await
        .unwrap();
    assert!(replacement.operation_id > queued.operation_id);
    assert_eq!(
        db.cancel_send_operation(account, queued.operation_id)
            .await
            .unwrap(),
        CancelSendOutcome::AlreadySent
    );
    let replay = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            Some("delete-claimed".into()),
            0,
        )
        .await
        .expect("прочитать прежний итог по тому же ключу");
    assert_eq!(replay.operation_id, queued.operation_id);
    assert!(replay.operation_removed);
    db.delete_send_operation(account, replacement.operation_id)
        .await
        .unwrap();
    assert!(
        db.blobs.references().expect("перечень объектов").is_empty(),
        "объекты удалённого письма стёрты"
    );
    db.close().await;
}

/// Служебное письмо программы показывается в разделе "Исходящие" только тогда,
/// когда с ним что-то не так: ожидание и передача автоответа пользователя не
/// касаются (S-058).
#[tokio::test]
async fn automatic_message_appears_in_the_outbox_only_when_it_fails() {
    let db: TestDb = open_test_db("send-automatic").await;
    let account = seed_account(&db, "me@example.test").await;
    let automatic = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_AUTOMATIC,
            None,
            0,
        )
        .await
        .expect("служебное письмо");
    let ordinary = db
        .queue_outgoing_send(
            account,
            letter("me@example.test"),
            SEND_ORIGIN_ORDINARY,
            None,
            0,
        )
        .await
        .expect("письмо пользователя");
    let visible = db
        .list_outbox_sends(Some(account), 100, 0)
        .await
        .expect("раздел исходящих");
    assert_eq!(
        visible.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        vec![ordinary.operation_id],
        "ожидающее служебное письмо в разделе не показывается"
    );

    // Неопределённый итог и окончательный отказ пользователь видеть должен.
    db.mark_send_uncertain(automatic.operation_id, "связь оборвалась")
        .await
        .expect("неопределённый итог служебного письма");
    let visible = db
        .list_outbox_sends(Some(account), 100, 0)
        .await
        .expect("раздел исходящих");
    assert!(
        visible
            .iter()
            .any(|entry| entry.id == automatic.operation_id),
        "отказавшее служебное письмо показывается"
    );
    db.close().await;
}

/// Операция отправки, созданная прежней версией программы, хранит письмо
/// строкой. При первом чтении она переносится в хранилище больших объектов и
/// получает закреплённый идентификатор письма (S-046, а также раздел о
/// совместимости про формат 1).
#[tokio::test]
async fn legacy_scheduled_payload_moves_to_the_blob_store_and_gets_its_message_id() {
    let db: TestDb = open_test_db("send-legacy").await;
    let account = seed_account(&db, "me@example.test").await;
    let legacy = serde_json::to_string(&letter("me@example.test")).expect("данные старого формата");
    let (operation_id,): (i64,) = sqlx::query_as(
        "INSERT INTO outbox_ops(account_id, op_kind, payload, status, next_attempt_at)
         VALUES(?, 'send', ?, 'pending', datetime('now')) RETURNING id",
    )
    .bind(account)
    .bind(&legacy)
    .fetch_one(&db.write_pool)
    .await
    .expect("операция старого формата");

    sqlx::query(
        "CREATE TRIGGER reject_legacy_conversion BEFORE UPDATE OF payload ON outbox_ops
                 BEGIN SELECT RAISE(FAIL, 'test legacy conversion failure'); END",
    )
    .execute(&db.write_pool)
    .await
    .unwrap();
    assert!(db.read_send_payload(operation_id, &legacy).await.is_err());
    assert!(db.blobs.references().unwrap().is_empty());
    let unchanged: String = sqlx::query_scalar("SELECT payload FROM outbox_ops WHERE id=?")
        .bind(operation_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(unchanged, legacy);
    sqlx::query("DROP TRIGGER reject_legacy_conversion")
        .execute(&db.write_pool)
        .await
        .unwrap();

    let payload = db
        .read_send_payload(operation_id, &legacy)
        .await
        .expect("прочитать данные старого формата");
    assert_eq!(payload.version, SEND_PAYLOAD_VERSION);
    assert!(payload.message_id.starts_with('<'));
    assert_eq!(payload.attachments.len(), 1);
    let message = db
        .outgoing_from_payload(&payload)
        .await
        .expect("собрать письмо обратно");
    assert_eq!(message.body_text, "Текст письма");
    assert_eq!(message.attachments[0].data.len(), 2048);
    assert_eq!(
        message.message_id.as_deref(),
        Some(payload.message_id.as_str())
    );

    // Второе чтение той же операции не создаёт новых объектов и сохраняет тот
    // же идентификатор: иначе каждая попытка давала бы новый Message-ID.
    let (stored,): (String,) = sqlx::query_as("SELECT payload FROM outbox_ops WHERE id=?")
        .bind(operation_id)
        .fetch_one(&db.pool)
        .await
        .expect("прочитать перенесённые данные");
    let again = db
        .read_send_payload(operation_id, &stored)
        .await
        .expect("повторное чтение");
    assert_eq!(again.message_id, payload.message_id);
    assert_eq!(again.body_ref, payload.body_ref);
    let (removed, _) = db
        .garbage_collect_blobs()
        .await
        .expect("сборка мусора хранилища");
    assert_eq!(
        removed, 0,
        "перенесённые объекты достижимы по данным операции"
    );
    db.close().await;
}
