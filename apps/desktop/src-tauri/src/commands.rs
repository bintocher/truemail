//! Tauri-команды: тонкая прослойка между фронтендом и ядром.
//! Фронтенд (ui/) вызывает их через `invoke(...)`.

use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    str::FromStr,
    sync::Arc,
};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};
use tauri_plugin_shell::ShellExt;
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use truemail_core::Core;
use truemail_core::account::{
    ContactInput, EventInput, InboxSyncResult, RemoteObject, configured_google_client_id,
    configured_google_client_secret, configured_microsoft_client_id, configured_microsoft_tenant,
    configured_yandex_client_id, configured_yandex_redirect_uri,
};
use truemail_core::api::{
    ApiAuditEntry, ApiClient, Capability, CreatedApiClient, McpTool, mcp_tools,
};
use truemail_core::model::{
    Account, AuthKind, BackendKind, Contact, Event, EventStatus, FlagChangeReason, Folder,
    IgnoreConversationPreview, IgnoreJobReport, IgnoredConversation, Keybinding, LimitSection,
    LimitValue, MailRule, MailRuleInput, MessageFull, MessageMeta, MessageTask, MessageTaskInput,
    MessageTemplate, PinMessagesResult, PinnedMessageList, Provider, QuickStep, QuickStepInput,
    QuickStepReport, RsvpResponse, Security, SenderPolicy, SenderPolicyPreview,
    SenderPolicyReleaseReport, SenderPolicySweepReport, SenderSweepInput, SenderSweepJobReport,
    SenderSweepPreview, SenderSweepRule, ServerConfig, Signature, SmartFolder, SmartFolderCount,
    TaskListPage, TaskReminder, is_quick_step_key_action, normalize_key_combo,
    resolve_my_attendance,
};
use truemail_core::storage::repo::{
    CalendarChange, CalendarChangeKind, CalendarSummary, MailSyncOutcome,
};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

type QuitDraftReceipt = (String, tokio::sync::oneshot::Sender<bool>);

type ManualRefreshQueues = HashMap<(u64, i64), VecDeque<Option<i64>>>;
type AccountJobKey = (u64, i64);
pub type AccountJobs = Arc<tokio::sync::Mutex<HashSet<AccountJobKey>>>;

struct AccountJob {
    active: AccountJobs,
    key: AccountJobKey,
}

impl AccountJob {
    async fn start(active: &AccountJobs, key: AccountJobKey) -> Option<Self> {
        active.lock().await.insert(key).then(|| Self {
            active: active.clone(),
            key,
        })
    }
}

impl Drop for AccountJob {
    fn drop(&mut self) {
        let key = self.key;
        release_job(&self.active, move |active| {
            active.remove(&key);
        });
    }
}

fn release_job<T: Send + 'static>(
    active: &Arc<tokio::sync::Mutex<T>>,
    clear: impl FnOnce(&mut T) + Send + 'static,
) {
    if let Ok(mut data) = active.try_lock() {
        clear(&mut data);
    } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let active = active.clone();
        runtime.spawn(async move {
            let mut data = active.lock().await;
            clear(&mut data);
        });
    }
}

struct ManualRefreshJob {
    pending: Arc<tokio::sync::Mutex<ManualRefreshQueues>>,
    key: AccountJobKey,
    done: bool,
}

impl Drop for ManualRefreshJob {
    fn drop(&mut self) {
        if !self.done {
            let key = self.key;
            release_job(&self.pending, move |pending| {
                pending.remove(&key);
            });
        }
    }
}

#[cfg(test)]
mod account_job_tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_releases_a_job_and_leaves_the_new_generation_registered() {
        let active = AccountJobs::default();
        let old = AccountJob::start(&active, (1, 5)).await.unwrap();
        let current = AccountJob::start(&active, (2, 5)).await.unwrap();
        let running = tokio::spawn(async move {
            let _old = old;
            std::future::pending::<()>().await;
        });
        running.abort();
        assert!(running.await.unwrap_err().is_cancelled());
        let entries = active.lock().await;
        assert!(!entries.contains(&(1, 5)));
        assert!(entries.contains(&(2, 5)));
        drop(entries);
        drop(current);
        assert!(active.lock().await.is_empty());
    }

    #[tokio::test]
    async fn manual_refresh_panic_releases_the_waiting_queue() {
        let key = (3, 5);
        let pending = Arc::new(tokio::sync::Mutex::new(HashMap::from([(
            key,
            VecDeque::from([Some(8)]),
        )])));
        let job = ManualRefreshJob {
            pending: pending.clone(),
            key,
            done: false,
        };
        let task = tokio::spawn(async move {
            let _job = job;
            panic!("искусственный отказ проверки");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert!(pending.lock().await.is_empty());
    }
}

/// Общее состояние приложения — ядро.
pub struct AppState {
    pub log_dir: std::path::PathBuf,
    pub core: tokio::sync::RwLock<Option<Arc<Core>>>,
    pub oauth: tokio::sync::Mutex<HashMap<String, PendingOAuth>>,
    pub syncing: AccountJobs,
    pub manual_mail_refresh: Arc<tokio::sync::Mutex<ManualRefreshQueues>>,
    pub body_prefetch_jobs: AccountJobs,
    // Отдельный флаг занятости для aux-синхронизации (календарь/контакты/задачи),
    // чтобы тяжёлый почтовый sync Gmail не блокировал обновление календаря и наоборот.
    pub syncing_aux: AccountJobs,
    pub watching: AccountJobs,
    pub send_jobs: AccountJobs,
    pub action_jobs: AccountJobs,
    pub generation: Arc<std::sync::atomic::AtomicU64>,
    pub maintenance_generation: std::sync::atomic::AtomicU64,
    pub maintenance_jobs: AccountJobs,
    pub realtime_start_jobs: AccountJobs,
    pub storage_work: Arc<tokio::sync::RwLock<()>>,
    pub outbox_work: Arc<tokio::sync::RwLock<()>>,
    pub api_server: Arc<tokio::sync::Mutex<Option<truemail_core::api::RunningApiServer>>>,
    pub shortcut_actions: Arc<std::sync::RwLock<HashMap<String, String>>>,
    pub shortcut_settings: tokio::sync::Mutex<()>,
    // Выход или перезапуск уже начался.
    pub quitting: Arc<std::sync::atomic::AtomicBool>,
    pub quit_draft_receipt: tokio::sync::Mutex<Option<QuitDraftReceipt>>,
    pub window_behavior: std::sync::Mutex<crate::window_behavior::WindowBehavior>,
    // Гарантирует единственный фоновый цикл напоминаний о встречах.
    pub reminder_jobs: AccountJobs,
    // Куда прижимать окно уведомлений; кэш настройки notify_position,
    // чтобы позиционирование не лезло в БД (оно синхронное).
    pub notify_anchor: Arc<std::sync::Mutex<NotifyAnchor>>,
    // Локальные id писем, о которых уже показано уведомление о новой почте.
    // Три независимых пути (gmail-realtime, exchange-mail-sync, mail-watch)
    // могут увидеть одно и то же новое письмо - множество не даёт показать
    // по нему карточку дважды.
    pub notified_messages: Arc<tokio::sync::Mutex<HashSet<i64>>>,
    // Изменения календаря, о которых уже показано уведомление. Ключ -
    // "event_id:kind" (см. calendar_change_key), а не просто event_id: одно
    // и то же событие может дать несколько разнородных уведомлений подряд
    // (сначала перенесли, потом отменили) - ключ по одному event_id стёр бы
    // второе уведомление как "уже показанное".
    pub notified_calendar_changes: Arc<tokio::sync::Mutex<HashSet<String>>>,
    // Файлы, переданные аргументами при запуске (меню "Отправить" проводника).
    // Интерфейс забирает их, когда загрузится, и открывает композер с вложениями.
    pub pending_attachments: Arc<std::sync::Mutex<Vec<String>>>,
    // Скачанный заранее пакет обновления: ставится по кнопке в строке заголовка.
    pub pending_update: Arc<tokio::sync::Mutex<Option<PendingUpdate>>>,
    // Установка обновления уже идёт: второй запуск установщика не нужен.
    pub installing_update: Arc<std::sync::atomic::AtomicBool>,
    // Пути, которые ядро само отдало интерфейсу: только их read_local_file
    // соглашается прочитать. Иначе команда была бы примитивом чтения любого
    // файла пользователя для произвольного кода в окне.
    pub allowed_attachments: Arc<std::sync::Mutex<HashSet<String>>>,
    pub attachment_work: tokio::sync::Semaphore,
    // Сбор диагностики (diagnostics-bundle.md): одновременно разрешён только
    // один сбор, повторное нажатие видит уже активное состояние (границы
    // задачи, "Скорость и потребление ресурсов").
    pub diagnostics_running: std::sync::atomic::AtomicBool,
    // Адреса почты с активной попыткой подключения (account-connect-progress.md,
    // S-015): вторая попытка того же адреса из любого окна отклоняется, пока
    // первая не завершится. Не переживает перезапуск программы и не пишется в БД.
    // Arc - ConnectAttemptGuard клонирует ссылку на реестр, чтобы снять свою
    // запись из отдельной задачи в Drop (async-освобождение при синхронном drop).
    pub connecting_addresses: Arc<tokio::sync::Mutex<HashSet<String>>>,
    pub oauth_waits: Arc<OAuthWaitRegistry>,
    // Сколько проходов синхронизации почты подряд закончились сбоем у каждого
    // аккаунта (error-kinds-and-messages.md, S-022, S-024). Пока повторы не
    // исчерпаны, временный сбой не всплывает: программа сама переподключается,
    // и человеку показывать нечего. Успешный проход обнуляет счёт.
    pub mail_failures: Arc<tokio::sync::Mutex<HashMap<i64, u32>>>,
    // Принятое письмо будит работников очереди отправки. Без этого письмо,
    // принятое сразу после прохода, ждало бы конца общего сна: окно отмены в
    // пять секунд превращалось бы примерно в десять (undo-send.md, S-024).
    pub send_wakeup: Arc<tokio::sync::Notify>,
}

/// Сколько сбоев подряд по одному аккаунту считаются исчерпанными повторами
/// (error-kinds-and-messages.md, S-022). Число задаётся настройкой
/// LIMIT_SYNC_FAILURES_BEFORE_TOAST: на нестойкой связи три прохода молчания
/// мало, на стойкой - много, и выбирает это пользователь.
pub fn mail_failure_threshold(core: &Core) -> u32 {
    core.db
        .limit(truemail_core::model::LIMIT_SYNC_FAILURES_BEFORE_TOAST)
        .max(1) as u32
}

/// Размер порции серверной догрузки. Число приходит от интерфейса, но своего
/// числа тот не держит: пока перечень пределов не загружен, он присылает
/// пустое значение, и порцию называет настройка ядра.
fn backfill_page(core: &Core, requested: Option<i64>) -> usize {
    requested
        .unwrap_or_else(|| core.db.limit(truemail_core::model::LIMIT_BACKFILL_PAGE))
        .max(1) as usize
}

/// Значение предела для фонового цикла, которому ядро доступно только через
/// состояние приложения. До создания хранилища и на занятом замке остаётся
/// значение первого запуска: цикл проверки обновлений не должен ни ждать базу,
/// ни останавливаться из-за неё.
pub fn limit_or_default(app: &AppHandle, key: &str) -> i64 {
    app.state::<AppState>()
        .core
        .try_read()
        .ok()
        .and_then(|core| core.as_ref().map(|core| core.db.limit(key)))
        .unwrap_or_else(|| truemail_core::model::limit_default(key))
}

/// Реестр счётчиков сбоев почты по аккаунту (см. `AppState::mail_failures`).
/// Функции ниже принимают саму ссылку на реестр, а не всё `AppState` - все
/// пути синхронизации почты работают внутри `tokio::spawn`-задач или
/// отдельных фоновых циклов (`gmail_realtime_loop`), куда `State<'_, AppState>`
/// со своим временем жизни не переносится, и берут с собой только клон этого
/// одного поля - как и с остальными полями AppState в этих же местах.
pub type MailFailures = Arc<tokio::sync::Mutex<HashMap<i64, u32>>>;

/// Отмечает сбой прохода почты и говорит, исчерпаны ли повторы по этому
/// аккаунту.
pub async fn note_mail_failure(
    mail_failures: &MailFailures,
    account_id: i64,
    threshold: u32,
) -> bool {
    let mut failures = mail_failures.lock().await;
    let counter = failures.entry(account_id).or_insert(0);
    *counter = counter.saturating_add(1);
    *counter >= threshold
}

/// Успешный проход: счёт сбоев подряд обнуляется.
pub async fn reset_mail_failures(mail_failures: &MailFailures, account_id: i64) {
    mail_failures.lock().await.remove(&account_id);
}

/// Скачанный пакет обновления: версия, файл в каталоге данных и отпечаток
/// проверенных по подписи байтов.
pub struct PendingUpdate {
    pub version: String,
    pub path: PathBuf,
    pub sha256: String,
}

pub fn default_keybindings() -> Vec<Keybinding> {
    [
        ("toggle_window", "global", "Ctrl+Shift+M"),
        ("compose_global", "global", "Ctrl+Shift+C"),
        ("quick_search", "global", "Ctrl+Shift+F"),
        ("palette", "local", "Ctrl+K"),
        ("compose", "local", "C"),
        ("reply", "local", "R"),
        ("reply_all", "local", "A"),
        ("forward", "local", "F"),
        ("archive", "local", "E"),
        ("snooze", "local", "H"),
        ("next_message", "local", "J"),
        ("prev_message", "local", "K"),
        ("delete", "local", "Del"),
    ]
    .into_iter()
    .map(|(action, scope, combo)| Keybinding {
        action: action.into(),
        scope: scope.into(),
        combo: combo.into(),
    })
    .collect()
}

fn global_shortcut_action(binding: &Keybinding) -> Option<&'static str> {
    if binding.scope != "global" || binding.combo.trim().is_empty() {
        return None;
    }
    match binding.action.as_str() {
        "toggle_window" => Some("toggle"),
        "compose_global" => Some("compose"),
        "quick_search" => Some("search"),
        _ => None,
    }
}

fn collect_global_shortcuts(
    bindings: &[Keybinding],
    mut register: impl FnMut(Shortcut) -> anyhow::Result<()>,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut actions = HashMap::new();
    let mut failures = HashMap::new();
    for (binding, emitted) in bindings
        .iter()
        .filter_map(|binding| Some((binding, global_shortcut_action(binding)?)))
    {
        let registered = Shortcut::from_str(&binding.combo)
            .map_err(anyhow::Error::from)
            .and_then(|shortcut| {
                register(shortcut)?;
                Ok(shortcut)
            });
        match registered {
            Ok(shortcut) => {
                actions.insert(shortcut.to_string(), emitted.to_owned());
            }
            Err(error) => {
                failures.insert(
                    binding.action.clone(),
                    format!("{}: {error}", binding.combo),
                );
            }
        }
    }
    (actions, failures)
}

pub fn register_global_shortcuts(
    app: &AppHandle,
    bindings: &[Keybinding],
) -> anyhow::Result<HashMap<String, String>> {
    let manager = app.global_shortcut();
    manager.unregister_all()?;
    let (actions, failures) = collect_global_shortcuts(bindings, |shortcut| {
        manager.register(shortcut)?;
        Ok(())
    });
    for error in failures.values() {
        tracing::warn!(%error, "не удалось зарегистрировать глобальное сочетание");
    }
    *app.state::<AppState>()
        .shortcut_actions
        .write()
        .map_err(|_| anyhow::anyhow!("блокировка горячих клавиш повреждена"))? = actions;
    Ok(failures)
}

#[cfg(test)]
mod shortcut_tests {
    use super::*;

    #[test]
    fn a_reserved_shortcut_leaves_other_bindings_available() {
        let busy = Shortcut::from_str("Ctrl+Shift+M").unwrap();
        let (actions, failures) = collect_global_shortcuts(&default_keybindings(), |shortcut| {
            anyhow::ensure!(shortcut != busy, "занято другим приложением");
            Ok(())
        });
        assert_eq!(actions.len(), 2);
        assert!(actions.values().any(|action| action == "compose"));
        assert!(actions.values().any(|action| action == "search"));
        assert!(failures["toggle_window"].contains("Ctrl+Shift+M"));
    }
}

#[cfg(test)]
mod external_link_tests {
    use super::parse_external_web_url;

    #[test]
    fn browser_opening_accepts_web_urls_without_credentials() {
        assert!(parse_external_web_url(" HTTPS://example.test/a?x=3#part ").is_some());
        for invalid in [
            "https://",
            "file:///tmp/message",
            "mailto:a@example.test",
            "https://user:pass@example.test",
            "//example.test",
        ] {
            assert!(parse_external_web_url(invalid).is_none(), "{invalid}");
        }
    }
}

/// Угол экрана для окна уведомлений.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NotifyAnchor {
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl NotifyAnchor {
    /// Привычное для платформы место: Windows/Linux - правый нижний угол,
    /// macOS - правый верхний (там уведомления системы живут именно там).
    pub fn platform_default() -> Self {
        if cfg!(target_os = "macos") {
            NotifyAnchor::TopRight
        } else {
            NotifyAnchor::BottomRight
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "top-left" => NotifyAnchor::TopLeft,
            "top-center" => NotifyAnchor::TopCenter,
            "top-right" => NotifyAnchor::TopRight,
            "bottom-left" => NotifyAnchor::BottomLeft,
            "bottom-center" => NotifyAnchor::BottomCenter,
            "bottom-right" => NotifyAnchor::BottomRight,
            _ => NotifyAnchor::platform_default(),
        }
    }

    fn is_top(self) -> bool {
        matches!(
            self,
            NotifyAnchor::TopLeft | NotifyAnchor::TopCenter | NotifyAnchor::TopRight
        )
    }
}

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct PendingOAuth {
    email: String,
    verifier: String,
    client_id: String,
}

#[derive(Serialize)]
pub struct PendingOAuthResponse {
    mode: String,
    state: Option<String>,
    connected: Option<ConnectedAccount>,
    password_config: Option<PasswordConnectionInfo>,
}

impl PendingOAuthResponse {
    fn cancelled() -> Self {
        Self {
            mode: "cancelled".into(),
            state: None,
            connected: None,
            password_config: None,
        }
    }
}

#[derive(Serialize)]
pub struct PasswordConnectionInfo {
    provider: Provider,
    backend_kind: BackendKind,
    username: String,
    imap: Option<ServerConfig>,
    smtp: Option<ServerConfig>,
    jmap_url: Option<String>,
    ews_url: Option<String>,
}

#[derive(Serialize)]
pub struct ConnectedAccount {
    account: Account,
    mail_folders: usize,
    calendars: usize,
    events: usize,
    contacts: usize,
    warnings: Vec<truemail_core::account::SyncWarning>,
}

#[derive(Debug)]
pub struct ApiError {
    pub(crate) message: String,
}

const API_ERROR_META: &str = "\u{1e}truemail-error\u{1f}";

struct ApiErrorParts<'a> {
    message: &'a str,
    kind: &'a str,
    account_id: Option<i64>,
    retry_at: Option<&'a str>,
}

impl ApiError {
    fn from_parts(
        message: impl Into<String>,
        kind: &str,
        account_id: Option<i64>,
        retry_at: Option<String>,
    ) -> Self {
        let message = message.into();
        Self {
            // Метаданные живут только внутри Rust и удаляются сериализатором.
            // Такой конверт сохраняет совместимость старых литералов ApiError.
            message: format!(
                "{API_ERROR_META}{kind}\u{1f}{}\u{1f}{}\u{1f}{message}",
                account_id
                    .map(|value| value.to_string())
                    .unwrap_or_default(),
                retry_at.unwrap_or_default()
            ),
        }
    }

    fn parts(&self) -> ApiErrorParts<'_> {
        let Some(encoded) = self.message.strip_prefix(API_ERROR_META) else {
            return ApiErrorParts {
                message: &self.message,
                kind: "unknown",
                account_id: None,
                retry_at: None,
            };
        };
        let mut fields = encoded.splitn(4, '\u{1f}');
        let kind = fields
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let account_id = fields.next().and_then(|value| value.parse().ok());
        let retry_at = fields.next().filter(|value| !value.is_empty());
        let message = fields.next().unwrap_or_default();
        ApiErrorParts {
            message,
            kind,
            account_id,
            retry_at,
        }
    }

    fn safe_message(&self) -> String {
        truemail_core::error::sanitize_error_message(self.parts().message)
    }

    fn with_account_id(self, account_id: i64) -> Self {
        let parts = self.parts();
        Self::from_parts(
            parts.message,
            parts.kind,
            Some(account_id),
            parts.retry_at.map(str::to_owned),
        )
    }
}

// Централизованный логгинг: каждый ApiError перед возвратом в UI сериализуется
// Tauri именно здесь, поэтому текст очищается до журнала и ответа.
impl Serialize for ApiError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let parts = self.parts();
        let message = truemail_core::error::sanitize_error_message(parts.message);
        if parts.kind == "rate_limited" {
            tracing::info!(error_kind = parts.kind, account_id = ?parts.account_id, error = %message, "команда ограничена лимитом транспорта");
        } else {
            tracing::warn!(error_kind = parts.kind, account_id = ?parts.account_id, error = %message, "команда вернула ошибку в UI");
        }
        let mut state = serializer.serialize_struct(
            "ApiError",
            2 + usize::from(parts.account_id.is_some()) + usize::from(parts.retry_at.is_some()),
        )?;
        state.serialize_field("message", &message)?;
        state.serialize_field("kind", parts.kind)?;
        if let Some(account_id) = parts.account_id {
            state.serialize_field("account_id", &account_id)?;
        }
        if let Some(retry_at) = parts.retry_at {
            state.serialize_field("retry_at", retry_at)?;
        }
        state.end()
    }
}

impl From<truemail_core::Error> for ApiError {
    fn from(e: truemail_core::Error) -> Self {
        let kind = if matches!(e, truemail_core::Error::EditConflict) {
            "auxiliary_edit_conflict"
        } else {
            e.code()
        };
        let retry_at = e.retry_at().map(|value| value.to_rfc3339());
        ApiError::from_parts(e.to_string(), kind, None, retry_at)
    }
}

pub(crate) type CmdResult<T> = Result<T, ApiError>;

pub(crate) fn api_error(message: impl Into<String>) -> ApiError {
    ApiError {
        message: message.into(),
    }
}

fn sync_error_state(
    account_id: i64,
    scope: &str,
    status: &str,
    error: &truemail_core::Error,
) -> serde_json::Value {
    let message = truemail_core::error::sanitize_error_message(&error.to_string());
    serde_json::json!({
        "account_id": account_id,
        "scope": scope,
        "status": status,
        "error": message,
        "error_kind": error.code(),
        "error_message": message,
    })
}

fn account_server_address(account: &Account, scope: &str, backend: Option<&str>) -> Option<String> {
    if backend.is_some_and(|value| value.contains("smtp")) {
        return account
            .smtp
            .as_ref()
            .map(|server| format!("{}:{}", server.host, server.port));
    }
    if matches!(scope, "auxiliary" | "dav") {
        return account
            .caldav_url
            .clone()
            .or_else(|| account.carddav_url.clone())
            .or_else(|| backend.map(str::to_owned));
    }
    match account.backend_kind {
        BackendKind::Imap => account
            .imap
            .as_ref()
            .map(|server| format!("{}:{}", server.host, server.port))
            .or_else(|| match account.provider {
                Provider::Gmail => Some("gmail.googleapis.com".to_owned()),
                Provider::Yandex => Some("imap.yandex.ru".to_owned()),
                _ => backend.map(str::to_owned),
            }),
        BackendKind::Ews => account
            .ews_url
            .clone()
            .or_else(|| backend.map(str::to_owned)),
        BackendKind::Jmap => account
            .jmap_url
            .clone()
            .or_else(|| backend.map(str::to_owned)),
    }
}

fn account_sync_error_state(
    account: &Account,
    scope: &str,
    status: &str,
    error: &truemail_core::Error,
    retries_exhausted: bool,
) -> serde_json::Value {
    let mut value = sync_error_state(account.id, scope, status, error);
    let object = value
        .as_object_mut()
        .expect("состояние синхронизации всегда является объектом");
    object.insert(
        "attempted_at".into(),
        serde_json::Value::String(chrono::Utc::now().to_rfc3339()),
    );
    object.insert("retries_exhausted".into(), retries_exhausted.into());
    if let Some(server) = account_server_address(account, scope, error.backend()) {
        object.insert("server".into(), server.into());
    }
    if let Some(code) = error.response_code() {
        object.insert("response_code".into(), code.into());
    }
    value
}

fn sync_warning_values(
    account: &Account,
    scope: &str,
    warnings: &[truemail_core::account::SyncWarning],
    attempted_at: &str,
) -> Vec<serde_json::Value> {
    warnings
        .iter()
        .map(|warning| {
            let mut value =
                serde_json::to_value(warning).expect("SyncWarning всегда сериализуется в объект");
            let object = value
                .as_object_mut()
                .expect("SyncWarning всегда сериализуется в объект");
            object.insert("attempted_at".into(), attempted_at.into());
            object.insert(
                "sync_scope".into(),
                if scope == "all" { "mail" } else { scope }.into(),
            );
            if let Some(server) = account_server_address(account, scope, warning.backend.as_deref())
            {
                object.insert("server".into(), server.into());
            }
            value
        })
        .collect()
}

const DEFAULT_UPDATE_ENDPOINT: &str =
    "https://github.com/bintocher/truemail/releases/latest/download/latest.json";

fn update_manifest_endpoint() -> CmdResult<url::Url> {
    let value = std::env::var("TRUEMAIL_UPDATE_ENDPOINT")
        .unwrap_or_else(|_| DEFAULT_UPDATE_ENDPOINT.to_owned());
    url::Url::parse(value.trim())
        .map_err(|error| api_error(format!("адрес манифеста обновлений: {error}")))
}

async fn available_update(app: &AppHandle) -> CmdResult<Option<Update>> {
    let endpoint = update_manifest_endpoint()?;
    app.updater_builder()
        .endpoints(vec![endpoint])
        .map_err(|error| api_error(error.to_string()))?
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|error| api_error(error.to_string()))?
        .check()
        .await
        .map_err(|error| api_error(format!("проверка обновления: {error}")))
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    current_version: String,
    available_version: Option<String>,
    notes: Option<String>,
    // true, когда пакет уже скачан и установка пройдёт без ожидания сети.
    downloaded: bool,
}

#[derive(Debug, Clone, Serialize)]
struct UpdateProgress {
    event: &'static str,
    downloaded: u64,
    total: Option<u64>,
}

#[tauri::command]
pub async fn check_for_update(app: AppHandle) -> CmdResult<UpdateInfo> {
    let update = available_update(&app).await?;
    let available_version = update.as_ref().map(|value| value.version.clone());
    let downloaded = match available_version.as_deref() {
        Some(version) => downloaded_update_matches(&app, version).await,
        None => false,
    };
    Ok(UpdateInfo {
        current_version: app.package_info().version.to_string(),
        available_version,
        notes: update.and_then(|value| value.body),
        downloaded,
    })
}

/// Скачан ли уже пакет именно этой версии.
async fn downloaded_update_matches(app: &AppHandle, version: &str) -> bool {
    let state = app.state::<AppState>();
    let pending = state.pending_update.lock().await;
    pending
        .as_ref()
        .is_some_and(|update| update.version == version && update.path.exists())
}

/// Автопроверка обновлений: нашли новую версию - сразу скачиваем пакет и
/// сообщаем интерфейсу. Кнопка "Обновить" в строке заголовка тогда ставит уже
/// готовый файл, без ожидания сети.
pub async fn announce_available_update(app: AppHandle) -> CmdResult<()> {
    let mut info = check_for_update(app.clone()).await?;
    let Some(version) = info.available_version.clone() else {
        return Ok(());
    };
    let _ = app.emit("truemail-update-available", info.clone());
    if info.downloaded {
        return Ok(());
    }
    match prefetch_update(&app, &version).await {
        Ok(()) => {
            info.downloaded = true;
            let _ = app.emit("truemail-update-available", info);
        }
        // Не смогли скачать заранее - не беда: установка по кнопке скачает сама.
        Err(error) => tracing::warn!(
            error = %error.safe_message(),
            version,
            "обновление не удалось скачать заранее"
        ),
    }
    Ok(())
}

/// Скачать пакет обновления в каталог данных. Держать его в памяти нельзя:
/// установщик Windows весит десятки мегабайт, а программа работает сутками.
///
/// Известное ограничение: `Update::download` из плагина накапливает ответ
/// целиком в памяти и только потом сверяет подпись, оборвать загрузку по
/// размеру из нашего кода нельзя. Подменивший манифест обновлений может так
/// исчерпать память - но подменить его способен лишь тот, кто уже владеет
/// каналом обновлений, а подписанный пакет он всё равно не подделает.
async fn prefetch_update(app: &AppHandle, version: &str) -> CmdResult<()> {
    let Some(update) = available_update(app).await? else {
        return Err(api_error("новая версия уже не найдена"));
    };
    if update.version != version {
        return Err(api_error("версия обновления изменилась во время загрузки"));
    }
    // download() сверяет подпись пакета, install() - уже нет. Поэтому
    // запоминаем отпечаток проверенных байтов и сверяем его перед установкой:
    // иначе подменённый на диске файл ушёл бы в установщик как доверенный.
    let bytes = update
        .download(|_, _| {}, || {})
        .await
        .map_err(|error| api_error(format!("загрузка обновления: {error}")))?;
    let digest = sha256_hex(&bytes);
    let dir = updates_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|error| api_error(format!("каталог обновлений: {error}")))?;
    let path = dir.join(format!("truemail-{version}.update"));
    // Пишем во временный файл и переименовываем: оборванная запись иначе
    // оставила бы обрезанный пакет под правильным именем.
    let partial = dir.join(format!("truemail-{version}.update.part"));
    tokio::fs::write(&partial, &bytes)
        .await
        .map_err(|error| api_error(format!("запись обновления: {error}")))?;
    tokio::fs::rename(&partial, &path)
        .await
        .map_err(|error| api_error(format!("запись обновления: {error}")))?;
    let state = app.state::<AppState>();
    // Пакеты прошлых проверок больше не нужны - место на диске не копим.
    remove_stale_update_files(&dir, Some(&path));
    let mut pending = state.pending_update.lock().await;
    *pending = Some(PendingUpdate {
        version: version.to_owned(),
        path,
        sha256: digest,
    });
    tracing::info!(version, "обновление скачано и ждёт установки");
    Ok(())
}

/// Отпечаток пакета обновления в hex - им сверяем файл перед установкой.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Каталог, куда складываются скачанные заранее пакеты обновления. Всегда
/// стандартный, а не выбранный пользователем каталог данных: это служебные
/// файлы, и следующая версия должна находить их на том же месте.
pub fn updates_dir() -> PathBuf {
    crate::default_data_dir().join("updates")
}

/// Снести из каталога всё, кроме указанного файла. Пакеты весят десятки
/// мегабайт, и без уборки они копились бы с каждой новой версией.
fn remove_stale_update_files(dir: &std::path::Path, keep: Option<&std::path::Path>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || keep.is_some_and(|keep| keep == path) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::info!(file = %path.display(), "удалён старый пакет обновления"),
            Err(error) => {
                tracing::warn!(error = %error, file = %path.display(), "пакет обновления не удалён")
            }
        }
    }
}

/// Файл-признак "показать окно после обновления".
fn show_window_marker() -> PathBuf {
    crate::default_data_dir().join("show-window-after-update")
}

/// Оставить признак для следующего запуска. Внутри лежит версия, ради которой
/// обновляемся: если установка сорвалась и версия осталась прежней, признак
/// сработать не должен.
fn mark_show_window_after_update(version: &str) {
    let marker = show_window_marker();
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Не смогли записать - обновление всё равно нужнее: окно тогда придётся
    // достать из трея, о чём и говорит запись в журнале.
    if let Err(error) = std::fs::write(&marker, version) {
        tracing::warn!(error = %error, "признак показа окна после обновления не записан");
    }
}

/// Показать окно после обновления, даже если программа перезапустилась с
/// --hidden от автозапуска. Признак оставляет install_update; забираем его при
/// старте, чтобы следующий обычный запуск снова уважал --hidden. Признак от
/// сорвавшегося обновления (процесс убили посреди установки) отбрасываем:
/// в нём записана версия, которой программа так и не стала.
pub fn take_show_window_after_update(app: &AppHandle) -> bool {
    let marker = show_window_marker();
    let Ok(version) = std::fs::read_to_string(&marker) else {
        return false;
    };
    let _ = std::fs::remove_file(&marker);
    let installed = app.package_info().version.to_string();
    if version.trim() == installed {
        return true;
    }
    tracing::info!(
        marker_version = version.trim(),
        installed,
        "признак показа окна остался от несостоявшегося обновления"
    );
    false
}

/// Вычистить каталог обновлений при запуске: пакет, из которого программа
/// только что обновилась, уже не нужен, а недокачанные и оставшиеся от прошлых
/// версий - тем более. Пакет, скачанный до перезапуска, тоже удаляем: его
/// отпечаток жил в памяти, а без проверки подписи ставить файл с диска нельзя.
/// Ближайшая автопроверка скачает нужное заново.
pub fn cleanup_update_files() {
    remove_stale_update_files(&updates_dir(), None);
}

#[tauri::command]
pub async fn install_update(app: AppHandle) -> CmdResult<()> {
    // Установку запускают и кнопка в заголовке, и уведомление: два NSIS
    // одновременно ставили бы программу поверх самих себя.
    let state = app.state::<AppState>();
    if state
        .installing_update
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return Err(api_error("обновление уже устанавливается"));
    }
    let result = run_update_installation(&app).await;
    if result.is_err() {
        let _ = std::fs::remove_file(show_window_marker());
    }
    if result.is_err() {
        state
            .installing_update
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    result
}

async fn run_update_installation(app: &AppHandle) -> CmdResult<()> {
    let app = app.clone();
    let Some(update) = available_update(&app).await? else {
        return Err(api_error("новая версия уже не найдена"));
    };
    // Скачанный заранее пакет ставим сразу; иначе качаем с показом прогресса.
    let prefetched = {
        let state = app.state::<AppState>();
        let pending = state.pending_update.lock().await;
        pending
            .as_ref()
            .filter(|value| value.version == update.version)
            .map(|value| (value.path.clone(), value.sha256.clone()))
    };
    let bytes = match prefetched {
        Some((path, expected)) => match tokio::fs::read(&path).await {
            // Отпечаток сверяем обязательно: подпись проверялась при загрузке,
            // а лежащий на диске файл с тех пор могли подменить.
            Ok(bytes) if sha256_hex(&bytes) == expected => Some(bytes),
            Ok(_) => {
                tracing::warn!(file = %path.display(), "пакет обновления не совпал с отпечатком, качаем заново");
                let _ = tokio::fs::remove_file(&path).await;
                None
            }
            Err(error) => {
                tracing::warn!(error = %error, "скачанный пакет не прочитан, качаем заново");
                None
            }
        },
        None => None,
    };
    let bytes = match bytes {
        Some(bytes) => bytes,
        None => {
            let progress_app = app.clone();
            let mut downloaded = 0_u64;
            update
                .download(
                    move |chunk, total| {
                        downloaded = downloaded.saturating_add(chunk as u64);
                        let _ = progress_app.emit(
                            "truemail-update-progress",
                            UpdateProgress {
                                event: "progress",
                                downloaded,
                                total,
                            },
                        );
                    },
                    || {},
                )
                .await
                .map_err(|error| api_error(format!("загрузка обновления: {error}")))?
        }
    };
    let state: State<'_, AppState> = app.state();
    if state
        .quitting
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return Err(api_error("Программа уже завершает работу"));
    }
    let prepared = async {
        let shutdown = prepare_shutdown(&app).await?;
        mark_show_window_after_update(&update.version);
        let _ = app.emit(
            "truemail-update-progress",
            UpdateProgress {
                event: "finished",
                downloaded: 0,
                total: None,
            },
        );
        update
            .install(bytes)
            .map_err(|error| api_error(format!("установка обновления: {error}")))?;
        Ok::<_, ApiError>(shutdown)
    }
    .await;
    match prepared {
        Ok(_shutdown) => app.restart(),
        Err(error) => {
            resume_after_delayed_shutdown(&app);
            Err(error)
        }
    }
}

#[derive(Serialize)]
pub struct BootstrapStatus {
    ready: bool,
    data_dir: String,
}

#[derive(Serialize)]
pub struct CalendarData {
    calendars: Vec<CalendarSummary>,
    events: Vec<Event>,
}

#[derive(Serialize)]
pub struct StorageStatus {
    data_dir: String,
    total_bytes: u64,
    database_bytes: u64,
    blob_bytes: u64,
}

