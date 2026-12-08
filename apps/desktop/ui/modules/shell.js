// truemail UI module: shell.js
const S=(p,w=18)=>`<svg width="${w}" height="${w}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">${p}</svg>`;
const ic={
  inbox:S('<path d="M22 12h-6l-2 3h-4l-2-3H2"/><path d="M5.45 5.11 2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z"/>'),
  star:S('<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>'),
  sync:S('<path d="M21 12a9 9 0 0 1-9 9 9 9 0 0 1-7.35-3.8"/><path d="M3 12a9 9 0 0 1 9-9 9 9 0 0 1 7.35 3.8"/><polyline points="21 4 19.35 7.8 15.5 6.5"/><polyline points="3 20 4.65 16.2 8.5 17.5"/>'),
  send:S('<path d="m22 2-7 20-4-9-9-4Z"/><path d="M22 2 11 13"/>'),
  draft:S('<path d="M12 20h9"/><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4Z"/>'),
  archive:S('<rect x="2" y="4" width="20" height="5" rx="1"/><path d="M4 9v9a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9"/><path d="M10 13h4"/>'),
  trash:S('<path d="M3 6h18"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/>'),
  spam:S('<path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><path d="M12 9v4M12 17h.01"/>'),
  cal:S('<rect x="3" y="4" width="18" height="18" rx="2"/><path d="M16 2v4M8 2v4M3 10h18"/>'),
  people:S('<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path d="M22 21v-2a4 4 0 0 0-3-3.87"/>'),
  sun:S('<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/>'),
  compose:S('<path d="M12 20h9"/><path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4Z"/>',16),
  filter:S('<polygon points="22 3 2 3 10 12.46 10 19 14 21 14 12.46 22 3"/>'),
  // Сброс активного фильтра: та же воронка в полный размер, поверх неё красный
  // крестик - он намеренно наезжает на её край, чтобы читался как "снять".
  // Обводка вокруг крестика цветом фона отделяет его от линий воронки.
  filterOff:S('<polygon points="22 3 2 3 10 12.46 10 19 14 21 14 12.46 22 3"/><path d="M13 15l6 6M19 15l-6 6" stroke="var(--bg)" stroke-width="4.5"/><path d="M13 15l6 6M19 15l-6 6" stroke="var(--danger,#e5342a)" stroke-width="2.2"/>'),
  sort:S('<path d="M11 5h10M11 9h7M11 13h4M3 17l3 3 3-3M6 18V4"/>'),
  search:S('<circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>'),
  reply:S('<polyline points="9 17 4 12 9 7"/><path d="M20 18v-2a4 4 0 0 0-4-4H4"/>',16),
  replyall:S('<polyline points="7 17 2 12 7 7"/><polyline points="12 17 7 12 12 7"/><path d="M22 18v-2a4 4 0 0 0-4-4H7"/>',16),
  forward:S('<polyline points="15 17 20 12 15 7"/><path d="M4 18v-2a4 4 0 0 1 4-4h12"/>',16),
  snooze:S('<circle cx="12" cy="13" r="8"/><path d="M12 9v4l2 2M5 3 2 6M22 6l-3-3"/>'),
  // Часы у раздела автоответа: он включается на срок, и срок - его суть.
  clock:S('<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>'),
  // Дискета у кнопок, которые складывают файл на диск: набор диагностики и
  // копию ключей.
  save:S('<path d="M19 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h11l5 5v11a2 2 0 0 1-2 2z"/><path d="M17 21v-8H7v8M7 3v5h8"/>'),
  chevL:S('<path d="m15 18-6-6 6-6"/>'), chevR:S('<path d="m9 18 6-6-6-6"/>'),
  paperclip:S('<path d="m21.44 11.05-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48"/>'),
  sliders:S('<path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6"/>'),
  shield:S('<path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/><path d="m9 12 2 2 4-4"/>'),
  settings:S('<circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/>'),
  palette:S('<circle cx="13.5" cy="6.5" r=".8" fill="currentColor"/><circle cx="17.5" cy="10.5" r=".8" fill="currentColor"/><circle cx="8.5" cy="7.5" r=".8" fill="currentColor"/><circle cx="6.5" cy="12.5" r=".8" fill="currentColor"/><path d="M12 2C6.5 2 2 6.5 2 12s4.5 10 10 10c.9 0 1.7-.7 1.7-1.6 0-.4-.2-.8-.5-1.1-.3-.3-.5-.7-.5-1.1 0-.9.8-1.6 1.7-1.6H16c3.3 0 6-2.7 6-6 0-4.4-4.5-8-10-8z"/>'),
  user:S('<circle cx="12" cy="8" r="4"/><path d="M4 21v-1a6 6 0 0 1 6-6h4a6 6 0 0 1 6 6v1"/>'),
  globe:S('<circle cx="12" cy="12" r="10"/><path d="M2 12h20M12 2a15 15 0 0 1 0 20M12 2a15 15 0 0 0 0 20"/>'),
  plus:S('<path d="M12 5v14M5 12h14"/>',15), folder:S('<path d="M4 20a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h5l2 3h7a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2z"/>'),
  keyboard:S('<rect x="2" y="6" width="20" height="12" rx="2"/><path d="M6 10h.01M10 10h.01M14 10h.01M18 10h.01M6 14h12"/>'),
  back:S('<path d="M19 12H5M12 19l-7-7 7-7"/>'), check:S('<path d="M20 6 9 17l-5-5"/>'),
  close:S('<path d="M18 6 6 18M6 6l12 12"/>'),
  copy:S('<rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>'),
  lock:S('<rect x="3" y="11" width="18" height="11" rx="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/>'),
  key:S('<circle cx="7.5" cy="15.5" r="5.5"/><path d="m21 2-9.6 9.6M15.5 7.5l3 3L22 7l-3-3"/>'),
  server:S('<rect x="2" y="2" width="20" height="8" rx="2"/><rect x="2" y="14" width="20" height="8" rx="2"/><path d="M6 6h.01M6 18h.01"/>'),
  edit:S('<path d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.5 2.5a2.12 2.12 0 0 1 3 3L12 15l-4 1 1-4z"/>'),
  flag:S('<path d="M4 15s1-1 4-1 5 2 8 2 4-1 4-1V3s-1 1-4 1-5-2-8-2-4 1-4 1z"/><path d="M4 22v-7"/>'),
  bold:S('<path d="M6 4h8a4 4 0 0 1 0 8H6zM6 12h9a4 4 0 0 1 0 8H6z"/>',16),
  italic:S('<path d="M19 4h-9M14 20H5M15 4 9 20"/>',16), underline:S('<path d="M6 4v6a6 6 0 0 0 12 0V4M4 21h16"/>',16),
  list:S('<path d="M8 6h13M8 12h13M8 18h13M3 6h.01M3 12h.01M3 18h.01"/>',16),
  link:S('<path d="M10 13a5 5 0 0 0 7 0l3-3a5 5 0 0 0-7-7l-1.5 1.5"/><path d="M14 11a5 5 0 0 0-7 0l-3 3a5 5 0 0 0 7 7l1.5-1.5"/>',16),
  at:S('<circle cx="12" cy="12" r="4"/><path d="M16 8v5a3 3 0 0 0 6 0v-1a10 10 0 1 0-4 8"/>',16),
  upload:S('<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4M17 8l-5-5-5 5M12 3v12"/>',16),
  download:S('<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4M7 10l5 5 5-5M12 15V3"/>',16),
  image:S('<rect x="3" y="3" width="18" height="18" rx="2"/><circle cx="9" cy="9" r="2"/><path d="m21 15-4.35-4.35a2 2 0 0 0-2.83 0L4 20"/>',16),
  storage:S('<ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M3 5v14a9 3 0 0 0 18 0V5"/><path d="M3 12a9 3 0 0 0 18 0"/>'),
  dots:S('<circle cx="12" cy="5" r="1.6" fill="currentColor" stroke="none"/><circle cx="12" cy="12" r="1.6" fill="currentColor" stroke="none"/><circle cx="12" cy="19" r="1.6" fill="currentColor" stroke="none"/>'),
  unsub:S('<circle cx="12" cy="12" r="9"/><path d="M5.6 5.6l12.8 12.8"/>'),
  up:S('<path d="m18 15-6-6-6 6"/>'), down:S('<path d="m6 9 6 6 6-6"/>'),
  grip:S('<circle cx="9" cy="6" r="1" fill="currentColor" stroke="none"/><circle cx="9" cy="12" r="1" fill="currentColor" stroke="none"/><circle cx="9" cy="18" r="1" fill="currentColor" stroke="none"/><circle cx="15" cy="6" r="1" fill="currentColor" stroke="none"/><circle cx="15" cy="12" r="1" fill="currentColor" stroke="none"/><circle cx="15" cy="18" r="1" fill="currentColor" stroke="none"/>'),
  print:S('<path d="M6 9V2h12v7M6 18H4a2 2 0 0 1-2-2v-5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2h-2"/><rect x="6" y="14" width="12" height="8"/>'),
  translate:S('<path d="m5 8 6 6M4 14l6-6 2-3M2 5h12M7 2h1M22 22l-5-10-5 10M14 18h6"/>'),
  pin:S('<path d="M12 17v5M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/>'),
  openext:S('<path d="M15 3h6v6M10 14 21 3M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>'),
};
document.querySelectorAll('[data-i]').forEach(e=>{const s=ic[e.dataset.i]; if(s)e.innerHTML=s;});

