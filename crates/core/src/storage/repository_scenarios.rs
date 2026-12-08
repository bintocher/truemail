//! Сценарные проверки хранилища по настоящему пути: настоящая база с
//! применёнными миграциями, настоящие запросы репозитория, настоящее
//! хранилище больших объектов, настоящий поиск и настоящий локальный сервер
//! программного доступа.
//!
//! Предметы разведены по отдельным проверкам намеренно. Пока они лежали одной
//! проверкой на пятьсот строк, падение в середине не называло предмет, а до
//! хвоста проверка не доходила вовсе: первая же поломка скрывала все
//! остальные.

use super::Db;
use super::repo::OutboxOperation;
use super::repo::test_storage::{TestDb, open_test_db};
use crate::backend::{DiscoveredFolder, DiscoveredMessage};
use crate::model::*;
use std::sync::Arc;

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

async fn seed_folder(db: &Db, account_id: i64, path: &str, role: Option<&str>) -> i64 {
    sqlx::query_as::<_, (i64,)>(
        "INSERT INTO folders(account_id, remote_path, display_name, role)
         VALUES(?, ?, ?, ?) RETURNING id",
    )
    .bind(account_id)
    .bind(path)
    .bind(path)
    .bind(role)
    .fetch_one(&db.write_pool)
    .await
    .expect("создать папку")
    .0
}

#[tokio::test]
async fn cache_window_uses_received_date_and_preserves_sent_mail() {
    let db = open_test_db("received-date-prune").await;
    let account = seed_account(&db, "cache@example.test").await;
    seed_folder(&db, account, "INBOX", Some("inbox")).await;
    seed_folder(&db, account, "SENT", Some("sent")).await;
    db.set_account_retention(account, 60).await.unwrap();

    let now = chrono::Utc::now();
    let letter = |id: u32, path: &str, header_days, received_days| {
        let header_time = now - chrono::TimeDelta::days(header_days);
        let received_time = now - chrono::TimeDelta::days(received_days);
        DiscoveredMessage {
            received_at_ms: Some(received_time.timestamp_millis()),
            folder_path: path.into(),
            uid: id,
            uidvalidity: None,
            remote_id: Some(id.to_string()),
            size: None,
            seen: true,
            flagged: false,
            answered: false,
            draft: false,
            raw: format!(
                "Date: {}\r\nMessage-ID: <{id}@example.test>\r\nSubject: {id}\r\n\r\nTest",
                header_time.to_rfc2822()
            )
            .into_bytes(),
            body_fetched: true,
            has_attachments: None,
        }
    };
    db.save_discovered_messages(
        account,
        &[
            letter(1, "INBOX", 90, 1),
            letter(2, "INBOX", 1, 90),
            letter(3, "SENT", 1, 90),
        ],
        false,
    )
    .await
    .unwrap();
    assert_eq!(db.prune_cached_messages(account, 60).await.unwrap(), 1);
    db.set_account_retention(account, 0).await.unwrap();
    assert_eq!(db.prune_cached_messages(account, 60).await.unwrap(), 0);
    let left: Vec<String> = sqlx::query_scalar("SELECT subject FROM messages ORDER BY subject")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(left, ["1", "3"]);
    db.close().await;
}

#[tokio::test]
async fn retention_prune_yields_to_a_policy_change_and_local_mail_on_another_account() {
    let db = open_test_db("large-prune-and-interactive-read").await;
    let large_account = seed_account(&db, "large@example.test").await;
    let large_folder = seed_folder(&db, large_account, "INBOX", Some("inbox")).await;
    let other_account = seed_account(&db, "reader@example.test").await;
    let other_folder = seed_folder(&db, other_account, "INBOX", Some("inbox")).await;
    db.set_account_retention(large_account, 60).await.unwrap();
    sqlx::query(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<26299)
         INSERT INTO messages(account_id, folder_id, uid, rfc822_message_id, date, subject)
         SELECT ?, ?, n, 'test-' || n || '@example.test', datetime('now','-120 days'), 'old' FROM seq",
    )
    .bind(large_account).bind(large_folder).execute(&db.write_pool).await.unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO messages(account_id, folder_id, uid, subject, date, preview, body_fetched)
         VALUES(?, ?, 1, 'cached subject', datetime('now'), 'saved preview', 0) RETURNING id",
    )
    .bind(other_account)
    .bind(other_folder)
    .fetch_one(&db.write_pool)
    .await
    .unwrap();
    let worker = (*db).clone();
    let job = tokio::spawn(async move { worker.prune_cached_messages(large_account, 60).await });
    let remaining = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages WHERE account_id=?")
            .bind(large_account)
            .fetch_one(&db.pool)
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while remaining().await.unwrap() == 26299 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            db.get_message_for_display(id).await.unwrap().meta.subject,
            "cached subject"
        );
        db.set_account_retention(large_account, 0).await.unwrap();
    })
    .await
    .expect("local work finishes while cleanup yields between commits");
    let deleted = job.await.unwrap().unwrap();
    assert!(deleted > 0 && deleted < 26299);
    assert_eq!(remaining().await.unwrap(), 26299 - deleted as i64);
    db.close().await;
}

#[tokio::test]
async fn moved_projection_keeps_its_downloaded_mime_and_local_pin() {
    let db = open_test_db("cached-jmap-projection-move").await;
    let account = seed_account(&db, "move@example.test").await;
    let inbox = seed_folder(&db, account, "Inbox", Some("inbox")).await;
    let archive = seed_folder(&db, account, "Archive", Some("archive")).await;
    let mut message = DiscoveredMessage {
        received_at_ms: None,
        folder_path: "Inbox".to_owned(),
        uid: 7,
        uidvalidity: None,
        remote_id: Some("immutable-id".to_owned()),
        size: None,
        seen: true,
        flagged: false,
        answered: false,
        draft: false,
        has_attachments: None,
        raw: b"Message-ID: <retained@example.test>\r\nSubject: Retained\r\n\r\nCached content"
            .to_vec(),
        body_fetched: true,
    };
    db.save_discovered_messages(account, std::slice::from_ref(&message), false)
        .await
        .unwrap();
    let original: i64 = sqlx::query_scalar("SELECT id FROM messages WHERE folder_id=?")
        .bind(inbox)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    db.set_messages_pinned(&[original], true).await.unwrap();
    message.folder_path = "Archive".into();
    message.raw = db
        .cached_remote_projection_body(account, "Archive", "immutable-id")
        .await
        .unwrap()
        .unwrap();
    db.save_discovered_messages(account, std::slice::from_ref(&message), false)
        .await
        .unwrap();
    // В этот момент выход оставил бы две долговечные копии, включая старое
    // закрепление. Удалять прежнюю строку можно лишь после этой записи.
    assert!(
        db.get_message_for_display(original)
            .await
            .unwrap()
            .meta
            .pinned_at
            .is_some()
    );
    db.reconcile_exact_remote_projections(
        account,
        std::slice::from_ref(&message),
        &["immutable-id".into()],
        None,
        &[("Inbox".into(), vec![])],
    )
    .await
    .unwrap();
    let id: i64 = sqlx::query_scalar("SELECT id FROM messages WHERE folder_id=?")
        .bind(archive)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let result = db.get_message_for_display(id).await.unwrap();
    assert!(result.meta.pinned_at.is_some());
    assert!(
        result
            .body_text
            .as_deref()
            .is_some_and(|text| text.contains("Cached content"))
    );
    db.close().await;
}

const CACHED_JMAP_MIME: &[u8] = b"Message-ID: <shared-header@example.test>\r\n\
Auto-Submitted: auto-replied\r\nPrecedence: bulk\r\nReturn-Path: <>\r\n\
X-Auto-Response-Suppress: All\r\nReply-To: saved@example.test\r\n\
Subject: Original\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=part\r\n\r\n\
--part\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nCached content\r\n\
--part\r\nContent-Type: text/plain; name=notes.txt\r\n\
Content-Disposition: attachment; filename=notes.txt\r\n\r\nAttachment content\r\n--part--\r\n";

async fn cache_jmap_test_attachment(db: &Db, message_id: i64) -> (i64, String) {
    let reference = db.blobs.put(b"Attachment content").unwrap();
    let id = sqlx::query_scalar(
        "UPDATE attachments SET blob_ref=?, fetched=1 WHERE message_id=? AND filename='notes.txt' RETURNING id",
    ).bind(&reference).bind(message_id).fetch_one(&db.write_pool).await.unwrap();
    (id, reference)
}