#[derive(Debug, Deserialize)]
pub struct SendAttachmentRequest {
    filename: String,
    mime_type: String,
    data: Option<Vec<u8>>,
    base64: Option<String>,
    draft_file_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SendMessageRequest {
    account_id: i64,
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    subject: String,
    signature_kind: Option<truemail_core::model::ComposerSignatureKind>,
    body_text: String,
    body_html: Option<String>,
    attachments: Vec<SendAttachmentRequest>,
}

pub(crate) async fn core(state: &AppState) -> CmdResult<Arc<Core>> {
    state.core.read().await.clone().ok_or_else(|| ApiError {
        message: "Хранилище ещё не создано. Завершите первоначальную настройку.".into(),
    })
}

/// Показать собственное уведомление (кросс-платформенное окно в стиле софта).
/// Данные уходят в webview-окно "notify", которое рисует карточку с кнопками.
fn push_notification(app: &AppHandle, payload: serde_json::Value, source: &'static str) {
    position_notify_window(app);
    // Источник и содержимое карточки логируем до отправки: уведомление могут
    // независимо породить несколько путей (watch/IDLE, периодический sync,
    // gmail-поллинг), и без source в логе невозможно понять, кто из них
    // показал карточку и почему их оказалось две на одно письмо.
    let kind = payload
        .get("kind")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown")
        .to_owned();
    let message_id = payload.get("message_id").and_then(|value| value.as_i64());
    let count = payload.get("count").and_then(|value| value.as_u64());
    let emitted = app.emit_to("notify", "notify-push", payload).is_ok();
    let mut shown = false;
    if let Some(window) = app.get_webview_window("notify") {
        // Пока окно показано, курсор ему нужен - иначе кнопки карточки не нажать.
        let _ = window.set_ignore_cursor_events(false);
        shown = window.show().is_ok();
    }
    tracing::info!(
        source,
        kind,
        message_id,
        count,
        emitted,
        shown,
        "уведомление показано пользователю"
    );
}

/// Прижать окно уведомлений к выбранному пользователем углу основного монитора.
pub fn position_notify_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window("notify") else {
        return;
    };
    // primary_monitor может не отдать монитор (RDP, смена конфигурации) -
    // тогда окно осталось бы в дефолтной позиции поверх главного.
    let monitor = window
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| window.current_monitor().ok().flatten())
        .or_else(|| {
            window
                .available_monitors()
                .ok()
                .and_then(|list| list.into_iter().next())
        });
    let Some(monitor) = monitor else {
        return;
    };
    let anchor = app
        .state::<AppState>()
        .notify_anchor
        .lock()
        .map(|value| *value)
        .unwrap_or_else(|_| NotifyAnchor::platform_default());
    let screen = monitor.size();
    let origin = monitor.position();
    let Ok(size) = window.outer_size() else {
        return;
    };
    let margin = 16i32;
    // Запас под панель задач/док, чтобы карточка не пряталась под ней.
    let reserved = 48i32;
    let free_w = (screen.width as i32 - size.width as i32).max(0);
    let free_h = (screen.height as i32 - size.height as i32).max(0);
    let x = match anchor {
        NotifyAnchor::TopLeft | NotifyAnchor::BottomLeft => margin.min(free_w),
        NotifyAnchor::TopCenter | NotifyAnchor::BottomCenter => free_w / 2,
        NotifyAnchor::TopRight | NotifyAnchor::BottomRight => (free_w - margin).max(0),
    };
    let y = if anchor.is_top() {
        margin.min(free_h)
    } else {
        (free_h - margin - reserved).max(0)
    };
    let _ = window.set_position(tauri::PhysicalPosition::new(origin.x + x, origin.y + y));
}

/// Подогнать высоту окна уведомлений под стек карточек: лишняя прозрачная
/// площадь всё равно ловит курсор и съедает клики по окнам под ней.
#[tauri::command]
pub fn notify_resize(app: AppHandle, height: f64) -> CmdResult<()> {
    if let Some(window) = app.get_webview_window("notify") {
        let height = height.clamp(1.0, 640.0);
        let _ = window.set_size(tauri::LogicalSize::new(380.0, height));
        position_notify_window(&app);
    }
    Ok(())
}

/// Сменить угол показа уведомлений: сохраняем в БД и в кэш состояния.
#[tauri::command]
pub async fn set_notify_position(
    app: AppHandle,
    state: State<'_, AppState>,
    value: String,
) -> CmdResult<()> {
    if let Ok(mut anchor) = state.notify_anchor.lock() {
        *anchor = NotifyAnchor::parse(&value);
    }
    core(&state)
        .await?
        .db
        .set_setting("notify_position", &value)
        .await?;
    position_notify_window(&app);
    Ok(())
}

/// Оставляет из `ids` только те, о которых ещё не уведомляли, и запоминает их
/// как уведомлённые. Чистая функция над `HashSet` - синхронный дедуп-хелпер,
/// вызывающая сторона сама держит блокировку `Mutex`.
///
/// Три независимых пути (gmail-realtime, exchange-mail-sync, mail-watch) могут
/// увидеть одно и то же новое письмо в одном и том же проходе - без дедупа
/// пользователь получил бы две карточки на одно письмо.
fn dedupe_notified(notified: &mut HashSet<i64>, ids: &[i64]) -> Vec<i64> {
    dedupe_notified_keys(notified, ids)
}

/// Обобщённая версия dedupe_notified: ключ дедупа не обязан быть i64.
/// Для изменений календаря ключ составной ("event_id:kind" строкой, см.
/// calendar_change_key) - HashSet<i64> тут не подходит, а переписывать
/// dedupe_notified под другой тип нельзя, не сломав её текущих вызывающих
/// и тесты.
fn dedupe_notified_keys<T: Eq + std::hash::Hash + Clone>(
    notified: &mut HashSet<T>,
    ids: &[T],
) -> Vec<T> {
    let fresh: Vec<T> = ids
        .iter()
        .filter(|id| !notified.contains(id))
        .cloned()
        .collect();
    notified.extend(fresh.iter().cloned());
    // Не даём множеству бесконечно расти в течение сессии (тот же приём, что
    // и для напоминаний о встречах в reminders_loop).
    if notified.len() > 1000 {
        notified.clear();
    }
    fresh
}

/// Уведомление о новых письмах: отправитель, тема и превью самого свежего
/// из реально новых писем Входящих. `new_message_ids` отсортированы по дате
/// по возрастанию (см. `InboxSyncResult::new_message_ids`) - последний элемент
/// самый свежий. Пустой список - уведомление не показывается вовсе: это либо
/// первый проход без базовой линии, либо новых писем действительно нет.
async fn notify_new_mail(
    app: &AppHandle,
    core: &Arc<Core>,
    account: &truemail_core::model::Account,
    new_message_ids: &[i64],
    source: &'static str,
    notified: &Arc<tokio::sync::Mutex<HashSet<i64>>>,
) {
    if new_message_ids.is_empty() {
        return;
    }
    let fresh = {
        let mut guard = notified.lock().await;
        dedupe_notified(&mut guard, new_message_ids)
    };
    if fresh.is_empty() {
        tracing::debug!(
            source,
            account = %truemail_core::logging::mask_email(&account.email),
            candidates = new_message_ids.len(),
            "уведомление подавлено: письма уже показаны другим путём"
        );
        return;
    }
    // S-010: между сбором списка и показом письмо могло быть уведено стадией
    // или действием пользователя. Проверяется каждое письмо списка: проверка
    // одного лишь последнего прятала бы уведомление о настоящей новой почте,
    // когда уведено именно оно.
    let mut notifiable = Vec::with_capacity(fresh.len());
    for candidate in &fresh {
        if core
            .db
            .message_is_notifiable(*candidate)
            .await
            .unwrap_or(true)
        {
            notifiable.push(*candidate);
        }
    }
    let Some(&message_id) = notifiable.last() else {
        tracing::debug!(
            source,
            account = %truemail_core::logging::mask_email(&account.email),
            candidates = new_message_ids.len(),
            "уведомление подавлено: все письма уведены стадиями обработки"
        );
        return;
    };
    let count = notifiable.len();
    let meta = core
        .db
        .message_notification_preview(message_id)
        .await
        .ok()
        .flatten();
    tracing::info!(
        source,
        account = %truemail_core::logging::mask_email(&account.email),
        candidates = new_message_ids.len(),
        after_dedup = count,
        message_id,
        "готовим уведомление о новых письмах"
    );
    let payload = match meta {
        Some((id, from, subject, preview)) => serde_json::json!({
            "kind": "mail",
            "title": if from.trim().is_empty() { account.email.clone() } else { from },
            "subject": if subject.trim().is_empty() { "(без темы)".to_owned() } else { subject },
            "preview": preview.trim(),
            "count": count,
            "account_id": account.id,
            "message_id": id,
        }),
        None => serde_json::json!({
            "kind": "mail",
            "title": account.email.clone(),
            "subject": match count { 1 => "1 новое письмо".to_owned(), n => format!("{n} новых писем") },
            "preview": "",
            "count": count,
            "account_id": account.id,
            "message_id": message_id,
        }),
    };
    push_notification(app, payload, source);
}

/// Первый проход синхронизации создаёт локальную базовую линию и не должен
/// вываливать пользователю историю ящика: до появления baseline id новых
/// писем в уведомление не передаются вовсе. Общий принцип для Exchange и
/// IMAP/Gmail-путей (раньше применялся только к Exchange).
fn notification_ids(result: &InboxSyncResult) -> &[i64] {
    if result.had_baseline {
        &result.new_message_ids
    } else {
        &[]
    }
}

/// Порог, начиная с которого пачка изменений календаря за один проход
/// синхронизации схлопывается в одну сводную карточку "Изменения в
/// календаре: N" вместо потока карточек по каждому изменению - иначе
/// синхронизация после долгого простоя (отпуск, переустановка) завалила бы
/// пользователя лавиной уведомлений разом.
const CALENDAR_CHANGE_BUNDLE_THRESHOLD: usize = 3;

/// Изменение показывается, только если сама встреча ещё не наступила:
/// уведомление о переносе или отмене встречи, которая была вчера,
/// пользователю уже не нужно. Сравниваем с текущим моментом без запаса -
/// как только встреча началась, дальнейшие уведомления о ней бессмысленны.
fn is_future_calendar_change(change: &CalendarChange, now: chrono::DateTime<chrono::Utc>) -> bool {
    match change.start.as_deref().and_then(parse_event_start) {
        Some(start) => start >= now,
        // Время начала не распозналось - лучше показать карточку, чем молча
        // проглотить реальное изменение из-за особенностей формата даты.
        None => true,
    }
}

/// Ключ дедупа одного изменения: событие + вид изменения. Простого event_id
/// недостаточно - перенос и последующая отмена одной и той же встречи это
/// два разных уведомления, оба должны быть показаны.
fn calendar_change_key(change: &CalendarChange) -> String {
    format!("{}:{:?}", change.event_id, change.kind)
}

/// Короткое человекочитаемое "было/стало"-время: дата и время в локальном
/// поясе пользователя, без секунд и без суффикса таймзоны - секунды и
/// смещение только загромождают карточку, а календарь в UI тоже показывает
/// локальное время.
fn format_event_local(value: chrono::DateTime<chrono::Utc>) -> String {
    value
        .with_timezone(&chrono::Local)
        .format("%d.%m.%Y %H:%M")
        .to_string()
}

fn calendar_change_tag(kind: CalendarChangeKind) -> &'static str {
    match kind {
        CalendarChangeKind::Created => "created",
        CalendarChangeKind::Rescheduled => "rescheduled",
        CalendarChangeKind::Cancelled => "cancelled",
        CalendarChangeKind::Renamed => "renamed",
        CalendarChangeKind::LocationChanged => "location",
        CalendarChangeKind::AttendeesChanged => "attendees",
    }
}

/// Полезная нагрузка карточки одного изменения встречи. Статичные части
/// текста (заголовки, слова "было"/"стало") берутся из общего каталога
/// локализации (truemail_core::i18n - тот же источник, что и у остального
/// UI). Плейсхолдеров в каталоге нет ни у одного ключа проекта, поэтому
/// переменные значения (даты, место) просто подставляются рядом в Rust.
/// Вторая строка карточки: организатор и число участников. Обе части
/// необязательны - у встречи без организатора (создана самим пользователем в
/// локальном календаре) остаётся только счётчик, а у встречи без участников
/// строки не будет вовсе, вместо пустой "Участников: 0".
fn calendar_change_details(change: &CalendarChange, catalog: &truemail_core::i18n::I18n) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(organizer) = change
        .organizer
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("{} {organizer}", catalog.t("notifyEventOrganizer")));
    }
    if change.attendee_count > 0 {
        parts.push(format!(
            "{} {}",
            catalog.t("notifyEventAttendeeCount"),
            change.attendee_count
        ));
    }
    parts.join(", ")
}

fn calendar_change_payload(
    account_id: i64,
    change: &CalendarChange,
    catalog: &truemail_core::i18n::I18n,
) -> serde_json::Value {
    let title = match change.kind {
        CalendarChangeKind::Created => catalog.t("notifyEventCreatedTitle"),
        CalendarChangeKind::Rescheduled => catalog.t("notifyEventRescheduledTitle"),
        CalendarChangeKind::Cancelled => catalog.t("notifyEventCancelledTitle"),
        CalendarChangeKind::Renamed => catalog.t("notifyEventRenamedTitle"),
        CalendarChangeKind::LocationChanged => catalog.t("notifyEventLocationTitle"),
        CalendarChangeKind::AttendeesChanged => catalog.t("notifyEventAttendeesTitle"),
    };
    let preview = match change.kind {
        CalendarChangeKind::Rescheduled => {
            let was_label = catalog.t("notifyEventWas");
            let became_label = catalog.t("notifyEventBecame");
            let was_time = change
                .previous_start
                .as_deref()
                .and_then(parse_event_start)
                .map(format_event_local)
                .unwrap_or_default();
            let became_time = change
                .start
                .as_deref()
                .and_then(parse_event_start)
                .map(format_event_local)
                .unwrap_or_default();
            format!("{was_label} {was_time}, {became_label} {became_time}")
        }
        CalendarChangeKind::LocationChanged => match change
            .location
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(location) => format!("{} {location}", catalog.t("notifyEventNewLocation")),
            None => catalog.t("notifyEventLocationRemoved"),
        },
        CalendarChangeKind::Cancelled => {
            let scheduled_label = catalog.t("notifyEventWasScheduledFor");
            let when = change
                .start
                .as_deref()
                .and_then(parse_event_start)
                .map(format_event_local)
                .unwrap_or_default();
            format!("{scheduled_label} {when}")
        }
        CalendarChangeKind::AttendeesChanged => catalog.t("notifyEventAttendeesPreview"),
        CalendarChangeKind::Renamed => {
            let was_label = catalog.t("notifyEventWasNamed");
            let previous = change.previous_summary.clone().unwrap_or_default();
            format!("{was_label} {previous}")
        }
        // У новой встречи менять нечего - вместо "было/стало" показываем то,
        // ради чего карточку вообще открывают: когда она и где.
        CalendarChangeKind::Created => {
            let when = change
                .start
                .as_deref()
                .and_then(parse_event_start)
                .map(format_event_local)
                .unwrap_or_default();
            match change
                .location
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(location) if !when.is_empty() => format!("{when}, {location}"),
                Some(location) => location.to_owned(),
                None => when,
            }
        }
    };
    serde_json::json!({
        "kind": "event-change",
        "change": calendar_change_tag(change.kind),
        "brand": catalog.t("notifyEventChangeBrand"),
        "title": title,
        "subject": change.summary,
        "preview": preview,
        "details": calendar_change_details(change, catalog),
        "count": 1,
        "event_id": change.event_id,
        "account_id": account_id,
        "start": change.start,
    })
}

/// Полезная нагрузка сводной карточки - когда изменений в одном проходе
/// больше CALENDAR_CHANGE_BUNDLE_THRESHOLD.
fn calendar_change_bundle_payload(
    account_id: i64,
    count: usize,
    catalog: &truemail_core::i18n::I18n,
) -> serde_json::Value {
    let bundle_title = catalog.t("notifyEventBundleTitle");
    serde_json::json!({
        "kind": "event-change",
        "change": "bundle",
        "brand": catalog.t("notifyEventChangeBrand"),
        "title": format!("{bundle_title}: {count}"),
        "subject": bundle_title,
        "preview": "",
        "count": count,
        "event_id": serde_json::Value::Null,
        "account_id": account_id,
        "start": serde_json::Value::Null,
    })
}

/// Решить, какие карточки показать для набора уже отфильтрованных и
/// отдедуплированных изменений: по одной на изменение, либо одна сводная,
/// если изменений больше CALENDAR_CHANGE_BUNDLE_THRESHOLD. Вынесено отдельно
/// от notify_calendar_changes, чтобы протестировать порог схлопывания без
/// Tauri AppHandle и БД.
fn calendar_change_cards(
    account_id: i64,
    changes: &[&CalendarChange],
    catalog: &truemail_core::i18n::I18n,
) -> Vec<serde_json::Value> {
    if changes.len() > CALENDAR_CHANGE_BUNDLE_THRESHOLD {
        vec![calendar_change_bundle_payload(
            account_id,
            changes.len(),
            catalog,
        )]
    } else {
        changes
            .iter()
            .map(|change| calendar_change_payload(account_id, change, catalog))
            .collect()
    }
}

/// Показать уведомления об изменениях календаря: по карточке на изменение,
/// либо одну сводную при лавине (порог - CALENDAR_CHANGE_BUNDLE_THRESHOLD).
/// Дедуп по (event_id, kind) - одно и то же изменение может прийти повторно
/// из другого пути синхронизации того же аккаунта (общий mail-sync и
/// периодический aux-sync).
async fn notify_calendar_changes(
    app: &AppHandle,
    core: &Arc<Core>,
    account: &truemail_core::model::Account,
    changes: &[CalendarChange],
    source: &'static str,
    notified: &Arc<tokio::sync::Mutex<HashSet<String>>>,
) {
    if changes.is_empty() {
        return;
    }
    let now = chrono::Utc::now();
    let future: Vec<&CalendarChange> = changes
        .iter()
        .filter(|change| is_future_calendar_change(change, now))
        .collect();
    let keys: Vec<String> = future
        .iter()
        .map(|change| calendar_change_key(change))
        .collect();
    let fresh_keys: HashSet<String> = {
        let mut guard = notified.lock().await;
        dedupe_notified_keys(&mut guard, &keys)
            .into_iter()
            .collect()
    };
    let fresh: Vec<&CalendarChange> = future
        .into_iter()
        .zip(keys.iter())
        .filter(|(_, key)| fresh_keys.contains(*key))
        .map(|(change, _)| change)
        .collect();
    if fresh.is_empty() {
        tracing::debug!(
            source,
            account = %truemail_core::logging::mask_email(&account.email),
            candidates = changes.len(),
            "уведомление об изменениях календаря подавлено: события прошли или уже показаны"
        );
        return;
    }
    let locale = core
        .db
        .setting("locale")
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let catalog = truemail_core::i18n::I18n::new(&locale);
    let count = fresh.len();
    let bundled = count > CALENDAR_CHANGE_BUNDLE_THRESHOLD;
    // Кнопки "Пойду/Не пойду/Возможно" в самой карточке - только когда ответ
    // на приглашение реально нужен (см. resolve_my_attendance) и карточки не
    // схлопнуты в сводную: у сводной карточки нет одного event_id, на который
    // отвечать. Отменённую встречу тоже не предлагаем принять/отклонить.
    let mut needs_response_by_event: HashMap<i64, bool> = HashMap::new();
    if !bundled {
        for change in &fresh {
            if change.kind == CalendarChangeKind::Cancelled {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(entry) =
                needs_response_by_event.entry(change.event_id)
            {
                let needs = core
                    .db
                    .event_needs_response(change.event_id, &account.email)
                    .await
                    .unwrap_or(false);
                entry.insert(needs);
            }
        }
    }
    let rsvp_labels = serde_json::json!({
        "accepted": catalog.t("notifyEventRsvpAccept"),
        "declined": catalog.t("notifyEventRsvpDecline"),
        "tentative": catalog.t("notifyEventRsvpTentative"),
    });
    for mut payload in calendar_change_cards(account.id, &fresh, &catalog) {
        let needs_response = payload["event_id"]
            .as_i64()
            .is_some_and(|id| needs_response_by_event.get(&id).copied().unwrap_or(false));
        payload["needs_response"] = serde_json::json!(needs_response);
        if needs_response {
            payload["rsvp_labels"] = rsvp_labels.clone();
        }
        push_notification(app, payload, source);
    }
    tracing::info!(
        source,
        account = %truemail_core::logging::mask_email(&account.email),
        candidates = changes.len(),
        shown = count,
        bundled,
        "показаны уведомления об изменениях календаря"
    );
}

/// Почти реалтайм-поллинг новых писем Gmail: лёгкая проверка ID Входящих,
/// уведомление и дозагрузка при появлении новых. Gmail API push требует
/// внешней Cloud Pub/Sub-инфраструктуры, которой у desktop-only клиента нет.
fn observe_gmail_message_ids(
    observed: &mut HashMap<i64, HashSet<String>>,
    account_id: i64,
    ids: Vec<String>,
) -> Option<Vec<String>> {
    use std::collections::hash_map::Entry;
    match observed.entry(account_id) {
        Entry::Vacant(entry) => {
            entry.insert(ids.into_iter().collect());
            None
        }
        Entry::Occupied(mut entry) => {
            let seen = entry.get_mut();
            let fresh = ids
                .iter()
                .filter(|id| !seen.contains(*id))
                .cloned()
                .collect();
            seen.extend(ids);
            Some(fresh)
        }
    }
}

async fn gmail_realtime_loop(core: Arc<Core>, app: AppHandle, account_id: i64, generation: u64) {
    let state: State<'_, AppState> = app.state();
    let mut observed: HashMap<i64, HashSet<String>> = HashMap::new();
    let mut pending: HashMap<i64, HashSet<String>> = HashMap::new();
    loop {
        if state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
            return;
        }
        let accounts = match core.db.list_accounts().await {
            Ok(accounts) => accounts,
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                continue;
            }
        };
        for account in accounts
            .into_iter()
            .filter(|account| account.id == account_id)
        {
            if account.provider != Provider::Gmail || !account.enabled {
                continue;
            }
            let _storage = state.storage_work.read().await;
            if state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
                return;
            }
            let latest_ids = match core.accounts.gmail_latest_message_ids(&account).await {
                Ok(ids) => ids,
                Err(_) => continue,
            };
            // Первый снимок — только исходная точка. Наличие письма в Gmail, но
            // отсутствие его в ещё заполняющейся локальной БД не делает письмо новым.
            let Some(fresh) = observe_gmail_message_ids(&mut observed, account.id, latest_ids)
            else {
                tracing::debug!(account = %truemail_core::logging::mask_email(&account.email), "Gmail realtime: исходный снимок сохранён");
                continue;
            };
            if !fresh.is_empty() {
                pending.entry(account.id).or_default().extend(fresh);
            }
            let pending_count = pending.get(&account.id).map(HashSet::len).unwrap_or(0);
            if pending_count == 0 {
                continue;
            }
            // Если стартовая или ручная синхронизация ещё идёт, сохраняем новые
            // ID в pending и ждём. Показывать последнее старое письмо из БД нельзя.
            let Some(job) = AccountJob::start(&state.syncing, (generation, account.id)).await
            else {
                continue;
            };
            let synced = core.accounts.sync_mail_inbox(&account).await;
            if matches!(synced, Err(truemail_core::Error::AccountWorkBusy)) {
                continue;
            }
            let mail_finished_at = chrono::Utc::now().timestamp_millis();
            // F4: постоянное состояние синхронизации почты аккаунта пишем и
            // публикуем по фактическому исходу этого прохода - как и общий
            // цикл sync_accounts, и наблюдатель за почтой у остальных
            // провайдеров (mail-sync-visible-state.md, S-002, S-003). Без
            // этого старая ошибка (или, наоборот, старый успех) оставались бы
            // в базе после прохода Gmail realtime, который их не обновлял.
            if let Err(error) = core
                .db
                .record_mail_sync_outcome(account.id, &MailSyncOutcome::from_result(&synced))
                .await
            {
                tracing::warn!(account = %truemail_core::logging::mask_email(&account.email), %error, "не удалось сохранить состояние синхронизации почты");
            }
            match synced {
                Ok(result) => {
                    pending.remove(&account.id);
                    // Почта прошла успешно - счёт сбоев подряд обнуляется (G1).
                    reset_mail_failures(&state.mail_failures, account.id).await;
                    let _ = app.emit(
                        "truemail-sync-state",
                        serde_json::json!({"account_id": account.id, "scope": "mail", "status": "ready", "mail_finished_at": mail_finished_at}),
                    );
                    drop(job);
                    emit_account_data(&app, account.id, "mail");
                    notify_new_mail(
                        &app,
                        &core,
                        &account,
                        notification_ids(&result),
                        "gmail-realtime",
                        &state.notified_messages,
                    )
                    .await;
                }
                Err(error) => {
                    // Настоящий сбой почты - признак исчерпания повторов из
                    // счётчика, а не литералом (G1).
                    let retries_exhausted = note_mail_failure(
                        &state.mail_failures,
                        account.id,
                        mail_failure_threshold(&core),
                    )
                    .await;
                    let mut outcome = account_sync_error_state(
                        &account,
                        "mail",
                        "error",
                        &error,
                        retries_exhausted,
                    );
                    outcome["mail_finished_at"] = mail_finished_at.into();
                    let _ = app.emit("truemail-sync-state", outcome);
                    tracing::warn!(account = %truemail_core::logging::mask_email(&account.email), %error, "Gmail realtime: не удалось загрузить новые письма");
                }
            }
        }
        // Срок читается на каждом обороте: выбранное пользователем значение
        // действует со следующего прохода, без перезапуска программы.
        tokio::time::sleep(std::time::Duration::from_secs(
            core.db
                .limit(truemail_core::model::LIMIT_GMAIL_POLL_SECONDS)
                .max(1) as u64,
        ))
        .await;
    }
}

/// Найти начало ближайшего http/https URL в тексте.
fn find_url_start(text: &str) -> Option<usize> {
    match (text.find("http://"), text.find("https://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Извлечь все ссылки (уникальные) из места и описания встречи - для
/// кликабельных кнопок "Присоединиться" в уведомлении.
fn extract_meeting_urls(location: &str, description: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for text in [location, description] {
        let mut search = text;
        while let Some(pos) = find_url_start(search) {
            let tail = &search[pos..];
            let end = tail
                .char_indices()
                .find(|(_, c)| {
                    c.is_whitespace() || matches!(c, '<' | '>' | '"' | ')' | ']' | '}' | ',')
                })
                .map(|(index, _)| index)
                .unwrap_or(tail.len());
            let url = tail[..end].trim_end_matches(['.', ';', ':']).to_owned();
            if url.len() > 8 && !urls.contains(&url) {
                urls.push(url);
            }
            search = &tail[end..];
        }
    }
    urls
}

/// Открыть ссылку в браузере по умолчанию: из уведомления, письма, отписки.
///
/// Webview сам ссылку не откроет: target="_blank" в нём означает попап, а Tauri
/// его блокирует, и клик молча ничего не делает. Наружу - только через опенер.
#[tauri::command]
pub fn open_external_url(app: AppHandle, url: String) -> CmdResult<()> {
    let url = parse_external_web_url(&url).ok_or_else(|| ApiError {
        message: "ссылку такого вида открывать нельзя".into(),
    })?;
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(url.as_str(), None::<&str>)
        .map_err(|error| ApiError {
            message: format!("не удалось открыть ссылку: {error}"),
        })
}

fn parse_external_web_url(value: &str) -> Option<url::Url> {
    let value = value.trim();
    if value.chars().any(|ch| ch.is_control() || ch == '\\') {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

/// Разобрать время начала события (ISO 8601, с таймзоной или без).
fn parse_event_start(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::TimeZone;
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y%m%dT%H%M%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, format) {
            return chrono::Local
                .from_local_datetime(&naive)
                .single()
                .map(|dt| dt.with_timezone(&chrono::Utc));
        }
    }
    None
}

/// Фоновый цикл: уведомляет о встречах, начинающихся в ближайшие 10 минут.
async fn reminders_loop(core: Arc<Core>, app: AppHandle, generation: u64) {
    let state: State<'_, AppState> = app.state();
    let mut notified: HashSet<String> = HashSet::new();
    let mut last_task_cleanup = None;
    loop {
        // Срок читается на каждом обороте: выбранное пользователем значение
        // действует со следующего прохода, без перезапуска программы.
        tokio::time::sleep(std::time::Duration::from_secs(
            core.db
                .limit(truemail_core::model::LIMIT_REMINDER_CHECK_SECONDS)
                .max(1) as u64,
        ))
        .await;
        let _storage = state.storage_work.read().await;
        if state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
            return;
        }
        let events = match core.db.list_calendars_and_events().await {
            Ok((_, events)) => events,
            Err(_) => continue,
        };
        let now = chrono::Utc::now();
        for event in events {
            // Напоминания только если они заданы в самой встрече (alarms).
            // Отменённая встреча в календаре остаётся (не удаляется), но
            // напоминать о ней уже не нужно.
            if event.all_day
                || event.alarms.is_empty()
                || event.status == Some(EventStatus::Cancelled)
            {
                continue;
            }
            let Some(start) = parse_event_start(&event.dtstart) else {
                continue;
            };
            let minutes = (start - now).num_minutes();
            for alarm in &event.alarms {
                let trigger = alarm.trigger_minutes.max(0) as i64;
                // Момент напоминания настал: до начала осталось не больше trigger.
                if minutes > trigger || minutes < -1 {
                    continue;
                }
                let key = format!(
                    "{}|{}|{}",
                    event.uid.as_deref().unwrap_or(&event.summary),
                    event.dtstart,
                    trigger
                );
                if !notified.insert(key) {
                    continue;
                }
                let when = if minutes <= 0 {
                    "сейчас".to_owned()
                } else {
                    format!("через {minutes} мин")
                };
                let urls = extract_meeting_urls(
                    event.location.as_deref().unwrap_or(""),
                    event.description.as_deref().unwrap_or(""),
                );
                push_notification(
                    &app,
                    serde_json::json!({
                        "kind": "event",
                        "title": format!("Встреча {when}"),
                        "subject": event.summary.clone(),
                        "preview": event.location.clone().unwrap_or_default(),
                        "urls": urls,
                        "count": 1,
                        "account_id": serde_json::Value::Null,
                        "message_id": serde_json::Value::Null,
                    }),
                    "event-reminder",
                );
            }
        }
        // Не даём множеству бесконечно расти между перезапусками.
        if notified.len() > 1000 {
            notified.clear();
        }
        notify_due_task_reminders(&core, &app).await;
        let today = chrono::Utc::now().date_naive();
        if last_task_cleanup != Some(today) {
            let _ = core.db.purge_completed_message_tasks().await;
            last_task_cleanup = Some(today);
        }
    }
}

/// Один проход цикла по делам с наступившим временем напоминания: отметка о
/// показе пишется в базу до отправки карточки, потому что ответа от показа нет
/// (specs/flag-due-dates.md, S-068), а страницы дочитываются, пока наступившие
/// напоминания не кончатся (S-062).
async fn notify_due_task_reminders(core: &Core, app: &AppHandle) {
    loop {
        let reminders = match core.db.due_task_reminders(50).await {
            Ok(value) => value,
            Err(_) => break,
        };
        if reminders.is_empty() {
            break;
        }
        let ids = reminders
            .iter()
            .map(|item| item.message_id)
            .collect::<Vec<_>>();
        if core.db.mark_task_reminders_shown(&ids).await.is_err() {
            break;
        }
        // Из ядра уходят сырые поля и язык интерфейса: текст карточки
        // собирает окно уведомлений, иначе английский пользователь
        // получал бы русскую карточку (S-100).
        let lang = notification_locale(core).await;
        for reminder in reminders {
            push_notification(
                app,
                serde_json::json!({
                    "kind": "task",
                    "lang": lang,
                    "subject": reminder.subject,
                    "sender_name": reminder.sender_name,
                    "sender_address": reminder.sender_address,
                    "due_at": reminder.due_at,
                    "message_id": reminder.message_id,
                }),
                "task-reminder",
            );
        }
    }
}

async fn show_missed_task_reminders(core: &Core, app: &AppHandle) {
    let mut recent = 0usize;
    loop {
        let Ok(reminders) = core.db.due_task_reminders(50).await else {
            return;
        };
        if reminders.is_empty() {
            break;
        }
        let now = chrono::Utc::now();
        for reminder in &reminders {
            if parse_event_start(&reminder.reminder_at)
                .is_some_and(|time| now.signed_duration_since(time) <= chrono::Duration::days(7))
            {
                recent += 1;
            }
        }
        let ids = reminders
            .iter()
            .map(|item| item.message_id)
            .collect::<Vec<_>>();
        if core.db.mark_task_reminders_shown(&ids).await.is_err() {
            return;
        }
    }
    if recent != 0 {
        push_notification(
            app,
            serde_json::json!({
                "kind": "task-bundle",
                "lang": notification_locale(core).await,
                "count": recent,
            }),
            "task-reminder-bundle",
        );
    }
}

/// Язык интерфейса для карточки уведомления: тексты собираются в окне
/// уведомлений, и язык оно берёт из самого события, а не из своей разметки.
async fn notification_locale(core: &Core) -> String {
    let locale = core
        .db
        .setting("locale")
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if locale.starts_with("en") {
        "en".to_owned()
    } else {
        "ru".to_owned()
    }
}

/// Запустить разовую фоновую починку кодировок уже сохранённой почты (issue
/// #41, specs/message-charset-decoding.md, S-009) и не ждать её: ошибка
/// задачи логируется и не роняет приложение. Вызывается во всех трёх точках,
/// где ядро становится рабочим на всю сессию - при старте приложения
/// (main.rs), при создании хранилища мастером настройки и после
/// восстановления ключей из резервной копии.
pub(crate) fn spawn_charset_repair(core: Arc<Core>) {
    tauri::async_runtime::spawn(async move {
        if let Err(error) = core.db.repair_broken_charset_messages().await {
            tracing::warn!(%error, "фоновая починка кодировок писем не выполнена");
        }
    });
}

#[tauri::command]
pub async fn bootstrap_status(state: State<'_, AppState>) -> CmdResult<BootstrapStatus> {
    let ready = state.core.read().await.is_some();
    let data_dir = truemail_core::crypto::load_data_dir()?
        .unwrap_or_else(super::default_data_dir)
        .to_string_lossy()
        .into_owned();
    Ok(BootstrapStatus { ready, data_dir })
}

use truemail_core::storage::INSTALLATION_DATABASE_FILES;

fn ensure_archive_destination_empty(path: &std::path::Path) -> std::io::Result<()> {
    for name in INSTALLATION_DATABASE_FILES.iter().copied().chain(["blobs"]) {
        match path.join(name).symlink_metadata() {
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "в выбранной папке уже есть данные truemail",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Блокировка остаётся у попытки до удаления её ресурсов или открытия ядра.
struct StorageInstallation {
    _storage: tokio::sync::OwnedRwLockWriteGuard<()>,
    new_database: Option<PathBuf>,
    new_keys: bool,
    previous_path: Option<Option<PathBuf>>,
}

impl StorageInstallation {
    async fn begin(state: &AppState) -> CmdResult<Self> {
        let storage = state.storage_work.clone().write_owned().await;
        if state.core.read().await.is_some() {
            return Err(api_error("Хранилище этой установки уже открыто"));
        }
        Ok(Self {
            _storage: storage,
            new_database: None,
            new_keys: false,
            previous_path: None,
        })
    }

    fn remember_target(&mut self, path: &std::path::Path) -> CmdResult<()> {
        if truemail_core::crypto::keys_initialized()? {
            return Err(api_error("В системном хранилище уже есть ключи truemail"));
        }
        let previous = truemail_core::crypto::load_data_dir()?;
        truemail_core::crypto::store_data_dir(path)?;
        self.previous_path = Some(previous);
        Ok(())
    }

    fn reserve_database(&mut self, path: &std::path::Path) -> CmdResult<()> {
        let existing =
            || api_error("В выбранной папке уже есть данные truemail. Выберите другую папку.");
        ensure_archive_destination_empty(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                existing()
            } else {
                truemail_core::Error::from(error).into()
            }
        })?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path.join("truemail.db"))
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    existing()
                } else {
                    api_error(format!("Не удалось создать файл хранилища: {error}"))
                }
            })?;
        self.new_database = Some(path.to_path_buf());
        Ok(())
    }

    async fn finish(mut self, app: &AppHandle, state: &AppState, core: Core) -> CmdResult<()> {
        let mut current = state.core.write().await;
        let core = Arc::new(core);
        *current = Some(core.clone());
        self.new_database = None;
        self.new_keys = false;
        self.previous_path = None;
        drop(current);
        spawn_charset_repair(core);
        schedule_start_realtime(app);
        Ok(())
    }
}

