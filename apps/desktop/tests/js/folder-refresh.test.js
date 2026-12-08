'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const {ALL_UI_MODULES, createUiWindow} = require('./ui-window.js');

const accounts = [
  {id: 1, email: 'first@example.test', enabled: true},
  {id: 2, email: 'second@example.test', enabled: true},
  {id: 3, email: 'disabled@example.test', enabled: false},
];
const folder = (id, account_id, display_name, role = null, parent_id = null) => ({
  id, account_id, display_name, remote_path: String(id), role, parent_id,
  unread_count: 0, total_count: 0,
});
const draft = {
  id: 21, folder_id: 11, account_id: 1, subject: 'Черновик с сервера',
  date: '2026-09-20T08:00:00Z', flags: {seen: false, draft: true}, labels: [],
};
const openFolder = (ui, id) => ui.query(`.folder-row[data-folder-id="${id}"]`).onclick();
const completeRefresh = (ui, folderId) => ui.emitTauriEvent('truemail-mail-refresh-finished', {
  account_id: 1, folder_id: folderId, warnings: [],
});

async function openMail() {
  const savedFolders = [folder(11, 1, 'Drafts', 'drafts'), folder(12, 1, 'Project', null, 11),
    folder(13, 2, 'Inbox', 'inbox'), folder(14, 3, 'Archive', 'archive')];
  const pages = new Map();
  const ui = createUiWindow({
    modules: [...ALL_UI_MODULES, './bridge.js'],
    answers: {
      bootstrap_status: {ready: true},
      all_settings: {onboarding_completed: 'true'},
      list_accounts: accounts,
      list_folders: ({accountId}) => savedFolders.filter(folder => folder.account_id === accountId),
      list_messages_page: ({folderId}) => pages.get(folderId) || [],
      list_calendar_data: {calendars: [], events: []},
      list_pinned_messages: {messages: [], ordinary: []},
    },
  });
  await ui.clock.drain();
  await ui.context.reloadCoreData();
  return {ui, savedFolders, pages, button: ui.byId('refreshFolderBtn')};
}

test('кнопка ждёт почтовый сервер, затем обновляет список и счётчики папок', async () => {
  const {ui, savedFolders, pages, button} = await openMail();
  openFolder(ui, 11);
  let release;
  ui.bridge.answer('refresh_mail_account', () => new Promise(resolve => { release = resolve; }));
  const refresh = button.onclick();
  assert.equal(button.disabled, true);
  assert.equal(button.getAttribute('aria-busy'), 'true');
  await button.onclick();
  assert.deepEqual(
    ui.callsOf('refresh_mail_account').map(({args: [{accountId, folderId}]}) => [accountId, folderId]),
    [[1, 11]],
  );
  assert.equal(ui.byId('mailAccountCount').textContent, '0 писем');

  savedFolders[0] = {...savedFolders[0], unread_count: 1, total_count: 1};
  savedFolders[1] = {...savedFolders[1], unread_count: 2, total_count: 2};
  pages.set(11, [draft]);
  release([]);
  await refresh;
  assert.equal(ui.query('.listhead h2').textContent, 'Черновики');
  assert.equal(ui.byId('mailAccountCount').textContent, '1 письмо');
  assert.equal(ui.query('[data-folder-id="11"] .count').textContent, '1');
  assert.equal(ui.query('[data-folder-id="12"] .count').textContent, '2');
  assert.equal(ui.query('.msg[data-message-id="21"] .subj').textContent, draft.subject);
  assert.equal(button.disabled, false);

  ui.bridge.answer('refresh_mail_account', () => {
    savedFolders[0] = {...savedFolders[0], unread_count: 0, total_count: 0};
    pages.delete(11);
    return [];
  });
  await button.onclick();
  assert.equal(ui.byId('mailAccountCount').textContent, '0 писем');
  assert.equal(ui.query('[data-folder-id="11"] .count'), null);
  assert.equal(ui.query('.msg[data-message-id="21"]'), null);
});