async fn assert_jmap_offline_parts(db: &Db, message_id: i64, saved: &(i64, String)) {
    let (filename, _, bytes) = db.attachment_bytes(message_id, 0).await.unwrap();
    assert_eq!(filename, "notes.txt");
    assert!(String::from_utf8_lossy(&bytes).contains("Attachment content"));
    let row: (i64, String, bool) = sqlx::query_as(
        "SELECT id, blob_ref, fetched FROM attachments WHERE message_id=? AND filename='notes.txt'",
    )
    .bind(message_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row, (saved.0, saved.1.clone(), true));
    assert_eq!(db.blobs.get(&saved.1).unwrap(), b"Attachment content");
    let indexed: String = sqlx::query_scalar("SELECT body FROM messages_fts WHERE rowid=?")
        .bind(message_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(indexed.contains("Cached content"));
    let headers: (bool, String, String, bool, String, String) = sqlx::query_as(
        "SELECT silence_headers_known,auto_submitted,precedence,return_path_empty,
                auto_response_suppress,reply_to_addrs FROM messages WHERE id=?",
    )
    .bind(message_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(headers.0 && headers.3);
    assert_eq!(headers.1, "auto-replied");
    assert_eq!(headers.2, "bulk");
    assert!(headers.4.eq_ignore_ascii_case("all"));
    assert!(headers.5.contains("saved@example.test"));
}

#[tokio::test]
async fn jmap_traits_follow_the_oldest_confirmed_projection() {
    for (reconcile_folder, delete_folder) in [(false, false), (true, false), (false, true)] {
        let db = open_test_db("jmap-multiple-projection-traits").await;
        let account = seed_account(&db, "move@example.test").await;
        sqlx::query("UPDATE accounts SET backend_kind='jmap' WHERE id=?")
            .bind(account)
            .execute(&db.write_pool)
            .await
            .unwrap();
        let other_folder = seed_folder(&db, account, "Other", None).await;
        let source_folder = seed_folder(&db, account, "Source", None).await;
        let existing_folder = seed_folder(&db, account, "Existing", None).await;
        let new_folder = seed_folder(&db, account, "New", None).await;
        let mail = |folder: &str, remote: &str| DiscoveredMessage {
            received_at_ms: None,
            folder_path: folder.into(),
            uid: 7,
            uidvalidity: None,
            remote_id: Some(remote.into()),
            size: None,
            seen: true,
            flagged: false,
            answered: false,
            draft: false,
            has_attachments: None,
            body_fetched: folder == "Source",
            raw: if folder == "Source" {
                CACHED_JMAP_MIME.to_vec()
            } else {
                b"Message-ID: <shared-header@example.test>\r\nSubject: Test\r\n\r\nPreview".to_vec()
            },
        };
        db.save_discovered_messages(
            account,
            &[
                mail("Other", "different"),
                mail("Source", "same"),
                mail("Existing", "same"),
            ],
            false,
        )
        .await
        .unwrap();
        let id = |folder| {
            sqlx::query_scalar::<_, i64>("SELECT id FROM messages WHERE folder_id=?")
                .bind(folder)
                .fetch_one(&db.pool)
        };
        let source = id(source_folder).await.unwrap();
        let existing = id(existing_folder).await.unwrap();
        let other = id(other_folder).await.unwrap();
        let saved_attachment = cache_jmap_test_attachment(&db, source).await;
        db.set_messages_pinned(&[source], true).await.unwrap();
        let label = db.create_label("Перенос", "#224488").await.unwrap();
        db.toggle_message_label(source, label, true).await.unwrap();
        let task = db
            .save_message_task(&MessageTaskInput {
                message_id: source,
                start_at: None,
                due_at: Some("2030-01-01T10:00:00Z".into()),
                reminder_at: None,
            })
            .await
            .unwrap();

        let desired = [mail("Existing", "same"), mail("New", "same")];
        db.save_discovered_messages(account, &desired, false)
            .await
            .unwrap();
        let old_raw: String = sqlx::query_scalar("SELECT raw_blob_ref FROM messages WHERE id=?")
            .bind(existing)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        if delete_folder {
            db.delete_folder_local(source_folder).await.unwrap();
        } else if reconcile_folder {
            let active =
                ["Other", "Existing", "New"].map(|path| discovered_folder(path, path, None));
            assert_eq!(
                db.reconcile_discovered_folders(account, &active)
                    .await
                    .unwrap(),
                1
            );
        } else {
            assert_eq!(
                db.reconcile_exact_remote_projections(
                    account,
                    &desired,
                    &["same".into()],
                    None,
                    &[("Source".into(), vec![])],
                )
                .await
                .unwrap(),
                1
            );
        }
        let new = id(new_folder).await.unwrap();
        assert!(db.get_message_for_display(source).await.is_err());
        let restored = db.get_message_for_display(existing).await.unwrap();
        assert!(restored.meta.pinned_at.is_some());
        assert!(restored.body_fetched);
        assert!(restored.body_text.unwrap().contains("Cached content"));
        assert!(restored.meta.has_attachments);
        assert_jmap_offline_parts(&db, existing, &saved_attachment).await;
        assert!(!db.blobs.exists(&old_raw));
        assert_eq!(db.message_label_ids(existing).await.unwrap(), [label]);
        assert_eq!(
            db.get_message_task(existing).await.unwrap().unwrap().due_at,
            task.due_at
        );
        for id in [other, new] {
            assert!(
                db.get_message_for_display(id)
                    .await
                    .unwrap()
                    .meta
                    .pinned_at
                    .is_none()
            );
            assert!(db.message_label_ids(id).await.unwrap().is_empty());
            assert!(db.get_message_task(id).await.unwrap().is_none());
        }
        db.close().await;
    }
}

#[tokio::test]
async fn deleted_jmap_messages_do_not_transfer_traits_by_rfc_message_id() {
    for (reconcile_folder, delete_folder) in [(false, false), (true, false), (false, true)] {
        let db = open_test_db("jmap-delete-traits").await;
        let account = seed_account(&db, "delete@example.test").await;
        sqlx::query("UPDATE accounts SET backend_kind='jmap' WHERE id=?")
            .bind(account)
            .execute(&db.write_pool)
            .await
            .unwrap();
        let source_folder = seed_folder(&db, account, "Source", None).await;
        seed_folder(&db, account, "Remaining", None).await;
        let mail = |folder: &str, remote: &str, header: &str, uid| DiscoveredMessage {
            received_at_ms: None,
            folder_path: folder.into(),
            uid,
            uidvalidity: None,
            remote_id: Some(remote.into()),
            size: None,
            seen: true,
            flagged: false,
            answered: false,
            draft: false,
            has_attachments: None,
            body_fetched: true,
            raw: format!("Message-ID: <{header}@example.test>\r\nSubject: Test\r\n\r\nBody")
                .into_bytes(),
        };
        db.save_discovered_messages(
            account,
            &[
                mail("Source", "deleted-with-decoy", "shared-header", 7),
                mail("Source", "deleted-before-decoy", "reused-header", 8),
                mail("Remaining", "existing-unrelated", "shared-header", 7),
            ],
            false,
        )
        .await
        .unwrap();
        let sources: Vec<i64> = sqlx::query_scalar("SELECT id FROM messages WHERE folder_id=?")
            .bind(source_folder)
            .fetch_all(&db.pool)
            .await
            .unwrap();
        db.set_messages_pinned(&sources, true).await.unwrap();
        let label = db.create_label("Пометка", "#224488").await.unwrap();
        for id in &sources {
            db.toggle_message_label(*id, label, true).await.unwrap();
            db.save_message_task(&MessageTaskInput {
                message_id: *id,
                start_at: None,
                due_at: Some("2030-01-01T10:00:00Z".into()),
                reminder_at: None,
            })
            .await
            .unwrap();
        }

        if delete_folder {
            db.delete_folder_local(source_folder).await.unwrap();
        } else if reconcile_folder {
            assert_eq!(
                db.reconcile_discovered_folders(
                    account,
                    &[discovered_folder("Remaining", "Remaining", None)]
                )
                .await
                .unwrap(),
                1
            );
        } else {
            assert_eq!(
                db.reconcile_exact_remote_projections(
                    account,
                    &[],
                    &["deleted-with-decoy".into(), "deleted-before-decoy".into()],
                    None,
                    &[],
                )
                .await
                .unwrap(),
                2
            );
        }
        db.save_discovered_messages(
            account,
            &[mail("Remaining", "later-unrelated", "reused-header", 8)],
            false,
        )
        .await
        .unwrap();
        let survivors: Vec<i64> = sqlx::query_scalar("SELECT id FROM messages WHERE account_id=?")
            .bind(account)
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(survivors.len(), 2);
        for id in survivors {
            assert!(!sources.contains(&id));
            assert!(
                db.get_message_for_display(id)
                    .await
                    .unwrap()
                    .meta
                    .pinned_at
                    .is_none()
            );
            assert!(db.message_label_ids(id).await.unwrap().is_empty());
            assert!(db.get_message_task(id).await.unwrap().is_none());
        }
        db.close().await;
    }
}

#[tokio::test]
async fn acknowledged_jmap_move_keeps_mime_and_traits_on_the_exact_email() {
    #[derive(Clone, Copy)]
    enum Target {
        Unloaded,
        MetadataOnly,
        Full,
        Missing,
    }
    for mode in [
        Target::Unloaded,
        Target::MetadataOnly,
        Target::Full,
        Target::Missing,
    ] {
        let db = open_test_db("acknowledged-jmap-move").await;
        let account = seed_account(&db, "move-ack@example.test").await;
        sqlx::query("UPDATE accounts SET backend_kind='jmap' WHERE id=?")
            .bind(account)
            .execute(&db.write_pool)
            .await
            .unwrap();
        let source_folder = seed_folder(&db, account, "Source", None).await;
        let target_folder = seed_folder(&db, account, "Target", None).await;
        let mail = |folder: &str, remote: &str, uid, raw: &[u8]| DiscoveredMessage {
            received_at_ms: None,
            folder_path: folder.into(),
            uid,
            uidvalidity: None,
            remote_id: Some(remote.into()),
            size: None,
            seen: true,
            flagged: false,
            answered: false,
            draft: false,
            has_attachments: None,
            body_fetched: true,
            raw: raw.to_vec(),
        };
        db.save_discovered_messages(account, &[
            mail("Source", "our-email", 7, CACHED_JMAP_MIME),
            mail("Target", "unrelated-email", 7,
                b"Message-ID: <shared-header@example.test>\r\nSubject: Unrelated\r\n\r\nDifferent body"),
        ], false).await.unwrap();
        let source: i64 = sqlx::query_scalar("SELECT id FROM messages WHERE folder_id=?")
            .bind(source_folder)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let saved_attachment = cache_jmap_test_attachment(&db, source).await;
        let unrelated: i64 = sqlx::query_scalar("SELECT id FROM messages WHERE folder_id=?")
            .bind(target_folder)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let label = db.create_label("Перенос", "#224488").await.unwrap();
        db.set_messages_pinned(&[source], true).await.unwrap();
        db.toggle_message_label(source, label, true).await.unwrap();
        let task = db
            .save_message_task(&MessageTaskInput {
                message_id: source,
                start_at: None,
                due_at: Some("2030-01-01T10:00:00Z".into()),
                reminder_at: None,
            })
            .await
            .unwrap();
        let queued = db
            .queue_message_move(&[source], target_folder)
            .await
            .unwrap();
        let id = queued.operation_ids[0];
        sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now') WHERE id=?")
            .bind(id)
            .execute(&db.write_pool)
            .await
            .unwrap();
        let mut operation = None;
        for claimed in db.claim_outbox_operations(account, 10).await.unwrap() {
            if claimed.id == id {
                operation = Some(claimed);
            } else {
                db.complete_outbox_operation(&claimed).await.unwrap();
            }
        }
        let operation = operation.unwrap();

        let (expected_id, expected_folder, old_target_raw) = match mode {
            Target::Unloaded => (source, target_folder, None),
            Target::MetadataOnly | Target::Full => {
                let full = matches!(mode, Target::Full);
                let raw: &[u8] = if full {
                    b"Message-ID: <shared-header@example.test>\r\nSubject: Original\r\n\r\nExisting full content"
                } else {
                    b"Message-ID: <shared-header@example.test>\r\nSubject: Original\r\n\r\nMetadata preview"
                };
                let mut target = mail("Target", "our-email", 8, raw);
                target.body_fetched = full;
                target.seen = false;
                db.save_discovered_messages(account, &[target], false)
                    .await
                    .unwrap();
                let (destination, reference): (i64, String) = sqlx::query_as(
                    "SELECT id, raw_blob_ref FROM messages WHERE folder_id=? AND remote_id='our-email'",
                )
                .bind(target_folder)
                .fetch_one(&db.pool)
                .await
                .unwrap();
                (destination, target_folder, Some(reference))
            }
            Target::Missing => {
                db.delete_folder_local(target_folder).await.unwrap();
                (source, source_folder, None)
            }
        };
        db.complete_outbox_operation(&operation).await.unwrap();
        let remaining: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM messages WHERE account_id=? AND remote_id='our-email'",
        )
        .bind(account)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(remaining, [expected_id]);
        let moved = db.get_message_for_display(expected_id).await.unwrap();
        assert_eq!(moved.meta.folder_id, expected_folder);
        assert!(moved.meta.pinned_at.is_some());
        assert!(moved.body_fetched);
        assert_eq!(moved.meta.flags.seen, old_target_raw.is_none());
        let raw: String = sqlx::query_scalar("SELECT raw_blob_ref FROM messages WHERE id=?")
            .bind(expected_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        if matches!(mode, Target::Full) {
            assert!(moved.body_text.unwrap().contains("Existing full content"));
            assert!(moved.attachments.is_empty());
            assert_eq!(Some(raw), old_target_raw);
        } else {
            assert!(moved.body_text.unwrap().contains("Cached content"));
            assert_jmap_offline_parts(&db, expected_id, &saved_attachment).await;
            if let Some(old_target_raw) = old_target_raw {
                assert_ne!(raw, old_target_raw);
                assert!(!db.blobs.exists(&old_target_raw));
            }
        }
        assert_eq!(db.message_label_ids(expected_id).await.unwrap(), [label]);
        assert_eq!(
            db.get_message_task(expected_id)
                .await
                .unwrap()
                .unwrap()
                .due_at,
            task.due_at
        );
        if expected_folder == target_folder {
            assert_ne!(
                moved.meta.uid, 7,
                "UID другого письма уже занят в папке назначения"
            );
            assert!(
                db.get_message_for_display(unrelated)
                    .await
                    .unwrap()
                    .meta
                    .pinned_at
                    .is_none()
            );
            assert!(db.message_label_ids(unrelated).await.unwrap().is_empty());
            assert!(db.get_message_task(unrelated).await.unwrap().is_none());
        }
        let pending: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM outbox_ops WHERE id=?)")
                .bind(id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert!(!pending);
        db.close().await;
    }
}

#[tokio::test]
async fn acknowledged_jmap_move_rebinds_retrying_flags_and_preserves_local_state() {
    for seen_first in [true, false] {
        let db = open_test_db("acknowledged-jmap-move-flags").await;
        let account = seed_account(&db, "move-flags@example.test").await;
        sqlx::query("UPDATE accounts SET backend_kind='jmap' WHERE id=?")
            .bind(account)
            .execute(&db.write_pool)
            .await
            .unwrap();
        let source_folder = seed_folder(&db, account, "Source", None).await;
        let target_folder = seed_folder(&db, account, "Target", None).await;
        let mail = |folder: &str, uid| DiscoveredMessage {
            received_at_ms: None,
            folder_path: folder.into(),
            uid,
            uidvalidity: None,
            remote_id: Some("immutable-id".into()),
            size: None,
            seen: false,
            flagged: false,
            answered: false,
            draft: false,
            raw: CACHED_JMAP_MIME.to_vec(),
            body_fetched: true,
            has_attachments: None,
        };
        db.save_discovered_messages(account, &[mail("Source", 7), mail("Target", 8)], false)
            .await
            .unwrap();
        let id = |folder| {
            sqlx::query_scalar::<_, i64>("SELECT id FROM messages WHERE folder_id=?")
                .bind(folder)
                .fetch_one(&db.pool)
        };
        let source = id(source_folder).await.unwrap();
        let target = id(target_folder).await.unwrap();
        let queued = db
            .queue_message_move(&[source], target_folder)
            .await
            .unwrap();
        let move_id = queued.operation_ids[0];
        sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now') WHERE id=?")
            .bind(move_id)
            .execute(&db.write_pool)
            .await
            .unwrap();
        let operation = db
            .claim_outbox_operations(account, 1)
            .await
            .unwrap()
            .remove(0);
        if seen_first {
            db.mark_seen(source, true).await.unwrap();
            db.mark_flagged(target, true).await.unwrap();
        } else {
            db.mark_flagged(source, true).await.unwrap();
            db.mark_seen(target, true).await.unwrap();
        }
        let flag: i64 =
            sqlx::query_scalar("SELECT id FROM outbox_ops WHERE message_id=? AND op_kind='flag'")
                .bind(source)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        db.fail_outbox_operation(flag, "Временный отказ")
            .await
            .unwrap();
        db.complete_outbox_operation(&operation).await.unwrap();
        let pending: (i64, i64, String, i64, String) = sqlx::query_as(
            "SELECT id,message_id,status,attempts,payload FROM outbox_ops WHERE id=?",
        )
        .bind(flag)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            (pending.0, pending.1, pending.2.as_str(), pending.3),
            (flag, target, "retry", 1)
        );
        let payload: serde_json::Value = serde_json::from_str(&pending.4).unwrap();
        assert_eq!(payload["message_id"], target);
        assert_eq!(payload["folder_path"], "Target");
        assert_eq!(payload["remote_id"], "immutable-id");
        assert_eq!(payload["uid"], 8);
        assert_eq!(payload["seen"], seen_first);
        assert_eq!(payload["flagged"], !seen_first);
        assert_eq!(payload["sets_seen"], seen_first);
        assert_eq!(payload["sets_flagged"], !seen_first);
        let pending_move: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM outbox_ops WHERE id=?)")
                .bind(move_id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert!(!pending_move);
        assert!(db.get_message_for_display(source).await.is_err());
        let flags = db.get_message_for_display(target).await.unwrap().meta.flags;
        assert!(flags.seen && flags.flagged);

        // Устаревший ответ сервера приходит раньше повтора пользовательских пометок.
        db.save_discovered_messages(account, &[mail("Target", 8)], false)
            .await
            .unwrap();
        let flags = db.get_message_for_display(target).await.unwrap().meta.flags;
        assert!(flags.seen && flags.flagged);
        // Следующее действие над B объединяет незавершённые намерения обеих копий.
        db.mark_seen(target, true).await.unwrap();
        let coalesced: Vec<String> = sqlx::query_scalar(
            "SELECT payload FROM outbox_ops WHERE message_id=? AND op_kind='flag'",
        )
        .bind(target)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(coalesced.len(), 1);
        let payload: serde_json::Value = serde_json::from_str(&coalesced[0]).unwrap();
        assert_eq!(payload["sets_seen"], true);
        assert_eq!(payload["sets_flagged"], true);
        assert_eq!(payload["flagged"], true);
        db.close().await;
    }
}

#[derive(Clone, Copy)]
enum DeferredJmapFlagState {
    Retry,
    ProcessingRetry,
    ProcessingAck,
    Failed,
}

#[tokio::test]
async fn deleted_jmap_folder_defers_traits_to_the_first_exact_email_in_the_same_account() {
    for mode in [
        DeferredJmapFlagState::Retry,
        DeferredJmapFlagState::ProcessingRetry,
        DeferredJmapFlagState::ProcessingAck,
        DeferredJmapFlagState::Failed,
    ] {
        check_deferred_jmap_flags(mode).await;
    }
}

async fn check_deferred_jmap_flags(mode: DeferredJmapFlagState) {
    let db = open_test_db("deleted-jmap-folder-deferred-traits").await;
    let account = seed_account(&db, "folder-delete@example.test").await;
    let other_account = seed_account(&db, "other-folder-delete@example.test").await;
    sqlx::query("UPDATE accounts SET backend_kind='jmap' WHERE id IN (?, ?)")
        .bind(account)
        .bind(other_account)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let source_folder = seed_folder(&db, account, "Source", None).await;
    let existing_folder = seed_folder(&db, account, "Existing", None).await;
    let other_folder = seed_folder(&db, other_account, "Other", None).await;
    let mail = |folder: &str, remote: &str, uid| DiscoveredMessage {
        received_at_ms: None,
        folder_path: folder.into(),
        uid,
        uidvalidity: None,
        remote_id: Some(remote.into()),
        size: None,
        seen: false,
        flagged: false,
        answered: false,
        draft: false,
        raw: CACHED_JMAP_MIME.to_vec(),
        body_fetched: true,
        has_attachments: None,
    };
    db.save_discovered_messages(
        account,
        &[mail("Source", "exact", 7), mail("Existing", "other-id", 7)],
        false,
    )
    .await
    .unwrap();
    let id = |folder| {
        sqlx::query_scalar::<_, i64>("SELECT id FROM messages WHERE folder_id=?")
            .bind(folder)
            .fetch_one(&db.pool)
    };
    let source = id(source_folder).await.unwrap();
    let unrelated = id(existing_folder).await.unwrap();
    let label = db.create_label("Важно", "#224488").await.unwrap();
    db.set_messages_pinned(&[source], true).await.unwrap();
    db.toggle_message_label(source, label, true).await.unwrap();
    let task = db
        .save_message_task(&MessageTaskInput {
            message_id: source,
            start_at: None,
            due_at: Some("2030-01-01T10:00:00Z".into()),
            reminder_at: None,
        })
        .await
        .unwrap();
    db.mark_seen(source, true).await.unwrap();
    let flag: i64 =
        sqlx::query_scalar("SELECT id FROM outbox_ops WHERE message_id=? AND op_kind='flag'")
            .bind(source)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let retry_at = "2000-01-01 10:00:00";
    let acquired = match mode {
        DeferredJmapFlagState::Retry => {
            db.fail_outbox_operation(flag, "Временный отказ")
                .await
                .unwrap();
            sqlx::query("UPDATE outbox_ops SET next_attempt_at=? WHERE id=?")
                .bind(retry_at)
                .bind(flag)
                .execute(&db.write_pool)
                .await
                .unwrap();
            None
        }
        DeferredJmapFlagState::ProcessingRetry | DeferredJmapFlagState::ProcessingAck => Some(
            db.claim_outbox_operations(account, 1)
                .await
                .unwrap()
                .remove(0),
        ),
        DeferredJmapFlagState::Failed => {
            db.reject_outbox_operation(flag, "Отказ сервера")
                .await
                .unwrap();
            None
        }
    };
    let flag_state = || {
        sqlx::query_as::<_, (Option<i64>, String, i64, Option<String>)>(
            "SELECT message_id,status,attempts,next_attempt_at FROM outbox_ops WHERE id=?",
        )
        .bind(flag)
        .fetch_optional(&db.pool)
    };
    let mut previous = flag_state().await.unwrap().unwrap();
    assert_eq!(previous.0, Some(source));
    db.delete_folder_local(source_folder).await.unwrap();
    previous.0 = None;
    assert_eq!(flag_state().await.unwrap(), Some(previous));
    assert!(db.get_message_for_display(source).await.is_err());

    if acquired.is_some() {
        // Сервер ещё не ответил, а срок захвата уже истёк.
        sqlx::query("UPDATE outbox_ops SET next_attempt_at=? WHERE id=?")
            .bind(retry_at)
            .bind(flag)
            .execute(&db.write_pool)
            .await
            .unwrap();
    }
    assert!(!db.has_ready_mail_actions(account).await.unwrap());
    assert!(
        db.claim_outbox_operations(account, 10)
            .await
            .unwrap()
            .is_empty()
    );

    match mode {
        DeferredJmapFlagState::ProcessingRetry => db
            .fail_outbox_operation(flag, "Обрыв после удаления папки")
            .await
            .unwrap(),
        DeferredJmapFlagState::ProcessingAck => db
            .complete_outbox_operation(&acquired.unwrap())
            .await
            .unwrap(),
        DeferredJmapFlagState::Retry | DeferredJmapFlagState::Failed => {}
    }
    let parked = flag_state().await.unwrap();
    let expected_status = match mode {
        DeferredJmapFlagState::Retry | DeferredJmapFlagState::ProcessingRetry => Some("retry"),
        DeferredJmapFlagState::ProcessingAck => None,
        DeferredJmapFlagState::Failed => Some("failed"),
    };
    assert_eq!(
        parked.as_ref().map(|(_, status, _, _)| status.as_str()),
        expected_status
    );
    assert!(!db.has_ready_mail_actions(account).await.unwrap());

    db.save_discovered_messages(other_account, &[mail("Other", "exact", 7)], false)
        .await
        .unwrap();
    let foreign = id(other_folder).await.unwrap();
    let target_folder = seed_folder(&db, account, "Target", None).await;
    let mut destination = mail("Target", "exact", 7);
    if matches!(mode, DeferredJmapFlagState::ProcessingAck) {
        destination.seen = true;
        destination.flagged = true;
    }
    db.save_discovered_messages(account, &[destination], false)
        .await
        .unwrap();
    let target = id(target_folder).await.unwrap();
    assert!(
        db.get_message_for_display(target)
            .await
            .unwrap()
            .meta
            .pinned_at
            .is_some()
    );
    assert_eq!(db.message_label_ids(target).await.unwrap(), [label]);
    assert_eq!(
        db.get_message_task(target).await.unwrap().unwrap().due_at,
        task.due_at
    );

    let restored = db.get_message_task(target).await.unwrap().unwrap();
    assert_eq!(restored.state, "active");
    let flags = db.get_message_for_display(target).await.unwrap().meta.flags;
    assert!(flags.seen && flags.flagged);
    let restored_state = parked
        .map(|(_, status, attempts, next_attempt)| (Some(target), status, attempts, next_attempt));
    assert_eq!(flag_state().await.unwrap(), restored_state);
    if restored_state.is_some() {
        let payload: String = sqlx::query_scalar("SELECT payload FROM outbox_ops WHERE id=?")
            .bind(flag)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["remote_id"], "exact");
        assert_eq!(payload["folder_path"], "Target");
        assert_eq!(payload["message_id"], target);
        assert_eq!(payload["sets_seen"], true);
        assert_eq!(payload["sets_flagged"], true);
        assert!(payload.get("awaiting_jmap_projection").is_none());
    }
    let another_folder = seed_folder(&db, account, "Another", None).await;
    db.save_discovered_messages(account, &[mail("Another", "exact", 7)], false)
        .await
        .unwrap();
    let another = id(another_folder).await.unwrap();
    for id in [unrelated, foreign, another] {
        assert!(
            db.get_message_for_display(id)
                .await
                .unwrap()
                .meta
                .pinned_at
                .is_none()
        );
        assert!(db.message_label_ids(id).await.unwrap().is_empty());
        assert!(db.get_message_task(id).await.unwrap().is_none());
    }
    if matches!(mode, DeferredJmapFlagState::ProcessingRetry) {
        sqlx::query("UPDATE outbox_ops SET next_attempt_at=? WHERE id=?")
            .bind(retry_at)
            .bind(flag)
            .execute(&db.write_pool)
            .await
            .unwrap();
    }
    let replay = db.claim_outbox_operations(account, 10).await.unwrap();
    if matches!(
        mode,
        DeferredJmapFlagState::Retry | DeferredJmapFlagState::ProcessingRetry
    ) {
        assert_eq!(
            replay
                .iter()
                .map(|operation| operation.id)
                .collect::<Vec<_>>(),
            [flag]
        );
        assert_eq!(replay[0].message_id, Some(target));
    } else {
        assert!(replay.is_empty());
    }
    db.close().await;
}