impl Drop for StorageInstallation {
    fn drop(&mut self) {
        let mut database_retained = false;
        if let Some(path) = self.new_database.take() {
            for name in INSTALLATION_DATABASE_FILES {
                if let Err(error) = std::fs::remove_file(path.join(name))
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    database_retained |=
                        matches!(*name, "truemail.db" | "truemail.db.plaintext.migrating");
                    tracing::warn!(%error, "не удалось удалить файл незавершённой установки");
                }
            }
            if let Err(error) = std::fs::remove_dir(path.join("blobs"))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "не удалось очистить каталог незавершённой установки");
            }
        }
        if self.new_keys && database_retained {
            return;
        }
        if self.new_keys
            && let Err(error) = truemail_core::crypto::remove_installation_key_material()
        {
            tracing::warn!(
                error_kind = error.code(),
                "не удалось удалить ключи незавершённой установки"
            );
        }
        if let Some(previous) = self.previous_path.take() {
            let result = match previous {
                Some(path) => truemail_core::crypto::store_data_dir(&path),
                None => truemail_core::crypto::remove_stored_data_dir(),
            };
            if let Err(error) = result {
                tracing::warn!(
                    error_kind = error.code(),
                    "не удалось восстановить путь незавершённой установки"
                );
            }
        }
    }
}

#[cfg(test)]
mod storage_installation_tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_installations_do_not_touch_each_others_files() {
        let directory = std::env::temp_dir().join(format!(
            "truemail-installation-race-{:x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir(&directory).unwrap();
        let state = super::super::initial_app_state(directory.clone(), Vec::new());
        let mut first = StorageInstallation::begin(&state).await.unwrap();
        first.reserve_database(&directory).unwrap();
        let mut second = Box::pin(StorageInstallation::begin(&state));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut second)
                .await
                .is_err()
        );
        let path = first.new_database.take().unwrap().join("truemail.db");
        std::fs::write(&path, b"owned by the first installation").unwrap();
        drop(first);
        let mut second = second.await.unwrap();
        assert!(second.reserve_database(&directory).is_err());
        drop(second);
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"owned by the first installation"
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn rollback_removes_only_the_files_reserved_by_the_current_installation() {
        let directory =
            std::env::temp_dir().join(format!("truemail-installation-test-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let database = directory.join("truemail.db");
        let previous_backup = directory.join("truemail.db.plaintext.migrating");
        std::fs::write(&previous_backup, b"existing archive").unwrap();
        let lock = Arc::new(tokio::sync::RwLock::new(()));
        let mut installation = StorageInstallation {
            _storage: lock.clone().write_owned().await,
            new_database: None,
            new_keys: false,
            previous_path: None,
        };

        assert!(installation.reserve_database(&directory).is_err());
        assert!(lock.try_write().is_err());
        drop(installation);
        assert!(!database.exists());
        assert_eq!(
            std::fs::read(&previous_backup).unwrap(),
            b"existing archive"
        );
        std::fs::remove_file(previous_backup).unwrap();

        let mut installation = StorageInstallation {
            _storage: lock.clone().write_owned().await,
            new_database: None,
            new_keys: false,
            previous_path: None,
        };
        installation.reserve_database(&directory).unwrap();
        assert!(database.is_file());
        drop(installation);
        assert!(!database.exists());
        std::fs::remove_dir(directory).unwrap();
    }
}

#[tauri::command]
pub async fn initialize_storage(
    app: AppHandle,
    state: State<'_, AppState>,
    data_dir: String,
    locale: String,
    entropy: Vec<u8>,
) -> CmdResult<()> {
    let entropy = Zeroizing::new(entropy);
    let mut installation = StorageInstallation::begin(&state).await?;
    let path = PathBuf::from(data_dir.trim());
    if !path.is_absolute() {
        return Err(ApiError {
            message: "Выберите полный путь к папке данных".into(),
        });
    }
    std::fs::create_dir_all(&path).map_err(|error| ApiError {
        message: format!("Не удалось создать папку данных: {error}"),
    })?;
    installation.reserve_database(&path)?;
    installation.remember_target(&path)?;
    truemail_core::crypto::initialize_keys_from_entropy(&entropy)?;
    installation.new_keys = true;
    drop(entropy);
    let initialized = Core::bootstrap(path.clone()).await?;
    let settings = async {
        initialized.db.set_setting("locale", &locale).await?;
        initialized
            .db
            .set_setting("data_dir", &path.to_string_lossy())
            .await
    }
    .await;
    if let Err(error) = settings {
        initialized.db.close().await;
        return Err(error.into());
    }
    installation.finish(&app, &state, initialized).await
}

#[tauri::command]
pub async fn export_key_backup(
    state: State<'_, AppState>,
    path: String,
    mut password: String,
) -> CmdResult<()> {
    let _ = core(&state).await?;
    let path = PathBuf::from(path.trim());
    if !path.is_absolute() {
        password.zeroize();
        return Err(ApiError {
            message: "Выберите полный путь для резервной копии".into(),
        });
    }
    let backup = tokio::task::spawn_blocking(move || {
        let result = truemail_core::crypto::export_key_backup(&password);
        password.zeroize();
        result
    })
    .await
    .map_err(|error| ApiError {
        message: format!("Создание резервной копии прервано: {error}"),
    })??;
    std::fs::write(&path, backup).map_err(|error| ApiError {
        message: format!("Не удалось записать резервную копию: {error}"),
    })?;
    Ok(())
}

#[tauri::command]
pub async fn restore_key_backup(
    app: AppHandle,
    state: State<'_, AppState>,
    data_dir: String,
    backup_path: String,
    password: String,
) -> CmdResult<()> {
    let password = Zeroizing::new(password);
    let mut installation = StorageInstallation::begin(&state).await?;
    let data_dir = PathBuf::from(data_dir.trim());
    let backup_path = PathBuf::from(backup_path.trim());
    if !data_dir.is_absolute() || !backup_path.is_absolute() {
        return Err(ApiError {
            message: "Выберите полные пути к архиву и резервной копии".into(),
        });
    }
    if !data_dir.join("truemail.db").is_file() {
        return Err(ApiError {
            message: "В выбранной папке нет truemail.db".into(),
        });
    }
    installation.remember_target(&data_dir)?;
    let serialized = tokio::fs::read_to_string(&backup_path)
        .await
        .map_err(|error| api_error(format!("Не удалось прочитать резервную копию: {error}")))?;
    truemail_core::crypto::restore_archive_key_backup(&data_dir, serialized, password).await?;
    installation.new_keys = true;

    let opened = Core::bootstrap(data_dir.clone())
        .await
        .map_err(|error| ApiError {
            message: format!(
                "Ключи расшифрованы, но архив не открылся; восстановление отменено: {error}"
            ),
        })?;
    crate::window_behavior::load_settings(&state, &opened.db).await;
    installation.finish(&app, &state, opened).await
}

#[tauri::command]
pub async fn list_accounts(state: State<'_, AppState>) -> CmdResult<Vec<Account>> {
    Ok(core(&state).await?.db.list_accounts().await?)
}

#[tauri::command]
pub async fn configure_account_dav(
    state: State<'_, AppState>,
    account_id: i64,
    caldav: Option<String>,
    carddav: Option<String>,
) -> CmdResult<()> {
    let core = core(&state).await?;
    let account = account_by_id(&core, account_id).await?;
    if !is_dav_capable(&account) {
        return Err(api_error("Этот ящик не использует CalDAV и CardDAV"));
    }
    Ok(core
        .accounts
        .configure_dav_urls(account_id, caldav.as_deref(), carddav.as_deref())
        .await?)
}

#[tauri::command]
pub async fn rename_account(
    state: State<'_, AppState>,
    account_id: i64,
    display_name: String,
) -> CmdResult<()> {
    core(&state)
        .await?
        .db
        .rename_account(account_id, &display_name)
        .await
        .map_err(|error| ApiError::from(error).with_account_id(account_id))
}

#[derive(Serialize)]
pub struct LabelInfo {
    id: i64,
    name: String,
    color: Option<String>,
}

#[tauri::command]
pub async fn list_labels(state: State<'_, AppState>) -> CmdResult<Vec<LabelInfo>> {
    Ok(core(&state)
        .await?
        .db
        .list_labels()
        .await?
        .into_iter()
        .map(|(id, name, color)| LabelInfo { id, name, color })
        .collect())
}

#[tauri::command]
pub async fn create_label(
    state: State<'_, AppState>,
    name: String,
    color: String,
) -> CmdResult<i64> {
    Ok(core(&state).await?.db.create_label(&name, &color).await?)
}

#[tauri::command]
pub async fn update_label(
    state: State<'_, AppState>,
    id: i64,
    name: String,
    color: String,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .update_label(id, &name, &color)
        .await?)
}

#[tauri::command]
pub async fn delete_label(state: State<'_, AppState>, id: i64) -> CmdResult<()> {
    Ok(core(&state).await?.db.delete_label(id).await?)
}

#[tauri::command]
pub async fn toggle_message_label(
    state: State<'_, AppState>,
    message_id: i64,
    label_id: i64,
    on: bool,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .toggle_message_label(message_id, label_id, on)
        .await?)
}

#[tauri::command]
pub async fn message_label_ids(state: State<'_, AppState>, message_id: i64) -> CmdResult<Vec<i64>> {
    Ok(core(&state).await?.db.message_label_ids(message_id).await?)
}

/// Задать цвет аккаунта (аватары писем, сайдбар).
#[tauri::command]
pub async fn set_account_color(
    state: State<'_, AppState>,
    account_id: i64,
    color: String,
) -> CmdResult<()> {
    core(&state)
        .await?
        .db
        .set_account_color(account_id, &color)
        .await
        .map_err(|error| ApiError::from(error).with_account_id(account_id))
}

/// Глубина локального кэша аккаунта в днях (0 - без ограничений).
#[tauri::command]
pub async fn set_account_retention(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: i64,
    days: i64,
) -> CmdResult<()> {
    let core = core(&state).await?;
    core.db
        .set_account_retention(account_id, days)
        .await
        .map_err(|error| ApiError::from(error).with_account_id(account_id))?;
    enqueue_mail_refresh(app, &state, account_id, None, true).await;
    Ok(())
}

#[tauri::command]
pub async fn account_cache_status(
    state: State<'_, AppState>,
    account_id: i64,
) -> CmdResult<truemail_core::storage::AccountCacheStatus> {
    let core = core(&state).await?;
    let account = core
        .db
        .list_accounts()
        .await?
        .into_iter()
        .find(|account| account.id == account_id)
        .ok_or_else(|| api_error("Почтовый ящик недоступен"))?;
    Ok(core
        .db
        .account_cache_status(account.id, account.retention_days)
        .await?)
}

#[tauri::command]
pub async fn set_account_cache_folders(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: i64,
    folder_ids: Option<Vec<i64>>,
) -> CmdResult<()> {
    let core = core(&state).await?;
    core.db
        .set_account_cache_folders(account_id, folder_ids)
        .await?;
    schedule_body_prefetch(&app, core, account_id);
    Ok(())
}

/// Проверять ли сертификат сервера этого ящика (issue #118).
///
/// Выключается только явным действием человека и только для своего ящика:
/// с выключенной проверкой подмену сервера между программой и почтой уже
/// ничто не выдаст.
#[tauri::command]
pub async fn set_account_tls_insecure(
    state: State<'_, AppState>,
    account_id: i64,
    insecure: bool,
) -> CmdResult<()> {
    core(&state)
        .await?
        .db
        .set_account_tls_insecure(account_id, insecure)
        .await
        .map_err(|error| ApiError::from(error).with_account_id(account_id))
}

/// Ошибка тихой смены пароля (accounts-accordion-password.md, S-010): свой
/// тип с полем `code` - интерфейс различает случаи по нему, а не по тексту
/// сообщения. Его прежняя форма сохраняется отдельно от общего `ApiError`.
#[derive(Serialize)]
pub struct ChangePasswordApiError {
    code: &'static str,
    message: String,
}

impl From<truemail_core::account::ChangePasswordError> for ChangePasswordApiError {
    fn from(error: truemail_core::account::ChangePasswordError) -> Self {
        // F6: message здесь собирался из error.to_string() без очистки, в
        // отличие от общего ApiError (см. From<truemail_core::Error> для
        // ApiError выше) - код (code) не меняется по смыслу, обезличивается
        // только текст.
        ChangePasswordApiError {
            code: error.code(),
            message: truemail_core::error::sanitize_error_message(&error.to_string()),
        }
    }
}

impl From<ApiError> for ChangePasswordApiError {
    fn from(error: ApiError) -> Self {
        ChangePasswordApiError {
            code: "backend_unavailable",
            message: error.safe_message(),
        }
    }
}

#[derive(Serialize)]
pub struct ChangePasswordResult {
    account_id: i64,
    changed: bool,
}

/// Тихая смена пароля почтового ящика (S-009, S-010): проверяет новый пароль
/// на сервере и заменяет только значение в keyring, без переподключения и без
/// синхронизации. В запросе нет ничего, кроме id и пароля - остальное ядро
/// берёт из сохранённого аккаунта.
#[tauri::command]
pub async fn change_account_password(
    state: State<'_, AppState>,
    account_id: i64,
    mut password: String,
) -> Result<ChangePasswordResult, ChangePasswordApiError> {
    // Пароль затираем на каждом пути выхода - тот же приём, что у команд резервной
    // копии ключа: значение не должно оставаться в памяти после ответа.
    let app_core = match core(&state).await {
        Ok(value) => value,
        Err(error) => {
            password.zeroize();
            return Err(error.into());
        }
    };
    let result = app_core
        .accounts
        .change_account_password(account_id, &password)
        .await;
    password.zeroize();
    result?;
    Ok(ChangePasswordResult {
        account_id,
        changed: true,
    })
}

#[tauri::command]
pub async fn list_folders(state: State<'_, AppState>, account_id: i64) -> CmdResult<Vec<Folder>> {
    core(&state)
        .await?
        .db
        .list_folders(account_id)
        .await
        .map_err(|error| ApiError::from(error).with_account_id(account_id))
}

#[tauri::command]
pub async fn set_folder_role(
    state: State<'_, AppState>,
    account_id: i64,
    role: String,
    folder_id: Option<i64>,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .set_folder_role(account_id, &role, folder_id)
        .await?)
}

#[tauri::command]
pub async fn create_folder(
    state: State<'_, AppState>,
    account_id: i64,
    parent_folder_id: Option<i64>,
    name: String,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .accounts
        .create_folder(account_id, parent_folder_id, &name)
        .await?)
}

#[tauri::command]
pub async fn rename_folder(
    state: State<'_, AppState>,
    folder_id: i64,
    new_name: String,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .accounts
        .rename_folder(folder_id, &new_name)
        .await?)
}

#[tauri::command]
pub async fn delete_folder(state: State<'_, AppState>, folder_id: i64) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .accounts
        .delete_folder(folder_id)
        .await?)
}

#[tauri::command]
pub async fn list_messages(
    state: State<'_, AppState>,
    folder_id: i64,
    limit: Option<i64>,
) -> CmdResult<Vec<MessageMeta>> {
    Ok(core(&state)
        .await?
        .db
        .list_messages(folder_id, limit.unwrap_or(200))
        .await?)
}

#[tauri::command]
pub async fn list_messages_page(
    state: State<'_, AppState>,
    folder_id: i64,
    before_date: Option<String>,
    before_id: Option<i64>,
    limit: Option<i64>,
) -> CmdResult<Vec<MessageMeta>> {
    Ok(core(&state)
        .await?
        .db
        .list_messages_page(
            folder_id,
            before_date.as_deref(),
            before_id,
            limit.unwrap_or(100),
        )
        .await?)
}

#[tauri::command]
pub async fn list_label_messages_page(
    state: State<'_, AppState>,
    label: String,
    before_date: Option<String>,
    before_id: Option<i64>,
    limit: Option<i64>,
) -> CmdResult<Vec<MessageMeta>> {
    Ok(core(&state)
        .await?
        .db
        .list_label_messages_page(
            &label,
            before_date.as_deref(),
            before_id,
            limit.unwrap_or(100),
        )
        .await?)
}

#[tauri::command]
pub async fn label_message_counts(state: State<'_, AppState>) -> CmdResult<Vec<(String, i64)>> {
    Ok(core(&state).await?.db.label_message_counts().await?)
}

/// Запись сообщения фронтенда в общий лог приложения (truemail.log) - чтобы
/// диагностировать загрузку/прокрутку в одном месте с бэкендом.
#[tauri::command]
pub fn ui_log(message: String) {
    tracing::info!("[ui] {message}");
}

#[tauri::command]
pub async fn fetch_older_messages(
    state: State<'_, AppState>,
    folder_id: i64,
    before: String,
    limit: Option<i64>,
) -> CmdResult<truemail_core::account::BackfillPage> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    Ok(core
        .accounts
        .fetch_older_folder_messages(folder_id, &before, backfill_page(&core, limit))
        .await?)
}

#[tauri::command]
pub async fn get_message<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<MessageFull> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(45),
        core.accounts.ensure_message_raw(message_id),
    )
    .await;
    let message = core.db.get_message_for_display(message_id).await?;
    match result {
        Ok(Err(truemail_core::Error::ImapMessageIdentityChanged)) => {
            enqueue_mail_refresh(
                app,
                &state,
                message.meta.account_id,
                Some(message.meta.folder_id),
                false,
            )
            .await;
        }
        Ok(Err(error)) => tracing::warn!(
            message_id,
            error_kind = error.code(),
            "докачка письма с сервера не удалась"
        ),
        Err(_) => tracing::warn!(message_id, "истёк срок ожидания содержимого письма"),
        Ok(Ok(())) => {}
    }
    Ok(message)
}

