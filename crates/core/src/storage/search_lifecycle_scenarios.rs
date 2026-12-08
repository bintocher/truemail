//! Сценарная проверка поиска на обычном пути жизни письма: письмо пришло
//! синхронизацией, нашлось поиском, было удалено навсегда - и из поискового
//! индекса ушло вместе со строкой письма.
//!
//! Путь настоящий во всех звеньях: письмо сохраняется тем же вызовом, каким
//! его сохраняет синхронизация (с разбором настоящего MIME и записью тела в
//! индекс), поиск идёт тем же запросом и тем же построителем запроса, что и
//! поиск в программе, а удаление проходит через очередь операций, как у
//! пользователя.
//!
//! Проверка ловит два разных дефекта. Первый - письмо сохранено, но в индекс
//! не попало: список его показывает, а поиск не находит, и пользователь
//! считает, что письма нет. Второй - письмо удалено, а строка индекса
//! осталась: поиск отдаёт номер несуществующего письма, и открыть его нельзя.

use super::Db;
use super::repo::test_storage::{TestDb, open_test_db};
use crate::backend::DiscoveredMessage;
use crate::model::*;
use crate::search::{SearchIndex, TursoSearch, prefix_query};

/// Слово темы и слово тела: тема попадает в индекс триггером базы, тело -
/// отдельной записью после разбора письма. Дефект обычно задевает только одно
/// из двух, поэтому проверяются оба.
const SUBJECT_WORD: &str = "квартальный";
const BODY_WORD: &str = "отгрузки";

fn discovered(uid: u32) -> DiscoveredMessage {
    let raw = format!(
        "From: Начальник <boss@example.test>\r\nTo: me@example.test\r\n\
         Subject: Отчёт {SUBJECT_WORD}\r\nMessage-ID: <search-{uid}@example.test>\r\n\
         Date: Mon, 14 Sep 2026 10:00:00 +0000\r\n\r\nСроки {BODY_WORD} уточнены\r\n"
    );
    DiscoveredMessage {
        received_at_ms: None,
        uidvalidity: None,
        folder_path: "INBOX".to_owned(),
        uid,
        remote_id: Some(format!("remote-{uid}")),
        size: Some(raw.len() as u32),
        seen: false,
        flagged: false,
        answered: false,
        draft: false,
        raw: raw.into_bytes(),
        body_fetched: true,
        has_attachments: None,
    }
}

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

