//! truemail — десктоп-приложение (Tauri v2). Тонкий клиент над ядром.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod activity;
mod commands;
mod diagnostics;
#[cfg(all(test, windows))]
mod installer_smoke;
mod window_behavior;

use commands::AppState;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

/// Что сохраняем и восстанавливаем для окон: геометрию - да, видимость - нет.
/// StateFlags::all() записывал visible=false для свёрнутого в трей окна, и при
/// следующем запуске программа открывалась без окна, одной иконкой в трее.
const WINDOW_STATE_FLAGS: StateFlags = StateFlags::SIZE
    .union(StateFlags::POSITION)
    .union(StateFlags::MAXIMIZED)
    .union(StateFlags::FULLSCREEN);
use tauri_plugin_global_shortcut::ShortcutState;
use truemail_core::Core;

/// Файлы из аргументов командной строки: проводник передаёт пути через пункт
/// "Отправить". Флаги (--hidden от автозапуска) и несуществующие пути
/// отбрасываем, первым аргументом идёт сам исполняемый файл.
fn attachment_args<I: IntoIterator<Item = String>>(args: I) -> Vec<String> {
    args.into_iter()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .filter(|arg| std::path::Path::new(arg).is_file())
        .collect()
}

/// Завести пункт "Отправить -> truemail" один раз за установку. Работа идёт в
/// отдельном потоке: ярлык создаёт powershell, и зависший на чужой машине
/// процесс не должен задерживать показ окна.
///
/// Установщик добавляет его только при обычной установке: при обновлении
/// (updater запускает NSIS с /UPDATE) ярлыка ни у кого нет, и иначе фича не
/// доехала бы до тех, кто уже пользуется программой. Маркер в каталоге данных
/// гарантирует единственную попытку - удалённый пользователем пункт обратно не
/// возвращается. В отладочной сборке не трогаем: ярлык указывал бы на
/// target/debug вместо установленной программы.
#[cfg(all(windows, not(debug_assertions)))]
fn ensure_sendto_shortcut(app: &tauri::AppHandle) {
    // Маркер лежит в стандартном каталоге данных, а не в выбранном
    // пользователем: иначе смена каталога выглядела бы как первый запуск и
    // возвращала удалённый пункт. Деинсталлятор его убирает вместе с ярлыком.
    let marker = default_data_dir().join("sendto-initialized");
    if marker.exists() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || match commands::set_sendto_shortcut(app, true) {
        Ok(()) => {
            if let Some(parent) = marker.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&marker, "1");
            tracing::info!("добавлен пункт \"Отправить -> truemail\"");
        }
        Err(error) => tracing::warn!(error = %error.message, "пункт \"Отправить\" не создан"),
    });
}

/// Открыть зашифрованное хранилище. Пока ключей нет (первый запуск), ядра тоже
/// нет: его создаст мастер настройки после сбора энтропии.
fn open_core() -> anyhow::Result<Option<Arc<Core>>> {
    let Some(path) = startup_archive(
        truemail_core::crypto::keys_initialized,
        truemail_core::crypto::load_data_dir,
        default_data_dir,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(Arc::new(tauri::async_runtime::block_on(
        Core::bootstrap(path),
    )?)))
}

fn startup_archive(
    keys_available: impl FnOnce() -> truemail_core::Result<bool>,
    configured_directory: impl FnOnce() -> truemail_core::Result<Option<std::path::PathBuf>>,
    default_directory: impl FnOnce() -> std::path::PathBuf,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    if !keys_available()? {
        return Ok(None);
    }
    let path = configured_directory()?.unwrap_or_else(default_directory);
    if !path.join("truemail.db").try_exists()?
        && !path.join("truemail.db.plaintext.migrating").try_exists()?
    {
        anyhow::bail!("В настроенной папке хранилища нет базы truemail");
    }
    Ok(Some(path))
}

/// Показать и сфокусировать главное окно (из трея/клика).
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn save_main_window_state(app: &tauri::AppHandle) {
    let _ = app.save_window_state(WINDOW_STATE_FLAGS);
}

fn quit_application(app: &tauri::AppHandle) {
    if app
        .state::<AppState>()
        .quitting
        .swap(true, Ordering::SeqCst)
    {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        match commands::prepare_shutdown(&app).await {
            Ok(_shutdown) => {
                if commands::resolve_undo_windows_on_quit(&app).await {
                    save_main_window_state(&app);
                    app.exit(0);
                    return;
                }
            }
            Err(error) => {
                use tauri::Emitter as _;
                let _ = app.emit("truemail-exit-delayed", &error);
            }
        }
        commands::resume_after_delayed_shutdown(&app);
        show_main_window(&app);
    });
}