/* ---------- status bar ---------- */
/* Нижняя строка состояния показывает ход загрузки, а без неё - последнюю
   запись журнала событий (composer.js, specs/status-activity-log.md). */

/* ---------- routing between top views ---------- */
let readingNavigationVersion=0;
function showView(id){ readingNavigationVersion++;document.querySelectorAll('.view').forEach(v=>v.classList.toggle('active',v.id===id));
  if(id==='settingsView')window.refreshStorageStatus?.();
  if(id==='composeView'){const m=document.getElementById('compEdit');if(m){m.focus();}} }
document.getElementById('toSettings').onclick=()=>{showView('settingsView');};
document.getElementById('backToMail').onclick=()=>showView('mailView');
document.getElementById('composeBtn').onclick=async()=>{
  if(showEditorAwaitingDeliveryReview())return;
  if(composerHasContent()&&!letterHandedOver(composerGeneration)){
    showView('composeView');
    showToast(L('В редакторе уже есть письмо. Чтобы начать новое, отправьте или удалите текущее.','A letter is already open. Send or delete it before starting another.'));
    return;
  }
  resetComposer();document.getElementById('compTitle').textContent=L('Новое письмо','New message');showView('composeView');await applyComposerSignature('new');
};
document.getElementById('compClose').onclick=()=>showView('mailView');

/* settings section switching */
function setSection(id){ document.querySelectorAll('.setnav .sec').forEach(s=>s.classList.toggle('active',s.dataset.set===id));
  document.querySelectorAll('.setpage').forEach(p=>p.classList.toggle('active',p.id==='set-'+id));
  if(id==='storage')window.refreshStorageStatus?.(); }
document.querySelectorAll('[data-set]').forEach(el=>el.addEventListener('click',()=>{setSection(el.dataset.set);showView('settingsView');}));
document.querySelectorAll('[data-openacct]').forEach(el=>el.onclick=()=>setSection('accounts'));

