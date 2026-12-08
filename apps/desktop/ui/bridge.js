// Мост между фронтендом и ядром truemail через Tauri invoke.

// Размер страницы писем на папку при полной перезагрузке данных. Список писем
// сверяется с этим числом, когда решает, исчезло письмо из папки или просто не
// попало в страницу, - поэтому значение общее, а не локальное.
// Размер первой страницы списка - настройка ядра (limit_message_first_page).
// Число здесь было третьей копией того же размера и молча расходилось с двумя
// остальными; значение подставляется, как только пределы прочитаны.
window.corePageSize = null;

(function () {
  const tauri = window.__TAURI__;
  if (!tauri || !tauri.core) {
    console.error("truemail: ядро Tauri не подключено");
    return;
  }
  const invoke = tauri.core.invoke;
  if (window.clearDemoData) window.clearDemoData();

  // Единая точка доступа к ядру для остального фронтенда.
  window.tm = {
    minimizeWindow: () => invoke("minimize_main_window"),
    bootstrapStatus: () => invoke("bootstrap_status"),
    initializeStorage: (dataDir, locale, entropy) => invoke("initialize_storage", { dataDir, locale, entropy }),
    exportKeyBackup: (path, password) => invoke("export_key_backup", { path, password }),
    restoreKeyBackup: (dataDir, backupPath, password) => invoke("restore_key_backup", { dataDir, backupPath, password }),
    chooseDataDir: (defaultPath) => tauri.dialog.open({ directory: true, multiple: false, defaultPath }),
    chooseDir: (defaultPath) => tauri.dialog.open({ directory: true, multiple: false, defaultPath }),
    saveFileDialog: (defaultPath) => tauri.dialog.save({ defaultPath }),
    chooseKeyBackup: (defaultPath) => tauri.dialog.open({ directory: false, multiple: false, defaultPath, filters: [{ name: "truemail key backup", extensions: ["tmkeys"] }] }),
    listAccounts: () => invoke("list_accounts"),
    renameAccount: (accountId, displayName) => invoke("rename_account", { accountId, displayName }),
    configureAccountDav: (accountId, caldav, carddav) => invoke("configure_account_dav", { accountId, caldav, carddav }),
    setAccountColor: (accountId, color) => invoke("set_account_color", { accountId, color }),
    accountCacheStatus: (accountId) => invoke("account_cache_status", { accountId }),
    setAccountCacheFolders: (accountId, folderIds) => invoke("set_account_cache_folders", { accountId, folderIds }),
    setAccountRetention: (accountId, days) => invoke("set_account_retention", { accountId, days }),
    setAccountTlsInsecure: (accountId, insecure) => invoke("set_account_tls_insecure", { accountId, insecure }),
    changeAccountPassword: (accountId, password) => invoke("change_account_password", { accountId, password }),
    listLabels: () => invoke("list_labels"),
    createLabel: (name, color) => invoke("create_label", { name, color }),
    updateLabel: (id, name, color) => invoke("update_label", { id, name, color }),
    deleteLabel: (id) => invoke("delete_label", { id }),
    toggleMessageLabel: (messageId, labelId, on) => invoke("toggle_message_label", { messageId, labelId, on }),
    messageLabelIds: (messageId) => invoke("message_label_ids", { messageId }),
    listFolders: (accountId) => invoke("list_folders", { accountId }),
    setFolderRole: (accountId, role, folderId) => invoke("set_folder_role", { accountId, role, folderId }),
    createFolder: (accountId, parentFolderId, name) => invoke("create_folder", { accountId, parentFolderId, name }),
    renameFolder: (folderId, newName) => invoke("rename_folder", { folderId, newName }),
    deleteFolder: (folderId) => invoke("delete_folder", { folderId }),
    listMessages: (folderId, limit) => invoke("list_messages", { folderId, limit }),
    listMessagesPage: (folderId, beforeDate, beforeId, limit = 100) => invoke("list_messages_page", { folderId, beforeDate, beforeId, limit }),
    listLabelMessagesPage: (label, beforeDate, beforeId, limit = 100) => invoke("list_label_messages_page", { label, beforeDate, beforeId, limit }),
    labelMessageCounts: () => invoke("label_message_counts"),
    // Пустой предел означает "спроси настройку": размер порции догрузки
    // называет ядро, а не запасное число моста.
    fetchOlderMessages: (folderId, before, limit = null) => invoke("fetch_older_messages", { folderId, before, limit }),
    uiLog: (message) => invoke("ui_log", { message }).catch(() => {}),
    recordUiActivity: (record) => invoke("record_ui_activity", { record }),
    readUiActivity: (limit) => invoke("read_ui_activity", { limit }),
    getMessage: (messageId) => invoke("get_message", { messageId }),
    getLocalMessage: (messageId) => invoke("get_local_message", { messageId }),
    messageRaw: (messageId) => invoke("message_raw", { messageId }),
    exportMessageEml: (messageId, destPath) => invoke("export_message_eml", { messageId, destPath }),
    unsubscribeOneClick: (url) => invoke("unsubscribe_one_click", { url }),
    setAutostart: (enabled) => invoke("set_autostart", { enabled }),
    getAutostart: () => invoke("get_autostart"),
    getSendtoShortcut: () => invoke("get_sendto_shortcut"),
    setSendtoShortcut: (enabled) => invoke("set_sendto_shortcut", { enabled }),
    takePendingAttachments: () => invoke("take_pending_attachments"),
    quitDraftSaved: (requestId, saved) => invoke("quit_draft_saved", { requestId, saved }),
    stageLocalFile: (path) => invoke("stage_local_file", { path }),
    readLocalFile: (path) => invoke("read_local_file", { path }),
    attachmentContent: (messageId, attachmentId) => invoke("attachment_content", { messageId, attachmentId }),
    saveAttachment: (messageId, attachmentId, destPath) => invoke("save_attachment", { messageId, attachmentId, destPath }),
    saveAllAttachments: (messageId, destDir) => invoke("save_all_attachments", { messageId, destDir }),
    listSmartFolders: () => invoke("list_smart_folders"),
    saveSmartFolders: (folders) => invoke("save_smart_folders", { folders }),
    listSmartFolderMessages: (smartFolderId, beforeDate = null, beforeId = null, limit = 500) => invoke("list_smart_folder_messages", { smartFolderId, beforeDate, beforeId, limit }),
    countSmartFolderMessages: (smartFolderIds) => invoke("count_smart_folder_messages", { smartFolderIds }),
    listUnifiedSources: () => invoke("list_unified_sources"),
    setUnifiedSource: (folderId, included) => invoke("set_unified_source", { folderId, included }),
    listMailRules: () => invoke("list_mail_rules"),
    saveMailRule: (rule, applyExisting, knownRuleIds = null) => invoke("save_mail_rule", { rule, applyExisting, knownRuleIds }),
    setMailRuleEnabled: (id, enabled) => invoke("set_mail_rule_enabled", { id, enabled }),
    deleteMailRule: (id) => invoke("delete_mail_rule", { id }),
    reorderMailRules: (ids) => invoke("reorder_mail_rules", { ids }),
    mailRuleDeleteConfirmation: (rule) => invoke("mail_rule_delete_confirmation", { rule }),
    runMailRules: (accountId, folderIds, ruleIds = null) => invoke("run_mail_rules", { accountId, folderIds, ruleIds }),
    continueMailRuleRun: (runId) => invoke("continue_mail_rule_run", { runId }),
    lastMailRuleRun: () => invoke("last_mail_rule_run"),
    pendingMailRuleRuns: () => invoke("pending_mail_rule_runs"),
    // Списки заблокированных и доверенных отправителей (blocked-senders.md, S-050).
    listSenderPolicies: () => invoke("list_sender_policies"),
    previewSenderPolicy: (kind, value) => invoke("preview_sender_policy", { kind, value }),
    saveSenderPolicy: (kind, value, decision, confirmOwnDomain = false) => invoke("save_sender_policy", { kind, value, decision, confirmOwnDomain }),
    deleteSenderPolicy: (id) => invoke("delete_sender_policy", { id }),
    startSenderPolicySweep: (policyId, snapshotKey, consent) => invoke("start_sender_policy_sweep", { policyId, snapshotKey, consent }),
    continueSenderPolicySweep: (jobId) => invoke("continue_sender_policy_sweep", { jobId }),
    cancelSenderPolicySweep: (jobId) => invoke("cancel_sender_policy_sweep", { jobId }),
    pendingSenderPolicyJobs: () => invoke("pending_sender_policy_jobs"),
    // Игнорирование переписки (ignore-conversation.md, S-051).
    listIgnoredConversations: () => invoke("list_ignored_conversations"),
    previewIgnoreConversation: (messageId) => invoke("preview_ignore_conversation", { messageId }),
    enableIgnoreConversation: (messageId, snapshotKey, confirmed) => invoke("enable_ignore_conversation", { messageId, snapshotKey, confirmed }),
    disableIgnoreConversation: (conversationId, returnMessages) => invoke("disable_ignore_conversation", { conversationId, returnMessages }),
    continueIgnoreJob: (jobId) => invoke("continue_ignore_job", { jobId }),
    pendingIgnoreJobs: () => invoke("pending_ignore_jobs"),
    // Автоочистка писем по отправителю (sweep-by-sender.md, S-047).
    listSenderSweepRules: () => invoke("list_sender_sweep_rules"),
    previewSenderSweep: (input) => invoke("preview_sender_sweep", { input }),
    startSenderSweep: (input, snapshotKey) => invoke("start_sender_sweep", { input, snapshotKey }),
    setSenderSweepEnabled: (id, enabled) => invoke("set_sender_sweep_enabled", { id, enabled }),
    updateSenderSweepMode: (id, mode, days, sweepArchive) => invoke("update_sender_sweep_mode", { id, mode, days, sweepArchive }),
    deleteSenderSweepRule: (id) => invoke("delete_sender_sweep_rule", { id }),
    continueSenderSweepJob: (jobId) => invoke("continue_sender_sweep_job", { jobId }),
    cancelSenderSweepJob: (jobId) => invoke("cancel_sender_sweep_job", { jobId }),
    pendingSenderSweepJobs: () => invoke("pending_sender_sweep_jobs"),
    // Очередь отправки: окно отмены, раздел "Исходящие" и возврат отменённого
    // письма в композер (specs/undo-send.md).
    undoSendSeconds: () => invoke("undo_send_seconds"),
    setUndoSendSeconds: (seconds) => invoke("set_undo_send_seconds", { seconds }),
    listOutboxSends: (accountId, limit, offset) => invoke("list_outbox_sends", { accountId, limit, offset }),
    cancelSend: (accountId, operationId) => invoke("cancel_send", { accountId, operationId }),
    openCancelledSend: (accountId, operationId) => invoke("open_cancelled_send", { accountId, operationId }),
    deleteSend: (accountId, operationId) => invoke("delete_send", { accountId, operationId }),
    retrySend: (accountId, operationId) => invoke("retry_send", { accountId, operationId }),
    startupSendState: () => invoke("startup_send_state"),
    releaseUndoWindows: () => invoke("release_undo_windows"),
    // Автоответ "нет на месте" (specs/out-of-office.md).
    outOfOffice: (accountId) => invoke("out_of_office", { accountId }),
    saveOutOfOffice: (input) => invoke("save_out_of_office", { input }),
    disableOutOfOffice: (accountId) => invoke("disable_out_of_office", { accountId }),
    listOutOfOfficeReplies: (accountId, limit) => invoke("list_out_of_office_replies", { accountId, limit }),
    // История получателей (specs/recipient-history.md).
    recipientCandidates: (accountId) => invoke("recipient_candidates", { accountId }),
    listRecipientHistory: (accountId, limit, offset) => invoke("list_recipient_history", { accountId, limit, offset }),
    updateRecipientHistory: (accountId, entryId, name, address) => invoke("update_recipient_history", { accountId, entryId, name, address }),
    deleteRecipientHistoryEntry: (accountId, entryId) => invoke("delete_recipient_history_entry", { accountId, entryId }),
    clearRecipientHistory: (accountId) => invoke("clear_recipient_history", { accountId }),
    failedMessageOperations: () => invoke("failed_message_operations"),
    retryMessageOperation: (operationId) => invoke("retry_message_operation", { operationId }),
    discardMessageOperation: (operationId) => invoke("discard_message_operation", { operationId }),
    accountsWithoutTrash: () => invoke("accounts_without_trash"),
    listContacts: (query) => invoke("list_contacts", { query }),
    search: (query) => invoke("search", { query }),
    listCalendarData: () => invoke("list_calendar_data"),
    setCalendarVisible: (calendarId, visible) => invoke("set_calendar_visible", { calendarId, visible }),
    createEvent: (accountId, calendarId, input, requestKey, retryUncertain) => invoke("create_event", { accountId, calendarId, input, requestKey, retryUncertain }),
    updateEvent: (eventId, input) => invoke("update_event", { eventId, input }),
    deleteEvent: (eventId) => invoke("delete_event", { eventId }),
    respondToEvent: (eventId, response) => invoke("respond_to_event", { eventId, response }),
    createContact: (accountId, input, requestKey, retryUncertain) => invoke("create_contact", { accountId, input, requestKey, retryUncertain }),
    updateContact: (contactId, input) => invoke("update_contact", { contactId, input }),
    deleteContact: (contactId) => invoke("delete_contact", { contactId }),
    storageStatus: () => invoke("storage_status"),
    moveStorage: (target) => invoke("move_storage", { target }),
    openDataDir: () => invoke("open_data_dir"),
    clearLocalData: (scope) => invoke("clear_local_data", { scope }),
    // specs/diagnostics-bundle.md, S-001: одна команда ядра без передачи
    // журналов через JavaScript - интерфейс только запускает сбор и получает путь.
    createDiagnosticsBundle: () => invoke("create_diagnostics_bundle"),
    syncAccounts: () => invoke("sync_accounts"),
    refreshMailAccount: (accountId, folderId) => invoke("refresh_mail_account", { accountId, folderId }),
    syncAuxiliaryAccounts: () => invoke("sync_auxiliary_accounts"),
    startRealtime: () => invoke("start_realtime"),
    // Ключ запроса отправки: повторное нажатие "Отправить" узнаётся по нему и
    // второй операции не создаёт (specs/undo-send.md, S-053).
    sendMessage: (request, requestKey, draftId) => invoke("send_message", { request, requestKey, draftId }),
    scheduleMessage: (request, sendAt, draftId) => invoke("schedule_message", { request, sendAt, draftId }),
    draftAlreadySubmitted: draftId => invoke("draft_already_submitted", { draftId }),
    markSeen: (messageId, seen) => invoke("mark_seen", { messageId, seen }),
    markFlagged: (messageIds, flagged, reason = "user") => invoke("mark_flagged", { messageIds: Array.isArray(messageIds) ? messageIds : [messageIds], flagged, reason }),
    setMessagesPinned: (messageIds, pinned) => invoke("set_messages_pinned", { messageIds, pinned }),
    listPinnedMessages: (viewKind, viewValue = null) => invoke("list_pinned_messages", { viewKind, viewValue }),
    saveMessageTask: (input) => invoke("save_message_task", { input }),
    getMessageTask: (messageId) => invoke("get_message_task", { messageId }),
    listMessageTasks: (limit = 100, cursor = null) => invoke("list_message_tasks", { limit, cursor }),
    completeMessageTask: (messageId) => invoke("complete_message_task", { messageId }),
    reopenMessageTask: (messageId) => invoke("reopen_message_task", { messageId }),
    deleteMessageTask: (messageId) => invoke("delete_message_task", { messageId }),
    overdueMessageTaskCount: () => invoke("overdue_message_task_count"),
    dueTaskReminders: (limit = 50) => invoke("due_task_reminders", { limit }),
    markTaskRemindersShown: (messageIds) => invoke("mark_task_reminders_shown", { messageIds }),
    snoozeTaskReminder: (messageId) => invoke("snooze_task_reminder", { messageId }),
    listQuickSteps: () => invoke("list_quick_steps"),
    saveQuickStep: (input) => invoke("save_quick_step", { input }),
    deleteQuickStep: (id) => invoke("delete_quick_step", { id }),
    reorderQuickSteps: (ids) => invoke("reorder_quick_steps", { ids }),
    bindQuickStepSlot: (id, slot) => invoke("bind_quick_step_slot", { id, slot }),
    applyQuickStep: (id, messageIds) => invoke("apply_quick_step", { id, messageIds }),
    snoozeMessages: (messageIds, until) => invoke("snooze_messages", { messageIds, until }),
    unsnoozeMessages: (messageIds) => invoke("unsnooze_messages", { messageIds }),
    releaseDueSnoozes: () => invoke("release_due_snoozes"),
    listSignatures: (accountId) => invoke("list_signatures", { accountId }),
    saveSignature: (accountId, kind, bodyHtml, enabled) => invoke("save_signature", { accountId, kind, bodyHtml, enabled }),
    listMessageTemplates: (accountId) => invoke("list_message_templates", { accountId }),
    saveMessageTemplate: (template) => invoke("save_message_template", template),
    deleteMessageTemplate: (id, accountId) => invoke("delete_message_template", { id, accountId }),
    checkPermanentDelete: messageIds => invoke("check_permanent_delete", { messageIds }),
    messageAction: (messageIds, action) => invoke("message_action", { messageIds, action }),
    moveMessagesToFolder: (messageIds, folderId) => invoke("move_messages_to_folder", { messageIds, folderId }),
    undoMessageAction: (operationIds) => invoke("undo_message_action", { operationIds }),
    getSetting: (key) => invoke("get_setting", { key }),
    setSetting: (key, value) => invoke("set_setting", { key, value }),
    listKeybindings: () => invoke("list_keybindings"),
    setKeybinding: (action, combo) => invoke("set_keybinding", { action, combo }),
    imageSenderTrusted: (sender) => invoke("image_sender_trusted", { sender }),
    setImageSenderTrusted: (sender, allow) => invoke("set_image_sender_trusted", { sender, allow }),
    fetchMailImage: (sender, url) => invoke("fetch_mail_image", { sender, url }),
    allSettings: () => invoke("all_settings"),
    // Пределы приходят из ядра вместе с границами и подписями: в интерфейсе
    // своих чисел нет, иначе копии расходятся и отказ ядра нечем объяснить.
    limitSettings: () => invoke("limit_settings"),
    setLimitSetting: (key, value) => invoke("set_limit_setting", { key, value }),
    setNotifyPosition: (value) => invoke("set_notify_position", { value }),
    openExternal: (url) => invoke("open_external_url", { url }),
    // F7: attemptId - номер попытки подключения (см. wizardAttemptGeneration
    // в i18n-onboarding.js) - Rust возвращает его в каждом событии
    // truemail-connect-stage, чтобы интерфейс отличал этап новой попытки от
    // позднего события прежней попытки того же адреса.
    beginAccountConnection: (email, attemptId) => invoke("begin_account_connection", { email, attemptId }),
    completePasswordImap: (config) => invoke("complete_password_imap", config),
    completeExchangeEws: (config) => invoke("complete_exchange_ews", config),
    completeJmap: (config) => invoke("complete_jmap", config),
    beginYandexOauth: (email, attemptId) => invoke("begin_account_connection", { email, attemptId }),
    completeYandexOauth: (state, code, attemptId) => invoke("complete_yandex_oauth", { oauthState: state, code, attemptId }),
    cancelAccountConnect: (email) => invoke("cancel_account_connect", { email }),
    apiTools: () => invoke("api_tools"),
    externalApiStatus: () => invoke("external_api_status"),
    startExternalApi: (port) => invoke("start_external_api", { port }),
    stopExternalApi: () => invoke("stop_external_api"),
    listApiClients: () => invoke("list_api_clients"),
    createApiClient: (name, caps) => invoke("create_api_client", { name, caps }),
    revokeApiClient: (clientId) => invoke("revoke_api_client", { clientId }),
    listApiAudit: (limit = 50) => invoke("list_api_audit", { limit }),
    clearApiAudit: () => invoke("clear_api_audit"),
    checkForUpdate: () => invoke("check_for_update"),
    installUpdate: () => invoke("install_update"),
  };
  // Проверка обновлений идёт по кругу каждые 6 часов, и без этой памяти одно
  // и то же предложение всплывало бы снова и снова, пока пользователь не
  // обновится. Помним версию, а не факт показа: на следующую версию тост
  // появится опять. Память живёт в сессии - после перезапуска напомнить один
  // раз уместно.
  let offeredVersion = null;
  const offerUpdate = info => {
    if (!info?.available_version) return;
    // Кнопка в строке заголовка остаётся на виду, даже когда уведомление уже
    // пропало: иначе о новой версии узнать можно было только из настроек.
    window.showUpdateButton?.(info.available_version, info.downloaded, info.notes);
    if (offeredVersion === info.available_version) return;
    offeredVersion = info.available_version;
    const message = wizardLocale === "en" ? `truemail ${info.available_version} is available` : `Доступен truemail ${info.available_version}`;
    showToast(message, L("Обновить", "Update"), async () => {
      const status = document.getElementById("updateStatus");
      if (status) status.textContent = L("Скачиваю и устанавливаю обновление…", "Downloading and installing the update…");
      // Через ту же точку, что и кнопка в строке заголовка: обе должны видеть
      // общее состояние установки.
      if (window.startUpdateInstall) await window.startUpdateInstall();
      else await window.tm.installUpdate();
    });
  };
  tauri.event?.listen("truemail-update-available", event => offerUpdate(event.payload)).catch(console.error);
  tauri.event?.listen("truemail-update-progress", event => {
    const status = document.getElementById("updateStatus"), progress = event.payload;
    if (!status || !progress) return;
    if (progress.event === "finished") status.textContent = L("Обновление скачано, запускаю установку…", "Update downloaded, starting installation…");
    else if (progress.total) {
      const percent = Math.min(100, Math.round(progress.downloaded / progress.total * 100));
      status.textContent = L(`Скачано ${percent}%`, `Downloaded ${percent}%`);
    }
  }).catch(console.error);
  tauri.event?.listen("truemail-global-shortcut", event => {
    const action = event.payload;
    if (action === "compose") document.getElementById("composeBtn")?.click();
    else if (action === "search") document.getElementById("searchBox")?.click();
  }).catch(console.error);

  // "Отправить -> truemail" в проводнике: пути файлов приходят аргументами
  // процесса и складываются в очередь ядра. Событие лишь сообщает, что очередь
  // пополнил второй экземпляр программы.
  tauri.event?.listen("truemail-attach-files", () => {
    window.consumePendingAttachments?.();
  }).catch(console.error);

  // Очередь файлов из аргументов запуска живёт в ядре, пока её не заберут:
  // пока мастер настройки не завершён или нет ни одного аккаунта, письмо
  // открывать некуда - файлы ждут в очереди, композер их не выдернет.
  window.consumePendingAttachments = function () {
    if (!window.tmComposerReady) return Promise.resolve();
    return window.tm.takePendingAttachments()
      .then(paths => { if (paths.length) window.composeWithFiles?.(paths); })
      .catch(console.error);
  };

  // Открытие письма по клику "Открыть" в своём уведомлении.
  tauri.event?.listen("truemail-open-message", async event => {
    const id = Number(event.payload);
    if (!Number.isFinite(id)) return;
    try { await window.reloadCoreData?.(); } catch (_) {}
    await window.openMessageById?.(id);
  }).catch(console.error);
  tauri.event?.listen("truemail-open-tasks", () => window.openTasksSection?.()).catch(console.error);

  // Переход в календарь по клику "Открыть" в карточке изменения встречи.
  tauri.event?.listen("truemail-open-event", event => {
    const payload = event.payload || {};
    window.openCalendarEventById?.(payload.event_id ?? null, payload.start ?? null);
  }).catch(console.error);

  const MIN_RELOAD_INTERVAL = 5000;
  let reloadTimer = null, lastReloadAt = 0, reloadPending = false, reloadRunning = false;
  const changedMailAccounts = new Set();
  let auxiliaryPending = false;
  let dataEpoch = 0;
  async function runReload() {
    reloadTimer = null;
    if (document.hidden || reloadRunning) return;
    reloadRunning = true;
    const full = reloadPending;
    reloadPending = false;
    const ids = [...changedMailAccounts];
    changedMailAccounts.clear();
    try {
      if (full) await window.reloadCoreData();
      else if (ids.length) await window.reloadMailData(ids);
    } catch (error) {
      if (full) reloadPending = true;
      ids.forEach(id => changedMailAccounts.add(id));
      console.error(error);
    } finally {
      reloadRunning = false;
      lastReloadAt = Date.now();
      if (reloadPending || changedMailAccounts.size) scheduleReload(0);
    }
  }
  function scheduleReload(delay = 250) {
    if (reloadTimer || document.hidden) return;
    const wait = Math.max(delay, MIN_RELOAD_INTERVAL - (Date.now() - lastReloadAt));
    reloadTimer = setTimeout(() => { runReload().catch(console.error); }, Math.max(0, wait));
  }
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      window.releaseHiddenMemory?.();
      return;
    }
    window.restoreAfterHidden?.();
    window.refreshStorageStatus?.();
    if (reloadPending || changedMailAccounts.size) scheduleReload(0);
    if (auxiliaryPending) window.reloadAuxiliaryData();
  });
  tauri.event?.listen("truemail-data-changed", event => {
    const data = event.payload;
    if (data?.scope === "auxiliary") {
      window.reloadAuxiliaryData();
      return;
    }
    if (data?.scope === "mail") changedMailAccounts.add(data.account_id);
    else reloadPending = true;
    scheduleReload();
    window.scheduleStorageStatus?.();
  }).catch(console.error);
  const searchIndexListener = tauri.event?.listen("truemail-search-index-ready", () => {
    window.refreshActiveSearch?.();
  }).catch(console.error);
  tauri.event?.listen("truemail-imap-reconciliation", event => window.handleImapReconciliation(event.payload)).catch(console.error);
  tauri.event?.listen("truemail-permanent-delete-unavailable", () => {
    showToast(L("Почтовый сервер не поддерживает безопасное удаление письма навсегда.",
      "The mail server does not support safe permanent deletion."));
  }).catch(console.error);
  tauri.event?.listen("truemail-before-quit", async event => {
    const composer = document.getElementById("composeView");
    if (composer) composer.inert = true;
    let saved = false;
    try {
      await window.flushComposerDraft?.();
      saved = true;
    } catch (error) {
      showToast(error);
    } finally {
      await window.tm.quitDraftSaved(event.payload, saved);
    }
  }).catch(console.error);
  tauri.event?.listen("truemail-exit-suspended", () => {
    const composer = document.getElementById("composeView");
    if (composer) composer.inert = false;
  }).catch(console.error);
  tauri.event?.listen("truemail-exit-delayed", event => showToast(event.payload)).catch(console.error);
  tauri.event?.listen("truemail-draft-quit-error", () => {
    showToast(L("Черновик не сохранился. Окно остаётся открытым.", "The draft could not be saved. The window stays open."));
  }).catch(console.error);
  tauri.event?.listen("truemail-send-settled", event => {
    if (event.payload?.accepted) showToast(L("Сервер подтвердил отправку", "The server accepted the message"));
    window.reloadQueueSections?.().catch(console.error);
  }).catch(console.error);
  tauri.event?.listen("truemail-cache-progress", event => window.refreshAccountCacheStatus?.(event.payload)).catch(console.error);
  tauri.event?.listen("truemail-sync-state", event => window.handleSyncState?.(event.payload)).catch(console.error);
  tauri.event?.listen("truemail-mail-refresh-finished", event => window.finishManualMailRefresh?.(event.payload)).catch(console.error);
  tauri.event?.listen("truemail-aux-write-sync-warning", () => {
    showToast(L("Запись сохранена на сервере. Обновить список пока не удалось.", "The record was saved on the server. The list could not be refreshed yet."));
  }).catch(console.error);
  // account-connect-progress.md, S-002, S-003: этап попытки подключения,
  // подтверждённый ядром в ходе одного вызова команды (например, переход к
  // ожиданию кода OAuth в браузере или к проверке сервера).
  tauri.event?.listen("truemail-connect-stage", event => window.handleConnectStage?.(event.payload)).catch(console.error);
  tauri.event?.listen("truemail-storage-moved", async () => {
    dataEpoch++;
    knownFolders.clear();
    changedMailAccounts.clear();
    window.resetManualMailRefresh?.();
    await window.reloadCoreData?.();
    await searchIndexListener;
    await window.tm.startRealtime();
  }).catch(console.error);

  async function reloadFolderPages(folderId, loadedCount) {
    const pageSize = window.corePageSize;
    const messages = await window.tm.listMessagesPage(folderId, null, null, pageSize);
    // Возвращаемся к глубине уже открытого списка. Каждая страница заново
    // читается из базы, поэтому удалённое на сервере письмо не остаётся в списке.
    while (messages.length && messages.length < loadedCount) {
      const last = messages.at(-1);
      const limit = Math.min(pageSize || loadedCount, loadedCount - messages.length);
      const page = await window.tm.listMessagesPage(folderId, last.date || "", last.id, limit);
      if (!page.length) break;
      messages.push(...page);
    }
    return messages;
  }

  const knownFolders = new Map();
  async function loadMailData(accounts, accountIds, initial = false) {
    const epoch = dataEpoch;
    const ids = new Set(accountIds);
    const changed = accounts.filter(account => !ids.size || ids.has(account.id) || !knownFolders.has(account.id));
    const groups = await Promise.all(changed.map(account => window.tm.listFolders(account.id)));
    if (epoch !== dataEpoch) return;
    changed.forEach((account, index) => knownFolders.set(account.id, groups[index]));
    const allFolders = accounts.map(account => knownFolders.get(account.id) || []);
    const changedFolders = groups.flat();
    const visible = window.mailRefreshFolderIds?.() || new Set();
    const folders = changedFolders.filter(folder => visible.has(folder.id) || folder.role === "inbox");
    const folderIds = new Set(folders.map(folder => folder.id));
    const depths = window.folderRefreshLoadedDepths?.(new Set(changed.map(account => account.id)));
    const pages = await Promise.all(folders.map(folder => reloadFolderPages(folder.id, depths?.get(folder.id) || 0)));
    if (epoch !== dataEpoch) return;
    if (document.hidden && !initial) {
      if (accountIds.length) accountIds.forEach(id => changedMailAccounts.add(id));
      else reloadPending = true;
      return;
    }
    window.renderCoreAccounts?.(accounts, allFolders, pages.flat(), null, null, [], ids, {folderIds, initial, full: !ids.size});
    if (!initial) await window.refreshPinnedForView?.(true);
  }
  async function loadFirstMailPage(accounts) {
    await loadMailData(accounts, [], true);
  }

  let coreReloadChain = null;
  window.reloadMailData = (accountIds = []) => {
    if (document.hidden) {
      if (accountIds.length) accountIds.forEach(id => changedMailAccounts.add(id));
      else reloadPending = true;
      return Promise.resolve();
    }
    const epoch = dataEpoch;
    const run = async () => {
      if (epoch !== dataEpoch) return;
      const accounts = await window.tm.listAccounts();
      if (epoch !== dataEpoch) return;
      if (accounts.length) await loadMailData(accounts, accountIds);
      else window.showEmptyMailbox?.();
    };
    const chained = coreReloadChain ? coreReloadChain.then(run, run) : run();
    coreReloadChain = chained;
    chained.catch(() => {}).then(() => { if (coreReloadChain === chained) coreReloadChain = null; });
    return chained;
  };

  let auxiliaryVersion = 0;
  window.reloadAuxiliaryData = () => {
    auxiliaryPending = document.hidden;
    if (auxiliaryPending) return Promise.resolve();
    const version = ++auxiliaryVersion, epoch = dataEpoch;
    const current = () => {
      if (version !== auxiliaryVersion || epoch !== dataEpoch) return false;
      if (document.hidden) { auxiliaryPending = true; return false; }
      return true;
    };
    return Promise.allSettled([
      window.tm.listContacts().then(contacts => { if (current()) window.renderCoreContacts?.(contacts); }),
      window.tm.listCalendarData().then(data => { if (current()) window.renderCoreCalendar?.(data); }),
    ]);
  };
  window.refreshTaskCount = async () => {
    const epoch = dataEpoch;
    const value = await window.tm.overdueMessageTaskCount();
    if (epoch !== dataEpoch) return;
    const count = document.getElementById("tasksOverdueCount");
    if (count) count.textContent = value > 0 ? String(value) : "";
  };
  async function reloadMailSettings() {
    const epoch = dataEpoch;
    const sources = window.tm.listUnifiedSources().then(items => {
      if (epoch === dataEpoch) window.coreUnifiedSettings = Object.fromEntries(items.map(source => [source.folder_id, source.included ? '1' : '0']));
    });
    const smart = window.tm.listSmartFolders().then(items => {
      if (epoch === dataEpoch) window.renderCoreSmartFolders?.(items);
    });
    await Promise.all([sources, smart]);
  }
  window.reloadCoreData = async (accountIds = []) => {
    if (accountIds.length) { await window.reloadMailData(accountIds); return; }
    const auxiliary = Promise.allSettled([reloadMailSettings(), window.reloadAuxiliaryData(), window.refreshTaskCount()]);
    try { await window.reloadMailData(); }
    finally { await auxiliary; }
  };

  // Первичная загрузка только реальных данных из ядра.
  (async () => {
    try {
      await window.localizationReady;
      const bootstrap = await window.tm.bootstrapStatus();
      window.tmStorageReady = bootstrap.ready;
      window.tmDefaultDataDir = bootstrap.data_dir;
      if (window.configureStorageWizard) window.configureStorageWizard(bootstrap);
      if (!bootstrap.ready) {
        if (window.showWizard) window.showWizard(1);
        return;
      }
      // Все настройки разом. Перечислять ключи здесь нельзя: забытый ключ -
      // молча не восстановленная настройка (так терялись show_conversations,
      // preview_lines, contacts_view, notify_position).
      const [accounts, settings] = await Promise.all([
        window.tm.listAccounts(), window.tm.allSettings(),
      ]);
      const onboardingCompleted = settings.onboarding_completed;
      const firstPageSize = Number(settings[window.limitsModel.KEYS.messageFirstPage]);
      if (Number.isSafeInteger(firstPageSize) && firstPageSize > 0) window.corePageSize = firstPageSize;
      // Выставляем до загрузки данных: renderCoreAccounts по этому флагу решает,
      // можно ли открывать композер для файлов из меню "Отправить".
      window.tmOnboardingDone = onboardingCompleted === "true";
      const savedLocale = settings.locale;
      if (savedLocale && window.applyWizardLanguage) window.applyWizardLanguage(savedLocale, false);
      if (window.applyCoreSettings) window.applyCoreSettings(settings);
      if (onboardingCompleted === "true") showView("mailView");
      else if (window.showWizard) window.showWizard(4);
      // undo-send.md S-034 - S-036: незакончившиеся окна отмены восстанавливаются
      // карточкой с фактически оставшимся временем, а письма с истёкшим окном
      // показываются одним сообщением, а не карточкой на каждое письмо.
      window.restoreUndoWindows?.().catch(console.error);
      console.info("truemail: подключено к ядру, аккаунтов:", accounts.length);
      if (accounts.length === 0 && window.showEmptyMailbox) window.showEmptyMailbox();
      // Стартовая загрузка тоже наполняет список: пока она идёт, освобождение
      // памяти при скрытом окне должно её дождаться, иначе очистка сработает
      // впустую и список тут же наполнится заново.
      else {
        try { await loadFirstMailPage(accounts); }
        finally {
          // Запуск свёрнутым (автозагрузка в трей) или сворачивание прямо во
          // время стартовой загрузки: разметка успела построиться в скрытом окне,
          // поэтому освобождаем сразу - обработчик сворачивания это пропустил.
          if (document.hidden) { window.releaseHiddenMemory?.(); reloadPending = true; }
        }
      }
      Promise.allSettled([
        window.refreshKeybindings?.(),
        window.reloadQuickSteps?.(),
        window.reloadMailRules?.(),
        window.reloadSenderSections?.(),
        window.reloadQueueSections?.(),
        window.loadUndoSendSetting?.(),
        window.reloadLimitSettings?.(),
        reloadMailSettings(),
        window.reloadAuxiliaryData(),
        window.refreshTaskCount(),
        window.refreshPinnedForView?.(),
      ]).then(results => results.forEach(result => {
        if (result.status === "rejected") console.error(result.reason);
      }));
      // Запуск из меню "Отправить": файлы ждали в ядре, пока грузился интерфейс.
      // Только на настроенной программе - в визарде композер открывать некуда,
      // поэтому очередь остаётся в ядре, а забирает её finishOnboarding.
      window.tmComposerReady = onboardingCompleted === "true" && accounts.length > 0;
      window.consumePendingAttachments();
      if (accounts.length) {
        const releaseSnoozed = async () => {
          const released = await window.tm.releaseDueSnoozes();
          if (released) {
            (await window.tm.listAccounts()).forEach(account => changedMailAccounts.add(account.id));
            scheduleReload(0);
          }
        };
        releaseSnoozed().catch(console.error);
        // Срок между проверками отложенных писем - настройка ядра, а не число
        // здесь. Цикл спрашивает её перед каждым оборотом: записанное значение
        // действует со следующего прохода, без перезапуска программы
        // (configurable-limits.md, S-008, S-014).
        window.limitsModel.startLimitLoop(
          window.limitsModel.KEYS.snoozeReleaseSeconds,
          releaseSnoozed,
          { timers: window },
        );
        Promise.resolve(searchIndexListener).then(() => window.tm.startRealtime()).catch(console.error);
        window.tm.syncAccounts().catch(console.error);
        window.tm.syncAuxiliaryAccounts().catch(console.error);
        // DAV не имеет push-канала: обновляем календарь и контакты отдельно,
        // не перекачивая почту. Письма Yandex приходят через постоянный IMAP IDLE.
        // Gmail проверяет новые ID каждые 25 секунд, а этот проход подхватывает
        // изменения ярлыков/удаления, которые не создали новое входящее письмо.
        // Срок между проходами - настройка ядра, а не число здесь, и читается
        // он перед каждым оборотом (configurable-limits.md, S-008, S-014).
        window.limitsModel.startLimitLoop(
          window.limitsModel.KEYS.backgroundSyncMinutes,
          () => Promise.allSettled([window.tm.syncAccounts(), window.tm.syncAuxiliaryAccounts()]),
          { scale: 60 * 1000, timers: window },
        );
        document.addEventListener("visibilitychange", () => {
          if (document.visibilityState === "visible") {
            // Только фоновая синхронизация. Полную перезагрузку списка тут НЕ
            // делаем: она сбрасывала список на первую страницу и теряла и
            // догруженные письма, и позицию прокрутки при возврате в окно
            // (alt-tab). Новые письма подтянет realtime и периодический sync.
            window.tm.syncAuxiliaryAccounts().catch(console.error);
          }
        });
      }
    } catch (e) {
      console.error("truemail bridge:", e);
    }
  })();
})();

