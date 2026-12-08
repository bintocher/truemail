// Проверки сообщений об ошибках: выбор текста и действия по виду ошибки,
// журнал событий строки статуса (ui/modules/activity-log.js) и настоящий путь
// показа - запись в строке и журнале, кнопка действия (composer.js).
// Тексты берутся из ui/locales: записанное в проверке русское слово
// расходится с интерфейсом молча, а запасная таблица внутри модуля прячет
// пропажу ключа в каталоге переводов.
// Спецификации: specs/error-kinds-and-messages.md, specs/status-activity-log.md.
// Запуск: node --test apps/desktop/tests/js/error-presentation.test.js (Node 22+).
'use strict';
const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {
  ERROR_KINDS,
  ACTION_KEYS,
  presentError,
  formatErrorDetails,
  shouldShowSyncToast,
  formatAccountErrorText,
  nextSyncToastMemo,
} = require('../../ui/modules/error-presentation.js');
const {
  createLog,
  addEntry,
  beginAction,
  finishAction,
  actionAvailable,
} = require('../../ui/modules/activity-log.js');
const {startApp} = require('./ui-window.js');

const uiRoot = path.join(__dirname, '../../ui');
const translations = {
  ru: JSON.parse(fs.readFileSync(path.join(uiRoot, 'locales/ru.json'), 'utf8')),
  en: JSON.parse(fs.readFileSync(path.join(uiRoot, 'locales/en.json'), 'utf8')),
};
const ru = key => translations.ru[key];

// S-005, S-006: каждый известный вид имеет два перевода и одно действие.
test('S-005, S-006: известные виды выбирают локализованный текст и действие', () => {
  Object.keys(ERROR_KINDS).filter(kind => kind !== 'unknown').forEach(kind => {
    const shown = presentError({kind, message: 'internal text'}, {locale: 'ru', translations, connected: true});
    const english = presentError({kind, message: 'internal text'}, {locale: 'en', translations, connected: true});
    assert.notEqual(shown.text, 'internal text', kind);
    assert.notEqual(english.text, 'internal text', kind);
    assert.notEqual(shown.text, english.text, kind);
    assert.ok(shown.action, kind);
    assert.ok(shown.actionLabel, kind);
  });
});

// S-006, S-018: у известного вида текст всегда берётся из таблицы переводов,
// а собственный текст сервера остаётся в подробностях. Иначе на экран попадал
// бы внутренний текст транспорта вместо объяснения.
test('S-006, S-018: текст известного вида - только из таблицы переводов', () => {
  const known = presentError({kind: 'timeout', message: 'какой-то внутренний текст'}, {locale: 'ru', translations});
  assert.equal(known.text, ru('errorTimeout'));
  const warning = presentError({kind: 'server_unavailable', message: 'транспорт (ews-http): HTTP 500'}, {locale: 'ru', translations});
  assert.equal(warning.text, ru('errorServerUnavailable'));
  assert.match(warning.details, /HTTP 500/);
});

test('S-006: вход выбирает действие по наличию сохранённого аккаунта', () => {
  assert.equal(presentError({kind: 'invalid_credentials', account_id: 7}, {translations, connected: true}).action, 'reconnect');
  assert.equal(presentError({kind: 'needs_reauth'}, {translations, connected: false}).action, 'check_and_retry');
  assert.equal(presentError({kind: 'timeout'}, {translations}).action, 'retry');
  assert.equal(presentError({kind: 'rate_limited', retry_at: '2026-09-16T20:00:00Z'}, {translations}).action, 'wait');
  assert.equal(presentError({kind: 'account_config'}, {translations}).action, 'settings');
  assert.equal(presentError({kind: 'crypto_error'}, {translations}).action, 'diagnostics');
});

test('S-007, S-011: неизвестный и старый ответ не классифицируются по тексту', () => {
  const old = presentError({message: 'invalid_grant rateLimitExceeded'}, {locale: 'ru', translations});
  const strange = presentError({kind: 'future_kind', message: 'password rejected'}, {locale: 'ru', translations});
  assert.equal(old.kind, 'unknown');
  assert.equal(strange.kind, 'unknown');
  // F11: вид остаётся unknown, но собственный текст программы (проверка полей,
  // отказ файловой операции) показывается, а не теряется за общим текстом.
  assert.equal(old.text, 'invalid_grant rateLimitExceeded');
  assert.equal(old.action, 'diagnostics');
});

test('F11: unknown без текста показывает общий текст, unknown с текстом - свой', () => {
  const withText = presentError({kind: 'unknown', message: 'укажите имя пользователя и IMAP-сервер'}, {locale: 'ru', translations});
  assert.equal(withText.text, 'укажите имя пользователя и IMAP-сервер');
  [{kind: 'unknown', message: ''}, {kind: 'unknown'}, {kind: 'unknown', message: '   '}].forEach(error => {
    assert.equal(presentError(error, {locale: 'ru', translations}).text, ru('errorUnknown'), JSON.stringify(error));
  });
});