#[tokio::test]
async fn expired_jmap_traits_do_not_delete_another_flags_reused_outbox_id() {
    for (restore_expired, different_account) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        check_expired_jmap_flag_owner(restore_expired, different_account).await;
    }
}

async fn check_expired_jmap_flag_owner(restore_expired: bool, different_account: bool) {
    let db = open_test_db("expired-jmap-outbox-id").await;
    let old_account = seed_account(&db, "old-flag@example.test").await;
    let new_account = if different_account {
        seed_account(&db, "new-flag@example.test").await
    } else {
        old_account
    };
    sqlx::query("UPDATE accounts SET backend_kind='jmap' WHERE id IN (?, ?)")
        .bind(old_account)
        .bind(new_account)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let old_folder = seed_folder(&db, old_account, "Old", None).await;
    let new_folder = seed_folder(&db, new_account, "New", None).await;
    let mail = |folder: &str, remote: &str| DiscoveredMessage {
        received_at_ms: None,
        folder_path: folder.into(),
        uid: 7,
        uidvalidity: None,
        remote_id: Some(remote.into()),
        size: None,
        seen: false,
        flagged: false,
        answered: false,
        draft: false,
        raw: CACHED_JMAP_MIME.to_vec(),
        body_fetched: true,
        has_attachments: None,
    };
    let message_id = |folder| {
        sqlx::query_scalar::<_, i64>("SELECT id FROM messages WHERE folder_id=?")
            .bind(folder)
            .fetch_one(&db.pool)
    };
    db.save_discovered_messages(old_account, &[mail("Old", "email-a")], false)
        .await
        .unwrap();
    db.mark_seen(message_id(old_folder).await.unwrap(), true)
        .await
        .unwrap();
    let captured = db
        .claim_outbox_operations(old_account, 1)
        .await
        .unwrap()
        .remove(0);
    db.delete_folder_local(old_folder).await.unwrap();
    let old_key: String =
        sqlx::query_scalar("SELECT key FROM storage_meta WHERE key LIKE 'jmap_message_traits:%'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    db.complete_outbox_operation(&captured).await.unwrap();

    // В другом ящике используем тот же серверный ID, в том же ящике другой.
    let new_remote_id = if different_account {
        "email-a"
    } else {
        "email-b"
    };
    db.save_discovered_messages(new_account, &[mail("New", new_remote_id)], false)
        .await
        .unwrap();
    let new_message = message_id(new_folder).await.unwrap();
    db.mark_flagged(new_message, true).await.unwrap();
    let reused: i64 = sqlx::query_scalar("SELECT id FROM outbox_ops WHERE message_id=?")
        .bind(new_message)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        reused, captured.id,
        "SQLite повторно выдал освобождённый ID"
    );
    db.fail_outbox_operation(reused, "Временный отказ")
        .await
        .unwrap();
    db.delete_folder_local(new_folder).await.unwrap();
    let parked = || {
        sqlx::query_as::<_, (i64, Option<i64>, String, i64, Option<String>, String)>(
        "SELECT account_id,message_id,status,attempts,next_attempt_at,payload FROM outbox_ops WHERE id=?",
    ).bind(reused).fetch_one(&db.pool)
    };
    let expected = parked().await.unwrap();
    assert_eq!(
        (expected.0, expected.1, expected.2.as_str()),
        (new_account, None, "retry")
    );

    sqlx::query("UPDATE storage_meta SET value=json_set(value,'$.saved_at','2000-01-01 10:00:00') WHERE key=?")
        .bind(&old_key).execute(&db.write_pool).await.unwrap();
    if restore_expired {
        seed_folder(&db, old_account, "Expired", None).await;
        db.save_discovered_messages(old_account, &[mail("Expired", "email-a")], false)
            .await
            .unwrap();
    } else {
        db.purge_completed_message_tasks().await.unwrap();
    }
    let expired: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM storage_meta WHERE key=?)")
        .bind(&old_key)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(!expired);
    assert_eq!(parked().await.unwrap(), expected);

    let destination = seed_folder(&db, new_account, "Destination", None).await;
    db.save_discovered_messages(new_account, &[mail("Destination", new_remote_id)], false)
        .await
        .unwrap();
    let restored = parked().await.unwrap();
    assert_eq!(
        (restored.0, restored.1, restored.2, restored.3, restored.4),
        (
            expected.0,
            Some(message_id(destination).await.unwrap()),
            expected.2,
            expected.3,
            expected.4
        )
    );
    let payload: serde_json::Value = serde_json::from_str(&restored.5).unwrap();
    assert_eq!(payload["remote_id"], new_remote_id);
    assert_eq!(payload["folder_path"], "Destination");
    assert!(payload.get("awaiting_jmap_projection").is_none());
    db.close().await;
}

#[tokio::test]
async fn successful_jmap_flag_replaces_only_the_repeated_failed_intent() {
    for keep_failed_read in [false, true] {
        let db = open_test_db("superseded-jmap-flag").await;
        let account = seed_account(&db, "superseded-flag@example.test").await;
        sqlx::query("UPDATE accounts SET backend_kind='jmap' WHERE id=?")
            .bind(account)
            .execute(&db.write_pool)
            .await
            .unwrap();
        let old_folder = seed_folder(&db, account, "Old", None).await;
        let new_folder = seed_folder(&db, account, "New", None).await;
        let decoy_folder = seed_folder(&db, account, "Decoy", None).await;
        let mail = |folder: &str, remote: &str, flagged| DiscoveredMessage {
            received_at_ms: None,
            folder_path: folder.into(),
            uid: 7,
            uidvalidity: None,
            remote_id: Some(remote.into()),
            size: None,
            seen: false,
            flagged,
            answered: false,
            draft: false,
            raw: CACHED_JMAP_MIME.to_vec(),
            body_fetched: true,
            has_attachments: None,
        };
        let message = |folder| {
            sqlx::query_scalar::<_, i64>("SELECT id FROM messages WHERE folder_id=?")
                .bind(folder)
                .fetch_one(&db.pool)
        };
        let flag_id = |message| {
            sqlx::query_scalar::<_, i64>(
                "SELECT id FROM outbox_ops WHERE message_id=? AND op_kind='flag'",
            )
            .bind(message)
            .fetch_one(&db.pool)
        };
        db.save_discovered_messages(
            account,
            &[
                mail("Old", "exact", false),
                mail("New", "exact", true),
                mail("Decoy", "different", false),
            ],
            false,
        )
        .await
        .unwrap();
        let old_message = message(old_folder).await.unwrap();
        let new_message = message(new_folder).await.unwrap();
        let decoy_message = message(decoy_folder).await.unwrap();
        if keep_failed_read {
            db.mark_seen(old_message, true).await.unwrap();
        }
        db.mark_flagged(old_message, true).await.unwrap();
        let old_flag = flag_id(old_message).await.unwrap();
        db.reject_outbox_operation(old_flag, "Звёздочка отклонена")
            .await
            .unwrap();
        db.mark_flagged(decoy_message, true).await.unwrap();
        let decoy_flag = flag_id(decoy_message).await.unwrap();
        db.reject_outbox_operation(decoy_flag, "Отказ для другого письма")
            .await
            .unwrap();

        db.mark_flagged(new_message, false).await.unwrap();
        let replacement = db
            .claim_outbox_operations(account, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(replacement.message_id, Some(new_message));
        db.complete_outbox_operation(&replacement).await.unwrap();
        let failed_old: Option<String> =
            sqlx::query_scalar("SELECT payload FROM outbox_ops WHERE id=? AND status='failed'")
                .bind(old_flag)
                .fetch_optional(&db.pool)
                .await
                .unwrap();
        assert_eq!(failed_old.is_some(), keep_failed_read);
        if let Some(payload) = failed_old {
            let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(payload["sets_seen"], true);
            assert_eq!(payload["sets_flagged"], false);
        }
        let untouched: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM outbox_ops WHERE id=? AND status='failed' AND json_extract(payload,'$.sets_flagged')=1)")
            .bind(decoy_flag).fetch_one(&db.pool).await.unwrap();
        assert!(untouched);

        db.delete_folder_local(old_folder).await.unwrap();
        assert!(
            !db.get_message_for_display(new_message)
                .await
                .unwrap()
                .meta
                .flags
                .flagged
        );
        db.delete_folder_local(new_folder).await.unwrap();
        let returned = seed_folder(&db, account, "Returned", None).await;
        db.save_discovered_messages(account, &[mail("Returned", "exact", false)], false)
            .await
            .unwrap();
        let returned = message(returned).await.unwrap();
        let flags = db
            .get_message_for_display(returned)
            .await
            .unwrap()
            .meta
            .flags;
        assert!(!flags.flagged);
        assert_eq!(flags.seen, keep_failed_read);
        db.close().await;
    }
}