#[tauri::command]
pub async fn get_local_message(
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<MessageFull> {
    let core = core(&state).await?;
    Ok(core.db.get_message_for_display(message_id).await?)
}

/// Сырой MIME-исходник письма - для окна "Исходный текст".
#[tauri::command]
pub async fn message_raw(state: State<'_, AppState>, message_id: i64) -> CmdResult<String> {
    let core = core(&state).await?;
    if let Err(error) = core.accounts.ensure_message_raw(message_id).await {
        tracing::warn!(message_id, %error, "докачка исходника письма не удалась");
    }
    Ok(core.db.message_raw(message_id).await?)
}

/// Экспортировать исходный RFC 5322/MIME без перекодирования.
#[tauri::command]
pub async fn export_message_eml(
    state: State<'_, AppState>,
    message_id: i64,
    dest_path: String,
) -> CmdResult<()> {
    let core = core(&state).await?;
    core.accounts.ensure_message_raw(message_id).await?;
    let raw = core.db.message_raw_bytes(message_id).await?;
    std::fs::write(&dest_path, raw).map_err(|error| ApiError {
        message: format!("не удалось сохранить .eml: {error}"),
    })?;
    Ok(())
}

/// Одношаговая отписка (RFC 8058) - POST на List-Unsubscribe URL.
#[tauri::command]
pub async fn unsubscribe_one_click(url: String) -> CmdResult<u16> {
    Ok(truemail_core::backend::unsubscribe_one_click(&url).await?)
}

/// Кнопка "Открыть" в уведомлении: показать главное окно и открыть письмо
/// или (для карточки изменения встречи) поставить календарь на нужную дату.
#[tauri::command]
pub async fn notify_open(
    app: AppHandle,
    state: State<'_, AppState>,
    message_id: Option<i64>,
    event_id: Option<i64>,
) -> CmdResult<()> {
    crate::show_main_window(&app);
    if let Some(id) = message_id {
        let _ = app.emit("truemail-open-message", id);
    }
    if let Some(id) = event_id {
        // Пока карточка висела на экране, встреча могла ещё раз измениться -
        // берём актуальное время начала из БД, а не то, что было в пейлоаде
        // самого уведомления.
        let start = match core(&state).await {
            Ok(core) => event_start_from_db(&core, id).await,
            Err(_) => None,
        };
        let _ = app.emit(
            "truemail-open-event",
            serde_json::json!({"event_id": id, "start": start}),
        );
    }
    Ok(())
}

/// Текущее dtstart события по локальному id - для перехода календаря на
/// нужную дату по кнопке "Открыть" в уведомлении об изменении встречи.
async fn event_start_from_db(core: &Core, event_id: i64) -> Option<String> {
    let row: Option<(String,)> = sqlx::query_as("SELECT dtstart FROM events WHERE id=?")
        .bind(event_id)
        .fetch_optional(&core.db.pool)
        .await
        .ok()
        .flatten();
    row.map(|(value,)| value)
}

/// Кнопка "Закрыть"/пустая очередь: спрятать окно уведомлений.
#[tauri::command]
pub fn notify_close(app: AppHandle, has_more: bool) -> CmdResult<()> {
    if !has_more && let Some(window) = app.get_webview_window("notify") {
        let _ = window.hide();
        // Скрытое прозрачное окно поверх всех не должно ловить курсор.
        let _ = window.set_ignore_cursor_events(true);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum NotificationAction {
    Respond { event_id: i64, response: String },
    MarkSeen { message_id: i64 },
    SnoozeTask { message_id: i64 },
    CompleteTask { message_id: i64 },
    OpenTasks,
}

#[tauri::command]
pub async fn notify_action(
    app: AppHandle,
    state: State<'_, AppState>,
    action: NotificationAction,
) -> CmdResult<()> {
    match action {
        NotificationAction::Respond { event_id, response } => {
            return respond_to_event(app, state, event_id, response).await;
        }
        NotificationAction::MarkSeen { message_id } => mark_seen(state, message_id, true).await?,
        NotificationAction::SnoozeTask { message_id } => {
            snooze_task_reminder(state, message_id).await?;
        }
        NotificationAction::CompleteTask { message_id } => {
            complete_message_task(state, message_id).await?;
        }
        NotificationAction::OpenTasks => {
            crate::show_main_window(&app);
            let _ = app.emit_to("main", "truemail-open-tasks", ());
            return Ok(());
        }
    }
    let _ = app.emit_to("main", "truemail-data-changed", ());
    Ok(())
}

/// Включить/выключить запуск truemail при старте системы.
#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> CmdResult<()> {
    use tauri_plugin_autostart::ManagerExt;
    let manager = app.autolaunch();
    let result = if enabled {
        manager.enable()
    } else {
        manager.disable()
    };
    result.map_err(|error| ApiError {
        message: format!("не удалось изменить автозапуск: {error}"),
    })
}

/// Текущее состояние автозапуска.
#[tauri::command]
pub fn get_autostart(app: AppHandle) -> CmdResult<bool> {
    use tauri_plugin_autostart::ManagerExt;
    Ok(app.autolaunch().is_enabled().unwrap_or(false))
}

/// Путь к ярлыку truemail в папке SendTo текущего пользователя. Папка всегда
/// пользовательская, даже когда программа поставлена на всю машину.
///
/// Имя ярлыка берём из productName - это же имя подставляет ${PRODUCTNAME} в
/// nsis/hooks.nsi, так что установщик и настройки всегда работают с одним файлом.
#[cfg(windows)]
fn sendto_shortcut_path(app: &AppHandle) -> Option<PathBuf> {
    let name = format!("{}.lnk", app.package_info().name);
    std::env::var_os("APPDATA").map(|appdata| {
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("SendTo")
            .join(name)
    })
}

/// Есть ли пункт truemail в меню "Отправить" проводника.
#[tauri::command]
pub fn get_sendto_shortcut(app: AppHandle) -> CmdResult<bool> {
    #[cfg(windows)]
    {
        Ok(sendto_shortcut_path(&app).is_some_and(|path| path.exists()))
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        Ok(false)
    }
}

/// Создать/удалить пункт truemail в меню "Отправить" проводника.
///
/// Ярлык .lnk создаём через WScript.Shell в powershell: свой COM-код ради
/// одного файла тянул бы зависимость windows-sys, а оболочка есть в любой
/// поддерживаемой версии Windows.
#[tauri::command]
pub fn set_sendto_shortcut(app: AppHandle, enabled: bool) -> CmdResult<()> {
    #[cfg(windows)]
    {
        let link = sendto_shortcut_path(&app).ok_or_else(|| ApiError {
            message: "не удалось определить папку \"Отправить\"".to_owned(),
        })?;
        if !enabled {
            if link.exists() {
                std::fs::remove_file(&link).map_err(|error| ApiError {
                    message: format!("не удалось удалить пункт \"Отправить\": {error}"),
                })?;
            }
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|error| ApiError {
            message: format!("не удалось определить путь к программе: {error}"),
        })?;
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent).map_err(|error| ApiError {
                message: format!("не удалось создать папку \"Отправить\": {error}"),
            })?;
        }
        let workdir = exe.parent().unwrap_or(&exe).to_path_buf();
        // Одинарные кавычки powershell экранируются удвоением.
        let quote = |value: &std::path::Path| value.display().to_string().replace('\'', "''");
        let script = format!(
            "$link=(New-Object -ComObject WScript.Shell).CreateShortcut('{}');\
             $link.TargetPath='{}';$link.WorkingDirectory='{}';\
             $link.IconLocation='{},0';$link.Description='Написать письмо в truemail';$link.Save()",
            quote(&link),
            quote(&exe),
            quote(&workdir),
            quote(&exe),
        );
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|error| ApiError {
                message: format!("не удалось создать ярлык: {error}"),
            })?;
        if !output.status.success() || !link.exists() {
            return Err(ApiError {
                message: format!(
                    "не удалось создать пункт \"Отправить\": {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (app, enabled);
        Err(ApiError {
            message: "пункт \"Отправить\" есть только в Windows".to_owned(),
        })
    }
}

/// Запомнить пути, которые ядро отдало интерфейсу: только их потом разрешено
/// прочитать через read_local_file.
pub fn allow_attachment_paths(state: &AppState, paths: &[String]) {
    if let Ok(mut allowed) = state.allowed_attachments.lock() {
        allowed.extend(paths.iter().cloned());
    }
}

/// Пути файлов, переданные приложению аргументами (пункт "Отправить" в
/// проводнике). Забираем один раз: повторный вызов вернёт пустой список.
#[tauri::command]
pub fn take_pending_attachments(state: State<'_, AppState>) -> CmdResult<Vec<String>> {
    let paths = {
        let mut pending = state.pending_attachments.lock().map_err(|_| ApiError {
            message: "очередь вложений повреждена".to_owned(),
        })?;
        std::mem::take(&mut *pending)
    };
    allow_attachment_paths(&state, &paths);
    Ok(paths)
}

/// Потолок на файл, добавляемый во вложение с диска. Больше почтовые серверы
/// всё равно не принимают, а base64 в WebView раздувает такой файл втрое.
const MAX_LOCAL_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// Прочитать файл с диска во вложение композера. Читаем только пути, которые
/// ядро само отдало интерфейсу из аргументов командной строки (меню
/// "Отправить"): произвольная строка от фронтенда сделала бы из команды
/// примитив чтения любого файла пользователя.
#[tauri::command]
pub async fn read_local_file(
    state: State<'_, AppState>,
    path: String,
) -> CmdResult<AttachmentContent> {
    use base64::Engine as _;
    let path = approved_attachment_path(&state, path)?;
    let _slot = state
        .attachment_work
        .acquire()
        .await
        .expect("attachment slots stay open");
    tokio::task::spawn_blocking(move || {
        let (filename, mime_type, bytes) = local_attachment_bytes(path)?;
        Ok(AttachmentContent {
            filename,
            mime_type: Some(mime_type),
            base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    })
    .await
    .map_err(|error| api_error(format!("Чтение вложения прервано: {error}")))?
}

#[derive(Serialize)]
pub struct PreparedAttachment {
    draft_file_id: String,
    filename: String,
    mime_type: String,
    size: usize,
}

#[tauri::command]
pub async fn stage_local_file(
    state: State<'_, AppState>,
    path: String,
) -> CmdResult<PreparedAttachment> {
    let path = approved_attachment_path(&state, path)?;
    let _slot = state
        .attachment_work
        .acquire()
        .await
        .expect("attachment slots stay open");
    let (filename, mime_type, bytes) =
        tokio::task::spawn_blocking(move || local_attachment_bytes(path))
            .await
            .map_err(|error| api_error(format!("Чтение вложения прервано: {error}")))??;
    let size = bytes.len();
    let _storage = state.storage_work.read().await;
    let draft_file_id = core(&state)
        .await?
        .db
        .stage_composer_attachment(bytes)
        .await?;
    Ok(PreparedAttachment {
        draft_file_id,
        filename,
        mime_type,
        size,
    })
}

fn approved_attachment_path(state: &AppState, path: String) -> CmdResult<PathBuf> {
    let known = state
        .allowed_attachments
        .lock()
        .map(|allowed| allowed.contains(&path))
        .unwrap_or(false);
    if !known {
        return Err(api_error(format!("файл {path} не передавался программе")));
    }
    Ok(PathBuf::from(path))
}

fn local_attachment_bytes(path: PathBuf) -> CmdResult<(String, String, Vec<u8>)> {
    let meta = std::fs::metadata(&path).map_err(|error| ApiError {
        message: format!("не удалось открыть файл {}: {error}", path.display()),
    })?;
    if !meta.is_file() {
        return Err(ApiError {
            message: format!("{} - не файл", path.display()),
        });
    }
    if meta.len() > MAX_LOCAL_ATTACHMENT_BYTES {
        return Err(ApiError {
            message: format!(
                "файл {} больше {} МБ - такое вложение не отправить",
                path.display(),
                MAX_LOCAL_ATTACHMENT_BYTES / 1024 / 1024
            ),
        });
    }
    use std::io::Read as _;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    std::fs::File::open(&path)
        .and_then(|file| {
            file.take(MAX_LOCAL_ATTACHMENT_BYTES + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|error| {
            api_error(format!(
                "не удалось прочитать файл {}: {error}",
                path.display()
            ))
        })?;
    if bytes.len() as u64 > MAX_LOCAL_ATTACHMENT_BYTES {
        return Err(api_error("Файл слишком большой для вложения"));
    }
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "attachment".to_owned());
    Ok((filename, mime_by_extension(&path), bytes))
}

/// Тип содержимого по расширению. Для письма важны только распространённые
/// типы: всё незнакомое уходит как поток байтов, и почтовые клиенты с этим
/// справляются - имя файла у вложения есть.
fn mime_by_extension(path: &std::path::Path) -> String {
    let ext = path
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "gz" => "application/gzip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "eml" => "message/rfc822",
        "ics" => "text/calendar",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    };
    mime.to_owned()
}

#[derive(Serialize)]
pub struct AttachmentContent {
    filename: String,
    mime_type: Option<String>,
    base64: String,
}

/// Содержимое вложения в base64 - для предпросмотра (картинки, галерея).
#[tauri::command]
pub async fn attachment_content(
    state: State<'_, AppState>,
    message_id: i64,
    attachment_id: i64,
) -> CmdResult<AttachmentContent> {
    use base64::Engine as _;
    let _slot = state
        .attachment_work
        .acquire()
        .await
        .expect("attachment slots stay open");
    let (filename, mime_type, bytes) = core(&state)
        .await?
        .db
        .attachment_bytes(message_id, attachment_id)
        .await?;
    tokio::task::spawn_blocking(move || AttachmentContent {
        filename,
        mime_type,
        base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
    .await
    .map_err(|error| api_error(format!("Подготовка вложения прервана: {error}")))
}

/// Сохранить одно вложение по абсолютному пути (путь выбирает пользователь в диалоге).
///
/// Путь задаёт диалог сохранения. Если имя занято, запись получает следующее свободное имя.
#[tauri::command]
pub async fn save_attachment(
    state: State<'_, AppState>,
    message_id: i64,
    attachment_id: i64,
    dest_path: String,
) -> CmdResult<String> {
    let dest_path = PathBuf::from(dest_path);
    if !dest_path.is_absolute() || dest_path.file_name().is_none() {
        return Err(api_error("Выберите полный путь для сохранения вложения"));
    }
    let (_, _, bytes) = core(&state)
        .await?
        .db
        .attachment_bytes(message_id, attachment_id)
        .await?;
    let path = save_new_attachment(dest_path, bytes).await?;
    Ok(path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned())
}

async fn save_new_attachment(path: PathBuf, bytes: Vec<u8>) -> CmdResult<PathBuf> {
    tokio::task::spawn_blocking(move || {
        use std::io::Write as _;

        let stem = path
            .file_stem()
            .ok_or_else(|| api_error("Укажите имя вложения"))?;
        for index in 0_u64.. {
            let target = if index == 0 {
                path.clone()
            } else {
                let mut name = stem.to_owned();
                name.push(format!(" ({index})"));
                if let Some(extension) = path.extension() {
                    name.push(".");
                    name.push(extension);
                }
                path.with_file_name(name)
            };
            let mut file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(api_error(format!(
                        "Не удалось создать файл вложения: {error}"
                    )));
                }
            };
            if let Err(error) = file.write_all(&bytes) {
                drop(file);
                let _ = std::fs::remove_file(&target);
                return Err(api_error(format!("Не удалось записать вложение: {error}")));
            }
            return Ok(target);
        }
        Err(api_error("Не удалось подобрать свободное имя вложения"))
    })
    .await
    .map_err(|error| api_error(format!("Сохранение вложения прервано: {error}")))?
}

/// Обезвредить имя вложения перед записью на диск. Имя приходит из письма
/// (repo.rs берёт его как есть из MIME-заголовка part.attachment_name()), а
/// значит недоверенное: Path::join с абсолютным путём заменит базу целиком,
/// ".." выведет запись за пределы папки, а на Windows добавляются свои
/// ловушки - разделитель '\', префикс диска "C:", зарезервированные имена
/// устройств (CON, PRN, NUL, COM1-9, LPT1-9) и запрещённые в именах символы.
fn safe_attachment_name(filename: &str) -> String {
    const FALLBACK: &str = "attachment";
    // Берём только последний компонент пути - откидываем и '/', и '\', так
    // что вложенные и родительские каталоги в имени не имеют силы.
    let last = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(filename)
        .trim();
    let mut name = if last.is_empty() || last == "." || last == ".." {
        FALLBACK.to_owned()
    } else {
        last.to_owned()
    };
    // Символы, запрещённые в именах файлов Windows (и управляющие байты),
    // заменяем на подчёркивание - на Unix они легальны, но лучше не плодить
    // разное поведение между платформами для одного и того же письма.
    name = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 0x20 {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Windows сам отбрасывает хвостовые точки и пробелы в именах файлов;
    // делаем это явно, иначе "evil.." и "..\\evil" схлопнутся в одно и то же
    // после ОС-уровневой нормализации.
    let trimmed = name.trim_end_matches([' ', '.']);
    name = if trimmed.is_empty() {
        FALLBACK.to_owned()
    } else {
        trimmed.to_owned()
    };
    // Зарезервированные имена устройств Windows недоступны с любым
    // расширением (CON.txt тоже нельзя создать), поэтому сравниваем именно
    // основу имени, не всё имя целиком.
    let stem = name.split('.').next().unwrap_or(&name);
    let reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved { format!("_{name}") } else { name }
}

/// Сохранить все вложения письма в выбранную папку. Возвращает список записанных имён.
#[tauri::command]
pub async fn save_all_attachments(
    state: State<'_, AppState>,
    message_id: i64,
    dest_dir: String,
) -> CmdResult<Vec<String>> {
    let core = core(&state).await?;
    let full = core.db.get_message(message_id).await?;
    // Канонизируем базу один раз и дальше сверяем с ней родителя каждой
    // цели - это последняя линия обороны, если санитизация имени всё же
    // где-то пропустит выход за пределы папки.
    let dest_root = std::path::Path::new(&dest_dir)
        .canonicalize()
        .map_err(|error| ApiError {
            message: format!("не удалось открыть папку назначения: {error}"),
        })?;
    let mut saved = Vec::new();
    for attachment in &full.attachments {
        let (filename, _, bytes) = core.db.attachment_bytes(message_id, attachment.id).await?;
        let safe_name = safe_attachment_name(&filename);
        let target = dest_root.join(&safe_name);
        if target.parent() != Some(dest_root.as_path()) {
            return Err(ApiError {
                message: format!("недопустимое имя вложения: {filename}"),
            });
        }
        let target = save_new_attachment(target, bytes).await?;
        saved.push(
            target
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or(&safe_name)
                .to_owned(),
        );
    }
    Ok(saved)
}

#[tauri::command]
pub async fn list_smart_folders(state: State<'_, AppState>) -> CmdResult<Vec<SmartFolder>> {
    Ok(core(&state).await?.db.list_smart_folders().await?)
}

#[tauri::command]
pub async fn save_smart_folders(
    state: State<'_, AppState>,
    folders: Vec<SmartFolder>,
) -> CmdResult<()> {
    Ok(core(&state).await?.db.save_smart_folders(&folders).await?)
}

/// Счётчики писем умных папок: боковая панель показывает их для тех папок,
/// где пользователь включил счётчик.
#[tauri::command]
pub async fn count_smart_folder_messages(
    state: State<'_, AppState>,
    smart_folder_ids: Vec<String>,
) -> CmdResult<Vec<SmartFolderCount>> {
    Ok(core(&state)
        .await?
        .db
        .count_smart_folder_messages(&smart_folder_ids)
        .await?)
}

#[tauri::command]
pub async fn list_smart_folder_messages(
    state: State<'_, AppState>,
    smart_folder_id: String,
    before_date: Option<String>,
    before_id: Option<i64>,
    limit: Option<usize>,
) -> CmdResult<Vec<MessageMeta>> {
    Ok(core(&state)
        .await?
        .db
        .list_smart_folder_messages_page(
            &smart_folder_id,
            before_date.as_deref(),
            before_id,
            limit.unwrap_or(500),
        )
        .await?)
}

#[tauri::command]
pub async fn list_unified_sources(
    state: State<'_, AppState>,
) -> CmdResult<Vec<truemail_core::model::UnifiedSource>> {
    Ok(core(&state).await?.db.list_unified_sources().await?)
}

#[tauri::command]
pub async fn set_unified_source(
    state: State<'_, AppState>,
    folder_id: i64,
    included: bool,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .set_unified_source(folder_id, included)
        .await?)
}

#[tauri::command]
pub async fn list_mail_rules(state: State<'_, AppState>) -> CmdResult<Vec<MailRule>> {
    Ok(core(&state).await?.db.list_mail_rules().await?)
}

#[tauri::command]
pub async fn save_mail_rule(
    state: State<'_, AppState>,
    rule: MailRuleInput,
    apply_existing: bool,
    known_rule_ids: Option<Vec<String>>,
) -> CmdResult<MailRule> {
    let core = core(&state).await?;
    let saved = core
        .db
        .save_mail_rule(&rule, apply_existing, known_rule_ids.as_deref())
        .await?;
    if saved.enabled && saved.state == "ok" {
        core.db.process_mail_rules().await?;
    }
    Ok(saved)
}

/// Одноразовый ключ подтверждения удаления навсегда: интерфейс показывает
/// название правила и его область, а ключ привязан к составу правила (S-048).
#[tauri::command]
pub async fn mail_rule_delete_confirmation(
    state: State<'_, AppState>,
    rule: MailRuleInput,
) -> CmdResult<String> {
    Ok(core(&state)
        .await?
        .db
        .issue_delete_confirmation(&rule)
        .await?)
}

/// Новый порядок правил приходит полным перечнем идентификаторов (S-059).
#[tauri::command]
pub async fn reorder_mail_rules(state: State<'_, AppState>, ids: Vec<String>) -> CmdResult<()> {
    Ok(core(&state).await?.db.reorder_mail_rules(&ids).await?)
}

/// Ручной прогон по выбранным папкам (S-065 - S-073).
#[tauri::command]
pub async fn run_mail_rules(
    state: State<'_, AppState>,
    account_id: Option<i64>,
    folder_ids: Vec<i64>,
    rule_ids: Option<Vec<String>>,
) -> CmdResult<truemail_core::model::MailRuleRunReport> {
    Ok(core(&state)
        .await?
        .db
        .start_mail_rule_run(account_id, &folder_ids, rule_ids.as_deref())
        .await?)
}

/// Продолжить прогон, остановленный пределом писем (S-070).
#[tauri::command]
pub async fn continue_mail_rule_run(
    state: State<'_, AppState>,
    run_id: i64,
) -> CmdResult<truemail_core::model::MailRuleRunReport> {
    Ok(core(&state)
        .await?
        .db
        .continue_mail_rule_run(run_id)
        .await?)
}

/// Отчёт последнего ручного прогона для списка правил (S-073).
#[tauri::command]
pub async fn last_mail_rule_run(
    state: State<'_, AppState>,
) -> CmdResult<Option<truemail_core::model::MailRuleRunReport>> {
    Ok(core(&state).await?.db.last_mail_rule_run().await?)
}

/// Незавершённые задания ручного прогона: продолжение не должно зависеть от
/// отчёта текущей сессии, поэтому раздел правил показывает их отдельно
/// (S-070, S-072).
#[tauri::command]
pub async fn pending_mail_rule_runs(
    state: State<'_, AppState>,
) -> CmdResult<Vec<truemail_core::model::MailRuleRunReport>> {
    Ok(core(&state).await?.db.pending_mail_rule_runs().await?)
}

/// Операции увода в состоянии отказа: письмо считается не уведённым, пока
/// пользователь не повторит операцию или не откажется от неё (S-052, S-053).
#[tauri::command]
pub async fn failed_message_operations(
    state: State<'_, AppState>,
) -> CmdResult<Vec<truemail_core::storage::repo::FailedOperation>> {
    Ok(core(&state).await?.db.failed_takeaway_operations().await?)
}

#[tauri::command]
pub async fn retry_message_operation(
    state: State<'_, AppState>,
    operation_id: i64,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .retry_failed_operation(operation_id)
        .await?)
}

#[tauri::command]
pub async fn discard_message_operation(
    state: State<'_, AppState>,
    operation_id: i64,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .discard_failed_operation(operation_id)
        .await?)
}

/// Ящики без папки с ролью корзины: без неё стадии обработки молча оставляют
/// почту на месте, поэтому интерфейс показывает предупреждение (S-014).
#[tauri::command]
pub async fn accounts_without_trash(state: State<'_, AppState>) -> CmdResult<Vec<i64>> {
    Ok(core(&state).await?.db.accounts_without_trash().await?)
}

#[tauri::command]
pub async fn set_mail_rule_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> CmdResult<()> {
    let core = core(&state).await?;
    core.db.set_mail_rule_enabled(&id, enabled).await?;
    if enabled {
        core.db.process_mail_rules().await?;
    }
    Ok(())
}

#[tauri::command]
pub async fn delete_mail_rule(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    Ok(core(&state).await?.db.delete_mail_rule(&id).await?)
}

/// Списки заблокированных и доверенных отправителей (blocked-senders.md,
/// S-045, S-050).
#[tauri::command]
pub async fn list_sender_policies(state: State<'_, AppState>) -> CmdResult<Vec<SenderPolicy>> {
    Ok(core(&state).await?.db.list_sender_policies().await?)
}

/// Предпросмотр блокировки: канонический вид значения, защита собственного
/// адреса и домена, число уже полученных писем по каждому ящику и ключ снимка
/// кандидатов уборки (S-019, S-020, S-029, S-031).
#[tauri::command]
pub async fn preview_sender_policy(
    state: State<'_, AppState>,
    kind: String,
    value: String,
) -> CmdResult<SenderPolicyPreview> {
    Ok(core(&state)
        .await?
        .db
        .preview_sender_policy(&kind, &value)
        .await?)
}

/// Добавить запись списка или сменить её решение (S-039, S-043, S-044).
#[tauri::command]
pub async fn save_sender_policy(
    state: State<'_, AppState>,
    kind: String,
    value: String,
    decision: String,
    confirm_own_domain: bool,
) -> CmdResult<SenderPolicy> {
    Ok(core(&state)
        .await?
        .db
        .save_sender_policy(&kind, &value, &decision, confirm_own_domain)
        .await?)
}

/// Снять блокировку: неисполненные перемещения отменяются, уже убранные письма
/// остаются в корзине (S-039 - S-042).
#[tauri::command]
pub async fn delete_sender_policy(
    state: State<'_, AppState>,
    id: i64,
) -> CmdResult<SenderPolicyReleaseReport> {
    Ok(core(&state).await?.db.delete_sender_policy(id).await?)
}

/// Уборка уже полученных писем по отдельному согласию и по ключу снимка
/// (S-030 - S-033).
#[tauri::command]
pub async fn start_sender_policy_sweep(
    state: State<'_, AppState>,
    policy_id: i64,
    snapshot_key: String,
    consent: bool,
) -> CmdResult<Vec<SenderPolicySweepReport>> {
    Ok(core(&state)
        .await?
        .db
        .start_sender_policy_sweep(policy_id, &snapshot_key, consent)
        .await?)
}

/// Продолжить уборку следующей пачкой (S-036).
#[tauri::command]
pub async fn continue_sender_policy_sweep(
    state: State<'_, AppState>,
    job_id: i64,
) -> CmdResult<SenderPolicySweepReport> {
    Ok(core(&state)
        .await?
        .db
        .continue_sender_policy_sweep(job_id)
        .await?)
}

/// Отменить незавершённую уборку с отчётом о неотменимых перемещениях (S-042).
#[tauri::command]
pub async fn cancel_sender_policy_sweep(
    state: State<'_, AppState>,
    job_id: i64,
) -> CmdResult<SenderPolicyReleaseReport> {
    Ok(core(&state)
        .await?
        .db
        .cancel_sender_policy_sweep(job_id)
        .await?)
}

/// Незавершённые уборки списков отправителей (S-045).
#[tauri::command]
pub async fn pending_sender_policy_jobs(
    state: State<'_, AppState>,
) -> CmdResult<Vec<SenderPolicySweepReport>> {
    Ok(core(&state).await?.db.pending_sender_policy_jobs().await?)
}

/// Список игнорируемых переписок (ignore-conversation.md, S-031, S-051).
#[tauri::command]
pub async fn list_ignored_conversations(
    state: State<'_, AppState>,
) -> CmdResult<Vec<IgnoredConversation>> {
    Ok(core(&state).await?.db.list_ignored_conversations().await?)
}

/// Предпросмотр игнорирования: тема, ящик, число писем и ключ снимка
/// кандидатов (S-013, S-014).
#[tauri::command]
pub async fn preview_ignore_conversation(
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<IgnoreConversationPreview> {
    Ok(core(&state)
        .await?
        .db
        .preview_ignore_conversation(message_id)
        .await?)
}

/// Включить игнорирование переписки по подтверждению (S-015, S-016).
#[tauri::command]
pub async fn enable_ignore_conversation(
    state: State<'_, AppState>,
    message_id: i64,
    snapshot_key: String,
    confirmed: bool,
) -> CmdResult<IgnoredConversation> {
    Ok(core(&state)
        .await?
        .db
        .enable_ignore_conversation(message_id, &snapshot_key, confirmed)
        .await?)
}

/// Прекратить игнорирование с возвратом писем или без него (S-033, S-034).
#[tauri::command]
pub async fn disable_ignore_conversation(
    state: State<'_, AppState>,
    conversation_id: i64,
    return_messages: bool,
) -> CmdResult<IgnoreJobReport> {
    Ok(core(&state)
        .await?
        .db
        .disable_ignore_conversation(conversation_id, return_messages)
        .await?)
}

/// Продолжить задание уборки или возврата следующей пачкой (S-024, S-041).
#[tauri::command]
pub async fn continue_ignore_job(
    state: State<'_, AppState>,
    job_id: i64,
) -> CmdResult<IgnoreJobReport> {
    Ok(core(&state)
        .await?
        .db
        .continue_ignored_conversation_job(job_id)
        .await?)
}

/// Незавершённые задания игнорирования (S-031).
#[tauri::command]
pub async fn pending_ignore_jobs(state: State<'_, AppState>) -> CmdResult<Vec<IgnoreJobReport>> {
    Ok(core(&state).await?.db.pending_ignore_jobs().await?)
}

/// Записи автоочистки по отправителю в общем списке правил (sweep-by-sender.md,
/// S-037, S-047).
#[tauri::command]
pub async fn list_sender_sweep_rules(
    state: State<'_, AppState>,
) -> CmdResult<Vec<SenderSweepRule>> {
    Ok(core(&state).await?.db.list_sender_sweep_rules().await?)
}

/// Предварительный подсчёт уборки: число писем, папки и ключ снимка (S-010,
/// S-011).
#[tauri::command]
pub async fn preview_sender_sweep(
    state: State<'_, AppState>,
    input: SenderSweepInput,
) -> CmdResult<SenderSweepPreview> {
    Ok(core(&state).await?.db.preview_sender_sweep(input).await?)
}

/// Подтверждённая уборка: разовая, постоянная запись или правило режима
/// новых писем (S-022 - S-025).
#[tauri::command]
pub async fn start_sender_sweep(
    state: State<'_, AppState>,
    input: SenderSweepInput,
    snapshot_key: String,
) -> CmdResult<SenderSweepJobReport> {
    Ok(core(&state)
        .await?
        .db
        .start_sender_sweep(input, &snapshot_key)
        .await?)
}

/// Выключить или включить запись автоочистки (S-038).
#[tauri::command]
pub async fn set_sender_sweep_enabled(
    state: State<'_, AppState>,
    id: i64,
    enabled: bool,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .set_sender_sweep_enabled(id, enabled)
        .await?)
}

/// Сменить режим записи одной неделимой операцией (S-028).
#[tauri::command]
pub async fn update_sender_sweep_mode(
    state: State<'_, AppState>,
    id: i64,
    mode: String,
    days: Option<i64>,
    sweep_archive: bool,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .update_sender_sweep_mode(id, &mode, days, sweep_archive)
        .await?)
}

/// Удалить запись автоочистки: убранные письма остаются в корзине (S-039).
#[tauri::command]
pub async fn delete_sender_sweep_rule(state: State<'_, AppState>, id: i64) -> CmdResult<()> {
    Ok(core(&state).await?.db.delete_sender_sweep_rule(id).await?)
}

/// Продолжить проход уборки следующей пачкой (S-018).
#[tauri::command]
pub async fn continue_sender_sweep_job(
    state: State<'_, AppState>,
    job_id: i64,
) -> CmdResult<SenderSweepJobReport> {
    Ok(core(&state)
        .await?
        .db
        .continue_sender_sweep_job(job_id)
        .await?)
}

/// Отменить незавершённую уборку с отчётом о неотменимых перемещениях (S-041).
#[tauri::command]
pub async fn cancel_sender_sweep_job(
    state: State<'_, AppState>,
    job_id: i64,
) -> CmdResult<SenderSweepJobReport> {
    Ok(core(&state)
        .await?
        .db
        .cancel_sender_sweep_job(job_id)
        .await?)
}

/// Незавершённые проходы автоочистки (S-018, S-040).
#[tauri::command]
pub async fn pending_sender_sweep_jobs(
    state: State<'_, AppState>,
) -> CmdResult<Vec<SenderSweepJobReport>> {
    Ok(core(&state).await?.db.pending_sender_sweep_jobs().await?)
}

#[tauri::command]
pub async fn list_contacts(
    state: State<'_, AppState>,
    query: Option<String>,
) -> CmdResult<Vec<Contact>> {
    Ok(core(&state)
        .await?
        .db
        .list_contacts(query.as_deref())
        .await?)
}

#[tauri::command]
pub async fn search(state: State<'_, AppState>, query: String) -> CmdResult<Vec<MessageMeta>> {
    let core = core(&state).await?;
    Ok(truemail_core::search::find_messages(&core, &query, 100, true).await?)
}
#[tauri::command]
pub async fn list_calendar_data(state: State<'_, AppState>) -> CmdResult<CalendarData> {
    let (calendars, events) = core(&state).await?.db.list_calendars_and_events().await?;
    Ok(CalendarData { calendars, events })
}

#[tauri::command]
pub async fn set_calendar_visible(
    state: State<'_, AppState>,
    calendar_id: i64,
    visible: bool,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .set_calendar_visible(calendar_id, visible)
        .await?)
}

async fn account_by_id(core: &Core, account_id: i64) -> CmdResult<Account> {
    core.db
        .list_accounts()
        .await?
        .into_iter()
        .find(|account| account.id == account_id)
        .ok_or_else(|| ApiError {
            message: "Аккаунт не найден".into(),
        })
}

/// Провайдеры, у которых календарь/контакты читаются и пишутся через общий
/// CalDAV/CardDAV-путь (см. truemail_core::account::sync_dav_account).
/// JMAP-аккаунт исключён отдельно: он живёт как Provider::Generic, но DAV
/// у него нет (см. sync_auxiliary_account в core - там та же проверка).
fn is_dav_capable(account: &Account) -> bool {
    account.backend_kind != BackendKind::Jmap
        && matches!(
            account.provider,
            Provider::Yandex
                | Provider::Icloud
                | Provider::Mailru
                | Provider::Outlook
                | Provider::Generic
        )
}

async fn refresh_auxiliary(core: &Core, account: &Account) -> CmdResult<()> {
    match account.provider {
        truemail_core::model::Provider::Gmail => {
            core.accounts.sync_google_auxiliary_account(account).await?;
        }
        truemail_core::model::Provider::Exchange => {
            core.accounts
                .sync_exchange_auxiliary_account(account)
                .await?;
        }
        _ if is_dav_capable(account) => {
            core.accounts.sync_dav_auxiliary_account(account).await?;
        }
        _ => {
            return Err(ApiError {
                message: "Календарь и контакты этого провайдера пока не поддерживаются".into(),
            });
        }
    }
    Ok(())
}

enum AuxiliaryCreation {
    Save { key: Option<String> },
    Saved,
}

async fn claim_auxiliary_creation(
    core: &Core,
    account_id: i64,
    kind: &str,
    key: Option<&str>,
    signature: &str,
    retry_uncertain: bool,
) -> CmdResult<AuxiliaryCreation> {
    let Some(key) = key else {
        return Ok(AuxiliaryCreation::Save { key: None });
    };
    if key.is_empty()
        || key.len() > 64
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(api_error("Неверный номер запроса на создание"));
    }
    let mut tx = core.db.begin_write().await?;
    let similar_pending: Option<(String, bool)> = sqlx::query_as(
        "SELECT request_key, uncertain=1 OR created_at<=datetime('now','-10 minutes')
         FROM auxiliary_create_requests WHERE account_id=? AND kind=? AND request_signature=?
           AND saved=0 ORDER BY created_at LIMIT 1",
    )
    .bind(account_id)
    .bind(kind)
    .bind(signature)
    .fetch_optional(&mut *tx)
    .await
    .map_err(truemail_core::Error::from)?;
    if let Some((pending_key, can_retry)) = similar_pending {
        if !can_retry {
            return Err(api_error(
                "Запись ещё сохраняется. Проверьте список и повторите позже",
            ));
        }
        if !retry_uncertain {
            return Err(ApiError::from_parts(
                "Сервер не подтвердил сохранение. Проверьте, появилась ли запись",
                "auxiliary_create_uncertain",
                Some(account_id),
                None,
            ));
        }
        sqlx::query(
            "UPDATE auxiliary_create_requests SET uncertain=0, created_at=datetime('now')
                     WHERE kind=? AND request_key=?",
        )
        .bind(kind)
        .bind(&pending_key)
        .execute(&mut *tx)
        .await
        .map_err(truemail_core::Error::from)?;
        tx.commit().await.map_err(truemail_core::Error::from)?;
        return Ok(AuxiliaryCreation::Save {
            key: Some(pending_key),
        });
    }
    if retry_uncertain {
        return Err(api_error(
            "Состояние предыдущего сохранения изменилось. Обновите список",
        ));
    }
    let insert = sqlx::query(
        "INSERT OR IGNORE INTO auxiliary_create_requests(account_id,kind,request_key,request_signature)
            VALUES(?,?,?,?)",
    )
    .bind(account_id)
    .bind(kind)
    .bind(key)
    .bind(signature)
    .execute(&mut *tx)
    .await
    .map_err(truemail_core::Error::from)?;
    let owned = insert.rows_affected() == 1;
    let (owner,data):(i64,String)=sqlx::query_as("SELECT account_id,request_signature FROM auxiliary_create_requests WHERE kind=? AND request_key=?")
        .bind(kind).bind(key).fetch_one(&mut *tx).await.map_err(truemail_core::Error::from)?;
    tx.commit().await.map_err(truemail_core::Error::from)?;
    if owner != account_id || data != signature {
        return Err(api_error(
            "Предыдущая попытка сохраняла другой вариант. Проверьте её результат в списке записей",
        ));
    }
    Ok(if owned {
        AuxiliaryCreation::Save {
            key: Some(key.to_owned()),
        }
    } else {
        AuxiliaryCreation::Saved
    })
}

async fn record_auxiliary_creation(
    core: &Core,
    account_id: i64,
    kind: &str,
    key: Option<&str>,
    result: truemail_core::Result<()>,
) -> CmdResult<()> {
    if let Some(key) = key {
        let statement = match &result {
            Ok(()) => {
                "UPDATE auxiliary_create_requests SET saved=1 WHERE account_id=? AND kind=? AND request_key=?"
            }
            Err(error)
                if matches!(
                    error.kind(),
                    truemail_core::ErrorKind::AccountConfig
                        | truemail_core::ErrorKind::InvalidCredentials
                        | truemail_core::ErrorKind::NeedsReauth
                        | truemail_core::ErrorKind::Forbidden
                ) || matches!(
                    error.response_code(),
                    Some(400 | 401 | 403 | 404 | 409 | 412 | 422)
                ) =>
            {
                "DELETE FROM auxiliary_create_requests WHERE account_id=? AND kind=? AND request_key=?"
            }
            _ => {
                "UPDATE auxiliary_create_requests SET uncertain=1 WHERE account_id=? AND kind=? AND request_key=?"
            }
        };
        if let Err(error) = sqlx::query(statement)
            .bind(account_id)
            .bind(kind)
            .bind(key)
            .execute(&core.db.write_pool)
            .await
        {
            tracing::warn!(%error,"результат создания календарной записи или контакта не записан");
        }
    }
    Ok(result?)
}

fn refresh_auxiliary_after_write(
    app: AppHandle,
    state: &AppState,
    core: Arc<Core>,
    account: Account,
    confirmed: bool,
) {
    let active = state.syncing_aux.clone();
    let generation = state.generation.clone();
    let original = generation.load(std::sync::atomic::Ordering::SeqCst);
    tokio::spawn(async move {
        let acquired = tokio::time::timeout(std::time::Duration::from_secs(90), async {
            loop {
                if generation.load(std::sync::atomic::Ordering::SeqCst) != original {
                    return None;
                }
                if let Some(job) = AccountJob::start(&active, (original, account.id)).await {
                    return Some(job);
                }
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        })
        .await;
        let Ok(Some(job)) = acquired else {
            if confirmed && generation.load(std::sync::atomic::Ordering::SeqCst) == original {
                let _ = app.emit("truemail-aux-write-sync-warning", account.id);
            }
            return;
        };
        let state = app.state::<AppState>();
        let _storage = state.storage_work.read().await;
        if generation.load(std::sync::atomic::Ordering::SeqCst) != original
            || !state
                .core
                .read()
                .await
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &core))
        {
            return;
        }
        let result = refresh_auxiliary(&core, &account).await;
        drop(job);
        match result {
            Ok(()) => {
                emit_account_data(&app, account.id, "auxiliary");
            }
            Err(error) => {
                tracing::warn!(account_id=account.id, message=%error.safe_message(),"запись сохранена, обновить список не удалось");
                if confirmed {
                    let _ = app.emit("truemail-aux-write-sync-warning", account.id);
                }
            }
        }
    });
}

#[tauri::command]
pub async fn create_event(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: i64,
    calendar_id: i64,
    input: EventInput,
    request_key: Option<String>,
    retry_uncertain: Option<bool>,
) -> CmdResult<()> {
    let core = core(&state).await?;
    let account = account_by_id(&core, account_id).await?;
    let calendar: (i64, String) =
        sqlx::query_as("SELECT account_id, url FROM calendars WHERE id=?")
            .bind(calendar_id)
            .fetch_one(&core.db.pool)
            .await
            .map_err(truemail_core::Error::from)?;
    if calendar.0 != account_id {
        return Err(ApiError {
            message: "Календарь принадлежит другому аккаунту".into(),
        });
    }
    // Через AccountManager, а не свободной функцией: для Exchange нужны
    // ews_url и username из аккаунта, которых у свободной функции нет.
    let signature =
        serde_json::to_string(&(calendar_id, &input)).map_err(truemail_core::Error::from)?;
    let AuxiliaryCreation::Save { key } = claim_auxiliary_creation(
        &core,
        account_id,
        "event",
        request_key.as_deref(),
        &signature,
        retry_uncertain.unwrap_or_default(),
    )
    .await?
    else {
        return Ok(());
    };
    let result = core
        .accounts
        .write_event(
            &account,
            &calendar.1,
            RemoteObject {
                uid: key.as_deref(),
                remote_url: None,
                etag: None,
                calendar_snapshot: None,
            },
            &input,
        )
        .await;
    let recorded =
        record_auxiliary_creation(&core, account_id, "event", key.as_deref(), result).await;
    refresh_auxiliary_after_write(app, &state, core, account, recorded.is_ok());
    recorded
}

#[tauri::command]
pub async fn update_event(
    app: AppHandle,
    state: State<'_, AppState>,
    event_id: i64,
    input: EventInput,
    expected_version: Option<String>,
) -> CmdResult<()> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let row: (
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT c.account_id, c.url, e.uid, e.remote_url, e.etag, e.ical_ref
         FROM events e JOIN calendars c ON c.id=e.calendar_id WHERE e.id=?",
    )
    .bind(event_id)
    .fetch_optional(&core.db.pool)
    .await
    .map_err(truemail_core::Error::from)?
    .ok_or(truemail_core::Error::EditConflict)?;
    let edit_version = truemail_core::storage::repo::event_edit_version(
        row.4.as_deref(),
        row.3.as_deref(),
        row.5.as_deref(),
    );
    truemail_core::account::verify_edit_version(
        expected_version.as_deref(),
        edit_version.as_deref(),
    )?;
    let snapshot = match (row.4.as_deref(), row.5.as_deref()) {
        (None, Some(reference)) => Some(core.db.read_event_snapshot(reference).await?),
        _ => None,
    };
    let account = account_by_id(&core, row.0).await?;
    // Через AccountManager, а не свободной функцией: для Exchange нужны
    // ews_url и username из аккаунта, которых у свободной функции нет.
    core.accounts
        .write_event(
            &account,
            &row.1,
            RemoteObject {
                uid: row.2.as_deref(),
                remote_url: row.3.as_deref(),
                etag: row.4.as_deref(),
                calendar_snapshot: snapshot.as_deref(),
            },
            &input,
        )
        .await
        .map_err(auxiliary_update_error)?;
    refresh_auxiliary_after_write(app, &state, core, account, true);
    Ok(())
}

#[tauri::command]
pub async fn delete_event(
    app: AppHandle,
    state: State<'_, AppState>,
    event_id: i64,
) -> CmdResult<()> {
    let core = core(&state).await?;
    let row: (i64, String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT c.account_id, c.url, e.remote_url, e.etag,e.recurrence_id
         FROM events e JOIN calendars c ON c.id=e.calendar_id WHERE e.id=?",
    )
    .bind(event_id)
    .fetch_one(&core.db.pool)
    .await
    .map_err(truemail_core::Error::from)?;
    let account = account_by_id(&core, row.0).await?;
    if row.4.is_some() && !matches!(account.provider, Provider::Gmail | Provider::Exchange) {
        return Err(api_error(
            "Отдельная встреча находится в общей записи серии. Управляйте исключениями из формы серии",
        ));
    }
    let remote_url = row.2.as_deref().ok_or_else(|| ApiError {
        message: "У события нет серверного идентификатора".into(),
    })?;
    // Через AccountManager, а не свободной функцией: для Exchange нужны
    // ews_url и username из аккаунта, которых у свободной функции нет.
    core.accounts
        .delete_event(&account, &row.1, remote_url, row.3.as_deref())
        .await?;
    refresh_auxiliary_after_write(app, &state, core, account, true);
    Ok(())
}

/// Ответить на приглашение: "accepted" | "declined" | "tentative". Точка
/// входа, которую вызывает и карточка своего уведомления (notify.js), и
/// кнопки в деталях события в календаре (smart-rules.js) - вся логика
/// ветвления по провайдеру уже в core.accounts.respond_to_event (см.
/// crates/core/src/account/mod.rs), здесь только поднимаем контекст из БД
/// и сразу же локально обновляем PARTSTAT, чтобы UI не ждал следующей
/// синхронизации.
#[tauri::command]
pub async fn respond_to_event(
    app: AppHandle,
    state: State<'_, AppState>,
    event_id: i64,
    response: String,
) -> CmdResult<()> {
    let core = core(&state).await?;
    let response = RsvpResponse::parse(&response).ok_or_else(|| ApiError {
        message: "неизвестный вариант ответа на приглашение".into(),
    })?;
    let context = core
        .db
        .event_for_response(event_id)
        .await?
        .ok_or_else(|| ApiError {
            message: "Событие не найдено".into(),
        })?;
    let account = account_by_id(&core, context.account_id).await?;
    let (_, needs_response) = resolve_my_attendance(
        &context.event.attendees,
        context.event.organizer.as_deref(),
        &account.email,
    );
    if !needs_response {
        return Err(ApiError {
            message: "Ответ на это событие не требуется".into(),
        });
    }
    core.accounts
        .respond_to_event(
            &account,
            &context.calendar_source,
            RemoteObject {
                uid: context.event.uid.as_deref(),
                remote_url: context.remote_url.as_deref(),
                etag: context.etag.as_deref(),
                calendar_snapshot: None,
            },
            &context.event,
            response,
        )
        .await?;
    core.db
        .update_own_partstat(event_id, &account.email, response.partstat())
        .await?;
    emit_account_data(&app, account.id, "auxiliary");
    Ok(())
}

#[tauri::command]
pub async fn create_contact(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: i64,
    input: ContactInput,
    request_key: Option<String>,
    retry_uncertain: Option<bool>,
) -> CmdResult<()> {
    let core = core(&state).await?;
    let account = account_by_id(&core, account_id).await?;
    let signature = serde_json::to_string(&input).map_err(truemail_core::Error::from)?;
    if !(account.provider == Provider::Gmail || is_dav_capable(&account)) {
        let AuxiliaryCreation::Save { key } = claim_auxiliary_creation(
            &core,
            account_id,
            "contact",
            request_key.as_deref(),
            &signature,
            retry_uncertain.unwrap_or_default(),
        )
        .await?
        else {
            return Ok(());
        };
        let saved = core
            .db
            .save_local_contact(account_id, None, &input, None)
            .await
            .map(|_| ());
        record_auxiliary_creation(&core, account_id, "contact", key.as_deref(), saved).await?;
        emit_account_data(&app, account_id, "auxiliary");
        return Ok(());
    }
    let stored_collection: Option<(String,)> = sqlx::query_as(
        "SELECT url FROM auxiliary_collections WHERE account_id=? AND kind='carddav' LIMIT 1",
    )
    .bind(account_id)
    .fetch_optional(&core.db.pool)
    .await
    .map_err(truemail_core::Error::from)?;
    let collection = if let Some(row) = stored_collection {
        Some(row.0)
    } else {
        // Совместимость с базой, которая ещё не успела пройти новую DAV-синхронизацию.
        let remote_sample: Option<(String,)> = sqlx::query_as(
            "SELECT remote_url FROM contacts WHERE account_id=? AND remote_url LIKE 'http%' LIMIT 1",
        )
        .bind(account_id)
        .fetch_optional(&core.db.pool)
        .await
        .map_err(truemail_core::Error::from)?;
        remote_sample
            .as_ref()
            .and_then(|row| url::Url::parse(&row.0).ok())
            .and_then(|url| url.join(".").ok())
            .map(String::from)
    };
    // Через AccountManager, а не свободной функцией: для Exchange нужны
    // ews_url и username из аккаунта, которых у свободной функции нет.
    if collection.is_none() && !matches!(account.provider, Provider::Gmail | Provider::Exchange) {
        return Err(api_error("Сначала синхронизируйте адресную книгу"));
    }
    let AuxiliaryCreation::Save { key } = claim_auxiliary_creation(
        &core,
        account_id,
        "contact",
        request_key.as_deref(),
        &signature,
        retry_uncertain.unwrap_or_default(),
    )
    .await?
    else {
        return Ok(());
    };
    let result = core
        .accounts
        .write_contact(
            &account,
            collection.as_deref(),
            RemoteObject {
                uid: key.as_deref(),
                remote_url: None,
                etag: None,
                calendar_snapshot: None,
            },
            &input,
        )
        .await;
    let recorded =
        record_auxiliary_creation(&core, account_id, "contact", key.as_deref(), result).await;
    refresh_auxiliary_after_write(app, &state, core, account, recorded.is_ok());
    recorded
}

#[tauri::command]
pub async fn update_contact(
    app: AppHandle,
    state: State<'_, AppState>,
    contact_id: i64,
    input: ContactInput,
    expected_version: Option<String>,
) -> CmdResult<()> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let row: (i64, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT account_id, uid, remote_url, etag FROM contacts WHERE id=? AND hidden=0",
    )
    .bind(contact_id)
    .fetch_optional(&core.db.pool)
    .await
    .map_err(truemail_core::Error::from)?
    .ok_or(truemail_core::Error::EditConflict)?;
    let account = account_by_id(&core, row.0).await?;
    if row.2.is_none() {
        core.db
            .save_local_contact(
                account.id,
                Some(contact_id),
                &input,
                expected_version.as_deref(),
            )
            .await?;
        emit_account_data(&app, account.id, "auxiliary");
        return Ok(());
    }
    truemail_core::account::verify_edit_version(expected_version.as_deref(), row.3.as_deref())?;
    // Через AccountManager, а не свободной функцией: для Exchange нужны
    // ews_url и username из аккаунта, которых у свободной функции нет.
    core.accounts
        .write_contact(
            &account,
            None,
            RemoteObject {
                uid: row.1.as_deref(),
                remote_url: row.2.as_deref(),
                etag: expected_version.as_deref(),
                calendar_snapshot: None,
            },
            &input,
        )
        .await
        .map_err(auxiliary_update_error)?;
    refresh_auxiliary_after_write(app, &state, core, account, true);
    Ok(())
}

fn auxiliary_update_error(error: truemail_core::Error) -> ApiError {
    if matches!(error.response_code(), Some(409 | 412)) {
        truemail_core::Error::EditConflict.into()
    } else {
        error.into()
    }
}

#[tauri::command]
pub async fn delete_contact(
    app: AppHandle,
    state: State<'_, AppState>,
    contact_id: i64,
) -> CmdResult<()> {
    let core = core(&state).await?;
    let row: (i64, Option<String>, Option<String>) =
        sqlx::query_as("SELECT account_id, remote_url, etag FROM contacts WHERE id=?")
            .bind(contact_id)
            .fetch_one(&core.db.pool)
            .await
            .map_err(truemail_core::Error::from)?;
    let account = account_by_id(&core, row.0).await?;
    let Some(remote_url) = row.1.as_deref() else {
        core.db.hide_local_contact(contact_id).await?;
        emit_account_data(&app, account.id, "auxiliary");
        return Ok(());
    };
    // Через AccountManager, а не свободной функцией: для Exchange нужны
    // ews_url и username из аккаунта, которых у свободной функции нет.
    core.accounts
        .delete_contact(&account, remote_url, row.2.as_deref())
        .await?;
    refresh_auxiliary_after_write(app, &state, core, account, true);
    Ok(())
}

fn dir_size(path: &std::path::Path) -> u64 {
    std::fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dir_size(&path),
                Ok(kind) if kind.is_file() => entry.metadata().map(|m| m.len()).unwrap_or(0),
                _ => 0,
            }
        })
        .sum()
}

#[tauri::command]
pub async fn storage_status(state: State<'_, AppState>) -> CmdResult<StorageStatus> {
    let _ = core(&state).await?;
    let data_dir = truemail_core::crypto::load_data_dir()?.unwrap_or_else(super::default_data_dir);
    tokio::task::spawn_blocking(move || {
        let database_bytes = ["truemail.db", "truemail.db-wal", "truemail.db-shm"]
            .iter()
            .map(|name| {
                std::fs::metadata(data_dir.join(name))
                    .map(|m| m.len())
                    .unwrap_or(0)
            })
            .sum();
        let blob_bytes = dir_size(&data_dir.join("blobs"));
        StorageStatus {
            data_dir: data_dir.to_string_lossy().into_owned(),
            total_bytes: database_bytes + blob_bytes,
            database_bytes,
            blob_bytes,
        }
    })
    .await
    .map_err(|error| api_error(format!("не удалось измерить размер хранилища: {error}")))
}