test('S-016: только два вида требуют повторного входа', () => {
  Object.keys(ERROR_KINDS).forEach(kind => {
    assert.equal(
      presentError({kind}, {translations}).requiresReauth,
      kind === 'invalid_credentials' || kind === 'needs_reauth',
      kind,
    );
  });
});

test('S-017: основной текст называет нужный аккаунт', () => {
  const account = {id: 2, email: 'work@example.com', display_name: 'Работа'};
  const shown = presentError({kind: 'server_unavailable', account_id: 2, message: 'HTTP 500'}, {locale: 'ru', translations, account});
  assert.match(shown.text, /Работа \(work@example\.com\)/);
  assert.doesNotMatch(shown.text, /HTTP 500/);
  const unnamed = presentError({kind: 'timeout', account_id: 3, message: 'timeout'}, {locale: 'ru', translations, account: {id: 3, email: 'home@example.com', display_name: ''}});
  assert.match(unnamed.text, /^home@example\.com:/);
});

test('S-019: подробности содержат сервер, код, местное время и транспорт', () => {
  const details = formatErrorDetails({
    kind: 'server_unavailable',
    message: 'transport failed',
    server: 'mail.example.com:443',
    response_code: 503,
    attempted_at: '2026-09-17T10:20:30Z',
  }, {locale: 'ru', translations});
  assert.ok(details.includes(`${ru('errorDetailServer')}: mail.example.com:443`), details);
  assert.ok(details.includes(`${ru('errorDetailResponseCode')}: 503`), details);
  assert.ok(details.includes(`${ru('errorDetailAttemptedAt')}:`), details);
  assert.ok(details.includes(`${ru('errorDetailTransport')}: transport failed`), details);
  // Время показывается местным, а не так, как его прислало ядро.
  assert.doesNotMatch(details, /2026-09-17T10:20:30Z/);
});

test('S-021: первый и очередной проход имеют разные формулировки', () => {
  const first = presentError({kind: 'timeout', message: 'raw', sync_phase: 'initial'}, {locale: 'ru', translations});
  const regular = presentError({kind: 'timeout', message: 'raw', sync_phase: 'regular'}, {locale: 'ru', translations});
  assert.equal(first.text, `${ru('errorSyncInitialDeferred')} ${ru('errorTimeout')}`);
  assert.equal(regular.text, `${ru('errorSyncRegularDeferred')} ${ru('errorTimeout')}`);
  assert.notEqual(first.text, regular.text);
});

// S-007: каждый ключ, которым пользуется модуль, обязан быть в обоих каталогах
// переводов. Запасная таблица внутри модуля подменяет пропавший ключ русской
// строкой, и потеря перевода доходит до пользователя незамеченной.
test('S-007: у каждого вида ошибки и каждого действия есть перевод в обоих каталогах', () => {
  const used = [
    ...Object.values(ERROR_KINDS).map(row => row.messageKey),
    ...Object.values(ACTION_KEYS),
    'errorAccountsPrefix', 'errorSyncInitialDeferred', 'errorSyncRegularDeferred',
    'errorDetailServer', 'errorDetailResponseCode', 'errorDetailAttemptedAt', 'errorDetailTransport',
    'errorActionPending', 'errorActionSucceeded', 'errorDetails',
  ];
  used.forEach(key => {
    assert.ok(translations.ru[key], `нет русского перевода ключа ${key}`);
    assert.ok(translations.en[key], `нет английского перевода ключа ${key}`);
  });
  // И показывается именно значение каталога, а не запасная строка модуля.
  Object.entries(ERROR_KINDS).forEach(([kind, row]) => {
    ['ru', 'en'].forEach(locale => {
      assert.equal(
        presentError({kind}, {locale, translations}).text,
        translations[locale][row.messageKey],
        `${kind} на языке ${locale}`,
      );
    });
  });
});

// --- Журнал событий строки статуса (ui/modules/activity-log.js) ---

function item(kind, text, accountId = 1, action = 'retry', hasAction = false) {
  return {level: 'error', kind, text, accountId, action, hasAction};
}
const add = (log, value, time, capacity = null) => addEntry(log, value, time, capacity).log;

test('S-008: три одинаковых сообщения - одна запись со счётчиком и временем последнего', () => {
  let log = add(createLog(), item('timeout', 'Ошибка'), 1000);
  log = add(log, item('network_unavailable', 'Другая'), 2000);
  log = add(log, item('timeout', 'Ошибка'), 5000);
  log = add(log, item('timeout', 'Ошибка'), 9000);
  assert.equal(log.entries.length, 2);
  // Повтор поднимает запись наверх: строка статуса показывает именно её.
  assert.equal(log.entries[0].text, 'Ошибка');
  assert.equal(log.entries[0].count, 3);
  assert.equal(log.entries[0].time, 9000);
});

