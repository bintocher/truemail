'use strict';
const test=require('node:test');
const assert=require('node:assert/strict');
const {createUiWindow}=require('./ui-window.js');

test('заголовок письма появляется при открытии и скрывается при смене списка', async()=>{
  const letter={id:1,subject:'Открытое письмо',flags:{seen:true}};
  const another={id:2,subject:'Письмо из другой папки',flags:{seen:true}};
  const ui=createUiWindow({answers:{
    getLocalMessage:()=>({meta:letter,body_text:'Текст',body_fetched:true,attachments:[]}),
  }});
  await ui.clock.drain();
  const header=ui.byId('threadHeader');

  ui.evaluate(`renderMessageList([${JSON.stringify(letter)}],'Входящие')`);
  assert.equal(header.classList.contains('hidden'),true);

  await ui.evaluate(`showMessage(${JSON.stringify(letter)})`);
  assert.equal(header.classList.contains('hidden'),false);
  assert.equal(ui.byId('tSubject').textContent,letter.subject);

  ui.evaluate(`renderMessageList([${JSON.stringify(another)}],'Архив')`);
  assert.equal(header.classList.contains('hidden'),true);
  assert.equal(ui.byId('tSubject').textContent,'');
  assert.match(ui.byId('tbody').textContent,/Выберите письмо/);
});

test('выделение без открытия письма показывает действия без темы', async()=>{
  let reloaded=false;
  const ui=createUiWindow({
    answers:{markFlagged:()=>1},
    globals:{reloadCoreData:async()=>{reloaded=true;}},
  });
  await ui.clock.drain();
  ui.evaluate(`messages=[{id:1,subject:'Первое',flags:{seen:true}}];renderMessageList(messages,'Входящие')`);
  const header=ui.byId('threadHeader');
  const row=ui.query('.msg[data-message-id="1"]');

  row.dispatch('click',{ctrlKey:true});
  assert.equal(header.classList.contains('hidden'),false);
  assert.equal(header.classList.contains('selection-only'),true);
  assert.equal(ui.byId('tSubject').parentElement.classList.contains('hidden'),true);
  assert.equal(ui.byId('threadSendDraft').classList.contains('hidden'),true);
  header.querySelector('[data-act="flag-message"]').dispatch('click');
  await ui.clock.drain();
  assert.deepEqual(Array.from(ui.callsOf('markFlagged')[0].args[0]),[1]);
  assert.equal(reloaded,true);
  assert.equal(ui.evaluate('messages[0].flags.flagged'),true);

  ui.evaluate('clearMessageSelection()');
  assert.equal(header.classList.contains('hidden'),true);
});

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
