use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde_json::json;

use crate::engine::{Connection, Database, Engine, FIXTURE_KEY, WRONG_FIXTURE_KEY};

pub const FIXTURE_GUARD: &str = ".synthetic-truemail-fixture";
const CANARY: &str = "tursoevalbodysentinel913";
const NEW_CANARY: &str = "tursoevaldraftsentinel627";

pub fn event(value: serde_json::Value) {
    println!("{value}");
}

pub async fn migration_probe(path: &Path) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let baseline = Database::create(Engine::SqlCipher, &dir.path().join("baseline.db")).await?;
    let Connection::SqlCipher(mut conn) = baseline.connect().await? else {
        unreachable!()
    };
    sqlx::migrate::Migrator::new(path)
        .await?
        .run(&mut conn)
        .await?;
    let mut conn = Connection::SqlCipher(conn);
    event(json!({"check":"sqlx_migrations","engine":"sqlcipher",
        "applied":conn.first_number("SELECT count(*) FROM _sqlx_migrations WHERE success=1").await?,
        "cipher":conn.first_text("PRAGMA cipher_version").await?,
        "secure_delete":conn.first_number("PRAGMA secure_delete").await?,
        "sqlite":conn.first_text("SELECT sqlite_version()").await?}));
    conn.close().await?;

    let database = Database::create(Engine::TursoWal, &dir.path().join("direct.db")).await?;
    let mut conn = database.connect().await?;
    let mut scripts = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    scripts.retain(|entry| entry.path().extension().is_some_and(|ext| ext == "sql"));
    scripts.sort_by_key(|entry| entry.file_name());
    let mut applied = 0;
    for script in scripts {
        let migration = fs::read_to_string(script.path())?;
        let result = conn.batch("BEGIN IMMEDIATE").await;
        result?;
        if let Err(error) = conn.batch(&migration).await {
            let _ = conn.batch("ROLLBACK").await;
            event(json!({"check":"unmodified_migrations","engine":"turso-wal",
                "applied":applied,"first_failure":script.file_name().to_string_lossy(),
                "error":format!("{error:#}")}));
            if script.file_name() == "0008_search.sql" {
                known_limitation(Engine::TursoWal, Err(error), "no such module: fts5")?;
                break;
            }
            conn.close().await?;
            return Err(error.context("unexpected Turso migration error"));
        }
        conn.batch("COMMIT").await?;
        applied += 1;
    }
    let cipher_version = conn.first_text("PRAGMA cipher_version").await;
    let secure_delete = conn.numbers("PRAGMA secure_delete").await;
    event(json!({"check":"opening_contract","engine":"turso-wal",
        "cipher_version":cipher_version.ok(),
        "sqlite":conn.first_text("SELECT sqlite_version()").await?,
        "secure_delete_values":secure_delete.as_ref().ok(),
        "secure_delete_error":secure_delete.err().map(|error|format!("{error:#}"))}));

    // Try the same key on a copy of the real baseline format, which contains no mail.
    conn.batch("PRAGMA wal_checkpoint(TRUNCATE)").await.ok();
    let mut baseline_conn = baseline.connect().await?;
    baseline_conn
        .batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .await?;
    baseline_conn.close().await?;
    let encrypted_copy = dir.path().join("baseline-candidate.db");
    fs::copy(dir.path().join("baseline.db"), &encrypted_copy)?;
    let result = async {
        let candidate =
            Database::open(Engine::TursoWal, &encrypted_copy, Some(FIXTURE_KEY), false).await?;
        candidate
            .connect()
            .await?
            .first_number("SELECT count(*) FROM sqlite_schema")
            .await
    }
    .await;
    event(
        json!({"check":"direct_sqlcipher_format","engine":"turso-wal",
        "opens":result.is_ok(),"error":result.err().map(|e|format!("{e:#}"))}),
    );
    Ok(())
}

pub async fn build_search(conn: &mut Connection, engine: Engine) -> Result<()> {
    let create = match engine {
        Engine::SqlCipher => "CREATE VIRTUAL TABLE search USING fts5(subject,body);",
        _ => "CREATE INDEX search ON message USING fts(subject,body);",
    };
    conn.batch(create).await?;
    if engine == Engine::SqlCipher {
        conn.batch(
            "CREATE TRIGGER fixture_search_insert AFTER INSERT ON message BEGIN
                 INSERT INTO search(rowid,subject,body) VALUES(new.id,new.subject,new.body);
             END;
             CREATE TRIGGER fixture_search_update AFTER UPDATE OF subject,body ON message BEGIN
                 UPDATE search SET subject=new.subject,body=new.body WHERE rowid=new.id;
             END;
             CREATE TRIGGER fixture_search_delete AFTER DELETE ON message BEGIN
                 DELETE FROM search WHERE rowid=old.id;
             END;",
        )
        .await?;
    }
    Ok(())
}