test('S-009: переполненный журнал теряет самые старые записи, новые идут первыми', () => {
  let log = createLog();
  for (let index = 1; index <= 4; index += 1) log = add(log, item(`kind-${index}`, `text-${index}`), index * 1000, 3);
  assert.deepEqual(log.entries.map(entry => entry.text), ['text-4', 'text-3', 'text-2']);
});

// S-008: ключ повтора строится из вида, аккаунта, текста и действия. Каждое
// поле проверяется своей парой.
test('S-008: вид, аккаунт, текст и действие - каждое поле входит в ключ повтора', () => {
  const base = item('timeout', 'same', 1, 'retry');
  const differences = {
    вид: item('network_unavailable', 'same', 1, 'retry'),
    аккаунт: item('timeout', 'same', 2, 'retry'),
    текст: item('timeout', 'other', 1, 'retry'),
    действие: item('timeout', 'same', 1, 'diagnostics'),
  };
  Object.entries(differences).forEach(([field, second]) => {
    const log = add(add(createLog(), base, 1000), second, 2000);
    assert.equal(log.entries.length, 2, `отличается ${field} - это разные записи`);
  });
  const repeated = add(add(createLog(), base, 1000), {...base}, 2000);
  assert.equal(repeated.entries.length, 1);
  assert.equal(repeated.entries[0].count, 2);
});

test('S-020: действие меняет ту же запись на ожидание и исход, история остаётся', () => {
  const start = add(createLog(), {...item('timeout', 'Ошибка', 1, 'retry', true), callback: () => {}}, 1000);
  const id = start.entries[0].id;
  const pending = beginAction(start, id, ru('errorActionPending'));
  assert.equal(pending.entries[0].actionState, 'pending');
  assert.equal(actionAvailable(pending.entries[0], 1000), false, 'повторное нажатие во время работы невозможно');
  const success = finishAction(pending, id, {ok: true, text: ru('errorActionSucceeded')}, 2000);
  assert.equal(success.entries[0].text, 'Ошибка', 'запись остаётся в истории как была');
  assert.equal(success.entries[0].actionStatus, ru('errorActionSucceeded'));
  assert.equal(success.entries[0].hasAction, false);
  const failed = finishAction(pending, id, {ok: false, item: {text: 'Новая причина', hasAction: true}}, 2000);
  assert.equal(failed.entries[0].id, id);
  assert.equal(failed.entries[0].text, 'Новая причина');
  assert.equal(failed.unseenError, true);
});

test('повтор после выполненного действия снова даёт действие, во время работы - не трогает его', () => {
  const first = () => {};
  const second = () => {};
  const undo = callback => ({level: 'info', kind: 'notice', text: 'Письмо перемещено в архив', action: 'Отменить', hasAction: true, callback});
  let log = add(createLog(), undo(first), 1000);
  const id = log.entries[0].id;
  // Пока отмена первого переноса выполняется, повтор не снимает ожидание.
  log = add(beginAction(log, id, 'ждём'), undo(second), 2000);
  assert.equal(log.entries[0].actionState, 'pending');
  assert.deepEqual(log.entries[0].callbacks, [first]);
  assert.equal(actionAvailable(log.entries[0], 2000), false);
  // Отмена выполнена, следующий перенос с тем же текстом снова отменяем.
  log = finishAction(log, id, {ok: true, text: 'готово'}, 3000);
  log = add(log, undo(second), 4000);
  assert.equal(log.entries.length, 1);
  assert.equal(actionAvailable(log.entries[0], 4000), true);
  assert.deepEqual(log.entries[0].callbacks, [second]);
});

test('ключ предмета различает записи с одинаковым текстом: две отправки - две отмены', () => {
  const send = key => ({level: 'info', kind: 'notice', text: 'Отправка через 5 с', action: 'undo', hasAction: true, callback: () => {}, key});
  const log = add(add(createLog(), send('send-1-8'), 1000), send('send-1-9'), 1500);
  assert.equal(log.entries.length, 2);
});

test('после отказа действия повтор прежней причины не склеивается с новой', () => {
  let log = add(createLog(), {...item('timeout', 'Таймаут', 1, 'retry', true), callback: () => {}}, 1000);
  const id = log.entries[0].id;
  log = finishAction(beginAction(log, id, 'ждём'), id, {ok: false, item: {kind: 'invalid_credentials', text: 'Нужно войти', action: 'reconnect', hasAction: true, callback: () => {}}}, 2000);
  log = add(log, {...item('timeout', 'Таймаут', 1, 'retry', true), callback: () => {}}, 3000);
  assert.deepEqual(log.entries.map(entry => entry.text), ['Таймаут', 'Нужно войти']);
});