/* ---------- account colors + messages ---------- */
const avc=['#e5342a','#0058ff','#5b63d3','#2f9e5f','#c2456b','#b5761c','#0f9b8e','#7a4fd0'];
let messages=[];
// Письма, ушедшие из папки по действию пользователя. Пока перемещение или
// удаление ждёт очереди, выборка их уже не отдаёт, а локальная копия осталась бы
// висеть в прежней папке - поэтому убираем их из списка сразу и держим id, пока
// перезагрузка не подтвердит новое место письма.
function forgetMessages(ids){
  const gone=new Set(ids.map(Number).filter(Number.isFinite));
  if(!gone.size)return;
  messages=messages.filter(message=>!gone.has(message.id));
  for(const [key,rows] of coreSmartRows)coreSmartRows.set(key,rows.filter(message=>!gone.has(message.id)));
  if(window.pinnedViewMessages)window.pinnedViewMessages=window.pinnedViewMessages.filter(message=>!gone.has(message.id));
  gone.forEach(id=>selectedMessageIds.delete(id));
}
window.forgetMessages=forgetMessages;
// Потолок писем в памяти WebView. Без него список рос монотонно: догрузка
// добавляла письма, а убирать их было некому, и за сутки работы массив
// разрастался до десятков тысяч записей вместе со всеми копиями, которые
// делают перерисовка и слияние при перезагрузке данных.
// Само число - настройка ядра: на слабой машине потолок нужен ниже, на
// рабочей с большими папками - выше, и выбирает это пользователь.
const messageMemoryLimit=()=>limitsModel.limitValueOr(limitsModel.KEYS.messageMemory,Infinity);
// Счётчик перезагрузок данных: по нему раз в сотню пишем замер памяти в журнал.
let coreReloadCount=0;
// Потолок мягкий и вытесняет только то, чего сейчас нет на экране: строки
// текущего показа, открытое письмо, выделение, страницы открытой умной папки и
// только что загруженную страницу сохраняем всегда. Иначе обрезка выбрасывала бы
// письма из-под пользователя и останавливала прокрутку: свежая страница
// вылетала бы сразу после загрузки, курсор не двигался, и список замирал.
function trimMessages(list,keepIds=null){
  const memoryLimit=messageMemoryLimit();
  if(list.length<=memoryLimit)return list;
  const held=new Set(pinMessageModel.messageRows(currentMessageRows).map(message=>message.id));
  if(activeMessage)held.add(activeMessage.id);
  selectedMessageIds.forEach(id=>held.add(id));
  if(keepIds)keepIds.forEach(id=>held.add(id));
  // Письма открытой умной папки удерживаем, но не больше общего потолка:
  // иначе одна разросшаяся папка отменяла бы ограничение памяти целиком.
  const smartFolder=currentSmartIndex!==null?smartFolders[currentSmartIndex]:null;
  if(smartFolder)(coreSmartRows.get(smartFolder.id)||[]).slice(0,memoryLimit).forEach(message=>held.add(message.id));
  const trimmed=pinMessageModel.trimToMemoryLimit({
    pinned:list.filter(message=>message.pinned_at),
    normal:list.filter(message=>!message.pinned_at),
  },{limit:memoryLimit,keepIds:[...held]});
  return trimmed.pinned.concat(trimmed.normal);
}
window.trimMessages=trimMessages;
// Окно скрыли (свернули в панель задач или в трей) - смотреть на список некому.
// Освобождаем разметку списка: тысячи узлов строк с обработчиками и стилями
// весят несоизмеримо больше, чем сами данные писем. Массивы писем при этом не
// трогаем: список упорядочен, и пагинация продолжает его от самого старого
// письма в памяти - вырезанный из середины кусок уже никогда не догрузился бы,
// потому что страница за ним просто не запрашивается.
let hiddenAnchorId=null,hiddenAnchorOffset=0,hiddenAnchorView='';
// Ключ текущего раздела списка. Якорь прокрутки годится только для того же
// раздела: пока окно скрыто, папку могли переключить с клавиатуры или из
// уведомления, и старый id письма применился бы к чужому списку.
function listViewKey(){return currentTagName!=null?`tag:${currentTagName}`:currentFolderId!==null?`folder:${currentFolderId}`:`smart:${smartFolders[currentSmartIndex??0]?.id??''}`;}
function forgetHiddenAnchor(){hiddenAnchorId=null;hiddenAnchorView='';}
window.forgetHiddenAnchor=forgetHiddenAnchor;
function releaseHiddenMemory(){
  const list=document.getElementById('msgs');
  // Якорь - первое реально видимое письмо. Пиксельной позиции мало: после
  // перезагрузки список приходит из базы заново, высота у него другая, и прежний
  // scrollTop указал бы на чужое место. Берём именно видимое письмо, а не начало
  // окна отрисовки - оно начинается выше видимой области на запас строк.
  const scrollTop=list?list.scrollTop:0,anchor=messageView.listAnchorAt(currentMessageRows,scrollTop,messageRowHeight);
  hiddenAnchorId=anchor.id;
  hiddenAnchorOffset=anchor.offset;
  hiddenAnchorView=listViewKey();
  // Разметку сейчас снесём, и фокус уйдёт на документ - к возврату окна узнать
  // по нему, что пользователь работал со списком, будет уже нельзя (S-006).
  rememberListFocus();
  if(list)list.replaceChildren();
  messageWindowStart=-1;messageWindowEnd=-1;
}
window.releaseHiddenMemory=releaseHiddenMemory;
// Окно вернули: список отрисовываем сразу из того, что осталось в памяти, не
// дожидаясь фоновой перезагрузки - иначе пользователь несколько секунд смотрел
// бы на пустое место. Свежие данные приедут следом и заменят показанное.
function restoreAfterHidden(){
  applyListOptions(false);
  restoreHiddenAnchor(false);
  // Фокус возвращаем после прокрутки: до неё строка нужного письма ещё за
  // пределами окна виртуализации, и фокус ушёл бы на сам список.
  applyPendingListFocus();
  // Пока окно было скрыто, автодобор не работал: если список короче экрана, он
  // должен продолжиться теперь.
  ensureListFilled();
}
// Возвращает список к письму, на котором пользователь остановился. Вызывается
// дважды: сразу при показе окна и ещё раз после фоновой перезагрузки, которая
// приходит позже и перерисовывает список заново. Поэтому первый вызов якорь не
// забывает - иначе свежие данные встали бы на старую пиксельную позицию и
// список прыгнул бы на числе новых писем сверху. Забываем якорь после
// перезагрузки, при смене раздела и при прокрутке самим пользователем.
function restoreHiddenAnchor(final=true){
  if(hiddenAnchorId==null)return;
  if(hiddenAnchorView!==listViewKey()){if(final)forgetHiddenAnchor();return;}
  const index=currentMessageRows.findIndex(message=>message.id===hiddenAnchorId);
  if(index<0){if(final)forgetHiddenAnchor();return;}
  window.setMessageScrollTop?.(index*messageRowHeight+hiddenAnchorOffset);
  renderMessageWindow(true);
  if(final)forgetHiddenAnchor();
}
window.restoreAfterHidden=restoreAfterHidden;
window.restoreHiddenAnchor=restoreHiddenAnchor;
// Фокус строки списка переживает пересоздание строк (S-006, S-007). Ищем именно
// ближайшую строку от элемента с фокусом: кликнуть могли по счётчику беседы -
// вложенной кнопке, которая при перестроении исчезает вместе со строкой.
function listFocusMessageId(){const row=document.activeElement?.closest?.('.msg[data-message-id]');const id=row?Number(row.dataset.messageId):null;return Number.isFinite(id)?id:null;}
// Строки нужного письма в разметке нет (письмо ушло из списка или осталось за
// окном виртуализации) - фокус отдаём самому списку, чтобы он не потерялся.
// preventScroll обязателен: окно пересоздаётся на каждый кадр прокрутки, и
// автопрокрутка к элементу боролась бы с жестом пользователя.
function focusMessageRow(id){const list=document.getElementById('msgs');if(!list)return;(list.querySelector(`.msg[data-message-id="${id}"]`)||list).focus({preventScroll:true});}
// Разметку списка сносят целиком (releaseHiddenMemory, clearDemoData) - к моменту
// перестройки фокус уже на документе. Признак запоминаем заранее и применяем,
// когда список отрисован и прокручен на своё место.
let pendingListFocusId=null;
// Пустой фокус запомненный признак не затирает: пока окно скрыто, разметки уже
// нет, а фоновая перезагрузка успевает пройти по списку не один раз.
function rememberListFocus(){const id=listFocusMessageId();if(id!=null)pendingListFocusId=id;}
// Пока список перестраивался, пользователь мог начать печатать в фильтре или в
// поиске - тогда фокус у него не отбираем. При скрытом окне признак сохраняем:
// разметки списка нет, и применить его можно будет только при возврате окна.
function applyPendingListFocus(){if(pendingListFocusId==null||document.hidden)return;const id=pendingListFocusId;pendingListFocusId=null;if(document.activeElement?.matches?.('input,textarea,select,[contenteditable="true"]'))return;focusMessageRow(id);}
window.rememberListFocus=rememberListFocus;
window.applyPendingListFocus=applyPendingListFocus;