pub(crate) fn default_data_dir() -> std::path::PathBuf {
    dirs_data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("truemail")
}

fn dirs_data_dir() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join("Library/Application Support"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share"))
            })
    }
}

fn initial_app_state(log_dir: std::path::PathBuf, pending_attachments: Vec<String>) -> AppState {
    AppState {
        log_dir,
        core: tokio::sync::RwLock::new(None),
        notify_anchor: Arc::new(std::sync::Mutex::new(
            commands::NotifyAnchor::platform_default(),
        )),
        oauth: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        syncing: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
        body_prefetch_jobs: Default::default(),
        manual_mail_refresh: Default::default(),
        syncing_aux: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
        watching: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
        send_jobs: Default::default(),
        action_jobs: Default::default(),
        quit_draft_receipt: tokio::sync::Mutex::new(None),
        quitting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        window_behavior: std::sync::Mutex::default(),
        reminder_jobs: Default::default(),
        maintenance_generation: std::sync::atomic::AtomicU64::new(u64::MAX),
        maintenance_jobs: Default::default(),
        realtime_start_jobs: Default::default(),
        generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        storage_work: Arc::new(tokio::sync::RwLock::new(())),
        outbox_work: Arc::new(tokio::sync::RwLock::new(())),
        api_server: Arc::new(tokio::sync::Mutex::new(None)),
        shortcut_actions: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
        shortcut_settings: tokio::sync::Mutex::new(()),
        notified_messages: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
        mail_failures: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        send_wakeup: Arc::new(tokio::sync::Notify::new()),
        notified_calendar_changes: Arc::new(tokio::sync::Mutex::new(
            std::collections::HashSet::new(),
        )),
        pending_attachments: Arc::new(std::sync::Mutex::new(pending_attachments)),
        attachment_work: tokio::sync::Semaphore::new(2),
        allowed_attachments: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        pending_update: Arc::new(tokio::sync::Mutex::new(None)),
        installing_update: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        diagnostics_running: std::sync::atomic::AtomicBool::new(false),
        connecting_addresses: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
        oauth_waits: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
    }
}

// The message handlers in this list use only managed state, so the same
// registration runs against the desktop runtime and Tauri's test runtime.
macro_rules! desktop_invoke_handler {
    ($($extra:path),* $(,)?) => {
        restrict_desktop_commands(tauri::generate_handler![
            commands::get_message,
            commands::get_local_message,
            commands::message_action,
            commands::move_messages_to_folder,
            commands::undo_message_action,
            commands::check_permanent_delete,
            commands::set_setting,
            commands::all_settings,
            $($extra),*
        ])
    };
}

fn restrict_desktop_commands<R: tauri::Runtime>(
    handler: impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static,
) -> impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static {
    move |invoke| {
        let allowed = match invoke.message.webview_ref().label() {
            "main" => true,
            "notify" => matches!(
                invoke.message.command(),
                "notify_open"
                    | "notify_close"
                    | "notify_resize"
                    | "notify_action"
                    | "open_external_url"
            ),
            _ => false,
        };
        if allowed {
            handler(invoke)
        } else {
            invoke
                .resolver
                .reject(serde_json::json!({"message":"Команда недоступна в этом окне"}));
            true
        }
    }
}

fn main() {
    #[cfg(windows)]
    if std::env::args_os()
        .skip(1)
        .eq(["--remove-data-for-uninstall"])
    {
        let result = tauri::async_runtime::block_on(remove_data_for_uninstall());
        std::process::exit(i32::from(result.is_err()));
    }
    if let Err(error) = run() {
        show_startup_error(&error);
    }
}

#[cfg(windows)]
async fn remove_data_for_uninstall() -> truemail_core::Result<()> {
    let default = default_data_dir();
    diagnostics::remove_installation_logs(&default.join("logs"))?;
    if let Some(path) = truemail_core::crypto::load_data_dir()? {
        truemail_core::storage::remove_installation_data(&path).await?;
    } else if default.try_exists()? {
        truemail_core::storage::remove_installation_data(&default).await?;
    } else {
        truemail_core::crypto::remove_installation_keys()?;
    }
    commands::cleanup_update_files();
    Ok(())
}