test('новая причина после отказа не наследует ключ и срок прежнего действия', () => {
  let log = add(createLog(), {level: 'info', kind: 'notice', text: 'Отправка через 3 с', action: 'undo', hasAction: true, callback: () => {}, key: 'send-1-8', actionUntil: 5000}, 1000);
  const id = log.entries[0].id;
  const reason = {kind: 'timeout', text: 'Сервер не ответил', action: 'retry', hasAction: true, callback: () => {}};
  log = finishAction(beginAction(log, id, 'ждём'), id, {ok: false, item: reason}, 6000);
  assert.equal(actionAvailable(log.entries[0], 6000), true, 'истёкшее окно отмены не переходит к новой причине');
  log = add(log, {...reason, level: 'error'}, 7000);
  assert.equal(log.entries.length, 1, 'повтор той же причины склеивается с ней');
});

test('объединённая запись после выполненного действия берёт обработчик нового события', () => {
  const old = () => {};
  const fresh = () => {};
  let log = addEntry(createLog(), grouped('one', 1, 'one@example.com', {hasAction: true, callback: old}), 1000, null, formatAccounts).log;
  const id = log.entries[0].id;
  log = finishAction(beginAction(log, id, 'ждём'), id, {ok: true, text: 'готово'}, 2000);
  log = addEntry(log, grouped('one', 1, 'one@example.com', {hasAction: true, callback: fresh}), 3000, null, formatAccounts).log;
  assert.deepEqual(log.entries[0].callbacks, [fresh]);
  assert.equal(actionAvailable(log.entries[0], 3000), true);
});

test('действие с истёкшим сроком недоступно, запись остаётся строкой истории', () => {
  const log = add(createLog(), {level: 'info', kind: 'notice', text: 'Письмо перемещено', action: 'undo', hasAction: true, callback: () => {}, actionUntil: 5000}, 1000);
  assert.equal(actionAvailable(log.entries[0], 4999), true);
  assert.equal(actionAvailable(log.entries[0], 5000), false);
  assert.equal(log.entries.length, 1);
});

test('S-022, S-024: сразу сообщаются только виды, требующие решения человека', () => {
  ['network_unavailable', 'timeout', 'server_unavailable', 'rate_limited'].forEach(kind => {
    assert.equal(shouldShowSyncToast({kind, retries_exhausted: false}), false, kind);
  });
  ['invalid_credentials', 'needs_reauth', 'forbidden', 'certificate_error', 'account_config'].forEach(kind => {
    assert.equal(shouldShowSyncToast({kind, retries_exhausted: false}), true, kind);
  });
  assert.equal(shouldShowSyncToast({kind: 'storage_error', retries_exhausted: true}), false);
  assert.equal(shouldShowSyncToast({kind: 'server_unavailable', retries_exhausted: true}), true);
});

const formatAccounts = (baseText, accounts, value) => formatAccountErrorText(baseText, accounts, value.locale, value.translations);
const grouped = (text, accountId, email, extra = {}) => ({
  ...item('server_unavailable', text, accountId), groupByKind: true, baseText: ru('errorServerUnavailable'),
  accounts: [{id: accountId, email}], locale: 'ru', translations, ...extra,
});

test('S-023: один вид объединяет аккаунты в одной записи', () => {
  let log = addEntry(createLog(), grouped('one', 1, 'one@example.com'), 1000, null, formatAccounts).log;
  log = addEntry(log, grouped('two', 2, 'two@example.com'), 2000, null, formatAccounts).log;
  assert.equal(log.entries.length, 1);
  assert.deepEqual(log.entries[0].accountIds, [1, 2]);
  assert.match(log.entries[0].text, /one@example\.com/);
  assert.match(log.entries[0].text, /two@example\.com/);
});

test('G3: повторный сбой того же аккаунта не дублирует обработчик действия', () => {
  const callbackA1 = () => {};
  const callbackA2 = () => {};
  let log = addEntry(createLog(), grouped('one', 1, 'one@example.com', {callback: callbackA1}), 1000, null, formatAccounts).log;
  log = addEntry(log, grouped('one-again', 1, 'one@example.com', {callback: callbackA2}), 2000, null, formatAccounts).log;
  assert.equal(log.entries.length, 1);
  assert.deepEqual(log.entries[0].callbacks, [callbackA1]);
  assert.equal(log.entries[0].count, 2);
});

test('G4: объединение записи очищает подробности от первого аккаунта', () => {
  let log = addEntry(createLog(), grouped('one', 1, 'one@example.com', {details: 'Код ответа: 503'}), 1000, null, formatAccounts).log;
  assert.equal(log.entries[0].details, 'Код ответа: 503');
  log = addEntry(log, grouped('two', 2, 'two@example.com', {details: 'Код ответа: 500'}), 2000, null, formatAccounts).log;
  assert.equal(log.entries[0].details, '');
});

