//! Локальное хранилище (Turso через SQLx). Весь файл БД, включая WAL,
//! метаданные и FTS, зашифрован; чувствительные значения дополнительно
//! шифруются на уровне приложения.

mod blobs;
mod cache_policy;
mod composer_draft;
#[cfg(test)]
mod concurrency_scenarios;
pub mod encoded_words;
#[cfg(test)]
mod flag_due_dates_scenarios;
#[cfg(test)]
mod folder_counts_scenarios;
pub mod ignored_conversations;
#[cfg(test)]
mod limit_scenarios;
#[cfg(test)]
mod migration_scenarios;
pub mod out_of_office;
#[cfg(test)]
mod out_of_office_scenarios;
pub mod outbox_send;
#[cfg(test)]
mod paging_scenarios;
#[cfg(test)]
mod pinned_messages_scenarios;
#[cfg(test)]
mod queue_lifecycle_scenarios;
#[cfg(test)]
mod quick_steps_scenarios;
pub mod recipient_history;
#[cfg(test)]
mod recipient_history_scenarios;
pub mod repo;
#[cfg(test)]
mod repository_scenarios;
#[cfg(test)]
mod search_lifecycle_scenarios;
#[cfg(test)]
mod send_scenarios;
pub mod sender_policies;
pub mod sender_sweep;
#[cfg(test)]
mod snooze_return_scenarios;
#[cfg(test)]
mod stage_scenarios;
mod stages;

pub use blobs::BlobStore;
pub use cache_policy::AccountCacheStatus;

use crate::Result;
use crate::crypto::{DatabaseKey, StorageCrypto};
use sqlx::{ConnectOptions, Connection};
use sqlx_turso_core::{
    Turso, TursoConnectOptions, TursoEncryptionOptions, TursoPool, TursoPoolOptions,
};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub struct Db {
    /// Пул для чтения. Читатели в WAL друг другу не мешают и идут параллельно.
    pub pool: TursoPool,
    /// Пул для записи, ровно одно соединение. SQLite физически допускает только
    /// одного писателя: пул сам выстраивает конкурирующие записи в очередь и
    /// отдаёт соединение по мере освобождения. Без него параллельные mail-sync
    /// и aux-sync дрались за блокировку и падали с "database is locked".
    pub write_pool: TursoPool,
    pub blobs: BlobStore,
    pub(crate) search_work: Arc<crate::search::SearchWork>,
    /// Расшифровка и разбор писем занимают отдельные потоки с ограничением.
    message_parse_slots: Arc<tokio::sync::Semaphore>,
    message_file_slots: Arc<tokio::sync::Semaphore>,
    composer_files_lock: Arc<tokio::sync::Mutex<()>>,
    crypto: Arc<StorageCrypto>,
    /// Выданные ключи подтверждения удаления навсегда: подтверждение
    /// одноразовое и живёт только до сохранения правила (S-048).
    delete_confirmations: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    /// Рабочие значения настраиваемых пределов. Читаются из настроек один раз
    /// при открытии базы: пределы спрашивают в горячих местах - на каждом
    /// письме списка, на каждом условии правила, - а чтение настройки это
    /// запрос к Turso и расшифровка значения.
    limits: Arc<std::sync::RwLock<crate::model::LimitSet>>,
}

pub const DATABASE_FILENAME: &str = "truemail.turso.db";
pub const LEGACY_DATABASE_FILENAME: &str = "truemail.db";
pub const LEGACY_PLAINTEXT_BACKUP: &str = "truemail.db.plaintext.migrating";
pub const BLOB_DIRECTORY: &str = "blobs-turso";
pub const LEGACY_BLOB_DIRECTORY: &str = "blobs";

pub fn has_legacy_profile(data_dir: &Path) -> bool {
    data_dir.join(LEGACY_DATABASE_FILENAME).exists()
        || data_dir.join(LEGACY_PLAINTEXT_BACKUP).exists()
}

const ENCRYPTED_SETTING_PREFIX: &[u8] = b"TMSET1\0";

/// Ключ отметки минимальной совместимой версии программы в `storage_meta`
/// (S-079).
const MIN_APP_VERSION_KEY: &str = "min_app_version";

/// Версия программы, начиная с которой понимается схема правил с группами и
/// цепочками действий. Отметка описывает схему, а не текущую сборку, поэтому
/// растёт только вместе с несовместимым изменением схемы.
const MIN_COMPATIBLE_APP_VERSION: &str = "0.2.19";

impl Db {
    /// Открыть или создать базу Turso и её каталог зашифрованных файлов.
    pub async fn open(data_dir: &Path, crypto: Arc<StorageCrypto>) -> Result<Self> {
        let database_key = DatabaseKey::open()?;
        Self::open_with_database_key(data_dir, crypto, &database_key).await
    }