/// Единственный способ сообщить об ошибке запуска: у релизной сборки нет
/// консоли (windows_subsystem = "windows"), поэтому без диалога пользователь
/// увидел бы просто не запустившуюся программу.
fn show_startup_error(error: &dyn std::fmt::Display) {
    tracing::error!(%error, "truemail failed to start");
    let _ = rfd::MessageDialog::new()
        .set_title("truemail — ошибка запуска")
        .set_description(format!(
            "Приложение не удалось запустить.\n\n{error}\n\nДанные не были изменены."
        ))
        .set_level(rfd::MessageLevel::Error)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// Потолок кучи JavaScript в процессе отрисовки WebView2, МБ. Интерфейс держит
/// в памяти только метаданные писем и разметку списка - реальный рабочий набор
/// это десятки мегабайт. Без потолка Chromium расширяет кучу под доступную
/// память машины и не возвращает её системе: у пользователя процесс отрисовки
/// разрастался до 1.3 ГБ при 92 МБ в самом приложении. С потолком сборщик
/// мусора начинает работать заметно раньше и лишнее возвращается.
#[cfg(windows)]
const WEBVIEW_JS_HEAP_LIMIT_MB: u32 = 384;

/// Аргументы процессу WebView2 задаются переменной окружения до создания окна -
/// иного способа их передать WebView2 не предоставляет. Это не жёсткая гарантия:
/// переменную окружения WebView2 игнорирует для приложений, запущенных с
/// повышением прав, и ограничивает она кучу JavaScript, а не весь процесс
/// отрисовки целиком. Основную экономию дают освобождение памяти при скрытом
/// окне и снятые утечки, а этот потолок заставляет сборщик мусора работать
/// раньше и возвращать освобождённое системе.
#[cfg(windows)]
fn limit_webview_memory() {
    const VAR: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
    let existing = std::env::var(VAR).unwrap_or_default();
    // Свой --js-flags снаружи уважаем целиком: пользователь настроил движок сам.
    if existing.contains("--js-flags") {
        tracing::info!("лимит памяти WebView2 задан снаружи, не трогаем");
        return;
    }
    // Ограничиваем только кучу JavaScript. Флаги вроде renderer-process-limit
    // WebView2 официально не поддерживает, а у приложения есть второе окно
    // (уведомления) - навязывать им общий процесс отрисовки значит делать общий
    // отказ на ровном месте. Прочие аргументы из окружения сохраняем.
    let mut args = format!("--js-flags=--max-old-space-size={WEBVIEW_JS_HEAP_LIMIT_MB}");
    if !existing.trim().is_empty() {
        args = format!("{} {args}", existing.trim());
    }
    // SAFETY: на Windows std::env::set_var потокобезопасен - переменные хранит
    // сама операционная система. Вызов идёт первым делом в run(), до запуска
    // рантайма и до создания окна, поэтому конкурирующего чтения нет и на
    // остальных платформах (там функция не компилируется вовсе).
    unsafe {
        std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", &args);
    }
    tracing::info!(args, "лимит памяти WebView2 задан");
}

fn run() -> anyhow::Result<()> {
    // Первым делом, до рантайма и до создания окна: WebView2 читает аргументы из
    // окружения на старте, а менять переменные окружения безопаснее всего пока
    // не запущены другие потоки.
    #[cfg(windows)]
    limit_webview_memory();

    // Rustls 0.23 требует выбрать процессный provider до создания ClientConfig.
    // В Cargo features оставлен только aws-lc-rs, но явная установка сохраняет
    // однозначное поведение при добавлении новых TLS-зависимостей.
    tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("не удалось установить TLS crypto provider aws-lc-rs"))?;

    // Логи пишем и в stdout (виден при запуске из терминала), и в файл в
    // постоянный каталог приложения - у GUI-сборки на Windows stdout не отображается, поэтому
    // файл единственный способ увидеть диагностику. В отладочной сборке
    // по умолчанию включаем debug для ядра, чтобы IMAP-операции (удаление
    // папок и т.п.) логировались из коробки. В релизе дефолт - info: debug
    // для всего ядра в проде слишком шумный и может писать лишние детали.
    // RUST_LOG пользователя в любом случае имеет приоритет над этим дефолтом.
    use tracing_appender::rolling::{Builder, Rotation};
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    let log_dir = default_data_dir().join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    activity::prune_logs(&log_dir, chrono::Utc::now().date_naive());
    // Ротация суточная, но без ограничения файлы копились бесконечно (у
    // пользователя за 6 дней набежало 4+ МБ). Храним последнюю неделю.
    let file_appender = Builder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix("truemail.log")
        .max_log_files(activity::LOG_DAYS as usize)
        .build(&log_dir);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        if cfg!(debug_assertions) {
            tracing_subscriber::EnvFilter::new("info,truemail_core=debug")
        } else {
            tracing_subscriber::EnvFilter::new("info")
        }
    });
    match file_appender {
        Ok(file_appender) => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .event_format(activity::MaskedEvent::default())
                .with_writer(std::io::stdout.and(file_appender))
                .init();
        }
        Err(error) => {
            // Логирование не критично для работы приложения: если файловый
            // appender не поднялся (например, нет прав на директорию),
            // не роняем запуск, а продолжаем писать хотя бы в stdout.
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .event_format(activity::MaskedEvent::default())
                .init();
            eprintln!(
                "не удалось создать файловый логгер в {}: {error}; логи будут только в stdout",
                log_dir.display()
            );
        }
    }
    tracing::info!(log_dir = %log_dir.display(), "логирование инициализировано");

    // Ядро открываем не здесь, а в setup - после того, как плагин
    // single-instance завершит лишний процесс. Иначе каждый повторный запуск
    // (клик по ярлыку, "Отправить" из проводника) открывал бы ту же
    // SQLCipher-базу и гонял миграции со сборкой мусора параллельно с
    // работающей программой.
    let state = initial_app_state(log_dir, attachment_args(std::env::args()));
    tauri::Builder::default()
        // Должен быть первым плагином: второй процесс передаёт аргументы уже
        // работающему экземпляру и сразу завершается.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            show_main_window(app);
            // "Отправить -> truemail" на уже запущенной программе: второй
            // процесс отдаёт пути файлов сюда и выходит.
            // Файлы кладём в ту же очередь, что и при холодном старте, а
            // событие только будит интерфейс: если он ещё не подписался
            // (второй экземпляр успел раньше), очередь заберётся при загрузке.
            let files = attachment_args(args);
            if !files.is_empty() {
                let state = app.state::<AppState>();
                if let Ok(mut pending) = state.pending_attachments.lock() {
                    pending.extend(files);
                }
                let _ = app.emit("truemail-attach-files", ());
            }
        }))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    let action = app
                        .state::<AppState>()
                        .shortcut_actions
                        .read()
                        .ok()
                        .and_then(|actions| actions.get(&shortcut.to_string()).cloned());
                    let Some(action) = action else { return };
                    show_main_window(app);
                    let _ = app.emit("truemail-global-shortcut", action);
                })
                .build(),
        )
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Окно уведомлений живёт по своим правилам: позицию ему задаёт
        // notify_position, размер - высота карточек. Плагин иначе восстанавливал
        // его позицию, размер и видимость, показывая пустое окно поверх главного.
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(WINDOW_STATE_FLAGS)
                .with_denylist(&["notify"])
                .build(),
        )
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--hidden"]),
        ))
        .manage(state)
        .setup(move |app| {
            // На новой установке ядро создаст визард после сбора пользовательской
            // энтропии. На настроенной - открываем SQLCipher сразу. Лишний
            // процесс сюда не доходит: плагин single-instance завершает его на
            // своей инициализации, до этого хука.
            //
            // Ошибку здесь нельзя отдать через `?`: Tauri паникует на неудачном
            // setup внутри цикла событий, и у пользователя без консоли не
            // осталось бы никакого сообщения. Показываем тот же диалог, что и
            // при других сбоях запуска, и выходим.
            let core = match open_core() {
                Ok(core) => core,
                Err(error) => {
                    show_startup_error(&error);
                    std::process::exit(1);
                }
            };
            let initial_keybindings = core
                .as_ref()
                .and_then(|core| tauri::async_runtime::block_on(core.db.list_keybindings()).ok())
                .unwrap_or_else(commands::default_keybindings);
            {
                let state = app.state::<AppState>();
                // Куда показывать уведомления - читаем до создания окна:
                // позиционирование синхронное.
                if let Some(core) = core.as_ref()
                    && let Ok(Some(value)) =
                        tauri::async_runtime::block_on(core.db.setting("notify_position"))
                    && let Ok(mut anchor) = state.notify_anchor.lock()
                {
                    *anchor = commands::NotifyAnchor::parse(&value);
                }
                // Разовая фоновая починка кодировок уже сохранённой почты
                // (issue #41, specs/message-charset-decoding.md, S-009).
                // Не через Core::bootstrap: ядро в приложении создаётся и на
                // пробу при переносе каталога данных, а такие экземпляры
                // отбрасываются вместе с закрытием пулов.
                let repair_core = core.clone();
                tauri::async_runtime::block_on(async {
                    if let Some(core) = core.as_ref() {
                        window_behavior::load_settings(&state, &core.db).await;
                    }
                    *state.core.write().await = core;
                });
                if let Some(repair_core) = repair_core {
                    commands::spawn_charset_repair(repair_core);
                }
            }
            // Уборка скачанных пакетов обновления. После установки программа
            // перезапускается уже новой версией - её инсталлятор здесь и
            // удаляется, как и всё, что осталось от прошлых версий и
            // недокачанных попыток.
            commands::cleanup_update_files();

            if let Err(error) = commands::register_global_shortcuts(app.handle(), &initial_keybindings) {
                tracing::warn!(%error, "не удалось применить глобальные сочетания");
            }
            #[cfg(all(windows, not(debug_assertions)))]
            ensure_sendto_shortcut(app.handle());

            // Меню и иконка в системном трее. Приложение продолжает работать в
            // фоне (IMAP IDLE, синхронизация), даже когда окно скрыто.
            let open_item = MenuItem::with_id(app, "tray_open", "Открыть truemail", true, None::<&str>)?;
            let compose_item =
                MenuItem::with_id(app, "tray_compose", "Написать письмо", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "tray_quit", "Выход", true, None::<&str>)?;
            let tray_menu = Menu::with_items(app, &[&open_item, &compose_item, &quit_item])?;
            let mut tray = TrayIconBuilder::with_id("main-tray")
                .tooltip("truemail")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "tray_open" => show_main_window(app),
                    "tray_compose" => {
                        show_main_window(app);
                        let _ = app.emit("truemail-global-shortcut", "compose");
                    }
                    "tray_quit" => quit_application(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon().cloned() {
                tray = tray.icon(icon);
            }
            tray.build(app)?;

            // Главное окно создаётся скрытым (visible: false в tauri.conf.json):
            // открытие SQLCipher выше блокирует поток, и показанное до него окно
            // висело бы серым "не отвечает". Показываем, когда всё готово, кроме
            // автозапуска с --hidden - тот стартует сразу свёрнутым в трей.
            // После обновления окно показываем всегда: установщик передаёт
            // аргументы прежнего процесса, и --hidden от автозапуска прятал бы
            // обновлённую программу обратно в трей.
            let after_update = commands::take_show_window_after_update(app.handle());
            if (after_update || !std::env::args().any(|arg| arg == "--hidden"))
                && let Some(window) = app.get_webview_window("main")
            {
                let _ = window.show();
            }

            // Скрытое окно собственных уведомлений (frameless, поверх всех окон,
            // без панели задач). Наполняется через событие "notify-push".
            let notify_window = tauri::WebviewWindowBuilder::new(
                app,
                "notify",
                tauri::WebviewUrl::App("notify.html".into()),
            )
            .title("truemail")
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .resizable(false)
            .inner_size(380.0, 120.0)
            .visible(false)
            .build();
            if let Ok(window) = notify_window {
                // Пока карточек нет, окно не должно ни висеть поверх главного,
                // ни ловить курсор: иначе оно съедает клики по нему.
                let _ = window.hide();
                let _ = window.set_ignore_cursor_events(true);
                commands::position_notify_window(app.handle());
            }
            commands::schedule_start_realtime(app.handle());

            // Не задерживаем старт и не пугаем сетевой ошибкой: при появлении
            // подписанного релиза UI сам предложит установить новую версию.
            // Проверяем через 8 с после запуска и далее периодически, чтобы
            // обновление находилось само и без перезапуска приложения. Срок
            // между проверками - настройка: на дорогом трафике шесть часов
            // выбирает не программа.
            let update_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                loop {
                    if let Err(error) =
                        commands::announce_available_update(update_app.clone()).await
                    {
                        tracing::debug!(error = %error.message, "автопроверка обновлений пропущена");
                    }
                    let hours = commands::limit_or_default(
                        &update_app,
                        truemail_core::model::LIMIT_UPDATE_CHECK_HOURS,
                    )
                    .max(1) as u64;
                    tokio::time::sleep(std::time::Duration::from_secs(hours * 3600)).await;
                }
            });
            Ok(())
        })
        .on_window_event(window_behavior::on_window_event)
        .invoke_handler(desktop_invoke_handler![
            commands::bootstrap_status,
            window_behavior::minimize_main_window,
            commands::initialize_storage,
            commands::export_key_backup,
            commands::restore_key_backup,
            commands::list_accounts,
            commands::rename_account,
            commands::configure_account_dav,
            commands::set_account_color,
            commands::set_account_retention,
            commands::account_cache_status,
            commands::set_account_cache_folders,
            commands::set_account_tls_insecure,
            commands::change_account_password,
            commands::list_labels,
            commands::create_label,
            commands::update_label,
            commands::delete_label,
            commands::toggle_message_label,
            commands::message_label_ids,
            commands::list_folders,
            commands::set_folder_role,
            commands::create_folder,
            commands::rename_folder,
            commands::delete_folder,
            commands::list_messages,
            commands::list_messages_page,
            commands::list_label_messages_page,
            commands::label_message_counts,
            commands::fetch_older_messages,
            commands::ui_log,
            activity::record_ui_activity,
            activity::read_ui_activity,
            activity::activity_storage_ready,
            commands::message_raw,
            commands::export_message_eml,
            commands::unsubscribe_one_click,
            commands::attachment_content,
            commands::save_attachment,
            commands::save_all_attachments,
            commands::list_smart_folders,
            commands::save_smart_folders,
            commands::list_smart_folder_messages,
            commands::count_smart_folder_messages,
            commands::list_unified_sources,
            commands::set_unified_source,
            commands::list_mail_rules,
            commands::save_mail_rule,
            commands::set_mail_rule_enabled,
            commands::delete_mail_rule,
            commands::mail_rule_delete_confirmation,
            commands::reorder_mail_rules,
            commands::run_mail_rules,
            commands::continue_mail_rule_run,
            commands::last_mail_rule_run,
            commands::pending_mail_rule_runs,
            commands::list_sender_policies,
            commands::preview_sender_policy,
            commands::save_sender_policy,
            commands::delete_sender_policy,
            commands::start_sender_policy_sweep,
            commands::continue_sender_policy_sweep,
            commands::cancel_sender_policy_sweep,
            commands::pending_sender_policy_jobs,
            commands::list_ignored_conversations,
            commands::preview_ignore_conversation,
            commands::enable_ignore_conversation,
            commands::disable_ignore_conversation,
            commands::continue_ignore_job,
            commands::pending_ignore_jobs,
            commands::list_sender_sweep_rules,
            commands::preview_sender_sweep,
            commands::start_sender_sweep,
            commands::set_sender_sweep_enabled,
            commands::update_sender_sweep_mode,
            commands::delete_sender_sweep_rule,
            commands::continue_sender_sweep_job,
            commands::cancel_sender_sweep_job,
            commands::pending_sender_sweep_jobs,
            commands::failed_message_operations,
            commands::retry_message_operation,
            commands::discard_message_operation,
            commands::accounts_without_trash,
            commands::list_contacts,
            commands::search,
            commands::list_calendar_data,
            commands::set_calendar_visible,
            commands::create_event,
            commands::update_event,
            commands::delete_event,
            commands::respond_to_event,
            commands::create_contact,
            commands::update_contact,
            commands::delete_contact,
            commands::storage_status,
            commands::move_storage,
            commands::open_data_dir,
            commands::clear_local_data,
            diagnostics::create_diagnostics_bundle,
            commands::sync_accounts,
            commands::refresh_mail_account,
            commands::sync_auxiliary_accounts,
            commands::send_message,
            commands::draft_already_submitted,
            commands::quit_draft_saved,
            commands::undo_send_seconds,
            commands::set_undo_send_seconds,
            commands::list_outbox_sends,
            commands::cancel_send,
            commands::open_cancelled_send,
            commands::delete_send,
            commands::retry_send,
            commands::startup_send_state,
            commands::uncertain_send_counts,
            commands::release_undo_windows,
            commands::out_of_office,
            commands::save_out_of_office,
            commands::disable_out_of_office,
            commands::list_out_of_office_replies,
            commands::recipient_candidates,
            commands::list_recipient_history,
            commands::update_recipient_history,
            commands::delete_recipient_history_entry,
            commands::clear_recipient_history,
            commands::schedule_message,
            commands::mark_seen,
            commands::mark_flagged,
            commands::set_messages_pinned,
            commands::list_pinned_messages,
            commands::save_message_task,
            commands::get_message_task,
            commands::list_message_tasks,
            commands::complete_message_task,
            commands::reopen_message_task,
            commands::delete_message_task,
            commands::overdue_message_task_count,
            commands::due_task_reminders,
            commands::mark_task_reminders_shown,
            commands::snooze_task_reminder,
            commands::list_quick_steps,
            commands::save_quick_step,
            commands::delete_quick_step,
            commands::reorder_quick_steps,
            commands::bind_quick_step_slot,
            commands::apply_quick_step,
            commands::snooze_messages,
            commands::unsnooze_messages,
            commands::release_due_snoozes,
            commands::list_signatures,
            commands::save_signature,
            commands::list_message_templates,
            commands::save_message_template,
            commands::delete_message_template,
            commands::get_setting,
            commands::list_keybindings,
            commands::set_keybinding,
            commands::fetch_mail_images,
            commands::remember_mail_image_sender,
            commands::limit_settings,
            commands::set_limit_setting,
            commands::begin_account_connection,
            commands::complete_password_imap,
            commands::complete_exchange_ews,
            commands::complete_jmap,
            commands::complete_yandex_oauth,
            commands::cancel_account_connect,
            commands::api_tools,
            commands::external_api_status,
            commands::start_external_api,
            commands::stop_external_api,
            commands::list_api_clients,
            commands::create_api_client,
            commands::revoke_api_client,
            commands::list_api_audit,
            commands::clear_api_audit,
            commands::check_for_update,
            commands::install_update,
            commands::localization_catalog,
            commands::set_autostart,
            commands::get_autostart,
            commands::get_sendto_shortcut,
            commands::set_sendto_shortcut,
            commands::take_pending_attachments,
            commands::read_local_file,
            commands::stage_local_file,
            commands::notify_open,
            commands::notify_close,
            commands::notify_action,
            commands::open_external_url,
            commands::notify_resize,
            commands::set_notify_position,
        ])
        .run(tauri::generate_context!())?;
    Ok(())
}