#[tokio::test]
async fn cache_policy_counts_a_gmail_message_once_and_limits_background_folders() {
    let db = open_test_db("cache-policy-folders").await;
    let account = seed_account(&db, "cache@example.test").await;
    sqlx::query("UPDATE accounts SET provider='gmail' WHERE id=?")
        .bind(account)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let inbox = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let label = seed_folder(&db, account, "Projects", None).await;
    let archive = seed_folder(&db, account, "Archive", Some("archive")).await;
    let insert =
        |folder, uid, remote_id, size| {
            sqlx::query_scalar::<_, i64>(
        "INSERT INTO messages(account_id, folder_id, uid, remote_id, date, size, body_fetched)
         VALUES(?, ?, ?, ?, datetime('now'), ?, 0) RETURNING id",
    ).bind(account).bind(folder).bind(uid).bind(remote_id).bind(size)
        };
    let id = insert(inbox, 1, "same", 100)
        .fetch_one(&db.write_pool)
        .await
        .unwrap();
    let duplicate = insert(label, 1, "same", 100)
        .fetch_one(&db.write_pool)
        .await
        .unwrap();
    let large = db
        .account_cache_status(account, 90)
        .await
        .unwrap()
        .prefetch_max_bytes
        + 1;
    insert(label, 2, "large", large)
        .fetch_one(&db.write_pool)
        .await
        .unwrap();
    insert(archive, 2, "elsewhere", 10)
        .fetch_one(&db.write_pool)
        .await
        .unwrap();
    db.set_account_cache_folders(account, Some(vec![inbox, label]))
        .await
        .unwrap();
    db.store_fetched_raw(
        &db.message_fetch_locator(id).await.unwrap().unwrap(),
        b"Body".to_vec(),
    )
    .await
    .unwrap();
    assert!(
        db.message_fetch_locator(duplicate)
            .await
            .unwrap()
            .unwrap()
            .body_fetched
    );
    let status = db.account_cache_status(account, 90).await.unwrap();
    assert_eq!(status.known_messages, 2);
    assert_eq!(status.downloaded_messages, 1);
    assert_eq!(status.estimated_message_bytes, 100);
    assert_eq!(status.large_missing_messages, 1);
    assert!(
        db.messages_missing_body(
            account,
            90,
            large - 1,
            50,
            &[],
            status.folder_ids.as_deref()
        )
        .await
        .unwrap()
        .is_empty()
    );
    db.close().await;
}

#[tokio::test]
async fn local_message_display_does_not_wait_for_the_writer() {
    let db = open_test_db("display-with-writer").await;
    let account = seed_account(&db, "display@example.test").await;
    seed_folder(&db, account, "INBOX", Some("inbox")).await;
    db.save_discovered_messages(
        account,
        &[DiscoveredMessage {
            received_at_ms: None,
            folder_path: "INBOX".into(),
            uid: 7,
            uidvalidity: None,
            remote_id: None,
            size: None,
            seen: true,
            flagged: false,
            answered: false,
            draft: false,
            raw: b"Subject: Local letter\r\n\r\nText already on disk".to_vec(),
            body_fetched: true,
            has_attachments: None,
        }],
        false,
    )
    .await
    .unwrap();
    let id = sqlx::query_scalar("SELECT id FROM messages")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let writer = db.begin_write().await.unwrap();
    let displayed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        db.get_message_for_display(id),
    )
    .await
    .expect("письмо должно читаться при занятом писателе")
    .unwrap();
    assert_eq!(displayed.body_text.as_deref(), Some("Text already on disk"));
    writer.commit().await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn remote_ids_with_the_same_uid_keep_separate_cached_bodies() {
    let db = open_test_db("remote-id-collision").await;
    let account = seed_account(&db, "ids@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let message = |id: &str, body_fetched| DiscoveredMessage {
        received_at_ms: None,
        folder_path: "INBOX".into(),
        uid: 37,
        uidvalidity: None,
        remote_id: Some(id.into()),
        size: None,
        seen: false,
        flagged: false,
        answered: false,
        draft: false,
        raw: format!("Subject: {id}\r\nMessage-ID: <{id}@example.test>\r\n\r\nBody for {id}\r\n")
            .into_bytes(),
        body_fetched,
        has_attachments: None,
    };
    db.save_discovered_messages(
        account,
        &[message("original", true), message("other", false)],
        false,
    )
    .await
    .unwrap();
    let rows:Vec<(String,String,bool,String)>=sqlx::query_as(
        "SELECT remote_id,subject,body_fetched,raw_blob_ref FROM messages WHERE folder_id=? ORDER BY remote_id",
    ).bind(folder).fetch_all(&db.pool).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (&rows[0].0, &rows[0].1, rows[0].2),
        (&"original".to_owned(), &"original".to_owned(), true)
    );
    assert_eq!(
        (&rows[1].0, &rows[1].1, rows[1].2),
        (&"other".to_owned(), &"other".to_owned(), false)
    );
    assert_ne!(rows[0].3, rows[1].3);
    db.close().await;
}

#[tokio::test]
async fn folder_refresh_recalculates_parents_for_existing_rows() {
    let db: TestDb = open_test_db("repo-folder-parents").await;
    let account = seed_account(&db, "repo@example.test").await;
    let other = seed_account(&db, "other@example.test").await;
    seed_folder(&db, other, "Trash", Some("trash")).await;
    let child_id = seed_folder(&db, account, "Trash|pending", None).await;
    let mut child = DiscoveredFolder {
        remote_path: "Trash|pending".into(),
        display_name: "pending".into(),
        role: None,
        role_inferred: false,
        counts_known: true,
        parent_remote_path: Some("Trash".into()),
        unread_count: 0,
        total_count: 0,
        uidvalidity: None,
        uidnext: None,
        highestmodseq: None,
        sync_token: None,
    };
    db.save_discovered_folders(account, std::slice::from_ref(&child))
        .await
        .unwrap();
    assert_eq!(db.folder(child_id).await.unwrap().parent_id, None);

    let parent = DiscoveredFolder {
        remote_path: "Trash".into(),
        display_name: "Trash".into(),
        role: Some(FolderRole::Trash),
        parent_remote_path: None,
        ..child.clone()
    };
    db.save_discovered_folders(account, &[child.clone(), parent])
        .await
        .unwrap();
    let parent_id = db
        .list_folders(account)
        .await
        .unwrap()
        .into_iter()
        .find(|folder| folder.remote_path == "Trash")
        .unwrap()
        .id;
    let saved_child = db.folder(child_id).await.unwrap();
    assert_eq!(saved_child.parent_id, Some(parent_id));
    assert_eq!(saved_child.display_name, "pending");

    child.parent_remote_path = None;
    db.save_discovered_folders(account, &[child]).await.unwrap();
    assert_eq!(db.folder(child_id).await.unwrap().parent_id, None);
}

async fn seed_message(db: &Db, account_id: i64, folder_id: i64, uid: i64, subject: &str) -> i64 {
    sqlx::query_as::<_, (i64,)>(
        "INSERT INTO messages(account_id, folder_id, uid, from_addr, subject, preview, date, size)
         VALUES(?, ?, ?, 'boss@example.test', ?, 'предпросмотр', datetime('now'), 100)
         RETURNING id",
    )
    .bind(account_id)
    .bind(folder_id)
    .bind(uid)
    .bind(subject)
    .fetch_one(&db.write_pool)
    .await
    .expect("сохранить письмо")
    .0
}

fn discovered_folder(path: &str, name: &str, parent: Option<&str>) -> DiscoveredFolder {
    DiscoveredFolder {
        remote_path: path.into(),
        display_name: name.into(),
        role: None,
        role_inferred: false,
        counts_known: true,
        parent_remote_path: parent.map(str::to_owned),
        unread_count: 0,
        total_count: 0,
        uidvalidity: None,
        uidnext: None,
        highestmodseq: None,
        sync_token: None,
    }
}

#[tokio::test]
async fn missing_parent_does_not_remove_a_discovered_child_or_its_message() {
    for save_before_reconcile in [true, false] {
        let db = open_test_db("repo-missing-folder-parent").await;
        let account = seed_account(&db, "repo@example.test").await;
        let parent = discovered_folder("Work", "Work", None);
        let child = discovered_folder("Work|Reports", "Reports", Some("Work"));
        db.save_discovered_folders(account, &[child.clone(), parent])
            .await
            .unwrap();
        let original = db
            .list_folders(account)
            .await
            .unwrap()
            .into_iter()
            .find(|folder| folder.remote_path == child.remote_path)
            .unwrap();
        assert!(original.parent_id.is_some());
        let message_id = seed_message(&db, account, original.id, 1, "Report").await;

        let updated = [child];
        if save_before_reconcile {
            db.save_discovered_folders(account, &updated).await.unwrap();
            assert_eq!(db.folder(original.id).await.unwrap().parent_id, None);
        }
        assert_eq!(
            db.reconcile_discovered_folders(account, &updated)
                .await
                .unwrap(),
            1
        );

        let remaining = db.list_folders(account).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, original.id);
        assert_eq!(remaining[0].parent_id, None);
        let folder_id: i64 = sqlx::query_scalar("SELECT folder_id FROM messages WHERE id=?")
            .bind(message_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(folder_id, original.id);
    }
}

#[tokio::test]
async fn legacy_role_unrelated_to_folder_name_survives_discovery() {
    let db = open_test_db("repo-manual-legacy-role").await;
    let account = seed_account(&db, "repo@example.test").await;
    let id = seed_folder(&db, account, "Work|Outgoing", Some("sent")).await;
    sqlx::query("UPDATE folders SET display_name='Outgoing',role_source='legacy' WHERE id=?")
        .bind(id)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let inferred_id = seed_folder(&db, account, "Work|Trash", Some("trash")).await;
    sqlx::query("UPDATE folders SET display_name='Old name',role_source='legacy' WHERE id=?")
        .bind(inferred_id)
        .execute(&db.write_pool)
        .await
        .unwrap();
    let folders = [
        discovered_folder("Work", "Work", None),
        discovered_folder("Work|Outgoing", "Outgoing", Some("Work")),
        discovered_folder("Work|Trash", "Old name", Some("Work")),
    ];
    db.save_discovered_folders(account, &folders).await.unwrap();
    assert_eq!(db.folder(id).await.unwrap().role, Some(FolderRole::Sent));
    let source: String = sqlx::query_scalar("SELECT role_source FROM folders WHERE id=?")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(source, "user");
    assert_eq!(db.folder(inferred_id).await.unwrap().role, None);
}

#[tokio::test]
async fn changed_spelling_of_imap_inbox_retains_the_original_folder() {
    let db = open_test_db("repo-rename-inbox-case").await;
    let account = seed_account(&db, "repo@example.test").await;
    let id = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    db.set_folder_role(account, "inbox", Some(id))
        .await
        .unwrap();
    let message_id = seed_message(&db, account, id, 1, "Report").await;
    let folders = [discovered_folder("Inbox", "Inbox", None)];
    db.save_discovered_folders(account, &folders).await.unwrap();
    assert_eq!(
        db.reconcile_discovered_folders(account, &folders)
            .await
            .unwrap(),
        0
    );
    assert_eq!(db.folder(id).await.unwrap().remote_path, "Inbox");
    assert_eq!(db.folder(id).await.unwrap().role, Some(FolderRole::Inbox));
    assert_eq!(db.get_message(message_id).await.unwrap().meta.folder_id, id);
}

#[tokio::test]
async fn inbox_parent_matches_ignoring_case_but_other_parents_do_not() {
    let db = open_test_db("repo-folder-inbox-parent").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folders = [
        discovered_folder("INBOX", "Inbox", None),
        discovered_folder("Inbox.Sent", "Sent", Some("Inbox")),
        discovered_folder("Work", "Work", None),
        discovered_folder("work.Reports", "Reports", Some("work")),
    ];
    db.save_discovered_folders(account, &folders).await.unwrap();
    let stored = db.list_folders(account).await.unwrap();
    let get = |path| {
        stored
            .iter()
            .find(|folder| folder.remote_path == path)
            .unwrap()
    };
    assert_eq!(get("Inbox.Sent").parent_id, Some(get("INBOX").id));
    assert_eq!(get("work.Reports").parent_id, None);
}

#[tokio::test]
async fn deleting_parent_locally_preserves_child_and_its_mail() {
    let db = open_test_db("repo-delete-folder-parent").await;
    let account = seed_account(&db, "repo@example.test").await;
    let parent = discovered_folder("Work", "Work", None);
    let child = discovered_folder("Work|Reports", "Reports", Some("Work"));
    db.save_discovered_folders(account, &[parent, child])
        .await
        .unwrap();
    let stored = db.list_folders(account).await.unwrap();
    let child = stored
        .iter()
        .find(|folder| folder.remote_path == "Work|Reports")
        .unwrap();
    let message_id = seed_message(&db, account, child.id, 1, "Report").await;
    db.delete_folder_local(child.parent_id.unwrap())
        .await
        .unwrap();
    assert_eq!(db.folder(child.id).await.unwrap().parent_id, None);
    assert_eq!(
        db.get_message(message_id).await.unwrap().meta.folder_id,
        child.id
    );
}

#[tokio::test]
async fn folder_reconciliation_keeps_a_file_shared_by_surviving_mail() {
    let db = open_test_db("repo-shared-folder-file").await;
    let account = seed_account(&db, "repo@example.test").await;
    let keep = discovered_folder("Keep", "Keep", None);
    let drop = discovered_folder("Drop", "Drop", None);
    db.save_discovered_folders(account, &[keep.clone(), drop])
        .await
        .unwrap();
    let reference = db.blobs.put(b"Subject: shared\r\n\r\nShared body").unwrap();
    for folder in db.list_folders(account).await.unwrap() {
        let id = seed_message(&db, account, folder.id, 1, "Report").await;
        sqlx::query("UPDATE messages SET raw_blob_ref=?,body_fetched=1 WHERE id=?")
            .bind(&reference)
            .bind(id)
            .execute(&db.write_pool)
            .await
            .unwrap();
    }
    db.reconcile_discovered_folders(account, &[keep])
        .await
        .unwrap();
    let (_, missing) = db.garbage_collect_blobs().await.unwrap();
    assert!(missing.is_empty());
    assert!(db.blobs.exists(&reference));
}

#[tokio::test]
async fn missing_message_file_is_reported_even_after_the_body_was_cached() {
    let db = open_test_db("repo-missing-cached-body").await;
    let account = seed_account(&db, "repo@example.test").await;
    let inbox = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let message = seed_message(&db, account, inbox, 1, "Report").await;
    let reference = db
        .blobs
        .put(b"Subject: Report\r\n\r\nComplete report")
        .unwrap();
    sqlx::query("UPDATE messages SET raw_blob_ref=?,body_fetched=1 WHERE id=?")
        .bind(&reference)
        .bind(message)
        .execute(&db.write_pool)
        .await
        .unwrap();
    assert!(db.get_message(message).await.unwrap().body_fetched);
    db.blobs.remove(&reference).unwrap();

    let unloaded = db.get_message(message).await.unwrap();
    assert!(!unloaded.body_fetched);
    assert_eq!(
        unloaded.body_text.as_deref().map(str::trim),
        Some("Complete report")
    );
    assert_eq!(unloaded.meta.subject, "Report");
}

#[tokio::test]
async fn group_actions_queue_surviving_messages_and_count_missing_ones() {
    let db = open_test_db("repo-missing-group-action").await;
    let account = seed_account(&db, "repo@example.test").await;
    let inbox = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let trash = seed_folder(&db, account, "Trash", Some("trash")).await;
    let first = seed_message(&db, account, inbox, 1, "First").await;
    let second = seed_message(&db, account, inbox, 2, "Second").await;
    for result in [
        db.queue_message_action(&[-1, first], "trash")
            .await
            .unwrap(),
        db.queue_message_move(&[second, -1], trash).await.unwrap(),
    ] {
        assert_eq!(result.operation_ids.len(), 1);
        assert_eq!(result.skipped, 1);
        assert_eq!(result.skipped_missing, 1);
        let id = result.operation_ids[0];
        let payload = sqlx::query_scalar("SELECT payload FROM outbox_ops WHERE id=?")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let operation = OutboxOperation {
            id,
            account_id: account,
            message_id: None,
            op_kind: "move".into(),
            payload,
            attempts: 0,
        };
        assert!(db.is_user_takeaway(&operation).await.unwrap());
    }
}