/* Диагностика интерфейса. WebView при исчерпании памяти закрывает страницу
   молча: в журнале ядра не остаётся ни строки, и после падения не по чем
   искать причину. Поэтому пишем сами - ошибки страницы сразу, а замер памяти
   регулярно, чтобы последняя строка перед обрывом показывала, до чего дошло. */
(() => {
  const log = message => window.tm?.uiLog?.(message);
  const short = value => String(value ?? "").slice(0, 300);
  window.addEventListener("error", event => {
    log(`ошибка интерфейса: ${short(event.message)} (${short(event.filename)}:${event.lineno||0})`);
  });
  window.addEventListener("unhandledrejection", event => {
    log(`необработанный отказ: ${short(event.reason?.message || event.reason)}`);
  });
  const MEGABYTE = 1048576;
  let lastReported = 0;
  const measure = (reason) => {
    const memory = performance?.memory;
    const rows = document.querySelectorAll(".msg").length;
    if (!memory) { log(`память интерфейса (${reason}): строк списка ${rows}, замер кучи недоступен`); return; }
    const used = Math.round(memory.usedJSHeapSize / MEGABYTE);
    const limit = Math.round(memory.jsHeapSizeLimit / MEGABYTE);
    // Пишем каждый десятый замер (раз в 10 минут) и всякий раз, когда куча
    // подросла на 64 МБ с прошлой записи или подошла к потолку - у падения
    // из-за памяти в журнале останется нарастающий след, а не ровная строка.
    const grew = used - lastReported >= 64;
    const nearLimit = limit > 0 && used > limit * 0.8;
    if (reason !== "периодический" || grew || nearLimit || lastReported === 0) {
      lastReported = used;
      log(`память интерфейса (${reason}): куча ${used} из ${limit} МБ, строк списка ${rows}${nearLimit ? " - близко к потолку" : ""}`);
    }
  };
  let ticks = 0;
  setInterval(() => { ticks += 1; measure(ticks % 10 === 0 ? "каждые 10 минут" : "периодический"); }, 60000);
  setTimeout(() => measure("старт"), 5000);
})();