pub fn search_query(engine: Engine, search_term: &str, limit: i64) -> String {
    // All terms are fixed fixture strings, never data provided by the caller.
    match engine {
        Engine::SqlCipher => format!(
            "SELECT rowid FROM search WHERE search MATCH '{search_term}' ORDER BY rank LIMIT {limit}"
        ),
        _ => format!(
            "SELECT id FROM message WHERE fts_match(subject,body,'{search_term}')
             ORDER BY fts_score(subject,body,'{search_term}') DESC LIMIT {limit}"
        ),
    }
}

pub const MINI_SCHEMA: &str = "CREATE TABLE message(
    id INTEGER PRIMARY KEY, folder INTEGER NOT NULL, subject TEXT NOT NULL, body TEXT NOT NULL,
    seen INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX message_folder ON message(folder,id DESC);";

pub async fn capabilities(engine: Engine) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("features.db");
    let store = Database::create(engine, &path).await?;
    let mut primary = store.connect().await?;
    primary.batch(MINI_SCHEMA).await?;
    let fts = build_search(&mut primary, engine).await;
    event(json!({"check":"create_fts","engine":engine.name(),
        "pass":fts.is_ok(),"error":fts.as_ref().err().map(|e|format!("{e:#}"))}));
    fts?;
    primary
        .insert_archive_row(1, 1, "Отчёт команды".into(), format!("{CANARY} письмо"))
        .await?;
    let mut observer = store.connect().await?;
    {
        let checks = async {
            ensure!(
                observer.numbers(&search_query(engine, CANARY, 20)).await? == [1],
                "insert"
            );
            for (name, term) in [
                ("exact_cyrillic", "письмо"),
                ("bare_cyrillic_prefix", "письм*"),
                ("truemail_cyrillic_prefix", "\"письм\"*"),
                ("bare_latin_prefix", "tursoevalbody*"),
            ] {
                let found = observer.numbers(&search_query(engine, term, 20)).await;
                event(
                    json!({"check":"search_query_compatibility","engine":engine.name(),
                    "case":name,"matches":found.as_ref().is_ok_and(|rows|rows == &[1]),
                    "error":found.err().map(|error|format!("{error:#}"))}),
                );
            }
            primary.batch(engine.begin()).await?;
            primary
                .batch(&format!(
                    "UPDATE message SET body='{NEW_CANARY}' WHERE id=1"
                ))
                .await?;
            ensure!(
                observer.numbers(&search_query(engine, CANARY, 20)).await? == [1],
                "uncommitted value escaped"
            );
            primary.batch("ROLLBACK").await?;
            ensure!(
                observer
                    .numbers(&search_query(engine, NEW_CANARY, 20))
                    .await?
                    .is_empty(),
                "rollback"
            );
            primary
                .batch(&format!(
                    "UPDATE message SET body='{NEW_CANARY}' WHERE id=1"
                ))
                .await?;
            ensure!(
                observer
                    .numbers(&search_query(engine, NEW_CANARY, 20))
                    .await?
                    == [1],
                "commit"
            );
            ensure!(
                observer
                    .numbers(&search_query(engine, CANARY, 20))
                    .await?
                    .is_empty(),
                "stale after update"
            );
            primary.batch("DELETE FROM message WHERE id=1").await?;
            ensure!(
                observer
                    .numbers(&search_query(engine, NEW_CANARY, 20))
                    .await?
                    .is_empty(),
                "stale after delete"
            );
            primary
                .insert_archive_row(2, 1, "Отчёт".into(), CANARY.into())
                .await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        event(
            json!({"check":"fts_lifecycle","engine":engine.name(),"pass":checks.is_ok(),
            "error":checks.as_ref().err().map(|e|format!("{e:#}"))}),
        );
        checks?;
        let files = scan_files(dir.path(), CANARY)?;
        ensure!(
            !files.is_empty() && files.iter().all(|file| file["marker_visible"] == false),
            "plaintext test marker in encrypted storage"
        );
        event(json!({"check":"encryption_canary","engine":engine.name(),"while_open":files}));
    }
    observer.close().await?;
    primary.close().await?;
    drop(store);
    {
        let fresh = Database::open(engine, &path, Some(FIXTURE_KEY), false).await?;
        let mut reader = fresh.connect().await?;
        let ids = reader.numbers(&search_query(engine, CANARY, 20)).await;
        reader.close().await?;
        event(
            json!({"check":"fts_reopen","engine":engine.name(),"pass":ids.as_ref().is_ok_and(|v|v == &[2]),
            "error":ids.as_ref().err().map(|e|format!("{e:#}"))}),
        );
        ensure!(ids? == [2], "reopened index differs");
        drop(fresh);
    }
    let files = scan_files(dir.path(), CANARY)?;
    event(json!({"check":"encryption_canary","engine":engine.name(),"after_close":files}));
    ensure!(
        !files.is_empty() && files.iter().all(|file| file["marker_visible"] == false),
        "plaintext test marker in encrypted storage after close"
    );
    Ok(())
}