fn copy_dir(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            std::fs::copy(from, to)?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn move_storage(
    app: AppHandle,
    state: State<'_, AppState>,
    target: String,
) -> CmdResult<()> {
    let _guards = lock_storage_maintenance(&state).await?;
    let source = truemail_core::crypto::load_data_dir()?.unwrap_or_else(super::default_data_dir);
    let target = PathBuf::from(target.trim());
    if !target.is_absolute() || target == source {
        return Err(ApiError {
            message: "Выберите другую полную папку".into(),
        });
    }
    std::fs::create_dir_all(&target).map_err(|e| ApiError {
        message: format!("Не удалось создать папку: {e}"),
    })?;
    let resolved_source = source.canonicalize().map_err(truemail_core::Error::from)?;
    let resolved_target = target.canonicalize().map_err(truemail_core::Error::from)?;
    if resolved_target.starts_with(&resolved_source) {
        return Err(api_error("Выберите папку вне исходного хранилища"));
    }
    ensure_archive_destination_empty(&target).map_err(|error| api_error(error.to_string()))?;
    let current = core(&state).await?;
    let sending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM outbox_ops WHERE status='processing' AND op_kind IN ('send','append_sent'))",
    ).fetch_one(&current.db.pool).await.map_err(truemail_core::Error::from)?;
    if sending {
        return Err(api_error(
            "Дождитесь завершения отправки писем и повторите перенос",
        ));
    }
    let api = prepare_api_for_storage_move(&state).await?;
    let old_core = state.core.write().await.take().ok_or_else(|| ApiError {
        message: "Хранилище ещё не создано".into(),
    })?;
    // Порядок важен. wal_checkpoint(TRUNCATE) требует, чтобы читателей не было:
    // сначала закрываем пул чтения, только потом сливаем WAL в основной файл.
    old_core.db.pool.close().await;
    let checkpoint = sqlx::query_as::<_, (i64, i64, i64)>("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(&old_core.db.write_pool)
        .await;
    // Файл БД копируется дальше: writer тоже должен отпустить его, иначе на
    // Windows копирование упрётся в удерживаемый соединением файл.
    old_core.db.write_pool.close().await;
    if !matches!(checkpoint, Ok((0, _, _))) {
        let reason = checkpoint
            .err()
            .map_or_else(|| "база занята".to_owned(), |error| error.to_string());
        return Err(restore_storage_after_error(
            &app,
            &state,
            &source,
            api,
            api_error(format!("Не удалось завершить запись в базу: {reason}")),
        )
        .await);
    }
    let copy_source = source.clone();
    let copy_target = target.clone();
    let copy_result =
        tokio::task::spawn_blocking(move || copy_storage_for_move(&copy_source, &copy_target))
            .await
            .map_err(|error| api_error(format!("Копирование хранилища прервано: {error}")))
            .and_then(|result| {
                result.map_err(|error| {
                    api_error(format!("Не удалось скопировать хранилище: {error}"))
                })
            });
    let copy = match copy_result {
        Ok(copy) => copy,
        Err(error) => {
            return Err(restore_storage_after_error(&app, &state, &source, api, error).await);
        }
    };
    let replacement = match Core::bootstrap(target.clone()).await {
        Ok(core) => Arc::new(core),
        Err(error) => {
            let _ = tokio::task::spawn_blocking(move || drop(copy)).await;
            // Источник не удалялся: восстанавливаем рабочее ядро на прежнем
            // пути и возвращаем понятную ошибку вместо полурабочего состояния.
            return Err(restore_storage_after_error(
                &app,
                &state,
                &source,
                api,
                api_error(format!("Копия не прошла проверку: {error}")),
            )
            .await);
        }
    };
    if let Err(error) = truemail_core::crypto::store_data_dir(&target) {
        replacement.db.close().await;
        let _ = tokio::task::spawn_blocking(move || drop(copy)).await;
        return Err(restore_storage_after_error(&app, &state, &source, api, error.into()).await);
    }
    copy.keep();
    publish_moved_storage(&state, replacement, api).await;
    restart_storage_tasks(&app, &state, &target).await;
    Ok(())
}

struct StorageMoveCopy(Option<PathBuf>);

impl StorageMoveCopy {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for StorageMoveCopy {
    fn drop(&mut self) {
        let Some(target) = self.0.take() else {
            return;
        };
        for result in INSTALLATION_DATABASE_FILES
            .iter()
            .map(|name| std::fs::remove_file(target.join(name)))
            .chain(std::iter::once_with(|| {
                std::fs::remove_dir_all(target.join("blobs"))
            }))
        {
            if let Err(error) = result
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "не удалось удалить копию после неудачного переноса");
            }
        }
    }
}

fn copy_storage_for_move(
    source: &std::path::Path,
    target: &std::path::Path,
) -> std::io::Result<StorageMoveCopy> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staging = target.join(format!(".truemail-transfer-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&staging)?;
    let result = (|| {
        std::fs::copy(source.join("truemail.db"), staging.join("truemail.db"))?;
        let has_blobs = source.join("blobs").exists();
        if has_blobs {
            copy_dir(&source.join("blobs"), &staging.join("blobs"))?;
        }
        ensure_archive_destination_empty(target)?;
        if has_blobs {
            std::fs::rename(staging.join("blobs"), target.join("blobs"))?;
        }
        if let Err(error) = std::fs::rename(staging.join("truemail.db"), target.join("truemail.db"))
        {
            if has_blobs {
                let _ = std::fs::rename(target.join("blobs"), staging.join("blobs"));
            }
            return Err(error);
        }
        Ok(())
    })();
    // Здесь находится только каталог, созданный этой попыткой. Источник и
    // существующие файлы, выбранные пользователем, эта очистка не трогает.
    let _ = std::fs::remove_dir_all(&staging);
    result.map(|()| StorageMoveCopy(Some(target.to_path_buf())))
}

async fn restore_storage_after_error(
    app: &AppHandle,
    state: &AppState,
    source: &std::path::Path,
    api: Option<truemail_core::api::PreparedApiServer>,
    error: ApiError,
) -> ApiError {
    match Core::bootstrap(source.to_path_buf()).await {
        Ok(restored) => {
            publish_moved_storage(state, Arc::new(restored), api).await;
            restart_storage_tasks(app, state, source).await;
            error
        }
        Err(restore) => api_error(format!(
            "{}; исходное хранилище не открылось: {restore}",
            error.safe_message()
        )),
    }
}

async fn publish_moved_storage(
    state: &AppState,
    core: Arc<Core>,
    api: Option<truemail_core::api::PreparedApiServer>,
) {
    *state.core.write().await = Some(core.clone());
    if let Some(api) = api {
        *state.api_server.lock().await = Some(api.start(core));
    }
}

async fn prepare_api_for_storage_move(
    state: &AppState,
) -> CmdResult<Option<truemail_core::api::PreparedApiServer>> {
    let mut server = state.api_server.lock().await;
    let Some(running) = server.as_ref() else {
        return Ok(None);
    };
    let reserved = running.reserve_for_storage_move()?;
    stop_running_api(&mut server).await;
    Ok(Some(reserved))
}

async fn restart_storage_tasks(app: &AppHandle, state: &AppState, path: &std::path::Path) {
    state
        .generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state.watching.lock().await.clear();
    let _ = app.emit(
        "truemail-storage-moved",
        path.to_string_lossy().into_owned(),
    );
    schedule_start_realtime(app);
}

#[tauri::command]
pub async fn open_data_dir(state: State<'_, AppState>) -> CmdResult<()> {
    let _ = core(&state).await?;
    let path = truemail_core::crypto::load_data_dir()?.unwrap_or_else(super::default_data_dir);
    #[cfg(target_os = "windows")]
    std::process::Command::new("explorer.exe")
        .arg(&path)
        .spawn()
        .map_err(|e| ApiError {
            message: format!("Не удалось открыть проводник: {e}"),
        })?;
    #[cfg(target_os = "macos")]
    std::process::Command::new("open")
        .arg(&path)
        .spawn()
        .map_err(|e| ApiError {
            message: format!("Не удалось открыть Finder: {e}"),
        })?;
    #[cfg(all(unix, not(target_os = "macos")))]
    std::process::Command::new("xdg-open")
        .arg(&path)
        .spawn()
        .map_err(|e| ApiError {
            message: format!("Не удалось открыть папку: {e}"),
        })?;
    Ok(())
}

#[tauri::command]
pub async fn clear_local_data(state: State<'_, AppState>, scope: String) -> CmdResult<()> {
    let _guards = lock_storage_maintenance(&state).await?;
    core(&state).await?.db.clear_cached_mail(&scope).await?;
    Ok(())
}

struct StorageMaintenance<'a> {
    _mail: tokio::sync::MutexGuard<'a, HashSet<AccountJobKey>>,
    _aux: tokio::sync::MutexGuard<'a, HashSet<AccountJobKey>>,
    _outbox: tokio::sync::RwLockWriteGuard<'a, ()>,
    _storage: tokio::sync::RwLockWriteGuard<'a, ()>,
}

async fn lock_storage_maintenance(state: &AppState) -> CmdResult<StorageMaintenance<'_>> {
    let busy = || ApiError {
        message: "Дождитесь окончания синхронизации и отправки писем, затем повторите действие"
            .into(),
    };
    let mail = state.syncing.lock().await;
    let aux = state.syncing_aux.lock().await;
    if !mail.is_empty() || !aux.is_empty() {
        return Err(busy());
    }
    let outbox = state.outbox_work.try_write().map_err(|_| busy())?;
    let storage = state.storage_work.try_write().map_err(|_| busy())?;
    Ok(StorageMaintenance {
        _mail: mail,
        _aux: aux,
        _outbox: outbox,
        _storage: storage,
    })
}

fn settle_deferred_mail_status(app: &AppHandle, account_id: i64) {
    let _ = app.emit(
        "truemail-sync-state",
        serde_json::json!({"account_id": account_id, "scope": "mail", "status": "idle"}),
    );
}

fn emit_account_data<R: tauri::Runtime>(app: &AppHandle<R>, account_id: i64, scope: &str) {
    let _ = app.emit(
        "truemail-data-changed",
        serde_json::json!({"account_id": account_id, "scope": scope}),
    );
}

fn schedule_body_prefetch<R: tauri::Runtime>(app: &AppHandle<R>, core: Arc<Core>, account_id: i64) {
    let app = app.clone();
    tokio::spawn(async move {
        let state: State<'_, AppState> = app.state();
        let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
        let key = (generation, account_id);
        let Some(_job) = AccountJob::start(&state.body_prefetch_jobs, key).await else {
            return;
        };
        let result = run_body_prefetch(&app, &state, &core, key).await;
        if let Err(error) = result {
            tracing::debug!(
                account_id,
                error_kind = error.code(),
                "фоновая догрузка тел писем отложена"
            );
        }
    });
}

async fn run_body_prefetch<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    core: &Arc<Core>,
    (generation, account_id): (u64, i64),
) -> truemail_core::Result<()> {
    loop {
        {
            let Ok(_storage) = state.storage_work.try_read() else {
                return Ok(());
            };
            if state.quitting.load(std::sync::atomic::Ordering::SeqCst)
                || generation != state.generation.load(std::sync::atomic::Ordering::SeqCst)
                || !state
                    .core
                    .read()
                    .await
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, core))
            {
                return Ok(());
            }
            let Some(account) = core
                .db
                .list_accounts()
                .await?
                .into_iter()
                .find(|account| account.id == account_id && account.enabled)
            else {
                return Ok(());
            };
            let batch = core.accounts.prefetch_missing_bodies(&account).await?;
            if batch.fetched == 0 {
                return Ok(());
            }
            let _ = app.emit("truemail-cache-progress", account_id);
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

#[tauri::command]
pub async fn refresh_mail_account(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: i64,
    folder_id: Option<i64>,
) -> CmdResult<bool> {
    enqueue_mail_refresh(app, &state, account_id, folder_id, false).await;
    Ok(true)
}

async fn enqueue_mail_refresh<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: &AppState,
    account_id: i64,
    folder_id: Option<i64>,
    policy_changed: bool,
) {
    let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
    let start = {
        let mut pending = state.manual_mail_refresh.lock().await;
        let folders = pending.entry((generation, account_id)).or_default();
        let start = folders.is_empty();
        if !folders
            .iter()
            .skip(usize::from(policy_changed))
            .any(|pending| *pending == folder_id)
        {
            folders.push_back(folder_id);
        }
        start
    };
    if start {
        let job = ManualRefreshJob {
            pending: state.manual_mail_refresh.clone(),
            key: (generation, account_id),
            done: false,
        };
        tokio::spawn(run_mail_refresh(app, job));
    }
}

async fn run_mail_refresh<R: tauri::Runtime>(app: AppHandle<R>, mut job: ManualRefreshJob) {
    let state: State<'_, AppState> = app.state();
    let key = job.key;
    let (generation, account_id) = key;
    loop {
        let _storage = state.storage_work.read().await;
        if state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
            return;
        }
        let Some(folder_id) = state
            .manual_mail_refresh
            .lock()
            .await
            .get(&key)
            .and_then(VecDeque::front)
            .copied()
        else {
            return;
        };
        let result = refresh_mail_folder(&state, account_id, folder_id).await;
        let finished_at = chrono::Utc::now().timestamp_millis();
        let mut pending = state.manual_mail_refresh.lock().await;
        let folders = pending
            .get_mut(&key)
            .expect("mail refresh worker owns the queue");
        folders.pop_front();
        let done = folders.is_empty();
        if done {
            pending.remove(&key);
            job.done = true;
        }
        // Отправить итог прежде, чем команда примет новый запрос этой пары.
        match result {
            Ok((warnings, jmap_catchup)) => {
                if let Ok(core) = core(&state).await {
                    if jmap_catchup && done {
                        schedule_jmap_catchup(&app, core.clone(), account_id, generation);
                    }
                    schedule_body_prefetch(&app, core, account_id);
                }
                emit_account_data(&app, account_id, "mail");
                let _ = app.emit(
                    "truemail-mail-refresh-finished",
                    serde_json::json!({
                        "account_id": account_id, "folder_id": folder_id, "warnings": warnings,
                        "finished_at": finished_at
                    }),
                );
            }
            Err(error) => {
                let _ = app.emit(
                    "truemail-mail-refresh-finished",
                    serde_json::json!({
                        "account_id": account_id, "folder_id": folder_id, "error": error,
                        "finished_at": finished_at
                    }),
                );
            }
        }
        if done {
            return;
        }
    }
}

async fn refresh_mail_folder(
    state: &AppState,
    account_id: i64,
    folder_id: Option<i64>,
) -> CmdResult<(Vec<truemail_core::account::SyncWarning>, bool)> {
    let core = core(state).await?;
    let account = core
        .db
        .list_accounts()
        .await?
        .into_iter()
        .find(|account| account.id == account_id && account.enabled)
        .ok_or_else(|| api_error("Почтовый ящик недоступен"))?;
    let folder = match folder_id {
        Some(id) => Some(core.db.folder(id).await?),
        None => None,
    };
    if folder
        .as_ref()
        .is_some_and(|folder| folder.account_id != account_id)
    {
        return Err(api_error("Папка не принадлежит этому почтовому ящику"));
    }
    let result = core
        .accounts
        .refresh_mail_account(
            &account,
            folder.as_ref().map(|folder| folder.remote_path.as_str()),
        )
        .await;
    if result.is_ok() {
        reset_mail_failures(&state.mail_failures, account_id).await;
    }
    if let Err(error) = core
        .db
        .record_mail_sync_outcome(account_id, &MailSyncOutcome::from_result(&result))
        .await
    {
        tracing::warn!(account_id, %error, "не удалось сохранить результат ручной проверки почты");
    }
    Ok((
        result?.warnings,
        account.backend_kind == BackendKind::Jmap && folder_id.is_some(),
    ))
}

fn schedule_jmap_catchup<R: tauri::Runtime>(
    app: &AppHandle<R>,
    core: Arc<Core>,
    account_id: i64,
    generation: u64,
) {
    let app = app.clone();
    tokio::spawn(async move {
        let state: State<'_, AppState> = app.state();
        let _storage = state.storage_work.read().await;
        if state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
            return;
        }
        let Ok(account) = account_by_id(&core, account_id).await else {
            return;
        };
        if !account.enabled || account.backend_kind != BackendKind::Jmap {
            return;
        }
        let Some(_job) = AccountJob::start(&state.syncing, (generation, account_id)).await else {
            return;
        };
        let result = core.accounts.sync_mail_account(&account).await;
        if !matches!(result, Err(truemail_core::Error::AccountWorkBusy)) {
            let _ = core
                .db
                .record_mail_sync_outcome(account.id, &MailSyncOutcome::from_result(&result))
                .await;
            emit_account_data(&app, account.id, "mail");
        }
    });
}

#[tauri::command]
pub async fn sync_accounts(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
    for account in core.db.list_accounts().await? {
        if !account.enabled
            || state
                .manual_mail_refresh
                .lock()
                .await
                .contains_key(&(generation, account.id))
        {
            continue;
        }
        let Some(job) = AccountJob::start(&state.syncing, (generation, account.id)).await else {
            continue;
        };
        let sync_core = core.clone();
        let sync_app = app.clone();
        let sync_notified = state.notified_messages.clone();
        let sync_mail_failures = state.mail_failures.clone();
        let _ = app.emit(
            "truemail-sync-state",
            serde_json::json!({"account_id": account.id, "scope": "mail", "status": "syncing"}),
        );
        tokio::spawn(async move {
            let running = sync_app.state::<AppState>();
            let _storage = running.storage_work.read().await;
            if running.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
                return;
            }
            tracing::info!(account = %truemail_core::logging::mask_email(&account.email), provider = ?account.provider, "mail-sync начат");
            if account.provider == truemail_core::model::Provider::Exchange {
                match sync_core.accounts.sync_mail_inbox_delta(&account).await {
                    Ok(result) => {
                        tracing::info!(
                            account = %truemail_core::logging::mask_email(&account.email),
                            messages = result.downloaded,
                            new_messages = result.new_messages,
                            "Exchange: свежие входящие загружены"
                        );
                        emit_account_data(&sync_app, account.id, "mail");
                        notify_new_mail(
                            &sync_app,
                            &sync_core,
                            &account,
                            notification_ids(&result),
                            "exchange-mail-sync",
                            &sync_notified,
                        )
                        .await;
                    }
                    Err(truemail_core::Error::AccountWorkBusy) => {}
                    Err(error) => {
                        tracing::warn!(account = %truemail_core::logging::mask_email(&account.email), %error, "Exchange: быстрые входящие не загрузились");
                    }
                }
            }
            let mail = sync_core.accounts.sync_mail_account(&account).await;
            if matches!(mail, Err(truemail_core::Error::AccountWorkBusy)) {
                drop(job);
                settle_deferred_mail_status(&sync_app, account.id);
                return;
            }
            let mail_finished_at = chrono::Utc::now().timestamp_millis();
            // Постоянное состояние пишем по фактическому исходу sync_mail_account,
            // а не по итоговому статусу события ниже - они расходятся при
            // частичном исходе цикла, когда почта не синхронизировалась, а
            // календарь и контакты - да (mail-sync-visible-state.md, S-013).
            if let Err(error) = sync_core
                .db
                .record_mail_sync_outcome(account.id, &MailSyncOutcome::from_result(&mail))
                .await
            {
                tracing::warn!(account = %truemail_core::logging::mask_email(&account.email), %error, "не удалось сохранить состояние синхронизации почты");
            }
            let succeeded = mail.is_ok();
            let attempted_at = chrono::Utc::now().to_rfc3339();
            let mut state = match mail {
                Ok(result) => {
                    reset_mail_failures(&sync_mail_failures, account.id).await;
                    let warnings =
                        sync_warning_values(&account, "mail", &result.warnings, &attempted_at);
                    serde_json::json!({"account_id": account.id, "scope": "mail", "status": "ready", "all_mail_folders": true, "warnings": warnings, "retries_exhausted": false})
                }
                Err(error) => {
                    let safe_error =
                        truemail_core::error::sanitize_error_message(&error.to_string());
                    tracing::warn!(account_id = account.id, error_kind = error.code(), error = %safe_error, "синхронизация почты отложена");
                    let retries_exhausted = note_mail_failure(
                        &sync_mail_failures,
                        account.id,
                        mail_failure_threshold(&sync_core),
                    )
                    .await;
                    account_sync_error_state(&account, "mail", "error", &error, retries_exhausted)
                }
            };
            state["mail_finished_at"] = mail_finished_at.into();
            let _ = sync_app.emit("truemail-sync-state", state);
            drop(job);
            emit_account_data(&sync_app, account.id, "mail");
            if succeeded {
                schedule_body_prefetch(&sync_app, sync_core, account.id);
            }
        });
    }
    Ok(())
}

/// Периодически обновляет календари, контакты и задачи отдельно от почты.
#[tauri::command]
pub async fn sync_auxiliary_accounts(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    for account in core.db.list_accounts().await? {
        spawn_auxiliary_account(&app, &state, &core, account).await;
    }
    Ok(())
}

async fn spawn_auxiliary_account(
    app: &AppHandle,
    state: &AppState,
    core: &Arc<Core>,
    account: Account,
) {
    if !account.enabled
        || !(matches!(account.provider, Provider::Gmail | Provider::Exchange)
            || is_dav_capable(&account))
    {
        return;
    }
    let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
    let Some(job) = AccountJob::start(&state.syncing_aux, (generation, account.id)).await else {
        return;
    };
    let sync_core = core.clone();
    let sync_app = app.clone();
    let sync_calendar_notified = state.notified_calendar_changes.clone();
    let _ = app.emit(
        "truemail-sync-state",
        serde_json::json!({"account_id": account.id, "scope": "auxiliary", "status": "syncing"}),
    );
    tokio::spawn(async move {
        let running = sync_app.state::<AppState>();
        let _storage = running.storage_work.read().await;
        if running.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
            return;
        }
        tracing::info!(account = %truemail_core::logging::mask_email(&account.email), provider = ?account.provider, "aux-sync начат");
        let sync_result = sync_core.accounts.sync_auxiliary_account(&account).await;
        let auxiliary_finished_at = chrono::Utc::now().timestamp_millis();
        let mut state = match sync_result {
            Ok(aux) => {
                if !aux.changes.is_empty() {
                    tracing::debug!(account = %truemail_core::logging::mask_email(&account.email), changes = aux.changes.len(), "обнаружены изменения календаря");
                    notify_calendar_changes(
                        &sync_app,
                        &sync_core,
                        &account,
                        &aux.changes,
                        "aux-sync",
                        &sync_calendar_notified,
                    )
                    .await;
                }
                tracing::info!(account = %truemail_core::logging::mask_email(&account.email), calendars = aux.calendars, events = aux.events, contacts = aux.contacts, "календари, задачи и контакты обновлены");
                serde_json::json!({"account_id": account.id, "scope": "auxiliary", "status": "ready", "calendars": aux.calendars, "events": aux.events, "contacts": aux.contacts})
            }
            Err(error) => {
                let safe_error = truemail_core::error::sanitize_error_message(&error.to_string());
                tracing::error!(account = %truemail_core::logging::mask_email(&account.email), error_kind = error.code(), error = %safe_error, "синхронизация календаря, задач и контактов не удалась");
                account_sync_error_state(&account, "auxiliary", "error", &error, true)
            }
        };
        state["auxiliary_finished_at"] = auxiliary_finished_at.into();
        let _ = sync_app.emit("truemail-sync-state", state);
        drop(job);
        emit_account_data(&sync_app, account.id, "auxiliary");
    });
}

pub(crate) fn schedule_start_realtime(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        if state.core.read().await.is_none() {
            return;
        }
        let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
        let Some(_job) = AccountJob::start(&state.realtime_start_jobs, (generation, 0)).await
        else {
            return;
        };
        let mut delay = std::time::Duration::from_secs(2);
        while state.generation.load(std::sync::atomic::Ordering::SeqCst) == generation {
            match start_realtime(app.clone(), app.state()).await {
                Ok(()) => return,
                Err(error) if delay.as_secs() == 2 => {
                    tracing::warn!(error = %error.safe_message(), "фоновый запуск почты будет повторён");
                }
                Err(_) => {}
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(std::time::Duration::from_secs(30));
        }
    });
}

/// Запускает проверку почты и обработчики очереди по одному разу на ящик.
pub async fn start_realtime(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
    if state
        .maintenance_generation
        .load(std::sync::atomic::Ordering::SeqCst)
        != generation
        && let Some(job) = AccountJob::start(&state.maintenance_jobs, (generation, 0)).await
    {
        let maintenance_core = core.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let _job = job;
            let state: State<'_, AppState> = app.state();
            let _storage = state.storage_work.read().await;
            if state
                .maintenance_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                == generation
                || !state
                    .core
                    .read()
                    .await
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &maintenance_core))
            {
                return;
            }
            let mut completed = true;
            if let Err(error) = maintenance_core.db.resume_stage_jobs().await {
                completed = false;
                tracing::warn!(
                    error_kind = error.code(),
                    "фоновые правила будут продолжены позже"
                );
            }
            if let Err(error) = maintenance_core.accounts.prune_all_caches_on_start().await {
                completed = false;
                tracing::warn!(
                    error_kind = error.code(),
                    "обслуживание срока хранения отложено"
                );
            }
            if let Err(error) = maintenance_core.db.collect_startup_orphans().await {
                completed = false;
                tracing::warn!(error_kind = error.code(), "проверка файлов отложена");
            }
            if completed {
                state
                    .maintenance_generation
                    .store(generation, std::sync::atomic::Ordering::SeqCst);
            }
        });
    }
    // Единый фоновый цикл напоминаний о встречах (не зависит от аккаунтов почты).
    if let Some(job) = AccountJob::start(&state.reminder_jobs, (generation, 0)).await {
        let reminder_core = core.clone();
        let reminder_app = app.clone();
        tokio::spawn(async move {
            let _job = job;
            {
                let state = reminder_app.state::<AppState>();
                let _storage = state.storage_work.read().await;
                if state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
                    return;
                }
                let _ = reminder_core.db.purge_completed_message_tasks().await;
                show_missed_task_reminders(&reminder_core, &reminder_app).await;
            }
            reminders_loop(reminder_core, reminder_app, generation).await;
        });
    }
    for account in core.db.list_accounts().await? {
        if !account.enabled {
            continue;
        }
        let key = (generation, account.id);
        ensure_account_send_worker(&app, &state, &core, &account, generation).await;
        if let Some(job) = AccountJob::start(&state.action_jobs, key).await {
            spawn_account_actions(app.clone(), core.clone(), account.clone(), job);
        }
        schedule_body_prefetch(&app, core.clone(), account.id);
        let Some(watch_job) = AccountJob::start(&state.watching, key).await else {
            continue;
        };

        // Gmail работает через отдельный лёгкий REST polling. Для остальных
        // транспорт сам выбирает IDLE, короткий EWS watchdog или иной механизм
        // ожидания. Exchange SyncFolderItems остаётся инкрементальным.
        if account.provider == Provider::Gmail {
            let core = core.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let _watch_job = watch_job;
                gmail_realtime_loop(core, app, account.id, generation).await;
            });
        } else {
            let watch_core = core.clone();
            let watch_syncing = state.syncing.clone();
            let watch_app = app.clone();
            let watch_account = account.clone();
            let watch_generation = state.generation.clone();
            let watch_storage = state.storage_work.clone();
            let watch_notified = state.notified_messages.clone();
            let watch_mail_failures = state.mail_failures.clone();
            let generation = watch_generation.load(std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                let _watch_job = watch_job;
                let mut retry_delay = std::time::Duration::from_secs(2);
                loop {
                    if watch_generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
                        break;
                    }
                    let wait = watch_core
                        .accounts
                        .wait_for_mail_change(&watch_account)
                        .await;
                    let storage = watch_storage.read().await;
                    if watch_generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
                        break;
                    }
                    match wait {
                        Ok(()) => {
                            let _ = watch_app.emit("truemail-sync-state", serde_json::json!({"account_id": watch_account.id, "scope": "mail", "status": "syncing"}));
                            retry_delay = std::time::Duration::from_secs(2);
                            let job = loop {
                                if let Some(job) = AccountJob::start(
                                    &watch_syncing,
                                    (generation, watch_account.id),
                                )
                                .await
                                {
                                    break job;
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            };
                            // Exchange идёт через delta-путь напрямую, остальные транспорты -
                            // через sync_mail_inbox (тонкая обёртка над тем же delta-путём).
                            // Оба возвращают InboxSyncResult - решение об уведомлении
                            // принимается единообразно, downloaded используется только
                            // для лога, а не как признак "есть новое письмо".
                            let inbox_sync = if watch_account.provider
                                == truemail_core::model::Provider::Exchange
                            {
                                watch_core
                                    .accounts
                                    .sync_mail_inbox_delta(&watch_account)
                                    .await
                            } else {
                                watch_core.accounts.sync_mail_inbox(&watch_account).await
                            };
                            if matches!(inbox_sync, Err(truemail_core::Error::AccountWorkBusy)) {
                                drop(job);
                                settle_deferred_mail_status(&watch_app, watch_account.id);
                                continue;
                            }
                            let mail_finished_at = chrono::Utc::now().timestamp_millis();
                            // Постоянное состояние - по фактическому исходу этого
                            // прохода (mail-sync-visible-state.md, S-002, S-003);
                            // обрыв ожидания IDLE ("retrying" ниже) - отдельное
                            // переходное состояние и сюда не попадает.
                            if let Err(error) = watch_core
                                .db
                                .record_mail_sync_outcome(
                                    watch_account.id,
                                    &MailSyncOutcome::from_result(&inbox_sync),
                                )
                                .await
                            {
                                tracing::warn!(account = %truemail_core::logging::mask_email(&watch_account.email), %error, "не удалось сохранить состояние синхронизации почты");
                            }
                            // Данные меняются не на каждой итерации: IDLE
                            // переустанавливается сам примерно раз в 90 секунд, и
                            // раньше каждая такая переустановка поднимала во
                            // фронтенде полную перезагрузку данных (страница писем
                            // по каждой папке, контакты, календари) вхолостую.
                            let mail_changed;
                            let mut error_state = None;
                            match inbox_sync {
                                Ok(result) => {
                                    // Почта прошла успешно - счёт сбоев подряд
                                    // обнуляется (G1).
                                    reset_mail_failures(&watch_mail_failures, watch_account.id)
                                        .await;
                                    let ids = notification_ids(&result);
                                    mail_changed = result.changed || !ids.is_empty();
                                    if !ids.is_empty() {
                                        // Реальные новые письма логируем на info.
                                        tracing::info!(
                                            account = %truemail_core::logging::mask_email(&watch_account.email),
                                            messages = result.downloaded,
                                            new_messages = ids.len(),
                                            "почтовый транспорт: входящие обновлены"
                                        );
                                        notify_new_mail(
                                            &watch_app,
                                            &watch_core,
                                            &watch_account,
                                            ids,
                                            "mail-watch",
                                            &watch_notified,
                                        )
                                        .await;
                                    } else {
                                        // Плановая переустановка IDLE без новых писем происходит
                                        // каждые ~90с, и первый проход без базовой линии тоже
                                        // не должен шуметь - оба случая на debug.
                                        tracing::debug!(
                                            account = %truemail_core::logging::mask_email(&watch_account.email),
                                            messages = result.downloaded,
                                            had_baseline = result.had_baseline,
                                            "наблюдение переустановлено, новых писем нет"
                                        );
                                    }
                                }
                                Err(error) => {
                                    // Синхронизация не атомарна: папки, удаления
                                    // и часть писем могли уже лечь в базу до
                                    // ошибки. Считаем данные изменившимися -
                                    // лишняя перезагрузка дешевле, чем список,
                                    // застрявший до следующего удачного прохода.
                                    mail_changed = true;
                                    // Настоящий сбой почты - признак исчерпания
                                    // повторов из счётчика, а не литералом (G1).
                                    let retries_exhausted = note_mail_failure(
                                        &watch_mail_failures,
                                        watch_account.id,
                                        mail_failure_threshold(&watch_core),
                                    )
                                    .await;
                                    error_state = Some(account_sync_error_state(
                                        &watch_account,
                                        "mail",
                                        "error",
                                        &error,
                                        retries_exhausted,
                                    ));
                                    let safe_error = truemail_core::error::sanitize_error_message(
                                        &error.to_string(),
                                    );
                                    tracing::error!(
                                        account = %truemail_core::logging::mask_email(&watch_account.email),
                                        error_kind = error.code(),
                                        error = %safe_error,
                                        "не удалось дозагрузить входящие"
                                    );
                                }
                            }
                            let mut state = error_state.unwrap_or_else(|| serde_json::json!({"account_id": watch_account.id, "scope": "mail", "status": "ready"}));
                            state["mail_finished_at"] = mail_finished_at.into();
                            let _ = watch_app.emit("truemail-sync-state", state);
                            drop(job);
                            if mail_changed {
                                emit_account_data(&watch_app, watch_account.id, "mail");
                            }
                        }
                        Err(error) => {
                            let mail_finished_at = chrono::Utc::now().timestamp_millis();
                            // Разрыв простаивающего IDLE сервером/NAT (10054, close_notify,
                            // unexpected eof, connection reset) - ожидаемое поведение, а не
                            // сбой: логируем на debug, чтобы не пугать в логе. Остальные
                            // ошибки (авторизация, TLS-хендшейк и т.п.) остаются на warn.
                            let text = error.to_string();
                            let routine = text.contains("10054")
                                || text.contains("close_notify")
                                || text.contains("unexpected eof")
                                || text.contains("reset")
                                || text.contains("принудительно разорвал");
                            let safe_error = truemail_core::error::sanitize_error_message(&text);
                            if routine {
                                tracing::debug!(account = %truemail_core::logging::mask_email(&watch_account.email), error_kind = error.code(), error = %safe_error, "наблюдение за почтой переустанавливается");
                            } else {
                                tracing::warn!(account = %truemail_core::logging::mask_email(&watch_account.email), error_kind = error.code(), error = %safe_error, "наблюдение за почтой будет восстановлено");
                            }
                            // F4: обрыв ожидания IDLE (wait_for_mail_change)
                            // раньше публиковался только переходным "retrying"
                            // и не писался в постоянное состояние - отказ
                            // авторизации наблюдателя пропадал после
                            // перезапуска программы, пока не пройдёт новый
                            // успешный или неуспешный проход самой синхронизации.
                            let outcome = MailSyncOutcome::Failure {
                                message: safe_error.clone(),
                                kind: error.code().to_owned(),
                                needs_reauth: error.requires_reauth(),
                            };
                            if let Err(db_error) = watch_core
                                .db
                                .record_mail_sync_outcome(watch_account.id, &outcome)
                                .await
                            {
                                tracing::warn!(account = %truemail_core::logging::mask_email(&watch_account.email), error = %db_error, "не удалось сохранить состояние синхронизации почты");
                            }
                            // Обрыв ожидания IDLE - тоже сбой почты этого
                            // аккаунта: считаем его тем же счётчиком, что и
                            // сбои самой синхронизации (G1).
                            let retries_exhausted = note_mail_failure(
                                &watch_mail_failures,
                                watch_account.id,
                                mail_failure_threshold(&watch_core),
                            )
                            .await;
                            let mut state = account_sync_error_state(
                                &watch_account,
                                "mail",
                                "retrying",
                                &error,
                                retries_exhausted,
                            );
                            state["mail_finished_at"] = mail_finished_at.into();
                            let _ = watch_app.emit("truemail-sync-state", state);
                            drop(storage);
                            tokio::time::sleep(retry_delay).await;
                            retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(60));
                        }
                    }
                }
            });
        }
    }
    Ok(())
}

fn emit_send_settled<R: tauri::Runtime>(app: &AppHandle<R>, account_id: i64, accepted: bool) {
    let _ = app.emit(
        "truemail-send-settled",
        serde_json::json!({"account_id": account_id, "accepted": accepted}),
    );
}

pub(crate) async fn ensure_account_send_worker<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    core: &Arc<Core>,
    account: &Account,
    generation: u64,
) {
    if let Some(job) = AccountJob::start(&state.send_jobs, (generation, account.id)).await {
        spawn_account_sending(app.clone(), core.clone(), account.clone(), job);
    }
}

fn spawn_account_sending<R: tauri::Runtime>(
    app: AppHandle<R>,
    core: Arc<Core>,
    account: Account,
    job: AccountJob,
) {
    tokio::spawn(async move {
        let generation = job.key.0;
        let _job = job;
        let state: State<'_, AppState> = app.state();
        loop {
            let work = state.outbox_work.read().await;
            if state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
                return;
            }
            if state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
                drop(work);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            let mut wakeup_signal = std::pin::pin!(state.send_wakeup.notified());
            wakeup_signal.as_mut().enable();
            match core.accounts.process_next_send(&account).await {
                Ok(Some(count)) => {
                    emit_send_settled(&app, account.id, count > 0);
                    emit_account_data(&app, account.id, "mail");
                    drop(work);
                    tokio::task::yield_now().await;
                    continue;
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    account_id = account.id,
                    error_kind = error.code(),
                    "очередь отправки временно недоступна"
                ),
            }
            let wakeup = core
                .db
                .next_send_wakeup_seconds(account.id)
                .await
                .unwrap_or(None)
                .map(|seconds| seconds.clamp(1, 10))
                .unwrap_or(10);
            drop(work);
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(wakeup as u64)) => {}
                _ = wakeup_signal => {}
            }
        }
    });
}

