use std::{fs, io::Read, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use futures::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, Row, SqliteConnection};
use sqlx_turso_core::Turso;
use truemail_core::{
    crypto::{DatabaseKey, StorageCrypto, import_keys_from_backup},
    search::TursoSearch,
    storage::{
        BLOB_DIRECTORY, DATABASE_FILENAME, Db, LEGACY_BLOB_DIRECTORY, LEGACY_DATABASE_FILENAME,
        LEGACY_PLAINTEXT_BACKUP,
    },
};
use zeroize::Zeroizing;

const PENDING_IMPORT: &str = ".truemail-import-pending";
const VERIFIED_SQLCIPHER_IMPORT: &str = "verified_sqlcipher_import_v1";

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().context(
        "Укажите каталог данных закрытого truemail и при необходимости файл резервной копии ключей",
    )?;
    if path == "--help" || path == "-h" {
        println!("truemail-import <каталог данных> [резервная копия ключей]");
        return Ok(());
    }
    let archive = args.next();
    ensure!(args.next().is_none(), "указаны лишние аргументы");
    let path = Path::new(&path).canonicalize()?;
    let (crypto, database_key) = match archive {
        Some(archive) => {
            let contents = fs::read_to_string(&archive)
                .context("не удалось прочитать резервную копию ключей")?;
            let password = Zeroizing::new(rpassword::prompt_password(
                "Пароль резервной копии ключей ",
            )?);
            import_keys_from_backup(&contents, &password)?
        }
        None => (StorageCrypto::open(&path)?, DatabaseKey::open()?),
    };
    import(&path, Arc::new(crypto), &database_key).await
}

async fn import(profile: &Path, crypto: Arc<StorageCrypto>, key: &DatabaseKey) -> Result<()> {
    let final_path = profile.join(DATABASE_FILENAME);
    let legacy_file = profile.join(LEGACY_DATABASE_FILENAME);
    let plaintext_backup = profile.join(LEGACY_PLAINTEXT_BACKUP);
    if final_path.exists() {
        ensure!(
            legacy_file.is_file() && plaintext_backup.is_file(),
            "у профиля уже есть база Turso"
        );
    }
    let source_path = match fs::symlink_metadata(&legacy_file) {
        Ok(_) => &legacy_file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => &plaintext_backup,
        Err(error) => return Err(error.into()),
    };
    let mut header = [0; 16];
    fs::File::open(source_path)?.read_exact(&mut header)?;
    let encrypted = &header != b"SQLite format 3\0";
    let mut options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(source_path)
        .create_if_missing(false);
    if encrypted {
        options = options.pragma("key", key.legacy_sqlcipher_pragma().to_string());
    }
    let options = options
        .pragma("temp_store", "MEMORY")
        .disable_statement_logging();
    let mut source = SqliteConnection::connect_with(&options)
        .await
        .context("открытие прежней базы")?;
    // Keep the legacy writer locked until the new database is published.
    let mut snapshot = source
        .begin_with("BEGIN IMMEDIATE")
        .await
        .context("не удалось заблокировать прежнюю базу, закройте truemail")?;
    if final_path.exists() {
        ensure!(
            encrypted && source_path == &legacy_file && plaintext_backup.is_file(),
            "у профиля уже есть база Turso"
        );
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_schema")
            .fetch_one(&mut *snapshot)
            .await?;
        let current = Db::open_with_database_key(profile, crypto, key).await?;
        let verified: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM storage_meta WHERE key=? AND value='1')",
        )
        .bind(VERIFIED_SQLCIPHER_IMPORT)
        .fetch_one(&current.pool)
        .await?;
        current.close().await;
        ensure!(
            verified,
            "в базе Turso отсутствует отметка завершённого переноса SQLCipher"
        );
        snapshot.rollback().await?;
        source.close().await?;
        remove_previous_migration_backup(profile)
            .context("очистка временной копии прежней миграции")?;
        println!("Временная копия прежней миграции удалена");
        return Ok(());
    }

    let stage = tempfile::Builder::new()
        .prefix(".truemail-import-")
        .tempdir_in(profile)?;
    let target = Db::open_with_database_key(stage.path(), crypto, key).await?;
    target.migrate_schema().await?;

    let tables = sqlx::query_scalar::<_, String>(
        "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
    ).fetch_all(&mut *snapshot).await?;
    let mut dst = target.write_pool.acquire().await?;
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *dst)
        .await?;
    let mut tx = Connection::begin(&mut *dst).await?;
    for table in tables {
        if table == "_sqlx_migrations" || table.starts_with("messages_fts") {
            continue;
        }
        let rows = copy_table(&mut snapshot, &mut tx, &table)
            .await
            .with_context(|| format!("перенос таблицы {table}"))?;
        println!("{table}: {rows}");
    }
    let documents: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='messages_fts' AND type='table')",
    )
    .fetch_one(&mut *snapshot)
    .await?;
    if documents != 0 {
        let mut rows = sqlx::query_as::<_, (i64, String)>(
            "SELECT rowid,body FROM messages_fts WHERE rowid IN (SELECT id FROM messages)",
        )
        .fetch(&mut *snapshot);
        while let Some((id, body)) = rows.try_next().await? {
            sqlx::query("UPDATE message_search SET body=? WHERE message_id=?")
                .bind(body)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
    }
    check_foreign_keys(&mut tx).await?;
    tx.commit().await?;
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *dst)
        .await?;
    drop(dst);
    TursoSearch::new(target.clone()).refresh_dirty().await?;
    let missing_copies = target
        .import_legacy_blobs(profile.join(LEGACY_BLOB_DIRECTORY))
        .await
        .context("перенос зашифрованных файлов профиля")?;
    if missing_copies > 0 {
        eprintln!("Файлы для повторной загрузки с почтового сервера - {missing_copies}");
    }
    if encrypted && source_path == &legacy_file {
        sqlx::query("INSERT OR REPLACE INTO storage_meta(key,value) VALUES(?,'1')")
            .bind(VERIFIED_SQLCIPHER_IMPORT)
            .execute(&target.write_pool)
            .await?;
    }
    target.checkpoint_and_close().await?;
    drop(target);

    publish(stage.path(), profile)?;
    // On Windows an open SQLCipher handle can prevent removal of another link.
    snapshot.rollback().await?;
    source.close().await?;
    if encrypted
        && source_path == &legacy_file
        && let Err(error) = remove_previous_migration_backup(profile)
    {
        eprintln!(
            "Перенос завершён. Повторите запуск утилиты для очистки временной копии прежней миграции - {error}"
        );
    }
    println!("Готово: {}", final_path.display());
    Ok(())
}

