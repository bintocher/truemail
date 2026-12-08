use std::{
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::{
    checks::{MINI_SCHEMA, build_search, event, search_query},
    engine::{Connection, Database, Engine},
};

const ROWS: i64 = 26_299;
const TRIALS: usize = 180;
const SEARCH_TERM: &str = "uniqueinvoice";
const AUXILIARY_SCHEMA: &str =
    "CREATE TABLE durable(entity TEXT PRIMARY KEY,body TEXT NOT NULL,data BLOB NOT NULL);";

fn contents(id: i64) -> (String, String) {
    let subject = format!("Письмо {id:05} квартальный отчёт");
    let terms = [
        "meeting", "document", "project", "schedule", "contract", "review",
    ];
    let mut body = (0..55)
        .map(|n| terms[(n * 3 + id as usize) % terms.len()])
        .collect::<Vec<_>>()
        .join(" ");
    body.push_str(" русский текст контрольная выборка");
    if id % 39 == 0 {
        body.push_str(" uniqueinvoice");
    }
    (subject, body)
}

async fn seed(conn: &mut Connection) -> Result<()> {
    conn.batch(MINI_SCHEMA).await?;
    conn.batch(AUXILIARY_SCHEMA).await?;
    for from in (1..=ROWS).step_by(250) {
        conn.batch("BEGIN IMMEDIATE").await?;
        for id in from..=(from + 249).min(ROWS) {
            let (subject, body) = contents(id);
            conn.insert_archive_row(id, 1 + id % 4, subject, body)
                .await?;
        }
        conn.batch("COMMIT").await?;
    }
    conn.store_fixture(
        "draft",
        "Синтетический черновик".into(),
        vec![0, 11, 45, 95],
    )
    .await?;
    conn.store_fixture("outbox", "example-id:uncertain".into(), vec![10, 25, 60])
        .await?;
    conn.batch("UPDATE message SET seen=1 WHERE id IN (1,667,26299)")
        .await
}

pub async fn roundtrip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let a = Database::create(Engine::SqlCipher, &dir.path().join("original.db")).await?;
    let b = Database::create(Engine::TursoWal, &dir.path().join("candidate.db")).await?;
    let c = Database::create(Engine::SqlCipher, &dir.path().join("rollback.db")).await?;
    let mut a = a.connect().await?;
    let mut b = b.connect().await?;
    let mut c = c.connect().await?;
    seed(&mut a).await?;
    b.batch(MINI_SCHEMA).await?;
    b.batch(AUXILIARY_SCHEMA).await?;
    c.batch(MINI_SCHEMA).await?;
    c.batch(AUXILIARY_SCHEMA).await?;
    let original = digest(&mut a).await?;
    copy(&mut a, &mut b).await?;
    let candidate = digest(&mut b).await?;
    rebuild_and_check_index(&mut b, Engine::TursoWal).await?;
    ensure!(
        candidate == original && digest(&mut a).await? == original,
        "forward digest"
    );
    // Make a new committed change after switching, so rollback is more than opening the old file.
    b.store_fixture(
        "outbox",
        "example-id:confirmed-after-switch".into(),
        vec![42, 19],
    )
    .await?;
    b.batch("UPDATE message SET seen=1 WHERE id=2").await?;
    let after_switch = digest(&mut b).await?;
    copy(&mut b, &mut c).await?;
    ensure!(digest(&mut c).await? == after_switch, "rollback digest");
    rebuild_and_check_index(&mut c, Engine::SqlCipher).await?;
    event(
        json!({"check":"logical_roundtrip","rows":ROWS,"original_unchanged":digest(&mut a).await? == original,
        "forward_sha256":original,"rollback_sha256":after_switch,
        "roundtrip_matches":true,"snapshot":"minimal synthetic schema"}),
    );
    Ok(())
}

async fn rebuild_and_check_index(connection: &mut Connection, engine: Engine) -> Result<()> {
    build_search(connection, engine).await?;
    if engine == Engine::SqlCipher {
        connection
            .batch("INSERT INTO search(rowid,subject,body) SELECT id,subject,body FROM message")
            .await?;
    }
    let mut ids = connection
        .numbers(&search_query(engine, SEARCH_TERM, ROWS))
        .await?;
    ids.sort_unstable();
    let expected = (39..=ROWS).step_by(39).collect::<Vec<_>>();
    ensure!(ids == expected, "rebuilt index mismatch");
    event(
        json!({"check":"rebuilt_index_full_set","engine":engine.name(),"matching_messages":ids.len()}),
    );
    Ok(())
}

async fn copy(from: &mut Connection, to: &mut Connection) -> Result<()> {
    let mut after = 0;
    loop {
        let page = from.archive_page(after).await?;
        if page.is_empty() {
            break;
        }
        to.batch("BEGIN IMMEDIATE").await?;
        for (id, folder, subject, body, seen) in page {
            to.insert_archive_row(id, folder, subject, body).await?;
            if seen != 0 {
                to.batch(&format!("UPDATE message SET seen=1 WHERE id={id}"))
                    .await?;
            }
            after = id;
        }
        to.batch("COMMIT").await?;
    }
    for (entity, body, data) in from.inspect_fixture().await? {
        to.store_fixture(&entity, body, data).await?;
    }
    Ok(())
}

