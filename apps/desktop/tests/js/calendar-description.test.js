'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const {createUiWindow} = require('./ui-window.js');

test('редактор Exchange отправляет описание только по явной правке', async () => {
  const ui = createUiWindow();
  await ui.context.localizationReady;
  const description = 'Описание встречи\n\nВойти (https://example.test/meeting)';
  ui.context.testEvent = {
    id: 21, calendar_id: 7, summary: 'Встреча', description,
    dtstart: '20261207T120000Z', dtend: '20261207T130000Z',
  };
  ui.evaluate(`
    coreAccounts=[{id:1,email:'user@example.test',provider:'exchange'}];
    coreCalendarData={calendars:[{id:7,account_id:1,name:'Exchange'}],events:[testEvent]};
    openEventEditor(testEvent);
  `);
  assert.equal(ui.byId('eventDescription').value, description);
  ui.byId('eventSummary').value = 'Новое название';
  assert.equal(ui.evaluate('eventInputFromForm(testEvent).update_description'), false);

  ui.byId('eventDescription').value = 'Новое описание';
  assert.equal(ui.evaluate('eventInputFromForm(testEvent).update_description'), true);

  ui.byId('eventDescription').value = '';
  const cleared = ui.evaluate('eventInputFromForm(testEvent)');
  assert.equal(cleared.update_description, true);
  assert.equal(cleared.description, null);
});

test('исключения одинаковых серий остаются в своих календарях', () => {
  const ui = createUiWindow();
  const master = {uid: 'shared-series', dtstart: '20261207T120000Z', rrule: 'FREQ=DAILY;COUNT=2'};
  const exception = {uid: 'shared-series', recurrence_id: '20261208T120000Z', dtstart: '20261208T130000Z'};
  ui.context.testEvents = [
    {...master, id: 1, calendar_id: 7}, {...exception, id: 11, calendar_id: 7},
    {...master, id: 2, calendar_id: 8}, {...exception, id: 12, calendar_id: 8},
  ];
  const events = JSON.parse(ui.evaluate(`JSON.stringify(expandCalendarEvents(testEvents,
    new Date('2026-12-08T00:00:00Z'), new Date('2026-12-09T00:00:00Z')))`));
  assert.deepEqual(events.map(event => [event.calendar_id, event.id]), [[7, 11], [8, 12]]);
});