async fn seed_folder(db: &Db, account_id: i64, path: &str, role: &str) -> i64 {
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

/// Поиск тем же путём, каким ищет программа: запрос строится тем же
/// построителем, предел выдачи берётся из настройки.
async fn found_by(db: &Db, word: &str) -> Vec<i64> {
    let index = TursoSearch::new((*db).clone());
    let query = prefix_query(word).expect("поисковый запрос из слова");
    index
        .search(&query, db.limit(LIMIT_MESSAGE_FIRST_PAGE))
        .await
        .expect("поиск")
}

/// Письмо сохранено синхронизацией и находится поиском; после удаления
/// навсегда оно уходит и из списка, и из поискового индекса.
#[tokio::test]
async fn a_message_is_searchable_while_it_lives_and_gone_after_deletion() {
    let db: TestDb = open_test_db("search-lifecycle").await;
    let account = seed_account(&db, "me@example.test").await;
    let inbox = seed_folder(&db, account, "INBOX", "inbox").await;
    // Папка корзины нужна соседнему письму, которое остаётся на месте: без
    // него проверка "поиск больше ничего не находит" была бы проверкой пустой
    // базы, а не проверкой ухода одного письма.
    seed_folder(&db, account, "Trash", "trash").await;
    db.save_discovered_messages(account, &[discovered(1), discovered(2)], false)
        .await
        .expect("синхронизация принесла письма");

    let ids: Vec<i64> =
        sqlx::query_as::<_, (i64,)>("SELECT id FROM messages WHERE folder_id=? ORDER BY uid")
            .bind(inbox)
            .fetch_all(&db.pool)
            .await
            .expect("найти письма")
            .into_iter()
            .map(|row| row.0)
            .collect();
    assert_eq!(ids.len(), 2, "синхронизация сохранила не два письма");
    let (doomed, kept) = (ids[0], ids[1]);

    let by_subject = found_by(&db, SUBJECT_WORD).await;
    assert!(
        by_subject.contains(&doomed) && by_subject.contains(&kept),
        "сохранённые письма не находятся по слову из темы: {by_subject:?}"
    );
    let by_body = found_by(&db, BODY_WORD).await;
    assert!(
        by_body.contains(&doomed) && by_body.contains(&kept),
        "сохранённые письма не находятся по слову из тела: {by_body:?}"
    );
    // Поиск отдаёт номера писем, и по ним программа читает список: номер, по
    // которому письма не прочитать, для пользователя означает пустую строку.
    let listed = db
        .list_messages_by_ids(&by_subject)
        .await
        .expect("прочитать найденные письма");
    assert_eq!(
        listed.len(),
        by_subject.len(),
        "поиск вернул номера, по которым писем не прочитать"
    );

    // Удаление навсегда настоящим путём: команда пользователя, очередь,
    // работник и успешное завершение операции.
    let queued = db
        .queue_message_action(&[doomed], "delete")
        .await
        .expect("поставить удаление в очередь");
    assert_eq!(
        queued.operation_ids.len(),
        1,
        "удаление не встало в очередь"
    );
    sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now','-1 second') WHERE id=?")
        .bind(queued.operation_ids[0])
        .execute(&db.write_pool)
        .await
        .expect("сдвинуть срок попытки");
    let claimed = db
        .claim_outbox_operations(account, 1)
        .await
        .expect("забрать операцию");
    assert_eq!(claimed.len(), 1, "операция удаления не досталась работнику");
    db.complete_outbox_operation(&claimed[0])
        .await
        .expect("сервер удалил письмо");

    let rows: (i64,) = sqlx::query_as("SELECT count(*) FROM messages WHERE id=?")
        .bind(doomed)
        .fetch_one(&db.pool)
        .await
        .expect("прочитать письма");
    assert_eq!(rows.0, 0, "удалённое письмо осталось в базе");

    let by_subject = found_by(&db, SUBJECT_WORD).await;
    assert!(
        !by_subject.contains(&doomed),
        "поиск по теме всё ещё отдаёт удалённое письмо: {by_subject:?}"
    );
    assert!(
        by_subject.contains(&kept),
        "поиск потерял оставшееся письмо: {by_subject:?}"
    );
    let by_body = found_by(&db, BODY_WORD).await;
    assert!(
        !by_body.contains(&doomed),
        "поиск по телу всё ещё отдаёт удалённое письмо: {by_body:?}"
    );
    assert!(
        by_body.contains(&kept),
        "поиск по телу потерял оставшееся письмо: {by_body:?}"
    );

    // Строка индекса уходит вместе с письмом: осиротевшая строка молча
    // распухала бы базу и отдавала бы поиску несуществующие номера.
    let orphans: (i64,) = sqlx::query_as("SELECT count(*) FROM message_search WHERE rowid=?")
        .bind(doomed)
        .fetch_one(&db.pool)
        .await
        .expect("прочитать поисковый индекс");
    assert_eq!(
        orphans.0, 0,
        "в поисковом индексе осталась строка удалённого письма"
    );
    db.close().await;
}

/// Reproducible comparison of the application paths, using synthetic MIME.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "manual storage comparison after both suites pass"]
async fn compare_application_storage_paths() {
    use crate::crypto::{DatabaseKey, StorageCrypto};
    use std::{hint::black_box, time::Instant};

    let profile = tempfile::tempdir().unwrap();
    let crypto = std::sync::Arc::new(StorageCrypto::from_key([8; 32]));
    let key = DatabaseKey::from_key([7; 32]);
    let db = Db::open_with_database_key(profile.path(), crypto.clone(), &key)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let account = seed_account(&db, "bench@example.test").await;
    let inbox = seed_folder(&db, account, "INBOX", "inbox").await;
    let count = 26_299u32;
    let started = Instant::now();
    for start in (1..=count).step_by(192) {
        let messages: Vec<_> = (start..=(start + 191).min(count)).map(discovered).collect();
        db.save_discovered_messages(account, &messages, false)
            .await
            .expect("seed verified MIME through synchronization");
    }
    let seed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let actual: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE folder_id=?")
        .bind(inbox)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(actual, i64::from(count));

    let index = TursoSearch::new(db.clone());
    let prefix = prefix_query("квар").unwrap();
    let first = Instant::now();
    let first_search_hits = index.search(&prefix, 30).await.unwrap().len();
    assert!(first_search_hits > 0);
    let first_search_ms = first.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    index.refresh_dirty().await.unwrap();
    let remaining_index_ms = started.elapsed().as_secs_f64() * 1000.0;
    let recent = db.list_messages(inbox, 50).await.unwrap();
    assert_eq!(recent.len(), 50);

    let mut list = Vec::new();
    let mut body = Vec::new();
    let mut search = Vec::new();
    let mut write = Vec::new();
    for n in 0..180 {
        let mut batch: Vec<_> = (0..16)
            .map(|offset| discovered(1 + ((n * 17 + offset) % 4000) as u32))
            .collect();
        for update in &mut batch {
            update.seen = n % 2 == 0;
        }
        let reader = async {
            let at = Instant::now();
            let page = db.list_messages(inbox, 50).await.unwrap();
            list.push(at.elapsed());
            assert_eq!(black_box(page).len(), 50);
            let at = Instant::now();
            let item = db
                .get_message_for_display(recent[n % recent.len()].id)
                .await
                .unwrap();
            body.push(at.elapsed());
            black_box(item);
            let at = Instant::now();
            let hits = index.search(&prefix, 30).await.unwrap();
            search.push(at.elapsed());
            assert_eq!(black_box(hits).len(), 30);
        };
        let writer = async {
            let at = Instant::now();
            db.save_discovered_messages(account, &batch, false)
                .await
                .unwrap();
            write.push(at.elapsed());
        };
        tokio::join!(reader, writer);
    }

    drop(index);
    db.close().await;
    drop(db);
    let started = Instant::now();
    let reopened = Db::open_with_database_key(profile.path(), crypto, &key)
        .await
        .unwrap();
    reopened.migrate().await.unwrap();
    let reopen_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let message = reopened
        .get_message_for_display(recent[0].id)
        .await
        .unwrap();
    let reopen_first_body_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert!(message.body_text.unwrap().contains(BODY_WORD));
    reopened.close().await;

    fn percentiles(samples: &mut [std::time::Duration]) -> serde_json::Value {
        samples.sort_unstable();
        let p = |fraction: usize| {
            let index = (fraction * samples.len()).div_ceil(100) - 1;
            samples[index].as_secs_f64() * 1000.0
        };
        serde_json::json!({"p50_ms":p(50),"p95_ms":p(95),"p99_ms":p(99)})
    }
    println!(
        "APPLICATION_STORAGE_COMPARE {}",
        serde_json::json!({
            "rows": count, "samples": list.len(), "seed_ms": seed_ms,
            "first_search_ms": first_search_ms, "first_search_hits": first_search_hits,
            "remaining_index_ms": remaining_index_ms,
            "reopen_ms": reopen_ms, "reopen_first_body_ms": reopen_first_body_ms,
            "list": percentiles(&mut list), "body": percentiles(&mut body),
            "search": percentiles(&mut search), "write": percentiles(&mut write)
        })
    );
}