test('одна беда одного ящика показывается один раз, смена причины - снова', () => {
  const failure = {account_id: 7, kind: 'server_unavailable', status: 'error'};
  const first = nextSyncToastMemo({}, failure);
  assert.equal(first.show, true);
  assert.equal(nextSyncToastMemo(first.memo, failure).show, false);
  assert.equal(nextSyncToastMemo(first.memo, {account_id: 7, kind: 'invalid_credentials'}).show, true);
  // Успешный проход снимает память о беде, и та же причина сообщается заново.
  const healed = nextSyncToastMemo(first.memo, {account_id: 7, status: 'ready'});
  assert.equal(healed.show, false);
  assert.equal(nextSyncToastMemo(healed.memo, failure).show, true);
  // Разные ящики считаются отдельно.
  assert.equal(nextSyncToastMemo(first.memo, {account_id: 1, kind: 'server_unavailable'}).show, true);
});

// --- Настоящий путь: строка статуса и журнал в окне ---

const ACCOUNT = {id: 1, email: 'me@example.test', display_name: 'Мой ящик'};
const entries = app => app.document.querySelectorAll('#activityPanel .activity-entry');
const entryText = entry => entry.querySelector('.activity-entry-text').textContent;
const statusText = app => app.document.querySelector('#statusbarText .statusbar-entry-text')?.textContent ?? '';

async function errorApp(options = {}) {
  const app = startApp({accounts: [ACCOUNT], ...options});
  await app.ready();
  await app.setLanguage('ru');
  return app;
}

test('S-005, S-019: ошибка идёт в строку статуса и журнал с подробностями и действием', async () => {
  const app = await errorApp();
  app.sandbox.window.showApiError({
    kind: 'server_unavailable', account_id: 1, message: 'transport failed',
    server: 'mail.example.test:443', response_code: 503,
  });
  const expected = `Мой ящик (me@example.test): ${ru('errorServerUnavailable')}`;
  assert.equal(statusText(app), expected, 'последняя запись видна в строке статуса');
  assert.equal(app.document.querySelectorAll('.app-toast').length, 0, 'всплывающих карточек нет');
  const shown = entries(app);
  assert.equal(shown.length, 1);
  assert.equal(entryText(shown[0]), expected);
  // Технические подробности спрятаны под раскрытием, а не вынесены в текст.
  assert.equal(shown[0].querySelector('summary').textContent, ru('errorDetails'));
  assert.match(shown[0].querySelector('pre').textContent, /mail\.example\.test:443/);
  assert.equal(shown[0].querySelector('.activity-entry-action').textContent, ru('errorActionRetry'));
});

test('щелчок по тексту открывает журнал, щелчок снаружи закрывает его', async () => {
  const app = await errorApp();
  app.sandbox.window.showToast('Ранее');
  app.sandbox.window.showToast('Сейчас');
  const panel = app.document.getElementById('activityPanel');
  app.document.querySelector('#statusbarText .statusbar-entry-text').click();
  assert.equal(panel.classList.contains('hidden'), false);
  assert.deepEqual(entries(app).map(entryText), ['Сейчас', 'Ранее']);
  app.document.getElementById('statusbar').click();
  assert.equal(panel.classList.contains('hidden'), true);
});

test('журнал загружает записи с диска, не переносит их в строку и сохраняет новые', async () => {
  const app = await errorApp({bridge: {
    readUiActivity: () => [{id:'earlier/1',time:Date.now()-3600000,level:'error',text:'Прежний сбой',count:1}],
  }});
  app.document.getElementById('statusbarText').click();
  await app.settle(3);
  assert.equal(statusText(app), '');
  assert.equal(entryText(entries(app)[0]), 'Прежний сбой');
  app.sandbox.window.showToast('Новое событие');
  await app.settle(3);
  assert.deepEqual(entries(app).map(entryText), ['Новое событие', 'Прежний сбой']);
  assert.equal(app.calls.find(call=>call.command==='recordUiActivity')?.args[0].text, 'Новое событие');
  app.document.querySelector('#activityPanel .activity-clear').click();
  await app.settle(3);
  assert.equal(entries(app).length, 0);
  assert.ok(app.calls.some(call=>call.command==='recordUiActivity'&&call.args[0]===null));
});

test('временная ошибка исчезает из журнала после восстановления всех затронутых ящиков', async () => {
  const app = await errorApp({accounts:[ACCOUNT,{id:2,email:'second@example.test',display_name:'Второй ящик'}]});
  const sync = app.sandbox.window.handleSyncState;
  const failure = {scope:'mail',status:'error',error_kind:'network_unavailable',retries_exhausted:true};
  sync({...failure,account_id:1});
  sync({...failure,account_id:2});
  assert.match(statusText(app), /Мой ящик.*Второй ящик/);
  sync({account_id:1,scope:'all',status:'ready',auxiliary_synced:true});
  assert.match(statusText(app), /Мой ящик.*Второй ящик/, 'успех календаря не скрывает ошибку почты');
  sync({account_id:1,scope:'all',status:'ready',mail_synced:true});
  assert.doesNotMatch(statusText(app), /Мой ящик/);
  assert.match(statusText(app), /Второй ящик/);
  assert.doesNotMatch(entryText(entries(app)[0]), /Мой ящик/);
  sync({account_id:2,scope:'mail',status:'ready'});
  assert.equal(statusText(app), '');
  assert.equal(entries(app).length, 0);
  await app.settle(3);
  assert.equal(app.calls.some(call=>call.command==='recordUiActivity'), false);
  sync({...failure,account_id:1});
  assert.match(statusText(app), /Мой ящик/);
  assert.equal(entries(app).length, 1);
});