test('подтверждение очереди приходит сразу, разные папки можно проверить независимо', async () => {
  const {ui, savedFolders, pages, button} = await openMail();
  ui.bridge.answer('refresh_mail_account', true);
  openFolder(ui, 11);
  await button.onclick();
  assert.equal(button.getAttribute('aria-busy'), 'true');

  openFolder(ui, 12);
  assert.equal(button.disabled, false);
  await button.onclick();
  assert.deepEqual(ui.callsOf('refresh_mail_account').map(call => call.args[0].folderId), [11, 12]);

  savedFolders[0] = {...savedFolders[0], unread_count: 1, total_count: 1};
  pages.set(11, [draft]);
  const contacts = ui.callsOf('list_contacts').length;
  const calendars = ui.callsOf('list_calendar_data').length;
  const otherFolders = ui.callsOf('list_folders').filter(call => call.args[0].accountId === 2).length;
  const ownFolders = ui.callsOf('list_folders').filter(call => call.args[0].accountId === 1).length;
  await Promise.all([completeRefresh(ui, 11), completeRefresh(ui, 11)]);
  assert.equal(ui.callsOf('list_folders').filter(call => call.args[0].accountId === 1).length, ownFolders + 1);
  assert.equal(ui.query('[data-folder-id="11"] .count').textContent, '1');
  assert.equal(button.getAttribute('aria-busy'), 'true');
  assert.equal(ui.callsOf('list_contacts').length, contacts);
  assert.equal(ui.callsOf('list_calendar_data').length, calendars);
  assert.equal(ui.callsOf('list_folders').filter(call => call.args[0].accountId === 2).length, otherFolders);
  await completeRefresh(ui, 12);
  assert.equal(button.disabled, false);
});

test('подпапка обновляет свой ящик, а умная папка проверяет все включённые ящики', async () => {
  const {ui, button} = await openMail();
  ui.bridge.answer('refresh_mail_account', ({accountId}) => {
    if (accountId === 2) throw {kind: 'network_unavailable', message: 'Сервер недоступен'};
    return [];
  });
  openFolder(ui, 12);
  assert.equal(button.disabled, false);
  const refreshing = button.onclick();
  openFolder(ui, 13);
  await refreshing;
  assert.equal(ui.query('.listhead h2').textContent, 'Входящие');
  assert.equal(ui.callsOf('refresh_mail_account')[0].args[0].folderId, 12);
  await ui.evaluate('filterSmart(0)');
  await button.onclick();
  assert.deepEqual(
    ui.callsOf('refresh_mail_account').map(({args: [{accountId, folderId}]}) => [accountId, folderId]),
    [[1, 12], [1, null], [2, null]],
  );
  assert.ok(ui.query('#activityPanel .activity-entry-text'));
  assert.equal(button.disabled, false);
  assert.equal(button.getAttribute('aria-busy'), 'false');
  openFolder(ui, 14);
  assert.equal(button.disabled, true);
});

test('непустая страница одного ящика сохраняет открытое письмо другого ящика', async () => {
  const {ui, savedFolders, pages, button} = await openMail();
  savedFolders.push(folder(15, 1, 'Inbox', 'inbox'));
  const reading = {...draft, id: 33, folder_id: 13, account_id: 2, subject: 'Письмо из второго ящика'};
  pages.set(13, [reading]);
  await ui.context.reloadCoreData();
  openFolder(ui, 11);
  ui.bridge.answer('refresh_mail_account', true);
  await button.onclick();
  pages.set(15, [{...draft, id: 55, folder_id: 15}]);
  openFolder(ui, 13);
  await ui.evaluate('showMessage(messages.find(message=>message.id===33))');
  await completeRefresh(ui, 11);
  assert.equal(ui.byId('tSubject').textContent, reading.subject);
  assert.ok(ui.query('.msg[data-message-id="33"]'));
});

test('медленный ответ календаря сохраняет раскрытую форму кэша и выбранные папки', async () => {
  const {ui} = await openMail();
  ui.bridge.answer('account_cache_status', {
    folder_ids: [11, 12], known_messages: 1, downloaded_messages: 1, large_missing_messages: 0,
    estimated_message_bytes: 100, prefetch_max_bytes: 5242880,
  });
  const panel = ui.query('.account-card[data-account-id="1"] .account-cache-panel');
  panel.open = true;
  await panel.refreshCacheStatus();
  const choice = panel.querySelector('.cache-folders input');
  let release;
  ui.bridge.answer('list_calendar_data', () => new Promise(resolve => { release = resolve; }));
  const auxiliary = ui.context.reloadAuxiliaryData();
  choice.checked = false;
  release({calendars: [{id: 4, account_id: 1, name: 'Проект'}], events: []});
  await auxiliary;
  assert.equal(ui.query('.account-card[data-account-id="1"] .account-cache-panel'), panel);
  assert.equal(panel.open, true);
  assert.equal(choice.checked, false);
  assert.equal(ui.query('.account-card[data-account-id="1"] .calendar-chip').textContent, 'Проект');
});