pub fn scan_files(dir: &Path, marker: &str) -> Result<Vec<serde_json::Value>> {
    let mut result = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            result.extend(scan_files(&path, marker)?);
        } else if path.file_name().is_some_and(|name| name != FIXTURE_GUARD) {
            let bytes = fs::read(&path)?;
            result.push(json!({"file":path.file_name().unwrap_or_default().to_string_lossy(),
                "bytes":bytes.len(),"marker_visible":bytes.windows(marker.len()).any(|piece|piece == marker.as_bytes())}));
        }
    }
    result.sort_by_key(|entry| entry["file"].as_str().unwrap_or_default().to_owned());
    Ok(result)
}

pub async fn plaintext_control() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Database::open(
        Engine::SqlCipher,
        &dir.path().join("control.db"),
        None,
        true,
    )
    .await?;
    let mut conn = store.connect().await?;
    conn.batch("CREATE TABLE visible(body TEXT NOT NULL)")
        .await?;
    conn.batch(&format!("INSERT INTO visible VALUES('{CANARY}')"))
        .await?;
    conn.close().await?;
    let files = scan_files(dir.path(), CANARY)?;
    ensure!(
        files.iter().any(|entry| entry["marker_visible"] == true),
        "canary positive control"
    );
    event(json!({"check":"plaintext_positive_control", "files":files}));
    Ok(())
}

