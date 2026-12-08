use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use sqlx::{AssertSqlSafe, Connection as _, Row as _, sqlite::SqliteConnectOptions};

pub const FIXTURE_KEY: &str = "18c239e9be37737d5899ec301b42f73c27f5a73502c44344ede8d136247ee5ac";
pub const WRONG_FIXTURE_KEY: &str =
    "38c239e9be37737d5899ec301b42f73c27f5a73502c44344ede8d136247ee5ac";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    SqlCipher,
    TursoWal,
    TursoMvcc,
}

impl Engine {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "sqlcipher" => Ok(Self::SqlCipher),
            "turso-wal" => Ok(Self::TursoWal),
            "turso-mvcc" => Ok(Self::TursoMvcc),
            _ => anyhow::bail!("unknown engine {name}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::SqlCipher => "sqlcipher",
            Self::TursoWal => "turso-wal",
            Self::TursoMvcc => "turso-mvcc",
        }
    }

    pub fn begin(self) -> &'static str {
        match self {
            Self::TursoMvcc => "BEGIN CONCURRENT",
            _ => "BEGIN IMMEDIATE",
        }
    }
}

pub enum Database {
    SqlCipher(SqliteConnectOptions),
    Turso(turso::Database),
}

impl Database {
    pub async fn open(
        engine: Engine,
        path: &Path,
        key: Option<&str>,
        create: bool,
    ) -> Result<Self> {
        Ok(match engine {
            Engine::SqlCipher => {
                let mut options = SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(create)
                    .foreign_keys(true)
                    .pragma("secure_delete", "ON")
                    .busy_timeout(Duration::ZERO);
                if let Some(key) = key {
                    options = options.pragma("key", format!("\"x'{key}'\""));
                }
                Self::SqlCipher(options)
            }
            _ => {
                ensure!(create || path.is_file(), "fixture database missing");
                let path = path.to_str().context("non-UTF-8 fixture path")?;
                let mut builder = turso::Builder::new_local(path).experimental_index_method(true);
                if let Some(key) = key {
                    builder = builder.experimental_encryption(true).with_encryption(
                        turso_sdk_kit::rsapi::EncryptionOpts {
                            cipher: "aes256gcm".into(),
                            hexkey: key.into(),
                        },
                    );
                }
                Self::Turso(builder.build().await?)
            }
        })
    }

    pub async fn connect(&self) -> Result<Connection> {
        let mut connection = match self {
            Self::SqlCipher(options) => {
                Connection::SqlCipher(sqlx::SqliteConnection::connect_with(options).await?)
            }
            Self::Turso(database) => Connection::Turso(database.connect()?),
        };
        connection
            .batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
            .await?;
        Ok(connection)
    }

    pub async fn create(engine: Engine, path: &Path) -> Result<Self> {
        let database = Self::open(engine, path, Some(FIXTURE_KEY), true).await?;
        let mut conn = database.connect().await?;
        let (sql, expected) = match engine {
            Engine::TursoMvcc => ("PRAGMA journal_mode=mvcc", "mvcc"),
            _ => ("PRAGMA journal_mode=wal", "wal"),
        };
        ensure!(
            conn.first_text(sql).await?.eq_ignore_ascii_case(expected),
            "journal mode"
        );
        ensure!(
            conn.first_number("PRAGMA synchronous").await? == 2,
            "FULL synchronous"
        );
        conn.close().await?;
        Ok(database)
    }
}

pub enum Connection {
    SqlCipher(sqlx::SqliteConnection),
    Turso(turso::Connection),
}

impl Connection {
    pub async fn close(self) -> Result<()> {
        if let Self::SqlCipher(connection) = self {
            connection.close().await?;
        }
        Ok(())
    }

    pub async fn batch(&mut self, sql: &str) -> Result<()> {
        match self {
            Self::SqlCipher(conn) => {
                sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(&mut *conn)
                    .await?;
            }
            Self::Turso(conn) => conn.execute_batch(sql).await?,
        }
        Ok(())
    }

