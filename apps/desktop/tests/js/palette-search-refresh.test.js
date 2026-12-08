'use strict';

const {test} = require('node:test');
const assert = require('node:assert/strict');
const {startApp} = require('./ui-window.js');

const message = (id, subject) => ({id, subject, from: {email: 'sender@example.test'}});
const titles = app => app.queryAll('.cmdrow .ctitle').map(node => node.textContent);

test('Обновление открытого поиска сохраняет выбранное письмо и историю', async () => {
  const first = message(1, 'Первое письмо');
  const second = message(2, 'Второе письмо');
  let hits = [first];
  const app = startApp({bridge: {search: () => hits}});
  app.byId('searchBox').onclick();
  const input = app.byId('cmdInput');
  input.value = 'необычныйзапрос';
  await input.oninput();
  assert.deepEqual(titles(app), ['Первое письмо']);

  hits = [second, first];
  const updating = app.context.window.refreshActiveSearch();
  assert.deepEqual(titles(app), ['Первое письмо']);
  await updating;
  assert.deepEqual(titles(app), ['Второе письмо', 'Первое письмо']);
  assert.equal(app.query('.cmdrow.sel .ctitle').textContent, 'Первое письмо');
  const historyWrites = app.callsOf('setSetting').filter(call => call.args[0] === 'search_history');
  assert.equal(historyWrites.length, 1);

  app.evaluate('closeCmd()');
  const calls = app.callsOf('search').length;
  await app.context.window.refreshActiveSearch();
  assert.equal(app.callsOf('search').length, calls);
});

test('Готовность индекса во время поиска вызывает один повтор активного запроса', async () => {
  let release;
  let hits = new Promise(resolve => { release = resolve; });
  const app = startApp({bridge: {search: () => hits}});
  app.byId('searchBox').onclick();
  const input = app.byId('cmdInput');
  input.value = 'необычныйзапрос';
  const initial = input.oninput();
  const calls = app.callsOf('search').length;
  await app.context.window.refreshActiveSearch();
  await app.context.window.refreshActiveSearch();
  assert.equal(app.callsOf('search').length, calls);

  hits = [message(2, 'Полный результат')];
  release([message(1, 'Частичный результат')]);
  await initial;
  await app.clock.drain();
  assert.equal(app.callsOf('search').length, calls * 2);
  assert.deepEqual(titles(app), ['Полный результат']);
});