// Умные папки, для которых догрузка с сервера уже не даёт совпадений. Признак
// снимается только когда пользователь сам открывает папку.
const smartServerExhausted=new Map();
// Курсор догрузки по папкам-источникам: самая старая дата, которую ядро уже
// видело в папке локально. Ключ - id папки.
const smartBackfillCursor=new Map();
// Состояние догрузки удалённой умной папки держать незачем - иначе карты копили
// бы ключи несуществующих папок.
function forgetSmartFolderState(folderId){
  smartServerExhausted.delete(folderId);
  smartCircleFetched.delete(folderId);
  smartHasMore.delete(folderId);
  smartBackfillVisited.delete(folderId);
  coreSmartRows.delete(folderId);
  // Режим счётчика тоже принадлежит папке: без этой очистки настройка
  // smart_counters копила бы ключи давно удалённых папок.
  if(folderId in smartCounterModes){
    delete smartCounterModes[folderId];
    window.tm?.setSetting('smart_counters',JSON.stringify(smartCounterModes)).catch(console.error);
  }
  delete smartCounts[folderId];
  smartCountsRequested.delete(folderId);
}
window.forgetSmartFolderState=forgetSmartFolderState;
// Отдал ли сервер хоть что-то за текущий круг обхода папок-источников. Круг
// длиннее одного прохода (за проход берётся SMART_BACKFILL_FOLDERS папок),
// поэтому признак накопительный: по одному пустому проходу судить о конце
// истории нельзя. Ключ - id умной папки.
const smartCircleFetched=new Map();
let coreFolders=[];
// folder_id -> role. Меняется только вместе с coreFolders, через setCoreFolders:
// createMessageRow вызывается на каждый сдвиг окна прокрутки, и поиск по папкам
// там недопустим. До первой загрузки данных карта пуста - роль неизвестна.
let coreFolderRoles=new Map();
function setCoreFolders(folders){coreFolders=folders;coreFolderRoles=new Map(folders.map(folder=>[folder.id,folder.role]));}
let coreAccounts=[];
// 16 нейтральных цветов аккаунта, читаемых в светлой и тёмной теме.
/* Палитра цветов аккаунта: сетка 5x5 в выпадающей панели. */
// Контрастная подпись поверх произвольного цвета. Фон метки и аватара приходит
// из данных, а не из темы: на тёмном цвете нужен белый текст, на светлом -
// тёмный, иначе подпись пропадает. Считаем по яркости в линейном пространстве
// (WCAG), а не по сумме составляющих - иначе жёлтый и синий одной "суммы"
// получили бы одинаковый вердикт.
const ON_DARK='#fff',ON_LIGHT='#17181c';
function contrastOn(color){
  const hex=String(color||'').replace('#','').trim();
  if(!/^[0-9a-fA-F]{6}$/.test(hex))return ON_DARK;
  const channel=value=>{const part=parseInt(value,16)/255;return part<=0.03928?part/12.92:Math.pow((part+0.055)/1.055,2.4);};
  const luminance=0.2126*channel(hex.slice(0,2))+0.7152*channel(hex.slice(2,4))+0.0722*channel(hex.slice(4,6));
  // Берём тот из двух цветов, что даёт больший контраст, а не порог яркости:
  // порог ошибается у цветов, лежащих близко к нему, - на янтарном белый текст
  // давал 2.3:1 против 7.7:1 у тёмного. Тем же правилом посчитаны --on-accent
  // в палитрах тем, поэтому подписи из данных и из темы решают одинаково.
  const contrast=(a,b)=>{const hi=Math.max(a,b),lo=Math.min(a,b);return (hi+0.05)/(lo+0.05);};
  return contrast(luminance,1)>=contrast(luminance,0.0105)?ON_DARK:ON_LIGHT;
}
window.contrastOn=contrastOn;
const ACCOUNT_COLORS=[
  '#d24444','#d9773b','#c9a227','#7a9e3a','#3f9d54',
  '#2fa39a','#3b8ed0','#5a63d8','#8158d6','#ac52b8',
  '#b85484','#8a6d4b','#6b7280','#4f7a6a','#9c6b52',
  '#5f6b7a','#a33a3a','#b46029','#57822c','#2f7d6b',
  '#2b6ca3','#43489e','#6b3fa0','#96407d','#7a5230',
];
function accountColorById(accountId){const account=coreAccounts.find(item=>item.id===accountId);if(account&&account.color)return account.color;const index=coreAccounts.findIndex(item=>item.id===accountId);return ACCOUNT_COLORS[((index<0?Number(accountId)||0:index)%ACCOUNT_COLORS.length+ACCOUNT_COLORS.length)%ACCOUNT_COLORS.length];}
// Сортировка писем по реальному времени (учитывает таймзоны), а не по строке даты.
let coreContacts=[];
let coreCalendarData={calendars:[],events:[]};
let currentFolderId=null;
let currentSmartIndex=0;
// Письма, прочитанные в текущем показе списка. Удерживаются видимыми, даже
// если перестали проходить фильтр "непрочитанные" (умная папка или ручной
// фильтр), пока пользователь не сменит папку/раздел. Очищается в
// applyListOptions при resetScroll.
let stickyReadIds=new Set();
// Режим счётчика писем на папку: 'u' непрочитанные, 't' всего, 'ut' оба, 'n'
// ничего. По умолчанию 'u'. Ключ - id папки. Хранится в настройке folder_counters.
let folderCounterModes={};
// То же самое для умных папок, но по умолчанию 'n': умная папка - это проход по
// всем письмам, поэтому счётчик считается только там, где его включили руками.
// Ключ - стабильный id умной папки. Хранится в настройке smart_counters.
let smartCounterModes={};
// Последние посчитанные ядром числа: {id: {total, unread}}.
let smartCounts={};
// Папки, для которых счёт уже заказывали. Нужны, чтобы пауза между проходами
// не задерживала первое число: настройки применяются раньше загрузки данных, и
// пользовательские папки попадают в набор только со вторым вызовом.
const smartCountsRequested=new Set();
// Теги (метки) и активный тег для фильтра списка писем.
let coreTags=[];
let currentTagName=null;
let currentMessageRows=[];
let activeMessage=null;
let activeFullMessage=null;
let mailRules=[];
let editingRuleId=null;
// Размеры страниц списка - настройки ядра (limits.js): своих чисел интерфейс
// не держит, иначе они расходятся с размером страницы, который ядро отдаёт.
const messageInitialPageSize=()=>limitsModel.limitValueOr(limitsModel.KEYS.messageFirstPage,window.corePageSize);
const messagePageSize=()=>limitsModel.limitValueOr(limitsModel.KEYS.messagePage,window.corePageSize);
const smartMessagePageSize=()=>limitsModel.limitValueOr(limitsModel.KEYS.smartMessagePage,window.corePageSize);
// Догрузка с сервера идёт маленькими порциями - чтобы результат появлялся
// быстро, а не ждать пока скачаются сотни писем разом. Размер порции -
// настройка ядра; пока перечень не загружен, порцию называет само ядро.
const backfillPageSize=()=>limitsModel.limitValue(limitsModel.KEYS.backfillPage);
// Сколько папок-источников умная папка догружает за один проход: каждая - это
// отдельное подключение к серверу, остальные подхватит следующий проход.
const SMART_BACKFILL_FOLDERS=5;
const MESSAGE_WINDOW_OVERSCAN=16;
const folderHasMore=new Map();
const ordinaryPageCursors=new Map();
/* Курсор обычной части ведётся по письмам без закрепления и откатывается к
   самому старому уцелевшему письму папки: слияние страниц при перезагрузке
   выбрасывает часть догруженных страниц, а курсор, который двигается только
   вперёд, оставлял бы между первой страницей и собой дыру навсегда
   (S-016 - S-018). */