    /// Open Turso using explicitly supplied keys, for staging an offline import.
    pub async fn open_with_database_key(
        data_dir: &Path,
        crypto: Arc<StorageCrypto>,
        database_key: &DatabaseKey,
    ) -> Result<Self> {
        let db_path = data_dir.join(DATABASE_FILENAME);
        if !db_path.exists() && has_legacy_profile(data_dir) {
            return Err(crate::Error::Other(
                "Найдена база прежней версии. Перенесите её утилитой truemail-import.".into(),
            ));
        }
        if db_path.is_file() && has_plaintext_sqlite_header(&db_path)? {
            return Err(crate::Error::Crypto("файл Turso не зашифрован".into()));
        }
        let readers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(4)
            .clamp(2, 8) as u32;
        let options = encrypted_options(&db_path, database_key)?;
        // Open the writer first. All connections use one encrypted file and
        // writes keep the ordering of the outbox and synchronization queues.
        let write_pool = TursoPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(10 * 60))
            .acquire_slow_threshold(std::time::Duration::from_secs(30))
            .connect_with(options.clone())
            .await?;
        let pool = TursoPoolOptions::new()
            .max_connections(readers)
            .acquire_timeout(std::time::Duration::from_secs(120))
            .connect_with(options)
            .await?;
        let (_,): (i64,) = sqlx::query_as("SELECT count(*) FROM sqlite_schema")
            .fetch_one(&pool)
            .await?;
        let blobs = BlobStore::new(data_dir.join(BLOB_DIRECTORY), crypto.clone())?;
        Ok(Self {
            pool,
            write_pool,
            blobs,
            search_work: Arc::default(),
            message_parse_slots: Arc::new(tokio::sync::Semaphore::new(readers as usize)),
            message_file_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            composer_files_lock: Arc::new(tokio::sync::Mutex::new(())),
            crypto,
            delete_confirmations: Arc::new(tokio::sync::Mutex::new(
                std::collections::HashSet::new(),
            )),
            limits: Arc::new(std::sync::RwLock::new(crate::model::LimitSet::defaults())),
        })
    }

    /// Закрыть оба пула и отпустить файл БД. Закрывать только `pool` мало:
    /// writer-соединение продолжит удерживать файл.
    pub async fn close(&self) {
        self.pool.close().await;
        self.write_pool.close().await;
    }

    /// Stop pooled work before publishing or copying the standalone database file.
    pub async fn checkpoint_and_close(&self) -> Result<()> {
        let options = self.write_pool.connect_options();
        self.close().await;
        // Use a fresh connection after both pools have finished pooled work.
        // Turso can return NULL frame counts when checkpointing fails.
        let mut writer = options.connect().await?;
        let checkpoint =
            sqlx::query_as::<_, (i64, Option<i64>, Option<i64>)>("PRAGMA wal_checkpoint(TRUNCATE)")
                .fetch_one(&mut writer)
                .await;
        let close = writer.close().await;
        let (busy, frames, saved) = checkpoint?;
        close?;
        if busy != 0 || frames.is_none() || frames != saved {
            return Err(crate::Error::Other(
                "Не удалось завершить запись журнала Turso".into(),
            ));
        }
        Ok(())
    }

    /// Транзакция для записи. Всегда начинать записи через неё.
    ///
    /// Идёт через `write_pool`, поэтому писатель всегда один, а остальные ждут
    /// своей очереди в пуле. `BEGIN IMMEDIATE` вместо обычного deferred `BEGIN`:
    /// deferred стартует читателем и берёт снимок БД, а если к первой записи
    /// снимок устарел, SQLite отдаёт SQLITE_BUSY сразу, не дожидаясь ничего.
    pub async fn begin_write(&self) -> Result<sqlx::Transaction<'static, Turso>> {
        let started = std::time::Instant::now();
        let transaction = self.write_pool.begin_with("BEGIN IMMEDIATE").await?;
        let wait = started.elapsed();
        if wait >= std::time::Duration::from_secs(1) {
            tracing::warn!(
                writer_wait_ms = wait.as_millis() as u64,
                "Turso writer queue wait"
            );
        }
        Ok(transaction)
    }

    /// Apply only the Turso schema. An offline import uses this before copying data.
    pub async fn migrate_schema(&self) -> Result<()> {
        self.check_min_app_version().await?;
        sqlx::migrate!("./migrations")
            .run(&self.write_pool)
            .await
            .map_err(migrator_error)?;
        Ok(())
    }

    /// Прогнать миграции и восстановить состояние приложения.
    pub async fn migrate(&self) -> Result<()> {
        self.migrate_schema().await?;
        self.encrypt_legacy_settings().await?;
        self.finalize_settings_encryption().await?;
        if let Err(error) = self.migrate_composer_draft_files().await {
            tracing::warn!(
                error_kind = error.code(),
                "вложения старого черновика оставлены для повторной миграции"
            );
        }
        // Пределы читаются до прикладных шагов миграции: уборка служебных
        // записей ниже уже спрашивает сроки хранения.
        self.load_limits().await?;
        self.import_legacy_mail_rules().await?;
        // S-074 - S-077: перенос прежних правил в группы и действия идёт
        // прикладным шагом, уже после структурной части.
        self.migrate_mail_rules_to_groups().await?;
        // Начальный курсор стадий: запись, заведённая до первой синхронизации,
        // не должна доставать стадии всю историю писем
        // (blocked-senders.md S-021, ignore-conversation.md S-025,
        // sweep-by-sender.md S-036). Шаг прикладной: уже применённая миграция
        // не меняется.
        self.seed_stage_cursors().await?;
        // Снимки кандидатов, которых никто не подтвердил, живут столько,
        // сколько сказано настройкой: диалог открывают часто, а подтверждают
        // редко.
        self.purge_stale_stage_snapshots().await?;
        self.mark_min_app_version().await?;
        // S-072: задание, прерванное закрытием программы, продолжается с
        // сохранённого курсора. Задания уборки списков отправителей,
        // игнорирования переписки и автоочистки возвращаются в очередь по той
        // же причине (blocked-senders.md S-038, ignore-conversation.md S-048,
        // sweep-by-sender.md S-043).
        self.restore_mail_rule_runs().await?;
        self.restore_sender_policy_jobs().await?;
        self.restore_ignore_jobs().await?;
        self.restore_sender_sweep_jobs().await?;
        // undo-send.md S-027: операция отправки, застигнутая аварийным
        // завершением в состоянии передачи, получает неопределённый итог. Её
        // повтор без решения пользователя отправил бы письмо второй раз.
        let uncertain_sends = self.recover_sending_operations().await?;
        if uncertain_sends > 0 {
            tracing::warn!(
                uncertain_sends,
                "предыдущий запуск завершился во время отправки писем"
            );
        }
        self.purge_send_request_keys().await?;
        // out-of-office.md S-050 и recipient-history.md S-010: память об
        // ответах и об отметках собственных отправок стареет фоновым
        // обслуживанием, а не растёт без предела.
        self.purge_out_of_office_replies().await?;
        self.purge_recipient_own_sends().await?;
        // recipient-history.md S-002: почтовые контакты прежнего сбора
        // переносятся в историю получателей прикладным шагом миграции.
        self.migrate_mail_contacts_to_history().await?;
        Ok(())
    }

    /// Продвинуть задания стадий один раз после применения миграций. Полный
    /// проход включённой записи автоочистки положен при запуске программы, а не
    /// только по сроку (sweep-by-sender.md S-035); там же продолжаются уборки
    /// списков и возвраты игнорирования. Шаг отделён от `migrate`: он ставит
    /// операции в очередь и выполняется на уже открытой базе.
    pub async fn resume_stage_jobs(&self) -> Result<()> {
        self.start_sender_sweep_full_passes().await?;
        self.advance_sender_policy_jobs().await?;
        self.advance_ignored_conversation_jobs().await?;
        self.advance_sender_sweep_jobs().await?;
        Ok(())
    }

    /// Отказаться открывать базу, изменённую более новой версией программы
    /// (S-080).
    async fn check_min_app_version(&self) -> Result<()> {
        let stored: std::result::Result<Option<(String,)>, sqlx::Error> =
            sqlx::query_as("SELECT value FROM storage_meta WHERE key = ?")
                .bind(MIN_APP_VERSION_KEY)
                .fetch_optional(&self.pool)
                .await;
        let stored = match stored {
            Ok(value) => value,
            // Таблицы отметок в базе прежних версий ещё нет - это не более
            // новая база, а более старая. Любая другая ошибка чтения означает
            // недоступную или повреждённую базу, и проглатывать её нельзя:
            // иначе повреждение выглядело бы как старая база.
            Err(error) if missing_storage_meta(&error) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let Some((required,)) = stored else {
            return Ok(());
        };
        let running = env!("CARGO_PKG_VERSION");
        if version_is_newer(&required, running) {
            return Err(crate::Error::Other(format!(
                "база данных изменена более новой версией программы ({required}), обновите truemail: текущая версия {running}"
            )));
        }
        Ok(())
    }

    /// Записать отметку минимальной совместимой версии программы (S-079).
    async fn mark_min_app_version(&self) -> Result<()> {
        let stored: Option<(String,)> =
            sqlx::query_as("SELECT value FROM storage_meta WHERE key = ?")
                .bind(MIN_APP_VERSION_KEY)
                .fetch_optional(&self.pool)
                .await?;
        // Отметку опускать нельзя: её мог поднять более новый выпуск программы,
        // а сравнивать версии строками нельзя - "0.10.0" строкой меньше "0.9.9".
        if stored
            .as_ref()
            .is_some_and(|(value,)| !version_is_newer(MIN_COMPATIBLE_APP_VERSION, value))
        {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO storage_meta(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(MIN_APP_VERSION_KEY)
        .bind(MIN_COMPATIBLE_APP_VERSION)
        .execute(&self.write_pool)
        .await?;
        Ok(())
    }

    /// Прочитать и расшифровать настройку.
    pub async fn setting(&self, key: &str) -> Result<Option<String>> {
        let row: Option<(Vec<u8>,)> = sqlx::query_as("SELECT value FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        row.map(|(value,)| self.decrypt_setting(&value)).transpose()
    }

    /// Прочитать и расшифровать все настройки разом.
    ///
    /// UI восстанавливает состояние именно так: перечислять ключи на его стороне
    /// нельзя - забытый в списке ключ означает молча не восстановленную настройку.
    pub async fn all_settings(&self) -> Result<std::collections::HashMap<String, String>> {
        let rows: Vec<(String, Vec<u8>)> =
            sqlx::query_as("SELECT key, CAST(value AS BLOB) FROM settings")
                .fetch_all(&self.pool)
                .await?;
        rows.into_iter()
            .map(|(key, value)| Ok((key, self.decrypt_setting(&value)?)))
            .collect()
    }

    /// Зашифровать и записать настройку. Открытое значение в SQLite не попадает.
    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        if key == composer_draft::COMPOSER_DRAFT_KEY {
            return self.save_composer_draft(value).await;
        }
        let encrypted = self.encrypt_setting(value)?;
        sqlx::query(
            "INSERT INTO settings(key, value) VALUES(?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(encrypted)
        .execute(&self.write_pool)
        .await?;
        Ok(())
    }

    /// Рабочее значение настраиваемого предела.
    ///
    /// Читается из памяти: перечень загружен при открытии базы и обновляется
    /// тем же путём, которым пользователь меняет значение. Пределы спрашивают
    /// в горячих местах - на каждом письме списка, на каждом условии правила,
    /// - а чтение настройки это запрос к Turso и расшифровка значения.
    pub fn limit(&self, key: &str) -> i64 {
        self.limit_set().get(key)
    }

    /// То же значение числом нужного места.
    pub fn limit_count(&self, key: &str) -> usize {
        self.limit(key).max(0) as usize
    }

    /// Снимок всех пределов. Его берут чистые проверки, которым база не видна.
    pub fn limit_set(&self) -> crate::model::LimitSet {
        match self.limits.read() {
            Ok(values) => values.clone(),
            // Отравленный замок означает панику в другом месте, а не ошибку
            // настроек: почта должна продолжать работать на значениях первого
            // запуска, а не падать здесь второй раз.
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Загрузить пределы из настроек в память.
    pub async fn load_limits(&self) -> Result<()> {
        let stored = self.all_settings().await?;
        let values = crate::model::LimitSet::from_settings(|key| stored.get(key).cloned());
        *self
            .limits
            .write()
            .map_err(|_| crate::Error::Other("реестр пределов недоступен".into()))? = values;
        Ok(())
    }

    /// Перечень пределов с рабочими значениями - то, что показывает раздел
    /// настроек. Интерфейс получает и границы, и подписи отсюда: своих чисел
    /// он не держит.
    pub fn limit_settings(&self) -> Vec<crate::model::LimitValue> {
        self.limit_set().view()
    }

    /// Записать значение предела. Значение вне границ отклоняется с
    /// объяснением: молча поправленное значение пользователь принял бы за
    /// принятое. Значение сверяется и с соседями по шкале: порог, догнавший
    /// соседний, сам по себе в границах, но делает недостижимым чужое
    /// поведение, и такой отказ объясняется именем зависимого поля.
    pub async fn set_limit(&self, key: &str, value: i64) -> Result<i64> {
        let spec = crate::model::limit_spec(key)
            .ok_or_else(|| crate::Error::Other(format!("неизвестная настройка {key}")))?;
        let value = crate::model::validate_limit_in_set(key, value, &self.limit_set())
            .map_err(crate::Error::Other)?;
        self.set_setting(key, &value.to_string()).await?;
        self.limits
            .write()
            .map_err(|_| crate::Error::Other("реестр пределов недоступен".into()))?
            .set(spec.key, value);
        Ok(value)
    }

    fn encrypt_setting(&self, value: &str) -> Result<Vec<u8>> {
        let encrypted = self.crypto.encrypt(value.as_bytes())?;
        let mut stored = Vec::with_capacity(ENCRYPTED_SETTING_PREFIX.len() + encrypted.len());
        stored.extend_from_slice(ENCRYPTED_SETTING_PREFIX);
        stored.extend_from_slice(&encrypted);
        Ok(stored)
    }

    fn decrypt_setting(&self, stored: &[u8]) -> Result<String> {
        let encrypted = stored
            .strip_prefix(ENCRYPTED_SETTING_PREFIX)
            .ok_or_else(|| crate::Error::Crypto("настройка хранится без шифрования".into()))?;
        let plaintext = self.crypto.decrypt(encrypted)?;
        String::from_utf8(plaintext)
            .map_err(|e| crate::Error::Crypto(format!("настройка не является UTF-8: {e}")))
    }

    /// Однократно зашифровать значения из старых версий и значения по умолчанию
    /// миграции. Выполняется до того, как настройки становятся доступны UI.
    async fn encrypt_legacy_settings(&self) -> Result<()> {
        let rows: Vec<(String, Vec<u8>)> =
            sqlx::query_as("SELECT key, CAST(value AS BLOB) FROM settings")
                .fetch_all(&self.pool)
                .await?;
        let mut transaction = self.begin_write().await?;
        for (key, value) in rows {
            if value.starts_with(ENCRYPTED_SETTING_PREFIX) {
                continue;
            }
            let plaintext = String::from_utf8(value).map_err(|e| {
                crate::Error::Crypto(format!("открытая настройка {key} не является UTF-8: {e}"))
            })?;
            let encrypted = self.encrypt_setting(&plaintext)?;
            sqlx::query("UPDATE settings SET value = ? WHERE key = ?")
                .bind(encrypted)
                .bind(key)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Settings are encrypted twice: at application level and in Turso pages.
    /// The new file never stores decrypted page contents on disk.
    async fn finalize_settings_encryption(&self) -> Result<()> {
        sqlx::query("INSERT INTO storage_meta(key,value) VALUES ('settings_ciphertext_v2','1') ON CONFLICT(key) DO NOTHING")
            .execute(&self.write_pool)
            .await?;
        Ok(())
    }
}

/// Понятное сообщение вместо технического текста мигратора: применённая
/// миграция, которой нет во встроенном наборе, означает базу более новой
/// версии программы (S-081).
fn migrator_error(error: sqlx::migrate::MigrateError) -> crate::Error {
    // S-081 говорит о применённой миграции, которой нет во встроенном наборе.
    // Изменённая контрольная сумма - другая беда: она означает подменённую
    // миграцию, а не более новую программу, и объяснять её обновлением нельзя.
    if matches!(error, sqlx::migrate::MigrateError::VersionMissing(_)) {
        return crate::Error::Other(
            "база данных создана более новой версией программы, обновите truemail".into(),
        );
    }
    crate::Error::Other(format!("миграции: {error}"))
}

/// Ошибка чтения отметки, означающая только отсутствие таблицы `storage_meta`
/// в базе прежних версий.
fn missing_storage_meta(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database)
        if database.message().contains("no such table: storage_meta"))
}

/// Сравнение версий по числам: "0.10.0" новее "0.9.9", хотя по строкам это не
/// так. Нечисловые части считаются нулями.
fn version_is_newer(candidate: &str, baseline: &str) -> bool {
    let parts = |value: &str| -> Vec<u64> {
        value
            .split(|symbol: char| !symbol.is_ascii_digit())
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let left = parts(candidate);
    let right = parts(baseline);
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

fn encrypted_options(path: &Path, database_key: &DatabaseKey) -> Result<TursoConnectOptions> {
    let key = database_key.turso_hex_key();
    let encryption = TursoEncryptionOptions::new("aes256gcm", key.as_str())?;
    Ok(TursoConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .encryption_options(encryption)
        .pragma("foreign_keys", Some("ON".into()))
        .pragma("synchronous", Some("FULL".into()))
        .busy_timeout(std::time::Duration::ZERO)
        .disable_statement_logging())
}

fn has_plaintext_sqlite_header(path: &Path) -> Result<bool> {
    let mut file = std::fs::File::open(path)?;
    let mut header = [0_u8; 16];
    if file.read(&mut header)? < header.len() {
        return Ok(false);
    }
    Ok(&header == b"SQLite format 3\0")
}

#[cfg(test)]
mod schema_version_tests {
    use super::{migrator_error, version_is_newer};

    /// S-080: отметка больше версии программы означает базу более новой
    /// версии, а равная и меньшая - совместимую.
    #[test]
    fn version_comparison_uses_numbers() {
        assert!(version_is_newer("0.10.0", "0.9.9"));
        assert!(version_is_newer("1.0.0", "0.2.19"));
        assert!(!version_is_newer("0.2.19", "0.2.19"));
        assert!(!version_is_newer("0.2.18", "0.2.19"));
    }

    /// S-081: техническая жалоба мигратора на неизвестную применённую миграцию
    /// превращается в понятное предложение обновиться.
    #[test]
    fn unknown_applied_migration_is_explained() {
        let error = sqlx::migrate::MigrateError::VersionMissing(44);
        let text = migrator_error(error).to_string();
        assert!(text.contains("более новой версией программы"), "{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::repo::test_storage::{open_test_db, open_test_db_upto};
    use super::*;
    use rand::Rng;

    fn random_key() -> [u8; 32] {
        let mut key = [0_u8; 32];
        rand::rng().fill_bytes(&mut key);
        key
    }

    #[tokio::test]
    async fn stored_exchange_events_expose_readable_descriptions() {
        let db = open_test_db("exchange-calendar-description").await;
        sqlx::query(
            "INSERT INTO accounts (id, uuid, email, provider, backend_kind, auth_kind)
             VALUES (1, 'account-1', 'user@example.test', 'exchange', 'ews', 'password')",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO calendars (id, account_id, name, kind, url)
             VALUES (1, 1, 'Exchange', 'exchange', 'ews-calendar:calendar'),
                    (2, 1, 'Другой календарь', 'caldav', 'https://example.test/calendar')",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let html = "<html><head><title>Служебное поле</title></head><body><p>Описание встречи</p></body></html>";
        sqlx::query(
            "INSERT INTO events (id, calendar_id, summary, description, dtstart, remote_url)
             VALUES (1, 1, 'Старая встреча', ?, '20261207T120000Z', 'ews-event:old'),
                    (2, 1, 'Текстовое описание', '<html> - пример тега', '20261207T130000Z', 'ews-event:text'),
                    (3, 2, 'Другая встреча', ?, '20261207T140000Z', 'https://example.test/calendar/event.ics')",
        )
        .bind(html)
        .bind(html)
        .execute(&db.pool)
        .await
        .unwrap();

        let (_, events) = db.list_calendars_and_events().await.unwrap();
        assert_eq!(events[0].description.as_deref(), Some("Описание встречи"));
        assert_eq!(
            events[1].description.as_deref(),
            Some("<html> - пример тега")
        );
        assert_eq!(events[2].description.as_deref(), Some(html));
        let context = db.event_for_response(1).await.unwrap().unwrap();
        assert_eq!(
            context.event.description.as_deref(),
            Some("Описание встречи")
        );
        let stored: String = sqlx::query_scalar("SELECT description FROM events WHERE id=1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(stored, html);
        db.close().await;
    }

    /// Уже применённая миграция неизменна. Если её текст правят задним числом,
    /// контрольная сумма расходится с записанной в базе, и обновление обязано
    /// встать: применить новый текст поверх старой базы уже нельзя, а молча
    /// согласиться означало бы схему, которой нет ни в одной версии программы.
    /// Свойство проверяется на каждой применённой миграции: неизменны все, а не
    /// одна выбранная.
    #[tokio::test]
    async fn applied_migrations_cannot_be_rewritten_afterwards() {
        let db = open_test_db("migrations-immutable").await;
        let applied: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&db.pool)
                .await
                .expect("прочитать применённые миграции");
        assert!(
            applied.len() > 1,
            "база должна нести весь набор миграций, а не одну"
        );

        for (version, checksum) in &applied {
            // Правка текста миграции видна базе только расхождением контрольной
            // суммы - другого следа у неё нет, поэтому меняем сумму.
            let mut rewritten = checksum.clone();
            rewritten.push(0);
            sqlx::query("UPDATE _sqlx_migrations SET checksum=? WHERE version=?")
                .bind(&rewritten)
                .bind(version)
                .execute(&db.write_pool)
                .await
                .expect("подменить контрольную сумму");
            let failure = db
                .migrate()
                .await
                .expect_err(&format!(
                    "миграция {version} изменена задним числом, обновление должно встать"
                ))
                .to_string();
            assert!(
                failure.contains("миграции"),
                "{version}: обновление должно жаловаться на миграции: {failure}"
            );
            // Изменённая миграция - подмена набора, а не более новая версия
            // программы: предлагать обновление здесь нельзя, оно не помогает.
            assert!(
                !failure.contains("обновите truemail"),
                "{version}: подмена миграции выдана за устаревшую программу: {failure}"
            );
            sqlx::query("UPDATE _sqlx_migrations SET checksum=? WHERE version=?")
                .bind(checksum)
                .bind(version)
                .execute(&db.write_pool)
                .await
                .expect("вернуть контрольную сумму");
        }

        // С неизменным набором то же обновление проходит: останавливает именно
        // расхождение, а не сам повторный запуск на уже обновлённой базе.
        db.migrate().await.expect("обновление неизменной базы");
        db.close().await;
    }

    /// Миграция 0034 приводит даты писем к UTC. Пока рядом лежали "+03:00" и
    /// "+00:00", страницы списка сравнивали дату строкой: часть писем не
    /// попадала ни в одну страницу, часть приходила дважды. Проверяем саму
    /// миграцию на непустой базе прежней схемы, тем же мигратором, который
    /// работает при запуске программы.
    #[tokio::test]
    async fn migration_0034_rewrites_message_dates_to_utc() {
        // Последняя миграция до перевода дат в UTC.
        const BEFORE_DATE_UTC: i64 = 33;
        let db = open_test_db_upto("migrate-dates", BEFORE_DATE_UTC).await;
        let (account,): (i64,) = sqlx::query_as(
            "INSERT INTO accounts(uuid, email, provider, backend_kind, auth_kind)
             VALUES(?, 'me@example.test', 'generic', 'imap', 'password') RETURNING id",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .fetch_one(&db.write_pool)
        .await
        .expect("создать ящик");
        let (folder,): (i64,) = sqlx::query_as(
            "INSERT INTO folders(account_id, remote_path, display_name, role)
             VALUES(?, 'INBOX', 'Входящие', 'inbox') RETURNING id",
        )
        .bind(account)
        .fetch_one(&db.write_pool)
        .await
        .expect("создать папку");
        // Даты прежней базы: зона отправителя, уже готовый UTC, суффикс Z,
        // неразобранный мусор и пустое место.
        for (uid, date) in [
            (1_i64, Some("2026-07-20T10:00:00+03:00")),
            (2, Some("2026-07-20T07:00:00+00:00")),
            (3, Some("2026-07-20T07:00:00Z")),
            (4, Some("не дата")),
            (5, None),
        ] {
            sqlx::query(
                "INSERT INTO messages(account_id, folder_id, uid, subject, preview, date)
                 VALUES(?, ?, ?, 'письмо', '', ?)",
            )
            .bind(account)
            .bind(folder)
            .bind(uid)
            .bind(date)
            .execute(&db.write_pool)
            .await
            .expect("письмо прежней базы");
        }

        db.migrate().await.expect("обновление базы миграциями");

        let dates: Vec<(i64, Option<String>)> =
            sqlx::query_as("SELECT uid, date FROM messages ORDER BY uid")
                .fetch_all(&db.pool)
                .await
                .expect("прочитать даты после обновления");
        assert_eq!(
            dates,
            vec![
                // Смещение снято, момент времени сохранён.
                (1, Some("2026-07-20T07:00:00+00:00".to_owned())),
                // Уже правильное значение переписывать не за чем.
                (2, Some("2026-07-20T07:00:00+00:00".to_owned())),
                (3, Some("2026-07-20T07:00:00+00:00".to_owned())),
                // Неразобранную дату миграция не трогает: затёртую уже не
                // восстановить, а письмо без даты выпало бы из списка.
                (4, Some("не дата".to_owned())),
                (5, None),
            ]
        );
        db.close().await;
    }

    #[tokio::test]
    async fn settings_are_encrypted_in_sqlite_and_round_trip() {
        let root = std::env::temp_dir().join(format!("truemail-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let crypto = Arc::new(StorageCrypto::from_key(random_key()));
        let database_key = DatabaseKey::from_key(random_key());
        let db = Db::open_with_database_key(&root, crypto, &database_key)
            .await
            .expect("open database");
        db.migrate().await.expect("migrate database");

        db.set_setting("test_secret", "never-store-this-in-plaintext")
            .await
            .expect("store setting");
        assert_eq!(
            db.setting("test_secret").await.expect("read setting"),
            Some("never-store-this-in-plaintext".into())
        );

        let (stored,): (Vec<u8>,) =
            sqlx::query_as("SELECT value FROM settings WHERE key = 'test_secret'")
                .fetch_one(&db.pool)
                .await
                .expect("read raw setting");
        assert!(stored.starts_with(ENCRYPTED_SETTING_PREFIX));
        assert!(!String::from_utf8_lossy(&stored).contains("never-store-this-in-plaintext"));

        db.close().await;
        drop(db);
        let database_path = root.join(DATABASE_FILENAME);
        assert!(!has_plaintext_sqlite_header(&database_path).expect("read database header"));
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    #[tokio::test]
    async fn sqlx_migrations_are_completed_by_the_application_contract() {
        let root = std::env::temp_dir().join(format!(
            "truemail-settings-contract-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");

        // sqlx applies the structural migration, but 0009 deliberately leaves
        // legacy values for the application to encrypt with its storage key.
        sqlx::migrate!("./migrations")
            .run(&db.write_pool)
            .await
            .expect("run structural migrations");
        let (before,): (Vec<u8>,) =
            sqlx::query_as("SELECT CAST(value AS BLOB) FROM settings WHERE key='locale'")
                .fetch_one(&db.pool)
                .await
                .expect("read structural migration value");
        assert_eq!(before, b"ru");

        // Db::migrate is the public contract and safely finishes an already
        // structurally migrated database.
        db.migrate().await.expect("complete application migration");
        let (after,): (Vec<u8>,) =
            sqlx::query_as("SELECT CAST(value AS BLOB) FROM settings WHERE key='locale'")
                .fetch_one(&db.pool)
                .await
                .expect("read encrypted migration value");
        assert!(after.starts_with(ENCRYPTED_SETTING_PREFIX));
        assert_eq!(
            db.setting("locale").await.expect("decrypt locale"),
            Some("ru".into())
        );
        let (completed,): (String,) =
            sqlx::query_as("SELECT value FROM storage_meta WHERE key='settings_ciphertext_v2'")
                .fetch_one(&db.pool)
                .await
                .expect("read completion marker");
        assert_eq!(completed, "1");

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    /// Встроенная умная папка, которую пользователь не переименовывал, хранит
    /// пустое имя: подпись даёт локализация интерфейса. Переименованная папка
    /// своё имя сохраняет - иначе правка имени снова терялась бы по дороге.
    #[tokio::test]
    async fn builtin_smart_folders_keep_only_user_given_names() {
        let root =
            std::env::temp_dir().join(format!("truemail-smart-names-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");
        db.migrate().await.expect("run migrations");

        let names: Vec<(String, String)> =
            sqlx::query_as("SELECT stable_id, name FROM smart_folders WHERE is_builtin=1")
                .fetch_all(&db.pool)
                .await
                .expect("read builtin smart folders");
        assert!(!names.is_empty(), "встроенные папки должны быть засеяны");
        for (stable_id, name) in &names {
            assert_eq!(name, "", "имя по умолчанию не хранится: {stable_id}");
        }

        // Английские подписи и короткие формы программа сама никогда не писала,
        // поэтому такое имя задал пользователь - миграция его не трогает. Текст
        // миграции выполняем прямо здесь: повторный migrate() ничего не сделал
        // бы, sqlx помнит уже применённые версии, и проверка была бы пустой.
        const DEFAULT_NAMES_MIGRATION: &str =
            include_str!("../../migrations/0037_smart_folder_default_names.sql");
        for (stable_id, name) in [
            ("all-important", "All important"),
            ("all-unread", "Непрочитанные"),
            ("all-sent", "Все отправленные"),
        ] {
            sqlx::query("UPDATE smart_folders SET name=? WHERE stable_id=?")
                .bind(name)
                .bind(stable_id)
                .execute(&db.write_pool)
                .await
                .expect("set smart folder name");
        }
        sqlx::raw_sql(DEFAULT_NAMES_MIGRATION)
            .execute(&db.write_pool)
            .await
            .expect("apply default name migration");
        let kept: Vec<(String, String)> = sqlx::query_as(
            "SELECT stable_id, name FROM smart_folders
             WHERE stable_id IN ('all-important', 'all-unread', 'all-sent') ORDER BY stable_id",
        )
        .fetch_all(&db.pool)
        .await
        .expect("read renamed folders");
        assert_eq!(
            kept,
            vec![
                ("all-important".to_owned(), "All important".to_owned()),
                // Имя, которое сеяла сама программа, миграция снимает.
                ("all-sent".to_owned(), String::new()),
                ("all-unread".to_owned(), "Непрочитанные".to_owned()),
            ]
        );

        sqlx::query("UPDATE smart_folders SET name='Моя папка' WHERE stable_id='all-unread'")
            .execute(&db.write_pool)
            .await
            .expect("rename smart folder");
        let folders = db
            .list_smart_folders()
            .await
            .expect("list smart folders after rename");
        let renamed = folders
            .iter()
            .find(|folder| folder.id == "all-unread")
            .expect("renamed folder is listed");
        assert_eq!(renamed.name, "Моя папка");

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    /// Пустое имя допустимо только у встроенной папки: у неё подпись даёт
    /// локализация. Иначе интерфейс, отдающий весь набор целиком, не смог бы
    /// сохранить ни одной правки умных папок.
    #[tokio::test]
    async fn smart_folders_are_saved_with_empty_builtin_names() {
        let root =
            std::env::temp_dir().join(format!("truemail-smart-save-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");
        db.migrate().await.expect("run migrations");

        let mut folders = db.list_smart_folders().await.expect("list smart folders");
        assert!(folders.iter().all(|folder| folder.name.is_empty()));
        folders.push(crate::model::SmartFolder {
            id: "custom-1".into(),
            name: "Счета".into(),
            icon: Some("star".into()),
            is_builtin: false,
            enabled: true,
            sort_order: folders.len() as i64,
            groups: vec![crate::model::SmartConditionGroup {
                logic: "all".into(),
                conditions: vec![crate::model::SmartCondition {
                    field: "sender".into(),
                    op: "contains".into(),
                    value: "boss@".into(),
                    unit: None,
                    value2: None,
                }],
            }],
        });
        db.save_smart_folders(&folders)
            .await
            .expect("набор с пустыми именами встроенных папок сохраняется");
        let saved = db.list_smart_folders().await.expect("list after save");
        assert_eq!(saved.len(), folders.len());
        assert_eq!(
            saved
                .iter()
                .find(|folder| folder.id == "custom-1")
                .map(|folder| folder.name.as_str()),
            Some("Счета")
        );
        assert!(
            saved
                .iter()
                .filter(|folder| folder.is_builtin)
                .all(|folder| folder.name.is_empty())
        );

        // Пользовательская папка без имени остаётся ошибкой, и подделанный
        // клиентом признак встроенной этого не меняет.
        let mut nameless = saved.clone();
        if let Some(folder) = nameless.iter_mut().find(|folder| folder.id == "custom-1") {
            folder.name = String::new();
            folder.is_builtin = true;
        }
        assert!(db.save_smart_folders(&nameless).await.is_err());

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    /// Затемнённые цвета палитры подтягиваются и в уже сохранённых данных:
    /// иначе у тех, кто выбрал оттенок раньше, подпись на аватаре осталась бы
    /// ниже порога контраста. Цвет, заданный помимо палитры, не трогаем.
    #[tokio::test]
    async fn palette_colors_are_pulled_up_to_contrast_safe_values() {
        let root = std::env::temp_dir().join(format!("truemail-palette-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");
        db.migrate().await.expect("run migrations");

        for (name, color) in [("старый", "#d64545"), ("свой", "#123456")] {
            sqlx::query("INSERT INTO labels(name, color) VALUES (?, ?)")
                .bind(name)
                .bind(color)
                .execute(&db.write_pool)
                .await
                .expect("insert label");
        }
        // Миграция уже применена, поэтому проигрываем её текст заново над
        // подготовленным состоянием: sqlx повторно применённую версию не
        // запускает.
        const PALETTE_MIGRATION: &str =
            include_str!("../../migrations/0038_contrast_palette_colors.sql");
        sqlx::raw_sql(PALETTE_MIGRATION)
            .execute(&db.write_pool)
            .await
            .expect("apply palette migration");

        let colors: Vec<(String, String)> =
            sqlx::query_as("SELECT name, color FROM labels ORDER BY name")
                .fetch_all(&db.pool)
                .await
                .expect("read labels");
        assert_eq!(
            colors,
            vec![
                ("свой".to_owned(), "#123456".to_owned()),
                ("старый".to_owned(), "#d24444".to_owned()),
            ]
        );

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    #[tokio::test]
    async fn a_legacy_profile_cannot_be_opened_as_an_empty_turso_database() {
        let dir = std::env::temp_dir().join(format!("truemail-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let legacy = dir.join(LEGACY_DATABASE_FILENAME);
        let source = b"existing SQLCipher file";
        std::fs::write(&legacy, source).unwrap();
        let db = Db::open_with_database_key(
            &dir,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await;
        assert!(db.is_err());
        assert_eq!(std::fs::read(legacy).unwrap(), source);
        assert!(!dir.join(DATABASE_FILENAME).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn standalone_database_copy_includes_the_last_pooled_write() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let crypto = Arc::new(StorageCrypto::from_key(random_key()));
        let key = DatabaseKey::from_key(random_key());
        let db = Db::open_with_database_key(source.path(), crypto.clone(), &key)
            .await
            .unwrap();
        let mut tx = db.begin_write().await.unwrap();
        sqlx::query("CREATE TABLE protected(value TEXT)")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO protected(value) VALUES('last active write')")
            .execute(&mut *tx)
            .await
            .unwrap();
        let closing = tokio::spawn(async move { db.checkpoint_and_close().await });
        tokio::task::yield_now().await;
        assert!(!closing.is_finished());
        tx.commit().await.unwrap();
        closing.await.unwrap().unwrap();
        std::fs::copy(
            source.path().join(DATABASE_FILENAME),
            target.path().join(DATABASE_FILENAME),
        )
        .unwrap();
        let copied = Db::open_with_database_key(target.path(), crypto, &key)
            .await
            .unwrap();
        let value: String = sqlx::query_scalar("SELECT value FROM protected")
            .fetch_one(&copied.pool)
            .await
            .unwrap();
        assert_eq!(value, "last active write");
        copied.close().await;
    }

    #[tokio::test]
    async fn database_cannot_be_opened_with_another_key() {
        let root =
            std::env::temp_dir().join(format!("truemail-wrong-key-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let crypto = Arc::new(StorageCrypto::from_key(random_key()));
        let first_key = DatabaseKey::from_key(random_key());
        let db = Db::open_with_database_key(&root, crypto.clone(), &first_key)
            .await
            .expect("create encrypted database");
        sqlx::query("CREATE TABLE protected(value TEXT)")
            .execute(&db.write_pool)
            .await
            .expect("write encrypted database");
        db.close().await;

        let wrong_key = DatabaseKey::from_key(random_key());
        assert!(
            Db::open_with_database_key(&root, crypto, &wrong_key)
                .await
                .is_err()
        );
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    #[tokio::test]
    async fn migrations_and_repository_preserve_integrity() {
        use crate::model::{AuthKind, BackendKind, NewAccount, Provider, Security, ServerConfig};

        let root = std::env::temp_dir().join(format!("truemail-repo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let crypto = Arc::new(StorageCrypto::from_key(random_key()));
        let db =
            Db::open_with_database_key(&root, crypto.clone(), &DatabaseKey::from_key(random_key()))
                .await
                .expect("open database");
        db.migrate().await.expect("migrate database");
        let account = db
            .save_account(&NewAccount {
                email: "repo@example.test".into(),
                display_name: "Repository test".into(),
                provider: Provider::Generic,
                backend_kind: BackendKind::Imap,
                auth_kind: AuthKind::Oauth2,
                imap: Some(ServerConfig {
                    host: "imap.example.test".into(),
                    port: 993,
                    security: Security::Ssl,
                    tls_insecure: false,
                }),
                smtp: None,
                ews_url: None,
                caldav_url: None,
                carddav_url: None,
                jmap_url: None,
                username: Some("repo@example.test".into()),
                secret_ref: "test-keychain-ref".into(),
                color: None,
            })
            .await
            .expect("save generic account");
        assert_eq!(account.provider, Provider::Generic);

        let bindings = db.list_keybindings().await.expect("list keybindings");
        assert!(bindings.iter().any(|binding| binding.action == "compose"));
        db.set_keybinding("compose", "N")
            .await
            .expect("change keybinding");
        assert_eq!(
            db.list_keybindings()
                .await
                .expect("reload keybindings")
                .into_iter()
                .find(|binding| binding.action == "compose")
                .map(|binding| binding.combo),
            Some("N".into())
        );
        assert!(
            !db.image_sender_trusted("news@example.test")
                .await
                .expect("read missing image trust")
        );
        db.set_image_sender_trusted("News@Example.Test", true)
            .await
            .expect("trust image sender");
        assert!(
            db.image_sender_trusted("news@example.test")
                .await
                .expect("read image trust")
        );

        let indexes: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='index' AND name IN ('idx_messages_folder_date','uq_events_calendar_uid','idx_attachments_message') ORDER BY name",
        )
        .fetch_all(&db.pool)
        .await
        .expect("list integrity indexes");
        assert_eq!(indexes.len(), 3);

        sqlx::query("INSERT INTO folders(account_id, remote_path, display_name, role) VALUES(?, 'INBOX', 'Inbox', 'inbox')")
            .bind(account.id).execute(&db.write_pool).await.expect("insert folder");
        let (folder_id,): (i64,) = sqlx::query_as("SELECT id FROM folders WHERE account_id=?")
            .bind(account.id)
            .fetch_one(&db.pool)
            .await
            .expect("folder id");
        sqlx::query("INSERT INTO messages(account_id, folder_id, uid, subject, preview) VALUES(?, ?, 1, 'secret subject', 'secret preview')")
            .bind(account.id).bind(folder_id).execute(&db.write_pool).await.expect("insert message");
        let (before,): (i64,) = sqlx::query_as("SELECT count(*) FROM message_search")
            .fetch_one(&db.pool)
            .await
            .expect("fts count");
        assert_eq!(before, 1);

        use crate::backend::{DiscoveredFolder, DiscoveredMessage};
        use crate::model::FolderRole;
        let token_folder = DiscoveredFolder {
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
        db.save_discovered_folders(account.id, std::slice::from_ref(&token_folder))
            .await
            .expect("save folder metadata");
        let (token_before_commit,): (Option<String>,) =
            sqlx::query_as("SELECT sync_token FROM folders WHERE id=?")
                .bind(folder_id)
                .fetch_one(&db.pool)
                .await
                .expect("read pending sync token");
        assert_eq!(token_before_commit, None);
        db.save_folder_sync_tokens(account.id, std::slice::from_ref(&token_folder))
            .await
            .expect("commit sync token");
        let (token_after_commit,): (Option<String>,) =
            sqlx::query_as("SELECT sync_token FROM folders WHERE id=?")
                .bind(folder_id)
                .fetch_one(&db.pool)
                .await
                .expect("read committed sync token");
        assert_eq!(token_after_commit.as_deref(), Some("history-123"));

        sqlx::query("INSERT INTO folders(account_id, remote_path, display_name) VALUES(?, 'ALL', 'All Mail')")
            .bind(account.id)
            .execute(&db.write_pool)
            .await
            .expect("insert all-mail folder");
        let (all_folder_id,): (i64,) =
            sqlx::query_as("SELECT id FROM folders WHERE account_id=? AND remote_path='ALL'")
                .bind(account.id)
                .fetch_one(&db.pool)
                .await
                .expect("all-mail folder id");
        for (target_folder, uid, remote_id) in [
            (folder_id, 2_i64, "remote-1"),
            (all_folder_id, 2_i64, "remote-1"),
            (all_folder_id, 3_i64, "remote-deleted"),
        ] {
            sqlx::query(
                "INSERT INTO messages(account_id, folder_id, uid, remote_id) VALUES(?, ?, ?, ?)",
            )
            .bind(account.id)
            .bind(target_folder)
            .bind(uid)
            .bind(remote_id)
            .execute(&db.write_pool)
            .await
            .expect("insert Gmail projection");
        }
        let desired = DiscoveredMessage {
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
        };
        let removed = db
            .reconcile_remote_projections(
                account.id,
                &[desired],
                &["remote-1".into(), "remote-deleted".into()],
                None,
            )
            .await
            .expect("reconcile Gmail projections");
        assert_eq!(removed, 2);
        let remaining: Vec<(String, String)> = sqlx::query_as(
            "SELECT m.remote_id, f.remote_path FROM messages m
             JOIN folders f ON f.id=m.folder_id WHERE m.remote_id IS NOT NULL",
        )
        .fetch_all(&db.pool)
        .await
        .expect("read remaining projections");
        assert_eq!(remaining, vec![("remote-1".into(), "INBOX".into())]);

        let (message_id,): (i64,) =
            sqlx::query_as("SELECT id FROM messages WHERE folder_id=? AND uid=1")
                .bind(folder_id)
                .fetch_one(&db.pool)
                .await
                .expect("message id for snooze");
        assert_eq!(
            db.set_messages_snoozed(&[message_id], Some("2099-01-01 09:00:00"))
                .await
                .expect("snooze message"),
            1
        );
        assert!(
            !db.list_messages(folder_id, 100)
                .await
                .expect("list without snoozed message")
                .iter()
                .any(|message| message.id == message_id)
        );
        db.set_messages_snoozed(&[message_id], None)
            .await
            .expect("unsnooze message");
        assert!(
            db.list_messages(folder_id, 100)
                .await
                .expect("list restored message")
                .iter()
                .any(|message| message.id == message_id)
        );

        db.upsert_signature(account.id, "new", "<b>Regards</b>", true)
            .await
            .expect("save signature");
        let signatures = db
            .list_signatures(account.id)
            .await
            .expect("list signatures");
        assert_eq!(signatures.len(), 1);
        assert_eq!(signatures[0].body_html, "<b>Regards</b>");

        let template_id = db
            .save_message_template(None, account.id, "Status", "Weekly", "<p>Done</p>")
            .await
            .expect("save template");
        let templates = db
            .list_message_templates(account.id)
            .await
            .expect("list templates");
        assert_eq!(templates[0].id, template_id);
        assert_eq!(templates[0].subject, "Weekly");
        assert!(
            db.delete_message_template(template_id, account.id)
                .await
                .expect("delete template")
        );

        let calendar_raw = b"From: calendar@example.test\r\nTo: repo@example.test\r\nSubject: Meeting\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=calendar\r\n\r\n--calendar\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nInvitation\r\n--calendar\r\nContent-Type: text/calendar; charset=utf-8; name=invite.ics\r\nContent-Disposition: attachment; filename=invite.ics\r\n\r\nBEGIN:VCALENDAR\r\nVERSION:2.0\r\nEND:VCALENDAR\r\n--calendar--\r\n";
        db.save_discovered_messages(
            account.id,
            &[DiscoveredMessage {
                received_at_ms: None,
                uidvalidity: None,
                folder_path: "INBOX".into(),
                uid: 5,
                remote_id: Some("calendar-message".into()),
                size: Some(calendar_raw.len() as u32),
                seen: false,
                flagged: false,
                answered: false,
                draft: false,
                raw: calendar_raw.to_vec(),
                body_fetched: true,
                has_attachments: None,
            }],
            false,
        )
        .await
        .expect("save calendar attachment");
        let (calendar_message_id,): (i64,) =
            sqlx::query_as("SELECT id FROM messages WHERE folder_id=? AND uid=5")
                .bind(folder_id)
                .fetch_one(&db.pool)
                .await
                .expect("calendar message id");
        let calendar_message = db
            .get_message(calendar_message_id)
            .await
            .expect("parse calendar attachment");
        assert!(calendar_message.attachments[0].size.unwrap_or_default() > 0);
        let (cached,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM message_content_cache WHERE message_id=?")
                .bind(calendar_message_id)
                .fetch_one(&db.pool)
                .await
                .expect("read MIME cache");
        assert_eq!(cached, 1);
        sqlx::query("UPDATE message_content_cache SET body_text='cached body' WHERE message_id=?")
            .bind(calendar_message_id)
            .execute(&db.write_pool)
            .await
            .expect("mark cached body");
        assert_eq!(
            db.get_message(calendar_message_id)
                .await
                .expect("read cached MIME")
                .body_text
                .as_deref(),
            Some("cached body")
        );
        use crate::search::{SearchIndex, TursoSearch};
        assert!(
            TursoSearch::new(db.clone())
                .search("Invitation", 10)
                .await
                .expect("search indexed MIME body")
                .contains(&calendar_message_id)
        );
        assert_eq!(
            db.attachment_bytes(calendar_message_id, 0)
                .await
                .expect("calendar attachment bytes")
                .0,
            "invite.ics"
        );

        // Лёгкий Gmail metadata update не должен затереть уже загруженный raw,
        // вложения или FTS-тело того же письма.
        db.save_discovered_messages(
            account.id,
            &[DiscoveredMessage {
                received_at_ms: None,
                uidvalidity: None,
                folder_path: "INBOX".into(),
                uid: 5,
                remote_id: Some("calendar-message".into()),
                size: Some(calendar_raw.len() as u32),
                seen: true,
                flagged: false,
                answered: false,
                draft: false,
                raw: b"Subject: Meeting\r\n\r\npreview".to_vec(),
                body_fetched: false,
                has_attachments: None,
            }],
            false,
        )
        .await
        .expect("save metadata projection over full body");
        assert!(
            db.message_fetch_locator(calendar_message_id)
                .await
                .expect("read full-body locator")
                .expect("full-body locator")
                .body_fetched
        );
        assert_eq!(
            db.message_raw_bytes(calendar_message_id)
                .await
                .expect("full raw is preserved"),
            calendar_raw
        );
        assert_eq!(
            db.get_message(calendar_message_id)
                .await
                .expect("attachments are preserved")
                .attachments
                .len(),
            1
        );

        // Новая metadata-проекция доступна в списке, но открытие должно
        // инициировать ленивую загрузку полного MIME.
        db.save_discovered_messages(
            account.id,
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
                raw: b"Subject: Large\r\n\r\nsmall preview".to_vec(),
                body_fetched: false,
                has_attachments: None,
            }],
            false,
        )
        .await
        .expect("save metadata-only message");
        let (metadata_message_id,): (i64,) =
            sqlx::query_as("SELECT id FROM messages WHERE folder_id=? AND uid=6")
                .bind(folder_id)
                .fetch_one(&db.pool)
                .await
                .expect("metadata message id");
        assert!(
            !db.message_fetch_locator(metadata_message_id)
                .await
                .expect("read metadata locator")
                .expect("metadata locator")
                .body_fetched
        );
        db.store_fetched_raw(
            &db.message_fetch_locator(metadata_message_id)
                .await
                .unwrap()
                .unwrap(),
            b"Subject: Large\r\n\r\nfull body".to_vec(),
        )
        .await
        .expect("store lazy full raw");
        assert!(
            db.message_fetch_locator(metadata_message_id)
                .await
                .expect("read hydrated locator")
                .expect("hydrated locator")
                .body_fetched
        );

        let custom_smart = crate::model::SmartFolder {
            id: "test-subject".into(),
            name: "Test subject".into(),
            icon: Some("search".into()),
            is_builtin: false,
            enabled: true,
            sort_order: 99,
            groups: vec![crate::model::SmartConditionGroup {
                logic: "all".into(),
                conditions: vec![crate::model::SmartCondition {
                    field: "subject".into(),
                    op: "contains".into(),
                    value: "secret".into(),
                    unit: None,
                    value2: None,
                }],
            }],
        };
        db.save_smart_folders(std::slice::from_ref(&custom_smart))
            .await
            .expect("save smart folder in core");
        assert!(
            db.list_smart_folders()
                .await
                .expect("list smart folders")
                .iter()
                .any(|folder| folder.id == custom_smart.id)
        );
        let smart_messages = db
            .list_smart_folder_messages(&custom_smart.id, 100)
            .await
            .expect("execute smart folder in core");
        assert!(
            smart_messages
                .iter()
                .any(|message| message.id == message_id)
        );
        db.set_unified_source(folder_id, false)
            .await
            .expect("exclude unified source");
        assert!(
            db.list_smart_folder_messages(&custom_smart.id, 100)
                .await
                .expect("execute excluded smart source")
                .is_empty()
        );
        db.set_unified_source(folder_id, true)
            .await
            .expect("restore unified source");
        db.save_smart_folders(&[])
            .await
            .expect("delete omitted custom smart folder");

        let api_token = "tm_integration_test_token";
        use sha2::Digest;
        let api_hash = sha2::Sha256::digest(api_token.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        sqlx::query(
            "INSERT INTO api_clients(name, token_ref, token_hash, caps)
             VALUES('integration', 'not-used-in-test', ?, '[\"read\"]')",
        )
        .bind(api_hash)
        .execute(&db.write_pool)
        .await
        .expect("insert API test client");
        let api_core = Arc::new(crate::Core {
            db: db.clone(),
            search: Arc::new(crate::search::TursoSearch::new(db.clone())),
            crypto: crypto.clone(),
            accounts: crate::account::AccountManager::new(db.clone()),
        });
        let audit_core = api_core.clone();
        let api_server = crate::api::start_server(api_core, 0)
            .await
            .expect("start loopback API");
        let api_url = format!("http://127.0.0.1:{}", api_server.port);
        let http = reqwest::Client::new();
        assert_eq!(
            http.get(format!("{api_url}/health"))
                .send()
                .await
                .expect("API health")
                .status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            http.get(format!("{api_url}/v1/tools"))
                .send()
                .await
                .expect("unauthorized API")
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            http.get(format!("{api_url}/v1/tools"))
                .bearer_auth("tm_invalid")
                .send()
                .await
                .expect("invalid API token")
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        let tools: serde_json::Value = http
            .get(format!("{api_url}/v1/tools"))
            .bearer_auth(api_token)
            .send()
            .await
            .expect("authorized tools")
            .json()
            .await
            .expect("tools json");
        assert!(tools["tools"].as_array().is_some_and(|tools| {
            tools.iter().any(|tool| tool["name"] == "list_messages")
                && !tools.iter().any(|tool| tool["name"] == "send")
        }));
        assert_eq!(
            http.post(format!("{api_url}/v1/tools/label"))
                .bearer_auth(api_token)
                .json(&serde_json::json!({"message_id": message_id, "label_id": 1}))
                .send()
                .await
                .expect("denied API call")
                .status(),
            reqwest::StatusCode::FORBIDDEN
        );
        api_server.stop();
        assert!(
            crate::api::list_audit(audit_core.as_ref(), 10)
                .await
                .expect("API audit")
                .iter()
                .any(|entry| entry.action == "tool:label:denied")
        );

        sqlx::query("DELETE FROM accounts WHERE id=?")
            .bind(account.id)
            .execute(&db.write_pool)
            .await
            .expect("delete account");
        let (after,): (i64,) = sqlx::query_as("SELECT count(*) FROM message_search")
            .fetch_one(&db.pool)
            .await
            .expect("fts count after cascade");
        assert_eq!(after, 0);

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    #[tokio::test]
    async fn auxiliary_deltas_preserve_unchanged_rows_and_commit_cursors() {
        use crate::account::{DavCalendar, DavContact, DavEvent, DavSyncResult, SyncScope};
        use crate::model::{
            Alarm, Attendee, AuthKind, BackendKind, ContactAddress, ContactPhone, NewAccount,
            Provider,
        };

        fn event(id: &str, summary: &str) -> DavEvent {
            DavEvent {
                remote_url: Some(format!("google-event:{id}")),
                uid: id.into(),
                summary: summary.into(),
                description: None,
                location: None,
                dtstart: "2026-07-17T10:00:00Z".into(),
                dtend: None,
                rrule: None,
                recurrence_id: None,
                exdates: None,
                rdates: None,
                status: Some("confirmed".into()),
                attendees: vec![Attendee {
                    email: format!("guest-{id}@example.test"),
                    name: Some("Guest".into()),
                    role: Some("REQ-PARTICIPANT".into()),
                    partstat: Some("ACCEPTED".into()),
                    rsvp: false,
                }],
                alarms: vec![Alarm {
                    trigger_minutes: 15,
                    action: "DISPLAY".into(),
                }],
                timezone: Some("Europe/Moscow".into()),
                transp: Some("OPAQUE".into()),
                class: Some("PRIVATE".into()),
                categories: vec!["Demo".into()],
                url: Some("https://example.test/event".into()),
                organizer: Some("owner@example.test".into()),
                sequence: 3,
                raw: format!("event:{id}:{summary}"),
                etag: None,
            }
        }

        fn contact(id: &str, name: &str) -> DavContact {
            DavContact {
                remote_url: Some(format!("google-contact:people/{id}")),
                uid: format!("people/{id}"),
                display_name: name.into(),
                first_name: None,
                last_name: None,
                organization: None,
                emails: vec![format!("{id}@example.test")],
                phones: vec![ContactPhone {
                    number: format!("+7999000000{id}"),
                    kind: Some("mobile".into()),
                    extension: Some(format!("10{id}")),
                }],
                addresses: vec![ContactAddress {
                    kind: Some("home".into()),
                    street: Some(format!("ул. Тестовая, {id}")),
                    city: Some("Москва".into()),
                    region: None,
                    postal_code: Some("101000".into()),
                    country: Some("Россия".into()),
                }],
                raw: format!("contact:{id}:{name}"),
                etag: None,
            }
        }

        let root =
            std::env::temp_dir().join(format!("truemail-aux-delta-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");
        db.migrate().await.expect("migrate database");
        let account = db
            .save_account(&NewAccount {
                email: "delta@example.test".into(),
                display_name: "Delta test".into(),
                provider: Provider::Gmail,
                backend_kind: BackendKind::Imap,
                auth_kind: AuthKind::Oauth2,
                imap: None,
                smtp: None,
                ews_url: None,
                caldav_url: None,
                carddav_url: None,
                jmap_url: None,
                username: None,
                secret_ref: "delta-test".into(),
                color: None,
            })
            .await
            .expect("save account");

        let full = DavSyncResult {
            calendars: vec![DavCalendar {
                url: "google-calendar:primary".into(),
                name: "Primary".into(),
                ctag: None,
                sync_token: Some("calendar-token-1".into()),
                sync_scope: SyncScope::Full,
                deleted_event_urls: Vec::new(),
                events: vec![
                    event("event-1", "One"),
                    event("event-2", "Two"),
                    event("event-3", "Three"),
                ],
            }],
            calendars_available: true,
            contacts: vec![
                contact("1", "One"),
                contact("2", "Two"),
                contact("3", "Three"),
            ],
            contact_collections: Vec::new(),
            contacts_available: true,
            contacts_scope: SyncScope::Full,
            contacts_sync_token: Some("contacts-token-1".into()),
            deleted_contact_urls: Vec::new(),
        };
        db.save_google_services(account.id, &full)
            .await
            .expect("save full auxiliary snapshot");
        let (calendars, _) = db
            .list_calendars_and_events()
            .await
            .expect("load calendars");
        let calendar_id = calendars[0].id;
        db.set_calendar_visible(calendar_id, false)
            .await
            .expect("hide calendar");

        let delta = DavSyncResult {
            calendars: vec![DavCalendar {
                url: "google-calendar:primary".into(),
                name: "Primary".into(),
                ctag: None,
                sync_token: Some("calendar-token-2".into()),
                sync_scope: SyncScope::Delta,
                deleted_event_urls: vec!["google-event:event-2".into()],
                events: vec![event("event-1", "One updated")],
            }],
            calendars_available: true,
            contacts: vec![contact("1", "One updated")],
            contact_collections: Vec::new(),
            contacts_available: true,
            contacts_scope: SyncScope::Delta,
            contacts_sync_token: Some("contacts-token-2".into()),
            deleted_contact_urls: vec!["google-contact:people/2".into()],
        };
        db.save_google_services(account.id, &delta)
            .await
            .expect("save auxiliary delta");

        let temporarily_unavailable = DavSyncResult {
            calendars: Vec::new(),
            calendars_available: false,
            contacts: Vec::new(),
            contact_collections: Vec::new(),
            contacts_available: false,
            contacts_scope: SyncScope::Unchanged,
            contacts_sync_token: None,
            deleted_contact_urls: Vec::new(),
        };
        db.save_auxiliary_data(account.id, "google", &temporarily_unavailable)
            .await
            .expect("preserve unavailable auxiliary data");

        let events: Vec<(String,)> = sqlx::query_as("SELECT summary FROM events ORDER BY summary")
            .fetch_all(&db.pool)
            .await
            .expect("read events after delta");
        assert_eq!(events, vec![("One updated".into(),), ("Three".into(),)]);
        let (loaded_calendars, loaded_events) = db
            .list_calendars_and_events()
            .await
            .expect("load event children");
        assert!(!loaded_calendars[0].visible);
        let updated = loaded_events
            .iter()
            .find(|event| event.summary == "One updated")
            .expect("updated event");
        assert_eq!(updated.attendees.len(), 1);
        assert_eq!(updated.attendees[0].partstat.as_deref(), Some("ACCEPTED"));
        assert_eq!(updated.alarms.len(), 1);
        assert_eq!(updated.alarms[0].trigger_minutes, 15);
        assert_eq!(updated.timezone.as_deref(), Some("Europe/Moscow"));
        assert_eq!(updated.transp, Some(crate::model::Transp::Opaque));
        assert_eq!(updated.class, Some(crate::model::EventClass::Private));
        assert_eq!(updated.categories, ["Demo"]);
        assert_eq!(updated.url.as_deref(), Some("https://example.test/event"));
        assert_eq!(updated.organizer.as_deref(), Some("owner@example.test"));
        assert_eq!(updated.sequence, 3);
        let contacts: Vec<(String,)> = sqlx::query_as(
            "SELECT display_name FROM contacts WHERE uid NOT LIKE 'mail:%' ORDER BY display_name",
        )
        .fetch_all(&db.pool)
        .await
        .expect("read contacts after delta");
        assert_eq!(contacts, vec![("One updated".into(),), ("Three".into(),)]);
        let loaded_contacts = db.list_contacts(None).await.expect("load contacts");
        let updated_contact = loaded_contacts
            .iter()
            .find(|contact| contact.display_name == "One updated")
            .expect("updated contact");
        assert_eq!(updated_contact.phones.len(), 1);
        assert_eq!(updated_contact.phones[0].number, "+79990000001");
        assert_eq!(updated_contact.phones[0].kind.as_deref(), Some("mobile"));
        assert_eq!(updated_contact.phones[0].extension.as_deref(), Some("101"));
        // Почтовые адреса переживают дельту так же, как телефоны, и читаются
        // одним запросом на всю книгу (см. list_contacts).
        assert_eq!(updated_contact.addresses.len(), 1);
        assert_eq!(
            updated_contact.addresses[0].street.as_deref(),
            Some("ул. Тестовая, 1")
        );
        assert_eq!(updated_contact.addresses[0].city.as_deref(), Some("Москва"));
        assert_eq!(updated_contact.addresses[0].region, None);
        assert_eq!(
            updated_contact.addresses[0].postal_code.as_deref(),
            Some("101000")
        );
        assert_eq!(updated_contact.addresses[0].kind.as_deref(), Some("home"));
        db.hide_local_contact(updated_contact.id.expect("contact id"))
            .await
            .expect("hide contact");
        assert!(
            db.list_contacts(None)
                .await
                .expect("load visible contacts")
                .iter()
                .all(|contact| contact.display_name != "One updated")
        );
        let cursors = db
            .auxiliary_sync_cursors(account.id)
            .await
            .expect("read auxiliary cursors");
        assert_eq!(
            cursors
                .calendars
                .get("google-calendar:primary")
                .and_then(|cursor| cursor.sync_token.as_deref()),
            Some("calendar-token-2")
        );
        assert_eq!(
            cursors.contacts_sync_token.as_deref(),
            Some("contacts-token-2")
        );

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    /// Дельта изменений (Этап 1, задача A в crates/core/src/storage/repo.rs):
    /// создание, перенос времени, отмена, смена места, смена состава
    /// участников классифицируются по-разному, а правка только description -
    /// не меняющая ничего из перечисленного - изменением не считается вовсе.
    #[tokio::test]
    async fn auxiliary_delta_classifies_calendar_changes() {
        use crate::account::{DavCalendar, DavEvent, DavSyncResult, SyncScope};
        use crate::model::{Attendee, AuthKind, BackendKind, NewAccount, Provider};
        use crate::storage::repo::CalendarChangeKind;

        fn basic_event(
            id: &str,
            summary: &str,
            dtstart: &str,
            location: Option<&str>,
            status: Option<&str>,
            attendees: Vec<Attendee>,
        ) -> DavEvent {
            DavEvent {
                remote_url: Some(format!("google-event:{id}")),
                uid: id.into(),
                summary: summary.into(),
                description: Some("описание встречи".into()),
                location: location.map(str::to_owned),
                dtstart: dtstart.into(),
                dtend: None,
                rrule: None,
                recurrence_id: None,
                exdates: None,
                rdates: None,
                status: status.map(str::to_owned),
                attendees,
                alarms: Vec::new(),
                timezone: None,
                transp: None,
                class: None,
                categories: Vec::new(),
                url: None,
                organizer: None,
                sequence: 0,
                raw: format!("event:{id}:{summary}"),
                etag: None,
            }
        }

        let root =
            std::env::temp_dir().join(format!("truemail-aux-changes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");
        db.migrate().await.expect("migrate database");
        let account = db
            .save_account(&NewAccount {
                email: "changes@example.test".into(),
                display_name: "Changes test".into(),
                provider: Provider::Gmail,
                backend_kind: BackendKind::Imap,
                auth_kind: AuthKind::Oauth2,
                imap: None,
                smtp: None,
                ews_url: None,
                caldav_url: None,
                carddav_url: None,
                jmap_url: None,
                username: None,
                secret_ref: "changes-test".into(),
                color: None,
            })
            .await
            .expect("save account");

        let guest_a = Attendee {
            email: "a@example.test".into(),
            name: None,
            role: Some("REQ-PARTICIPANT".into()),
            partstat: None,
            rsvp: false,
        };
        let guest_b = Attendee {
            email: "b@example.test".into(),
            name: None,
            role: Some("REQ-PARTICIPANT".into()),
            partstat: None,
            rsvp: false,
        };

        let full = DavSyncResult {
            calendars: vec![DavCalendar {
                url: "google-calendar:primary".into(),
                name: "Primary".into(),
                ctag: None,
                sync_token: Some("token-1".into()),
                sync_scope: SyncScope::Full,
                deleted_event_urls: Vec::new(),
                events: vec![
                    basic_event(
                        "reschedule-me",
                        "Rescheduled meeting",
                        "2026-07-20T10:00:00Z",
                        Some("Room A"),
                        None,
                        vec![guest_a.clone()],
                    ),
                    basic_event(
                        "cancel-me",
                        "Cancelled meeting",
                        "2026-07-20T11:00:00Z",
                        Some("Room A"),
                        None,
                        vec![guest_a.clone()],
                    ),
                    basic_event(
                        "relocate-me",
                        "Location meeting",
                        "2026-07-20T12:00:00Z",
                        Some("Room A"),
                        None,
                        vec![guest_a.clone()],
                    ),
                    basic_event(
                        "reinvite-me",
                        "Attendee meeting",
                        "2026-07-20T13:00:00Z",
                        Some("Room A"),
                        None,
                        vec![guest_a.clone()],
                    ),
                    basic_event(
                        "quiet-me",
                        "Quiet meeting",
                        "2026-07-20T14:00:00Z",
                        Some("Room A"),
                        None,
                        vec![guest_a.clone()],
                    ),
                ],
            }],
            calendars_available: true,
            contacts: Vec::new(),
            contact_collections: Vec::new(),
            contacts_available: false,
            contacts_scope: SyncScope::Unchanged,
            contacts_sync_token: None,
            deleted_contact_urls: Vec::new(),
        };
        let full_result = db
            .save_google_services(account.id, &full)
            .await
            .expect("save full snapshot");
        assert!(
            full_result.changes.is_empty(),
            "полный снимок (первая синхронизация) не должен порождать changes"
        );

        let mut quiet_only_description = basic_event(
            "quiet-me",
            "Quiet meeting",
            "2026-07-20T14:00:00Z",
            Some("Room A"),
            None,
            vec![guest_a.clone()],
        );
        quiet_only_description.description =
            Some("другое описание, без смысловых изменений".into());

        let delta = DavSyncResult {
            calendars: vec![DavCalendar {
                url: "google-calendar:primary".into(),
                name: "Primary".into(),
                ctag: None,
                sync_token: Some("token-2".into()),
                sync_scope: SyncScope::Delta,
                deleted_event_urls: Vec::new(),
                events: vec![
                    basic_event(
                        "reschedule-me",
                        "Rescheduled meeting",
                        "2026-07-20T15:00:00Z",
                        Some("Room A"),
                        None,
                        vec![guest_a.clone()],
                    ),
                    basic_event(
                        "cancel-me",
                        "Cancelled meeting",
                        "2026-07-20T11:00:00Z",
                        Some("Room A"),
                        Some("CANCELLED"),
                        vec![guest_a.clone()],
                    ),
                    basic_event(
                        "relocate-me",
                        "Location meeting",
                        "2026-07-20T12:00:00Z",
                        Some("Room B"),
                        None,
                        vec![guest_a.clone()],
                    ),
                    basic_event(
                        "reinvite-me",
                        "Attendee meeting",
                        "2026-07-20T13:00:00Z",
                        Some("Room A"),
                        None,
                        vec![guest_b.clone()],
                    ),
                    quiet_only_description,
                    basic_event(
                        "brand-new",
                        "New meeting",
                        "2026-07-20T16:00:00Z",
                        Some("Room C"),
                        None,
                        Vec::new(),
                    ),
                ],
            }],
            calendars_available: true,
            contacts: Vec::new(),
            contact_collections: Vec::new(),
            contacts_available: false,
            contacts_scope: SyncScope::Unchanged,
            contacts_sync_token: None,
            deleted_contact_urls: Vec::new(),
        };
        let delta_result = db
            .save_google_services(account.id, &delta)
            .await
            .expect("save delta");

        let kind_for = |summary: &str| {
            delta_result
                .changes
                .iter()
                .find(|change| change.summary == summary)
                .map(|change| change.kind)
        };
        assert_eq!(
            kind_for("Rescheduled meeting"),
            Some(CalendarChangeKind::Rescheduled)
        );
        assert_eq!(
            kind_for("Cancelled meeting"),
            Some(CalendarChangeKind::Cancelled)
        );
        assert_eq!(
            kind_for("Location meeting"),
            Some(CalendarChangeKind::LocationChanged)
        );
        assert_eq!(
            kind_for("Attendee meeting"),
            Some(CalendarChangeKind::AttendeesChanged)
        );
        assert_eq!(kind_for("New meeting"), Some(CalendarChangeKind::Created));
        assert!(
            kind_for("Quiet meeting").is_none(),
            "изменение только description не должно попадать в changes"
        );
        assert_eq!(
            delta_result.changes.len(),
            5,
            "ровно пять из шести событий дали смысловое изменение"
        );

        let rescheduled = delta_result
            .changes
            .iter()
            .find(|change| change.summary == "Rescheduled meeting")
            .expect("запись о переносе");
        assert_eq!(
            rescheduled.previous_start.as_deref(),
            Some("2026-07-20T10:00:00Z")
        );
        assert_eq!(rescheduled.start.as_deref(), Some("2026-07-20T15:00:00Z"));

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    /// Задача B: Google в delta-синхронизации присылает отменённое событие
    /// огрызком (заполнены только remote-идентификатор и статус, summary и
    /// dtstart - пустые строки). Задача A должна подставить прежние значения
    /// из БД, а не затереть встречу пустым названием и пустой датой.
    #[tokio::test]
    async fn cancelled_event_snippet_preserves_summary_and_dtstart() {
        use crate::account::{DavCalendar, DavEvent, DavSyncResult, SyncScope};
        use crate::model::{AuthKind, BackendKind, NewAccount, Provider};
        use crate::storage::repo::CalendarChangeKind;

        fn full_event(id: &str, summary: &str, dtstart: &str, location: Option<&str>) -> DavEvent {
            DavEvent {
                remote_url: Some(format!("google-event:{id}")),
                uid: id.into(),
                summary: summary.into(),
                description: None,
                location: location.map(str::to_owned),
                dtstart: dtstart.into(),
                dtend: None,
                rrule: None,
                recurrence_id: None,
                exdates: None,
                rdates: None,
                status: Some("confirmed".into()),
                attendees: Vec::new(),
                alarms: Vec::new(),
                timezone: None,
                transp: None,
                class: None,
                categories: Vec::new(),
                url: None,
                organizer: None,
                sequence: 0,
                raw: format!("event:{id}:{summary}"),
                etag: None,
            }
        }

        // Та же форма, что отдаёт cancelled_google_event() в
        // crates/core/src/account/google_services.rs для delta-огрызка.
        fn cancelled_snippet(id: &str) -> DavEvent {
            DavEvent {
                remote_url: Some(format!("google-event:{id}")),
                uid: id.into(),
                summary: String::new(),
                description: None,
                location: None,
                dtstart: String::new(),
                dtend: None,
                rrule: None,
                recurrence_id: None,
                exdates: None,
                rdates: None,
                status: Some("CANCELLED".into()),
                attendees: Vec::new(),
                alarms: Vec::new(),
                timezone: None,
                transp: None,
                class: None,
                categories: Vec::new(),
                url: None,
                organizer: None,
                sequence: 0,
                raw: format!("event:{id}:cancelled"),
                etag: None,
            }
        }

        let root =
            std::env::temp_dir().join(format!("truemail-aux-snippet-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");
        db.migrate().await.expect("migrate database");
        let account = db
            .save_account(&NewAccount {
                email: "snippet@example.test".into(),
                display_name: "Snippet test".into(),
                provider: Provider::Gmail,
                backend_kind: BackendKind::Imap,
                auth_kind: AuthKind::Oauth2,
                imap: None,
                smtp: None,
                ews_url: None,
                caldav_url: None,
                carddav_url: None,
                jmap_url: None,
                username: None,
                secret_ref: "snippet-test".into(),
                color: None,
            })
            .await
            .expect("save account");

        let full = DavSyncResult {
            calendars: vec![DavCalendar {
                url: "google-calendar:primary".into(),
                name: "Primary".into(),
                ctag: None,
                sync_token: Some("token-1".into()),
                sync_scope: SyncScope::Full,
                deleted_event_urls: Vec::new(),
                events: vec![full_event(
                    "meeting-1",
                    "Ежедневный созвон",
                    "2026-07-21T09:00:00Z",
                    Some("Zoom"),
                )],
            }],
            calendars_available: true,
            contacts: Vec::new(),
            contact_collections: Vec::new(),
            contacts_available: false,
            contacts_scope: SyncScope::Unchanged,
            contacts_sync_token: None,
            deleted_contact_urls: Vec::new(),
        };
        db.save_google_services(account.id, &full)
            .await
            .expect("save full snapshot");

        let delta = DavSyncResult {
            calendars: vec![DavCalendar {
                url: "google-calendar:primary".into(),
                name: "Primary".into(),
                ctag: None,
                sync_token: Some("token-2".into()),
                sync_scope: SyncScope::Delta,
                deleted_event_urls: Vec::new(),
                events: vec![cancelled_snippet("meeting-1")],
            }],
            calendars_available: true,
            contacts: Vec::new(),
            contact_collections: Vec::new(),
            contacts_available: false,
            contacts_scope: SyncScope::Unchanged,
            contacts_sync_token: None,
            deleted_contact_urls: Vec::new(),
        };
        let delta_result = db
            .save_google_services(account.id, &delta)
            .await
            .expect("save cancelled snippet");

        let (summary, dtstart, status, all_day): (String, String, Option<String>, i64) =
            sqlx::query_as(
                "SELECT summary, dtstart, status, all_day FROM events
                 WHERE calendar_id IN (SELECT id FROM calendars WHERE account_id=?)",
            )
            .bind(account.id)
            .fetch_one(&db.pool)
            .await
            .expect("read event after cancellation");
        assert_eq!(
            summary, "Ежедневный созвон",
            "огрызок не должен затирать summary прежним пустым значением"
        );
        assert_eq!(
            dtstart, "2026-07-21T09:00:00Z",
            "огрызок не должен затирать dtstart"
        );
        assert_eq!(status.as_deref(), Some("CANCELLED"));
        assert_eq!(
            all_day, 0,
            "флаг \"весь день\" не должен сброситься из-за пустого dtstart в огрызке"
        );

        assert_eq!(delta_result.changes.len(), 1);
        assert_eq!(delta_result.changes[0].kind, CalendarChangeKind::Cancelled);
        assert_eq!(delta_result.changes[0].summary, "Ежедневный созвон");

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    #[tokio::test]
    async fn partial_legacy_rule_import_does_not_restore_a_deleted_rule() {
        let root = std::env::temp_dir().join(format!("truemail-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .unwrap();
        db.migrate().await.unwrap();
        db.set_setting(
            "mail_rules_ui",
            r#"[
            {"id":"archive","name":"Archive","field":"subject","operator":"contains",
             "value":"test","action":"archive"}, {"id":"unknown"}
        ]"#,
        )
        .await
        .unwrap();
        db.import_legacy_mail_rules().await.unwrap();
        let deleted = sqlx::query("DELETE FROM mail_rules WHERE id='archive'")
            .execute(&db.write_pool)
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), 1);
        db.import_legacy_mail_rules().await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mail_rules")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        assert!(db.setting("mail_rules_ui").await.unwrap().is_some());
        db.close().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn mail_rules_queue_each_matching_message_once() {
        use crate::model::{
            AuthKind, BackendKind, MailRuleAction, MailRuleCondition, MailRuleGroup, MailRuleInput,
            NewAccount, Provider, Security, ServerConfig,
        };

        let root = std::env::temp_dir().join(format!("truemail-rules-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");
        db.migrate().await.expect("migrate database");
        let account = db
            .save_account(&NewAccount {
                email: "rules@example.test".into(),
                display_name: "Rules test".into(),
                provider: Provider::Generic,
                backend_kind: BackendKind::Imap,
                auth_kind: AuthKind::Oauth2,
                imap: Some(ServerConfig {
                    host: "imap.example.test".into(),
                    port: 993,
                    security: Security::Ssl,
                    tls_insecure: false,
                }),
                smtp: None,
                ews_url: None,
                caldav_url: None,
                carddav_url: None,
                jmap_url: None,
                username: Some("rules@example.test".into()),
                secret_ref: "test-keychain-ref".into(),
                color: None,
            })
            .await
            .expect("save account");
        for (path, name, role) in [
            ("INBOX", "Inbox", "inbox"),
            ("Archive", "Archive", "archive"),
        ] {
            sqlx::query(
                "INSERT INTO folders(account_id, remote_path, display_name, role)
                 VALUES(?, ?, ?, ?)",
            )
            .bind(account.id)
            .bind(path)
            .bind(name)
            .bind(role)
            .execute(&db.write_pool)
            .await
            .expect("insert folder");
        }
        let (inbox_id,): (i64,) =
            sqlx::query_as("SELECT id FROM folders WHERE account_id=? AND role='inbox'")
                .bind(account.id)
                .fetch_one(&db.pool)
                .await
                .expect("inbox id");
        sqlx::query(
            "INSERT INTO messages(account_id, folder_id, uid, from_addr, subject)
             VALUES(?, ?, 42, 'alerts@example.test', 'Build failed')",
        )
        .bind(account.id)
        .bind(inbox_id)
        .execute(&db.write_pool)
        .await
        .expect("insert matching message");

        db.save_mail_rule(
            &MailRuleInput {
                id: "archive-alerts".into(),
                name: "Archive alerts".into(),
                account_id: Some(account.id),
                enabled: true,
                groups: vec![MailRuleGroup {
                    logic: "all".into(),
                    conditions: vec![MailRuleCondition {
                        field: "sender".into(),
                        op: "contains".into(),
                        value: "alerts@".into(),
                        unit: None,
                        value2: None,
                    }],
                }],
                exceptions: Vec::new(),
                actions: vec![MailRuleAction {
                    kind: "archive".into(),
                    folder_id: None,
                    folder_role: None,
                    label_id: None,
                }],
                confirm_key: None,
            },
            true,
            None,
        )
        .await
        .expect("save rule");
        assert_eq!(db.process_mail_rules().await.expect("process rule"), 1);
        assert_eq!(db.process_mail_rules().await.expect("process again"), 0);

        let operations: Vec<(String, String)> =
            sqlx::query_as("SELECT op_kind, payload FROM outbox_ops WHERE status='pending'")
                .fetch_all(&db.pool)
                .await
                .expect("read queued operation");
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].0, "move");
        assert!(
            operations[0]
                .1
                .contains("\"target_folder_path\":\"Archive\"")
        );
        let (progress,): (i64,) =
            sqlx::query_as("SELECT progress_message_id FROM mail_rules WHERE id='archive-alerts'")
                .fetch_one(&db.pool)
                .await
                .expect("read rule progress");
        assert!(progress > 0);

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }

    #[tokio::test]
    async fn outbox_move_retries_completes_and_can_be_undone() {
        use crate::model::{AuthKind, BackendKind, NewAccount, Provider, Security, ServerConfig};

        let root = std::env::temp_dir().join(format!("truemail-outbox-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp data dir");
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key(random_key())),
            &DatabaseKey::from_key(random_key()),
        )
        .await
        .expect("open database");
        db.migrate().await.expect("migrate database");
        let account = db
            .save_account(&NewAccount {
                email: "outbox@example.test".into(),
                display_name: "Outbox test".into(),
                provider: Provider::Generic,
                backend_kind: BackendKind::Imap,
                auth_kind: AuthKind::Oauth2,
                imap: Some(ServerConfig {
                    host: "imap.example.test".into(),
                    port: 993,
                    security: Security::Ssl,
                    tls_insecure: false,
                }),
                smtp: None,
                ews_url: None,
                caldav_url: None,
                carddav_url: None,
                jmap_url: None,
                username: Some("outbox@example.test".into()),
                secret_ref: "test-keychain-ref".into(),
                color: None,
            })
            .await
            .expect("save account");
        for (path, name, role) in [
            ("INBOX", "Inbox", "inbox"),
            ("Archive", "Archive", "archive"),
            ("Trash", "Trash", "trash"),
        ] {
            sqlx::query(
                "INSERT INTO folders(account_id, remote_path, display_name, role)
                 VALUES(?, ?, ?, ?)",
            )
            .bind(account.id)
            .bind(path)
            .bind(name)
            .bind(role)
            .execute(&db.write_pool)
            .await
            .expect("insert folder");
        }
        let (inbox_id,): (i64,) =
            sqlx::query_as("SELECT id FROM folders WHERE account_id=? AND role='inbox'")
                .bind(account.id)
                .fetch_one(&db.pool)
                .await
                .expect("inbox id");
        let mut message_ids = Vec::new();
        for uid in [41_i64, 42] {
            let id = sqlx::query_scalar(
                "INSERT INTO messages(account_id, folder_id, uid, subject)
                 VALUES(?, ?, ?, ?) RETURNING id",
            )
            .bind(account.id)
            .bind(inbox_id)
            .bind(uid)
            .bind(format!("Message {uid}"))
            .fetch_one(&db.write_pool)
            .await
            .expect("insert message");
            message_ids.push(id);
        }

        let queued = db
            .queue_message_action(&message_ids[..1], "archive")
            .await
            .expect("queue archive");
        sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now') WHERE id=?")
            .bind(queued.operation_ids[0])
            .execute(&db.write_pool)
            .await
            .expect("make operation due");
        let first_claim = db
            .claim_outbox_operations(account.id, 10)
            .await
            .expect("claim operation");
        assert_eq!(first_claim.len(), 1);
        assert_eq!(first_claim[0].op_kind, "move");
        db.fail_outbox_operation(first_claim[0].id, "temporary network failure")
            .await
            .expect("schedule retry");
        let retry: (String, i64, String) =
            sqlx::query_as("SELECT status, attempts, last_error FROM outbox_ops WHERE id=?")
                .bind(first_claim[0].id)
                .fetch_one(&db.pool)
                .await
                .expect("read retry state");
        assert_eq!(
            retry,
            ("retry".into(), 1, "temporary network failure".into())
        );
        sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now') WHERE id=?")
            .bind(first_claim[0].id)
            .execute(&db.write_pool)
            .await
            .expect("make retry due");
        let second_claim = db
            .claim_outbox_operations(account.id, 10)
            .await
            .expect("claim retry");
        assert_eq!(second_claim.len(), 1);
        db.complete_outbox_operation(&second_claim[0])
            .await
            .expect("complete operation");
        let first_exists: (i64,) = sqlx::query_as("SELECT count(*) FROM messages WHERE id=?")
            .bind(message_ids[0])
            .fetch_one(&db.pool)
            .await
            .expect("check completed message");
        assert_eq!(first_exists.0, 0);

        let undo = db
            .queue_message_action(&message_ids[1..], "trash")
            .await
            .expect("queue trash");
        assert_eq!(
            db.cancel_outbox_operations(&undo.operation_ids)
                .await
                .expect("undo pending action"),
            1
        );
        let second_exists: (i64,) = sqlx::query_as("SELECT count(*) FROM messages WHERE id=?")
            .bind(message_ids[1])
            .fetch_one(&db.pool)
            .await
            .expect("check undone message");
        assert_eq!(second_exists.0, 1);

        let scheduled = db
            .queue_outgoing_send(
                account.id,
                crate::backend::OutgoingMessage {
                    from: "me@example.test".into(),
                    to: vec!["you@example.test".into()],
                    subject: "тема".into(),
                    body_text: "текст".into(),
                    ..Default::default()
                },
                crate::model::SEND_ORIGIN_SCHEDULED,
                None,
                0,
            )
            .await
            .expect("queue scheduled send")
            .operation_id;
        assert_eq!(
            db.claim_send_operation(account.id)
                .await
                .unwrap()
                .unwrap()
                .id,
            scheduled
        );
        db.convert_send_to_sent_append(scheduled, b"mime")
            .await
            .expect("convert delivered SMTP operation");
        let converted: (String, String, i64) =
            sqlx::query_as("SELECT op_kind, status, attempts FROM outbox_ops WHERE id=?")
                .bind(scheduled)
                .fetch_one(&db.pool)
                .await
                .expect("read append operation owned by the sender");
        assert_eq!(converted, ("append_sent".into(), "processing".into(), 0));

        db.close().await;
        std::fs::remove_dir_all(root).expect("remove temp data dir");
    }
}