#[cfg(test)]
mod command_contract_tests {
    use super::{commands, initial_app_state, restrict_desktop_commands};
    use serde_json::json;
    use tauri::ipc::{CallbackFn, InvokeBody};
    use tauri::test::{INVOKE_KEY, get_ipc_response, mock_builder, mock_context, noop_assets};
    use tauri::webview::InvokeRequest;

    fn call(
        webview: &tauri::WebviewWindow<tauri::test::MockRuntime>,
        cmd: &str,
        body: serde_json::Value,
    ) -> Result<tauri::ipc::InvokeResponseBody, serde_json::Value> {
        get_ipc_response(
            webview,
            InvokeRequest {
                cmd: cmd.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.into(),
            },
        )
    }

    #[test]
    fn mail_handlers_deserialize_requests_and_return_command_errors() {
        let app = mock_builder()
            .manage(initial_app_state(Default::default(), Vec::new()))
            .invoke_handler(desktop_invoke_handler![])
            .build(mock_context(noop_assets()))
            .unwrap();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();

        for (cmd, body, expected) in [
            (
                "message_action",
                json!({"messageIds":[],"action":"trash"}),
                "Не выбрано ни одного письма",
            ),
            (
                "message_action",
                json!({"messageIds":[12],"action":"unknown"}),
                "Неизвестное действие с письмом",
            ),
            (
                "move_messages_to_folder",
                json!({"messageIds":[],"folderId":4}),
                "Не выбрано ни одного письма",
            ),
            (
                "get_message",
                json!({"messageId":7}),
                "Хранилище ещё не создано. Завершите первоначальную настройку.",
            ),
            (
                "get_local_message",
                json!({"messageId":7}),
                "Хранилище ещё не создано. Завершите первоначальную настройку.",
            ),
        ] {
            let error = call(&webview, cmd, body).expect_err("команда должна вернуть ошибку");
            assert_eq!(error["message"], expected, "{cmd}");
        }
    }