function seedOrdinaryPageCursors(rows){const byFolder=new Map();rows.filter(message=>!message.pinned_at).forEach(message=>{const items=byFolder.get(message.folder_id);if(items)items.push(message);else byFolder.set(message.folder_id,[message]);});const grouped=new Map();byFolder.forEach((items,folderId)=>{const oldest=pinMessageModel.ordinaryCursor(items);if(oldest)grouped.set(folderId,oldest);});grouped.forEach((message,folderId)=>{const current=ordinaryPageCursors.get(folderId),next={date:message.date||'',id:message.id},currentDate=String(current?.date||'');if(!current||currentDate<next.date||currentDate===next.date&&Number(current.id)<Number(next.id))ordinaryPageCursors.set(folderId,next);});}
window.seedOrdinaryPageCursors=seedOrdinaryPageCursors;
let loadingMoreMessages=false;
let loadingSmartCoverage=false;
let queuedSmartCoverage=null;
const smartHasMore=new Map();
let messageRowHeight=76;
let messageWindowStart=-1;
let messageWindowEnd=-1;
let messageWindowFrame=0;
const selectedMessageIds=new Set();
// Опора выделения с Shift - id письма, а не номер строки: список пересоздаётся
// фоновой перезагрузкой и разворотом беседы, и номер после этого указывал бы на
// чужое письмо (S-010).
let selectionAnchorId=null;
let selectionDragMode=null;
function updateSelectionUi(){
  document.querySelectorAll('.msg[data-message-id]').forEach(row=>{const picked=selectedMessageIds.has(Number(row.dataset.messageId));row.classList.toggle('selected',picked);row.toggleAttribute('data-bulk-selected',picked);});
  const count=selectedMessageIds.size,bar=document.getElementById('selectionBar');bar.classList.toggle('hidden',count===0);document.getElementById('selectionCount').textContent=L(`${count} выбрано`,`${count} selected`);
}
function clearMessageSelection(){selectedMessageIds.clear();selectionAnchorId=null;updateSelectionUi();}
// Опору пересчитываем в номер строки прямо здесь: диапазон должен совпасть с
// тем, что видит пользователь. Опорного письма в списке нет - берём кликнутую
// строку и забываем прежний якорь, иначе диапазон прошёл бы через невидимые строки.
function selectMessageRange(index,preserve=false){
  const anchor=messageView.selectionAnchorIndex(currentMessageRows,selectionAnchorId,-1);
  if(anchor<0){selectedMessageIds.add(currentMessageRows[index].id);selectionAnchorId=currentMessageRows[index].id;updateSelectionUi();return;}
  if(!preserve)selectedMessageIds.clear();
  const from=Math.min(index,anchor),to=Math.max(index,anchor);
  for(let i=from;i<=to;i++)if(!currentMessageRows[i]?.kind)selectedMessageIds.add(currentMessageRows[i].id);
  updateSelectionUi();
}
document.addEventListener('pointerup',()=>{selectionDragMode=null;});
function renderIcons(root){root.querySelectorAll('[data-i]').forEach(e=>{const s=ic[e.dataset.i];if(s)e.innerHTML=s;});}