test('сверка IMAP снимает только своё предупреждение и не показывает счётчик повторов', async () => {
  const app = await errorApp({accounts:[ACCOUNT,{id:2,email:'second@example.test',display_name:'Второй ящик'}]});
  const reconciliation=app.sandbox.window.handleImapReconciliation;
  const sync=app.sandbox.window.handleSyncState;
  const time=Date.now();
  reconciliation({account_id:1,pending:true,time});
  reconciliation({account_id:1,pending:true,time:time+1});
  reconciliation({account_id:2,pending:true,time});
  assert.equal(entries(app).length,2);
  assert.equal(app.document.querySelectorAll('#activityPanel .activity-count').length,0);
  reconciliation({account_id:1,pending:false,time});
  sync({account_id:2,scope:'mail',status:'ready',mail_finished_at:time+2});
  assert.equal(entries(app).length,2);
  sync({account_id:2,scope:'all',status:'ready',mail_synced:true,mail_finished_at:time+3,
    warnings:[{kind:'network_unavailable',sync_scope:'mail'}]});
  assert.equal(entries(app).length,2);
  reconciliation({account_id:1,pending:false,time:time+2});
  assert.match(entryText(entries(app)[0]),/Второй ящик/);
  sync({account_id:2,scope:'all',status:'ready',mail_synced:true,mail_finished_at:time+4});
  assert.equal(entries(app).length,0);
});

test('успешная сверка IMAP сохраняет итог остановленного пользователем переноса или удаления', async () => {
  const app = await errorApp();
  const reconciliation=app.sandbox.window.handleImapReconciliation;
  const time=Date.now();
  const pending={account_id:1,pending:true,time,user_action_stopped:true};
  reconciliation(pending);
  reconciliation(pending);
  reconciliation({account_id:1,pending:false,time:time+1});
  assert.equal(entries(app).length,1);
  assert.match(entryText(entries(app)[0]),/Перенос или удаление письма остановлено/);
  assert.equal(statusText(app),'');
  assert.equal(entries(app)[0].querySelector('.activity-count'),null);
  await app.settle(3);
  assert.deepEqual(app.calls.filter(call=>call.command==='recordUiActivity').map(call=>call.args[0].kind),
    ['imap_action_failed']);
});

test('журнал скрывает сохранённые старой версией сообщения об устранённых сбоях', async () => {
  const time=Date.now();
  const app=await errorApp({bridge:{readUiActivity:()=>[
    {id:'old/1',time,level:'info',kind:'notice',text:'Действие с письмом остановлено. Сервер изменил номера писем. Обновите папку и проверьте письмо перед повтором.',count:83},
    {id:'old/2',time,level:'error',kind:'network_unavailable',text:'Нет соединения с сетью.',actionStatus:'Синхронизация восстановлена.',count:1},
    {id:'old/3',time,level:'error',kind:'invalid_credentials',text:'Требуется вход.',count:1},
    {id:'old/4',time,level:'error',kind:'storage_error',details:'хранилище: pool timed out while waiting for an open connection'},
    {id:'old/5',time,level:'error',kind:'timeout',details:'Предыдущая проверка почтового ящика ещё выполняется'},
    {id:'old/6',time,level:'info',kind:'notice',text:'Итог отправки неизвестен для 1 писем.'},
  ]}});
  app.document.getElementById('statusbarText').click();
  await app.settle(3);
  assert.deepEqual(entries(app).map(entryText),['Требуется вход.']);
});

test('позднее событие об успехе не скрывает более свежий сбой', async () => {
  const app = await errorApp();
  const sync = app.sandbox.window.handleSyncState;
  sync({account_id:1,scope:'mail',status:'retrying',attempted_at:new Date(2000).toISOString(),
    error_kind:'network_unavailable',retries_exhausted:true});
  sync({account_id:1,scope:'all',status:'ready',mail_synced:true,mail_finished_at:1000});
  assert.match(statusText(app), /Нет соединения с сетью/);
  sync({account_id:1,scope:'all',status:'ready',mail_synced:true,mail_finished_at:3000});
  assert.equal(statusText(app), '');
});

test('после общего сбоя почта и календарь восстанавливаются отдельно', async () => {
  const app = await errorApp();
  const sync = app.sandbox.window.handleSyncState;
  sync({account_id:1,scope:'all',status:'error',error_kind:'network_unavailable',retries_exhausted:true,
    mail_finished_at:1000,auxiliary_finished_at:2000,
    warnings:[{kind:'server_unavailable',sync_scope:'auxiliary'}]});
  assert.match(statusText(app), /Нет соединения с сетью/);
  sync({account_id:1,scope:'all',status:'ready',mail_synced:true,mail_finished_at:3000});
  assert.match(statusText(app), /сервер/i);
  sync({account_id:1,scope:'auxiliary',status:'ready',auxiliary_finished_at:1500});
  assert.match(statusText(app), /сервер/i);
  sync({account_id:1,scope:'auxiliary',status:'ready',auxiliary_finished_at:4000});
  assert.equal(statusText(app), '');
});