fn spawn_account_actions(app: AppHandle, core: Arc<Core>, account: Account, job: AccountJob) {
    tokio::spawn(async move {
        let generation = job.key.0;
        let _job = job;
        let state: State<'_, AppState> = app.state();
        let idle = std::time::Duration::from_secs(3);
        let mut retry_delay = idle;
        loop {
            let work = state.storage_work.read().await;
            if state.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
                return;
            }
            if state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
                drop(work);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            // В этой очереди есть append_sent. Если сервер уже сохранил копию,
            // выход не должен прервать запись подтверждения в локальной базе.
            let mut sending = Some(state.outbox_work.read().await);
            if state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
                drop(sending);
                drop(work);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            let result = core
                .accounts
                .process_mail_actions(&account, |progress| {
                    use truemail_core::account::{ImapReconciliation, MailActionProgress};
                    let MailActionProgress::Reconciliation(reconciliation) = progress else {
                        emit_send_settled(&app, account.id, false);
                        return;
                    };
                    let (pending, user_action_stopped) = match reconciliation {
                        ImapReconciliation::Required {
                            user_action_stopped,
                        } => {
                            drop(sending.take());
                            (true, user_action_stopped)
                        }
                        ImapReconciliation::Completed => (false, false),
                    };
                    let _ = app.emit(
                        "truemail-imap-reconciliation",
                        serde_json::json!({
                            "account_id": account.id, "pending": pending,
                            "user_action_stopped": user_action_stopped,
                            "time": chrono::Utc::now().timestamp_millis()
                        }),
                    );
                })
                .await;
            let made_progress = matches!(result, Ok(count) if count > 0);
            let retry_access = matches!(&result, Err(error) if !matches!(
                error, truemail_core::Error::ImapMessageIdentityChanged | truemail_core::Error::PermanentDeleteUnavailable
            ));
            match result {
                Ok(count) if count > 0 => emit_account_data(&app, account.id, "mail"),
                Ok(_) => {}
                Err(truemail_core::Error::ImapMessageIdentityChanged) => {
                    emit_account_data(&app, account.id, "mail")
                }
                Err(truemail_core::Error::PermanentDeleteUnavailable) => {
                    let _ = app.emit("truemail-permanent-delete-unavailable", ());
                    emit_account_data(&app, account.id, "mail");
                }
                Err(error) => tracing::warn!(
                    account_id = account.id,
                    error_kind = error.code(),
                    "действия с письмами отложены"
                ),
            }
            drop(sending);
            drop(work);
            if retry_access {
                tokio::time::sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(60));
            } else {
                retry_delay = idle;
                if made_progress {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(idle).await;
                }
            }
        }
    });
}

/// Принять письмо в очередь отправки. Композер очищается только после
/// подтверждённой записи, поэтому отказ хранилища письмо не теряет
/// (specs/undo-send.md, S-001 - S-003).
#[tauri::command]
pub async fn send_message<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    request: SendMessageRequest,
    request_key: Option<String>,
    draft_id: Option<i64>,
) -> CmdResult<truemail_core::model::SendQueued> {
    if state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(api_error(
            "Программа завершает работу. Письмо не поставлено в очередь.",
        ));
    }
    let _storage = state.outbox_work.read().await;
    if state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(api_error(
            "Программа завершает работу. Письмо не поставлено в очередь.",
        ));
    }
    let core = core(&state).await?;
    let account = core
        .db
        .list_accounts()
        .await?
        .into_iter()
        .find(|account| account.id == request.account_id)
        .ok_or_else(|| ApiError {
            message: "Аккаунт отправителя не найден".into(),
        })?;
    let _attachment = state
        .attachment_work
        .acquire()
        .await
        .expect("attachment slots stay open");
    let outgoing = outgoing_message(&core.db, &account, request).await?;
    drop(_attachment);
    let queued = if let Some(draft_id) = draft_id {
        core.db
            .queue_draft_send(account.id, outgoing, request_key, draft_id, None)
            .await?
    } else {
        core.accounts
            .queue_outgoing(
                account.id,
                outgoing,
                truemail_core::model::SEND_ORIGIN_ORDINARY,
                request_key,
            )
            .await?
    };
    require_current_composer_operation(&queued)?;
    // S-024: передача начинается не позднее чем через секунду после срока
    // отмены, а работник в этот момент может спать до десяти секунд.
    let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
    ensure_account_send_worker(&app, &state, &core, &account, generation).await;
    state.send_wakeup.notify_waiters();
    emit_account_data(&app, account.id, "mail");
    Ok(queued)
}

#[tauri::command]
pub async fn draft_already_submitted(state: State<'_, AppState>, draft_id: i64) -> CmdResult<bool> {
    Ok(core(&state)
        .await?
        .db
        .draft_already_submitted(draft_id)
        .await?)
}

fn require_current_composer_operation(queued: &truemail_core::model::SendQueued) -> CmdResult<()> {
    if queued.operation_removed {
        return Err(ApiError::from_parts(
            "Предыдущая отправка удалена из Исходящих. Проверьте папку \"Отправленные\".",
            "send_operation_removed",
            Some(queued.account_id),
            None,
        ));
    }
    Ok(())
}

#[tauri::command]
pub async fn quit_draft_saved(
    state: State<'_, AppState>,
    request_id: String,
    saved: bool,
) -> CmdResult<()> {
    let mut pending = state.quit_draft_receipt.lock().await;
    if pending.as_ref().is_some_and(|(id, _)| id == &request_id)
        && let Some((_, sender)) = pending.take()
    {
        let _ = sender.send(saved);
    }
    Ok(())
}

pub(crate) struct ShutdownGuards {
    _storage: tokio::sync::OwnedRwLockReadGuard<()>,
    _sending: tokio::sync::OwnedRwLockWriteGuard<()>,
}

pub(crate) async fn prepare_shutdown(app: &AppHandle) -> CmdResult<ShutdownGuards> {
    let state: State<'_, AppState> = app.state();
    let storage = state.storage_work.clone().try_read_owned().map_err(|_| {
        api_error("Хранилище переносится. Повторите выход после завершения переноса.")
    })?;
    let busy = || {
        api_error(
            "Сервер подтверждает отправку или действие с письмом. Повторите выход чуть позже.",
        )
    };
    // Не начинаем сохранение с закрытием окна, пока передача ещё не завершена.
    // Само сохранение выполняется без блокировки очереди: открытый редактор
    // может ждать ещё не принятую команду отправки.
    drop(state.outbox_work.try_write().map_err(|_| busy())?);
    if !flush_draft_before_quit(app).await {
        return Err(api_error("Не удалось сохранить черновик"));
    }
    let sending = state
        .outbox_work
        .clone()
        .try_write_owned()
        .map_err(|_| busy())?;
    Ok(ShutdownGuards {
        _storage: storage,
        _sending: sending,
    })
}

pub(crate) fn resume_after_delayed_shutdown(app: &AppHandle) {
    app.state::<AppState>()
        .quitting
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let _ = app.emit("truemail-exit-suspended", ());
}

pub async fn flush_draft_before_quit(app: &AppHandle) -> bool {
    let state: State<'_, AppState> = app.state();
    if state.core.read().await.is_none() {
        return true;
    }
    static REQUEST_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let request_id = REQUEST_SEQUENCE
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .to_string();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    *state.quit_draft_receipt.lock().await = Some((request_id.clone(), sender));
    let emitted = app.emit("truemail-before-quit", request_id).is_ok();
    let saved = emitted
        && matches!(
            tokio::time::timeout(std::time::Duration::from_secs(30), receiver).await,
            Ok(Ok(true))
        );
    state.quit_draft_receipt.lock().await.take();
    if !saved {
        let _ = app.emit("truemail-draft-quit-error", ());
    }
    saved
}

/// Дожидается только уже начатой передачи, сохраняя исходящую очередь на диске.
pub async fn resolve_undo_windows_on_quit(app: &AppHandle) -> bool {
    let state: State<'_, AppState> = app.state();
    let Some(core) = state.core.read().await.clone() else {
        return true;
    };
    let waiting = match core.db.startup_send_state().await {
        Ok(state) => state.pending.len(),
        Err(error) => {
            tracing::warn!(
                error_kind = error.code(),
                "очередь отправки при выходе не прочитана"
            );
            return true;
        }
    };
    if waiting == 0 {
        return true;
    }
    let answer = rfd::AsyncMessageDialog::new()
        .set_title("truemail")
        .set_description(format!(
            "Писем ждёт окна отмены: {waiting}. Отправить их сейчас? При отказе письма останутся в очереди до следующего запуска."
        ))
        .set_level(rfd::MessageLevel::Info)
        .set_buttons(rfd::MessageButtons::YesNo)
        .show()
        .await;
    if answer != rfd::MessageDialogResult::Yes {
        return true;
    }
    if let Err(error) = core.db.release_undo_windows().await {
        tracing::warn!(
            error_kind = error.code(),
            "окна отмены не отпущены при выходе"
        );
        return false;
    }
    let Ok(accounts) = core.db.list_accounts().await else {
        return false;
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    for account in accounts.into_iter().filter(|account| account.enabled) {
        while tokio::time::Instant::now() < deadline {
            // После передачи на сервер результат должен быть записан, даже если
            // истекло время, отведённое на запуск следующих передач.
            if !matches!(core.accounts.process_next_send(&account).await, Ok(Some(_))) {
                break;
            }
        }
    }
    true
}

/// Длительность окна отмены: одно значение на все ящики (S-011, S-014).
#[tauri::command]
pub async fn undo_send_seconds(state: State<'_, AppState>) -> CmdResult<i64> {
    Ok(core(&state).await?.db.undo_send_seconds().await?)
}

/// Сохранить длительность окна отмены. Границы проверяет ядро (S-012, S-013).
#[tauri::command]
pub async fn set_undo_send_seconds(state: State<'_, AppState>, seconds: i64) -> CmdResult<i64> {
    Ok(core(&state)
        .await?
        .db
        .set_undo_send_seconds(seconds)
        .await?)
}

/// Раздел "Исходящие": операции отправки ящика страницами по 100 строк (S-020,
/// S-022).
#[tauri::command]
pub async fn list_outbox_sends(
    state: State<'_, AppState>,
    account_id: Option<i64>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> CmdResult<Vec<truemail_core::model::OutboxSendEntry>> {
    Ok(core(&state)
        .await?
        .db
        .list_outbox_sends(account_id, limit.unwrap_or(100), offset.unwrap_or(0))
        .await?)
}

/// Отменить отправку, пока работник не начал передачу (S-037, S-038).
#[tauri::command]
pub async fn cancel_send(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: i64,
    operation_id: i64,
) -> CmdResult<truemail_core::model::CancelSendOutcome> {
    let core = core(&state).await?;
    let outcome = core
        .db
        .cancel_send_operation(account_id, operation_id)
        .await?;
    emit_account_data(&app, account_id, "mail");
    Ok(outcome)
}

/// Открыть отменённое письмо: композер получает его целиком, вместе с
/// вложениями (S-040).
#[tauri::command]
pub async fn open_cancelled_send(
    state: State<'_, AppState>,
    account_id: i64,
    operation_id: i64,
) -> CmdResult<truemail_core::model::CancelledSendMessage> {
    Ok(core(&state)
        .await?
        .db
        .cancelled_send_message(account_id, operation_id)
        .await?)
}

/// Удалить письмо из раздела "Исходящие" вместе с его большими объектами.
/// Подтверждение спрашивает интерфейс: другой копии письма у программы нет
/// (S-043).
#[tauri::command]
pub async fn delete_send(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: i64,
    operation_id: i64,
) -> CmdResult<()> {
    let core = core(&state).await?;
    core.db
        .delete_send_operation(account_id, operation_id)
        .await?;
    emit_account_data(&app, account_id, "mail");
    Ok(())
}

/// Ручной повтор отправки с неопределённым итогом или с отказом. Закреплённый
/// идентификатор письма сохраняется (S-051).
#[tauri::command]
pub async fn retry_send(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: i64,
    operation_id: i64,
) -> CmdResult<()> {
    let core = core(&state).await?;
    core.db
        .retry_send_operation(account_id, operation_id)
        .await?;
    emit_account_data(&app, account_id, "mail");
    Ok(())
}

/// Состояние окон отмены отправки на запуске (S-034 - S-036).
#[tauri::command]
pub async fn startup_send_state(
    state: State<'_, AppState>,
) -> CmdResult<truemail_core::model::StartupSendState> {
    Ok(core(&state).await?.db.startup_send_state().await?)
}

#[tauri::command]
pub async fn uncertain_send_counts(
    state: State<'_, AppState>,
) -> CmdResult<truemail_core::model::UncertainSendCounts> {
    Ok(core(&state).await?.db.uncertain_send_counts().await?)
}

/// Отпустить письма, ждущие окна отмены: пользователь выбрал отправить их перед
/// выходом из программы (S-031).
#[tauri::command]
pub async fn release_undo_windows(state: State<'_, AppState>) -> CmdResult<i64> {
    Ok(core(&state).await?.db.release_undo_windows().await?)
}

/// Настройка автоответа выбранного ящика (specs/out-of-office.md, S-001, S-011).
#[tauri::command]
pub async fn out_of_office(
    state: State<'_, AppState>,
    account_id: i64,
) -> CmdResult<truemail_core::model::OutOfOfficeSettings> {
    Ok(core(&state)
        .await?
        .accounts
        .out_of_office(account_id)
        .await?)
}

/// Сохранить автоответ. Режим выбирает программа: Exchange хранит настройку на
/// сервере, остальные ящики - у себя (S-002, S-012).
#[tauri::command]
pub async fn save_out_of_office(
    state: State<'_, AppState>,
    input: truemail_core::model::OutOfOfficeInput,
) -> CmdResult<truemail_core::model::OutOfOfficeSettings> {
    Ok(core(&state)
        .await?
        .accounts
        .save_out_of_office(input)
        .await?)
}

/// Отключить автоответ (S-017, S-067).
#[tauri::command]
pub async fn disable_out_of_office(
    state: State<'_, AppState>,
    account_id: i64,
) -> CmdResult<truemail_core::model::OutOfOfficeSettings> {
    let core = core(&state).await?;
    let current = core.accounts.out_of_office(account_id).await?;
    core.accounts
        .save_out_of_office(truemail_core::model::OutOfOfficeInput {
            account_id,
            enabled: false,
            starts_at: current.starts_at.unwrap_or_default(),
            ends_at: current.ends_at.unwrap_or_default(),
            internal_text: current.internal_text,
            external_text: current.external_text,
            internal_domains: current.internal_domains,
        })
        .await
        .map_err(Into::into)
}

/// Последние отправленные автоответы ящика: их показывает раздел автоответа.
#[tauri::command]
pub async fn list_out_of_office_replies(
    state: State<'_, AppState>,
    account_id: i64,
    limit: Option<i64>,
) -> CmdResult<Vec<truemail_core::storage::out_of_office::OutOfOfficeReply>> {
    Ok(core(&state)
        .await?
        .db
        .list_out_of_office_replies(account_id, limit.unwrap_or(50))
        .await?)
}

/// Кандидаты подсказки получателей: история выбранного ящика, объединённая с
/// контактами и упорядоченная ядром (specs/recipient-history.md, S-031).
#[tauri::command]
pub async fn recipient_candidates(
    state: State<'_, AppState>,
    account_id: i64,
) -> CmdResult<Vec<truemail_core::model::RecipientCandidate>> {
    Ok(core(&state)
        .await?
        .db
        .recipient_candidates(account_id)
        .await?)
}

/// Раздел управления историей получателей (S-042).
#[tauri::command]
pub async fn list_recipient_history(
    state: State<'_, AppState>,
    account_id: i64,
    limit: Option<i64>,
    offset: Option<i64>,
) -> CmdResult<Vec<truemail_core::model::RecipientHistoryEntry>> {
    let core = core(&state).await?;
    Ok(core
        .db
        .list_recipient_history(
            account_id,
            limit.unwrap_or_else(|| core.db.limit(truemail_core::model::LIMIT_HISTORY_PAGE)),
            offset.unwrap_or(0),
        )
        .await?)
}

/// Изменить имя или адрес записи истории (S-043 - S-045).
#[tauri::command]
pub async fn update_recipient_history(
    state: State<'_, AppState>,
    account_id: i64,
    entry_id: i64,
    name: Option<String>,
    address: Option<String>,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .update_recipient_history_entry(account_id, entry_id, name, address)
        .await?)
}

/// Убрать адрес из истории: запись остаётся скрытой пользователем (S-046).
#[tauri::command]
pub async fn delete_recipient_history_entry(
    state: State<'_, AppState>,
    account_id: i64,
    entry_id: i64,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .hide_recipient_history_entry(account_id, entry_id)
        .await?)
}

/// Очистить историю ящика вместе с сохранением границы очистки (S-047).
#[tauri::command]
pub async fn clear_recipient_history(
    state: State<'_, AppState>,
    account_id: i64,
) -> CmdResult<i64> {
    Ok(core(&state)
        .await?
        .db
        .clear_recipient_history(account_id)
        .await?)
}

async fn outgoing_message(
    db: &truemail_core::storage::Db,
    account: &Account,
    request: SendMessageRequest,
) -> CmdResult<truemail_core::backend::OutgoingMessage> {
    use base64::Engine as _;
    let mut attachments = Vec::with_capacity(request.attachments.len());
    let mut remaining = MAX_LOCAL_ATTACHMENT_BYTES as usize;
    for item in request.attachments {
        let data = match (item.data, item.base64, item.draft_file_id) {
            (Some(bytes), None, None) => bytes,
            (None, Some(encoded), None) if encoded.len() <= remaining.div_ceil(3) * 4 => {
                tokio::task::spawn_blocking(move || {
                    base64::engine::general_purpose::STANDARD.decode(encoded)
                })
                .await
                .map_err(|error| api_error(format!("Подготовка вложения прервана: {error}")))?
                .map_err(|_| api_error("не удалось прочитать вложение письма"))?
            }
            (None, None, Some(id)) => db.composer_draft_file(&id).await?,
            _ => return Err(api_error("не указано содержимое вложения письма")),
        };
        remaining = remaining
            .checked_sub(data.len())
            .ok_or_else(|| api_error("Вложения слишком велики"))?;
        attachments.push(truemail_core::backend::OutgoingAttachment {
            filename: item.filename,
            mime_type: item.mime_type,
            data,
        });
    }
    Ok(truemail_core::backend::OutgoingMessage {
        from: account.email.clone(),
        to: request.to,
        cc: request.cc,
        bcc: request.bcc,
        subject: request.subject,
        signature_kind: request.signature_kind,
        body_text: request.body_text,
        body_html: request.body_html,
        attachments,
        ..Default::default()
    })
}

#[tauri::command]
pub async fn schedule_message<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    request: SendMessageRequest,
    send_at: String,
    draft_id: Option<i64>,
    request_key: Option<String>,
) -> CmdResult<truemail_core::model::SendQueued> {
    if state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(api_error(
            "Программа завершает работу. Письмо не поставлено в очередь.",
        ));
    }
    let _storage = state.outbox_work.read().await;
    if state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(api_error(
            "Программа завершает работу. Письмо не поставлено в очередь.",
        ));
    }
    let core = core(&state).await?;
    let account = core
        .db
        .list_accounts()
        .await?
        .into_iter()
        .find(|account| account.id == request.account_id)
        .ok_or_else(|| ApiError {
            message: "Аккаунт отправителя не найден".into(),
        })?;
    let send_at = chrono::DateTime::parse_from_rfc3339(&send_at).map_err(|_| ApiError {
        message: "Некорректная дата отложенной отправки".into(),
    })?;
    if send_at <= chrono::Utc::now() + chrono::Duration::seconds(5) {
        return Err(ApiError {
            message: "Выберите время в будущем".into(),
        });
    }
    let _attachment = state
        .attachment_work
        .acquire()
        .await
        .expect("attachment slots stay open");
    let outgoing = outgoing_message(&core.db, &account, request).await?;
    drop(_attachment);
    let scheduled = send_at
        .with_timezone(&chrono::Utc)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let queued = if let Some(draft_id) = draft_id {
        core.db
            .queue_draft_send(
                account.id,
                outgoing,
                request_key,
                draft_id,
                Some(&scheduled),
            )
            .await?
    } else {
        core.db
            .queue_scheduled_composer_send(account.id, outgoing, &scheduled, request_key)
            .await?
    };
    require_current_composer_operation(&queued)?;
    let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
    ensure_account_send_worker(&app, &state, &core, &account, generation).await;
    state.send_wakeup.notify_waiters();
    Ok(queued)
}

#[tauri::command]
pub async fn mark_seen(state: State<'_, AppState>, message_id: i64, seen: bool) -> CmdResult<()> {
    Ok(core(&state).await?.db.mark_seen(message_id, seen).await?)
}

/// Отметить/снять звёздочку (\Flagged). Симметрична mark_seen - ставит
/// операцию 'flag' в outbox, дальше её применяет выбранный бэкенд.
#[tauri::command]
pub async fn mark_flagged(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    flagged: bool,
    reason: String,
) -> CmdResult<usize> {
    let reason = FlagChangeReason::parse(&reason).ok_or_else(|| ApiError {
        message: "неизвестная причина изменения признака важности".into(),
    })?;
    Ok(core(&state)
        .await?
        .db
        .mark_flagged_many(&message_ids, flagged, reason)
        .await?)
}

#[tauri::command]
pub async fn set_messages_pinned(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    pinned: bool,
) -> CmdResult<PinMessagesResult> {
    Ok(core(&state)
        .await?
        .db
        .set_messages_pinned(&message_ids, pinned)
        .await?)
}

#[tauri::command]
pub async fn list_pinned_messages(
    state: State<'_, AppState>,
    view_kind: String,
    view_value: Option<String>,
) -> CmdResult<PinnedMessageList> {
    Ok(core(&state)
        .await?
        .db
        .list_pinned_messages(&view_kind, view_value.as_deref())
        .await?)
}

#[tauri::command]
pub async fn save_message_task(
    state: State<'_, AppState>,
    input: MessageTaskInput,
) -> CmdResult<MessageTask> {
    Ok(core(&state).await?.db.save_message_task(&input).await?)
}