test('перечень ящика убирает письма пропавшей папки и сохраняет строки другого ящика', async () => {
  const {ui, savedFolders, pages, button} = await openMail();
  const reading = {...draft, id: 33, folder_id: 13, account_id: 2};
  pages.set(11, [draft]);
  pages.set(13, [reading]);
  await ui.context.reloadCoreData();
  openFolder(ui, 11);
  await ui.evaluate('window.loadLocalFolderPage(11)');
  await ui.evaluate('showMessage(messages.find(message=>message.id===21))');
  ui.bridge.answer('refresh_mail_account', true);
  await button.onclick();
  savedFolders.splice(savedFolders.findIndex(folder => folder.id === 11), 1);
  await completeRefresh(ui, 11);
  assert.notEqual(ui.byId('tSubject').textContent, draft.subject);
  assert.equal(ui.evaluate('messages.some(message=>message.id===21)'), false);
  assert.equal(ui.evaluate('messages.some(message=>message.id===33)'), true);
});

test('пустая локальная папка IMAP позволяет начать серверную догрузку', async () => {
  const {ui, savedFolders} = await openMail();
  savedFolders[0] = {...savedFolders[0], total_count: 21};
  ui.bridge.answer('fetch_older_messages', {fetched: 1, oldest: draft.date, messages: [draft]});
  await ui.context.reloadCoreData();
  openFolder(ui, 11);
  await ui.evaluate('loadNextMessagePage(true)');
  assert.equal(ui.callsOf('fetch_older_messages')[0].args[0].folderId, 11);
  assert.ok(ui.query('.msg[data-message-id="21"]'));
});

test('ручная проверка перечитывает уже загруженные страницы папки', async () => {
  const {ui, button} = await openMail();
  const deleted = {...draft, id: 20, subject: 'Удалённый черновик', date: '2026-09-19T08:00:00Z'};
  const replacement = {...deleted, id: 19, subject: 'Черновик со следующей страницы'};
  let older = deleted;
  ui.context.corePageSize = 1;
  ui.bridge.answer('list_messages_page', ({folderId, beforeId}) => {
    if (folderId !== 11) return [];
    if (!beforeId) return [draft];
    return beforeId === draft.id ? [older] : [];
  });
  await ui.context.reloadCoreData();
  openFolder(ui, 11);
  await ui.evaluate('loadNextMessagePage()');
  assert.equal(ui.query('.msg[data-message-id="20"] .subj').textContent, deleted.subject);

  ui.bridge.answer('refresh_mail_account', () => {
    older = replacement;
    return [];
  });
  await button.onclick();
  assert.equal(ui.query('.msg[data-message-id="20"]'), null);
  assert.equal(ui.query('.msg[data-message-id="19"] .subj').textContent, replacement.subject);
});

test('ошибка чтения закреплений сохраняет показанные письма до успешной проверки', async () => {
  const {ui, button} = await openMail();
  const pinned = {...draft, pinned_at: '2026-09-20T08:30:00Z'};
  ui.bridge.answer('list_pinned_messages', {messages: [pinned], ordinary: []});
  await ui.context.reloadCoreData();
  openFolder(ui, 11);
  assert.ok(ui.query('.msg[data-message-id="21"]'));

  ui.bridge.answer('list_pinned_messages', () => { throw new Error('Проверочный отказ'); });
  await button.onclick();
  assert.ok(ui.query('.msg[data-message-id="21"]'));
  assert.equal(button.disabled, false);

  ui.bridge.answer('list_pinned_messages', {messages: [], ordinary: []});
  await button.onclick();
  assert.equal(ui.query('.msg[data-message-id="21"]'), null);
});

test('страница метки, запрошенная до обновления, не возвращает удалённое письмо', async () => {
  const {ui, button} = await openMail();
  const label = {id: 1, name: 'Проект', color: '#004488'};
  ui.bridge.answer('list_labels', [label]);
  await ui.context.reloadCoreData();
  let release;
  ui.bridge.answer('list_label_messages_page', () => new Promise(resolve => { release = resolve; }));
  ui.query('#tagsNav .tag-row').onclick();
  openFolder(ui, 11);
  await button.onclick();
  release([{...draft, labels: [label.name]}]);
  await ui.clock.drain();
  assert.equal(ui.evaluate('messages.some(message => message.id === 21)'), false);
});