pub async fn sql_shapes(engine: Engine) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Database::create(engine, &dir.path().join("sql-shapes.db")).await?;
    let mut conn = store.connect().await?;
    conn.batch("CREATE TABLE parent(id INTEGER PRIMARY KEY,score INTEGER);
        CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id) ON DELETE CASCADE);
        INSERT INTO parent VALUES(1,10),(2,20);
        INSERT INTO child VALUES(1,1);").await?;
    let cascade = async {
        conn.batch("DELETE FROM parent WHERE id=1").await?;
        ensure!(
            conn.first_number("SELECT count(*) FROM child").await? == 0,
            "foreign key did not cascade"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    shape(engine, "foreign_key_cascade", cascade)?;
    let work = async {
        let ids = conn.numbers("UPDATE parent SET score=score+1 WHERE id IN (SELECT id FROM parent WHERE score=20) RETURNING id").await?;
        ensure!(ids == [2], "queue-style UPDATE RETURNING");
        let sum = conn.first_number("SELECT sum(value) FROM json_each('[1,2,3]')").await?;
        ensure!(sum == 6, "json_each");
        Ok::<_,anyhow::Error>(())
    }.await;
    shape(engine, "queue_update_returning_and_json_each", work)?;

    let rollback = async {
        let before = conn.first_number("SELECT score FROM parent WHERE id=2").await?;
        conn.batch("BEGIN; SAVEPOINT local; UPDATE parent SET score=900 WHERE id=2; ROLLBACK TO local; RELEASE local; COMMIT;").await?;
        ensure!(conn.first_number("SELECT score FROM parent WHERE id=2").await? == before, "savepoint did not roll back");
        Ok::<_,anyhow::Error>(())
    }.await;
    if rollback.is_err() {
        let _ = conn.batch("ROLLBACK").await;
    }
    shape(engine, "savepoint_rollback", rollback)?;

    let no_rowid = conn
        .batch(
            "CREATE TABLE fixture_deferrals(kind TEXT NOT NULL,job_id INTEGER NOT NULL,
        message_id INTEGER NOT NULL,PRIMARY KEY(kind,job_id,message_id)) WITHOUT ROWID",
        )
        .await;
    let compatibility = shape(engine, "without_rowid_composite_key", no_rowid);
    known_limitation(
        engine,
        compatibility,
        "WITHOUT ROWID tables are an experimental feature",
    )?;
    let no_rowid_unique = conn
        .batch(
            "CREATE TABLE fixture_unique(id INTEGER PRIMARY KEY,
        item_id INTEGER UNIQUE) WITHOUT ROWID",
        )
        .await;
    let compatibility = shape(engine, "without_rowid_secondary_unique", no_rowid_unique);
    known_limitation(
        engine,
        compatibility,
        "secondary UNIQUE constraints on WITHOUT ROWID tables are not supported",
    )?;
    let fk_check = async {
        conn.batch("PRAGMA foreign_keys=OFF; INSERT INTO child VALUES(90,999);")
            .await?;
        let violations = conn.texts("PRAGMA foreign_key_check").await?;
        ensure!(!violations.is_empty(), "orphan was not reported");
        ensure!(
            violations == ["child"],
            "unexpected foreign_key_check rows: {violations:?}"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let compatibility = shape(engine, "foreign_key_check", fk_check);
    known_limitation(engine, compatibility, "orphan was not reported")?;
    Ok(())
}

fn shape(engine: Engine, check: &str, result: Result<()>) -> Result<()> {
    event(
        json!({"check":"sql_shape","engine":engine.name(),"case":check,
        "pass":result.is_ok(),"error":result.as_ref().err().map(|error|format!("{error:#}"))}),
    );
    result
}

fn known_limitation(engine: Engine, result: Result<()>, detail: &str) -> Result<()> {
    match result {
        Err(error) if engine != Engine::SqlCipher && error.to_string().contains(detail) => Ok(()),
        result => result,
    }
}

pub async fn concurrent(engine: Engine) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Database::create(engine, &dir.path().join("writers.db")).await?;
    let mut a = store.connect().await?;
    let mut b = store.connect().await?;
    a.batch(
        "CREATE TABLE counter(id INTEGER PRIMARY KEY,value INTEGER);
             INSERT INTO counter VALUES(1,0),(2,0);",
    )
    .await?;
    for (name, b_key) in [("distinct_rows", 2), ("same_row", 1)] {
        a.batch("UPDATE counter SET value=0").await?;
        a.batch(engine.begin()).await?;
        a.batch("UPDATE counter SET value=value+1 WHERE id=1")
            .await?;
        let b_result = async {
            b.batch(engine.begin()).await?;
            b.batch(&format!(
                "UPDATE counter SET value=value+1 WHERE id={b_key}"
            ))
            .await?;
            b.batch("COMMIT").await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if b_result.is_err() {
            let _ = b.batch("ROLLBACK").await;
        }
        a.batch("COMMIT").await?;
        let interim = a.numbers("SELECT value FROM counter ORDER BY id").await?;
        if b_result.is_err() {
            b.batch(engine.begin()).await?;
            b.batch(&format!(
                "UPDATE counter SET value=value+1 WHERE id={b_key}"
            ))
            .await?;
            b.batch("COMMIT").await?;
        }
        let final_values = a.numbers("SELECT value FROM counter ORDER BY id").await?;
        ensure!(
            final_values == if b_key == 1 { vec![2, 0] } else { vec![1, 1] },
            "lost commit"
        );
        event(
            json!({"check":"two_writers","engine":engine.name(),"case":name,
            "second_committed_before_first":b_result.is_ok(),"conflict":b_result.err().map(|e|format!("{e:#}")),
            "before_retry":interim,"after_retry":final_values}),
        );
    }
    Ok(())
}

pub async fn child(engine: Engine, dir: &Path, mode: &str) -> Result<()> {
    ensure!(dir.join(FIXTURE_GUARD).is_file(), "fixture guard missing");
    let key = match mode {
        "no-key" => None,
        "wrong-key" => Some(WRONG_FIXTURE_KEY),
        _ => Some(FIXTURE_KEY),
    };
    let opened = async {
        let database = Database::open(engine, &dir.join("recovery.db"), key, false).await?;
        database.connect().await
    }
    .await;
    if mode.ends_with("-key") {
        let result = async {
            let mut connection = opened?;
            connection
                .first_number("SELECT count(*) FROM durable")
                .await
        }
        .await;
        println!(
            "{}",
            json!({"readable":result.is_ok(),"error":result.err().map(|e|format!("{e:#}"))})
        );
        return Ok(());
    }
    let mut conn = opened?;
    conn.batch(engine.begin()).await?;
    conn.store_fixture("draft", NEW_CANARY.into(), vec![7, 8, 9])
        .await?;
    conn.store_fixture("outbox", "send-request-001:queued".into(), vec![1, 2, 3])
        .await?;
    if dir.join("fts-available").is_file() {
        conn.batch(&format!(
            "UPDATE message SET body='{NEW_CANARY}' WHERE id=1"
        ))
        .await?;
    }
    if mode == "after-commit" {
        conn.batch("COMMIT").await?;
    }
    println!("ready");
    std::io::stdout().flush()?;
    std::future::pending::<()>().await;
    Ok(())
}

pub async fn crash(engine: Engine) -> Result<()> {
    for mode in ["before-commit", "after-commit"] {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join(FIXTURE_GUARD), "synthetic only")?;
        let path = dir.path().join("recovery.db");
        let store = Database::create(engine, &path).await?;
        let mut connection = store.connect().await?;
        connection.batch("CREATE TABLE durable(entity TEXT PRIMARY KEY,body TEXT NOT NULL,data BLOB NOT NULL)").await?;
        connection
            .store_fixture("draft", CANARY.into(), vec![4, 5, 6])
            .await?;
        connection.batch(MINI_SCHEMA).await?;
        build_search(&mut connection, engine).await?;
        connection
            .insert_archive_row(1, 1, "fixture".into(), CANARY.into())
            .await?;
        fs::write(dir.path().join("fts-available"), "synthetic only")?;
        connection.close().await?;
        drop(store);

        let executable = std::env::current_exe()?;
        let mut process = Command::new(&executable)
            .arg("child")
            .arg(engine.name())
            .arg(dir.path())
            .arg(mode)
            .stdout(Stdio::piped())
            .spawn()?;
        let output = process.stdout.take().context("missing child stdout")?;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let readiness = std::thread::spawn(move || {
            let mut reader = BufReader::new(output);
            let mut ready = String::new();
            let result = reader.read_line(&mut ready).map(|_| ready);
            let _ = ready_tx.send(result);
        });
        let ready = ready_rx.recv_timeout(Duration::from_secs(30));
        let snapshot = scan_files(dir.path(), NEW_CANARY);
        let _ = process.kill();
        let _ = process.wait()?;
        readiness
            .join()
            .map_err(|_| anyhow::anyhow!("could not read child stdout"))?;
        ensure!(
            ready??.trim() == "ready",
            "transaction child did not reach crash point"
        );
        let key_report = |key_mode| -> Result<serde_json::Value> {
            let copy = tempfile::tempdir()?;
            fs::write(copy.path().join(FIXTURE_GUARD), "synthetic only")?;
            for name in [
                "recovery.db",
                "recovery.db-wal",
                "recovery.db-log",
                "recovery.db-shm",
            ] {
                let source = dir.path().join(name);
                if source.is_file() {
                    fs::copy(source, copy.path().join(name))?;
                }
            }
            let response = Command::new(&executable)
                .arg("child")
                .arg(engine.name())
                .arg(copy.path())
                .arg(key_mode)
                .output()?;
            ensure!(response.status.success(), "key probe child failed");
            Ok(serde_json::from_slice(&response.stdout)?)
        };
        let after_kill = scan_files(dir.path(), NEW_CANARY)?;
        let correct_key = key_report("correct-key")?;
        let wrong_key = key_report("wrong-key")?;
        let no_key = key_report("no-key")?;
        let store = Database::open(engine, &path, Some(FIXTURE_KEY), false).await?;
        let mut recovered = store.connect().await?;
        let state = recovered.inspect_fixture().await?;
        let expected = if mode == "after-commit" {
            vec![
                ("draft".into(), NEW_CANARY.into(), vec![7, 8, 9]),
                (
                    "outbox".into(),
                    "send-request-001:queued".into(),
                    vec![1, 2, 3],
                ),
            ]
        } else {
            vec![("draft".into(), CANARY.into(), vec![4, 5, 6])]
        };
        let expected_term = if mode == "after-commit" {
            NEW_CANARY
        } else {
            CANARY
        };
        let index_correct = recovered
            .numbers(&search_query(engine, expected_term, 20))
            .await?
            == [1];
        let files = snapshot?;
        event(
            json!({"check":"crash_recovery","case":mode,"engine":engine.name(),
            "committed_state_correct":state == expected,"index_correct":index_correct,
            "correct_key":correct_key, "wrong_key":wrong_key, "no_key":no_key,
            "before_kill":files,"after_kill":after_kill}),
        );
        ensure!(
            state == expected
                && index_correct
                && !files.is_empty()
                && files.iter().all(|file| file["marker_visible"] == false)
                && !after_kill.is_empty()
                && after_kill
                    .iter()
                    .all(|file| file["marker_visible"] == false)
                && correct_key["readable"] == true
                && wrong_key["readable"] == false
                && no_key["readable"] == false
                && [&wrong_key, &no_key].iter().all(|probe| {
                    probe["error"]
                        .as_str()
                        .is_some_and(|error| !error.to_ascii_lowercase().contains("lock"))
                }),
            "recovery or key handling differs"
        );
    }
    Ok(())
}