#[tauri::command]
pub async fn get_message_task(
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<Option<MessageTask>> {
    Ok(core(&state).await?.db.get_message_task(message_id).await?)
}

#[tauri::command]
pub async fn list_message_tasks(
    state: State<'_, AppState>,
    limit: i64,
    cursor: Option<String>,
) -> CmdResult<TaskListPage> {
    Ok(core(&state)
        .await?
        .db
        .list_message_tasks(limit, cursor.as_deref())
        .await?)
}

#[tauri::command]
pub async fn complete_message_task(
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<MessageTask> {
    Ok(core(&state)
        .await?
        .db
        .complete_message_task(message_id)
        .await?)
}

#[tauri::command]
pub async fn reopen_message_task(
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<MessageTask> {
    Ok(core(&state)
        .await?
        .db
        .reopen_message_task(message_id)
        .await?)
}

#[tauri::command]
pub async fn delete_message_task(state: State<'_, AppState>, message_id: i64) -> CmdResult<bool> {
    Ok(core(&state)
        .await?
        .db
        .delete_message_task(message_id)
        .await?)
}

#[tauri::command]
pub async fn overdue_message_task_count(state: State<'_, AppState>) -> CmdResult<i64> {
    Ok(core(&state).await?.db.overdue_message_task_count().await?)
}

#[tauri::command]
pub async fn due_task_reminders(
    state: State<'_, AppState>,
    limit: i64,
) -> CmdResult<Vec<TaskReminder>> {
    Ok(core(&state).await?.db.due_task_reminders(limit).await?)
}

#[tauri::command]
pub async fn mark_task_reminders_shown(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> CmdResult<usize> {
    Ok(core(&state)
        .await?
        .db
        .mark_task_reminders_shown(&message_ids)
        .await?)
}

#[tauri::command]
pub async fn snooze_task_reminder(
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<MessageTask> {
    Ok(core(&state)
        .await?
        .db
        .snooze_task_reminder(message_id)
        .await?)
}

#[tauri::command]
pub async fn list_quick_steps(state: State<'_, AppState>) -> CmdResult<Vec<QuickStep>> {
    Ok(core(&state).await?.db.list_quick_steps().await?)
}

#[tauri::command]
pub async fn save_quick_step(state: State<'_, AppState>, input: QuickStepInput) -> CmdResult<i64> {
    Ok(core(&state).await?.db.save_quick_step(&input).await?)
}

#[tauri::command]
pub async fn delete_quick_step(state: State<'_, AppState>, id: i64) -> CmdResult<bool> {
    Ok(core(&state).await?.db.delete_quick_step(id).await?)
}

#[tauri::command]
pub async fn reorder_quick_steps(state: State<'_, AppState>, ids: Vec<i64>) -> CmdResult<()> {
    Ok(core(&state).await?.db.reorder_quick_steps(&ids).await?)
}

#[tauri::command]
pub async fn bind_quick_step_slot(
    state: State<'_, AppState>,
    id: i64,
    slot: Option<i64>,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .bind_quick_step_slot(id, slot)
        .await?)
}

#[tauri::command]
pub async fn apply_quick_step(
    state: State<'_, AppState>,
    id: i64,
    message_ids: Vec<i64>,
) -> CmdResult<QuickStepReport> {
    Ok(core(&state)
        .await?
        .db
        .apply_quick_step(id, &message_ids)
        .await?)
}

#[tauri::command]
pub async fn snooze_messages(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    until: String,
) -> CmdResult<usize> {
    if message_ids.is_empty() {
        return Err(ApiError {
            message: "Не выбрано ни одного письма".into(),
        });
    }
    let until = chrono::DateTime::parse_from_rfc3339(&until).map_err(|error| ApiError {
        message: format!("неверная дата пробуждения: {error}"),
    })?;
    if until <= chrono::Utc::now() {
        return Err(ApiError {
            message: "время пробуждения должно быть в будущем".into(),
        });
    }
    let until = until
        .with_timezone(&chrono::Utc)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    Ok(core(&state)
        .await?
        .db
        .set_messages_snoozed(&message_ids, Some(&until))
        .await?)
}

#[tauri::command]
pub async fn unsnooze_messages(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> CmdResult<usize> {
    Ok(core(&state)
        .await?
        .db
        .set_messages_snoozed(&message_ids, None)
        .await?)
}

#[tauri::command]
pub async fn release_due_snoozes(state: State<'_, AppState>) -> CmdResult<usize> {
    Ok(core(&state).await?.db.release_due_snoozes().await?)
}

#[tauri::command]
pub async fn list_signatures(
    state: State<'_, AppState>,
    account_id: i64,
) -> CmdResult<Vec<Signature>> {
    Ok(core(&state).await?.db.list_signatures(account_id).await?)
}

#[tauri::command]
pub async fn save_signature(
    state: State<'_, AppState>,
    account_id: i64,
    kind: String,
    body_html: String,
    enabled: bool,
) -> CmdResult<()> {
    Ok(core(&state)
        .await?
        .db
        .upsert_signature(account_id, &kind, &body_html, enabled)
        .await?)
}

#[tauri::command]
pub async fn list_message_templates(
    state: State<'_, AppState>,
    account_id: i64,
) -> CmdResult<Vec<MessageTemplate>> {
    Ok(core(&state)
        .await?
        .db
        .list_message_templates(account_id)
        .await?)
}

#[tauri::command]
pub async fn save_message_template(
    state: State<'_, AppState>,
    id: Option<i64>,
    account_id: i64,
    name: String,
    subject: String,
    body_html: String,
) -> CmdResult<i64> {
    Ok(core(&state)
        .await?
        .db
        .save_message_template(id, account_id, &name, &subject, &body_html)
        .await?)
}

#[tauri::command]
pub async fn delete_message_template(
    state: State<'_, AppState>,
    id: i64,
    account_id: i64,
) -> CmdResult<bool> {
    Ok(core(&state)
        .await?
        .db
        .delete_message_template(id, account_id)
        .await?)
}

#[tauri::command]
pub async fn check_permanent_delete(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> CmdResult<()> {
    core(&state)
        .await?
        .accounts
        .check_permanent_delete(&message_ids)
        .await
        .map_err(|error| api_error(error.to_string()))
}

#[tauri::command]
pub async fn message_action(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    action: String,
) -> CmdResult<truemail_core::storage::repo::QueuedAction> {
    if message_ids.is_empty() {
        return Err(ApiError {
            message: "Не выбрано ни одного письма".into(),
        });
    }
    let role = match action.as_str() {
        "archive" => "archive",
        "trash" => "trash",
        "spam" => "spam",
        // S-013: безвозвратное удаление приходит отдельным действием и из
        // переноса в корзину никогда не получается.
        "delete" => "delete",
        _ => {
            return Err(ApiError {
                message: "Неизвестное действие с письмом".into(),
            });
        }
    };
    Ok(core(&state)
        .await?
        .db
        .queue_message_action(&message_ids, role)
        .await?)
}

#[tauri::command]
pub async fn move_messages_to_folder(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    folder_id: i64,
) -> CmdResult<truemail_core::storage::repo::QueuedAction> {
    if message_ids.is_empty() {
        return Err(ApiError {
            message: "Не выбрано ни одного письма".into(),
        });
    }
    Ok(core(&state)
        .await?
        .db
        .queue_message_move(&message_ids, folder_id)
        .await?)
}

#[tauri::command]
pub async fn undo_message_action(
    state: State<'_, AppState>,
    operation_ids: Vec<i64>,
) -> CmdResult<truemail_core::storage::repo::UndoMoveOutcome> {
    Ok(core(&state)
        .await?
        .db
        .undo_move_operations(&operation_ids)
        .await?)
}

#[tauri::command]
pub async fn get_setting(state: State<'_, AppState>, key: String) -> CmdResult<Option<String>> {
    Ok(core(&state).await?.db.setting(&key).await?)
}

/// Все настройки разом: UI восстанавливает из них состояние при старте.
#[tauri::command]
pub async fn all_settings(state: State<'_, AppState>) -> CmdResult<HashMap<String, String>> {
    Ok(core(&state).await?.db.all_settings().await?)
}

#[tauri::command]
pub async fn set_setting(state: State<'_, AppState>, key: String, value: String) -> CmdResult<()> {
    let window_setting = matches!(
        key.as_str(),
        crate::window_behavior::CLOSE_ACTION | crate::window_behavior::MINIMIZE_ACTION
    );
    let _storage = if key == "composer_draft" || window_setting {
        Some(state.outbox_work.read().await)
    } else {
        None
    };
    core(&state).await?.db.set_setting(&key, &value).await?;
    if window_setting && let Ok(mut behavior) = state.window_behavior.lock() {
        behavior.set(&key, &value);
    }
    Ok(())
}

/// Раздел настроек пределов целиком: разделы и поля. Одним ответом, а не
/// двумя командами - разложить поля по разделам можно только вместе.
#[derive(Serialize)]
pub struct LimitSettingsView {
    sections: Vec<LimitSection>,
    limits: Vec<LimitValue>,
}

/// Перечень настраиваемых пределов с рабочими значениями, границами и
/// подписями. Интерфейс берёт пределы отсюда и своих чисел не держит: пока
/// копия предела жила в разметке, ядро отказывало закрепить письмо, а список
/// показывал место под большее число.
#[tauri::command]
pub async fn limit_settings(state: State<'_, AppState>) -> CmdResult<LimitSettingsView> {
    let db = &core(&state).await?.db;
    Ok(LimitSettingsView {
        sections: truemail_core::model::LIMIT_SECTIONS.to_vec(),
        limits: db.limit_settings(),
    })
}

/// Записать значение предела. Значение вне границ отклоняется с объяснением -
/// ответ возвращается пользователю текстом ошибки.
#[tauri::command]
pub async fn set_limit_setting(
    state: State<'_, AppState>,
    key: String,
    value: i64,
) -> CmdResult<i64> {
    Ok(core(&state).await?.db.set_limit(&key, value).await?)
}

#[derive(Serialize)]
pub struct KeybindingStatus {
    #[serde(flatten)]
    binding: Keybinding,
    registered: bool,
}

#[tauri::command]
pub async fn list_keybindings(state: State<'_, AppState>) -> CmdResult<Vec<KeybindingStatus>> {
    let _settings = state.shortcut_settings.lock().await;
    let bindings = core(&state).await?.db.list_keybindings().await?;
    let actions = state.shortcut_actions.read().map_err(|_| ApiError {
        message: "состояние сочетаний клавиш недоступно".into(),
    })?;
    Ok(bindings
        .into_iter()
        .map(|binding| {
            let registered = global_shortcut_action(&binding).is_none_or(|action| {
                Shortcut::from_str(&binding.combo).is_ok_and(|shortcut| {
                    actions
                        .get(&shortcut.to_string())
                        .is_some_and(|registered| registered == action)
                })
            });
            KeybindingStatus {
                binding,
                registered,
            }
        })
        .collect())
}

#[tauri::command]
pub async fn set_keybinding(
    app: AppHandle,
    state: State<'_, AppState>,
    action: String,
    combo: String,
) -> CmdResult<()> {
    let _settings = state.shortcut_settings.lock().await;
    // Пустое сочетание снимает клавишу с действия: иначе занятое сочетание
    // освободить нечем, а часть глобальных сочетаний занимает сама система и
    // переназначить их на другое действие не выйдет (issue #100).
    let combo = normalize_key_combo(combo.trim()).unwrap_or_default();
    let core = core(&state).await?;
    let previous = core.db.list_keybindings().await?;
    let mut updated = previous.clone();
    if is_quick_step_key_action(&action) && !updated.iter().any(|binding| binding.action == action)
    {
        updated.push(Keybinding {
            action: action.clone(),
            scope: "local".into(),
            combo: combo.clone(),
        });
    }
    let binding = updated
        .iter_mut()
        .find(|binding| binding.action == action)
        .ok_or_else(|| ApiError {
            message: "неизвестное действие клавиатуры".into(),
        })?;
    let global = binding.scope == "global";
    if global && !combo.is_empty() {
        Shortcut::from_str(&combo).map_err(|error| ApiError {
            message: format!("неверное сочетание клавиш: {error}"),
        })?;
    }
    binding.combo = combo.clone();
    let mut seen = HashSet::new();
    if updated
        .iter()
        .filter(|binding| !binding.combo.trim().is_empty())
        .any(|binding| {
            !seen.insert(
                normalize_key_combo(&binding.combo)
                    .unwrap_or_else(|| binding.combo.clone())
                    .to_ascii_lowercase(),
            )
        })
    {
        return Err(ApiError {
            message: "это сочетание уже назначено другому действию".into(),
        });
    }
    if global {
        let error = match register_global_shortcuts(&app, &updated) {
            Ok(mut failures) => failures.remove(&action),
            Err(error) => Some(error.to_string()),
        };
        if let Some(error) = error {
            let _ = register_global_shortcuts(&app, &previous);
            return Err(ApiError {
                message: format!("не удалось зарегистрировать сочетание: {error}"),
            });
        }
    }
    if let Err(error) = core.db.set_keybinding(&action, &combo).await {
        if global {
            let _ = register_global_shortcuts(&app, &previous);
        }
        return Err(error.into());
    }
    Ok(())
}

#[tauri::command]
pub async fn fetch_mail_images(
    state: State<'_, AppState>,
    message_id: i64,
    urls: Vec<String>,
    allow_once: bool,
) -> CmdResult<Option<Vec<Option<String>>>> {
    use base64::Engine as _;
    const LIMIT: usize = 12;
    if urls.len() > LIMIT {
        return Err(api_error("Запрошено слишком много изображений"));
    }
    let storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let source = core.db.message_image_source(message_id).await?;
    if !allow_once
        && (!core.db.image_sender_trusted(source.sender()).await?
            || !source.sender_verified().await)
    {
        return Ok(None);
    }
    drop(storage);
    let mut result = vec![None; urls.len()];
    let mut requests = tokio::task::JoinSet::new();
    for (index, url) in urls.into_iter().enumerate() {
        if source.contains_url(&url) {
            requests.spawn(async move {
                let data = truemail_core::backend::fetch_remote_mail_image(&url)
                    .await
                    .ok()
                    .map(|(kind, bytes)| {
                        format!(
                            "data:{kind};base64,{}",
                            base64::engine::general_purpose::STANDARD.encode(bytes)
                        )
                    });
                (index, data)
            });
        }
    }
    while let Some(downloaded) = requests.join_next().await {
        if let Ok((index, data)) = downloaded {
            result[index] = data;
        }
    }
    Ok(Some(result))
}

#[tauri::command]
pub async fn remember_mail_image_sender(
    state: State<'_, AppState>,
    message_id: i64,
) -> CmdResult<bool> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let source = core.db.message_image_source(message_id).await?;
    if !source.sender_verified().await {
        return Ok(false);
    }
    core.db
        .set_image_sender_trusted(source.sender(), true)
        .await?;
    Ok(true)
}

fn yandex_client_id() -> CmdResult<String> {
    configured_yandex_client_id().ok_or_else(|| ApiError {
        message: "Подключение к Яндексу пока не настроено в этой сборке truemail.".into(),
    })
}

fn google_client_credentials() -> CmdResult<(String, String)> {
    let client_id = configured_google_client_id().ok_or_else(|| ApiError {
        message: "Gmail OAuth не настроен в этой сборке: не задан TRUEMAIL_GOOGLE_CLIENT_ID."
            .into(),
    })?;
    let client_secret = configured_google_client_secret().ok_or_else(|| ApiError {
        message: "Gmail OAuth не настроен в этой сборке: не задан TRUEMAIL_GOOGLE_CLIENT_SECRET."
            .into(),
    })?;
    Ok((client_id, client_secret))
}

fn microsoft_client_id() -> CmdResult<String> {
    configured_microsoft_client_id().ok_or_else(|| ApiError {
        message: "Outlook OAuth не настроен в этой сборке: не задан TRUEMAIL_MICROSOFT_CLIENT_ID."
            .into(),
    })
}

#[derive(PartialEq)]
enum WaitState {
    Pending,
    Cancelled,
    Finished,
}

pub struct CancelSlot {
    state: WaitState,
    sender: Option<tokio::sync::oneshot::Sender<()>>,
}

type CancelSignal = Arc<std::sync::Mutex<CancelSlot>>;
/// Email address -> cancellation signal of its running OAuth sign-in wait.
pub type OAuthWaitRegistry = std::sync::Mutex<HashMap<String, CancelSignal>>;

const OAUTH_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const OAUTH_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const OAUTH_REQUEST_LIMIT: usize = 16 * 1024;
const OAUTH_CANCEL_RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn lock_or_recover<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct OAuthWait {
    registry: Arc<OAuthWaitRegistry>,
    email: String,
    signal: CancelSignal,
}

struct OAuthCancel {
    signal: CancelSignal,
    receiver: tokio::sync::oneshot::Receiver<()>,
}

impl OAuthWait {
    fn register(registry: &Arc<OAuthWaitRegistry>, email: &str) -> (Self, OAuthCancel) {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let signal = Arc::new(std::sync::Mutex::new(CancelSlot {
            state: WaitState::Pending,
            sender: Some(sender),
        }));
        lock_or_recover(registry).insert(email.to_owned(), Arc::clone(&signal));
        (
            Self {
                registry: Arc::clone(registry),
                email: email.to_owned(),
                signal: Arc::clone(&signal),
            },
            OAuthCancel { signal, receiver },
        )
    }
}

impl Drop for OAuthWait {
    fn drop(&mut self) {
        let mut waits = lock_or_recover(&self.registry);
        // A newer wait may own the entry already: remove only the own one.
        if waits
            .get(&self.email)
            .is_some_and(|current| Arc::ptr_eq(current, &self.signal))
        {
            waits.remove(&self.email);
        }
    }
}

/// Returns false when the wait is over or cancelled already.
fn signal_cancel(signal: &CancelSignal) -> bool {
    let mut slot = lock_or_recover(signal);
    if slot.state != WaitState::Pending {
        return false;
    }
    slot.state = WaitState::Cancelled;
    if let Some(sender) = slot.sender.take() {
        let _ = sender.send(());
    }
    true
}

/// Returns false when the wait was cancelled: its answer must be dropped then.
fn finish_wait(signal: &CancelSignal) -> bool {
    let mut slot = lock_or_recover(signal);
    if slot.state == WaitState::Cancelled {
        return false;
    }
    slot.state = WaitState::Finished;
    slot.sender.take();
    true
}

/// Stops the OAuth sign-in wait of `email` when it is running, then waits for
/// the attempt to release the address so that a new attempt can start at once.
async fn cancel_oauth_wait(
    registry: &OAuthWaitRegistry,
    connecting: &tokio::sync::Mutex<HashSet<String>>,
    email: &str,
) -> bool {
    let signal = lock_or_recover(registry).get(email).cloned();
    let Some(signal) = signal else {
        return false;
    };
    if !signal_cancel(&signal) {
        return false;
    }
    let _ = tokio::time::timeout(OAUTH_CANCEL_RELEASE_TIMEOUT, async {
        while connecting.lock().await.contains(email) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    true
}

#[derive(Debug)]
enum OAuthCallback {
    Code(String),
    Cancelled,
}

/// A dropped sender is not a cancellation: the wait keeps its own deadline.
async fn user_cancelled(cancel: tokio::sync::oneshot::Receiver<()>) {
    if cancel.await.is_err() {
        std::future::pending::<()>().await;
    }
}

struct OAuthCallbackTarget<'a> {
    state: &'a str,
    path: &'a str,
    provider: &'a str,
}

async fn read_oauth_target(
    stream: &mut tokio::net::TcpStream,
    expected_path: &str,
) -> Option<url::Url> {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let remaining = (OAUTH_REQUEST_LIMIT - request.len()).min(buffer.len());
        if remaining == 0 {
            return None;
        }
        let received = stream.read(&mut buffer[..remaining]).await.ok()?;
        if received == 0 {
            return None;
        }
        request.extend_from_slice(&buffer[..received]);
        if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            break;
        }
    }
    let mut parts = std::str::from_utf8(&request)
        .ok()?
        .lines()
        .next()?
        .split_ascii_whitespace();
    let (Some("GET"), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    if path != expected_path || target.contains('#') {
        return None;
    }
    url::Url::parse(&format!("http://127.0.0.1{target}")).ok()
}

async fn receive_oauth_callback(
    listener: tokio::net::TcpListener,
    target: &OAuthCallbackTarget<'_>,
    cancel: OAuthCancel,
) -> CmdResult<OAuthCallback> {
    let provider = target.provider;
    let OAuthCancel { signal, receiver } = cancel;
    let accept = tokio::time::timeout(OAUTH_WAIT_TIMEOUT, async {
        loop {
            let (mut stream, _) = listener.accept().await.map_err(|error| ApiError {
                message: format!("не удалось принять OAuth callback: {error}"),
            })?;
            let parsed = tokio::time::timeout(
                OAUTH_READ_TIMEOUT,
                read_oauth_target(&mut stream, target.path),
            )
            .await
            .ok()
            .flatten();
            let params = parsed
                .map(|url| url.query_pairs().into_owned().collect::<HashMap<_, _>>())
                .unwrap_or_default();
            let valid_state = params
                .get("state")
                .is_some_and(|state| state == target.state);
            let code = params.get("code").filter(|code| !code.is_empty()).cloned();
            let error = params.get("error").cloned();
            let success = valid_state && code.is_some();
            let (status, title, body) = if success {
                (
                    "200 OK",
                    format!("{provider} подключён"),
                    "Авторизация завершена. Можно закрыть эту вкладку и вернуться в truemail.",
                )
            } else {
                (
                    "400 Bad Request",
                    format!("Не удалось подключить {provider}"),
                    "Вернитесь в truemail и повторите подключение.",
                )
            };
            let html = format!(
                "<!doctype html><meta charset=utf-8><title>{title}</title><style>body{{font:16px system-ui;max-width:620px;margin:12vh auto;padding:32px;color:#171923}}h1{{font-size:28px}}</style><h1>{title}</h1><p>{body}</p>"
            );
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            // A stale sign-in tab must not end the wait of a newer attempt.
            if !valid_state {
                continue;
            }
            if let Some(error) = error {
                return Err(ApiError {
                    message: format!("{provider} OAuth: {error}"),
                });
            }
            if let Some(code) = code {
                return Ok(OAuthCallback::Code(code));
            }
        }
    });
    tokio::select! {
        biased;
        _ = user_cancelled(receiver) => Ok(OAuthCallback::Cancelled),
        result = accept => {
            let answered = result.map_err(|_| ApiError {
                message: format!("Время ожидания входа в {provider} истекло. Нажмите «Подключить» ещё раз."),
            });
            if finish_wait(&signal) {
                answered?
            } else {
                Ok(OAuthCallback::Cancelled)
            }
        }
    }
}

/// Returns `None` when the user cancels the wait.
async fn wait_for_oauth_code(
    registry: &Arc<OAuthWaitRegistry>,
    app: &AppHandle,
    email: &str,
    attempt_id: i64,
    listener: tokio::net::TcpListener,
    target: OAuthCallbackTarget<'_>,
) -> CmdResult<Option<Zeroizing<String>>> {
    let (_wait, cancel) = OAuthWait::register(registry, email);
    emit_connect_stage(app, email, "waiting_code", attempt_id);
    match receive_oauth_callback(listener, &target, cancel).await? {
        OAuthCallback::Code(code) => Ok(Some(Zeroizing::new(code))),
        OAuthCallback::Cancelled => {
            tracing::info!(
                provider = target.provider,
                email = %truemail_core::logging::mask_email(email),
                "OAuth wait cancelled by user"
            );
            Ok(None)
        }
    }
}

fn connected_response(connected: truemail_core::account::ConnectedAccountSync) -> ConnectedAccount {
    ConnectedAccount {
        account: connected.account,
        mail_folders: connected.mail_folders,
        calendars: connected.calendars,
        events: connected.events,
        contacts: connected.contacts,
        warnings: connected.warnings,
    }
}

async fn spawn_initial_mail_sync(
    app: &AppHandle,
    state: &State<'_, AppState>,
    core: Arc<Core>,
    account: Account,
) {
    let Ok(_storage) = state.storage_work.try_read() else {
        return;
    };
    if !state
        .core
        .read()
        .await
        .as_ref()
        .is_some_and(|active| Arc::ptr_eq(active, &core))
    {
        return;
    }
    schedule_start_realtime(app);
    spawn_auxiliary_account(app, state, &core, account.clone()).await;
    let generation = state.generation.load(std::sync::atomic::Ordering::SeqCst);
    let Some(job) = AccountJob::start(&state.syncing, (generation, account.id)).await else {
        return;
    };
    let sync_app = app.clone();
    let sync_mail_failures = state.mail_failures.clone();
    let _ = app.emit(
        "truemail-sync-state",
        serde_json::json!({"account_id": account.id, "scope": "mail", "status": "syncing"}),
    );
    tokio::spawn(async move {
        let running = sync_app.state::<AppState>();
        let _storage = running.storage_work.read().await;
        if running.generation.load(std::sync::atomic::Ordering::SeqCst) != generation {
            return;
        }
        let mail_result = core.accounts.sync_initial_mail_account(&account).await;
        if matches!(mail_result, Err(truemail_core::Error::AccountWorkBusy)) {
            drop(job);
            settle_deferred_mail_status(&sync_app, account.id);
            return;
        }
        let mail_finished_at = chrono::Utc::now().timestamp_millis();
        // Постоянное состояние - по факту Ok/Err этого прохода (S-002, S-003).
        if let Err(error) = core
            .db
            .record_mail_sync_outcome(account.id, &MailSyncOutcome::from_result(&mail_result))
            .await
        {
            tracing::warn!(account = %truemail_core::logging::mask_email(&account.email), %error, "не удалось сохранить состояние синхронизации почты");
        }
        let mut sync_state = match &mail_result {
            Ok(result) => {
                tracing::info!(account = %truemail_core::logging::mask_email(&account.email), folders = result.mail_folders, "первая синхронизация почты завершена");
                // Почта прошла успешно - счёт сбоев подряд обнуляется (G1).
                reset_mail_failures(&sync_mail_failures, account.id).await;
                let attempted_at = chrono::Utc::now().to_rfc3339();
                let warnings =
                    sync_warning_values(&account, "mail", &result.warnings, &attempted_at);
                // Здесь, в отличие от периодической синхронизации,
                // retries_exhausted остаётся true всегда: это первая попытка
                // сразу после подключения, человек ждёт результата на экране,
                // и предупреждение уместно показать сразу же (G1,
                // error-kinds-and-messages.md, S-022).
                serde_json::json!({"account_id": account.id, "scope": "mail", "status": "ready", "mail_synced": true, "warnings": warnings, "retries_exhausted": true, "initial_sync": true})
            }
            Err(error) => {
                let safe_error = truemail_core::error::sanitize_error_message(&error.to_string());
                tracing::error!(account = %truemail_core::logging::mask_email(&account.email), error_kind = error.code(), error = %safe_error, "первая синхронизация почты не удалась");
                // Настоящий сбой почты - признак исчерпания повторов берём из
                // счётчика, как и везде (G1), а не литералом.
                let retries_exhausted = note_mail_failure(
                    &sync_mail_failures,
                    account.id,
                    mail_failure_threshold(&core),
                )
                .await;
                account_sync_error_state(&account, "mail", "error", error, retries_exhausted)
            }
        };
        sync_state["mail_finished_at"] = mail_finished_at.into();
        let _ = sync_app.emit("truemail-sync-state", sync_state);
        drop(job);
        emit_account_data(&sync_app, account.id, "mail");
        if mail_result.is_ok() {
            schedule_body_prefetch(&sync_app, core, account.id);
        }
    });
}

fn open_in_yandex_browser(app: &AppHandle, url: &str) -> CmdResult<()> {
    #[cfg(target_os = "windows")]
    {
        let mut candidates = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates
                .push(PathBuf::from(local).join("Yandex/YandexBrowser/Application/browser.exe"));
        }
        if let Some(program_files) = std::env::var_os("ProgramFiles") {
            candidates.push(
                PathBuf::from(program_files).join("Yandex/YandexBrowser/Application/browser.exe"),
            );
        }
        if let Some(browser) = candidates.into_iter().find(|path| path.is_file()) {
            app.shell()
                .command(browser)
                .arg(url)
                .spawn()
                .map_err(|e| ApiError {
                    message: format!("не удалось открыть Яндекс Браузер: {e}"),
                })?;
            return Ok(());
        }
        // Яндекс Браузер предпочтителен по требованию продукта, но его
        // отсутствие не должно блокировать подключение аккаунта.
        #[allow(deprecated)]
        app.shell().open(url, None).map_err(|error| ApiError {
            message: format!("не удалось открыть системный браузер: {error}"),
        })?;
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        #[allow(deprecated)]
        app.shell().open(url, None).map_err(|e| ApiError {
            message: format!("не удалось открыть браузер: {e}"),
        })?;
        Ok(())
    }
}

// --- Видимый ход подключения аккаунта (issue #68, account-connect-progress.md) ---

/// Общий предел одного вызова команды подключения (S-004). Время, пока
/// пользователь сам входит в браузере или вводит код OAuth, сюда не входит -
/// у этого ожидания свой отдельный предел (S-009).
const CONNECT_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

fn connect_timeout_error() -> ApiError {
    ApiError::from_parts(
        "Подключение заняло слишком много времени. Проверьте сеть и адрес сервера, затем повторите попытку",
        "timeout",
        None,
        None,
    )
}

/// Оборачивает часть попытки подключения общим пределом времени (S-004) и
/// превращает истечение в вид ошибки `timeout` - error-kinds-and-messages.md
/// не переопределяется, код ошибки берётся из уже существующего набора.
async fn with_connect_timeout<F, T>(future: F) -> CmdResult<T>
where
    F: std::future::Future<Output = CmdResult<T>>,
{
    match tokio::time::timeout(CONNECT_COMMAND_TIMEOUT, future).await {
        Ok(result) => result,
        Err(_) => Err(connect_timeout_error()),
    }
}

/// Та же обёртка, но с бюджетом, уменьшенным на `elapsed_before` - часть
/// попытки, которая уже прошла раньше в этом же вызове команды (S-004: предел
/// один на весь вызов целиком, а не отдельный на каждый его сетевой этап).
/// Используется там, где после исключённого из предела ожидания (S-009, вход
/// в браузере) идёт вторая сетевая часть одного и того же вызова.
async fn with_connect_timeout_remaining<F, T>(
    elapsed_before: std::time::Duration,
    future: F,
) -> CmdResult<T>
where
    F: std::future::Future<Output = CmdResult<T>>,
{
    let remaining = CONNECT_COMMAND_TIMEOUT.saturating_sub(elapsed_before);
    match tokio::time::timeout(remaining, future).await {
        Ok(result) => result,
        Err(_) => Err(connect_timeout_error()),
    }
}

/// Сообщает интерфейсу подтверждённый этап попытки подключения (S-002, S-003).
/// Событие адресовано конкретному адресу почты - экран решает сам, относится
/// ли оно к попытке, которая на нём сейчас активна (S-016). `attempt_id` -
/// номер попытки, полученный от интерфейса при запуске команды (F7): интерфейс
/// сверяет его с номером, активным сейчас на экране, а не только адрес и
/// занятость кнопки - иначе позднее событие прежней попытки того же адреса
/// могло бы изменить текст уже новой попытки.
#[derive(Clone, Serialize)]
struct ConnectStageEvent<'a> {
    email: &'a str,
    stage: &'a str,
    attempt_id: i64,
}

fn emit_connect_stage(app: &AppHandle, email: &str, stage: &str, attempt_id: i64) {
    let _ = app.emit(
        "truemail-connect-stage",
        ConnectStageEvent {
            email,
            stage,
            attempt_id,
        },
    );
}

/// S-015: не более одной активной попытки подключения на адрес почты во всей
/// программе - реестр общий для мастера и настроек, поэтому вторая попытка из
/// любого другого окна отклоняется, пока не завершится первая. Запись в
/// реестре снимается при уничтожении guard - успехом, ошибкой или истечением
/// общего предела времени.
struct ConnectAttemptGuard {
    registry: Arc<tokio::sync::Mutex<HashSet<String>>>,
    email: String,
}

impl ConnectAttemptGuard {
    async fn acquire(
        registry: &Arc<tokio::sync::Mutex<HashSet<String>>>,
        email: &str,
    ) -> CmdResult<Self> {
        let mut active = registry.lock().await;
        if !active.insert(email.to_owned()) {
            return Err(ApiError::from_parts(
                "Подключение этого адреса уже выполняется в другом окне. Дождитесь его завершения.",
                "connect_in_progress",
                None,
                None,
            ));
        }
        Ok(Self {
            registry: registry.clone(),
            email: email.to_owned(),
        })
    }
}

impl Drop for ConnectAttemptGuard {
    fn drop(&mut self) {
        let registry = self.registry.clone();
        let email = std::mem::take(&mut self.email);
        // Drop синхронный - снятие записи из реестра уходит отдельной задачей.
        tokio::spawn(async move {
            registry.lock().await.remove(&email);
        });
    }
}

/// Последний подтверждённый этап и вид подключения для S-008 - обычная
/// `Cell` здесь не годится: она никогда не `Sync`, а тело команды Tauri
/// должно остаться `Send`-совместимым future (значение живёт внутри одного
/// вызова команды и никогда не покидает поток исполнителя одновременно).
struct StageCell(std::sync::Mutex<&'static str>);

impl StageCell {
    fn new(value: &'static str) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    fn set(&self, value: &'static str) {
        *self.0.lock().unwrap() = value;
    }

    fn get(&self) -> &'static str {
        *self.0.lock().unwrap()
    }
}

/// S-008: журнал неуспешной попытки подключения - вид подключения, последний
/// подтверждённый этап, длительность и машиночитаемый вид ошибки; ни пароль,
/// ни код OAuth, ни полный адрес в запись не попадают.
fn log_connect_failure(
    connection_kind: &str,
    stage: &str,
    started: std::time::Instant,
    email: &str,
    error: &ApiError,
) {
    let parts = error.parts();
    tracing::warn!(
        connection_kind,
        stage,
        duration_ms = started.elapsed().as_millis() as u64,
        error_kind = parts.kind,
        email = %truemail_core::logging::mask_email(email),
        "попытка подключения аккаунта не удалась"
    );
}

#[tauri::command]
pub async fn begin_account_connection(
    app: AppHandle,
    state: State<'_, AppState>,
    email: String,
    attempt_id: i64,
) -> CmdResult<PendingOAuthResponse> {
    let core = core(&state).await?;
    let email = email.trim().to_lowercase();
    // S-015: реестр активных попыток общий для мастера и настроек - вторая
    // попытка того же адреса из любого другого окна отклоняется, пока не
    // завершится первая.
    let _attempt_guard = ConnectAttemptGuard::acquire(&state.connecting_addresses, &email).await?;
    let started = std::time::Instant::now();
    // Последний подтверждённый этап и вид подключения - только для записи в
    // журнал неуспешной попытки (S-008); на успешный путь не влияют.
    let stage = StageCell::new("detecting");
    let connection_kind = StageCell::new("detect");
    // Определение провайдера - быстрый сетевой шаг (DNS), укладывается в
    // общий предел команды (S-004) целиком. discover_provider не возвращает
    // Result - оборачиваем в async-блок, чтобы совпасть с сигнатурой
    // with_connect_timeout.
    let config = match with_connect_timeout(async {
        Ok(truemail_core::account::discover_provider(&email).await)
    })
    .await
    {
        Ok(config) => config,
        Err(error) => {
            log_connect_failure(connection_kind.get(), stage.get(), started, &email, &error);
            return Err(error);
        }
    };
    // S-004: предел один на весь вызов, а не отдельный на каждый его этап -
    // время, уже потраченное на определение провайдера, вычитается из бюджета
    // второй сетевой части (обмен кода на токен и сохранение аккаунта), иначе
    // медленный DNS и медленный обмен токена вместе получили бы до 240 секунд.
    let phase1_elapsed = started.elapsed();
    let pkce = truemail_core::account::generate_pkce();
    let oauth_state = truemail_core::account::generate_state();
    let outcome: CmdResult<PendingOAuthResponse> = async {
        match config.provider {
            truemail_core::model::Provider::Yandex => {
                connection_kind.set("yandex_oauth");
                let client_id = yandex_client_id()?;
                // Redirect URI должен быть зарегистрирован в OAuth-приложении
                // Яндекса с точным scheme/host/port/path.
                let redirect_uri = configured_yandex_redirect_uri();
                let redirect = url::Url::parse(&redirect_uri).map_err(|error| ApiError {
                    message: format!("неверный TRUEMAIL_YANDEX_REDIRECT_URI: {error}"),
                })?;
                if redirect.scheme() != "http"
                    || !matches!(redirect.host_str(), Some("127.0.0.1" | "localhost"))
                {
                    return Err(ApiError {
                        message:
                            "Яндекс OAuth callback должен быть локальным http://127.0.0.1 адресом"
                                .into(),
                    });
                }
                let port = redirect.port().ok_or_else(|| ApiError {
                    message: "в TRUEMAIL_YANDEX_REDIRECT_URI должен быть указан порт".into(),
                })?;
                let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
                    .await
                    .map_err(|error| ApiError {
                        message: format!(
                            "не удалось открыть Яндекс OAuth callback на порту {port}: {error}"
                        ),
                    })?;
                let url = truemail_core::account::yandex_authorize_url(
                    &client_id,
                    &email,
                    &oauth_state,
                    &pkce.challenge,
                    &redirect_uri,
                )?;
                open_in_yandex_browser(&app, &url)?;
                // S-009: время, пока пользователь входит в браузере, не считается
                // в общий предел команды - у ожидания свой предел (300 секунд)
                // внутри receive_oauth_callback.
                stage.set("waiting_code");
                let Some(code) = wait_for_oauth_code(
                    &state.oauth_waits,
                    &app,
                    &email,
                    attempt_id,
                    listener,
                    OAuthCallbackTarget {
                        state: &oauth_state,
                        path: redirect.path(),
                        provider: "Яндекс",
                    },
                )
                .await?
                else {
                    return Ok(PendingOAuthResponse::cancelled());
                };
                stage.set("checking_server");
                emit_connect_stage(&app, &email, "checking_server", attempt_id);
                let connected = with_connect_timeout_remaining(phase1_elapsed, async {
                    let token = truemail_core::account::exchange_yandex_code(
                        &client_id,
                        &code,
                        &pkce.verifier,
                        &redirect_uri,
                    )
                    .await?;
                    let display_name = email.split('@').next().unwrap_or(&email).to_owned();
                    // F7: этап сохранения аккаунта раньше не публиковался вовсе.
                    emit_connect_stage(&app, &email, "saving", attempt_id);
                    let connected = core
                        .accounts
                        .add_yandex_oauth(&email, &display_name, token)
                        .await?;
                    Ok(connected)
                })
                .await?;
                let account = connected.account.clone();
                let response = connected_response(connected);
                spawn_initial_mail_sync(&app, &state, core, account).await;
                Ok(PendingOAuthResponse {
                    mode: "connected".into(),
                    state: None,
                    connected: Some(response),
                    password_config: None,
                })
            }
            truemail_core::model::Provider::Gmail => {
                connection_kind.set("gmail_oauth");
                let (client_id, client_secret) = google_client_credentials()?;
                let client_secret = Zeroizing::new(client_secret);
                let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .map_err(|error| ApiError {
                        message: format!("не удалось открыть локальный OAuth callback: {error}"),
                    })?;
                let port = listener
                    .local_addr()
                    .map_err(|error| ApiError {
                        message: format!("не удалось определить OAuth callback: {error}"),
                    })?
                    .port();
                let callback_path = "/oauth/google/callback";
                let redirect_uri = format!("http://127.0.0.1:{port}{callback_path}");
                let url = truemail_core::account::google_authorize_url(
                    &client_id,
                    &email,
                    &oauth_state,
                    &pkce.challenge,
                    &redirect_uri,
                )?;
                open_in_yandex_browser(&app, &url)?;
                stage.set("waiting_code");
                let Some(code) = wait_for_oauth_code(
                    &state.oauth_waits,
                    &app,
                    &email,
                    attempt_id,
                    listener,
                    OAuthCallbackTarget {
                        state: &oauth_state,
                        path: callback_path,
                        provider: "Google",
                    },
                )
                .await?
                else {
                    return Ok(PendingOAuthResponse::cancelled());
                };
                stage.set("checking_server");
                emit_connect_stage(&app, &email, "checking_server", attempt_id);
                let connected = with_connect_timeout_remaining(phase1_elapsed, async {
                    let token = truemail_core::account::exchange_google_code(
                        &client_id,
                        &client_secret,
                        &code,
                        &pkce.verifier,
                        &redirect_uri,
                    )
                    .await?;
                    let display_name = email.split('@').next().unwrap_or(&email).to_owned();
                    // F7: этап сохранения аккаунта раньше не публиковался вовсе.
                    emit_connect_stage(&app, &email, "saving", attempt_id);
                    let connected = core
                        .accounts
                        .add_gmail_oauth(&email, &display_name, token)
                        .await?;
                    Ok(connected)
                })
                .await?;
                let account = connected.account.clone();
                let response = connected_response(connected);
                spawn_initial_mail_sync(&app, &state, core, account).await;
                Ok(PendingOAuthResponse {
                    mode: "connected".into(),
                    state: None,
                    connected: Some(response),
                    password_config: None,
                })
            }
            truemail_core::model::Provider::Outlook => {
                connection_kind.set("outlook_oauth");
                let client_id = microsoft_client_id()?;
                let tenant = configured_microsoft_tenant();
                let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .map_err(|error| ApiError {
                        message: format!("не удалось открыть локальный OAuth callback: {error}"),
                    })?;
                let port = listener
                    .local_addr()
                    .map_err(|error| ApiError {
                        message: format!("не удалось определить OAuth callback: {error}"),
                    })?
                    .port();
                let callback_path = "/oauth/microsoft/callback";
                let redirect_uri = format!("http://127.0.0.1:{port}{callback_path}");
                let url = truemail_core::account::microsoft_authorize_url(
                    &client_id,
                    &tenant,
                    &email,
                    &oauth_state,
                    &pkce.challenge,
                    &redirect_uri,
                )?;
                open_in_yandex_browser(&app, &url)?;
                stage.set("waiting_code");
                let Some(code) = wait_for_oauth_code(
                    &state.oauth_waits,
                    &app,
                    &email,
                    attempt_id,
                    listener,
                    OAuthCallbackTarget {
                        state: &oauth_state,
                        path: callback_path,
                        provider: "Microsoft",
                    },
                )
                .await?
                else {
                    return Ok(PendingOAuthResponse::cancelled());
                };
                stage.set("checking_server");
                emit_connect_stage(&app, &email, "checking_server", attempt_id);
                let connected = with_connect_timeout_remaining(phase1_elapsed, async {
                    let token = truemail_core::account::exchange_microsoft_code(
                        &client_id,
                        &tenant,
                        &code,
                        &pkce.verifier,
                        &redirect_uri,
                    )
                    .await?;
                    let display_name = email.split('@').next().unwrap_or(&email).to_owned();
                    // F7: этап сохранения аккаунта раньше не публиковался вовсе.
                    emit_connect_stage(&app, &email, "saving", attempt_id);
                    let connected = core
                        .accounts
                        .add_outlook_oauth(&email, &display_name, token)
                        .await?;
                    Ok(connected)
                })
                .await?;
                let account = connected.account.clone();
                let response = connected_response(connected);
                spawn_initial_mail_sync(&app, &state, core, account).await;
                Ok(PendingOAuthResponse {
                    mode: "connected".into(),
                    state: None,
                    connected: Some(response),
                    password_config: None,
                })
            }
            Provider::Mailru | Provider::Icloud | Provider::Generic => {
                connection_kind.set("password_detect");
                let domain = email.rsplit('@').next().unwrap_or_default();
                Ok(PendingOAuthResponse {
                    mode: "password".into(),
                    state: None,
                    connected: None,
                    password_config: Some(PasswordConnectionInfo {
                        provider: config.provider,
                        backend_kind: config.backend_kind,
                        username: email.clone(),
                        imap: if config.backend_kind == BackendKind::Jmap {
                            None
                        } else {
                            Some(config.imap.unwrap_or(ServerConfig {
                                host: format!("imap.{domain}"),
                                port: 993,
                                security: Security::Ssl,
                                tls_insecure: false,
                            }))
                        },
                        smtp: if config.backend_kind == BackendKind::Jmap {
                            None
                        } else {
                            config.smtp.or_else(|| {
                                (!domain.is_empty()).then(|| ServerConfig {
                                    host: format!("smtp.{domain}"),
                                    port: 465,
                                    security: Security::Ssl,
                                    tls_insecure: false,
                                })
                            })
                        },
                        jmap_url: config.jmap_url,
                        ews_url: None,
                    }),
                })
            }
            Provider::Exchange => {
                connection_kind.set("password_detect");
                Ok(PendingOAuthResponse {
                    mode: "password".into(),
                    state: None,
                    connected: None,
                    // Autodiscover уточнит адрес EWS с учётными данными; из discover
                    // приходит только предполагаемый URL как подсказка для поля.
                    password_config: Some(PasswordConnectionInfo {
                        provider: Provider::Exchange,
                        backend_kind: BackendKind::Ews,
                        username: email.clone(),
                        imap: None,
                        smtp: None,
                        jmap_url: None,
                        ews_url: config.ews_url,
                    }),
                })
            }
        }
    }
    .await;
    if let Err(error) = &outcome {
        log_connect_failure(connection_kind.get(), stage.get(), started, &email, error);
    }
    outcome
}

/// Stops the OAuth sign-in wait of the address; `false` when no wait is running.
#[tauri::command]
pub async fn cancel_account_connect(state: State<'_, AppState>, email: String) -> CmdResult<bool> {
    let email = email.trim().to_lowercase();
    Ok(cancel_oauth_wait(&state.oauth_waits, &state.connecting_addresses, &email).await)
}

fn parse_security(value: &str) -> CmdResult<Security> {
    match value {
        "ssl" => Ok(Security::Ssl),
        "starttls" => Ok(Security::Starttls),
        _ => Err(ApiError {
            message: "выберите SSL/TLS или STARTTLS".into(),
        }),
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn complete_password_imap(
    app: AppHandle,
    state: State<'_, AppState>,
    email: String,
    username: String,
    password: String,
    provider: Provider,
    imap_host: String,
    imap_port: u16,
    imap_security: String,
    smtp_host: String,
    smtp_port: u16,
    smtp_security: String,
    // Не проверять сертификат серверов этого ящика (issue #118). Задаётся в
    // мастере: сервер с самоподписанным сертификатом иначе не проходит
    // подключение вовсе, и до настроек ящика дело не доходит.
    tls_insecure: Option<bool>,
    attempt_id: i64,
) -> CmdResult<ConnectedAccount> {
    let email = email.trim().to_lowercase();
    // S-015: одна активная попытка на адрес во всей программе.
    let _attempt_guard = ConnectAttemptGuard::acquire(&state.connecting_addresses, &email).await?;
    let started = std::time::Instant::now();
    let outcome: CmdResult<ConnectedAccount> = with_connect_timeout(async {
        let username = username.trim();
        if username.is_empty() || imap_host.trim().is_empty() {
            return Err(ApiError {
                message: "укажите имя пользователя и IMAP-сервер".into(),
            });
        }
        if !matches!(
            provider,
            Provider::Mailru | Provider::Icloud | Provider::Generic
        ) {
            return Err(ApiError {
                message: "этот способ входа не подходит выбранному провайдеру".into(),
            });
        }
        let config = truemail_core::account::ProviderConfig {
            provider,
            backend_kind: BackendKind::Imap,
            auth_kind: if provider == Provider::Generic {
                AuthKind::Password
            } else {
                AuthKind::AppPassword
            },
            imap: Some(ServerConfig {
                host: imap_host.trim().to_owned(),
                port: imap_port,
                security: parse_security(&imap_security)?,
                tls_insecure: tls_insecure.unwrap_or(false),
            }),
            smtp: (!smtp_host.trim().is_empty())
                .then(|| {
                    Ok::<_, ApiError>(ServerConfig {
                        host: smtp_host.trim().to_owned(),
                        port: smtp_port,
                        security: parse_security(&smtp_security)?,
                        tls_insecure: tls_insecure.unwrap_or(false),
                    })
                })
                .transpose()?,
            ews_url: None,
            jmap_url: None,
        };
        let core = core(&state).await?;
        emit_connect_stage(&app, &email, "checking_server", attempt_id);
        let display_name = email.split('@').next().unwrap_or(&email).to_owned();
        // F7: этап сохранения аккаунта раньше не публиковался вовсе.
        emit_connect_stage(&app, &email, "saving", attempt_id);
        let connected = core
            .accounts
            .add_password_imap(&email, &display_name, username, &password, &config)
            .await?;
        let account = connected.account.clone();
        let response = connected_response(connected);
        spawn_initial_mail_sync(&app, &state, core, account).await;
        Ok(response)
    })
    .await;
    if let Err(error) = &outcome {
        log_connect_failure("imap", "checking_server", started, &email, error);
    }
    outcome
}

#[tauri::command]
pub async fn complete_exchange_ews(
    app: AppHandle,
    state: State<'_, AppState>,
    email: String,
    username: String,
    password: String,
    server_hint: String,
    attempt_id: i64,
) -> CmdResult<ConnectedAccount> {
    let email = email.trim().to_lowercase();
    let _attempt_guard = ConnectAttemptGuard::acquire(&state.connecting_addresses, &email).await?;
    let started = std::time::Instant::now();
    let outcome: CmdResult<ConnectedAccount> = with_connect_timeout(async {
        let username = username.trim();
        if username.is_empty() {
            return Err(ApiError {
                message: "укажите DOMAIN\\user, UPN или адрес пользователя Exchange".into(),
            });
        }
        let core = core(&state).await?;
        // Автопоиск (S-012) и проверка учётных данных (S-013) на пониженных
        // пределах одного соединения (S-014) выполняются внутри add_exchange_ews;
        // с точки зрения интерфейса это один этап "проверяю сервер".
        emit_connect_stage(&app, &email, "checking_server", attempt_id);
        let display_name = email.split('@').next().unwrap_or(&email).to_owned();
        // F7: этап сохранения аккаунта раньше не публиковался вовсе.
        emit_connect_stage(&app, &email, "saving", attempt_id);
        let connected = core
            .accounts
            .add_exchange_ews(
                &email,
                &display_name,
                username,
                &password,
                (!server_hint.trim().is_empty()).then_some(server_hint.trim()),
            )
            .await?;
        let account = connected.account.clone();
        let response = connected_response(connected);
        spawn_initial_mail_sync(&app, &state, core, account).await;
        Ok(response)
    })
    .await;
    if let Err(error) = &outcome {
        log_connect_failure("ews", "checking_server", started, &email, error);
    }
    outcome
}

#[tauri::command]
pub async fn complete_jmap(
    app: AppHandle,
    state: State<'_, AppState>,
    email: String,
    username: String,
    password: String,
    session_url: String,
    attempt_id: i64,
) -> CmdResult<ConnectedAccount> {
    let email = email.trim().to_lowercase();
    let _attempt_guard = ConnectAttemptGuard::acquire(&state.connecting_addresses, &email).await?;
    let started = std::time::Instant::now();
    let outcome: CmdResult<ConnectedAccount> = with_connect_timeout(async {
        let username = username.trim();
        if username.is_empty() || session_url.trim().is_empty() {
            return Err(ApiError {
                message: "укажите имя пользователя и JMAP Session URL".into(),
            });
        }
        let core = core(&state).await?;
        emit_connect_stage(&app, &email, "checking_server", attempt_id);
        let display_name = email.split('@').next().unwrap_or(&email).to_owned();
        // F7: этап сохранения аккаунта раньше не публиковался вовсе.
        emit_connect_stage(&app, &email, "saving", attempt_id);
        let connected = core
            .accounts
            .add_jmap_password(
                &email,
                &display_name,
                username,
                &password,
                session_url.trim(),
            )
            .await?;
        let account = connected.account.clone();
        let response = connected_response(connected);
        spawn_initial_mail_sync(&app, &state, core, account).await;
        Ok(response)
    })
    .await;
    if let Err(error) = &outcome {
        log_connect_failure("jmap", "checking_server", started, &email, error);
    }
    outcome
}

#[tauri::command]
pub async fn complete_yandex_oauth(
    app: AppHandle,
    state: State<'_, AppState>,
    oauth_state: String,
    code: String,
    attempt_id: i64,
) -> CmdResult<ConnectedAccount> {
    let code = Zeroizing::new(code);
    let core = core(&state).await?;
    let pending = state
        .oauth
        .lock()
        .await
        .get(&oauth_state)
        .cloned()
        .ok_or_else(|| ApiError {
            message: "OAuth-сессия не найдена или устарела".into(),
        })?;
    let email = pending.email.trim().to_lowercase();
    let _attempt_guard = ConnectAttemptGuard::acquire(&state.connecting_addresses, &email).await?;
    let started = std::time::Instant::now();
    let outcome: CmdResult<ConnectedAccount> = with_connect_timeout(async {
        emit_connect_stage(&app, &email, "checking_server", attempt_id);
        let token = truemail_core::account::exchange_yandex_code(
            &pending.client_id,
            &code,
            &pending.verifier,
            "https://oauth.yandex.ru/verification_code",
        )
        .await?;
        state.oauth.lock().await.remove(&oauth_state);
        let display_name = email.split('@').next().unwrap_or(&email).to_owned();
        // F7: этап сохранения аккаунта раньше не публиковался вовсе.
        emit_connect_stage(&app, &email, "saving", attempt_id);
        let connected = core
            .accounts
            .add_yandex_oauth(&email, &display_name, token)
            .await?;
        let account = connected.account.clone();
        let response = connected_response(connected);
        spawn_initial_mail_sync(&app, &state, core, account).await;
        Ok(response)
    })
    .await;
    if let Err(error) = &outcome {
        log_connect_failure("yandex_oauth", "checking_server", started, &email, error);
    }
    outcome
}

/// Список инструментов внешнего API (для справки/настроек).
#[tauri::command]
pub fn api_tools() -> Vec<McpTool> {
    mcp_tools()
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalApiStatus {
    pub running: bool,
    pub port: Option<u16>,
    pub url: Option<String>,
}

#[tauri::command]
pub async fn external_api_status(state: State<'_, AppState>) -> CmdResult<ExternalApiStatus> {
    let server = state.api_server.lock().await;
    let port = server.as_ref().map(|server| server.port);
    Ok(ExternalApiStatus {
        running: port.is_some(),
        port,
        url: port.map(|port| format!("http://127.0.0.1:{port}")),
    })
}

#[tauri::command]
pub async fn start_external_api(
    state: State<'_, AppState>,
    port: Option<u16>,
) -> CmdResult<ExternalApiStatus> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let mut server = state.api_server.lock().await;
    if let Some(running) = server.as_ref() {
        return Ok(ExternalApiStatus {
            running: true,
            port: Some(running.port),
            url: Some(format!("http://127.0.0.1:{}", running.port)),
        });
    }
    let prepared = truemail_core::api::prepare_server(port.unwrap_or(34981)).await?;
    let actual_port = prepared.port();
    core.db.record_external_api_start(actual_port).await?;
    *server = Some(prepared.start(core));
    Ok(ExternalApiStatus {
        running: true,
        port: Some(actual_port),
        url: Some(format!("http://127.0.0.1:{actual_port}")),
    })
}

#[tauri::command]
pub async fn stop_external_api(state: State<'_, AppState>) -> CmdResult<ExternalApiStatus> {
    let _storage = state.storage_work.read().await;
    let core = core(&state).await?;
    let mut server = state.api_server.lock().await;
    core.db.set_setting("external_api_enabled", "0").await?;
    stop_running_api(&mut server).await;
    Ok(ExternalApiStatus {
        running: false,
        port: None,
        url: None,
    })
}

async fn stop_running_api(server: &mut Option<truemail_core::api::RunningApiServer>) {
    if let Some(running) = server.take() {
        running.stop().await;
    }
}

#[tauri::command]
pub async fn list_api_clients(state: State<'_, AppState>) -> CmdResult<Vec<ApiClient>> {
    let core = core(&state).await?;
    Ok(truemail_core::api::list_clients(core.as_ref()).await?)
}

#[tauri::command]
pub async fn create_api_client(
    state: State<'_, AppState>,
    name: String,
    caps: Vec<Capability>,
) -> CmdResult<CreatedApiClient> {
    let core = core(&state).await?;
    Ok(truemail_core::api::create_client(core.as_ref(), &name, caps).await?)
}

#[tauri::command]
pub async fn revoke_api_client(state: State<'_, AppState>, client_id: i64) -> CmdResult<bool> {
    let core = core(&state).await?;
    Ok(truemail_core::api::revoke_client(core.as_ref(), client_id).await?)
}

#[tauri::command]
pub async fn list_api_audit(
    state: State<'_, AppState>,
    limit: Option<i64>,
) -> CmdResult<Vec<ApiAuditEntry>> {
    let core = core(&state).await?;
    Ok(truemail_core::api::list_audit(core.as_ref(), limit.unwrap_or(50)).await?)
}

#[tauri::command]
pub async fn clear_api_audit(state: State<'_, AppState>) -> CmdResult<u64> {
    let core = core(&state).await?;
    Ok(truemail_core::api::clear_audit(core.as_ref()).await?)
}

#[tauri::command]
pub fn localization_catalog(locale: String) -> HashMap<String, String> {
    truemail_core::i18n::I18n::new(&locale).catalog()
}

#[cfg(test)]
mod update_package_tests {
    use super::*;

    #[test]
    fn digest_changes_with_content() {
        // Отпечаток скачанного пакета - единственная защита от подмены файла
        // между загрузкой (там проверяется подпись) и установкой.
        assert_eq!(sha256_hex(b"truemail"), sha256_hex(b"truemail"));
        assert_ne!(sha256_hex(b"truemail"), sha256_hex(b"truemai1"));
        assert_eq!(sha256_hex(b"").len(), 64);
    }

    #[test]
    fn cleanup_removes_every_package_but_the_kept_one() {
        let dir =
            std::env::temp_dir().join(format!("truemail-updates-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("каталог создан");
        let keep = dir.join("truemail-0.3.0.update");
        let stale = dir.join("truemail-0.2.3.update");
        let partial = dir.join("truemail-0.3.0.update.part");
        for file in [&keep, &stale, &partial] {
            std::fs::write(file, b"package").expect("пакет записан");
        }
        remove_stale_update_files(&dir, Some(&keep));
        assert!(keep.exists());
        assert!(!stale.exists());
        assert!(!partial.exists());
        // Уборка при запуске сносит и последний пакет: проверять его подпись
        // после перезапуска нечем.
        remove_stale_update_files(&dir, None);
        assert!(!keep.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn gmail_realtime_uses_first_snapshot_as_baseline() {
        let mut observed = HashMap::new();
        assert_eq!(
            observe_gmail_message_ids(&mut observed, 7, vec!["old".into()]),
            None
        );
        assert_eq!(
            observe_gmail_message_ids(&mut observed, 7, vec!["new".into(), "old".into()]),
            Some(vec!["new".into()])
        );
        assert_eq!(
            observe_gmail_message_ids(&mut observed, 7, vec!["new".into(), "old".into()]),
            Some(Vec::new())
        );
    }

    #[test]
    fn notifies_only_new_mail_after_baseline() {
        assert!(
            notification_ids(&InboxSyncResult {
                downloaded: 50,
                new_messages: 50,
                had_baseline: false,
                new_message_ids: vec![1, 2, 3],
                changed: true,
            })
            .is_empty(),
            "первый проход без базовой линии не должен вываливать историю"
        );
        assert_eq!(
            notification_ids(&InboxSyncResult {
                downloaded: 2,
                new_messages: 1,
                had_baseline: true,
                new_message_ids: vec![42],
                changed: true,
            })
            .to_vec(),
            vec![42_i64]
        );
        assert!(
            notification_ids(&InboxSyncResult {
                downloaded: 1,
                new_messages: 0,
                had_baseline: true,
                new_message_ids: vec![],
                changed: true,
            })
            .is_empty()
        );
    }

    #[test]
    fn dedupe_notified_drops_ids_already_shown() {
        let mut notified = HashSet::new();
        assert_eq!(
            dedupe_notified(&mut notified, &[1, 2, 3]),
            vec![1, 2, 3],
            "первый проход - все id новые"
        );
        assert_eq!(
            dedupe_notified(&mut notified, &[2, 3, 4]),
            vec![4],
            "2 и 3 уже показывались другим путём"
        );
        assert!(
            dedupe_notified(&mut notified, &[]).is_empty(),
            "пустой вход - пустой результат"
        );
    }

    #[test]
    fn dedupe_notified_clears_set_when_it_grows_too_large() {
        let mut notified: HashSet<i64> = (0..1000).collect();
        let fresh = dedupe_notified(&mut notified, &[1000]);
        assert_eq!(fresh, vec![1000]);
        assert!(
            notified.is_empty(),
            "множество должно быть очищено после превышения предела"
        );
    }

    #[test]
    fn update_manifest_is_public_and_uses_https() {
        let endpoint = url::Url::parse(DEFAULT_UPDATE_ENDPOINT).unwrap();
        assert_eq!(endpoint.scheme(), "https");
        assert_eq!(endpoint.host_str(), Some("github.com"));
        assert!(endpoint.path().ends_with("/latest.json"));
    }
}

#[cfg(test)]
mod calendar_change_notify_tests {
    use super::*;

    fn change(
        kind: CalendarChangeKind,
        start: Option<&str>,
        previous_start: Option<&str>,
        location: Option<&str>,
    ) -> CalendarChange {
        CalendarChange {
            kind,
            calendar_id: 1,
            event_id: 42,
            summary: "Обсуждение релиза".to_owned(),
            start: start.map(str::to_owned),
            previous_start: previous_start.map(str::to_owned),
            previous_summary: Some("Планёрка".to_owned()),
            location: location.map(str::to_owned),
            organizer: Some("lead@example.com".to_owned()),
            attendee_count: 3,
        }
    }

    #[test]
    fn is_future_calendar_change_drops_past_events() {
        let now = chrono::Utc::now();
        let yesterday = (now - chrono::Duration::days(1)).to_rfc3339();
        let in_an_hour = (now + chrono::Duration::hours(1)).to_rfc3339();
        let past = change(
            CalendarChangeKind::Rescheduled,
            Some(&yesterday),
            None,
            None,
        );
        let future = change(
            CalendarChangeKind::Rescheduled,
            Some(&in_an_hour),
            None,
            None,
        );
        let unparsable = change(CalendarChangeKind::Created, Some("не дата"), None, None);
        assert!(
            !is_future_calendar_change(&past, now),
            "встреча, которая уже была вчера, не должна уведомляться"
        );
        assert!(is_future_calendar_change(&future, now));
        assert!(
            is_future_calendar_change(&unparsable, now),
            "нераспознанная дата не должна молча скрывать изменение"
        );
    }

    #[test]
    fn calendar_change_key_distinguishes_kind_on_same_event() {
        let rescheduled = change(
            CalendarChangeKind::Rescheduled,
            Some("2026-07-21T10:00:00Z"),
            None,
            None,
        );
        let cancelled = change(
            CalendarChangeKind::Cancelled,
            Some("2026-07-21T10:00:00Z"),
            None,
            None,
        );
        assert_ne!(
            calendar_change_key(&rescheduled),
            calendar_change_key(&cancelled),
            "перенос и последующая отмена одной встречи - разные ключи дедупа"
        );
    }

    #[test]
    fn format_event_local_has_no_seconds_or_timezone_suffix() {
        use chrono::TimeZone;
        let value = chrono::Utc
            .with_ymd_and_hms(2026, 7, 20, 10, 30, 0)
            .unwrap();
        let text = format_event_local(value);
        assert_eq!(text.matches(':').count(), 1, "часы:минуты без секунд");
        assert!(
            !text.contains('Z') && !text.contains('+'),
            "без суффикса таймзоны: {text}"
        );
    }

    #[test]
    fn calendar_change_payload_texts_match_kind_ru() {
        let catalog = truemail_core::i18n::I18n::new("ru");
        let rescheduled = change(
            CalendarChangeKind::Rescheduled,
            Some("2026-07-21T11:30:00Z"),
            Some("2026-07-20T10:00:00Z"),
            None,
        );
        let payload = calendar_change_payload(1, &rescheduled, &catalog);
        assert_eq!(payload["change"], "rescheduled");
        assert_eq!(payload["subject"], "Обсуждение релиза");
        let preview = payload["preview"].as_str().unwrap().to_owned();
        assert!(
            preview.contains("было") && preview.contains("стало"),
            "{preview}"
        );

        let cancelled = change(
            CalendarChangeKind::Cancelled,
            Some("2026-07-21T11:30:00Z"),
            None,
            None,
        );
        let payload = calendar_change_payload(1, &cancelled, &catalog);
        assert_eq!(payload["change"], "cancelled");
        assert!(
            payload["preview"]
                .as_str()
                .unwrap()
                .contains("Была назначена")
        );

        let location = change(
            CalendarChangeKind::LocationChanged,
            Some("2026-07-21T11:30:00Z"),
            None,
            Some(" Переговорка 3 "),
        );
        let payload = calendar_change_payload(1, &location, &catalog);
        assert_eq!(payload["change"], "location");
        assert_eq!(payload["preview"], "Новое место: Переговорка 3");

        let location_removed = change(
            CalendarChangeKind::LocationChanged,
            Some("2026-07-21T11:30:00Z"),
            None,
            None,
        );
        let payload = calendar_change_payload(1, &location_removed, &catalog);
        assert_eq!(payload["preview"], "Место встречи убрано");

        let attendees = change(
            CalendarChangeKind::AttendeesChanged,
            Some("2026-07-21T11:30:00Z"),
            None,
            None,
        );
        let payload = calendar_change_payload(1, &attendees, &catalog);
        assert_eq!(payload["change"], "attendees");
        assert_eq!(payload["preview"], "Изменился список участников");

        let created = change(
            CalendarChangeKind::Created,
            Some("2026-07-21T11:30:00Z"),
            None,
            Some("Zoom"),
        );
        let payload = calendar_change_payload(1, &created, &catalog);
        assert_eq!(payload["change"], "created");
        // Дата форматируется в локальном поясе, поэтому час зависит от машины -
        // проверяем сам факт "когда и где", а не конкретное время.
        let preview = payload["preview"].as_str().unwrap().to_owned();
        assert!(
            preview.contains("2026") && preview.contains("Zoom"),
            "у новой встречи в карточке должны быть дата и место: {preview}"
        );
        assert_eq!(payload["brand"], "Календарь");

        let renamed = change(
            CalendarChangeKind::Renamed,
            Some("2026-07-21T11:30:00Z"),
            None,
            None,
        );
        let payload = calendar_change_payload(1, &renamed, &catalog);
        assert_eq!(payload["change"], "renamed");
        assert_eq!(payload["preview"], "Прежнее название: Планёрка");
    }

    #[test]
    fn calendar_change_details_lists_organizer_and_attendee_count() {
        let catalog = truemail_core::i18n::I18n::new("ru");
        let created = change(
            CalendarChangeKind::Created,
            Some("2026-07-21T11:30:00Z"),
            None,
            None,
        );
        assert_eq!(
            calendar_change_details(&created, &catalog),
            "Организатор: lead@example.com, участников: 3"
        );

        let mut lonely = created.clone();
        lonely.organizer = None;
        lonely.attendee_count = 0;
        assert!(
            calendar_change_details(&lonely, &catalog).is_empty(),
            "без организатора и участников строка не выводится, а не показывает \"участников: 0\""
        );
    }

    #[test]
    fn calendar_change_payload_texts_use_english_catalog() {
        let catalog = truemail_core::i18n::I18n::new("en");
        let rescheduled = change(
            CalendarChangeKind::Rescheduled,
            Some("2026-07-21T11:30:00Z"),
            Some("2026-07-20T10:00:00Z"),
            None,
        );
        let payload = calendar_change_payload(1, &rescheduled, &catalog);
        let preview = payload["preview"].as_str().unwrap().to_owned();
        assert!(
            preview.contains("was") && preview.contains("became"),
            "{preview}"
        );
        assert_eq!(payload["brand"], "Calendar");
        assert_eq!(payload["title"], "Event rescheduled");
    }

    #[test]
    fn calendar_change_cards_bundles_when_many() {
        let catalog = truemail_core::i18n::I18n::new("ru");
        let changes: Vec<CalendarChange> = (0..4)
            .map(|i| {
                let mut item = change(
                    CalendarChangeKind::Created,
                    Some("2026-07-21T10:00:00Z"),
                    None,
                    None,
                );
                item.event_id = i;
                item
            })
            .collect();
        let refs: Vec<&CalendarChange> = changes.iter().collect();

        let bundled = calendar_change_cards(99, &refs, &catalog);
        assert_eq!(
            bundled.len(),
            1,
            "больше порога - одна сводная карточка вместо потока"
        );
        assert_eq!(bundled[0]["change"], "bundle");
        assert_eq!(bundled[0]["count"], 4);

        let few = &refs[..3];
        let individual = calendar_change_cards(99, few, &catalog);
        assert_eq!(
            individual.len(),
            3,
            "не больше порога - карточка на каждое изменение"
        );
    }
}

#[cfg(test)]
mod attachment_name_tests {
    use super::*;

    #[test]
    fn keeps_plain_name_as_is() {
        assert_eq!(safe_attachment_name("report.pdf"), "report.pdf");
    }

    #[test]
    fn strips_unix_absolute_path_to_last_component() {
        assert_eq!(safe_attachment_name("/etc/passwd"), "passwd");
    }

    #[test]
    fn strips_windows_absolute_path_to_last_component() {
        assert_eq!(
            safe_attachment_name("C:\\Windows\\System32\\evil.exe"),
            "evil.exe"
        );
    }

    #[test]
    fn strips_parent_directory_traversal() {
        assert_eq!(safe_attachment_name("../../secrets.txt"), "secrets.txt");
        assert_eq!(
            safe_attachment_name("..\\..\\..\\secrets.txt"),
            "secrets.txt"
        );
    }

    #[test]
    fn replaces_bare_dot_and_dotdot_with_fallback() {
        assert_eq!(safe_attachment_name("."), "attachment");
        assert_eq!(safe_attachment_name(".."), "attachment");
        assert_eq!(safe_attachment_name(""), "attachment");
        assert_eq!(safe_attachment_name("   "), "attachment");
    }

    #[test]
    fn neutralizes_windows_reserved_device_names() {
        assert_eq!(safe_attachment_name("CON"), "_CON");
        assert_eq!(safe_attachment_name("con.txt"), "_con.txt");
        assert_eq!(safe_attachment_name("LPT1"), "_LPT1");
        assert_eq!(safe_attachment_name("COM9.log"), "_COM9.log");
        // Не зарезервированное имя не должно затрагиваться.
        assert_eq!(safe_attachment_name("CONTRACT.pdf"), "CONTRACT.pdf");
    }

    #[test]
    fn replaces_forbidden_windows_characters() {
        assert_eq!(
            safe_attachment_name("a<b>c:d\"e|f?g*h.txt"),
            "a_b_c_d_e_f_g_h.txt"
        );
    }

    #[test]
    fn trims_trailing_dots_and_spaces() {
        assert_eq!(safe_attachment_name("evil.. "), "evil");
    }

    #[tokio::test]
    async fn concurrent_attachment_saves_preserve_the_existing_file() {
        let directory = std::env::temp_dir().join(format!(
            "truemail-attachment-collision-{}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let original = directory.join("report.txt");
        std::fs::write(&original, b"existing").unwrap();
        let (first, second) = tokio::join!(
            save_new_attachment(original.clone(), b"first".to_vec()),
            save_new_attachment(original.clone(), b"second".to_vec()),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&original).unwrap(), b"existing");
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
        for file in [original, first, second] {
            std::fs::remove_file(file).unwrap();
        }
        std::fs::remove_dir(directory).unwrap();
    }
}

#[cfg(test)]
mod api_error_tests {
    use super::*;
    use truemail_core::ErrorKind;

    #[test]
    fn api_error_serializes_required_and_optional_fields() {
        let retry_at = chrono::Utc::now() + chrono::Duration::minutes(2);
        let error = ApiError::from(truemail_core::Error::RateLimited {
            backend: "test".into(),
            retry_at,
            message: "token=secret".into(),
            response_code: Some(429),
        })
        .with_account_id(17);
        let value = serde_json::to_value(error).unwrap();
        assert_eq!(value["kind"], "rate_limited");
        assert_eq!(value["account_id"], 17);
        assert_eq!(value["retry_at"], retry_at.to_rfc3339());
        assert!(value["message"].as_str().unwrap().contains("[скрыто]"));
        assert!(!value["message"].as_str().unwrap().contains("secret"));

        let legacy = serde_json::to_value(api_error("plain failure")).unwrap();
        assert_eq!(legacy["kind"], "unknown");
        assert!(legacy.get("account_id").is_none());
        assert!(legacy.get("retry_at").is_none());
    }

    #[test]
    fn sync_error_event_keeps_old_fields_and_adds_kind_and_message() {
        let cases = [
            (
                truemail_core::Error::classified_backend(
                    "imap",
                    ErrorKind::InvalidCredentials,
                    "login",
                ),
                "invalid_credentials",
            ),
            (
                truemail_core::Error::RateLimited {
                    backend: "gmail".into(),
                    retry_at: chrono::Utc::now(),
                    message: "quota".into(),
                    response_code: Some(429),
                },
                "rate_limited",
            ),
            (
                truemail_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NetworkUnreachable,
                    "offline",
                )),
                "network_unavailable",
            ),
        ];
        for (error, kind) in cases {
            let value = sync_error_state(9, "mail", "error", &error);
            assert_eq!(value["account_id"], 9);
            assert_eq!(value["scope"], "mail");
            assert_eq!(value["status"], "error");
            assert_eq!(value["error_kind"], kind);
            assert_eq!(value["error"], value["error_message"]);
        }
    }

    // mail-sync-visible-state.md, S-013: в цикле sync_accounts почта аккаунта
    // не синхронизировалась, а вспомогательные данные - да. Опубликованное
    // событие в этой ветке (commands.rs, match (mail, auxiliary) =>
    // (Err(mail_error), Ok(aux)) if supports_auxiliary) сообщает статус
    // "ready" с текстом ошибки внутри warnings - но запись в базу строится по
    // MailSyncOutcome::from_result(&mail) отдельно, до этого match, и не
    // должна превращаться в успех только из-за того, что итоговое событие
    // выглядит благополучно.
    #[test]
    fn partial_cycle_outcome_records_mail_failure_even_when_event_says_ready() {
        let mail: truemail_core::Result<()> = Err(truemail_core::Error::classified_backend(
            "imap",
            ErrorKind::Timeout,
            "нет ответа",
        ));
        let auxiliary: truemail_core::Result<truemail_core::storage::repo::AuxiliarySaveResult> =
            Ok(truemail_core::storage::repo::AuxiliarySaveResult::default());

        // Событие для этой ветки в sync_accounts - "ready" с предупреждением,
        // как и в реальном коде.
        let message =
            truemail_core::error::sanitize_error_message(&mail.as_ref().unwrap_err().to_string());
        let event = serde_json::json!({"account_id": 1, "scope": "all", "status": "ready", "warnings": [message], "error_kind": "timeout"});
        assert_eq!(event["status"], "ready");
        assert!(auxiliary.is_ok());

        // А запись в базу - неуспех именно почты, независимо от статуса события.
        match MailSyncOutcome::from_result(&mail) {
            MailSyncOutcome::Failure {
                kind, needs_reauth, ..
            } => {
                assert_eq!(kind, "timeout");
                assert!(!needs_reauth);
            }
            MailSyncOutcome::Success => panic!("почта завершилась ошибкой - ожидался Failure"),
        }
    }

    // F6: ChangePasswordApiError::message должен проходить ту же очистку,
    // что и общий ApiError, а не error.to_string() как есть - код (`code`) не
    // должен меняться по смыслу.
    #[test]
    fn f6_change_password_api_error_message_is_sanitized() {
        let source = truemail_core::account::ChangePasswordError::BackendUnavailable(
            "сервер ответил: token=secret123 login failed".into(),
        );
        let error: ChangePasswordApiError = source.into();
        assert_eq!(error.code, "backend_unavailable");
        assert!(!error.message.contains("secret123"), "{}", error.message);
        assert!(error.message.contains("[скрыто]"), "{}", error.message);
    }
}

// G1, G6 (error-kinds-and-messages.md, S-022): признак исчерпания повторов
// должен браться из реального счёта сбоев подряд по аккаунту, а не быть
// литералом. Три сбоя подряд исчерпывают повторы, успешный проход счёт
// обнуляет, и разные аккаунты друг другу не мешают.
#[cfg(test)]
mod mail_failures_tests {
    use super::{MailFailures, note_mail_failure, reset_mail_failures};
    use truemail_core::model::{LIMIT_SYNC_FAILURES_BEFORE_TOAST, LimitSet};

    /// Порог из значения первого запуска: настоящий путь берёт его из
    /// настроек, здесь база не открывается.
    fn default_threshold() -> u32 {
        LimitSet::defaults().get(LIMIT_SYNC_FAILURES_BEFORE_TOAST) as u32
    }
    use std::collections::HashMap;
    use std::sync::Arc;

    fn empty_registry() -> MailFailures {
        Arc::new(tokio::sync::Mutex::new(HashMap::new()))
    }

    #[tokio::test]
    async fn three_failures_in_a_row_exhaust_retries() {
        let failures = empty_registry();
        assert_eq!(default_threshold(), 3);
        assert!(
            !note_mail_failure(&failures, 1, default_threshold()).await,
            "первый сбой - рано шуметь"
        );
        assert!(
            !note_mail_failure(&failures, 1, default_threshold()).await,
            "второй сбой - тоже рано"
        );
        assert!(
            note_mail_failure(&failures, 1, default_threshold()).await,
            "третий сбой подряд исчерпывает повторы"
        );
        // Повторы уже исчерпаны - счёт продолжает расти, признак остаётся true.
        assert!(note_mail_failure(&failures, 1, default_threshold()).await);
    }

    #[tokio::test]
    async fn success_resets_the_failure_count() {
        let failures = empty_registry();
        assert!(!note_mail_failure(&failures, 1, default_threshold()).await);
        assert!(!note_mail_failure(&failures, 1, default_threshold()).await);
        reset_mail_failures(&failures, 1).await;
        // Счёт сброшен - следующие два сбоя снова не исчерпывают повторы.
        assert!(!note_mail_failure(&failures, 1, default_threshold()).await);
        assert!(!note_mail_failure(&failures, 1, default_threshold()).await);
        assert!(note_mail_failure(&failures, 1, default_threshold()).await);
    }

    #[tokio::test]
    async fn accounts_do_not_share_a_counter() {
        let failures = empty_registry();
        assert!(!note_mail_failure(&failures, 1, default_threshold()).await);
        assert!(!note_mail_failure(&failures, 1, default_threshold()).await);
        assert!(note_mail_failure(&failures, 1, default_threshold()).await);
        // Другой аккаунт начинает с чистого счёта, даже если первый уже
        // исчерпал повторы.
        assert!(!note_mail_failure(&failures, 2, default_threshold()).await);
    }
}

#[cfg(test)]
mod connect_progress_tests {
    //! Проверки видимого хода подключения аккаунта
    //! (specs/account-connect-progress.md): общий предел времени вызова,
    //! вид ошибки при его истечении и единственная активная попытка на адрес.
    //! ApiError намеренно не реализует Debug (в нём сырой текст ошибки),
    //! поэтому результаты здесь разбираются match-ом, а не unwrap/expect.
    use super::*;

    fn expect_ok<T>(result: CmdResult<T>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("ожидался успех, получена ошибка: {}", error.safe_message()),
        }
    }

    fn expect_err_kind<T>(result: CmdResult<T>) -> String {
        match result {
            Ok(_) => panic!("ожидалась ошибка, получен успех"),
            Err(error) => error.parts().kind.to_owned(),
        }
    }

    // F7: событие этапа подключения несёт номер попытки - интерфейс сверяет
    // его с активной попыткой на экране и отбрасывает событие чужой попытки.
    #[test]
    fn f7_connect_stage_event_carries_attempt_id() {
        let value = serde_json::to_value(ConnectStageEvent {
            email: "user@example.com",
            stage: "saving",
            attempt_id: 42,
        })
        .expect("событие сериализуется");
        assert_eq!(value["attempt_id"], 42);
        assert_eq!(value["stage"], "saving");
        assert_eq!(value["email"], "user@example.com");
    }

    /// S-004, S-006: истечение общего предела даёт машиночитаемый вид
    /// `timeout` и тот самый текст, что описан в спецификации, - интерфейс
    /// не разбирает текст и берёт действие "Повторить" по виду ошибки.
    #[test]
    fn timeout_error_has_timeout_kind_and_spec_message() {
        let value = serde_json::to_value(connect_timeout_error()).expect("ошибка сериализуется");
        assert_eq!(value["kind"], "timeout");
        assert_eq!(
            value["message"],
            "Подключение заняло слишком много времени. Проверьте сеть и адрес сервера, затем повторите попытку"
        );
    }

    /// S-004: вызов, уложившийся в предел, возвращает свой результат как есть.
    #[tokio::test]
    async fn fast_call_passes_through_the_timeout_wrapper() {
        let result = expect_ok(with_connect_timeout(async { Ok::<_, ApiError>(42) }).await);
        assert_eq!(result, 42);
    }

    /// S-004: предел один на весь вызов - если он уже израсходован раньше в
    /// этом же вызове, оставшаяся часть не ждёт ещё 120 секунд, а сразу
    /// завершается видом ошибки `timeout`.
    #[tokio::test]
    async fn exhausted_budget_fails_immediately_with_timeout() {
        let spent = CONNECT_COMMAND_TIMEOUT + std::time::Duration::from_secs(1);
        let kind = expect_err_kind(
            with_connect_timeout_remaining(spent, async {
                std::future::pending::<CmdResult<()>>().await
            })
            .await,
        );
        assert_eq!(kind, "timeout");
    }

    /// S-015: вторая попытка того же адреса отклоняется, пока первая активна;
    /// другой адрес при этом подключается свободно.
    #[tokio::test]
    async fn second_attempt_for_the_same_address_is_rejected() {
        let registry = Arc::new(tokio::sync::Mutex::new(HashSet::new()));
        let first = expect_ok(ConnectAttemptGuard::acquire(&registry, "user@example.com").await);
        let rejected = ConnectAttemptGuard::acquire(&registry, "user@example.com").await;
        assert_eq!(
            expect_err_kind(rejected),
            "connect_in_progress",
            "second attempt for the same address must be rejected with its own kind"
        );
        let other = expect_ok(ConnectAttemptGuard::acquire(&registry, "other@example.com").await);
        drop(other);
        drop(first);
    }

    /// S-015: после завершения попытки (уничтожения guard) адрес снова
    /// свободен - запись снимается из реестра отдельной задачей.
    #[tokio::test]
    async fn address_is_free_again_after_the_attempt_ends() {
        let registry = Arc::new(tokio::sync::Mutex::new(HashSet::new()));
        let guard = expect_ok(ConnectAttemptGuard::acquire(&registry, "user@example.com").await);
        drop(guard);
        // Drop синхронный, снятие записи уходит в отдельную задачу - даём ей
        // выполниться, прежде чем проверять реестр.
        for _ in 0..64 {
            if registry.lock().await.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(registry.lock().await.is_empty(), "реестр должен опустеть");
        let again = ConnectAttemptGuard::acquire(&registry, "user@example.com").await;
        assert!(
            again.is_ok(),
            "после завершения попытки адрес снова доступен"
        );
    }

    /// Cancellation stops the sign-in wait at once and leaves the port, the
    /// address and the registry free for the next attempt.
    #[tokio::test]
    async fn cancelled_oauth_wait_frees_port_address_and_registry() {
        let waits = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let connecting = Arc::new(tokio::sync::Mutex::new(HashSet::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener bound");
        let address = listener.local_addr().expect("address known");

        let mut wait = tokio::spawn({
            let waits = Arc::clone(&waits);
            let connecting = Arc::clone(&connecting);
            async move {
                let guard =
                    expect_ok(ConnectAttemptGuard::acquire(&connecting, "user@example.com").await);
                let (_wait, cancel) = OAuthWait::register(&waits, "user@example.com");
                let target = OAuthCallbackTarget {
                    state: "state",
                    path: "/oauth/callback",
                    provider: "Test",
                };
                let outcome = receive_oauth_callback(listener, &target, cancel).await;
                drop(guard);
                outcome
            }
        });

        assert!(
            !cancel_oauth_wait(&waits, &connecting, "other@example.com").await,
            "another address reported a stopped wait"
        );

        // An answer of a stale tab is rejected and does not end the wait.
        let mut stale = tokio::net::TcpStream::connect(address)
            .await
            .expect("stale tab connected");
        stale
            .write_all(
                b"GET /oauth/callback?state=stale&code=old HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .expect("stale answer sent");
        let mut response = Vec::new();
        stale
            .read_to_end(&mut response)
            .await
            .expect("stale answer responded");
        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 400"),
            "stale answer was accepted"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut wait)
                .await
                .is_err(),
            "stale answer ended the wait"
        );

        assert!(
            cancel_oauth_wait(&waits, &connecting, "user@example.com").await,
            "running wait was not stopped"
        );
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), wait)
            .await
            .expect("wait did not finish after the cancellation")
            .expect("wait task panicked");
        assert!(
            matches!(outcome, Ok(OAuthCallback::Cancelled)),
            "cancelled wait did not end as cancelled"
        );
        assert!(
            !connecting.lock().await.contains("user@example.com"),
            "address is still busy after the cancellation"
        );
        tokio::net::TcpListener::bind(address)
            .await
            .expect("port is still busy after the cancellation");
        assert!(
            !cancel_oauth_wait(&waits, &connecting, "user@example.com").await,
            "stopped wait is still registered"
        );

        // A replaced wait must not remove the current entry when dropped.
        let (older, _older_cancel) = OAuthWait::register(&waits, "user@example.com");
        let (newer, newer_cancel) = OAuthWait::register(&waits, "user@example.com");
        drop(older);
        assert!(
            lock_or_recover(&waits).contains_key("user@example.com"),
            "dropping a replaced wait removed the current one"
        );
        assert!(cancel_oauth_wait(&waits, &connecting, "user@example.com").await);
        assert_eq!(newer_cancel.receiver.await, Ok(()));
        drop(newer);
        assert!(
            lock_or_recover(&waits).is_empty(),
            "registry is not empty after the wait ended"
        );

        // A cancelled wait cannot accept an answer that arrived meanwhile.
        let (wait, cancel) = OAuthWait::register(&waits, "user@example.com");
        assert!(signal_cancel(&wait.signal));
        assert!(
            !finish_wait(&wait.signal),
            "cancelled wait accepted an answer"
        );
        assert!(!signal_cancel(&wait.signal));
        drop(wait);
        drop(cancel);
    }

    #[tokio::test]
    async fn oauth_wait_reads_fragmented_requests_and_requires_the_registered_route() {
        let waits = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (_wait, cancel) = OAuthWait::register(&waits, "owner@example.test");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let target = OAuthCallbackTarget {
                state: "state",
                path: "/oauth/callback",
                provider: "Test",
            };
            receive_oauth_callback(listener, &target, cancel).await
        });
        for request in [
            "GET /other?state=state&code=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "POST /oauth/callback?state=state&code=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ] {
            let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
            connection.write_all(request.as_bytes()).await.unwrap();
            let mut response = Vec::new();
            connection.read_to_end(&mut response).await.unwrap();
            assert!(response.starts_with(b"HTTP/1.1 400"));
        }

        let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
        connection.write_all(b"GET /oauth/call").await.unwrap();
        let mut byte = [0];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(30),
                connection.read(&mut byte)
            )
            .await
            .is_err()
        );
        connection
            .write_all(b"back?state=state&code=correct HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert!(
            matches!(expect_ok(server.await.unwrap()), OAuthCallback::Code(code) if code == "correct")
        );
    }
}