    pub async fn numbers(&mut self, sql: &str) -> Result<Vec<i64>> {
        match self {
            Self::SqlCipher(conn) => Ok(sqlx::query_scalar(AssertSqlSafe(sql))
                .fetch_all(&mut *conn)
                .await?),
            Self::Turso(conn) => {
                let mut rows = conn.query(sql, ()).await?;
                let mut result = Vec::new();
                while let Some(row) = rows.next().await? {
                    result.push(row.get(0)?);
                }
                Ok(result)
            }
        }
    }

    pub async fn first_number(&mut self, sql: &str) -> Result<i64> {
        self.numbers(sql)
            .await?
            .into_iter()
            .next()
            .context("no numeric rows")
    }

    pub async fn texts(&mut self, sql: &str) -> Result<Vec<String>> {
        match self {
            Self::SqlCipher(conn) => Ok(sqlx::query_scalar(AssertSqlSafe(sql))
                .fetch_all(&mut *conn)
                .await?),
            Self::Turso(conn) => {
                let mut rows = conn.query(sql, ()).await?;
                let mut result = Vec::new();
                while let Some(row) = rows.next().await? {
                    result.push(row.get(0)?);
                }
                Ok(result)
            }
        }
    }

    pub async fn first_text(&mut self, sql: &str) -> Result<String> {
        self.texts(sql)
            .await?
            .into_iter()
            .next()
            .context("no text rows")
    }

    pub async fn insert_archive_row(
        &mut self,
        id: i64,
        folder: i64,
        subject: String,
        body: String,
    ) -> Result<()> {
        let sql = "INSERT INTO message(id,folder,subject,body) VALUES(?1,?2,?3,?4)";
        match self {
            Self::SqlCipher(conn) => {
                sqlx::query(sql)
                    .bind(id)
                    .bind(folder)
                    .bind(subject)
                    .bind(body)
                    .execute(&mut *conn)
                    .await?;
            }
            Self::Turso(conn) => {
                conn.execute(sql, turso::params![id, folder, subject, body])
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn store_fixture(&mut self, entity: &str, body: String, data: Vec<u8>) -> Result<()> {
        let sql = "INSERT INTO durable(entity,body,data) VALUES(?1,?2,?3)
                   ON CONFLICT(entity) DO UPDATE SET body=excluded.body,data=excluded.data";
        match self {
            Self::SqlCipher(conn) => {
                sqlx::query(sql)
                    .bind(entity)
                    .bind(body)
                    .bind(data)
                    .execute(&mut *conn)
                    .await?;
            }
            Self::Turso(conn) => {
                conn.execute(sql, turso::params![entity, body, data])
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn archive_page(
        &mut self,
        after: i64,
    ) -> Result<Vec<(i64, i64, String, String, i64)>> {
        let sql =
            "SELECT id,folder,subject,body,seen FROM message WHERE id>?1 ORDER BY id LIMIT 250";
        match self {
            Self::SqlCipher(conn) => {
                let rows = sqlx::query(sql).bind(after).fetch_all(&mut *conn).await?;
                rows.into_iter()
                    .map(|r| {
                        Ok((
                            r.try_get(0)?,
                            r.try_get(1)?,
                            r.try_get(2)?,
                            r.try_get(3)?,
                            r.try_get(4)?,
                        ))
                    })
                    .collect()
            }
            Self::Turso(conn) => {
                let mut rows = conn.query(sql, [after]).await?;
                let mut result = Vec::new();
                while let Some(r) = rows.next().await? {
                    result.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?));
                }
                Ok(result)
            }
        }
    }

    pub async fn inspect_fixture(&mut self) -> Result<Vec<(String, String, Vec<u8>)>> {
        let sql = "SELECT entity,body,data FROM durable ORDER BY entity";
        match self {
            Self::SqlCipher(conn) => {
                let rows = sqlx::query(sql).fetch_all(&mut *conn).await?;
                rows.into_iter()
                    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?)))
                    .collect()
            }
            Self::Turso(conn) => {
                let mut rows = conn.query(sql, ()).await?;
                let mut result = Vec::new();
                while let Some(r) = rows.next().await? {
                    result.push((r.get(0)?, r.get(1)?, r.get(2)?));
                }
                Ok(result)
            }
        }
    }
}