#[tokio::test]
async fn reconciliation_removes_a_child_absent_from_discovery() {
    let db = open_test_db("repo-missing-child-folder").await;
    let account = seed_account(&db, "repo@example.test").await;
    let parent = discovered_folder("Work", "Work", None);
    let child = discovered_folder("Work|Reports", "Reports", Some("Work"));
    db.save_discovered_folders(account, &[parent.clone(), child])
        .await
        .unwrap();

    assert_eq!(
        db.reconcile_discovered_folders(account, &[parent])
            .await
            .unwrap(),
        1
    );
    let remaining = db.list_folders(account).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].remote_path, "Work");
}

#[tokio::test]
async fn discovery_prefers_a_manual_role_to_a_role_inferred_from_a_name() {
    let db = open_test_db("repo-duplicate-folder-role").await;
    let account = seed_account(&db, "repo@example.test").await;
    let root_id = seed_folder(&db, account, "Trash", Some("trash")).await;
    let child_id = seed_folder(&db, account, "Work|Trash", None).await;
    db.set_folder_role(account, "trash", Some(child_id))
        .await
        .unwrap();
    let root = DiscoveredFolder {
        role: Some(FolderRole::Trash),
        role_inferred: true,
        counts_known: true,
        ..discovered_folder("Trash", "Trash", None)
    };
    let parent = discovered_folder("Work", "Work", None);
    let child = discovered_folder("Work|Trash", "Trash", Some("Work"));

    db.save_discovered_folders(account, &[child, parent, root])
        .await
        .unwrap();

    assert_eq!(db.folder(root_id).await.unwrap().role, None);
    assert_eq!(
        db.folder(child_id).await.unwrap().role,
        Some(FolderRole::Trash)
    );
}

#[tokio::test]
async fn discovery_keeps_explicit_nested_roles_and_clears_legacy_guesses() {
    let db = open_test_db("repo-preserved-folder-roles").await;
    let account = seed_account(&db, "repo@example.test").await;
    let explicit_id = seed_folder(&db, account, "Work|Trash", Some("trash")).await;
    let unique_id = seed_folder(&db, account, "Work|Archive", Some("archive")).await;
    let root = DiscoveredFolder {
        role: Some(FolderRole::Trash),
        ..discovered_folder("Trash", "Trash", None)
    };
    let explicit = DiscoveredFolder {
        role: Some(FolderRole::Trash),
        ..discovered_folder("Work|Trash", "Trash", Some("Work"))
    };
    let parent = discovered_folder("Work", "Work", None);
    let unique = discovered_folder("Work|Archive", "Archive", Some("Work"));

    db.save_discovered_folders(account, &[root, explicit, unique, parent])
        .await
        .unwrap();

    assert_eq!(
        db.folder(explicit_id).await.unwrap().role,
        Some(FolderRole::Trash)
    );
    assert_eq!(db.folder(unique_id).await.unwrap().role, None);
}

#[tokio::test]
async fn manual_trash_infers_a_role_only_from_a_root_display_name() {
    let db = open_test_db("repo-infer-root-folder-role").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folders = [
        discovered_folder("INBOX", "Inbox", None),
        discovered_folder("Work", "Work", None),
        discovered_folder("Work|Trash", "Trash", Some("Work")),
        discovered_folder("Legacy/Trash", "Legacy/Trash", None),
    ];
    db.save_discovered_folders(account, &folders).await.unwrap();
    let stored = db.list_folders(account).await.unwrap();
    let folder_id = |path| {
        stored
            .iter()
            .find(|folder| folder.remote_path == path)
            .unwrap()
            .id
    };
    let message = seed_message(&db, account, folder_id("INBOX"), 1, "Report").await;

    let skipped = db.queue_message_action(&[message], "trash").await.unwrap();
    assert_eq!(skipped.skipped_no_folder, 1);
    assert_eq!(db.folder(folder_id("Work|Trash")).await.unwrap().role, None);
    assert_eq!(
        db.folder(folder_id("Legacy/Trash")).await.unwrap().role,
        None
    );

    let root_id = seed_folder(&db, account, "Trash", None).await;
    let queued = db.queue_message_action(&[message], "trash").await.unwrap();
    assert_eq!(queued.skipped_no_folder, 0);
    assert_eq!(queued.operation_ids.len(), 1);
    assert_eq!(
        db.folder(root_id).await.unwrap().role,
        Some(FolderRole::Trash)
    );
    assert_eq!(db.folder(folder_id("Work|Trash")).await.unwrap().role, None);
}

#[tokio::test]
async fn manual_trash_infers_a_role_from_a_unique_inbox_child() {
    let db = open_test_db("repo-infer-inbox-folder-role").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folders = [
        discovered_folder("INBOX", "Inbox", None),
        discovered_folder("INBOX.Sent", "Sent", Some("INBOX")),
        discovered_folder("INBOX.Trash", "Trash", Some("INBOX")),
    ];
    db.save_discovered_folders(account, &folders).await.unwrap();
    let stored = db.list_folders(account).await.unwrap();
    let folder_id = |path| {
        stored
            .iter()
            .find(|folder| folder.remote_path == path)
            .unwrap()
            .id
    };
    let message = seed_message(&db, account, folder_id("INBOX"), 1, "Report").await;
    let trash_id = folder_id("INBOX.Trash");
    let duplicate_id = seed_folder(&db, account, "Trash", None).await;

    let skipped = db.queue_message_action(&[message], "trash").await.unwrap();
    assert_eq!(skipped.skipped_no_folder, 1);
    assert!(skipped.operation_ids.is_empty());
    assert_eq!(db.folder(trash_id).await.unwrap().role, None);
    assert_eq!(db.folder(duplicate_id).await.unwrap().role, None);

    db.delete_folder_local(duplicate_id).await.unwrap();
    let queued = db.queue_message_action(&[message], "trash").await.unwrap();
    assert_eq!(queued.skipped_no_folder, 0);
    assert_eq!(queued.operation_ids.len(), 1);
    assert_eq!(
        db.folder(trash_id).await.unwrap().role,
        Some(FolderRole::Trash)
    );
}

#[tokio::test]
async fn manual_trash_preserves_an_assigned_role_on_an_inbox_child() {
    let db = open_test_db("repo-infer-unassigned-folder-role").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folders = [
        discovered_folder("INBOX", "Inbox", None),
        discovered_folder("INBOX.Trash", "Trash", Some("INBOX")),
    ];
    db.save_discovered_folders(account, &folders).await.unwrap();
    let stored = db.list_folders(account).await.unwrap();
    let folder_id = |path| {
        stored
            .iter()
            .find(|folder| folder.remote_path == path)
            .unwrap()
            .id
    };
    let trash_id = folder_id("INBOX.Trash");
    db.set_folder_role(account, "archive", Some(trash_id))
        .await
        .unwrap();
    let message = seed_message(&db, account, folder_id("INBOX"), 1, "Report").await;

    let skipped = db.queue_message_action(&[message], "trash").await.unwrap();
    assert_eq!(skipped.skipped_no_folder, 1);
    assert!(skipped.operation_ids.is_empty());
    assert_eq!(
        db.folder(trash_id).await.unwrap().role,
        Some(FolderRole::Archive)
    );

    db.set_folder_role(account, "archive", None).await.unwrap();
    let queued = db.queue_message_action(&[message], "trash").await.unwrap();
    assert_eq!(queued.skipped_no_folder, 0);
    assert_eq!(queued.operation_ids.len(), 1);
    assert_eq!(
        db.folder(trash_id).await.unwrap().role,
        Some(FolderRole::Trash)
    );
}

#[tokio::test]
async fn an_explicitly_unassigned_trash_role_is_not_inferred_again() {
    let db = open_test_db("repo-explicitly-unassigned-role").await;
    let account = seed_account(&db, "repo@example.test").await;
    let inbox = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let trash = seed_folder(&db, account, "Trash", Some("trash")).await;
    let message = seed_message(&db, account, inbox, 1, "Report").await;
    db.set_folder_role(account, "trash", None).await.unwrap();

    let skipped = db.queue_message_action(&[message], "trash").await.unwrap();

    assert_eq!(skipped.skipped_no_folder, 1);
    assert!(skipped.operation_ids.is_empty());
    assert_eq!(db.folder(trash).await.unwrap().role, None);
}

#[tokio::test]
async fn manual_trash_skips_when_a_matching_root_has_another_role() {
    let db = open_test_db("repo-infer-ambiguous-folder-role").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folders = [
        discovered_folder("INBOX", "Inbox", None),
        discovered_folder("INBOX.Trash", "Trash", Some("INBOX")),
    ];
    db.save_discovered_folders(account, &folders).await.unwrap();
    let root_id = seed_folder(&db, account, "Trash", Some("archive")).await;
    let stored = db.list_folders(account).await.unwrap();
    let folder_id = |path| {
        stored
            .iter()
            .find(|folder| folder.remote_path == path)
            .unwrap()
            .id
    };
    let message = seed_message(&db, account, folder_id("INBOX"), 1, "Report").await;

    let skipped = db.queue_message_action(&[message], "trash").await.unwrap();
    assert_eq!(skipped.skipped_no_folder, 1);
    assert!(skipped.operation_ids.is_empty());
    assert_eq!(
        db.folder(root_id).await.unwrap().role,
        Some(FolderRole::Archive)
    );
    assert_eq!(
        db.folder(folder_id("INBOX.Trash")).await.unwrap().role,
        None
    );
}

/// Письмо с вложением-приглашением: разбор MIME, вложение и тело для поиска
/// берутся проверками из него.
const CALENDAR_LETTER: &[u8] = b"From: calendar@example.test\r\nTo: repo@example.test\r\nSubject: Meeting\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=calendar\r\n\r\n--calendar\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nInvitation\r\n--calendar\r\nContent-Type: text/calendar; charset=utf-8; name=invite.ics\r\nContent-Disposition: attachment; filename=invite.ics\r\n\r\nBEGIN:VCALENDAR\r\nVERSION:2.0\r\nEND:VCALENDAR\r\n--calendar--\r\n";

/// Смена сочетания клавиш заменяет прежнее, а не заводит рядом второе: два
/// сочетания на одно действие означали бы, что список клавиш показывает одно,
/// а работает другое.
#[tokio::test]
async fn changing_a_keybinding_replaces_the_previous_combo() {
    let db: TestDb = open_test_db("repo-keys").await;
    let seeded = db.list_keybindings().await.expect("перечень сочетаний");
    assert!(
        seeded.iter().any(|binding| binding.action == "compose"),
        "написание письма засеяно сочетанием по умолчанию"
    );

    db.set_keybinding("compose", "N")
        .await
        .expect("сменить сочетание");

    let after = db
        .list_keybindings()
        .await
        .expect("перечень сочетаний после смены");
    assert_eq!(
        after.len(),
        seeded.len(),
        "смена сочетания не заводит второй строки на то же действие"
    );
    let combos: Vec<String> = after
        .iter()
        .filter(|binding| binding.action == "compose")
        .map(|binding| binding.combo.clone())
        .collect();
    assert_eq!(combos, vec!["N".to_owned()]);
    db.close().await;
}

/// Разрешение показывать картинки помнится по отправителю без оглядки на
/// регистр: адрес приходит то "News@Example.Test", то "news@example.test", и
/// пользователь не должен разрешать одно и то же дважды.
#[tokio::test]
async fn image_trust_is_remembered_regardless_of_address_case() {
    let db: TestDb = open_test_db("repo-image-trust").await;
    assert!(
        !db.image_sender_trusted("news@example.test")
            .await
            .expect("прочитать отсутствующее разрешение"),
        "без решения пользователя картинки не показываются"
    );

    db.set_image_sender_trusted("News@Example.Test", true)
        .await
        .expect("разрешить картинки");

    assert!(
        db.image_sender_trusted("news@example.test")
            .await
            .expect("прочитать разрешение другим регистром"),
        "разрешение найдено по тому же адресу в другом регистре"
    );
    assert!(
        !db.image_sender_trusted("other@example.test")
            .await
            .expect("прочитать чужое разрешение"),
        "разрешение дано одному отправителю, а не всем"
    );
    db.close().await;
}

/// Курсор синхронизации папки записывается только отдельным подтверждением
/// после разбора писем. Сохранись он вместе с описанием папки - прерванный на
/// середине проход считался бы выполненным, и пропущенные письма никогда бы не
/// пришли.
#[tokio::test]
async fn a_folder_sync_cursor_is_committed_only_after_the_pass() {
    let db: TestDb = open_test_db("repo-sync-cursor").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let discovered = DiscoveredFolder {
        remote_path: "INBOX".into(),
        display_name: "Inbox".into(),
        role: Some(FolderRole::Inbox),
        role_inferred: false,
        counts_known: true,
        parent_remote_path: None,
        unread_count: 0,
        total_count: 2,
        uidvalidity: None,
        uidnext: None,
        highestmodseq: None,
        sync_token: Some("history-123".into()),
    };

    db.save_discovered_folders(account, std::slice::from_ref(&discovered))
        .await
        .expect("сохранить описание папки");
    let (pending,): (Option<String>,) = sqlx::query_as("SELECT sync_token FROM folders WHERE id=?")
        .bind(folder)
        .fetch_one(&db.pool)
        .await
        .expect("прочитать курсор до подтверждения");
    assert_eq!(
        pending, None,
        "описание папки курсор не двигает: письма ещё не разобраны"
    );

    db.save_folder_sync_tokens(account, std::slice::from_ref(&discovered))
        .await
        .expect("подтвердить курсор");
    let (committed,): (Option<String>,) =
        sqlx::query_as("SELECT sync_token FROM folders WHERE id=?")
            .bind(folder)
            .fetch_one(&db.pool)
            .await
            .expect("прочитать подтверждённый курсор");
    assert_eq!(committed.as_deref(), Some("history-123"));
    db.close().await;
}

/// Одно письмо Gmail видно из нескольких папок сразу. Сверка с сервером
/// оставляет ровно те копии, которые сервер и показывает: лишняя копия
/// означала бы письмо в папке, где его уже нет.
#[tokio::test]
async fn remote_projections_are_reduced_to_what_the_server_reports() {
    let db: TestDb = open_test_db("repo-projections").await;
    let account = seed_account(&db, "repo@example.test").await;
    let inbox = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let all_mail = seed_folder(&db, account, "ALL", None).await;
    for (folder, uid, remote_id) in [
        (inbox, 2_i64, "remote-1"),
        (all_mail, 2_i64, "remote-1"),
        (all_mail, 3_i64, "remote-deleted"),
    ] {
        sqlx::query(
            "INSERT INTO messages(account_id, folder_id, uid, remote_id) VALUES(?, ?, ?, ?)",
        )
        .bind(account)
        .bind(folder)
        .bind(uid)
        .bind(remote_id)
        .execute(&db.write_pool)
        .await
        .expect("копия письма в папке");
    }

    let removed = db
        .reconcile_remote_projections(
            account,
            &[DiscoveredMessage {
                received_at_ms: None,
                uidvalidity: None,
                folder_path: "INBOX".into(),
                uid: 2,
                remote_id: Some("remote-1".into()),
                size: None,
                seen: false,
                flagged: false,
                answered: false,
                draft: false,
                raw: Vec::new(),
                body_fetched: true,
                has_attachments: None,
            }],
            &["remote-1".into(), "remote-deleted".into()],
            None,
        )
        .await
        .expect("сверить копии с сервером");

    assert_eq!(removed, 2, "убраны обе лишние копии");
    let remaining: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.remote_id, f.remote_path FROM messages m
         JOIN folders f ON f.id=m.folder_id WHERE m.remote_id IS NOT NULL",
    )
    .fetch_all(&db.pool)
    .await
    .expect("прочитать оставшиеся копии");
    assert_eq!(remaining, vec![("remote-1".into(), "INBOX".into())]);
    db.close().await;
}

