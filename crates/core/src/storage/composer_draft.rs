use super::Db;
use crate::{Error, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub(super) const COMPOSER_DRAFT_KEY: &str = "composer_draft";
const MAX_DRAFT_FILES_BYTES: usize = 25 * 1024 * 1024;
const STAGED_FILE_LIFETIME: &str = "+20 minutes";

#[derive(Deserialize)]
struct DraftFile {
    id: Option<String>,
    filename: String,
    mime_type: Option<String>,
    base64: Option<String>,
    data: Option<Vec<u8>>,
}

impl DraftFile {
    fn take_contents(&mut self, remaining: usize) -> Result<Option<Vec<u8>>> {
        let bytes = match (self.base64.take(), self.data.take()) {
            (Some(encoded), None) if encoded.len() <= remaining.div_ceil(3) * 4 => STANDARD
                .decode(encoded)
                .map_err(|_| Error::Other("не удалось прочитать вложение черновика".into()))?,
            (Some(_), None) => return Err(draft_files_too_large()),
            (None, Some(bytes)) => bytes,
            (None, None) => return Ok(None),
            (Some(_), Some(_)) => {
                return Err(Error::Other("содержимое вложения указано дважды".into()));
            }
        };
        if bytes.len() > remaining {
            return Err(draft_files_too_large());
        }
        Ok(Some(bytes))
    }
}

impl Db {
    pub(super) async fn migrate_composer_draft_files(&self) -> Result<()> {
        let Some(value) = self.setting(COMPOSER_DRAFT_KEY).await? else {
            return Ok(());
        };
        let Ok(draft) = serde_json::from_str::<Value>(&value) else {
            return Ok(());
        };
        if draft
            .get("attachments")
            .and_then(Value::as_array)
            .is_some_and(|files| files.iter().any(|file| file.get("data").is_some()))
        {
            self.save_composer_draft(&value).await?;
        }
        Ok(())
    }

    pub(super) async fn save_composer_draft(&self, value: &str) -> Result<()> {
        let empty = value.is_empty();
        let value = value.to_owned();
        let (mut draft, files) = self
            .message_parse_task(move || {
                let draft: Value = if empty {
                    json!({})
                } else {
                    serde_json::from_str(&value)?
                };
                let Value::Object(mut draft) = draft else {
                    return Err(Error::Other("недопустимый формат черновика".into()));
                };
                let files: Vec<DraftFile> = match draft.remove("attachments") {
                    Some(files) => serde_json::from_value(files)?,
                    None => Vec::new(),
                };
                Ok((draft, files))
            })
            .await?;

        let _draft_write = self.composer_files_lock.lock().await;
        if let (Some(account_id), Some(key)) = (
            draft.get("account_id").and_then(Value::as_i64),
            draft.get("request_key").and_then(Value::as_str),
        ) && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM send_request_keys WHERE request_key=? AND account_id=?)",
        )
        .bind(key)
        .bind(account_id)
        .fetch_one(&self.pool)
        .await?
        {
            return Ok(());
        }
        let mut created = Vec::new();
        let saved: Result<Vec<String>> = async {
            let existing: Vec<(String, String, i64, bool)> = sqlx::query_as(
                "SELECT id,blob_ref,size,coalesce(staged_until>datetime('now'),0) FROM composer_draft_files",
            )
                    .fetch_all(&self.pool)
                    .await?;
            let existing: HashMap<_, _> = existing
                .into_iter()
                .map(|(id, reference, size, staging)| (id, (reference, size, staging)))
                .collect();
            let mut created_rows = Vec::new();
            let mut wanted = HashSet::new();
            let mut metadata = Vec::with_capacity(files.len());
            let mut remaining = MAX_DRAFT_FILES_BYTES;
            for mut file in files {
                let id = file
                    .id
                    .take()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                if !wanted.insert(id.clone()) {
                    return Err(Error::Other("вложение черновика указано дважды".into()));
                }
                let (file, upload) = self.message_parse_task(move || {
                    let upload = file.take_contents(remaining)?;
                    Ok((file, upload))
                }).await?;
                let size = if let Some((reference, size, _)) = existing.get(&id) {
                    if let Some(bytes) = upload {
                        // A missing response can cause an identical upload to be
                        // repeated. A file identifier must never silently change contents.
                        let blobs = self.blobs.clone();
                        let reference = reference.clone();
                        let identical = self.message_parse_task(move || {
                            blobs.get(&reference).map(|saved| saved == bytes)
                        })
                        .await?;
                        if !identical {
                            return Err(Error::Other(
                                "содержимое вложения изменилось, прикрепите файл заново".into(),
                            ));
                        }
                    }
                    *size as usize
                } else {
                    let bytes =
                        upload.ok_or_else(|| Error::Other("вложение черновика не найдено".into()))?;
                    let size = bytes.len();
                    let blobs = self.blobs.clone();
                    let reference = self.message_parse_task(move || blobs.put(&bytes)).await?;
                    created.push(reference.clone());
                    created_rows.push((id.clone(), reference, size));
                    size
                };
                remaining = remaining
                    .checked_sub(size)
                    .ok_or_else(draft_files_too_large)?;
                metadata.push(
                    json!({"id":id,"filename":file.filename,"mime_type":file.mime_type,"size":size}),
                );
            }
            draft.insert("attachments".into(), json!(metadata));
            let value = if empty { String::new() } else { Value::Object(draft).to_string() };
            let encrypted = self.encrypt_setting(&value)?;
            let mut tx = self.begin_write().await?;
            for (id, reference, size) in created_rows {
                sqlx::query("INSERT INTO composer_draft_files(id,blob_ref,size) VALUES(?,?,?)")
                    .bind(id).bind(reference).bind(size as i64).execute(&mut *tx).await?;
            }
            let mut removed = Vec::new();
            for (id, (reference, _, staging)) in existing {
                if wanted.contains(&id) {
                    sqlx::query("UPDATE composer_draft_files SET staged_until=NULL WHERE id=? AND staged_until IS NOT NULL")
                        .bind(id).execute(&mut *tx).await?;
                } else if !staging {
                    sqlx::query("DELETE FROM composer_draft_files WHERE id=?")
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                    removed.push(reference);
                }
            }
            sqlx::query(
                "INSERT INTO settings(key,value) VALUES(?,?)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            )
            .bind(COMPOSER_DRAFT_KEY)
            .bind(encrypted)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(removed)
        }
        .await;
        match saved {
            Ok(removed) => self.release_mail_blobs(removed).await,
            Err(error) => {
                self.release_mail_blobs(created).await;
                return Err(error);
            }
        }
        Ok(())
    }

    /// Очередь и автосохранение удерживают общую блокировку редактора.
    pub(super) async fn retire_composer_version(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        account_id: i64,
        request_key: &str,
    ) -> Result<()> {
        let value: Option<Vec<u8>> = sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
            .bind(COMPOSER_DRAFT_KEY)
            .fetch_optional(&mut **tx)
            .await?;
        let Some(value) = value else {
            return Ok(());
        };
        let Ok(draft) = serde_json::from_str::<Value>(&self.decrypt_setting(&value)?) else {
            return Ok(());
        };
        if draft["account_id"].as_i64() != Some(account_id)
            || draft["request_key"].as_str() != Some(request_key)
        {
            return Ok(());
        }
        sqlx::query("DELETE FROM settings WHERE key=?")
            .bind(COMPOSER_DRAFT_KEY)
            .execute(&mut **tx)
            .await?;
        // Редактор мог получить правки за время передачи. Вложение можно
        // повторно привязать к новой версии, пока не закончился срок хранения.
        sqlx::query("UPDATE composer_draft_files SET staged_until=datetime('now', ?) WHERE staged_until IS NULL")
            .bind(STAGED_FILE_LIFETIME).execute(&mut **tx).await?;
        Ok(())
    }

    pub async fn composer_draft_file(&self, id: &str) -> Result<Vec<u8>> {
        let reference: String =
            sqlx::query_scalar("SELECT blob_ref FROM composer_draft_files WHERE id=?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?
                .ok_or_else(|| Error::Other("вложение черновика не найдено".into()))?;
        let blobs = self.blobs.clone();
        self.message_parse_task(move || blobs.get(&reference)).await
    }

    pub async fn stage_composer_attachment(&self, bytes: Vec<u8>) -> Result<String> {
        let size = bytes.len();
        if size > MAX_DRAFT_FILES_BYTES {
            return Err(draft_files_too_large());
        }
        let id = uuid::Uuid::new_v4().to_string();
        let blobs = self.blobs.clone();
        let reference = self.message_file_task(move || blobs.put(&bytes)).await?;
        let _draft_write = self.composer_files_lock.lock().await;
        let stored = sqlx::query("INSERT INTO composer_draft_files(id,blob_ref,size,staged_until) VALUES(?,?,?,datetime('now',?))")
            .bind(&id).bind(&reference).bind(size as i64).bind(STAGED_FILE_LIFETIME).execute(&self.write_pool).await;
        if let Err(error) = stored {
            self.release_mail_blobs(vec![reference]).await;
            return Err(error.into());
        }
        Ok(id)
    }

    pub(super) async fn expire_unclaimed_composer_files(&self) -> Result<()> {
        let _draft_write = self.composer_files_lock.lock().await;
        sqlx::query("DELETE FROM composer_draft_files WHERE staged_until <= datetime('now')")
            .execute(&self.write_pool)
            .await?;
        Ok(())
    }
}

fn draft_files_too_large() -> Error {
    Error::AccountConfig("общий размер вложений черновика превышает 25 МБ".into())
}

#[cfg(test)]
mod tests {
    use super::{COMPOSER_DRAFT_KEY, json};
    use crate::storage::repo::test_storage::open_test_db;

    #[tokio::test]
    async fn fresh_staging_survives_startup_scan_and_unrelated_draft_saves() {
        let db = open_test_db("composer-staging").await;
        let abandoned = db.blobs.put(b"abandoned").unwrap();
        db.blobs.track_startup_writes();
        let in_flight = db.blobs.put(b"still needed by a writer").unwrap();
        let id = db
            .stage_composer_attachment(b"attachment".to_vec())
            .await
            .unwrap();
        db.save_composer_draft(r#"{"subject":"unrelated"}"#)
            .await
            .unwrap();
        db.collect_startup_orphans().await.unwrap();
        assert!(!db.blobs.exists(&abandoned));
        assert!(db.blobs.exists(&in_flight));
        let draft = json!({"attachments":[{"id":id,"filename":"report.txt"}]});
        db.save_composer_draft(&draft.to_string()).await.unwrap();
        assert_eq!(db.composer_draft_file(&id).await.unwrap(), b"attachment");
        db.save_composer_draft("").await.unwrap();
        assert!(db.composer_draft_file(&id).await.is_err());
        db.close().await;
    }

    #[tokio::test]
    async fn migrates_existing_draft_and_saves_edits_without_rewriting_files() {
        let db = open_test_db("composer-draft-files").await;
        let legacy = json!({"subject":"старый","attachments":[
            {"filename":"report.txt","mime_type":"text/plain","data":[97,98,99]}
        ]});
        sqlx::query("INSERT INTO settings(key,value) VALUES(?,?)")
            .bind(COMPOSER_DRAFT_KEY)
            .bind(db.encrypt_setting(&legacy.to_string()).unwrap())
            .execute(&db.write_pool)
            .await
            .unwrap();

        db.migrate_composer_draft_files().await.unwrap();
        let mut draft: serde_json::Value =
            serde_json::from_str(&db.setting(COMPOSER_DRAFT_KEY).await.unwrap().unwrap()).unwrap();
        let file = &draft["attachments"][0];
        let id = file["id"].as_str().unwrap().to_owned();
        assert_eq!(file["size"], 3);
        assert_eq!(file["filename"], "report.txt");
        assert!(file.get("data").is_none());
        assert_eq!(db.composer_draft_file(&id).await.unwrap(), b"abc");

        draft["subject"] = json!("изменённый");
        let references = db.blobs.references().unwrap();
        db.set_setting(COMPOSER_DRAFT_KEY, &draft.to_string())
            .await
            .unwrap();
        let (removed, missing) = db.garbage_collect_blobs().await.unwrap();
        assert_eq!(removed, 0);
        assert!(missing.is_empty());
        assert_eq!(db.blobs.references().unwrap(), references);

        let mut retry = draft.clone();
        retry["attachments"][0]["base64"] = json!("YWJj");
        db.set_setting(COMPOSER_DRAFT_KEY, &retry.to_string())
            .await
            .unwrap();
        retry["attachments"][0]["base64"] = json!("ZGVm");
        assert!(
            db.set_setting(COMPOSER_DRAFT_KEY, &retry.to_string())
                .await
                .is_err()
        );
        assert_eq!(db.composer_draft_file(&id).await.unwrap(), b"abc");

        draft["attachments"][0]["id"] = json!("missing");
        assert!(
            db.set_setting(COMPOSER_DRAFT_KEY, &draft.to_string())
                .await
                .is_err()
        );
        assert_eq!(db.composer_draft_file(&id).await.unwrap(), b"abc");

        let invalid_batch = json!({"attachments":[
            {"id":"new","filename":"new.txt","base64":"ZGVm"},
            {"id":"invalid","filename":"invalid.txt","base64":"!!"}
        ]});
        assert!(
            db.set_setting(COMPOSER_DRAFT_KEY, &invalid_batch.to_string())
                .await
                .is_err()
        );
        assert_eq!(db.blobs.references().unwrap(), references);

        db.set_setting(COMPOSER_DRAFT_KEY, "").await.unwrap();
        assert!(db.blobs.references().unwrap().is_empty());
        assert!(db.composer_draft_file(&id).await.is_err());
    }
}
