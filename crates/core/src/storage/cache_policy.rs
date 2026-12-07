use super::Db;
use crate::{Error, Result, model::LIMIT_BODY_PREFETCH_SIZE_MB};

#[derive(Debug, serde::Serialize)]
pub struct AccountCacheStatus {
    pub folder_ids: Option<Vec<i64>>,
    pub known_messages: i64,
    pub downloaded_messages: i64,
    pub large_missing_messages: i64,
    pub estimated_message_bytes: i64,
    pub prefetch_max_bytes: i64,
}

fn setting_key(account_id: i64) -> String {
    format!("cache_folders:{account_id}")
}

impl Db {
    pub(crate) async fn account_cache_folders(&self, account_id: i64) -> Result<Option<Vec<i64>>> {
        self.setting(&setting_key(account_id))
            .await?
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map(|folders| folders.flatten())
            .map_err(Into::into)
    }

    pub async fn set_account_cache_folders(
        &self,
        account_id: i64,
        folder_ids: Option<Vec<i64>>,
    ) -> Result<()> {
        let folder_ids = folder_ids.map(|mut ids| {
            ids.sort_unstable();
            ids.dedup();
            ids
        });
        let serialized = serde_json::to_string(&folder_ids)?;
        if let Some(ids) = &folder_ids {
            let valid: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM folders WHERE account_id=?
                    AND id IN (SELECT value FROM json_each(?))",
            )
            .bind(account_id)
            .bind(&serialized)
            .fetch_one(&self.pool)
            .await?;
            if valid != ids.len() as i64 {
                return Err(Error::AccountConfig(
                    "Папка не принадлежит этому почтовому ящику".into(),
                ));
            }
        }
        self.set_setting(&setting_key(account_id), &serialized)
            .await
    }

    pub async fn account_cache_status(
        &self,
        account_id: i64,
        retention_days: i64,
    ) -> Result<AccountCacheStatus> {
        let folder_ids = self.account_cache_folders(account_id).await?;
        let folders = folder_ids.as_ref().map(serde_json::to_string).transpose()?;
        let days = (retention_days > 0).then(|| format!("-{retention_days} days"));
        let size_limit = self.limit(LIMIT_BODY_PREFETCH_SIZE_MB) * 1024 * 1024;
        let (known_messages, downloaded_messages, large_missing_messages, estimated_message_bytes) =
            sqlx::query_as(
                "WITH eligible AS (
                    SELECT CASE WHEN (a.provider='gmail' OR a.backend_kind='jmap') AND m.remote_id IS NOT NULL
                                THEN 'remote:' || m.remote_id ELSE 'local:' || m.id END AS identity,
                           (m.body_fetched=1 AND m.raw_blob_ref IS NOT NULL) AS downloaded,
                           coalesce(m.size, 0) AS bytes,
                           m.raw_blob_ref
                    FROM messages m JOIN accounts a ON a.id=m.account_id
                    WHERE m.account_id=?
                      AND (?2 IS NULL OR coalesce(m.received_at_ms, unixepoch(m.date)*1000)
                           >= unixepoch('now', ?2)*1000)
                      AND (?3 IS NULL OR m.folder_id IN (SELECT value FROM json_each(?3)))
                ), identities AS (
                    SELECT max(downloaded) AS downloaded, max(bytes) AS bytes
                    FROM eligible GROUP BY identity
                )
                SELECT count(*), coalesce(sum(downloaded),0),
                    coalesce(sum(downloaded=0 AND bytes>?4),0),
                    (SELECT coalesce(sum(bytes),0) FROM (
                        SELECT max(bytes) AS bytes FROM eligible
                        WHERE downloaded=1 GROUP BY raw_blob_ref))
                FROM identities",
            )
            .bind(account_id)
            .bind(days.as_deref())
            .bind(folders.as_deref())
            .bind(size_limit)
            .fetch_one(&self.pool)
            .await?;
        Ok(AccountCacheStatus {
            folder_ids,
            known_messages,
            downloaded_messages,
            large_missing_messages,
            estimated_message_bytes,
            prefetch_max_bytes: size_limit,
        })
    }
}
