'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const {createUiWindow, readUiFile} = require('./ui-window.js');

test('уведомление ждёт результат, показывает отказ и закрывается после успеха', async () => {
  const listeners = new Map();
  const actions = [];
  let markSeen;
  const ui = createUiWindow({
    html: readUiFile('notify.html'),
    modules: ['./modules/flag-due-dates.js', './notify.js'],
    globals: {__TAURI__: {
      core: {invoke: async (command, args) => {
        if (command === 'notify_action') {
          actions.push(args.action);
          return new Promise((resolve, reject) => { markSeen = {resolve, reject}; });
        }
      }},
      event: {
        listen: async (name, handler) => { listeners.set(name, handler); },
      },
    }},
  });
  ui.byId('stack').getBoundingClientRect = () => ({height: 80});
  listeners.get('notify-push')({payload: {message_id: 12, subject: 'Письмо'}});
  const read = ui.queryAll('.actions button').find(button => button.textContent === 'Прочитано');

  const attempt = read.onclick();
  await ui.clock.advance(13000);
  assert.equal(read.disabled, true);
  assert.equal(ui.queryAll('.card').length, 1);
  markSeen.reject({message: 'Запись временно недоступна'});
  await attempt;
  assert.equal(read.disabled, false);
  assert.equal(ui.query('.rsvp-error').textContent, 'Запись временно недоступна');
  assert.equal(actions.length, 1);

  const retry = read.onclick();
  markSeen.resolve();
  await retry;
  await ui.clock.advance(190);
  assert.equal(ui.queryAll('.card').length, 0);
  assert.equal(actions.length, 2);
  assert.equal(actions[1].kind, 'mark_seen');
  assert.equal(actions[1].messageId, 12);
});