fn remove_previous_migration_backup(profile: &Path) -> std::io::Result<()> {
    for suffix in ["-wal", "-shm", ""] {
        let path = profile.join(format!("{LEGACY_PLAINTEXT_BACKUP}{suffix}"));
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_file() {
            return Err(std::io::Error::other(
                "временная копия не является обычным файлом",
            ));
        }
        let mut options = fs::OpenOptions::new();
        options.write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let mut file = options.open(&path)?;
        let opened = file.metadata()?;
        if !opened.is_file() {
            return Err(std::io::Error::other(
                "временная копия не является обычным файлом",
            ));
        }
        if has_single_link(&file)? {
            std::io::copy(&mut std::io::repeat(0).take(opened.len()), &mut file)?;
            file.sync_all()?;
        }
        drop(file);
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(unix)]
fn has_single_link(file: &fs::File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;

    Ok(file.metadata()?.nlink() == 1)
}

#[cfg(windows)]
fn has_single_link(file: &fs::File) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // Both the file handle and the output structure stay live for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::other("временная копия находится по ссылке"));
    }
    Ok(info.nNumberOfLinks == 1)
}

fn publish(stage: &Path, profile: &Path) -> Result<()> {
    let staged_file = stage.join(DATABASE_FILENAME);
    fs::OpenOptions::new()
        .write(true)
        .open(&staged_file)?
        .sync_all()?;
    let staged_blobs = stage.join(BLOB_DIRECTORY);
    let final_blobs = profile.join(BLOB_DIRECTORY);
    if final_blobs.exists() {
        ensure!(
            final_blobs.join(PENDING_IMPORT).is_file(),
            "в каталоге уже есть файлы Turso"
        );
        let interrupted = tempfile::Builder::new()
            .prefix(".truemail-import-interrupted-")
            .tempdir_in(profile)?;
        fs::rename(&final_blobs, interrupted.path().join(BLOB_DIRECTORY))?;
        let _ = interrupted.keep();
    }

    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged_blobs.join(PENDING_IMPORT))?
        .sync_all()?;
    fs::rename(&staged_blobs, &final_blobs)?;
    // A hard link publishes the encrypted file atomically without replacing an
    // existing destination. Staging and profile reside on the same volume.
    if let Err(error) = fs::hard_link(&staged_file, profile.join(DATABASE_FILENAME)) {
        let _ = fs::rename(&final_blobs, &staged_blobs);
        return Err(error.into());
    }
    let _ = fs::remove_file(final_blobs.join(PENDING_IMPORT));
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Field {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

fn identifier(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn fields<R: Row>(row: R, count: usize) -> Result<Vec<Field>>
where
    usize: sqlx::ColumnIndex<R>,
    for<'r> i64: sqlx::Decode<'r, R::Database>,
    for<'r> f64: sqlx::Decode<'r, R::Database>,
    for<'r> String: sqlx::Decode<'r, R::Database>,
    for<'r> Vec<u8>: sqlx::Decode<'r, R::Database>,
{
    (0..count)
        .map(|pos| {
            let kind: String = row.try_get_unchecked(pos * 2)?;
            Ok(match kind.as_str() {
                "null" => Field::Null,
                "integer" => Field::Integer(row.try_get_unchecked(pos * 2 + 1)?),
                "real" => Field::Real(row.try_get_unchecked(pos * 2 + 1)?),
                "text" => Field::Text(row.try_get_unchecked(pos * 2 + 1)?),
                "blob" => Field::Blob(row.try_get_unchecked(pos * 2 + 1)?),
                _ => anyhow::bail!("неожиданный тип значения {kind}"),
            })
        })
        .collect()
}

fn fingerprint(hash: &mut Sha256, fields: &[Field]) {
    for field in fields {
        match field {
            Field::Null => hash.update([0]),
            Field::Integer(v) => {
                hash.update([1]);
                hash.update(v.to_le_bytes());
            }
            Field::Real(v) => {
                hash.update([2]);
                hash.update(v.to_bits().to_le_bytes());
            }
            Field::Text(s) => {
                hash.update([3]);
                hash.update((s.len() as u64).to_le_bytes());
                hash.update(s.as_bytes());
            }
            Field::Blob(b) => {
                hash.update([4]);
                hash.update((b.len() as u64).to_le_bytes());
                hash.update(b);
            }
        }
    }
}

async fn copy_table(
    source: &mut SqliteConnection,
    target: &mut sqlx_turso_core::TursoConnection,
    table: &str,
) -> Result<u64> {
    let name = identifier(table);
    let schema = format!("PRAGMA table_info({name})");
    let columns = sqlx::query(AssertSqlSafe(schema.clone()))
        .fetch_all(&mut *source)
        .await?;
    let dest_columns = sqlx::query(AssertSqlSafe(schema))
        .fetch_all(&mut *target)
        .await?;
    let mut source_cols = Vec::new();
    let mut primary_key = Vec::new();
    for row in columns {
        let column: String = row.try_get(1)?;
        let key_order: i64 = row.try_get(5)?;
        if key_order > 0 {
            primary_key.push((key_order, column.clone()));
        }
        source_cols.push(column);
    }
    let dest_cols = dest_columns
        .iter()
        .map(|row| row.try_get::<String, _>(1))
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(
        !source_cols.is_empty() && source_cols.iter().all(|c| dest_cols.contains(c)),
        "целевая схема не содержит все поля прежней базы"
    );

    let quoted = source_cols
        .iter()
        .map(|col| identifier(col))
        .collect::<Vec<_>>();
    let projection = quoted
        .iter()
        .map(|col| format!("typeof({col}),{col}"))
        .collect::<Vec<_>>()
        .join(",");
    primary_key.sort_by_key(|(order, _)| *order);
    let mut sort_columns = primary_key
        .iter()
        .map(|(_, column)| identifier(column))
        .collect::<Vec<_>>();
    if sort_columns.is_empty() {
        sort_columns.clone_from(&quoted);
    }
    let sort = sort_columns
        .iter()
        .map(|col| format!("{col} COLLATE BINARY"))
        .collect::<Vec<_>>()
        .join(",");
    let read = format!("SELECT {projection} FROM {name} ORDER BY {sort}");
    let params = vec!["?"; quoted.len()].join(",");
    let insert = format!("INSERT INTO {name}({}) VALUES({params})", quoted.join(","));
    sqlx::query(AssertSqlSafe(format!("DELETE FROM {name}")))
        .execute(&mut *target)
        .await?;

    let mut rows = sqlx::query(AssertSqlSafe(read.clone())).fetch(source);
    let mut expected = Sha256::new();
    let mut count = 0u64;
    while let Some(row) = rows.try_next().await? {
        let data = fields(row, quoted.len())?;
        fingerprint(&mut expected, &data);
        let mut insert = sqlx::query::<Turso>(AssertSqlSafe(insert.as_str()));
        for value in data {
            insert = match value {
                Field::Null => insert.bind(None::<i64>),
                Field::Integer(v) => insert.bind(v),
                Field::Real(v) => insert.bind(v),
                Field::Text(v) => insert.bind(v),
                Field::Blob(v) => insert.bind(v),
            };
        }
        insert.execute(&mut *target).await?;
        count += 1;
    }
    let mut stored = sqlx::query(AssertSqlSafe(read)).fetch(target);
    let mut actual = Sha256::new();
    let mut actual_count = 0u64;
    while let Some(row) = stored.try_next().await? {
        fingerprint(&mut actual, &fields(row, quoted.len())?);
        actual_count += 1;
    }
    ensure!(
        count == actual_count && expected.finalize() == actual.finalize(),
        "содержимое перенесённой таблицы отличается"
    );
    Ok(count)
}

async fn check_foreign_keys(conn: &mut sqlx_turso_core::TursoConnection) -> Result<()> {
    let tables = sqlx::query_scalar::<_, String>(
        "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(&mut *conn)
    .await?;
    for table in tables {
        let name = identifier(&table);
        let keys = sqlx::query(AssertSqlSafe(format!("PRAGMA foreign_key_list({name})")))
            .fetch_all(&mut *conn)
            .await?;
        let mut clauses = std::collections::BTreeMap::<i64, (String, Vec<(String, String)>)>::new();
        for row in keys {
            let id: i64 = row.try_get(0)?;
            let parent: String = row.try_get(2)?;
            let child_col: String = row.try_get(3)?;
            let parent_col: String = row.try_get(4)?;
            clauses
                .entry(id)
                .or_insert_with(|| (parent, Vec::new()))
                .1
                .push((child_col, parent_col));
        }
        for (parent, cols) in clauses.into_values() {
            let parent = identifier(&parent);
            let defined = cols
                .iter()
                .map(|(from, _)| format!("c.{} IS NOT NULL", identifier(from)))
                .collect::<Vec<_>>()
                .join(" AND ");
            let equal = cols
                .iter()
                .map(|(from, to)| format!("p.{}=c.{}", identifier(to), identifier(from)))
                .collect::<Vec<_>>()
                .join(" AND ");
            let orphan: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT EXISTS(SELECT 1 FROM {name} c WHERE {defined} AND NOT EXISTS(SELECT 1 FROM {parent} p WHERE {equal}))"
            ))).fetch_one(&mut *conn).await?;
            ensure!(orphan == 0, "нарушены связи в перенесённой таблице {table}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use truemail_core::search::{SearchIndex, prefix_query};

    #[tokio::test]
    async fn imports_released_profile() -> Result<()> {
        verify_encrypted_profile(69).await
    }

    #[tokio::test]
    async fn imports_last_sqlcipher_development_profile() -> Result<()> {
        verify_encrypted_profile(73).await
    }

    #[tokio::test]
    async fn imports_the_only_copy_left_by_an_interrupted_plaintext_conversion() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let source = profile.path().join(LEGACY_PLAINTEXT_BACKUP);
        let mut old = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&source)
                .create_if_missing(true),
        )
        .await?;
        sqlx::raw_sql(include_str!(
            "../../../crates/core/migrations/0001_accounts.sql"
        ))
        .execute(&mut old)
        .await?;
        sqlx::query(
            "INSERT INTO accounts(id,uuid,email,provider,backend_kind,auth_kind)
            VALUES(19,'interrupted','archive@example.test','generic','imap','password')",
        )
        .execute(&mut old)
        .await?;
        old.close().await?;
        let before = fs::read(&source)?;
        assert!(before.starts_with(b"SQLite format 3\0"));
        let crypto = Arc::new(StorageCrypto::from_key([8; 32]));
        let key = DatabaseKey::from_key([7; 32]);
        assert!(
            Db::open_with_database_key(profile.path(), crypto.clone(), &key)
                .await
                .is_err()
        );
        import(profile.path(), crypto.clone(), &key).await?;
        let db = Db::open_with_database_key(profile.path(), crypto, &key).await?;
        let id: i64 = sqlx::query_scalar("SELECT id FROM accounts")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(id, 19);
        assert_eq!(fs::read(&source)?, before);
        db.close().await;
        Ok(())
    }

    async fn verify_encrypted_profile(version: u32) -> Result<()> {
        let profile = tempfile::tempdir()?;
        let path = profile.path().join(LEGACY_DATABASE_FILENAME);
        let crypto = Arc::new(StorageCrypto::from_key([8; 32]));
        let database_key = DatabaseKey::from_key([7; 32]);
        let blobs = truemail_core::storage::BlobStore::new(
            profile.path().join(LEGACY_BLOB_DIRECTORY),
            crypto.clone(),
        )?;
        let mime = b"Subject: Project in Turso\r\nFrom: sample@example.test\r\n\r\nStored letter";
        let reference = blobs.put(mime)?;
        let missing_mail = blobs.put(b"previously downloaded server copy")?;
        blobs.remove(&missing_mail)?;
        let queued_body = r#"{"body_text":"В очереди","body_html":null}"#.as_bytes();
        let queued_body_reference = blobs.put(queued_body)?;
        let contact_photo = blobs.put(b"fixture contact photo")?;

        let mut old = SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .pragma("key", database_key.legacy_sqlcipher_pragma().to_string()),
        )
        .await?;
        let package = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source_migrations = package.join("../../crates/core/migrations");
        let legacy_migrations = package.join("tests/legacy-migrations");
        let mut migrations =
            fs::read_dir(source_migrations)?.collect::<std::io::Result<Vec<_>>>()?;
        migrations.sort_by_key(|file| file.file_name());
        for entry in migrations {
            let filename = entry.file_name();
            let filename = filename.to_string_lossy();
            let Some((number, _)) = filename.split_once('_') else {
                continue;
            };
            if number.parse::<u32>()? > version {
                continue;
            }
            let legacy = legacy_migrations.join(entry.file_name());
            let migration = fs::read_to_string(if legacy.is_file() {
                legacy
            } else {
                entry.path()
            })?;
            // Only checked-in migration files are read by this fixture.
            sqlx::raw_sql(AssertSqlSafe(migration))
                .execute(&mut old)
                .await?;
        }
        sqlx::raw_sql(
            "INSERT INTO accounts(id,uuid,email,provider,backend_kind,auth_kind)
                VALUES(9,'migration-fixture','sample@example.test','generic','imap','password');
             INSERT INTO folders(id,account_id,remote_path,display_name,role)
                VALUES(10,9,'Drafts','Drafts','drafts');
             INSERT INTO folders(id,account_id,remote_path,display_name,role)
                VALUES(11,9,'INBOX','Inbox','inbox');
             INSERT INTO settings(key,value) VALUES('composer_draft','{\"subject\":\"draft for migration\"}');",
        ).execute(&mut old).await?;
        sqlx::query("INSERT INTO contacts(id,account_id,display_name,photo_blob_ref) VALUES(14,9,'Contact',?)")
            .bind(&contact_photo).execute(&mut old).await?;
        let payload = format!(
            r#"{{"version":2,"from":"sample@example.test","to":[],"cc":[],"bcc":[],"subject":"Queued","message_id":"fixture@example.test","body_ref":"{queued_body_reference}"}}"#
        );
        sqlx::query("INSERT INTO outbox_ops(id,account_id,op_kind,payload,status) VALUES(42,9,'send',?,'uncertain')")
            .bind(payload).execute(&mut old).await?;
        sqlx::query("INSERT INTO messages(id,account_id,folder_id,uid,draft,subject,raw_blob_ref,body_fetched)
            VALUES(31,9,10,5,1,'Project in Turso',?,1)")
            .bind(&reference).execute(&mut old).await?;
        sqlx::query("UPDATE messages_fts SET body='квартальный отчёт' WHERE rowid=31")
            .execute(&mut old)
            .await?;
        sqlx::query(
            "INSERT INTO messages(id,account_id,folder_id,uid,subject,raw_blob_ref,body_fetched)
            VALUES(32,9,11,101,'Server copy',?,1)",
        )
        .bind(missing_mail)
        .execute(&mut old)
        .await?;
        old.close().await?;
        let original = std::fs::read(&path)?;
        assert!(!original.starts_with(b"SQLite format 3\0"));
        let obsolete = profile.path().join(LEGACY_PLAINTEXT_BACKUP);
        fs::write(&obsolete, b"old migration residue")?;

        assert!(
            import(
                profile.path(),
                crypto.clone(),
                &DatabaseKey::from_key([1; 32])
            )
            .await
            .is_err()
        );
        assert!(!profile.path().join(DATABASE_FILENAME).exists());
        assert!(obsolete.is_file());
        if version == 69 {
            let queued_path = profile
                .path()
                .join(LEGACY_BLOB_DIRECTORY)
                .join(&queued_body_reference);
            let encrypted = fs::read(&queued_path)?;
            fs::remove_file(&queued_path)?;
            let error = import(profile.path(), crypto.clone(), &database_key)
                .await
                .expect_err("the local outbox body cannot be recovered from a server");
            assert!(format!("{error:#}").contains("исходящей очереди"));
            assert!(!profile.path().join(DATABASE_FILENAME).exists());
            fs::write(queued_path, encrypted)?;
        }
        let interrupted = profile.path().join(BLOB_DIRECTORY);
        fs::create_dir(&interrupted)?;
        fs::write(interrupted.join(PENDING_IMPORT), b"")?;
        fs::write(interrupted.join("old-attempt"), b"retained")?;
        import(profile.path(), crypto.clone(), &database_key).await?;
        assert!(!obsolete.exists());
        if version == 69 {
            fs::write(&obsolete, b"old migration residue")?;
            assert!(
                import(
                    profile.path(),
                    crypto.clone(),
                    &DatabaseKey::from_key([1; 32])
                )
                .await
                .is_err()
            );
            assert_eq!(fs::read(&obsolete)?, b"old migration residue");
            import(profile.path(), crypto.clone(), &database_key).await?;
            assert!(!obsolete.exists());
            fs::hard_link(&path, &obsolete)?;
            import(profile.path(), crypto.clone(), &database_key).await?;
            assert!(!obsolete.exists());
            assert_eq!(fs::read(&path)?, original);
        }
        assert!(
            import(profile.path(), crypto.clone(), &database_key)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&path)?, original);
        let preserved = fs::read_dir(profile.path())?
            .filter_map(std::result::Result::ok)
            .any(|entry| {
                entry
                    .path()
                    .join(BLOB_DIRECTORY)
                    .join("old-attempt")
                    .is_file()
            });
        assert!(preserved);
        let db = Db::open_with_database_key(profile.path(), crypto, &database_key).await?;
        let queued: (i64, String) = sqlx::query_as("SELECT id,status FROM outbox_ops")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(queued, (42, "uncertain".into()));
        let draft: (i64, i64, String) =
            sqlx::query_as("SELECT id,draft,raw_blob_ref FROM messages WHERE id=31")
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(draft, (31, 1, reference.clone()));
        assert_eq!(db.blobs.get(&reference)?, mime);
        assert_eq!(db.blobs.get(&queued_body_reference)?, queued_body);
        assert_eq!(db.blobs.get(&contact_photo)?, b"fixture contact photo");
        let server_copy_cached: bool =
            sqlx::query_scalar("SELECT body_fetched FROM messages WHERE id=32")
                .fetch_one(&db.pool)
                .await?;
        assert!(!server_copy_cached);
        db.migrate().await?;
        let draft_payload = db.setting("composer_draft").await?;
        assert_eq!(
            draft_payload.as_deref(),
            Some(r#"{"subject":"draft for migration"}"#)
        );
        let index = TursoSearch::new(db.clone());
        assert_eq!(
            index.search(&prefix_query("квар").unwrap(), 10).await?,
            vec![31]
        );
        db.blobs.remove(&reference)?;
        assert_eq!(blobs.get(&reference)?, mime);
        db.close().await;
        Ok(())
    }
}
