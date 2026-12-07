'use strict';
const test=require('node:test');
const assert=require('node:assert/strict');
const {createUiWindow}=require('./ui-window.js');

test('превью видно сразу, поздняя докачка не заменяет выбранное письмо', async()=>{
  const first={id:1,subject:'Первое',from:{email:'source@example.test'},preview:'Доступный фрагмент',flags:{seen:true}};
  const second={id:2,subject:'Второе',preview:'Следующее письмо',flags:{seen:true}};
  const local=(meta,text,fetched)=>({meta,body_text:text,body_fetched:fetched,attachments:[]});
  let downloaded;
  const ui=createUiWindow({answers:{
    getLocalMessage:id=>id===1?local(first,'Сохранённый текст',false):local(second,'Полный текст второго',true),
    getMessage:()=>new Promise(resolve=>{downloaded=resolve;}),
  }});
  await ui.clock.drain();
  const firstOpen=ui.evaluate(`showMessage(${JSON.stringify(first)})`);
  assert.match(ui.byId('tbody').textContent,/Доступный фрагмент/);
  await ui.clock.drain();
  assert.match(ui.byId('tbody').textContent,/Сохранённый текст/);
  assert.match(ui.byId('tbody').textContent,/скачивается/);
  await ui.evaluate(`showMessage(${JSON.stringify(second)})`);
  downloaded(local(first,'Позднее тело первого',true));
  await firstOpen;
  assert.match(ui.byId('tbody').textContent,/Полный текст второго/);
  assert.doesNotMatch(ui.byId('tbody').textContent,/Позднее тело первого/);
});

test('запоздалое открытие из уведомления сохраняет письмо, которое пользователь выбрал после него',async()=>{
  const first={id:1,subject:'Из уведомления',flags:{seen:true}};
  const second={id:2,subject:'Выбрано вручную',flags:{seen:true}};
  const local=(meta)=>({meta,body_text:meta.subject,body_fetched:true,attachments:[]});
  let release;
  const ui=createUiWindow({answers:{
    getLocalMessage:id=>id===1?new Promise(resolve=>{release=resolve;}):local(second),
  }});
  await ui.clock.drain();
  const notification=ui.context.openMessageById(1);
  await ui.evaluate(`showMessage(${JSON.stringify(second)})`);
  release(local(first));
  await notification;
  assert.equal(ui.byId('tSubject').textContent,second.subject);
});