    #[test]
    fn notification_window_can_only_invoke_notification_commands() {
        #[tauri::command]
        fn notify_close(has_more: bool) -> bool {
            has_more
        }
        let app = mock_builder()
            .manage(initial_app_state(Default::default(), Vec::new()))
            .invoke_handler(desktop_invoke_handler![notify_close])
            .build(mock_context(noop_assets()))
            .unwrap();
        let webview = tauri::WebviewWindowBuilder::new(&app, "notify", Default::default())
            .build()
            .unwrap();
        let error = call(&webview, "get_message", json!({"messageId":7})).unwrap_err();
        assert_eq!(error["message"], "Команда недоступна в этом окне");
        assert!(call(&webview, "notify_close", json!({"hasMore":true})).is_ok());
    }

    // Coverage for the wider catalog complements the executable IPC cases above.
    #[test]
    fn registration_and_bridge_keep_the_broader_command_catalog() {
        const MAIN: &str = include_str!("main.rs");
        const COMMANDS: &str = include_str!("commands.rs");
        const BRIDGE: &str = include_str!("../../ui/bridge.js");
        for command in [
            "get_message",
            "get_local_message",
            "send_message",
            "create_event",
            "update_event",
            "delete_event",
            "respond_to_event",
            "create_contact",
            "update_contact",
            "delete_contact",
            "message_action",
            "move_messages_to_folder",
            "undo_message_action",
            "check_for_update",
            "install_update",
            // S-082: команды правил перечислены явно - список правил, редактор,
            // изменение порядка и ручной прогон должны быть доступны мосту.
            "list_mail_rules",
            "save_mail_rule",
            "set_mail_rule_enabled",
            "delete_mail_rule",
            "reorder_mail_rules",
            "run_mail_rules",
            "continue_mail_rule_run",
            "last_mail_rule_run",
            "pending_mail_rule_runs",
            "mail_rule_delete_confirmation",
            // S-052, S-053, S-014: выход из состояния отказа и предупреждение о
            // ящике без корзины - такие же обязательные пути, как сам список
            // правил, и без них правила молча оставляют почту на месте.
            // blocked-senders.md S-050: блокировка отправителя, управление
            // списками и уборка уже полученных писем перечислены явно - без
            // любой из этих команд раздел отправителей перестаёт работать.
            "list_sender_policies",
            "preview_sender_policy",
            "save_sender_policy",
            "delete_sender_policy",
            "start_sender_policy_sweep",
            "continue_sender_policy_sweep",
            "cancel_sender_policy_sweep",
            "pending_sender_policy_jobs",
            // ignore-conversation.md S-051: включение игнорирования, список
            // переписок и прекращение с возвратом писем.
            "list_ignored_conversations",
            "preview_ignore_conversation",
            "enable_ignore_conversation",
            "disable_ignore_conversation",
            "continue_ignore_job",
            "pending_ignore_jobs",
            // sweep-by-sender.md S-047: запуск автоочистки, управление её
            // записями и отмена уборки.
            "list_sender_sweep_rules",
            "preview_sender_sweep",
            "start_sender_sweep",
            "set_sender_sweep_enabled",
            "update_sender_sweep_mode",
            "delete_sender_sweep_rule",
            "continue_sender_sweep_job",
            "cancel_sender_sweep_job",
            "pending_sender_sweep_jobs",
            "failed_message_operations",
            "retry_message_operation",
            "discard_message_operation",
            "accounts_without_trash",
            // undo-send.md S-372: без команд очереди отправки раздел
            // "Исходящие" и сама отмена перестают работать, а письмо остаётся
            // висеть в очереди без единого действия пользователя.
            "undo_send_seconds",
            "set_undo_send_seconds",
            "list_outbox_sends",
            "cancel_send",
            "open_cancelled_send",
            "delete_send",
            "retry_send",
            "startup_send_state",
            "uncertain_send_counts",
            "release_undo_windows",
            // out-of-office.md S-397: чтение, сохранение и отключение
            // автоответа вместе с перечнем уже отправленных ответов.
            "out_of_office",
            "save_out_of_office",
            "disable_out_of_office",
            "list_out_of_office_replies",
            // recipient-history.md S-334: подсказка получателей и раздел
            // управления историей.
            "recipient_candidates",
            "list_recipient_history",
            "update_recipient_history",
            "delete_recipient_history_entry",
            "clear_recipient_history",
            "mark_flagged",
            "set_messages_pinned",
            "list_pinned_messages",
            "save_message_task",
            "get_message_task",
            "list_message_tasks",
            "complete_message_task",
            "reopen_message_task",
            "delete_message_task",
            "overdue_message_task_count",
            "due_task_reminders",
            "mark_task_reminders_shown",
            "snooze_task_reminder",
            // Пределы и сроки настраиваются пользователем: без этих команд
            // раздел настроек пуст, а интерфейс остаётся без границ полей и
            // возвращается к собственным числам, которые уже расходились с
            // ядром.
            "limit_settings",
            "set_limit_setting",
            "list_quick_steps",
            "save_quick_step",
            "delete_quick_step",
            "reorder_quick_steps",
            "bind_quick_step_slot",
            "apply_quick_step",
        ] {
            let registration = format!("commands::{command},");
            assert!(
                MAIN.lines().any(|line| line.trim() == registration),
                "{command} is missing from generate_handler"
            );
            assert!(
                COMMANDS.contains(&format!("fn {command}("))
                    || COMMANDS.contains(&format!("fn {command}<")),
                "{command} implementation is missing"
            );
            assert!(
                BRIDGE.contains(&format!("invoke(\"{command}\"")),
                "{command} is missing from bridge.js"
            );
        }
    }