const msgsEl=document.getElementById('msgs');
// Свой признак языка, а не общий L(): тот объявлен в модуле, который грузится
// позже этого, и обращение к нему до загрузки падало бы с ошибкой.
function listLoadingIsEnglish(){return document.documentElement.lang==='en';}
let listLoadTimer=null,listLoadStart=0,listLoadLabel='';
function setListLoading(on,label){
  const box=document.getElementById('listLoading');
  // Ход загрузки идёт в строку статуса, а не отдельной полосой поверх неё.
  const showProgress=text=>{window.activityProgress=text;window.renderActivityStatus?.();};
  if(on){
    if(listLoadTimer)clearInterval(listLoadTimer);
    listLoadStart=performance.now();listLoadLabel=label||(listLoadingIsEnglish()?'data':'данные');
    box?.classList.remove('hidden');
    const tick=()=>{const s=((performance.now()-listLoadStart)/1000).toFixed(1);showProgress(listLoadingIsEnglish()?`Loading ${listLoadLabel}… ${s} s elapsed`:`Загружаю ${listLoadLabel}… прошло ${s} с`);};
    tick();listLoadTimer=setInterval(tick,100);
    window.tm?.uiLog?.(`загрузка начата: ${listLoadLabel}`);console.log('[load start]',listLoadLabel);
  }else{
    if(listLoadTimer){clearInterval(listLoadTimer);listLoadTimer=null;}
    if(box&&!box.classList.contains('hidden')){const s=((performance.now()-listLoadStart)/1000).toFixed(1);window.tm?.uiLog?.(`загрузка завершена: ${listLoadLabel} за ${s} с`);console.log('[load done]',listLoadLabel,s+'s');}
    box?.classList.add('hidden');showProgress('');
  }
}
// Страницы писем по метке идут прямо из базы: раньше раздел метки показывал
// только те письма, что уже загружены по папкам, и метка на письме из глубины
// ящика не показывалась вовсе.
// Пагинация метки ведёт собственный курсор - последнюю отданную строку. По
// общему списку писем её вести нельзя: письма этой метки могли попасть в память
// раньше через свою папку, и тогда страница целиком состояла бы из уже
// известных, а прокрутка метки останавливалась бы на первой же странице.
const tagHasMore=new Map(),tagCursor=new Map();
// Поколение пагинации: сброс во время запроса не должен получить курсор от
// страницы, заказанной до него, - иначе после фоновой перезагрузки список метки
// продолжился бы с середины и в начале осталась бы дыра.
let tagPagingEpoch=0;
let mailPagingRefreshEpoch=0;
async function loadNextTagPage(){
  const tag=currentTagName;if(tag==null||loadingMoreMessages||tagHasMore.get(tag)===false)return;
  loadingMoreMessages=true;setListLoading(true,tag);
  try{
    const cursor=tagCursor.get(tag)||null,epoch=tagPagingEpoch,refreshEpoch=mailPagingRefreshEpoch;
    const page=await window.tm?.listLabelMessagesPage(tag,cursor?.date??null,cursor?.id??null,messagePageSize())||[];
    // Пагинацию сбросили, пока шёл запрос, - страница уже не наша. Вливать её
    // нельзя: список писем за время ожидания успели заменить новым массивом, и
    // письма легли бы вторыми экземплярами.
    if(epoch!==tagPagingEpoch||refreshEpoch!==mailPagingRefreshEpoch)return;
    const known=new Set(messages.map(message=>message.id));
    messages.push(...page.filter(message=>!known.has(message.id)));
    messages=trimMessages(messages,page.map(message=>message.id));
    // Курсор двигаем по последней строке страницы, даже если письмо уже было в
    // памяти. Дата пустая - передаём пустую строку, а не null: null означал бы
    // "начни сначала", и страница вернулась бы та же самая.
    const last=page[page.length-1];
    if(last)tagCursor.set(tag,{date:last.date||'',id:last.id});
    tagHasMore.set(tag,page.length>=messagePageSize());
    if(currentTagName===tag)applyListOptions(false);
  }catch(error){console.error('truemail tag pagination:',error);paginationFailed=true;}
  finally{loadingMoreMessages=false;setListLoading(false);ensureListFilled();}
}
window.loadNextTagPage=loadNextTagPage;
window.resetTagPaging=tag=>{tagPagingEpoch++;tagHasMore.delete(tag);tagCursor.delete(tag);};
function isGmailFolder(folder){
  return coreAccounts.some(account=>account.id===folder?.account_id&&account.provider==='gmail');
}
const pendingLocalFolderPages=new Map();
const localFolderPageKey=folderId=>`${folderId}:${mailPagingRefreshEpoch}`;
window.loadLocalFolderPage=function(folderId){
  const key=localFolderPageKey(folderId);
  if(pendingLocalFolderPages.has(key))return pendingLocalFolderPages.get(key);
  const pending=readLocalFolderPage(folderId).finally(()=>pendingLocalFolderPages.delete(key));
  pendingLocalFolderPages.set(key,pending);
  return pending;
};
async function readLocalFolderPage(folderId){
  const epoch=mailPagingRefreshEpoch;
  const folder=coreFolders.find(item=>item.id===folderId);
  try{
    const page=await window.tm.listMessagesPage(folderId,null,null,messageInitialPageSize());
    if(currentFolderId!==folderId||tasksSectionOpen)return;
    if(epoch!==mailPagingRefreshEpoch)return window.loadLocalFolderPage(folderId);
    const merged=pinMessageModel.mergeReloadedPages({pinned:messages.filter(message=>message.pinned_at),normal:messages.filter(message=>!message.pinned_at)},{fresh:page.map(applyPendingSeen),pageSize:messageInitialPageSize(),folderIds:[folderId]});
    messages=trimMessages(merged.pinned.concat(merged.normal),page.map(message=>message.id));
    ordinaryPageCursors.delete(folderId);
    seedOrdinaryPageCursors(messages.filter(message=>message.folder_id===folderId));
    folderHasMore.set(folderId,isGmailFolder(folder)||page.length>=messageInitialPageSize()||(folder?.total_count||0)>page.length);
    applyListOptions(false);
    ensureListFilled();
  }catch(error){showToast(error);}
}
// serverBackfill разрешает догрузку старых писем с сервера. Его ставят только
// пути, идущие от действия пользователя (прокрутка до конца, автодобор короткого
// списка под счётчиком AUTO_FILL_LIMIT). Фоновая перезагрузка данных на сервер
// не ходит - иначе запись догруженных писем в базу снова поднимала бы
// перезагрузку, и цикл не заканчивался бы никогда.
async function loadNextMessagePage(serverBackfill=false){
  // Окно скрыли, пока добор стоял в очереди: наполнять невидимый список незачем,
  // память только что освободили. Попытку возвращаем в счётчик - она не
  // состоялась, и лимит автодобора не должен на неё тратиться. Вернётся окно -
  // добор запустится заново.
  if(document.hidden){if(autoFillStreak>0)autoFillStreak--;if(serverBackfill)autoFillUserInitiated=true;return;}
  if(currentTagName!=null){await loadNextTagPage();return;}
  if(currentFolderId===null){if(currentSmartIndex!==null)loadSmartCoveragePage(currentSmartIndex,false,serverBackfill);return;}
  const selectedFolder=currentFolderId;
  const initialPage=pendingLocalFolderPages.get(localFolderPageKey(selectedFolder));
  if(initialPage)await initialPage;
  if(loadingMoreMessages||currentFolderId!==selectedFolder)return;
  const folderIds=folderHasMore.get(currentFolderId)===false?[]:[currentFolderId];if(!folderIds.length)return;
  loadingMoreMessages=true;const currentFolder=coreFolders.find(item=>item.id===currentFolderId);setListLoading(true,currentFolder?folderTitle(currentFolder):'письма');
  const refreshEpoch=mailPagingRefreshEpoch;
  try{
    const known=new Set(messages.map(message=>message.id));for(const folderId of folderIds){const loaded=messages.filter(message=>message.folder_id===folderId&&!message.pinned_at);
      // Курсор - ИСТИННЫЙ минимум (самая старая дата, затем наименьший id).
      // Сортировка только по дате давала неверный курсор при равных датах, и
      // запрос возвращал уже показанные письма (дубли), из-за чего прокрутка
      // крутилась вхолостую, а догрузка не запускалась. Запасной минимум по
      // загруженным письмам считает ordinaryCursor - то же правило, что и у
      // стартового курсора.
      const cursor=ordinaryPageCursors.get(folderId)||pinMessageModel.ordinaryCursor(loaded);
      const folder=coreFolders.find(item=>item.id===folderId),gmail=isGmailFolder(folder);
      let page=await window.tm?.listMessagesPage(folderId,cursor?(cursor.date||''):null,cursor?.id??null,messagePageSize())||[];
      if(refreshEpoch!==mailPagingRefreshEpoch)return;
      let fresh=page.filter(message=>!known.has(message.id));
      // Прогресс меряем по НОВЫМ письмам, а не по длине страницы: локальная
      // выборка по курсору может вернуть уже показанные письма (дубли по
      // одинаковой дате). Если новых нет, а на сервере писем больше - догружаем.
      let backfillDone=false,backfillProgress=false;
      if(!fresh.length&&serverBackfill&&folder&&(gmail||(folder.total_count||0)>loaded.length)){
        const before=cursor?.date||new Date().toISOString();
        const total=folder?.total_count||0;
        window.tm?.uiLog?.(`догрузка: папка ${folderId} локально=${loaded.length} сервер=${total} before=${before}`);
        if(folder&&(gmail||total>loaded.length)){
          try{
            const fetchedPage=await window.tm?.fetchOlderMessages(folderId,before,backfillPageSize());
            const fetched=fetchedPage?.fetched||0;
            backfillDone=true;
            backfillProgress=fetched>0;
            window.tm?.uiLog?.(`догрузка: папка ${folderId} догружено=${fetched}`);
            if(backfillProgress){
              // JMAP может вернуть письма той же даты с новыми локальными
              // номерами. Запрос по прежнему курсору их уже не увидит.
              page=fetchedPage.messages??await window.tm?.listMessagesPage(folderId,cursor?.date||null,cursor?.id??null,messagePageSize())??[];
              fresh=page.filter(message=>!known.has(message.id));
            }
          }catch(error){
            window.tm?.uiLog?.(`догрузка ошибка: ${error?.message||error}`);
            console.error('truemail backfill:',error);
          }
        }else{
          backfillDone=true;
          window.tm?.uiLog?.(`догрузка: папка ${folderId} пропущена (нет ещё писем на сервере)`);
        }
      }
      if(refreshEpoch!==mailPagingRefreshEpoch)return;
      messages.push(...fresh);
      messages=trimMessages(messages,page.map(message=>message.id));
      page.forEach(message=>known.add(message.id));
      if(page.length)ordinaryPageCursors.set(folderId,pinMessageModel.ordinaryCursor(cursor?[cursor,...page]:page));
      // Концом папки считаем только удавшийся проход: пустая страница без похода
      // на сервер и упавший запрос догрузки его не подтверждают - письма на
      // сервере есть, и прокрутка пользователя должна их достать.
      if(fresh.length||backfillDone)folderHasMore.set(folderId,fresh.length>0||backfillProgress);}
    if(currentFolderId!==null||currentSmartIndex!==null)applyListOptions(false);
  }catch(error){console.error('truemail pagination:',error);paginationFailed=true;}finally{loadingMoreMessages=false;setListLoading(false);ensureListFilled(serverBackfill);}
}
// Если письма не заполнили экран (короткий список), а на сервере их больше -
// подгружаем следующую порцию автоматически, не дожидаясь прокрутки. Подряд
// таких доборов не больше AUTO_FILL_LIMIT: при включённом фильтре список
// остаётся коротким, сколько ни грузи, и цикл выкачал бы всю папку порциями,
// каждая - отдельное подключение к серверу. После ошибки автодобор тоже
// останавливаем, иначе он бился бы в неё без остановки.
const AUTO_FILL_LIMIT=5;
let autoFillStreak=0,paginationFailed=false;
// Признак "серию автодобора начал пользователь": resetAutoFill зовут только
// пользовательские пути (открытие папки, метки, умной папки, прокрутка). Пока
// признак стоит, автодобор короткого списка вправе сходить на сервер - иначе
// папка, где локально писем меньше экрана, не догрузилась бы никогда: полосы
// прокрутки нет, а значит и события scroll от пользователя не будет.
let autoFillUserInitiated=false;
function resetAutoFill(){autoFillStreak=0;paginationFailed=false;autoFillUserInitiated=true;}
window.resetAutoFill=resetAutoFill;
// allowServer=true только на путях от действия пользователя. Автодобор после
// фоновой перезагрузки данных добирает список из локальной базы и на сервер не
// ходит - иначе фон снова запускал бы догрузку и цикл замыкался.
function ensureListFilled(allowServer=false){
  if(document.hidden)return;
  const el=document.getElementById('msgs');if(!el)return;
  if(loadingMoreMessages||loadingSmartCoverage||paginationFailed||autoFillStreak>=AUTO_FILL_LIMIT)return;
  const hasMore=currentTagName!=null?tagHasMore.get(currentTagName)!==false:currentFolderId!==null?folderHasMore.get(currentFolderId)!==false:(currentSmartIndex!==null&&smartHasMore.get(smartFolders[currentSmartIndex]?.id)!==false);
  // Автодобор ходит и на сервер, но только пока не исчерпан AUTO_FILL_LIMIT.
  // Счётчик обнуляется исключительно действием пользователя (открытие папки,
  // прокрутка), поэтому фоновая перезагрузка данных цикл не перезапускает.
  if(hasMore&&el.scrollHeight<=el.clientHeight+40){
    const server=allowServer||autoFillUserInitiated;
    autoFillStreak++;
    if(autoFillStreak>=AUTO_FILL_LIMIT)autoFillUserInitiated=false;
    setTimeout(()=>loadNextMessagePage(server),0);
  // Серия автодобора закончилась: список заполнен или догружать нечего. Право
  // ходить на сервер снимаем сразу, иначе следующая фоновая перезагрузка
  // подхватила бы флаг, оставшийся от давнего действия пользователя.
  }else autoFillUserInitiated=false;
}
window.setListLoading=setListLoading;
window.ensureListFilled=ensureListFilled;
// Прокрутку списка мы двигаем и сами: восстанавливаем позицию после
// перезагрузки данных, уводим к письму по клавише. Такое событие scroll не
// должно считаться просьбой пользователя догрузить письма - иначе фоновая
// перезагрузка снова уходила бы за письмами на сервер. Отличаем по времени:
// событие приходит в том же кадре, что и присваивание.
let programmaticScrollAt=0;
function setMessageScrollTop(value){programmaticScrollAt=performance.now();msgsEl.scrollTop=value;}
window.setMessageScrollTop=setMessageScrollTop;
// Живой ввод в списке однозначно означает, что позицию выбирает пользователь -
// запомненную забываем сразу, не дожидаясь события scroll: оно в первые
// миллисекунды после показа окна считается программным.
['wheel','pointerdown','keydown'].forEach(type=>msgsEl.addEventListener(type,forgetHiddenAnchor,{passive:true}));
msgsEl.addEventListener('scroll',()=>{if(!messageWindowFrame)messageWindowFrame=requestAnimationFrame(()=>{messageWindowFrame=0;renderMessageWindow();});
  if(performance.now()-programmaticScrollAt<250)return;
  if(msgsEl.scrollTop+msgsEl.clientHeight>=msgsEl.scrollHeight-240){resetAutoFill();loadNextMessagePage(true);}},{passive:true});

/* thread action buttons -> compose */
// The buttons of the reading pane belong to the letter it shows, whatever the
// list and its context menu name as active.
document.querySelectorAll('.thead [data-act]').forEach(b=>b.onclick=async()=>{
  window.restoreActiveToShown?.();
  if(['reply','replyall','forward'].includes(b.dataset.act))openComposerForMessage(b.dataset.act);
  else if(b.dataset.act==='send-draft')sendDraftMessage(window.paneLetter?.());
  else if(b.dataset.act==='edit-draft')editDraftMessage(window.paneLetter?.());
  else if(['archive','trash'].includes(b.dataset.act))performMessageAction(b.dataset.act);
  /* Шапка письма ведёт флажок тем же путём, что строка списка и контекстное
     меню: второй путь спрашивал бы про сроки по-своему (S-005, S-006). */
  else if(b.dataset.act==='flag-message'&&activeMessage){const ids=selectedMessageIds.size?[...selectedMessageIds]:[activeMessage.id];await window.setMessagesFlaggedFromUi?.(ids,!activeMessage.flags?.flagged,activeMessage);}
  else if(b.dataset.act==='task-message'&&activeMessage)window.openMessageTaskEditor?.(activeMessage);});