test('предупреждение о неподтверждённой отправке обновляется по всей очереди', async () => {
  let count=2;
  let copies=0;
  const app = await errorApp({bridge:{uncertainSendCounts:()=>({send:count,sent_copy:copies})}});
  await app.sandbox.window.reloadQueueSections();
  assert.match(statusText(app), /2.*Отправленные/);
  count=3;
  await app.sandbox.window.reloadQueueSections();
  assert.equal(entries(app).length,1);
  assert.match(statusText(app), /3.*Отправленные/);
  app.applyLimits({limit_activity_log_entries:1});
  app.sandbox.window.showToast('Письмо перемещено в корзину');
  assert.equal(entries(app).length,1);
  assert.match(statusText(app), /3.*Отправленные/);
  app.document.querySelector('#statusbarText .statusbar-entry-action').click();
  await app.settle(3);
  assert.ok(app.document.getElementById('set-outbox').classList.contains('active'));
  assert.ok(app.document.getElementById('settingsView').classList.contains('active'));
  assert.ok(entries(app)[0].querySelector('.activity-entry-action'));
  count=1;
  await app.sandbox.window.reloadQueueSections();
  assert.equal(entries(app).length,1);
  assert.match(statusText(app), /1.*Отправленные/);
  assert.equal(entries(app)[0].querySelector('.activity-count'),null);
  count=0;
  copies=1;
  await app.sandbox.window.reloadQueueSections();
  assert.equal(entries(app).length,1);
  assert.match(statusText(app),/Сохранение копии не подтверждено/);
  copies=0;
  await app.sandbox.window.reloadQueueSections();
  assert.equal(entries(app).length,0);
  assert.equal(app.calls.some(call=>call.command==='recordUiActivity'&&call.args[0]?.kind==='send_uncertain'),false);
});

test('после истечения окна отмены переноса предупреждение об исходящих возвращается', async () => {
  const app=await errorApp({bridge:{uncertainSendCounts:()=>({send:1,sent_copy:0})},
    limits:{limit_activity_log_entries:1}});
  app.run('Date.now=()=>performance.now()');
  await app.sandbox.window.refreshUncertainSendActivity();
  app.sandbox.window.showToast('Письмо перемещено','Отменить',()=>{},app.clock.now()+1000);
  assert.equal(statusText(app),'Письмо перемещено');
  await app.advanceTimers(1050);
  assert.match(statusText(app),/Итог отправки неизвестен/);
});

test('одно предупреждение о занятых соединениях удаляется после проверки обоих пулов', async () => {
  let ready=false;
  const app=await errorApp({bridge:{activityStorageReady:()=>ready}});
  const show=app.sandbox.window.showApiError;
  show({kind:'storage_busy',account_id:1});
  show({kind:'storage_busy',account_id:2});
  const sync=app.sandbox.window.handleSyncState;
  sync({account_id:1,scope:'mail',status:'ready',warnings:[{kind:'storage_busy'}]});
  sync({account_id:1,scope:'auxiliary',status:'ready',warnings:[{kind:'storage_busy'}]});
  app.sandbox.window.reportManualRefreshActivity('1:7',[{kind:'storage_busy',account_id:1}]);
  assert.equal(entries(app).length,1);
  assert.equal(entries(app)[0].querySelector('.activity-count'),null);
  await app.advanceTimers(5000);
  assert.equal(entries(app).length,1);
  show({kind:'storage_error',message:'Другая ошибка базы'});
  ready=true;
  await app.advanceTimers(5000);
  assert.deepEqual(entries(app).map(entry=>entry.querySelector('pre').textContent),
    ['Причина транспорта: Другая ошибка базы']);
});

test('ручная проверка очищает предупреждение только для повторно проверенной папки', async () => {
  const app=await errorApp();
  const report=app.sandbox.window.reportManualRefreshActivity;
  const failure={kind:'mail_queue_busy',account_id:1};
  report('1:7',[failure]);
  report('1:7',[failure]);
  report('1:8',[failure]);
  assert.equal(entries(app).length,2);
  assert.match(statusText(app),/проверка почтового ящика ещё выполняется/i);
  const sync=app.sandbox.window.handleSyncState;
  sync({account_id:1,scope:'mail',status:'ready',mail_finished_at:-1});
  assert.equal(entries(app).length,2);
  report('1:7',[]);
  assert.equal(entries(app).length,1);
  report('1:8',[]);
  assert.equal(entries(app).length,0);
  sync({account_id:1,scope:'mail',status:'ready',mail_finished_at:200});
  report('1:7',[failure],undefined,100,failure.kind);
  assert.equal(entries(app).length,0);
  report('1:7',[{kind:'certificate_error',account_id:1}],undefined,250);
  report('1:7',[failure],undefined,300,failure.kind);
  assert.equal(entries(app).length,2);
  sync({account_id:1,scope:'mail',status:'ready',mail_finished_at:400});
  assert.equal(entries(app).length,1);
  assert.match(statusText(app),/сертификат/);
  report('1:7',[],undefined,500);
  assert.equal(entries(app).length,0);
  report('1:7',[{kind:'certificate_error',account_id:1}],undefined,550);
  report('1:7',[{kind:'storage_busy',account_id:1}],undefined,600);
  assert.equal(entries(app).length,1);
  assert.match(statusText(app),/хранилище занято/);
});