/// Отложенное письмо уходит из списка папки до назначенного срока и
/// возвращается, как только откладывание снято. Оставшееся в списке письмо
/// сделало бы откладывание бессмысленным, а не вернувшееся - потерянным.
#[tokio::test]
async fn a_snoozed_message_leaves_the_list_and_comes_back() {
    let db: TestDb = open_test_db("repo-snooze").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let message = seed_message(&db, account, folder, 1, "Договор").await;
    let page = db.limit(LIMIT_MESSAGE_PAGE);
    let tomorrow = (chrono::Utc::now() + chrono::Duration::days(1))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();

    assert_eq!(
        db.set_messages_snoozed(&[message], Some(&tomorrow))
            .await
            .expect("отложить письмо"),
        1
    );
    assert!(
        !db.list_messages(folder, page)
            .await
            .expect("список без отложенного письма")
            .iter()
            .any(|item| item.id == message),
        "отложенное письмо в списке папки не показывается"
    );

    db.set_messages_snoozed(&[message], None)
        .await
        .expect("вернуть письмо");
    assert!(
        db.list_messages(folder, page)
            .await
            .expect("список с вернувшимся письмом")
            .iter()
            .any(|item| item.id == message),
        "снятое откладывание возвращает письмо в список"
    );
    db.close().await;
}

/// Подпись и шаблоны письма хранятся отдельно по ящику и переживают запись,
/// чтение и удаление. Пропавший шаблон пользователь набирает заново.
#[tokio::test]
async fn signatures_and_templates_are_kept_per_account() {
    let db: TestDb = open_test_db("repo-templates").await;
    let account = seed_account(&db, "repo@example.test").await;

    db.upsert_signature(account, "new", "<b>С уважением</b>", true)
        .await
        .expect("сохранить подпись");
    let signatures = db
        .list_signatures(account)
        .await
        .expect("перечень подписей");
    assert_eq!(signatures.len(), 1);
    assert_eq!(signatures[0].body_html, "<b>С уважением</b>");

    let template = db
        .save_message_template(None, account, "Отчёт", "Итоги недели", "<p>Готово</p>")
        .await
        .expect("сохранить шаблон");
    let templates = db
        .list_message_templates(account)
        .await
        .expect("перечень шаблонов");
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].id, template);
    assert_eq!(templates[0].subject, "Итоги недели");

    let other = seed_account(&db, "other@example.test").await;
    assert!(
        db.list_message_templates(other)
            .await
            .expect("перечень шаблонов чужого ящика")
            .is_empty(),
        "шаблоны принадлежат своему ящику"
    );
    assert!(
        !db.delete_message_template(template, other)
            .await
            .expect("удаление шаблона из чужого ящика"),
        "чужой ящик шаблон не удаляет"
    );
    assert!(
        db.delete_message_template(template, account)
            .await
            .expect("удалить шаблон")
    );
    assert!(
        db.list_message_templates(account)
            .await
            .expect("перечень после удаления")
            .is_empty()
    );
    db.close().await;
}

