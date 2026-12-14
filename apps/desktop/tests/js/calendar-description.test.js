'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const {createUiWindow} = require('./ui-window.js');

test('местная дата для счётчика не меняет время события в сетке календаря', () => {
  const ui = createUiWindow();
  assert.equal(ui.evaluate(`parseDavDate('2026-12-14').toISOString()`), '2026-12-14T00:00:00.000Z');
  assert.equal(ui.evaluate(`parseDavDate('2026-12-14',true).getHours()`), 0);
});

test('счётчик календаря включает весь сегодняшний день и будущие события', () => {
  const ui = createUiWindow();
  const count = ui.document.querySelector('[data-nav="calendar"] .count');
  ui.evaluate(`renderCalendarNavCount([
    {dtstart:'2026-12-13T23:59:59'},
    {dtstart:'2026-12-13',dtend:'2026-12-14'},
    {dtstart:'2026-12-13',dtend:'2026-12-15'},
    {dtstart:'2026-12-13T23:00:00',dtend:'2026-12-14T01:00:00'},
    {dtstart:'2026-12-14T00:00:00'},
    {dtstart:'2026-12-14'},
    {dtstart:'20261215'},
    {dtstart:'2026-12-16T12:00:00'},
    {dtstart:'2026-12-16T12:00:00',status:'cancelled'},
    {dtstart:'неизвестно'},
  ],new Date(2026,11,14,18))`);
  assert.equal(count.textContent, '6');

  ui.evaluate(`renderCalendarNavCount([{dtstart:'2026-12-13'}],new Date(2026,11,14))`);
  assert.equal(count.textContent, '');
});

test('в счётчик входит одна запись на серию с будущими встречами', () => {
  const ui = createUiWindow();
  const result = ui.evaluate(`upcomingCalendarCount([
    {id:1,calendar_id:7,uid:'weekly',dtstart:'2026-12-07',rrule:'FREQ=WEEKLY'},
    {id:2,calendar_id:7,uid:'weekly',dtstart:'2026-12-15',recurrence_id:'2026-12-14'},
    {id:3,calendar_id:7,uid:'ended',dtstart:'2026-12-07',rrule:'FREQ=DAILY;COUNT=3'},
    {id:4,calendar_id:7,uid:'cancelled',dtstart:'2026-12-13',rrule:'FREQ=DAILY',status:'cancelled'},
  ],new Date(2026,11,14))`);
  assert.equal(result, 1);
});

test('перенос и отмена учитываются в своей серии без UID', () => {
  const ui = createUiWindow();
  const result = ui.evaluate(`(() => {
    const today=new Date(2026,11,14);
    const master={id:1,calendar_id:7,dtstart:'2026-12-07',rrule:'FREQ=WEEKLY;COUNT=2'};
    const another={id:3,calendar_id:7,dtstart:'2026-12-08',rrule:'FREQ=WEEKLY;COUNT=2'};
    const moved={id:2,calendar_id:7,dtstart:'2026-12-16',recurrence_id:'2026-12-14'};
    const sameDay={...master,id:4,uid:'second-series'};
    return JSON.stringify([
      upcomingCalendarCount([master,another,moved],today),
      upcomingCalendarCount([master,another,{...moved,status:'cancelled'}],today),
      upcomingCalendarCount([master,another,{...moved,calendar_id:8}],today),
      upcomingCalendarCount([{...master,uid:'first-series'},another,moved],today),
      upcomingCalendarCount([{...master,uid:'first-series'},another,{...moved,status:'cancelled'}],today),
      upcomingCalendarCount([master,sameDay,moved],today),
      upcomingCalendarCount([master,sameDay,{...moved,status:'cancelled'}],today),
    ]);
  })()`);
  assert.deepEqual(JSON.parse(result), [2,1,3,2,1,2,1]);
});

test('ранний перенос не занимает место исходной серии при поиске исключений', () => {
  const ui = createUiWindow();
  const result = ui.evaluate(`(() => {
    const today=new Date(2026,11,21);
    const early={id:10,calendar_id:7,uid:'weekly',dtstart:'2026-12-01',recurrence_id:'2026-12-14'};
    const master={id:1,calendar_id:7,uid:'weekly',dtstart:'2026-12-07',rrule:'FREQ=WEEKLY;COUNT=3'};
    const moved={id:2,calendar_id:7,dtstart:'2026-12-25',recurrence_id:'2026-12-21'};
    return JSON.stringify([
      upcomingCalendarCount([early,master,moved],today),
      upcomingCalendarCount([early,master,{...moved,status:'cancelled'}],today),
    ]);
  })()`);
  assert.deepEqual(JSON.parse(result), [1,0]);
});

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