test('частичный успех удаляет прежнюю причину и сохраняет действующее предупреждение', async () => {
  const app=await errorApp();
  const sync=app.sandbox.window.handleSyncState;
  sync({account_id:1,scope:'mail',status:'error',error_kind:'needs_reauth',mail_finished_at:100});
  assert.match(statusText(app),/снова войти/);
  const ready={account_id:1,scope:'mail',status:'ready',mail_finished_at:200,
    warnings:[{kind:'certificate_error'}]};
  sync(ready);
  assert.equal(entries(app).length,1);
  assert.match(statusText(app),/сертификат/);
  sync({...ready,mail_finished_at:300});
  assert.equal(entries(app).length,1);
  assert.equal(entries(app)[0].querySelector('.activity-count'),null);
  sync({...ready,mail_finished_at:400,warnings:[]});
  assert.equal(entries(app).length,0);
});

test('полная проверка очищает предупреждение ручного обновления папки', async () => {
  const app=await errorApp();
  app.sandbox.window.reportManualRefreshActivity('1:7',[{kind:'timeout',account_id:1}],undefined,10);
  const sync=app.sandbox.window.handleSyncState;
  sync({account_id:1,scope:'mail',status:'ready',mail_finished_at:20});
  assert.equal(entries(app).length,1);
  sync({account_id:1,scope:'mail',status:'ready',mail_finished_at:30,all_mail_folders:true});
  assert.equal(entries(app).length,0);
});

test('S-008: повтор той же ошибки показывает счётчик, а не вторую запись', async () => {
  const app = await errorApp();
  const failure = {kind: 'timeout', account_id: 1, message: 'raw'};
  app.sandbox.window.showApiError(failure);
  app.sandbox.window.showApiError(failure);
  assert.equal(entries(app).length, 1);
  assert.equal(app.document.querySelector('#statusbarText .activity-count').textContent, 'x2');
});

test('S-020: кнопка записи запускает действие и сообщает о ходе и исходе', async () => {
  const app = await errorApp();
  let started = 0;
  let finish = null;
  app.sandbox.window.showApiError({kind: 'timeout', account_id: 1, message: 'raw'}, {
    action: () => new Promise(resolve => {
      started += 1;
      finish = resolve;
    }),
  });
  entries(app)[0].querySelector('.activity-entry-action').onclick();
  await app.settle(3);
  assert.equal(started, 1, 'нажатие запускает действие');
  assert.equal(entries(app)[0].querySelector('.activity-entry-status').textContent, ru('errorActionPending'));
  assert.equal(entries(app)[0].querySelector('.activity-entry-action').disabled, true, 'повторное нажатие во время работы невозможно');
  finish();
  await app.settle(3);
  assert.equal(entries(app)[0].querySelector('.activity-entry-status').textContent, ru('errorActionSucceeded'));
  assert.equal(entries(app)[0].querySelector('.activity-entry-action'), null, 'выполненное действие снято');
});

test('S-020: отказ действия оставляет ту же запись с новой причиной', async () => {
  const app = await errorApp();
  app.sandbox.window.showApiError({kind: 'timeout', account_id: 1, message: 'raw'}, {
    action: () => Promise.reject({kind: 'invalid_credentials', account_id: 1}),
  });
  entries(app)[0].querySelector('.activity-entry-action').onclick();
  await app.settle(5);
  assert.equal(entries(app).length, 1, 'вторая запись не появляется');
  assert.equal(entryText(entries(app)[0]), `Мой ящик (me@example.test): ${ru('errorInvalidCredentials')}`);
});

test('журнал держит число записей из предела, старые уходят', async () => {
  const app = await errorApp({limits: {limit_activity_log_entries: 3, limit_activity_log_visible: 2}});
  for (let index = 1; index <= 5; index += 1) app.sandbox.window.showToast(`событие ${index}`);
  assert.deepEqual(entries(app).map(entryText), ['событие 5', 'событие 4', 'событие 3']);
  assert.equal(statusText(app), 'событие 5');
  // Сообщение без действия не исчезает по времени - это история.
  await app.advanceTimers(60000);
  assert.equal(entries(app).length, 3);
});