/// Полученное письмо разбирается один раз: вложение доступно по имени, разбор
/// MIME сохраняется в кэше и дальше берётся оттуда, а тело попадает в поиск.
/// Иначе каждое открытие письма заново разбирало бы весь MIME.
#[tokio::test]
async fn a_saved_letter_keeps_its_attachment_body_and_search_entry() {
    let db: TestDb = open_test_db("repo-letter").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    db.save_discovered_messages(
        account,
        &[DiscoveredMessage {
            received_at_ms: None,
            uidvalidity: None,
            folder_path: "INBOX".into(),
            uid: 5,
            remote_id: Some("calendar-message".into()),
            size: Some(CALENDAR_LETTER.len() as u32),
            seen: false,
            flagged: false,
            answered: false,
            draft: false,
            raw: CALENDAR_LETTER.to_vec(),
            body_fetched: true,
            has_attachments: None,
        }],
        false,
    )
    .await
    .expect("сохранить письмо с приглашением");
    let (message,): (i64,) = sqlx::query_as("SELECT id FROM messages WHERE folder_id=? AND uid=5")
        .bind(folder)
        .fetch_one(&db.pool)
        .await
        .expect("найти сохранённое письмо");

    let parsed = db.get_message(message).await.expect("разобрать письмо");
    assert!(
        parsed.attachments[0].size.unwrap_or_default() > 0,
        "размер вложения посчитан при разборе"
    );
    assert_eq!(
        db.attachment_bytes(message, 0)
            .await
            .expect("прочитать вложение")
            .0,
        "invite.ics"
    );

    let (cached,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM message_content_cache WHERE message_id=?")
            .bind(message)
            .fetch_one(&db.pool)
            .await
            .expect("прочитать кэш разбора");
    assert_eq!(cached, 1, "разбор MIME сохранён в кэше");
    // Подменённое в кэше тело видно при следующем открытии - значит письмо
    // читается из кэша, а не разбирается заново.
    sqlx::query("UPDATE message_content_cache SET body_text='из кэша' WHERE message_id=?")
        .bind(message)
        .execute(&db.write_pool)
        .await
        .expect("подменить кэш разбора");
    assert_eq!(
        db.get_message(message)
            .await
            .expect("прочитать письмо повторно")
            .body_text
            .as_deref(),
        Some("из кэша")
    );

    use crate::search::{Fts5Index, SearchIndex};
    assert!(
        Fts5Index::new(db.clone())
            .search("Invitation", db.limit(LIMIT_MESSAGE_PAGE))
            .await
            .expect("искать по телу письма")
            .contains(&message),
        "тело разобранного письма попало в поиск"
    );
    db.close().await;
}

const DRAFT_LETTER: &[u8] = b"From: repo@example.test\r\nTo: visible@example.test\r\nBcc: Hidden One <hidden@example.test>, Friends: friend@example.test;, second@example.test\r\nBcc: third@example.test, Hidden One <hidden@example.test>\r\nSubject: Draft\r\n\r\nNot sent yet";

/// A draft keeps its hidden copy on every opening, from a fresh parse and from
/// the cached one alike, with the flag and by its folder alone; an ordinary
/// letter reports none. A letter stored as headers only says so.
#[tokio::test]
async fn a_draft_keeps_its_hidden_copy_on_every_opening() {
    let db: TestDb = open_test_db("repo-draft-bcc").await;
    let account = seed_account(&db, "repo@example.test").await;
    seed_folder(&db, account, "INBOX", Some("inbox")).await;
    seed_folder(&db, account, "Drafts", Some("drafts")).await;
    let letter = |path: &str, uid: u32, draft: bool| DiscoveredMessage {
        received_at_ms: None,
        uidvalidity: None,
        folder_path: path.into(),
        uid,
        remote_id: Some(format!("letter-{uid}")),
        size: Some(DRAFT_LETTER.len() as u32),
        seen: false,
        flagged: false,
        answered: false,
        draft,
        raw: DRAFT_LETTER.to_vec(),
        body_fetched: true,
        has_attachments: None,
    };
    db.save_discovered_messages(
        account,
        &[
            letter("INBOX", 4, false),
            letter("Drafts", 7, true),
            letter("Drafts", 8, false),
        ],
        false,
    )
    .await
    .expect("save the letters");
    let hidden = |full: &MessageFull| {
        full.bcc
            .iter()
            .map(|addr| addr.email.clone())
            .collect::<Vec<_>>()
    };
    let reader = db.clone();
    let bcc_of = |uid: u32| {
        let reader = reader.clone();
        async move {
            let (id,): (i64,) = sqlx::query_as("SELECT id FROM messages WHERE uid=?")
                .bind(uid)
                .fetch_one(&reader.pool)
                .await
                .expect("find the saved letter");
            hidden(&reader.get_message(id).await.expect("read the letter"))
        }
    };
    // Both fields of the hidden copy; an address named twice is listed once.
    let expected = [
        "hidden@example.test",
        "friend@example.test",
        "second@example.test",
        "third@example.test",
    ];

    assert_eq!(
        bcc_of(4).await,
        Vec::<String>::new(),
        "an ordinary letter has no hidden copy"
    );
    assert_eq!(bcc_of(7).await, expected, "first opening parses the header");
    assert_eq!(
        bcc_of(7).await,
        expected,
        "cached opening keeps the hidden copy"
    );
    assert_eq!(
        bcc_of(8).await,
        expected,
        "a draft without the flag lost its hidden copy"
    );
    let stored_whole = |uid: u32| {
        let reader = db.clone();
        async move {
            let (id,): (i64,) = sqlx::query_as("SELECT id FROM messages WHERE uid=?")
                .bind(uid)
                .fetch_one(&reader.pool)
                .await
                .expect("find the saved letter");
            reader
                .get_message(id)
                .await
                .expect("read the letter")
                .body_fetched
        }
    };
    assert!(
        stored_whole(4).await,
        "a whole letter is reported as incomplete"
    );
    sqlx::query("UPDATE messages SET body_fetched=0 WHERE uid=7")
        .execute(&db.write_pool)
        .await
        .expect("mark the letter as headers only");
    assert!(
        !stored_whole(7).await,
        "a letter stored as headers only is reported as whole"
    );
    db.close().await;
}

const INLINE_LETTER: &[u8] = b"From: repo@example.test\r\nTo: visible@example.test\r\nSubject: Inline\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=outer\r\n\r\n--outer\r\nContent-Type: multipart/alternative; boundary=inner\r\n\r\n--inner\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<!DOCTYPE html><p>Picture <img src=cid:pic1><IMG SRC = 'cid:pic1'><img src=\"cid:pic1\"></p><p data-src=\"cid:report\">Code cid:report</p><!-- <img data-hidden src=\"cid:pic1\"> --><script>var a=\"<img data-hidden src='cid:pic1'>\";</script><p title=\"<img data-hidden src='cid:pic1'>\">Text</p>\r\n--inner--\r\n--outer\r\nContent-Type: image/png\r\nContent-Transfer-Encoding: base64\r\nContent-ID: <pic1>\r\nContent-Disposition: inline; filename=\"pic.png\"\r\n\r\niVBORw0KGgo=\r\n--outer\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\nContent-ID: <report>\r\nContent-Disposition: attachment; filename=\"report.pdf\"\r\n\r\nJVBERi0=\r\n--outer--\r\n";

/// A part the core has put into the body says so; a part with an identifier but
/// without a link in the body stays an attachment.
#[tokio::test]
async fn only_a_part_put_into_the_body_is_marked_embedded() {
    let db: TestDb = open_test_db("repo-embedded-parts").await;
    let account = seed_account(&db, "repo@example.test").await;
    seed_folder(&db, account, "INBOX", Some("inbox")).await;
    db.save_discovered_messages(
        account,
        &[DiscoveredMessage {
            received_at_ms: None,
            uidvalidity: None,
            folder_path: "INBOX".into(),
            uid: 9,
            remote_id: Some("inline-letter".into()),
            size: Some(INLINE_LETTER.len() as u32),
            seen: false,
            flagged: false,
            answered: false,
            draft: false,
            raw: INLINE_LETTER.to_vec(),
            body_fetched: true,
            has_attachments: None,
        }],
        false,
    )
    .await
    .expect("save the letter");
    let (id,): (i64,) = sqlx::query_as("SELECT id FROM messages WHERE uid=9")
        .fetch_one(&db.pool)
        .await
        .expect("find the saved letter");
    let embedded = |full: &MessageFull| {
        full.attachments
            .iter()
            .map(|part| (part.filename.clone(), part.embedded))
            .collect::<Vec<_>>()
    };
    let expected = [
        ("pic.png".to_owned(), Some(true)),
        ("report.pdf".to_owned(), Some(false)),
    ];

    assert_eq!(
        embedded(&db.get_message(id).await.expect("first opening")),
        expected,
        "a part is not marked by the fact of being put into the body"
    );
    assert_eq!(
        embedded(&db.get_message(id).await.expect("cached opening")),
        expected,
        "the cached opening lost the mark"
    );

    // Every way of writing the source of a picture is a picture link. The
    // identifier named in the text, in another attribute, in a comment or in raw
    // text is not one, and a letter of markup alone has no text of its own.
    let full = db.get_message(id).await.expect("read again");
    let html = full.body_html.as_deref().unwrap_or_default();
    for (visible, way) in [
        ("<img src=cid:pic1>", "without quotes"),
        ("<IMG SRC = 'cid:pic1'>", "with blanks and in upper case"),
        ("<img src=\"cid:pic1\">", "with quotes"),
    ] {
        assert!(
            !html.contains(visible),
            "the picture link written {way} was left as it was: {html}"
        );
    }
    assert_eq!(
        html.matches("data:image/png;base64,").count(),
        3,
        "a way of writing the picture link was not replaced: {html}"
    );
    // A tag named in a comment, in raw text or in the value of another
    // attribute is not a picture.
    assert!(
        !html.contains("data-hidden src=data:"),
        "a tag named in a comment, in raw text or in the value of an attribute was taken for a picture: {html}"
    );
    for (place, beginning) in [
        ("a comment", "<!-- <img data-hidden"),
        ("script text", "<script>var a=\"<img data-hidden"),
        ("an attribute value", "<p title=\"<img data-hidden"),
    ] {
        assert!(
            html.contains(beginning),
            "the tag named in {place} is not where it was: {html}"
        );
    }
    assert!(
        html.contains("data-src=\"cid:report\">Code cid:report"),
        "the text was rewritten as if it were a picture link"
    );
    assert!(
        !full.has_text_part,
        "a letter of markup alone is reported as having text of its own"
    );

    // A parse result stored before parts were marked is parsed again and stored.
    sqlx::query(
        "UPDATE message_content_cache SET attachments_json=replace(replace(attachments_json, ',\"embedded\":true', ''), ',\"embedded\":false', '') WHERE message_id=?",
    )
    .bind(id)
    .execute(&db.write_pool)
    .await
    .expect("strip the marks of the stored parse result");
    assert_eq!(
        embedded(
            &db.get_message(id)
                .await
                .expect("opening of an old parse result")
        ),
        expected,
        "an old parse result is not parsed again"
    );
    let (stored,): (String,) =
        sqlx::query_as("SELECT attachments_json FROM message_content_cache WHERE message_id=?")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .expect("read the stored parse result");
    assert!(
        stored.contains("embedded"),
        "the parsed again result is not stored"
    );
    db.close().await;
}

const PLAIN_LETTER: &[u8] =
    b"From: repo@example.test\r\nTo: visible@example.test\r\nSubject: Plain\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nText of the letter";

/// A letter with a text part of its own says so on a fresh parse and on a cached one.
#[tokio::test]
async fn a_letter_with_its_own_text_part_says_so_on_every_opening() {
    let db: TestDb = open_test_db("repo-text-part").await;
    let account = seed_account(&db, "repo@example.test").await;
    seed_folder(&db, account, "INBOX", Some("inbox")).await;
    db.save_discovered_messages(
        account,
        &[DiscoveredMessage {
            received_at_ms: None,
            uidvalidity: None,
            folder_path: "INBOX".into(),
            uid: 10,
            remote_id: Some("plain-letter".into()),
            size: Some(PLAIN_LETTER.len() as u32),
            seen: false,
            flagged: false,
            answered: false,
            draft: false,
            raw: PLAIN_LETTER.to_vec(),
            body_fetched: true,
            has_attachments: None,
        }],
        false,
    )
    .await
    .expect("save the letter");
    let (id,): (i64,) = sqlx::query_as("SELECT id FROM messages WHERE uid=10")
        .fetch_one(&db.pool)
        .await
        .expect("find the saved letter");

    assert!(
        db.get_message(id)
            .await
            .expect("first opening")
            .has_text_part,
        "a letter with a text part is reported as markup only"
    );
    assert!(
        db.get_message(id)
            .await
            .expect("cached opening")
            .has_text_part,
        "the cached opening lost the text part mark"
    );
    db.close().await;
}

/// Лёгкая проекция письма (сервер отдал только заголовки) не затирает уже
/// загруженное тело, вложения и отметку полноты. Затерев их, программа
/// показала бы вместо письма обрывок и потеряла бы вложения. Письмо, которое
/// пришло только проекцией, наоборот помечено неполным и догружается позже.
#[tokio::test]
async fn a_metadata_projection_does_not_erase_a_downloaded_body() {
    let db: TestDb = open_test_db("repo-projection-body").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    db.save_discovered_messages(
        account,
        &[DiscoveredMessage {
            received_at_ms: None,
            uidvalidity: None,
            folder_path: "INBOX".into(),
            uid: 5,
            remote_id: Some("calendar-message".into()),
            size: Some(CALENDAR_LETTER.len() as u32),
            seen: false,
            flagged: false,
            answered: false,
            draft: false,
            raw: CALENDAR_LETTER.to_vec(),
            body_fetched: true,
            has_attachments: None,
        }],
        false,
    )
    .await
    .expect("сохранить письмо целиком");
    let (message,): (i64,) = sqlx::query_as("SELECT id FROM messages WHERE folder_id=? AND uid=5")
        .bind(folder)
        .fetch_one(&db.pool)
        .await
        .expect("найти письмо");

    db.save_discovered_messages(
        account,
        &[DiscoveredMessage {
            received_at_ms: None,
            uidvalidity: None,
            folder_path: "INBOX".into(),
            uid: 5,
            remote_id: Some("calendar-message".into()),
            size: Some(CALENDAR_LETTER.len() as u32),
            seen: true,
            flagged: false,
            answered: false,
            draft: false,
            raw: "Subject: Meeting\r\n\r\nобрывок".as_bytes().to_vec(),
            body_fetched: false,
            has_attachments: None,
        }],
        false,
    )
    .await
    .expect("получить лёгкую проекцию того же письма");

    assert!(
        db.message_fetch_locator(message)
            .await
            .expect("прочитать признак полноты")
            .expect("письмо на месте")
            .body_fetched,
        "письмо осталось полным"
    );
    assert_eq!(
        db.message_raw_bytes(message)
            .await
            .expect("прочитать оригинал"),
        CALENDAR_LETTER,
        "оригинал письма не затёрт обрывком"
    );
    assert_eq!(
        db.get_message(message)
            .await
            .expect("разобрать письмо после проекции")
            .attachments
            .len(),
        1,
        "вложение пережило лёгкую проекцию"
    );

    // Письмо, пришедшее только проекцией, помечено неполным, и догрузка тела
    // снимает пометку - иначе оно навсегда осталось бы обрывком.
    db.save_discovered_messages(
        account,
        &[DiscoveredMessage {
            received_at_ms: None,
            uidvalidity: None,
            folder_path: "INBOX".into(),
            uid: 6,
            remote_id: Some("metadata-only".into()),
            size: Some(50_000_000),
            seen: false,
            flagged: false,
            answered: false,
            draft: false,
            raw: "Subject: Large\r\n\r\nобрывок".as_bytes().to_vec(),
            body_fetched: false,
            has_attachments: None,
        }],
        false,
    )
    .await
    .expect("сохранить проекцию без тела");
    let (projection,): (i64,) =
        sqlx::query_as("SELECT id FROM messages WHERE folder_id=? AND uid=6")
            .bind(folder)
            .fetch_one(&db.pool)
            .await
            .expect("найти проекцию");
    assert!(
        !db.message_fetch_locator(projection)
            .await
            .expect("прочитать признак полноты проекции")
            .expect("проекция на месте")
            .body_fetched,
        "проекция помечена неполной"
    );
    db.store_fetched_raw(
        &db.message_fetch_locator(projection).await.unwrap().unwrap(),
        "Subject: Large\r\n\r\nполное тело".as_bytes().to_vec(),
    )
    .await
    .expect("догрузить тело");
    assert!(
        db.message_fetch_locator(projection)
            .await
            .expect("прочитать признак полноты после догрузки")
            .expect("проекция на месте")
            .body_fetched,
        "догруженное письмо стало полным"
    );
    db.close().await;
}

/// Умная папка отбирает письма по своим условиям и только из включённых
/// источников: отключённая папка не должна возвращаться в список окольным
/// путём. Опущенный при сохранении набор пользовательских папок удаляется -
/// интерфейс отдаёт весь набор целиком.
#[tokio::test]
async fn a_smart_folder_follows_its_conditions_and_sources() {
    let db: TestDb = open_test_db("repo-smart").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let message = seed_message(&db, account, folder, 1, "тайный договор").await;
    seed_message(&db, account, folder, 2, "обычное письмо").await;
    let page = db.limit_count(LIMIT_SMART_MESSAGE_PAGE);

    let smart = SmartFolder {
        id: "test-subject".into(),
        name: "Тайное".into(),
        icon: Some("search".into()),
        is_builtin: false,
        enabled: true,
        sort_order: 99,
        groups: vec![SmartConditionGroup {
            logic: "all".into(),
            conditions: vec![SmartCondition {
                field: "subject".into(),
                op: "contains".into(),
                value: "тайный".into(),
                unit: None,
                value2: None,
            }],
        }],
    };
    db.save_smart_folders(std::slice::from_ref(&smart))
        .await
        .expect("сохранить умную папку");
    assert!(
        db.list_smart_folders()
            .await
            .expect("перечень умных папок")
            .iter()
            .any(|item| item.id == smart.id)
    );

    let selected = db
        .list_smart_folder_messages(&smart.id, page)
        .await
        .expect("выполнить умную папку");
    assert_eq!(
        selected.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![message],
        "умная папка отобрала письмо по условию темы"
    );

    db.set_unified_source(folder, false)
        .await
        .expect("исключить источник");
    assert!(
        db.list_smart_folder_messages(&smart.id, page)
            .await
            .expect("выполнить умную папку без источника")
            .is_empty(),
        "письма исключённого источника в умную папку не попадают"
    );
    db.set_unified_source(folder, true)
        .await
        .expect("вернуть источник");

    db.save_smart_folders(&[])
        .await
        .expect("сохранить набор без пользовательской папки");
    assert!(
        !db.list_smart_folders()
            .await
            .expect("перечень после удаления")
            .iter()
            .any(|item| item.id == smart.id),
        "опущенная в наборе папка удалена"
    );
    db.close().await;
}

/// Удаление ящика уносит его письма вместе с поисковым индексом. Осиротевшая
/// строка индекса показывала бы в поиске письмо, которого уже нет, а открыть
/// его было бы нечем.
#[tokio::test]
async fn deleting_an_account_clears_its_search_index() {
    let db: TestDb = open_test_db("repo-cascade").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let message = seed_message(&db, account, folder, 1, "тайный договор").await;
    let kept = seed_account(&db, "other@example.test").await;
    let kept_folder = seed_folder(&db, kept, "INBOX", Some("inbox")).await;
    seed_message(&db, kept, kept_folder, 1, "тайный договор").await;

    use crate::search::{Fts5Index, SearchIndex};
    let search = Fts5Index::new(db.clone());
    let page = db.limit(LIMIT_MESSAGE_PAGE);
    assert!(
        search
            .search("тайный", page)
            .await
            .expect("искать до удаления")
            .contains(&message),
        "сохранённое письмо попало в поиск"
    );

    sqlx::query("DELETE FROM accounts WHERE id=?")
        .bind(account)
        .execute(&db.write_pool)
        .await
        .expect("удалить ящик");

    let found = search
        .search("тайный", page)
        .await
        .expect("искать после удаления");
    assert!(
        !found.contains(&message),
        "письмо удалённого ящика ушло из поиска"
    );
    assert_eq!(
        found.len(),
        1,
        "письмо оставшегося ящика из поиска не пропало"
    );
    db.close().await;
}

/// Локальный сервер программного доступа пускает только по выданному ключу и
/// только к разрешённым ему средствам, а отказ записывает в журнал. Без этого
/// любая программа на той же машине читала бы чужую почту, и следа бы не
/// осталось.
#[tokio::test]
async fn the_local_api_checks_tokens_and_records_denied_calls() {
    let db: TestDb = open_test_db("repo-api").await;
    let account = seed_account(&db, "repo@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    let message = seed_message(&db, account, folder, 1, "Договор").await;
    let newer = seed_message(&db, account, folder, 2, "Второе письмо").await;
    sqlx::query("UPDATE messages SET body_fetched=0, raw_blob_ref=NULL WHERE id=?")
        .bind(message)
        .execute(&db.write_pool)
        .await
        .unwrap();

    // Ключ доступа хранится отпечатком: в базе его открытого вида нет.
    let token = "tm_integration_test_token";
    let fingerprint = crate::api::token_hash(token);
    sqlx::query(
        "INSERT INTO api_clients(name, token_ref, token_hash, caps)
         VALUES('integration', 'not-used-in-test', ?, '[\"read\"]')",
    )
    .bind(fingerprint)
    .execute(&db.write_pool)
    .await
    .expect("выдать ключ доступа");

    let core = Arc::new(crate::Core {
        db: db.clone(),
        search: Arc::new(crate::search::Fts5Index::new(db.clone())),
        crypto: Arc::new(crate::crypto::StorageCrypto::from_key([7_u8; 32])),
        accounts: crate::account::AccountManager::new(db.clone()),
    });
    let journal = core.clone();
    let server = crate::api::start_server(core, 0)
        .await
        .expect("запустить локальный сервер");
    let base = format!("http://127.0.0.1:{}", server.port);
    let http = reqwest::Client::new();

    assert_eq!(
        http.get(format!("{base}/health"))
            .send()
            .await
            .expect("опросить состояние")
            .status(),
        reqwest::StatusCode::OK,
        "состояние сервера видно без ключа"
    );
    assert_eq!(
        http.get(format!("{base}/v1/tools"))
            .send()
            .await
            .expect("запрос без ключа")
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http.get(format!("{base}/v1/tools"))
            .bearer_auth("tm_invalid")
            .send()
            .await
            .expect("запрос с чужим ключом")
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    let tools: serde_json::Value = http
        .get(format!("{base}/v1/tools"))
        .bearer_auth(token)
        .send()
        .await
        .expect("перечень средств по ключу")
        .json()
        .await
        .expect("разобрать перечень средств");
    let tools = tools["tools"].as_array().expect("перечень средств").clone();
    assert!(
        !tools
            .iter()
            .any(|tool| tool["name"] == "fetch_message_body")
    );
    assert!(
        tools.iter().any(|tool| tool["name"] == "list_messages"),
        "разрешённое чтение в перечне есть"
    );
    assert!(
        !tools.iter().any(|tool| tool["name"] == "send"),
        "отправка ключу с одним чтением не показана"
    );

    let message_request = serde_json::json!({"message_id": message});
    let cached: serde_json::Value = http
        .post(format!("{base}/v1/tools/get_message"))
        .bearer_auth(token)
        .json(&message_request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cached["body_fetched"], false);
    for (offset, expected) in [(0, newer), (1, message)] {
        let rows: serde_json::Value = http
            .post(format!("{base}/v1/tools/list_messages"))
            .bearer_auth(token)
            .json(&serde_json::json!({"folder_id": folder, "limit": 1, "offset": offset}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["id"], expected);
    }
    let oversized = http
        .post(format!("{base}/v1/tools/send"))
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(" ".repeat(2 * 1024 * 1024 + 1))
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    let denied = http
        .post(format!("{base}/v1/tools/fetch_message_body"))
        .bearer_auth(token)
        .json(&message_request)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);

    let rpc = |id, method, params| {
        http.post(format!("{base}/mcp")).bearer_auth(token).json(
            &serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
    };
    use serde_json::json;
    let response: serde_json::Value = rpc(
        json!("read"),
        "tools/call",
        json!({
            "name": "get_message", "arguments": message_request
        }),
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(response["id"], "read");
    assert_eq!(
        response["result"]["structuredContent"]["body_fetched"],
        false
    );

    let response: serde_json::Value = rpc(
        json!(7),
        "tools/call",
        json!({
            "name": "get_message", "arguments": {"message_id": "invalid"}
        }),
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(response["id"], 7);
    assert_eq!(response["error"]["code"], -32602);

    let response: serde_json::Value = rpc(
        json!("missing"),
        "tools/call",
        json!({
            "name": "get_message", "arguments": {"message_id": -1}
        }),
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true);

    let notice = http
        .post(format!("{base}/mcp"))
        .bearer_auth(token)
        .json(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(notice.status(), reqwest::StatusCode::ACCEPTED);
    assert!(notice.bytes().await.unwrap().is_empty());

    let broken = http
        .post(format!("{base}/mcp"))
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(broken.status(), reqwest::StatusCode::BAD_REQUEST);
    let broken: serde_json::Value = broken.json().await.unwrap();
    assert!(broken["id"].is_null());
    assert_eq!(broken["error"]["code"], -32700);

    let missing = http
        .post(format!("{base}/v1/tools/get_message"))
        .bearer_auth(token)
        .json(&json!({"message_id": -1}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    let missing: serde_json::Value = missing.json().await.unwrap();
    assert_eq!(missing["code"], "not_found");

    let restricted_origin = http
        .get(format!("{base}/v1/tools"))
        .bearer_auth(token)
        .header(reqwest::header::ORIGIN, "https://example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(restricted_origin.status(), reqwest::StatusCode::FORBIDDEN);

    assert_eq!(
        http.post(format!("{base}/v1/tools/label"))
            .bearer_auth(token)
            .json(&serde_json::json!({"message_id": message, "label_id": 1}))
            .send()
            .await
            .expect("вызов запрещённого средства")
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    sqlx::query(
        "CREATE TRIGGER reject_api_audit BEFORE INSERT ON api_audit
                 BEGIN SELECT RAISE(FAIL, 'test audit unavailable'); END",
    )
    .execute(&db.write_pool)
    .await
    .unwrap();
    let unavailable = http
        .post(format!("{base}/v1/tools/get_message"))
        .bearer_auth(token)
        .json(&message_request)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unavailable.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    let unavailable: serde_json::Value = unavailable.json().await.unwrap();
    assert_eq!(unavailable["code"], "audit_unavailable");
    sqlx::query("DROP TRIGGER reject_api_audit")
        .execute(&db.write_pool)
        .await
        .unwrap();

    let mut limited = false;
    for _ in 0..120 {
        let response = http
            .get(format!("{base}/v1/tools"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .unwrap();
            let seconds = retry.to_str().unwrap().parse::<u64>().unwrap();
            assert!((1..=60).contains(&seconds));
            limited = true;
            break;
        }
        assert!(response.status().is_success());
    }
    assert!(limited);

    let client = crate::api::list_clients(&journal)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(
        crate::api::revoke_client(&journal, client.id)
            .await
            .unwrap()
    );
    assert_eq!(
        http.get(format!("{base}/v1/tools"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    server.stop().await;

    sqlx::query(
        "INSERT INTO api_audit (action, at) VALUES ('old-test', datetime('now', '-31 days'))",
    )
    .execute(&db.write_pool)
    .await
    .unwrap();
    let entries = crate::api::list_audit(&journal, 500)
        .await
        .expect("прочитать журнал доступа");
    for action in [
        "tool:label:denied",
        "mcp:notification:accepted",
        "tool:get_message:error",
        "tool:denied",
    ] {
        assert!(
            entries.iter().any(|entry| entry.action == action),
            "{action}"
        );
    }
    for code in ["missing_token", "invalid_token", "invalid_origin"] {
        assert!(
            entries.iter().any(|entry| entry.action == "auth:denied"
                && entry
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail.contains(code))),
            "{code}"
        );
    }
    assert!(entries.iter().all(|entry| {
        entry
            .detail
            .as_ref()
            .is_none_or(|detail| !detail.contains(token) && !detail.contains("example.test"))
    }));
    assert!(!entries.iter().any(|entry| entry.action == "old-test"));
    assert_eq!(crate::api::prune_audit(&journal).await.unwrap(), 1);
    assert_eq!(
        crate::api::clear_audit(&journal).await.unwrap(),
        entries.len() as u64
    );
    assert!(
        crate::api::list_audit(&journal, 1)
            .await
            .unwrap()
            .is_empty()
    );
    db.close().await;
}

#[tokio::test]
async fn two_local_contact_editors_cannot_write_against_one_version() {
    let db = open_test_db("contact-edit-version").await;
    let account = seed_account(&db, "owner@example.test").await;
    let form = |name: &str| crate::account::ContactInput {
        display_name: name.to_owned(),
        first_name: None,
        last_name: None,
        organization: None,
        emails: vec![format!("{}@example.test", name.to_ascii_lowercase())],
        phones: vec![],
        addresses: vec![],
    };
    let id = db
        .save_local_contact(account, None, &form("Original"), None)
        .await
        .unwrap();
    let original = db.list_contacts(None).await.unwrap().pop().unwrap();
    let first = form("First");
    let second = form("Second");
    let version = original.edit_version.as_deref();
    let (a, b) = tokio::join!(
        db.save_local_contact(account, Some(id), &first, version),
        db.save_local_contact(account, Some(id), &second, version),
    );
    let winner = match (a, b) {
        (Ok(_), Err(crate::Error::EditConflict)) => first,
        (Err(crate::Error::EditConflict), Ok(_)) => second,
        result => panic!("Неожиданный итог правок {result:?}"),
    };
    let current = db.list_contacts(None).await.unwrap().pop().unwrap();
    assert_eq!(current.display_name, winner.display_name);
    assert_eq!(current.emails[0].email, winner.emails[0]);
    assert_ne!(current.edit_version, original.edit_version);
    db.close().await;
}

#[tokio::test]
async fn local_api_releases_the_port_and_uses_the_reopened_storage() {
    async fn archive(name: &str, subject: &str, token: &str) -> (TestDb, Arc<crate::Core>, i64) {
        let db = open_test_db(name).await;
        let account = seed_account(&db, "owner@example.test").await;
        let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
        seed_message(&db, account, folder, 1, subject).await;
        let fingerprint = crate::api::token_hash(token);
        sqlx::query("INSERT INTO api_clients(name, token_ref, token_hash, caps) VALUES('integration', 'test', ?, '[\"read\"]')")
            .bind(fingerprint)
            .execute(&db.write_pool)
            .await
            .unwrap();
        let core = Arc::new(crate::Core {
            db: db.clone(),
            search: Arc::new(crate::search::Fts5Index::new(db.clone())),
            crypto: Arc::new(crate::crypto::StorageCrypto::from_key([7_u8; 32])),
            accounts: crate::account::AccountManager::new(db.clone()),
        });
        (db, core, folder)
    }

    async fn subject(server: &crate::api::RunningApiServer, folder: i64, token: &str) -> String {
        let rows: serde_json::Value = reqwest::Client::new()
            .post(format!(
                "http://127.0.0.1:{}/v1/tools/list_messages",
                server.port
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({"folder_id": folder}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        rows[0]["subject"].as_str().unwrap().to_owned()
    }

    let token = "tm_storage_move_test";
    let (source, original, source_folder) = archive("api-original", "Исходное письмо", token).await;
    let (target, replacement, target_folder) =
        archive("api-replacement", "Новое письмо", token).await;
    let server = crate::api::start_server(original.clone(), 0).await.unwrap();
    let port = server.port;
    assert_eq!(
        subject(&server, source_folder, token).await,
        "Исходное письмо"
    );
    let binding = server.reserve_for_storage_move().unwrap();
    server.stop().await;
    assert!(
        tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .is_err()
    );

    target
        .record_external_api_start(binding.port())
        .await
        .unwrap();
    let server = binding.start(replacement);
    assert_eq!(subject(&server, target_folder, token).await, "Новое письмо");
    assert_eq!(
        target.setting("external_api_port").await.unwrap(),
        Some(port.to_string())
    );
    let rollback = server.reserve_for_storage_move().unwrap();
    server.stop().await;

    let server = rollback.start(original);
    assert_eq!(
        subject(&server, source_folder, token).await,
        "Исходное письмо"
    );
    server.stop().await;
    assert!(
        tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .is_ok()
    );
    target.close().await;
    source.close().await;
}

#[tokio::test]
async fn calendar_window_removes_only_confirmed_missing_events_within_its_bounds() {
    use crate::account::{DavCalendar, DavSyncResult, SyncScope};

    let db = open_test_db("exchange-calendar-window").await;
    let account = seed_account(&db, "owner@example.test").await;
    let calendar_url = "ews-calendar:calendar";
    let calendar: i64 = sqlx::query_scalar(
        "INSERT INTO calendars(account_id,uid,name,kind,url) VALUES(?,?,'Exchange','exchange',?) RETURNING id",
    ).bind(account).bind(calendar_url).bind(calendar_url).fetch_one(&db.write_pool).await.unwrap();
    let cases = [
        (
            "inside",
            "20261212T100000Z",
            "20261212T110000Z",
            Some("ews-event:inside"),
            None,
        ),
        (
            "before",
            "20261112T100000Z",
            "20261112T110000Z",
            Some("ews-event:before"),
            None,
        ),
        (
            "after",
            "20270112T100000Z",
            "20270112T110000Z",
            Some("ews-event:after"),
            None,
        ),
        (
            "overlap",
            "20261231T230000Z",
            "20270101T010000Z",
            Some("ews-event:overlap"),
            None,
        ),
        (
            "series",
            "20261212T100000Z",
            "20261212T110000Z",
            Some("ews-event:series"),
            Some("FREQ=WEEKLY"),
        ),
        ("local", "20261212T100000Z", "20261212T110000Z", None, None),
    ];
    for (uid, start, end, href, rule) in cases {
        sqlx::query("INSERT INTO events(calendar_id, uid, dtstart, dtend, remote_url, rrule) VALUES(?,?,?,?,?,?)")
            .bind(calendar).bind(uid).bind(start).bind(end).bind(href).bind(rule)
            .execute(&db.write_pool).await.unwrap();
    }
    let snapshot = |scope| DavSyncResult {
        calendars_available: true,
        calendars: vec![DavCalendar {
            url: calendar_url.into(),
            name: "Exchange".into(),
            ctag: None,
            sync_token: Some("items-2".into()),
            sync_scope: scope,
            deleted_event_urls: Vec::new(),
            events: Vec::new(),
        }],
        ..Default::default()
    };
    db.save_auxiliary_data(account, "exchange", &snapshot(SyncScope::Delta))
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 6);

    let seconds = |value| {
        chrono::DateTime::parse_from_rfc3339(value)
            .unwrap()
            .timestamp()
    };
    let window = SyncScope::Window {
        start: seconds("2026-12-01T00:00:00Z"),
        end: seconds("2027-01-01T00:00:00Z"),
    };
    db.save_auxiliary_data(account, "exchange", &snapshot(window))
        .await
        .unwrap();
    let retained: Vec<String> = sqlx::query_scalar("SELECT uid FROM events ORDER BY uid")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(retained, ["after", "before", "local", "overlap", "series"]);
    db.close().await;
}

/// Решение о проверке сертификата принадлежит ящику и доезжает до его
/// серверов, не задевая соседний ящик на том же сервере (issue #118).
///
/// Признак хранится в записи ящика и раздаётся настройкам обоих его серверов -
/// получения и отправки, - поэтому слой соединения получает решение вместе с
/// адресом, к которому идёт. Ящик соседа с тем же сервером своего решения не
/// менял, и его соединения обязаны проверяться как обычно: иначе человек
/// потерял бы защиту, ничего не нажимая.
#[tokio::test]
async fn a_mailbox_decides_whether_its_certificate_is_checked() {
    let db: TestDb = open_test_db("tls-insecure").await;
    let corporate = |email: &str, secret: &str| NewAccount {
        email: email.to_owned(),
        display_name: "Корпоративный".into(),
        provider: Provider::Generic,
        backend_kind: BackendKind::Imap,
        auth_kind: AuthKind::Password,
        imap: Some(ServerConfig {
            host: "mail.corp.test".into(),
            port: 993,
            security: Security::Ssl,
            tls_insecure: false,
        }),
        smtp: Some(ServerConfig {
            host: "smtp.corp.test".into(),
            port: 465,
            security: Security::Ssl,
            tls_insecure: false,
        }),
        ews_url: None,
        jmap_url: None,
        caldav_url: None,
        carddav_url: None,
        username: Some("me".into()),
        secret_ref: secret.to_owned(),
        color: None,
    };
    let mine = db
        .save_account(&corporate("me@corp.test", "corp-mine"))
        .await
        .expect("сохранить свой ящик");
    db.save_account(&corporate("colleague@corp.test", "corp-colleague"))
        .await
        .expect("сохранить ящик соседа");

    let loaded = db.list_accounts().await.expect("список ящиков");
    assert!(
        loaded.iter().all(|account| !account.tls_insecure),
        "новый ящик проверяется по умолчанию"
    );
    assert!(
        loaded.iter().all(|account| !account
            .imap
            .as_ref()
            .expect("сервер получения")
            .tls_insecure),
        "настройки сервера получены с выключенной проверкой без решения человека"
    );

    db.set_account_tls_insecure(mine.id, true)
        .await
        .expect("выключить проверку");
    let loaded = db.list_accounts().await.expect("список ящиков");
    let found = |email: &str| {
        loaded
            .iter()
            .find(|account| account.email == email)
            .expect("ящик на месте")
    };

    let mine_account = found("me@corp.test");
    assert!(
        mine_account.tls_insecure,
        "решение не сохранилось в записи ящика"
    );
    assert!(
        mine_account
            .imap
            .as_ref()
            .expect("сервер получения")
            .tls_insecure,
        "сервер получения своего ящика не получил решение"
    );
    assert!(
        mine_account
            .smtp
            .as_ref()
            .expect("сервер отправки")
            .tls_insecure,
        "сервер отправки не получил решение: письма уходили бы прежним путём"
    );

    let colleague = found("colleague@corp.test");
    assert!(
        !colleague.tls_insecure,
        "решение владельца соседнего ящика не спрашивали"
    );
    assert!(
        !colleague
            .imap
            .as_ref()
            .expect("сервер получения")
            .tls_insecure,
        "ящик соседа на том же сервере потерял проверку, ничего не нажимая"
    );

    db.set_account_tls_insecure(mine.id, false)
        .await
        .expect("включить проверку обратно");
    let loaded = db.list_accounts().await.expect("список ящиков");
    let mine_account = loaded
        .iter()
        .find(|account| account.email == "me@corp.test")
        .expect("ящик на месте");
    assert!(
        !mine_account.tls_insecure,
        "снятое решение продолжало действовать"
    );
    assert!(
        !mine_account
            .imap
            .as_ref()
            .expect("сервер получения")
            .tls_insecure,
        "снятое решение осталось в настройках сервера"
    );

    let mut wizard = corporate("me@corp.test", "corp-mine");
    wizard.imap.as_mut().unwrap().tls_insecure = true;
    db.save_account(&wizard).await.unwrap();
    let loaded = db.list_accounts().await.unwrap();
    let mine = loaded.iter().find(|row| row.email == wizard.email).unwrap();
    assert!(mine.imap.as_ref().unwrap().tls_insecure);
    assert!(mine.smtp.as_ref().unwrap().tls_insecure);
    let colleague = loaded
        .iter()
        .find(|row| row.email == "colleague@corp.test")
        .unwrap();
    assert!(!colleague.tls_insecure);
    db.close().await;
}
#[tokio::test]
async fn search_limit_counts_only_messages_that_match_sender_and_attachment() {
    let db = open_test_db("search-conditions-before-limit").await;
    let account = seed_account(&db, "owner@example.test").await;
    let folder = seed_folder(&db, account, "INBOX", Some("inbox")).await;
    for uid in 1..=129 {
        seed_message(&db, account, folder, uid, "needle").await;
    }
    let subject = format!("needle {}", "описание ".repeat(32));
    let target = seed_message(&db, account, folder, 130, &subject).await;
    sqlx::query("UPDATE messages SET from_addr='сотрудник@пример.рф', has_attachments=1, date='2020-01-01' WHERE id=?")
        .bind(target).execute(&db.write_pool).await.unwrap();
    let core = crate::Core {
        db: db.clone(),
        search: Arc::new(crate::search::Fts5Index::new(db.clone())),
        crypto: Arc::new(crate::crypto::StorageCrypto::from_key([7; 32])),
        accounts: crate::account::AccountManager::new(db.clone()),
    };
    assert!(
        !core
            .search
            .search("needle", 128)
            .await
            .unwrap()
            .contains(&target)
    );
    for query in [
        "needle from:СОТРУДНИК has:attachment",
        "from:СОТРУДНИК has:attachment",
    ] {
        let found = crate::search::find_messages(&core, query, 1, true)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, target);
    }
    db.close().await;
}

#[tokio::test]
async fn uses_the_vendored_sqlcipher_versions() {
    let db = open_test_db("bundled-sqlcipher-versions").await;
    let sqlite: String = sqlx::query_scalar("SELECT sqlite_version()")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let sqlcipher: String = sqlx::query_scalar("PRAGMA cipher_version")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(sqlite, "3.53.3");
    assert_eq!(sqlcipher.split_whitespace().next(), Some("4.17.0"));
    db.close().await;
}