    #[test]
    fn single_instance_is_registered_before_every_other_plugin() {
        const MAIN: &str = include_str!("main.rs");
        let builder = MAIN
            .find("tauri::Builder::default()")
            .expect("Tauri builder missing");
        let single = MAIN
            .find(".plugin(tauri_plugin_single_instance::init")
            .expect("single-instance plugin missing");
        let first_plugin = MAIN[builder..]
            .find(".plugin(")
            .map(|offset| builder + offset)
            .expect("plugin registration missing");
        assert_eq!(single, first_plugin);
    }
}

#[cfg(test)]
mod startup_archive_tests {
    use super::*;

    #[test]
    fn a_keyring_read_failure_does_not_open_the_default_archive() {
        let error = startup_archive(
            || Ok(true),
            || {
                Err(truemail_core::Error::Keyring(
                    "системное хранилище недоступно".into(),
                ))
            },
            || panic!("выбран каталог по умолчанию"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("системное хранилище недоступно"));
    }

    #[test]
    fn a_missing_configured_archive_is_not_recreated_elsewhere() {
        let absent =
            std::env::temp_dir().join(format!("truemail-missing-{:x}", rand::random::<u128>()));
        let result = startup_archive(
            || Ok(true),
            || Ok(Some(absent.clone())),
            || panic!("выбран каталог по умолчанию"),
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("нет базы truemail")
        );
        assert!(!absent.exists());
    }
}