async fn digest(conn: &mut Connection) -> Result<String> {
    let mut after = 0;
    let mut n = 0;
    let mut digest = Sha256::new();
    loop {
        let page = conn.archive_page(after).await?;
        if page.is_empty() {
            break;
        }
        for (id, folder, subject, body, seen) in page {
            digest.update(id.to_le_bytes());
            digest.update(folder.to_le_bytes());
            digest.update(seen.to_le_bytes());
            digest_part(&mut digest, subject.as_bytes());
            digest_part(&mut digest, body.as_bytes());
            after = id;
            n += 1;
        }
    }
    ensure!(n == ROWS, "archive size");
    for (entity, body, data) in conn.inspect_fixture().await? {
        digest_part(&mut digest, entity.as_bytes());
        digest_part(&mut digest, body.as_bytes());
        digest_part(&mut digest, &data);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn digest_part(digest: &mut Sha256, data: &[u8]) {
    digest.update((data.len() as u64).to_le_bytes());
    digest.update(data);
}

pub async fn benchmark(engine: Engine, dir: &Path, order: &str) -> Result<()> {
    let store = Database::create(engine, &dir.join(format!("{}.db", engine.name()))).await?;
    let mut writer = store.connect().await?;
    seed(&mut writer).await?;
    rebuild_and_check_index(&mut writer, engine).await?;
    let search = search_query(engine, SEARCH_TERM, 20);
    let mut reader = store.connect().await?;
    ensure!(
        reader.numbers(&search).await?.len() == 20,
        "search warmup mismatch"
    );
    for round in 1..=3 {
        let (modified, mut read_now) = mpsc::channel::<usize>(1);
        let (read_complete, mut can_commit) = mpsc::channel::<()>(1);
        let read = async {
            let (mut mailbox, mut message, mut match_times) = (Vec::new(), Vec::new(), Vec::new());
            while let Some(step) = read_now.recv().await {
                let folder = 1 + step % 4;
                let id = (step as i64 * 137 + 239) % ROWS + 1;
                let now = Instant::now();
                ensure!(reader.texts(&format!("SELECT subject FROM message WHERE folder={folder} ORDER BY id DESC LIMIT 50")).await?.len() == 50,"folder rows");
                mailbox.push(now.elapsed().as_secs_f64() * 1000.);
                let now = Instant::now();
                ensure!(
                    !reader
                        .first_text(&format!("SELECT body FROM message WHERE id={id}"))
                        .await?
                        .is_empty(),
                    "body"
                );
                message.push(now.elapsed().as_secs_f64() * 1000.);
                let now = Instant::now();
                ensure!(reader.numbers(&search).await?.len() == 20, "search rows");
                match_times.push(now.elapsed().as_secs_f64() * 1000.);
                read_complete.send(()).await?;
            }
            Ok::<_, anyhow::Error>((mailbox, message, match_times))
        };
        let write = async {
            let mut commits = Vec::new();
            for step in 0..TRIALS {
                let lower = 1 + ((step + round * 137) * 29 % (ROWS as usize - 50));
                writer.batch(engine.begin()).await?;
                // This simulates a batch arriving from one mailbox, plus a small queue write.
                writer
                    .batch(&format!(
                        "UPDATE message SET seen=1-seen, body=body || ' syncbookmark'
                                        WHERE id BETWEEN {lower} AND {} AND folder IN (1,2)",
                        lower + 23
                    ))
                    .await?;
                writer
                    .store_fixture("draft", format!("edit {round}-{step}"), vec![1, 2])
                    .await?;
                modified.send(step).await?;
                can_commit
                    .recv()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("reader ended"))?;
                let now = Instant::now();
                writer.batch("COMMIT").await?;
                commits.push(now.elapsed().as_secs_f64() * 1000.);
            }
            drop(modified);
            Ok::<_, anyhow::Error>(commits)
        };
        let work = async { tokio::try_join!(read, write) };
        tokio::pin!(work);
        let mut clock = tokio::time::interval(Duration::from_millis(5));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous_tick = Instant::now();
        let mut longest_gap = Duration::ZERO;
        let mut ticks = 0;
        let ((mailbox, message, search), commits) = loop {
            tokio::select! {
                result = &mut work => {
                    longest_gap = longest_gap.max(previous_tick.elapsed());
                    break result?;
                }
                _ = clock.tick() => {
                    let now = Instant::now();
                    longest_gap = longest_gap.max(now.duration_since(previous_tick));
                    previous_tick = now;
                    ticks += 1;
                }
            }
        };
        event(
            json!({"check":"latency_ms","engine":engine.name(),"round":round,"samples":TRIALS,"order":order,
            "folder":percentiles(mailbox),"body":percentiles(message),"search":percentiles(search),
            "writer_commit":percentiles(commits), "heartbeat_ticks":ticks,
            "max_heartbeat_gap_ms":longest_gap.as_secs_f64()*1000.}),
        );
    }
    Ok(())
}

fn percentiles(mut numbers: Vec<f64>) -> serde_json::Value {
    numbers.sort_unstable_by(f64::total_cmp);
    let p = |percent: usize| {
        let index = (numbers.len() * percent).div_ceil(100) - 1;
        (numbers[index] * 1000.).round() / 1000.
    };
    json!({"p50":p(50),"p95":p(95),"p99":p(99)})
}
