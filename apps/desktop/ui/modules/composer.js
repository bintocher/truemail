// truemail UI module: composer.js
/* composer: отправка, форматирование, вложения и автосохранение */
const composeEl=document.querySelector('.compose'),compAtt=document.getElementById('compAtt'),compEditEl=document.getElementById('compEdit');
let composerAttachments=[];
const composerFieldIds=['compTo','compCc','compBcc','compSubj'];
function splitAddresses(value){return String(value||'').split(/[;,\n]+/).map(item=>item.trim()).filter(Boolean);}
/* получатели в виде плашек: модель на каждое поле, X удаляет, hover показывает контакт */
const recipientModel={compTo:[],compCc:[],compBcc:[]};
function parseRecipient(raw){const value=String(raw||'').trim();if(!value)return null;const quoted=value.match(/^"((?:[^"\\]|\\.)*)"\s*<([^<>\s]+)>\s*$/);if(quoted)return {name:quoted[1].replace(/\\(["\\])/g,'$1'),email:quoted[2]};const m=value.match(/^(.*?)[<(]([^>)]+)[>)]\s*$/);if(m){const email=m[2].trim(),name=m[1].trim().replace(/^["']|["']$/g,'').trim();return {name:name&&name.toLowerCase()!==email.toLowerCase()?name.replace(/\\([\"\\])/g,'$1'):'',email};}return {name:'',email:value};}
function recipientDisplay(entry){return entry.name&&entry.name.toLowerCase()!==entry.email.toLowerCase()?entry.name:entry.email;}
function recipientFormat(entry){
  const name=String(entry.name||'').trim(),email=String(entry.email||'');
  if(!name||name.toLowerCase()===email.toLowerCase())return email;
  // A name with a comma, a quote and the like is one address only in quotes.
  return /[^ A-Za-z0-9\u0080-\uFFFF'.\-]/.test(name)?`"${name.replace(/["\\]/g,'\\$&')}" <${email}>`:`${name} <${email}>`;
}
function recipientChipTitle(entry){const contact=coreContacts.find(c=>(c.emails||[]).some(item=>String(item.email||'').toLowerCase()===entry.email.toLowerCase()));const parts=[];const name=contact?.display_name||entry.name;if(name)parts.push(name);parts.push(entry.email);if(contact){(contact.phones||[]).forEach(p=>{const num=p.number||p.phone||p;if(num)parts.push(String(num));});if(contact.org)parts.push(contact.org);}return parts.join('\n');}
function renderRecipientChips(id){const input=document.getElementById(id),box=input.parentElement.querySelector('.recipient-chips');if(!box)return;box.innerHTML='';recipientModel[id].forEach((entry,index)=>{const chip=document.createElement('span');chip.className='rcpt-chip'+(validAddress(entry.email)?'':' invalid');chip.title=recipientChipTitle(entry);const label=document.createElement('span');label.className='rcpt-chip-t';label.textContent=recipientDisplay(entry);const close=document.createElement('button');close.type='button';close.className='rcpt-x';close.setAttribute('aria-label',L('Удалить получателя','Remove recipient'));close.innerHTML='&times;';close.onclick=()=>removeRecipientEntry(id,index);chip.appendChild(label);chip.appendChild(close);box.appendChild(chip);});}
function addRecipientEntry(id,raw){const entry=parseRecipient(raw);if(!entry||!entry.email)return false;if(recipientModel[id].some(e=>e.email.toLowerCase()===entry.email.toLowerCase()))return false;recipientModel[id].push(entry);renderRecipientChips(id);return true;}
function removeRecipientEntry(id,index){recipientModel[id].splice(index,1);renderRecipientChips(id);scheduleDraftSave();document.getElementById(id)?.focus();}
function commitRecipientInput(id){const input=document.getElementById(id);let added=false;splitAddresses(input.value).forEach(part=>{if(addRecipientEntry(id,part))added=true;});input.value='';if(added)scheduleDraftSave();return added;}
function setRecipients(id,list){clearRecipientField(id);(Array.isArray(list)?list:splitAddresses(list)).forEach(item=>{if(typeof item==='string')addRecipientEntry(id,item);else if(item&&item.email){if(!recipientModel[id].some(e=>e.email.toLowerCase()===item.email.toLowerCase()))recipientModel[id].push({name:item.name||'',email:item.email});}});renderRecipientChips(id);}
/* Очистка поля получателей одна на всех: адреса живут в двух местах - завершённые
   плашками в recipientModel, недовведённый остаток в строке ввода, - и очистка
   только одного из них незаметно уносила бы второй в письмо. */
function clearRecipientField(id){const input=document.getElementById(id);if(input)input.value='';recipientModel[id]=[];renderRecipientChips(id);}
function recipientFieldHasAddresses(id){const input=document.getElementById(id);return Boolean(recipientModel[id].length||input?.value.trim());}
function recipientFieldAddresses(id){const input=document.getElementById(id);const list=recipientModel[id].map(recipientFormat);splitAddresses(input.value).forEach(part=>list.push(part));return list;}
function validAddress(value){return /^[^\s<>@]+@[^\s<>@]+\.[^\s<>@]+$/.test(value)||/^.+\s<[^\s<>@]+@[^\s<>@]+\.[^\s<>@]+>$/.test(value);}
function setRecipientFieldVisible(id,visible,focus=false){const field=document.querySelector(`[data-recipient-field="${id}"]`);if(!field)return;field.classList.toggle('hidden',!visible);if(focus&&visible)document.getElementById(id)?.focus();}
document.querySelectorAll('[data-recipient-toggle]').forEach(button=>button.onclick=()=>setRecipientFieldVisible(button.dataset.recipientToggle,true,true));
/* Спрашиваем по всем адресам поля, а не по одной строке ввода: завершённый адрес
   виден плашкой, а закрытое без вопроса поле оставляло его в письме - получатель,
   убранный с глаз, письмо всё равно получал. */
document.querySelectorAll('[data-recipient-hide]').forEach(button=>button.onclick=async()=>{const id=button.dataset.recipientHide;if(recipientFieldHasAddresses(id)&&!await confirmAction(L('Очистить адреса в этом поле?','Clear addresses in this field?')))return;clearRecipientField(id);setRecipientFieldVisible(id,false);scheduleDraftSave();});
/* Каждый сброс композера - новое письмо: вложение, дочитанное после этого,
   уже не наше и в новое письмо не попадает. */
let composerGeneration=0;
/* Ключ запроса отправки: повторное нажатие "Отправить" узнаётся по нему и
   второй отправки не создаёт (undo-send.md, S-053). Ключ относится к тому
   содержимому композера, с которым он создан: после правки письма и после
   открытия нового письма он сбрасывается, иначе ядро вернуло бы прежнюю
   операцию, а новое содержимое пропало бы вместе с очищенным композером. */
let composerRequestKey='';
let composerDeliveryReview=null;
let composerAttemptedRequestKey='';
let composerRetryGeneration=null;
let composerSavingGeneration=null;
let composerSchedulingGeneration=null;
/* The draft being sent from its reading pane: once the letter is queued, the
   draft has served its purpose. Every reset starts another letter. */
let draftBeingSent=null;
// True while the letter in the editor came from a letter without a text part of
// its own and nobody has typed into the body since.
let composerTextMissing=false;
// The account the From list shows for the letter in the editor. It is kept
// apart from the list: the list is rebuilt on every refresh of the data.
let composerFromAccount=null;
let composerSignatureBaseline=null;
let composerSignatureRequest=0;
window.rememberComposerFrom=()=>{composerFromAccount=Number(document.querySelector('.from-sel')?.value)||null;};
window.composerFromValue=()=>composerFromAccount==null?'':String(composerFromAccount);
function installedComposerSignature(body){
  return Array.from(body.children).find(child=>child.classList.contains('composer-signature'))??null;
}
function composerQuoteHeader(){
  return Array.from(compEditEl.children).find(child=>child.classList.contains('mail-quote-head'))??null;
}
function isUneditedComposerSignature(signature){
  return signature!==null&&signature.innerHTML===composerSignatureBaseline;
}
window.restoreComposerSignature=(unedited,kind)=>{
  const legacyReply=kind==null&&composerQuoteHeader()!==null;
  composerSignatureKind=kind==='reply'||legacyReply?'reply':'new';
  composerSignatureBaseline=unedited===true?installedComposerSignature(compEditEl)?.innerHTML??null:null;
};
function resetComposer(){document.getElementById('compCopySubmitted')?.classList.add('hidden');cancelDraftAutosave();composerGeneration++;composerRequestKey='';composerDeliveryReview=null;composerAttemptedRequestKey='';draftBeingSent=null;composerTextMissing=false;composerSignatureBaseline=null;composerSignatureKind='new';composerFromAccount=Number(document.querySelector('.from-sel')?.value)||null;['compTo','compCc','compBcc'].forEach(clearRecipientField);document.getElementById('compSubj').value='';setRecipientFieldVisible('compCc',false);setRecipientFieldVisible('compBcc',false);document.querySelectorAll('.recipient-suggestions').forEach(menu=>menu.classList.remove('open'));compEditEl.innerHTML='';composerAttachments=[];compAtt.innerHTML='';document.getElementById('composeStatus').textContent='';document.getElementById('composeStatus').dataset.kind='';document.getElementById('compSendAt').classList.add('hidden');}
const signatureCache=new Map();let composerSignatureKind='new';
async function accountSignatures(accountId,refresh=false){if(!refresh&&signatureCache.has(accountId))return signatureCache.get(accountId);const values=await window.tm.listSignatures(accountId);signatureCache.set(accountId,values);return values;}
async function applyComposerSignature(kind=composerSignatureKind){
  composerSignatureKind=kind;
  const request=++composerSignatureRequest;
  const previous=installedComposerSignature(compEditEl);
  if(previous&&!isUneditedComposerSignature(previous))return;
  previous?.remove();
  composerSignatureBaseline=null;
  const generation=composerGeneration;
  const accountId=Number(document.querySelector('.from-sel')?.value);
  if(!accountId)return;
  try{
    const signature=(await accountSignatures(accountId)).find(item=>item.kind===kind&&item.enabled&&item.body_html.trim());
    if(!signature||request!==composerSignatureRequest||generation!==composerGeneration||generation===handedOverGeneration||accountId!==Number(document.querySelector('.from-sel')?.value))return;
    const node=document.createElement('div');
    node.className='composer-signature';
    node.innerHTML=editorSafeHtml(signature.body_html);
    composerSignatureBaseline=node.innerHTML;
    const quote=composerQuoteHeader();
    if(quote)compEditEl.insertBefore(node,quote);
    else compEditEl.appendChild(node);
    scheduleDraftSave();
  }catch(error){console.error(error);}
}
async function openComposerForMessage(action){
  const message=activeMessage;
  if(!message||keepOpenComposer())return;
  // The letter of the command is the letter that goes to the editor. When the
  // command comes from the list menu of another letter, its full letter is read first.
  let full=activeFullMessage?.meta?.id===message.id?activeFullMessage:null;
  if(!full){
    const generation=composerGeneration;
    try{full=await window.tm.getMessage(message.id);}
    catch(error){full=null;}
    // Another letter took the editor while this one was being read.
    if(generation!==composerGeneration||keepOpenComposer())return;
  }
  resetComposer();
  // Отвечаем/пересылаем с того ящика, на который пришло письмо.
  const fromSel=document.querySelector('.from-sel');if(fromSel&&message.account_id&&[...fromSel.options].some(opt=>opt.value===String(message.account_id))){fromSel.value=String(message.account_id);window.rememberComposerFrom?.();}
  const reply=action!=='forward',from=full?.meta?.from?.email||message.from?.email||'',subject=message.subject||'',prefix=action==='forward'?'Fwd: ':'Re: ';document.getElementById('compTitle').textContent=action==='forward'?L('Переслать','Forward'):L('Ответить','Reply');document.getElementById('compSubj').value=new RegExp(`^${prefix}`,'i').test(subject)?subject:prefix+subject;if(reply&&from)setRecipients('compTo',[{name:full?.meta?.from?.name||'',email:from}]);if(action==='replyall'){const own=new Set(coreAccounts.map(account=>account.email.toLowerCase()));const others=[...(full?.meta?.to||[]),...(full?.meta?.cc||[])].filter(address=>address.email&&!own.has(address.email.toLowerCase())&&address.email.toLowerCase()!==from.toLowerCase());const seen=new Set();const uniq=others.filter(a=>{const k=a.email.toLowerCase();if(seen.has(k))return false;seen.add(k);return true;});setRecipients('compCc',uniq.map(a=>({name:a.name||'',email:a.email})));setRecipientFieldVisible('compCc',uniq.length>0);}const dateStr=message.date?new Date(message.date).toLocaleString(document.documentElement.lang):'';const bodyHtml=full?.body_html,bodyText=full?.body_text||message.preview||'';const quote=bodyHtml?editorSafeHtml(bodyHtml):escapeHtml(bodyText).replace(/\n/g,'<br>');const header=`${escapeHtml(dateStr)}${dateStr?', ':''}${escapeHtml(full?.meta?.from?.name||from)} &lt;${escapeHtml(from)}&gt;:`;compEditEl.innerHTML=`<p><br></p><div class="mail-quote-head" style="color:var(--text-3,#888)">${header}</div><blockquote style="margin:6px 0 0;padding:0 0 0 12px;border-left:2px solid var(--border,#ccc)">${quote}</blockquote>`;showView('composeView');await applyComposerSignature('reply');const range=document.createRange(),sel=window.getSelection();range.setStart(compEditEl.firstChild,0);range.collapse(true);sel.removeAllRanges();sel.addRange(range);compEditEl.focus();}
function contactAddresses(){const seen=new Set(),result=[];coreContacts.forEach(contact=>(contact.emails||[]).forEach(item=>{const email=String(item.email||'').trim(),key=email.toLocaleLowerCase();if(!email||seen.has(key))return;seen.add(key);result.push({name:contact.display_name||'',email});}));return result;}
/* Кандидаты подсказки получателей: ядро объединяет историю выбранного ящика с
   контактами и упорядочивает их по частоте и давности переписки
   (recipient-history.md, S-029 - S-031). До ответа ядра подсказка работает по
   одним контактам: отсутствие истории ей не мешает. */
let recipientCandidates=[];
let recipientCandidatesAccount=0;
async function loadRecipientCandidates(accountId){
  const id=Number(accountId)||0;
  if(!id||!window.tm?.recipientCandidates)return;
  try{
    recipientCandidates=await window.tm.recipientCandidates(id);
    recipientCandidatesAccount=id;
    // S-056: кэш ключей подсказки принадлежит прежнему набору кандидатов.
    composerContactKeysCache.invalidate();
  }catch(error){console.error(error);}
}
window.loadRecipientCandidates=loadRecipientCandidates;
function composerCandidates(){
  const accountId=Number(document.querySelector('.from-sel')?.value)||0;
  // S-041: до загрузки истории нового ящика подсказка показывает контакты, а не
  // чужую историю.
  if(accountId&&accountId!==recipientCandidatesAccount){
    loadRecipientCandidates(accountId);
    return contactAddresses();
  }
  return recipientCandidates.length?recipientCandidates:contactAddresses();
}
// Ключи транслитерации по адресу (S-012 person-search-translit.md): контакт
// пересчитывается при каждом вводе, поэтому кэш ведём по email, а не по ссылке
// на объект. Сбрасывается в reloadCoreData (mail.js) вместе с coreContacts.
const composerContactKeysCache=personSearch.createPersonSearchCache();
window.invalidateComposerContactCache=()=>composerContactKeysCache.invalidate();
function recipientToken(value){return String(value||'').split(/[;,]/).at(-1).trim();}
function chooseRecipient(input,contact){addRecipientEntry(input.id,recipientFormat({name:contact.name,email:contact.email}));input.value='';input.dispatchEvent(new Event('input',{bubbles:true}));input.focus();scheduleDraftSave();}
['compTo','compCc','compBcc'].forEach(id=>{const input=document.getElementById(id),menu=input.parentElement.querySelector('.recipient-suggestions');let active=-1;const render=()=>{const query=recipientToken(input.value),used=new Set([...recipientModel[id].map(entry=>entry.email.toLocaleLowerCase()),...splitAddresses(input.value).map(value=>(value.match(/<([^>]+)>/)?.[1]||value).trim().toLocaleLowerCase())]),matches=window.recipientHistoryModel.historySuggestions(composerCandidates(),query,used,contact=>composerContactKeysCache.get(contact.email.toLocaleLowerCase(),()=>`${contact.name} ${contact.email}`),personSearch);active=-1;menu.innerHTML='';matches.forEach((contact,index)=>{const option=document.createElement('button');option.type='button';option.className='recipient-option';option.innerHTML='<span></span><small></small>';option.querySelector('span').textContent=window.recipientHistoryModel.historyCandidateLabel(contact);const badge=window.recipientHistoryModel.historyCandidateBadge(contact,composerLang());option.querySelector('small').textContent=badge?`${contact.email} - ${badge}`:contact.email;option.onmousedown=event=>{event.preventDefault();chooseRecipient(input,contact);menu.classList.remove('open');};option.dataset.index=index;menu.appendChild(option);});menu.classList.toggle('open',matches.length>0);};input.addEventListener('input',render);input.addEventListener('focus',render);input.addEventListener('keydown',event=>{const options=[...menu.querySelectorAll('.recipient-option')];if((event.key===','||event.key===';')&&!(active>=0&&options.length)){event.preventDefault();commitRecipientInput(id);menu.classList.remove('open');render();return;}if(event.key==='Backspace'&&!input.value&&recipientModel[id].length){event.preventDefault();removeRecipientEntry(id,recipientModel[id].length-1);return;}if(!options.length){if(event.key==='Enter'&&input.value.trim()){event.preventDefault();commitRecipientInput(id);}return;}if(event.key==='ArrowDown'||event.key==='ArrowUp'){event.preventDefault();active=(active+(event.key==='ArrowDown'?1:-1)+options.length)%options.length;options.forEach((option,index)=>option.classList.toggle('active',index===active));options[active].scrollIntoView({block:'nearest'});}else if(event.key==='Enter'){event.preventDefault();if(active>=0)options[active].dispatchEvent(new MouseEvent('mousedown',{bubbles:true}));else{commitRecipientInput(id);menu.classList.remove('open');}}else if(event.key==='Escape')menu.classList.remove('open');});input.addEventListener('blur',()=>{if(input.value.trim())commitRecipientInput(id);});});
document.addEventListener('click',event=>{if(!event.target.closest('.recipient-input'))document.querySelectorAll('.recipient-suggestions').forEach(menu=>menu.classList.remove('open'));});
const syncActionWaiters=new Map();
function errorTranslations(){return typeof wizardText==='undefined'?undefined:wizardText;}
function waitForAccountSync(accountId,scope){
  if(accountId==null)return window.tm?.syncAccounts();
  const id=Number(accountId),key=`${scope||'mail'}:${id}`;
  const pending=syncActionWaiters.get(key);
  if(pending)return pending.promise;
  let waiter;
  const promise=new Promise((resolve,reject)=>{
    const timer=setTimeout(()=>{syncActionWaiters.delete(key);reject({kind:'timeout',account_id:id,message:'sync result timeout'});},120000);
    waiter={resolve,reject,timer};
  });
  syncActionWaiters.set(key,{...waiter,promise});
  const sync=scope==='auxiliary'?window.tm?.syncAuxiliaryAccounts:window.tm?.syncAccounts;
  Promise.resolve().then(()=>sync?.()).catch(error=>{
    if(syncActionWaiters.get(key)?.promise!==promise)return;
    clearTimeout(waiter.timer);syncActionWaiters.delete(key);waiter.reject(error);
  });
  return promise;
}
function settleSyncAction(state,scope,error){
  const key=`${scope}:${Number(state.account_id)}`,waiter=syncActionWaiters.get(key);
  if(!waiter)return;
  clearTimeout(waiter.timer);syncActionWaiters.delete(key);
  if(error)waiter.reject(error);
  else waiter.resolve(state);
}
function errorAction(presented,context={}){
  if(context.action)return context.action;
  const account=coreAccounts.find(item=>item.id===Number(presented.accountId));
  if(presented.action==='reconnect'||presented.action==='check_and_retry')return ()=>showAccountWizard(account?.email||context.email||'');
  if(presented.action==='retry'||presented.action==='wait')return context.retry||(()=>waitForAccountSync(presented.accountId,presented.syncScope||context.syncScope));
  if(presented.action==='settings')return ()=>{showView('settingsView');setSection('addacct');};
  return ()=>window.tm?.openDataDir();
}
/* ---------- журнал событий строки статуса ----------
   Уведомления, ошибки и действия не всплывают карточками, а пишутся в журнал:
   последняя актуальная запись видна в нижней строке окна, остальные открываются
   щелчком по ней (issue #120, specs/status-activity-log.md). Число записей и
   видимых строк - пределы limit_activity_log_entries и limit_activity_log_visible. */
const activityModel=window.activityLogModel;
let activityLog=activityModel.createLog();
let activityPanelOpen=false;
let activityTimer=null;
let activityHistory=[];
let activityHistoryLoading=false;
let activityHistoryGeneration=0;
let activityWrite=Promise.resolve();
const activitySession=`${Date.now()}-${Math.random().toString(36).slice(2)}`;
// Ключи пределов пишутся явно: проверка ядра ищет место применения каждого
// предела по имени KEYS.<ключ>.
function activityLimit(key){return key?window.limitsModel?.limitValue(key)??null:null;}
function activityTime(time,history=false){
  const date=new Date(time);
  const older=history&&date.toDateString()!==new Date().toDateString();
  return date.toLocaleString(composerLang()==='en'?'en-US':'ru-RU',{
    ...(older?{day:'numeric',month:'short'}:{}),hour:'2-digit',minute:'2-digit',
  });
}
function activityAccountsText(baseText,accounts,item){return window.errorPresentation.formatAccountErrorText(baseText,accounts,item.locale,item.translations);}
function activityRecordId(entry){
  return entry.kind==='imap_action_failed'?`imap-action-failed/${entry.accountId}`:`${activitySession}/${entry.id}`;
}
function recordActivity(entry){
  if(entry?.transient||!window.tm?.recordUiActivity)return;
  const record=entry?{
    id:activityRecordId(entry),time:entry.time,level:entry.level,kind:entry.kind||'notice',
    text:entry.text||'',details:entry.details||'',count:entry.count,actionStatus:entry.actionStatus||'',
  }:null;
  activityWrite=activityWrite.then(()=>window.tm.recordUiActivity(record)).catch(console.error);
}
function logActivity(item,time=Date.now()){
  const result=activityModel.addEntry(activityLog,item,time,activityLimit(window.limitsModel?.KEYS.activityLogEntries),activityAccountsText);
  const entry=result.entry;
  const previous=activityLog.entries.find(entry=>entry.id===result.id);
  activityLog=result.log;
  if(item.countRepeats!==false||previous?.time!==entry.time)recordActivity(entry);
  renderActivity();
  return result;
}
async function loadActivityHistory(){
  if(activityHistoryLoading||!window.tm?.readUiActivity)return;
  activityHistoryLoading=true;
  const generation=activityHistoryGeneration;
  try{
    await activityWrite;
    const history=await window.tm.readUiActivity(500);
    if(generation!==activityHistoryGeneration)return;
    activityHistory=(history||[]).filter(entry=>!activityModel.isObsoleteHistoryEntry(entry));
    renderActivityPanel();
  }catch(error){console.error(error);}
  finally{activityHistoryLoading=false;}
}
function activitySyncText(entry){
  if(!entry.syncScope||entry.activeSyncIds.length===entry.accountIds.length)return entry.text;
  const accounts=coreAccounts.filter(account=>entry.activeSyncIds.includes(Number(account.id)));
  return activityAccountsText(entry.baseText,accounts,entry);
}
function activityActionButton(entry,className){
  if(!entry.hasAction||(entry.actionUntil!=null&&Number(entry.actionUntil)<=Date.now()))return null;
  const button=document.createElement('button');button.type='button';button.className=className;
  button.textContent=entry.actionState==='pending'?wt('errorActionPending'):entry.actionLabel;
  button.disabled=!activityModel.actionAvailable(entry,Date.now());
  button.onclick=event=>{event?.stopPropagation?.();return runActivityAction(entry.id);};
  return button;
}
async function runActivityAction(id){
  const entry=activityLog.entries.find(item=>item.id===id);
  if(!entry||!activityModel.actionAvailable(entry,Date.now()))return;
  activityLog=activityModel.beginAction(activityLog,id,wt('errorActionPending'));renderActivity();
  const canRunTogether=entry.action==='retry'||entry.action==='wait';
  const activeIds=canRunTogether?entry.activeSyncIds:entry.activeSyncIds?.slice(0,1);
  const callbacks=entry.syncScope?activeIds.map(accountId=>errorAction({...entry,accountId})):entry.callbacks;
  try{
    const results=await Promise.allSettled(callbacks.map(callback=>Promise.resolve().then(callback)));
    const failure=results.find(result=>result.status==='rejected');
    if(failure)throw failure.reason;
    activityLog=activityModel.finishAction(activityLog,id,{ok:true,text:wt('errorActionSucceeded')},Date.now());
  }
  catch(error){activityLog=activityModel.finishAction(activityLog,id,{ok:false,item:errorToastItem(error,{connected:true})},Date.now());}
  const updated=activityLog.entries.find(entry=>entry.id===id);
  if(updated)recordActivity(updated);
  renderActivity();
}
// Перерисовка к ближайшему сроку: истекает окно отмены или наступает время,
// после которого действие "Повторить позже" становится доступным.
function scheduleActivityRefresh(){
  if(activityTimer){clearTimeout(activityTimer);activityTimer=null;}
  const now=Date.now();
  const deadlines=activityLog.entries.flatMap(entry=>[entry.actionUntil!=null?Number(entry.actionUntil):NaN,entry.action==='wait'&&entry.retryAt?Date.parse(entry.retryAt):NaN]).filter(time=>Number.isFinite(time)&&time>now);
  if(deadlines.length)activityTimer=setTimeout(renderActivity,Math.min(...deadlines)-now+50);
}
function renderActivityStatus(){
  const line=document.getElementById('statusbarText');if(!line)return;
  line.innerHTML='';
  document.getElementById('statusbar')?.classList.toggle('has-unseen-error',activityLog.unseenError);
  const progress=window.activityProgress;
  if(progress){line.dataset.level='progress';const text=document.createElement('span');text.className='statusbar-entry-text';text.textContent=progress;line.appendChild(text);return;}
  const entry=activityModel.latestEntry(activityLog);
  if(!entry){delete line.dataset.level;line.textContent=wt('activityLogTitle');return;}
  line.dataset.level=entry.level;
  const time=document.createElement('span');time.className='statusbar-entry-time';time.textContent=activityTime(entry.time);
  const text=document.createElement('span');text.className='statusbar-entry-text';text.textContent=activitySyncText(entry);
  line.append(time,text);
  if(entry.count>1){const count=document.createElement('span');count.className='activity-count';count.textContent=`x${entry.count}`;line.appendChild(count);}
  const button=activityActionButton(entry,'statusbar-entry-action');if(button)line.appendChild(button);
}
function renderActivityPanel(){
  const panel=document.getElementById('activityPanel');if(!panel)return;
  panel.classList.toggle('hidden',!activityPanelOpen);
  const rows=activityLimit(window.limitsModel?.KEYS.activityLogVisible);
  if(rows)panel.style.setProperty('--activity-rows',String(rows));
  const list=panel.querySelector('.activity-list');if(!list)return;
  // Список пересобирается и на каждом тике отсчёта отмены: раскрытые
  // подробности и прокрутка переносятся, иначе их нельзя было бы дочитать.
  const opened=new Set([...list.querySelectorAll('.activity-entry')].filter(row=>row.querySelector('details')?.open).map(row=>row.dataset.activityId));
  const scroll=list.scrollTop;
  list.innerHTML='';
  const capacity=activityLimit(window.limitsModel?.KEYS.activityLogEntries);
  const cutoff=new Date();
  cutoff.setUTCHours(0,0,0,0);
  cutoff.setUTCDate(cutoff.getUTCDate()-6);
  const liveIds=new Set(activityLog.entries.map(activityRecordId));
  // В старой истории у остановки IMAP ещё не было постоянного ID ящика.
  const imapTexts=new Set([...activityLog.entries,...activityHistory]
    .filter(entry=>entry.kind==='imap_action_failed'&&(entry.accountId!=null||entry.id.startsWith('imap-action-failed/')))
    .map(entry=>entry.text));
  const history=activityHistory.filter(entry=>{
    if(liveIds.has(entry.id))return false;
    if(entry.kind!=='imap_action_failed'||entry.id.startsWith('imap-action-failed/'))return true;
    if(imapTexts.has(entry.text))return false;
    imapTexts.add(entry.text);
    return true;
  });
  const entries=activityModel.limitEntries([...activityLog.entries,...history]
    .filter(entry=>entry.transient||entry.time>=cutoff.getTime()),capacity);
  if(!entries.length){const empty=document.createElement('div');empty.className='activity-empty';empty.textContent=wt('activityLogEmpty');list.appendChild(empty);return;}
  entries.forEach(entry=>{
    const row=document.createElement('div');row.className='activity-entry';row.dataset.level=entry.level;row.dataset.activityId=entry.id;
    const head=document.createElement('div');head.className='activity-entry-head';
    const time=document.createElement('span');time.className='activity-entry-time';time.textContent=activityTime(entry.time,true);
    const text=document.createElement('span');text.className='activity-entry-text';text.textContent=activitySyncText(entry);
    head.append(time,text);
    if(entry.count>1){const count=document.createElement('span');count.className='activity-count';count.textContent=`x${entry.count}`;head.appendChild(count);}
    const button=activityActionButton(entry,'activity-entry-action');if(button)head.appendChild(button);
    row.appendChild(head);
    if(entry.actionStatus){const status=document.createElement('div');status.className='activity-entry-status';status.textContent=entry.actionStatus;row.appendChild(status);}
    if(entry.details){const details=document.createElement('details');details.open=opened.has(entry.id);const summary=document.createElement('summary');summary.textContent=wt('errorDetails');const pre=document.createElement('pre');pre.textContent=entry.details;details.append(summary,pre);row.appendChild(details);}
    list.appendChild(row);
  });
  list.scrollTop=scroll;
}
function renderActivity(){
  const now=Date.now();
  const expired=activityLog.entries.filter(entry=>entry.actionUntil!=null&&entry.actionUntil<=now);
  for(const entry of expired){
    activityLog=activityModel.updateEntry(activityLog,entry.id,{actionUntil:null,hasAction:false});
  }
  const capacity=activityLimit(window.limitsModel?.KEYS.activityLogEntries);
  activityLog={...activityLog,entries:activityModel.limitEntries(activityLog.entries,capacity)};
  renderActivityStatus();renderActivityPanel();scheduleActivityRefresh();
  if(expired.length)void window.refreshUncertainSendActivity?.();
}
function setActivityPanel(open){activityPanelOpen=open;if(open){activityLog=activityModel.markSeen(activityLog);void loadActivityHistory();void window.refreshUncertainSendActivity?.();}document.getElementById('statusbarText')?.setAttribute('aria-expanded',String(open));renderActivity();}
window.renderActivityStatus=renderActivityStatus;
window.renderActivity=renderActivity;
window.logActivity=logActivity;
(function bindActivityPanel(){
  const line=document.getElementById('statusbarText'),panel=document.getElementById('activityPanel');
  if(!line||!panel)return;
  line.addEventListener('click',()=>setActivityPanel(!activityPanelOpen));
  // Только нажатие на самой строке: Enter на вложенной кнопке действия
  // должен выполнить действие, а не открыть журнал.
  line.addEventListener('keydown',event=>{if(event.target!==line)return;if(event.key==='Enter'||event.key===' '){event.preventDefault();setActivityPanel(!activityPanelOpen);}});
  panel.querySelector('.activity-close')?.addEventListener('click',()=>setActivityPanel(false));
  panel.querySelector('.activity-clear')?.addEventListener('click',()=>{
    activityHistoryGeneration++;activityHistory=[];
    activityLog=activityModel.clearLog(activityLog);recordActivity(null);renderActivity();
  });
  document.addEventListener('keydown',event=>{if(event.key==='Escape'&&activityPanelOpen)setActivityPanel(false);});
  // При открытии содержимое строки меняется в этом же событии. Его путь
  // сохраняет прежних родителей, даже если исходный узел уже снят.
  document.addEventListener('click',event=>{
    const path=event.composedPath();
    if(activityPanelOpen&&!path.includes(panel)&&!path.includes(line))setActivityPanel(false);
  });
  renderActivity();
})();
let activityStorageCheck=null;
function scheduleActivityStorageCheck(){
  if(activityStorageCheck!==null||!window.tm?.activityStorageReady)return;
  activityStorageCheck=setTimeout(async()=>{
    const entry=activityLog.entries.find(item=>item.kind==='storage_busy');
    try{
      if(entry&&await window.tm.activityStorageReady()&&activityLog.entries.includes(entry)){
        // Пока шла проверка, могла поступить более свежая ошибка хранилища.
        activityLog=activityModel.removeEntries(activityLog,item=>item===entry);
        renderActivity();
        void window.refreshUncertainSendActivity?.();
      }
    }catch(error){console.error(error);}
    finally{
      activityStorageCheck=null;
      if(activityLog.entries.some(item=>item.kind==='storage_busy'))scheduleActivityStorageCheck();
    }
  },5000);
}
function errorToastItem(error,context={}){
  const storageBusy=error?.kind==='storage_busy';
  const mailQueueBusy=error?.kind==='mail_queue_busy';
  const account=storageBusy?undefined:coreAccounts.find(item=>item.id===Number(error?.account_id));
  const translations=errorTranslations();
  const presented=window.errorPresentation.presentError(error,{locale:wizardLocale,translations,connected:context.connected,account});
  const accountId=storageBusy?null:presented.accountId;
  if(storageBusy)scheduleActivityStorageCheck();
  return {level:'error',kind:presented.kind,accountId,accounts:presented.accounts,baseText:presented.baseText,
    text:presented.text,details:presented.details,action:presented.action,actionLabel:presented.actionLabel,
    retryAt:presented.retryAt,hasAction:true,callback:errorAction(presented,context),groupByKind:accountId!=null&&!context.key,
    key:storageBusy?null:context.key,syncScope:storageBusy?undefined:context.syncScope,
    transient:storageBusy||mailQueueBusy||Boolean(context.syncScope||context.key),
    countRepeats:storageBusy||mailQueueBusy||context.key?false:undefined,
    locale:presented.locale,translations};
}
function showApiError(error,context={}){return logActivity(errorToastItem(error,context));}
window.reportManualRefreshActivity=function(key,failures,retry,finishedAt=Date.now(),errorKind){
  const items=failures.filter(failure=>failure.kind!=='mail_queue_busy'||
    finishedAt>=(syncOutcomes.get(`mail:${failure.account_id}`)??-Infinity))
    .map(failure=>errorToastItem(failure,{key,retry}));
  if(errorKind!=='mail_queue_busy'&&errorKind!=='storage_busy'){
    const kinds=new Set(items.map(item=>item.kind));
    activityLog=activityModel.removeEntries(activityLog,entry=>entry.key===key&&!kinds.has(entry.kind));
  }
  for(const item of items)logActivity(item,finishedAt);
  if(!items.length)renderActivity();
};
// Сообщение с действием - это отдельная операция со своим обработчиком: два
// переноса с одинаковым текстом дают две отмены, а не одну. Поэтому у него
// собственный ключ предмета, и склеиваются только сообщения без действия.
let activityActionSequence=0;
function showToast(message,actionLabel,action,actionUntil=null){if(message&&typeof message==='object')return showApiError(message);return logActivity({level:'info',kind:'notice',accountId:null,text:String(message||''),details:'',action:action?String(actionLabel||'action'):'',actionLabel,hasAction:Boolean(action),callback:action,actionUntil,key:action?`action-${++activityActionSequence}`:null});}
function showMoveUndoToast(text,queued,original=[]){
  const ids=queued?.operation_ids||[];
  const deadline=Date.parse(queued?.undo_until||'');
  if(!ids.length)return;
  showToast(text,L('Отменить','Undo'),()=>undoQueuedMove(ids,original),Number.isFinite(deadline)?deadline:null);
}
async function undoQueuedMove(ids,original){
  const result=await window.tm.undoMessageAction(ids);
  const cancelled=new Set(result?.cancelled_message_ids||[]);
  const restored=original.filter(message=>cancelled.has(message.id));
  const known=new Set(messages.map(message=>message.id));
  messages=messages.concat(restored.filter(message=>!known.has(message.id)));
  coreSmartRows.clear();
  applyListOptions(false);
  if(result?.cancelled)showToast(L('Перемещение отменено','Move undone'));
  refreshAfterLocalMailAction(original);
  if(!result?.processing&&!result?.completed&&!result?.failed)return;
  const detail=[];
  if(result.cancelled)detail.push(L(`Отменено: ${result.cancelled}.`,`Cancelled: ${result.cancelled}.`));
  if(result.processing)detail.push(L(`Перенос уже начался: ${result.processing}.`,`Moves already started: ${result.processing}.`));
  if(result.failed)detail.push(L(`Перенос не выполнен: ${result.failed}.`,`Moves failed: ${result.failed}.`));
  if(result.completed)detail.push(L('Перенос уже завершён. Откройте папку назначения и переместите письмо обратно.','The move has already finished. Open the destination and move the message back.'));
  throw new Error(detail.join(' '));
}
function refreshAfterLocalMailAction(original){
  const accountIds=[...new Set(original.map(message=>message.account_id).filter(id=>id!=null))];
  const refresh=window.reloadMailData?window.reloadMailData(accountIds):window.reloadCoreData?.();
  refresh?.catch(error=>showToast(error));
}
window.showApiError=showApiError;
// Одна беда одного ящика - одно сообщение: без этого при каждом проходе
// счётчик повторов рос до десятков, а нового человеку не сообщалось (issue #77).
const syncToastMemo={mail:{},auxiliary:{}};
const syncOutcomes=new Map();
function rememberSyncToast(scope,failure){
  const decision=window.errorPresentation.nextSyncToastMemo(syncToastMemo[scope],failure);
  syncToastMemo[scope]=decision.memo;
  return decision.show;
}
function activitySyncScope(scope){return scope==='auxiliary'||scope==='dav'?'auxiliary':'mail';}
window.handleImapReconciliation=function({account_id:accountId,pending,time,user_action_stopped:userActionStopped}){
  if(pending){
    const account=coreAccounts.find(item=>item.id===accountId);
    const label=account?.display_name||account?.email;
    if(userActionStopped){
      const message=L('Перенос или удаление письма остановлено. Обновите папку и проверьте письмо перед повтором.',
        'A move or deletion was stopped. Refresh the folder and check the message before retrying.');
      logActivity({kind:'imap_action_failed',level:'error',accountId,text:label?`${label}. ${message}`:message,countRepeats:false,historyOnly:true},time);
    }
    const message=L('Требуется сверка папок с сервером после изменения номеров писем.',
      'The folders need to be checked after the server changed message identifiers.');
    logActivity({kind:'imap_reconciliation',accountId,text:label?`${label}. ${message}`:message,transient:true,countRepeats:false},time);
    return;
  }
  activityLog=activityModel.resolveImapReconciliation(activityLog,accountId,time);
  renderActivity();
};
function currentSyncOutcomeTime(state,scope){
  const time=state[`${scope}_finished_at`]??Date.parse(state.attempted_at);
  const finishedAt=Number.isFinite(time)?time:Date.now();
  const key=`${scope}:${state.account_id}`;
  if((syncOutcomes.get(key)??-Infinity)>finishedAt)return null;
  if(state.account_id!=null)syncOutcomes.set(key,finishedAt);
  return finishedAt;
}
function resolveActivitySync(scope,state,finishedAt,unresolvedKinds){
  if(state.account_id==null)return;
  rememberSyncToast(scope,{account_id:state.account_id,status:'ready',unresolvedKinds});
  activityLog=activityModel.resolveSync(activityLog,state.account_id,scope,finishedAt,unresolvedKinds,
    state.all_mail_folders===true&&unresolvedKinds.size===0);
}
window.handleSyncState=function(state){
  if(!state)return;
  // Постоянное состояние (needs_reauth/last_sync_error) читается из аккаунта
  // после перезагрузки данных; переходные статусы "syncing"/"retrying" видны
  // раньше - сразу по этому событию, без ожидания truemail-data-changed
  // (mail-sync-visible-state.md, S-006, S-011).
  if(window.mailSyncIndicator?.isMailSyncScope(state.scope)){window.mailSyncTransient=window.mailSyncIndicator.nextMailSyncTransient(window.mailSyncTransient,state);window.refreshAccountSyncIndicator?.(state.account_id);}
  const info=document.getElementById('calSyncInfo');if(info&&['dav','auxiliary'].includes(state.scope)){if(state.status==='syncing')info.textContent=wizardLocale==='en'?'Syncing calendars, tasks and contacts…':'Синхронизация календарей, задач и контактов…';else if(state.status==='error')info.textContent=wizardLocale==='en'?'Calendar, tasks and contacts sync error':'Ошибка синхронизации календаря, задач и контактов';}
  if(state.status==='syncing')return;
  const scope=activitySyncScope(state.scope);
  const warnings=[];
  for(const warning of Array.isArray(state.warnings)?state.warnings:[]){
    if(typeof warning==='string'){showToast(warning);continue;}
    if(warning)warnings.push({...warning,sync_scope:warning.sync_scope||scope});
  }
  const failures=[...warnings];
  if(state.error_kind||['error','retrying'].includes(state.status)){
    failures.push({kind:state.error_kind,message:state.error_message||state.error,sync_scope:scope,
      retry_at:state.retry_at,server:state.server,response_code:state.response_code,attempted_at:state.attempted_at});
  }
  const completed=state.status==='ready'&&!state.error_kind&&!state.error
    ? state.scope==='all'
      ? [state.mail_synced?'mail':null,state.auxiliary_synced?'auxiliary':null].filter(Boolean)
      : [scope]
    : [];
  for(const completedScope of completed){
    const finishedAt=currentSyncOutcomeTime(state,completedScope);
    if(finishedAt===null)continue;
    const outstanding=failures.filter(failure=>activitySyncScope(failure.sync_scope)===completedScope);
    settleSyncAction(state,completedScope,outstanding[0]);
    resolveActivitySync(completedScope,state,finishedAt,new Set(outstanding.map(failure=>failure.kind)));
    if(state.scope==='all'&&completedScope==='mail'&&!outstanding.length&&Number.isFinite(state.mail_finished_at)){
      activityLog=activityModel.resolveImapReconciliation(activityLog,state.account_id,state.mail_finished_at);
    }
  }
  for(const failure of failures){
    failure.account_id=state.account_id;
    failure.retries_exhausted=state.retries_exhausted;
    const failedScope=activitySyncScope(failure.sync_scope);
    if(currentSyncOutcomeTime(state,failedScope)===null)continue;
    if(state.status!=='retrying'&&!completed.includes(failedScope))settleSyncAction(state,failedScope,failure);
    if(window.errorPresentation.shouldShowSyncToast(failure)&&rememberSyncToast(failedScope,failure)){
      showApiError(failure,{connected:true,syncScope:state.account_id==null?undefined:failedScope});
    }
  }
  if(completed.length)renderActivity();
};
async function performMessageActionForIds(action,ids){if(!ids.length){showToast(L('Сначала выберите письмо','Select a message first'));return;}
  ids=window.expandConversationIds?window.expandConversationIds(ids):ids;
  if(action==='trash'&&ids.length>10&&!await confirmAction(L(`Удалить ${ids.length} писем?`,`Delete ${ids.length} messages?`)))return;
  // S-012, S-013: перенос в корзину письма, уже лежащего в корзине, ничего не
  // делает и в безвозвратное удаление не превращается. Удаление навсегда
  // выбирается отдельным действием меню письма.
  if(action==='trash'){
    const messageFolder=id=>{const message=currentMessageRows.find(item=>item.id===id)||messages.find(item=>item.id===id);return coreFolders.find(folder=>folder.id===message?.folder_id);};
    if(ids.every(id=>messageFolder(id)?.role==='trash')){
      showToast(L('Письма уже в корзине. Чтобы стереть их без возврата, выберите "Удалить навсегда".','These messages are already in Trash. To erase them for good choose "Delete permanently".'));
      return;
    }
  }
  // S-013, S-048: безвозвратное удаление подтверждается отдельно и отмены не
  // имеет.
  if(action==='delete'){
    try{await window.tm?.checkPermanentDelete?.(ids);}catch(error){showToast(error?.message||error);return;}
  }
  if(action==='delete'){const hasActiveTask=ids.some(id=>(currentMessageRows.find(item=>item.id===id)||messages.find(item=>item.id===id))?.task_state==='active');const warning=hasActiveTask?L(`Удалить навсегда писем: ${ids.length}? Среди них есть невыполненное дело. Отмены не будет.`,`Delete ${ids.length} message(s) permanently? An unfinished task will be deleted. There is no undo.`):L(`Удалить навсегда писем: ${ids.length}? Отмены не будет.`,`Delete ${ids.length} message(s) permanently? There is no undo.`);if(!await confirmAction(warning))return;}
  // Запоминаем соседнее письмо, чтобы после действия перейти к нему, а не терять фокус.
  // The letter of the reading pane is remembered as well: an action on other
  // letters, such as an item of the list menu, does not take it off the screen.
  const shownId=window.paneLetter?.()?.id??null,shownAffected=shownId!==null&&ids.includes(shownId);
  let nextId=null;
  if(activeMessage&&ids.length===1&&shownAffected){const index=currentMessageRows.findIndex(message=>message.id===activeMessage.id);nextId=currentMessageRows[index+1]?.id??currentMessageRows[index-1]?.id??null;}
  const original=ids.map(id=>currentMessageRows.find(item=>item.id===id)||messages.find(item=>item.id===id)).filter(Boolean);
  try{const queued=await window.tm.messageAction(ids,action);selectedMessageIds.clear();
    const moved=queued?.message_ids||ids;
    // The letter shown now is looked at again: the user may have opened another one meanwhile.
    const shown=window.paneLetter?.()||null;
    if(shown&&!moved.includes(shown.id))activeMessage=shown;
    else{activeMessage=null;activeFullMessage=null;window.forgetShownLetter?.();}
    window.refreshToolbarForMessage?.();window.forgetMessages?.(moved);
    if(Array.isArray(queued?.message_ids))applyListOptions(false);
    refreshAfterLocalMailAction(original);
    if(nextId!=null&&(!shown||shown.id===shownId)){const message=messages.find(item=>item.id===nextId);if(message)showMessage(message);}
    if(action==='delete'){showToast(L('Письмо удаляется навсегда','The message is being deleted permanently'));return;}
    // Письмо, по которому уже стоит незавершённая операция увода, пропущено
    // ограничением очереди (S-005) - об этом честно говорим вместе с причиной.
    showSkippedMessages(queued);
    showMoveUndoToast(action==='archive'?L('Письмо перемещено в архив','Message moved to Archive'):action==='spam'?L('Письмо перемещено в спам','Message moved to Spam'):L('Письмо перемещено в корзину','Message moved to Trash'),queued,original);}catch(error){showToast(error);}}
window.performMessageActionForIds=performMessageActionForIds;
/* Пропуски называются причиной: занятое письмо, письмо с отказавшей операцией и
   письмо без единственной папки нужного типа - разные беды (S-005, S-006,
   S-046). */
function showSkippedMessages(queued){
  if(queued?.traits_at_risk)showToast(L(`У ${queued.traits_at_risk} писем нет единственного Message-ID. Сохранение дела и закрепления после переноса не гарантируется.`,`For ${queued.traits_at_risk} message(s), Message-ID is not unique. Task and pin preservation after moving is not guaranteed.`));
  if(!queued?.skipped)return;
  const parts=[];
  if(queued.skipped_busy)parts.push(L(`уже переносятся: ${queued.skipped_busy}`,`already being moved: ${queued.skipped_busy}`));
  if(queued.skipped_failed)parts.push(L(`ждут решения после отказа: ${queued.skipped_failed}`,`waiting for your decision after a failure: ${queued.skipped_failed}`));
  if(queued.skipped_missing)parts.push(L(`письма уже отсутствуют: ${queued.skipped_missing}`,`messages no longer available: ${queued.skipped_missing}`));
  if(queued.skipped_no_folder)parts.push(L(`нет единственной папки нужного типа: ${queued.skipped_no_folder}`,`no single folder of the required type: ${queued.skipped_no_folder}`));
  const reason=parts.length?` (${parts.join(', ')})`:'';
  showToast(L(`Пропущено писем: ${queued.skipped}${reason}`,`Messages skipped: ${queued.skipped}${reason}`));
}
window.showSkippedMessages=showSkippedMessages;
/* S-013: безвозвратное удаление - отдельное явно названное действие, а не
   следствие переноса в корзину. */
async function deleteMessagesForever(ids){
  return performMessageActionForIds('delete',ids);
}
window.deleteMessagesForever=deleteMessagesForever;
async function performMessageAction(action){const ids=selectedMessageIds.size?[...selectedMessageIds]:activeMessage?[activeMessage.id]:[];return performMessageActionForIds(action,ids);}
function selectAllCurrentMessages(){currentMessageRows.forEach(message=>{if(!message?.kind)selectedMessageIds.add(message.id);});updateSelectionUi();}
document.getElementById('bulkSelectAll').onclick=selectAllCurrentMessages;
document.getElementById('bulkClear').onclick=clearMessageSelection;
document.getElementById('bulkArchive').onclick=()=>performMessageAction('archive');
document.getElementById('bulkTrash').onclick=()=>performMessageAction('trash');
document.getElementById('bulkRead').onclick=async()=>{const ids=[...selectedMessageIds];if(!ids.length)return;try{await window.markMessagesSeen?.(ids.map(id=>messages.find(item=>item.id===id)).filter(Boolean),true);clearMessageSelection();await window.reloadCoreData();showToast(L('Письма отмечены прочитанными','Messages marked as read'));}catch(error){showToast(error);}};
function renderComposerAttachment(item){const el=document.createElement('span');el.className='att-mini';el.innerHTML='<i data-i="paperclip"></i><span class="att-name"></span><span class="csub"></span><span class="x">×</span>';el.querySelector('.att-name').textContent=item.filename;el.querySelector('.csub').textContent=formatBytes(item.size);renderIcons(el);el.querySelector('.x').onclick=()=>{composerAttachments=composerAttachments.filter(value=>value!==item);el.remove();scheduleDraftSave();};compAtt.appendChild(el);}
/* В общий предел входят вложения и встроенные картинки (S-007, S-018, S-038). */
let composerAttachmentSequence=0;
function attachmentForComposer({id,draft_file_id,filename,mime_type,size,base64,data}){
  const fileId=id||draft_file_id;
  const bytes=data instanceof Uint8Array?data:base64!==undefined?bytesFromBase64(base64):data?Uint8Array.from(data):null;
  return {id:fileId||'file-'+Date.now()+'-'+(++composerAttachmentSequence)+'-'+Math.random().toString(36).slice(2),
    filename,mime_type:mime_type||'application/octet-stream',size:bytes?.length??size,
    bytes,persisted:!bytes&&Boolean(fileId)};
}
function addComposerAttachment(item){
  const attachment=attachmentForComposer(item);
  ensureMessageFits(attachment.size,attachment.filename);
  composerAttachments.push(attachment);
  renderComposerAttachment(attachment);
  scheduleDraftSave();
}
function composerBodyImageSources(){return [...compEditEl.querySelectorAll('img')].map(img=>img.getAttribute('src')||'');}
function composerTotalBytes(){return composerBody.totalMessageBytes(composerAttachments.map(item=>item.size),composerBodyImageSources());}
function ensureMessageFits(size,filename){
  if(composerBody.fitsMessageLimit(composerTotalBytes(),size))return;
  throw new Error(L(`Не добавлено: ${filename} не помещается, всё письмо вместе не должно превышать ${formatBytes(composerBody.MAX_MESSAGE_BYTES)}`,`Not attached: ${filename} does not fit, the whole message together must stay under ${formatBytes(composerBody.MAX_MESSAGE_BYTES)}`));
}
async function addCompFile(file,generation=composerGeneration){
  if(generation!==composerGeneration)return;
  ensureMessageFits(file.size,file.name||'attachment');
  const data=new Uint8Array(await file.arrayBuffer());
  if(generation===composerGeneration)addComposerAttachment({filename:file.name||'attachment',mime_type:file.type,data});
}
/* Файл, переданный через меню "Отправить" проводника. */
async function addCompFilePath(path,generation=composerGeneration){
  if(generation!==composerGeneration)return;
  const prepared=await window.tm.stageLocalFile?.(path);
  const file=prepared?.draft_file_id?prepared:await window.tm.readLocalFile(path);
  if(generation!==composerGeneration)return;
  ensureMessageFits(file.size??decodedSize(file.base64),file.filename);
  addComposerAttachment(file);
}
/* Есть ли в композере что терять: открытое письмо или восстановленный при
   запуске черновик, который лежит в полях ещё до открытия composeView.
   Тело из одних картинок без текста тоже считается непустым (S-012). */
const composerVisibleElements=new Set(['IMG','HR','TABLE','LI']);
function composerHasDecoration(style){
  return styleDeclarations(style).some(declaration=>{
    const split=declaration.indexOf(':');
    if(split<0)return false;
    const property=declaration.slice(0,split).trim().toLowerCase();
    const value=declaration.slice(split+1).trim().toLowerCase();
    if(!value||/^(none|hidden|transparent|0(?:px|pt|em|rem)?)$/.test(value))return false;
    return property==='background-color'||/^border(?:-(?:top|right|bottom|left))?(?:-style)?$/.test(property);
  });
}
function composerHasStructuredBody(node){
  return Array.from(node.children).some(child=>
    composerVisibleElements.has(child.tagName.toUpperCase())
    || composerHasDecoration(child.getAttribute('style'))
    || composerHasStructuredBody(child));
}
function composerHasContent(){
  if(window.pendingComposerDraft)return true;
  if(composerAttachments.length)return true;
  if(['compTo','compCc','compBcc'].some(id=>recipientModel[id].length||document.getElementById(id).value.trim()))return true;
  if(document.getElementById('compSubj').value.trim())return true;
  const body=compEditEl.cloneNode(true);
  const signature=installedComposerSignature(body);
  if(isUneditedComposerSignature(signature))signature.remove();
  return Boolean(body.textContent.trim())||composerHasStructuredBody(body);
}
/* "Отправить -> truemail" в проводнике. Написанное не трогаем: сброс уничтожил
   бы и открытое письмо, и восстановленный черновик, а следующее автосохранение
   затёрло бы его в настройках - файлы просто добавляются к тому, что есть.
   Вызовы выстраиваем в цепочку, иначе два подряд события из проводника
   перемешают вложения и собьют друг другу композер. */
async function attachFilesToComposer(paths){
  const composing=document.getElementById('composeView')?.classList.contains('active');
  const keep=composing||composerHasContent();
  // Пока файлы ждали очереди, пользователь мог открыть письмо или ответ:
  // вложения ложатся туда, но молча это делать нельзя.
  if(composing)showToast(L('Файлы добавлены к открытому письму','Files added to the open message'));
  if(!keep){
    resetComposer();document.getElementById('compTitle').textContent=L('Новое письмо','New message');
    showView('composeView');
    await applyComposerSignature('new');
  }else if(!composing)showView('composeView');
  const generation=composerGeneration;
  for(const path of paths){
    if(generation!==composerGeneration)return;
    try{await addCompFilePath(path,generation);}catch(error){showToast(error);}
  }
  if(!composing)document.getElementById('compTo')?.focus();
}
/* Все добавления вложений идут одной очередью: параллельные вызовы считали бы
   общий размер по одному и тому же старому значению и вместе перебирали лимит,
   а два письма из проводника подряд сбивали бы друг другу композер. */
let attachChain=Promise.resolve();
/* Дождаться, пока очередь опустеет целиком: за время ожидания в неё могли
   добавить ещё файл, и хвост, взятый один раз, этого бы не учёл. */
async function settleAttachments(){let chain;do{chain=attachChain;try{await chain;}catch(_){}}while(chain!==attachChain);}
window.composeWithFiles=function(paths){
  attachChain=attachChain.then(()=>attachFilesToComposer(paths)).catch(console.error);
  return attachChain;
};
function queueCompFiles(files){
  // Поколение берём в момент выбора файлов, а не когда до них дойдёт очередь:
  // иначе второй файл дочитался бы уже в другое письмо.
  const generation=composerGeneration;
  for(const file of files)attachChain=attachChain.then(()=>addCompFile(file,generation)).catch(error=>showToast(error));
  return attachChain;
}
/* Файлы, брошенные в окно (S-015, S-016): то же поведение, что и у "Отправить"
   из проводника (attachFilesToComposer), но содержимое уже готовые File из
   данных переноса, а не путь на диске (S-026). */
async function attachDroppedFiles(files){
  const composing=document.getElementById('composeView')?.classList.contains('active');
  // S-019: письмо открываем, только когда есть чему в нём лечь - хотя бы один
  // файл должен помещаться в предел письма. Иначе пользователь получил бы
  // пустое новое письмо вместо одного сообщения об отказе.
  const fitting=composing?files:files.filter(file=>composerBody.fitsMessageLimit(composerTotalBytes(),file.size));
  if(!composing&&!fitting.length){
    files.forEach(file=>showToast(L(`Не добавлено: ${file.name||'файл'} не помещается, всё письмо вместе не должно превышать ${formatBytes(composerBody.MAX_MESSAGE_BYTES)}`,`Not attached: ${file.name||'file'} does not fit, the whole message together must stay under ${formatBytes(composerBody.MAX_MESSAGE_BYTES)}`)));
    return;
  }
  const keep=composing||composerHasContent();
  if(!keep){
    resetComposer();document.getElementById('compTitle').textContent=L('Новое письмо','New message');
    showView('composeView');
    await applyComposerSignature('new');
  }else if(!composing)showView('composeView');
  const generation=composerGeneration;
  let added=0;
  for(const file of files){
    if(generation!==composerGeneration)return;
    try{await addCompFile(file,generation);added++;}catch(error){showToast(error);}
  }
  // Сообщение после цикла, а не до него: раньше оно обещало добавление даже
  // тогда, когда все файлы отклонены по пределу.
  if(composing&&added)showToast(L('Файлы добавлены к открытому письму','Files added to the open message'));
  // Файл мог не прочитаться уже после того, как письмо открылось: молчать об
  // этом нельзя, иначе пустое новое письмо выглядит сбоем.
  if(!composing&&!added)showToast(L('Письмо открыто, но ни один файл не приложился','The message is open, but no file was attached'));
  if(!composing)document.getElementById('compTo')?.focus();
}
window.dropFilesToComposer=function(files){
  attachChain=attachChain.then(()=>attachDroppedFiles(files)).catch(console.error);
  return attachChain;
};
/* Разбор данных файлового переноса (S-013, S-019, S-023, S-026, S-027):
   содержимое файлов берём из dataTransfer, путь на диске интерфейсу не нужен
   и команда чтения файла по пути не вызывается. Папка в переносе отклоняется
   отдельным сообщением, остальные файлы приложить не мешает (S-019). */
function handleWindowFileDrop(dataTransfer){
  // S-044: до конца мастера настройки или без единого ящика композер не открыть.
  if(!window.tmComposerReady){
    showToast(L('Файлы не приложены: сначала завершите настройку программы','Files were not attached: finish the setup wizard first'));
    return;
  }
  const items=Array.from(dataTransfer?.items||[]).filter(item=>item&&item.kind==='file');
  let folderRejected=false;
  const files=[];
  for(const item of items){
    const entry=item.webkitGetAsEntry?item.webkitGetAsEntry():null;
    if(entry&&entry.isDirectory){folderRejected=true;continue;}
    const file=item.getAsFile();
    if(!file)continue;
    // Там, где признака каталога нет вовсе, папка приходит пустым файлом без
    // типа. Проверяем это только в таком случае: настоящий пустой файл иначе
    // получил бы отказ как папка.
    if(!entry&&!file.size&&!file.type){folderRejected=true;continue;}
    files.push(file);
  }
  if(folderRejected)showToast(L('Папка не приложена к письму: приложены только файлы','A folder was not attached: only files were attached'));
  if(!files.length)return;
  window.dropFilesToComposer(files);
}
/* Обработчики файлового переноса живут на уровне окна, а не области композера
   (S-013): при закрытом письме область скрыта, и события до неё не доходят.
   Подписка в фазе захвата и остановка события при файловом переносе (S-022,
   S-043) - иначе обработчики папок, календаря и перечня кнопок настроек,
   висящие на своих строках без проверки типа переноса, подсветят цель первыми.
   Перенос без Files в данных (внутренний перенос письма/события/строки
   настроек) обработчики окна пропускают дальше без изменений (S-014). */
window.addEventListener('dragover',e=>{
  // S-046: стандартное действие отменяем для любого переноса, включая ссылку
  // и текст из браузера. Без отмены именно здесь событие drop не возникает
  // вовсе, и окно уходит по брошенной ссылке вместо интерфейса программы.
  e.preventDefault();
  if(!composerBody.isFileTransfer(e.dataTransfer?.types))return;
  e.stopPropagation();
  // S-020, S-045: подсветка только пока написание письма открыто.
  if(document.getElementById('composeView')?.classList.contains('active'))composeEl.classList.add('dragover');
},true);
window.addEventListener('dragleave',e=>{
  if(!composerBody.isFileTransfer(e.dataTransfer?.types))return;
  e.stopPropagation();
  // relatedTarget пуст, когда перенос покинул окно целиком, а не просто перешёл
  // на соседний элемент страницы (S-021).
  if(!e.relatedTarget)composeEl.classList.remove('dragover');
},true);
window.addEventListener('drop',e=>{
  // S-046: чужая ссылка, текст или картинка со страницы браузера не должны
  // увести окно с интерфейса программы - отменяем стандартное действие всегда,
  // а не только для файлового переноса.
  e.preventDefault();
  if(!composerBody.isFileTransfer(e.dataTransfer?.types))return;
  e.stopPropagation();
  composeEl.classList.remove('dragover');
  handleWindowFileDrop(e.dataTransfer);
},true);
compEditEl.addEventListener('paste',e=>{
  const items=e.clipboardData&&e.clipboardData.items;
  if(!items)return;
  const {images,rejectedTypes}=composerBody.clipboardImageItems(items);
  if(!images.length&&!rejectedTypes.length)return;
  // S-001, S-004: буфер с картинкой вставляется картинкой, а не стандартной
  // вставкой текста и разметки того же буфера. Отменяем стандартную вставку и
  // когда поддерживаемых картинок нет: иначе редактор сам вставил бы картинку
  // неподдерживаемого типа в тело письма молча.
  e.preventDefault();
  rejectedTypes.forEach(type=>showToast(L(`Не вставлено: неподдерживаемый тип картинки (${type})`,`Not inserted: unsupported image type (${type})`)));
  if(!images.length)return;
  // Курсор, поколение композера и сами файлы берём в момент вставки, а не
  // когда до них дойдёт очередь (S-005, S-006, S-009): к этому моменту фокус
  // или письмо могли смениться, а элементы буфера вне своего события файл уже
  // не отдают.
  const generation=composerGeneration;
  const files=images.map(item=>item.getAsFile()).filter(Boolean);
  if(!files.length)return;
  const sel=window.getSelection();
  const range=sel&&sel.rangeCount&&compEditEl.contains(sel.anchorNode)?sel.getRangeAt(0).cloneRange():null;
  attachChain=attachChain.then(()=>insertClipboardImages(files,range,generation)).catch(console.error);
});
/* Читает содержимое картинки из буфера как строку data: (S-001): FileReader,
   а не Tauri API - файл уже есть в памяти, путь на диске не нужен. */
function fileToDataUrl(file){
  return new Promise((resolve,reject)=>{
    const reader=new FileReader();
    reader.onload=()=>resolve(String(reader.result||''));
    reader.onerror=()=>reject(reader.error||new Error('read failed'));
    reader.readAsDataURL(file);
  });
}
/* Вставка в Range с возвратом позиции сразу после вставленного узла - следующая
   картинка той же вставки встаёт сразу за предыдущей, а не поверх неё (S-003). */
/* Вставляем через тот же механизм, каким вставляет сам редактор: тогда
   картинку снимает обычная отмена (Ctrl+Z), как любую другую правку текста.
   Выделение перед этим возвращаем на сохранённое место: пока картинка
   читалась, фокус мог уйти в другое поле. */
function insertImageAtRange(range,html){
  const target=range||defaultInsertRange();
  compEditEl.focus();
  const sel=window.getSelection();
  sel.removeAllRanges();sel.addRange(target);
  document.execCommand('insertHTML',false,html);
  const after=sel.rangeCount?sel.getRangeAt(0).cloneRange():defaultInsertRange();
  after.collapse(false);
  return after;
}
/* Курсора в теле письма может не быть (например, только что открыто новое
   письмо и поле тела ещё не в фокусе) - вставляем в конец тела (S-006: для
   пустого тела конец совпадает с началом). */
function defaultInsertRange(){
  const r=document.createRange();r.selectNodeContents(compEditEl);r.collapse(false);return r;
}
async function insertClipboardImages(files,initialRange,generation){
  if(generation!==composerGeneration)return;
  let range=initialRange,inserted=false;
  for(const file of files){
    if(generation!==composerGeneration)return;
    let dataUrl;
    try{dataUrl=await fileToDataUrl(file);}catch(error){showToast(error);continue;}
    if(generation!==composerGeneration)return;
    const parsed=composerBody.parseDataUrl(dataUrl);
    if(!parsed)continue; // тип не разобрался как поддерживаемая картинка - пропускаем без сообщения, отбор уже прошёл clipboardImageItems
    if(!composerBody.fitsMessageLimit(composerTotalBytes(),parsed.byteLength)){
      // S-007, S-003: эта картинка не вставляется, следующие проверяются на общих основаниях.
      showToast(L(`Не вставлено: картинка не помещается, всё письмо вместе не должно превышать ${formatBytes(composerBody.MAX_MESSAGE_BYTES)}`,`Not inserted: the image does not fit, the whole message together must stay under ${formatBytes(composerBody.MAX_MESSAGE_BYTES)}`));
      continue;
    }
    range=insertImageAtRange(range,composerBody.buildImageTag(parsed.mimeType,dataUrl.slice(dataUrl.indexOf(',')+1)));
    inserted=true;
  }
  // S-010: сохранение черновика запускается сразу после вставки, не дожидаясь
  // следующего нажатия клавиши - программная вставка события ввода не порождает.
  if(inserted)scheduleDraftSave();
}
document.getElementById('compAttach').onclick=()=>document.getElementById('compFile').click();
document.getElementById('compFile').onchange=e=>{queueCompFiles([...e.target.files||[]]);e.target.value='';};
async function openTemplateDialog(){const accountId=Number(document.querySelector('.from-sel')?.value);if(!accountId){showToast(L('Сначала выберите аккаунт','Select an account first'));return;}const overlay=document.createElement('div');overlay.className='overlay open';overlay.innerHTML=`<div class="modal template-modal"><div class="mh"><i data-i="edit"></i><h3>${L('Шаблоны писем','Message templates')}</h3><button class="iconbtn x" type="button"><i data-i="close"></i></button></div><div class="mb"><div class="template-list"></div><div class="template-empty"></div></div><div class="mf"><button class="btn template-save">${L('Сохранить текущее письмо как шаблон','Save current message as template')}</button><span class="sp"></span><button class="btn template-close">${L('Закрыть','Close')}</button></div></div>`;document.body.appendChild(overlay);renderIcons(overlay);const close=()=>overlay.remove();overlay.querySelectorAll('.x,.template-close').forEach(button=>button.onclick=close);overlay.onclick=event=>{if(event.target===overlay)close();};
  const render=async()=>{const values=await window.tm.listMessageTemplates(accountId),list=overlay.querySelector('.template-list'),empty=overlay.querySelector('.template-empty');list.innerHTML='';empty.textContent=values.length?'':L('Шаблонов пока нет.','No templates yet.');values.forEach(template=>{const row=document.createElement('div');row.className='template-row';const text=document.createElement('div');text.className='grow';const name=document.createElement('div');name.className='t';name.textContent=template.name;const subject=document.createElement('div');subject.className='d';subject.textContent=template.subject||L('Без темы','No subject');text.append(name,subject);const apply=document.createElement('button');apply.className='btn sm';apply.textContent=L('Вставить','Apply');apply.onclick=async()=>{
      document.getElementById('compSubj').value=template.subject||'';
      composerTextMissing=false;
      compEditEl.innerHTML=editorSafeHtml(template.body_html);
      await applyComposerSignature(composerSignatureKind);
      scheduleDraftSave();
      close();
    };const remove=document.createElement('button');remove.className='iconbtn';remove.title=L('Удалить шаблон','Delete template');remove.innerHTML=ic.trash;remove.onclick=async()=>{if(!await confirmAction(L(`Удалить шаблон «${template.name}»?`,`Delete template "${template.name}"?`)))return;await window.tm.deleteMessageTemplate(template.id,accountId);await render();};row.append(text,apply,remove);list.appendChild(row);});};
  overlay.querySelector('.template-save').onclick=async()=>{const name=prompt(L('Название шаблона','Template name'),document.getElementById('compSubj').value.trim());if(!name?.trim())return;const body=compEditEl.cloneNode(true);const signature=installedComposerSignature(body);if(signature){if(isUneditedComposerSignature(signature))signature.remove();else signature.classList.remove('composer-signature');}try{await window.tm.saveMessageTemplate({id:null,accountId,name:name.trim(),subject:document.getElementById('compSubj').value,bodyHtml:body.innerHTML});await render();showToast(L('Шаблон сохранён','Template saved'));}catch(error){showToast(error);}};try{await render();}catch(error){close();showToast(error);}}
document.getElementById('compTemplates').onclick=openTemplateDialog;
document.querySelectorAll('[data-format]').forEach(button=>button.onclick=()=>{compEditEl.focus();document.execCommand(button.dataset.format,false);scheduleDraftSave();});
/* вставка ссылки через кастомную модалку: текст + URL, по центру, с сохранением выделения */
let savedLinkRange=null;
function openLinkDialog(){
  const sel=window.getSelection();savedLinkRange=sel&&sel.rangeCount?sel.getRangeAt(0).cloneRange():null;
  const selectedText=savedLinkRange?savedLinkRange.toString():'';
  const overlay=document.getElementById('linkOverlay'),textEl=document.getElementById('linkText'),hrefEl=document.getElementById('linkHref');
  textEl.value=selectedText;hrefEl.value='';
  overlay.classList.add('open');
  (selectedText?hrefEl:textEl).focus();
}
function closeLinkDialog(){document.getElementById('linkOverlay').classList.remove('open');}
function applyLinkDialog(){
  const textEl=document.getElementById('linkText'),hrefEl=document.getElementById('linkHref');
  const address=hrefEl.value.trim();if(!address){hrefEl.focus();return;}
  const absolute=/^[a-z][a-z0-9+.-]*:/i.test(address)||address.startsWith('//')?address:`https://${address}`;
  const href=mailWebUrl(absolute)?.href||safeMailto(absolute);
  if(!href){showToast(L('Введите корректную веб-ссылку или почтовый адрес с mailto.','Enter a valid web URL or mailto address.'));hrefEl.focus();return;}
  const text=(textEl.value.trim()||address);
  compEditEl.focus();
  const sel=window.getSelection();sel.removeAllRanges();
  if(savedLinkRange)sel.addRange(savedLinkRange);
  const anchor=document.createElement('a');anchor.href=href;anchor.textContent=text;
  if(savedLinkRange&&!savedLinkRange.collapsed){savedLinkRange.deleteContents();savedLinkRange.insertNode(anchor);}
  else if(savedLinkRange){savedLinkRange.insertNode(anchor);}
  else{compEditEl.appendChild(anchor);}
  const after=document.createRange();after.setStartAfter(anchor);after.collapse(true);sel.removeAllRanges();sel.addRange(after);
  savedLinkRange=null;closeLinkDialog();scheduleDraftSave();
}
document.getElementById('compLink').onclick=openLinkDialog;
document.getElementById('linkClose').onclick=closeLinkDialog;
document.getElementById('linkCancel').onclick=closeLinkDialog;
document.getElementById('linkApply').onclick=applyLinkDialog;
document.getElementById('linkOverlay').addEventListener('click',e=>{if(e.target.id==='linkOverlay')closeLinkDialog();});
document.getElementById('linkHref').addEventListener('keydown',e=>{if(e.key==='Enter'){e.preventDefault();applyLinkDialog();}});
let draftSaveTimer=null,draftSaveChain=Promise.resolve();
let storedComposerDraft=null;
function cancelDraftAutosave(){clearTimeout(draftSaveTimer);draftSaveTimer=null;}
function typedAddresses(id){return [...recipientModel[id],...splitAddresses(document.getElementById(id).value).map(email=>({name:'',email}))];}
function editorRequestKey(){
  if(!composerRequestKey)composerRequestKey=`send-${Date.now()}-${Math.random().toString(16).slice(2)}`;
  return composerRequestKey;
}
window.restoreComposerRequestKey=(key,review,attempted,scheduled,pendingSchedule,accountId)=>{
  storedComposerDraft={accountId,requestKey:key};
  composerRequestKey=typeof key==='string'&&key.startsWith('send-')?key:'';
  composerAttemptedRequestKey=attempted===true?composerRequestKey:'';
  composerDeliveryReview=composerHasContent()?(scheduled===true?'scheduled':review===true?'removed':pendingSchedule===true?'pending_schedule':null):null;
  if(composerDeliveryReview)showSubmittedEditorNotice();
};
function draftPayload(){const key=editorRequestKey();return {request_key:key,send_attempted:composerAttemptedRequestKey===key,needs_delivery_review:composerDeliveryReview==='removed',scheduled_prior_version:composerDeliveryReview==='scheduled',schedule_result_pending:composerSchedulingGeneration===composerGeneration||composerDeliveryReview==='pending_schedule',signature_unedited:isUneditedComposerSignature(installedComposerSignature(compEditEl)),signature_kind:composerSignatureKind,account_id:+document.querySelector('.from-sel').value||coreAccounts[0]?.id||0,to:typedAddresses('compTo'),cc:typedAddresses('compCc'),bcc:typedAddresses('compBcc'),subject:document.getElementById('compSubj').value,body_html:compEditEl.innerHTML,body_text:composerTextMissing?'':compEditEl.innerText,draft_message_id:draftBeingSent,text_missing:composerTextMissing};}
function writeDraft(draft,attachments=[]){
  const saved=draftSaveChain.then(async()=>{
    if(!window.tm?.setSetting)return;
    if(!draft){
      await window.tm.setSetting('composer_draft','');
      storedComposerDraft=null;
    }else{
      draft.attachments=attachments.map(item=>{
        const file={id:item.id,filename:item.filename,mime_type:item.mime_type,size:item.size};
        return item.persisted?file:{...file,base64:encodeComposerAttachment(item)};
      });
      // Если ответ записи потерялся, черновик всё равно мог попасть в хранилище.
      storedComposerDraft={accountId:draft.account_id,requestKey:draft.request_key};
      await window.tm.setSetting('composer_draft',JSON.stringify(draft));
      for(const item of attachments){item.persisted=true;item.bytes=null;}
    }
  });
  draftSaveChain=saved.catch(()=>{});
  return saved;
}
function scheduleDraftSave(){
  // После принятия отложенной отправки редактор ещё виден для показа итога.
  // Изменения в нём относятся к следующей версии и отменяют отложенную очистку.
  if(composerGeneration===handedOverGeneration){
    handedOverGeneration=null;
    composerDeliveryReview='scheduled';
    showSubmittedEditorNotice();
  }
  // S-053: письмо изменилось - прежний ключ запроса к нему уже не относится.
  composerRequestKey='';
  cancelDraftAutosave();
  draftSaveTimer=setTimeout(()=>saveDraftNow().catch(error=>showToast(error)),500);
}
/* Дождаться записи перед удалением единственной долговечной копии письма
   (S-003, S-042). */
async function saveDraftNow(){
  cancelDraftAutosave();
  const generation=composerGeneration;
  if(!composerHasContent()){
    await saveClearedComposerDraft(generation);
    return;
  }
  await writeDraft(draftPayload(),[...composerAttachments]);
}
let composerFlushes=0;
async function saveClearedComposerDraft(generation){
  cancelDraftAutosave();
  await draftSaveChain;
  if(generation===composerGeneration&&!composerHasContent()&&storedComposerDraft)await writeDraft(null);
}
window.flushComposerDraft=async()=>{
  composerFlushes++;
  try{
    await attachChain;
    await pendingComposerHandoff?.catch(()=>{});
    if(window.pendingComposerDraft){await draftSaveChain;return;}
    if(composerGeneration!==handedOverGeneration&&composerHasContent()){
      await saveDraftNow();
    }else if(!composerHasContent()){
      await saveClearedComposerDraft(composerGeneration);
    }else{
      await draftSaveChain;
    }
  }finally{
    composerFlushes--;
  }
};
composerFieldIds.forEach(id=>document.getElementById(id).addEventListener('input',scheduleDraftSave));compEditEl.addEventListener('input',scheduleDraftSave);
compEditEl.addEventListener('input',()=>{composerTextMissing=false;});
function composerRequest(){const draft=draftPayload(),to=recipientFieldAddresses('compTo'),cc=recipientFieldAddresses('compCc'),bcc=recipientFieldAddresses('compBcc'),invalid=[...to,...cc,...bcc].find(address=>!validAddress(address));if(!to.length&&!cc.length&&!bcc.length)throw new Error(L('Укажите хотя бы одного получателя','Add at least one recipient'));if(invalid)throw new Error(L(`Некорректный адрес: ${invalid}`,`Invalid address: ${invalid}`));return {account_id:draft.account_id,to,cc,bcc,subject:draft.subject,signature_kind:draft.signature_kind,body_text:draft.body_text,body_html:draft.body_html,attachments:composerAttachments.map(item=>({
  filename:item.filename,mime_type:item.mime_type,...(item.persisted?{draft_file_id:item.id}:{base64:encodeComposerAttachment(item)})
}))};}
function composerLang(){return wizardLocale==='en'?'en':'ru';}
/* Карточка окна отмены с обратным отсчётом (S-017, S-018). Срок карточки
   определяет срок отмены, а не общий срок исчезновения карточек. */
function showUndoSendCard(queued,request){
  const lang=composerLang();
  const seconds=window.outboxModel.remainingUndoSeconds(queued.cancel_until,Date.now());
  if(!window.outboxModel.showsUndoAction({...queued,origin:'ordinary'},Date.now())){
    // S-019: при нулевом окне отмены действия "Отменить" нет вовсе.
    showToast(L('Письмо принято, отправка началась','The message is accepted and is being sent'));
    return;
  }
  const item={kind:'notice',accountId:null,
    text:window.outboxModel.undoCardText(request,seconds,lang),
    details:'',action:'undo',actionLabel:L('Отменить','Cancel'),hasAction:true,
    callback:async()=>{
      const outcome=await window.tm.cancelSend(queued.account_id,queued.operation_id);
      showToast(window.outboxModel.cancelOutcomeText(outcome,composerLang()));
      if(outcome==='cancelled')await restoreCancelledSend(queued.account_id,queued.operation_id);
    }};
  // Срок - сам cancel_until очереди, а не округлённый отсчёт: иначе кнопка
  // жила бы до секунды дольше настоящего окна отмены. Ключ операции не даёт
  // склеить две отправки с одинаковым текстом в одну отмену.
  const until=window.outboxModel.parseQueueTime(queued.cancel_until);
  item.actionUntil=Number.isFinite(until)?until:Date.now()+seconds*1000;
  item.key=`send-${queued.account_id}-${queued.operation_id}`;
  const entryId=logActivity(item).id;
  const timer=setInterval(()=>{
    const entry=activityLog.entries.find(value=>value.id===entryId);
    const left=window.outboxModel.remainingUndoSeconds(queued.cancel_until,Date.now());
    if(!entry||entry.actionState){clearInterval(timer);return;}
    if(left<=0){
      // Окно отмены вышло: запись остаётся в журнале историей, без действия.
      clearInterval(timer);
      activityLog=activityModel.updateEntry(activityLog,entryId,{text:L('Письмо передано на отправку','The message was handed over for sending'),hasAction:false});
      renderActivity();
      return;
    }
    activityLog=activityModel.updateEntry(activityLog,entryId,{text:window.outboxModel.undoCardText(request,left,composerLang())});
    renderActivity();
  },1000);
}
/* Возврат отменённого письма в композер целиком: адресаты, тема, оформленное
   тело и все вложения (S-040, S-041). */
async function restoreCancelledSend(accountId,operationId){
  const generation=composerGeneration;
  const editorAvailable=()=>{
    if(generation===composerGeneration&&!composerHasContent())return true;
    showToast(L('В редакторе открыто другое письмо. Отменённое ждёт в разделе "Исходящие".',
      'The composer holds another message. The cancelled one waits in Outbox.'));
    return false;
  };
  if(!editorAvailable())return;
  try{
    const message=await window.tm.openCancelledSend(accountId,operationId);
    if(!editorAvailable())return;
    applyCancelledSendToComposer(message);
    // S-003, S-042: операция очереди - единственная долговечная копия письма.
    // Она удаляется только после подтверждённой записи черновика, иначе отказ
    // записи или закрытие программы в этот миг потеряли бы письмо целиком.
    await saveDraftNow();
    await window.tm.deleteSend(accountId,operationId);
    showView('composeView');
  }catch(error){showToast(error);}
}
function applyCancelledSendToComposer(message){
  const draft=window.outboxModel.composerDraftFromCancelled(message);
  applyDraftToComposer({...draft,body_html:draft.body_html||escapeHtml(draft.body_text).replace(/\n/g,'<br>')});
  scheduleDraftSave();
}
window.restoreCancelledSend=restoreCancelledSend;
/* Состояние очереди отправки при запуске программы (S-034 - S-036). */
async function restoreUndoWindows(){
  if(!window.tm?.startupSendState)return;
  const state=await window.tm.startupSendState();
  const lang=composerLang();
  if(state.draft_cleanup_warnings>0)showDraftCleanupWarning();
  (state.pending||[]).forEach(queued=>{
    // Тема и адресаты ожидающего письма в список не передаются: карточка
    // показывает то, что уже известно очереди.
    const entry=(outboxEntriesForCard||[]).find(item=>item.id===queued.operation_id);
    showUndoSendCard({...queued,origin:'ordinary'},{subject:entry?.subject||'',to:entry?.to||[]});
  });
  if(state.expired>0)showToast(window.outboxModel.expiredWindowsText(state.expired,lang));
}
let uncertainSendRead=0;
window.refreshUncertainSendActivity=async()=>{
  if(!window.tm?.uncertainSendCounts)return;
  const read=++uncertainSendRead;
  let counts;
  try{counts=await window.tm.uncertainSendCounts();}
  catch(error){
    if(read===uncertainSendRead&&error?.kind==='storage_busy')showApiError(error);
    else console.error(error);
    return;
  }
  if(read!==uncertainSendRead||!counts)return;
  const {send,sent_copy:sentCopy}=counts;
  const kind='send_uncertain';
  const current=activityLog.entries.find(entry=>entry.kind===kind);
  if(!send&&!sentCopy){
    if(current){activityLog=activityModel.removeEntries(activityLog,entry=>entry===current);renderActivity();}
    return;
  }
  const notices=[];
  if(send)notices.push(L(`Итог отправки неизвестен. Писем: ${send}.`,`Sending outcome unknown. Messages: ${send}.`));
  if(sentCopy)notices.push(L(`Сохранение копии не подтверждено. Писем: ${sentCopy}.`,
    `Saving a sent copy was not confirmed. Messages: ${sentCopy}.`));
  notices.push(L('Перед повтором проверьте папку "Отправленные".','Check Sent before retrying.'));
  const text=notices.join(' ');
  if(current?.text===text)return;
  logActivity({kind,text,action:'open_outbox',actionLabel:L('Открыть исходящие','Open Outbox'),
    hasAction:true,transient:true,countRepeats:false,callback:()=>{
      const accounts=document.getElementById('outboxAccount');
      if(accounts)accounts.value='';
      setActivityPanel(false);
      showView('settingsView');setSection('outbox');
      return window.reloadQueueSections?.();
    }});
};
/* Список очереди, прочитанный разделом "Исходящие": карточка окна отмены берёт
   из него тему и адресатов восстановленного письма. */
let outboxEntriesForCard=[];
window.setOutboxEntriesForCard=entries=>{outboxEntriesForCard=entries||[];};
window.restoreUndoWindows=restoreUndoWindows;
/* A draft goes out by the same queue as any letter from the editor, so address
   checks, the size limit and the undo window stay the same
   (draft-message-actions.md). One click never touches the editor: the letter is
   read into a snapshot first, and the editor opens only when the user has to
   finish the letter. */
function bytesFromBase64(base64){
  if(typeof Uint8Array.fromBase64==='function')return Uint8Array.fromBase64(base64);
  const binary=atob(base64),bytes=new Uint8Array(binary.length);
  for(let i=0;i<binary.length;i++)bytes[i]=binary.charCodeAt(i);
  return bytes;
}
function encodeComposerAttachment(item){
  const {bytes}=item;
  if(!bytes)throw new Error(L(
    'Содержимое вложения недоступно. Удалите вложение и прикрепите файл заново: '+item.filename,
    'Attachment contents are unavailable. Remove and attach the file again: '+item.filename));
  if(typeof bytes.toBase64==='function')return bytes.toBase64();
  const blocks=[];
  for(let offset=0;offset<bytes.length;offset+=24576){
    blocks.push(btoa(String.fromCharCode(...bytes.subarray(offset,offset+24576))));
  }
  return blocks.join('');
}
// The size of what a base64 text carries, without its padding.
function decodedSize(base64){const padding=base64.endsWith('==')?2:base64.endsWith('=')?1:0;return Math.floor(base64.length*3/4)-padding;}
// Parses letter markup into an inert tree: while it is there, nothing in it
// loads or runs. The test window has no template content and keeps the nodes.
function parseInert(html){
  const template=document.createElement('template');
  template.innerHTML=String(html||'');
  return template.content||template;
}
function inertHtml(root){
  const host=document.createElement('div');
  // Text nodes of the top level are part of the letter as much as elements.
  for(const node of [...(root.childNodes||[])])host.appendChild(node);
  return host.innerHTML;
}
// Sources of the pictures inside a letter body, without the document.
function htmlImageSources(html){
  const sources=[];
  (function walk(node){for(const child of [...(node.children||[])]){
    if(String(child.tagName).toUpperCase()==='IMG')sources.push(child.getAttribute('src')||'');
    walk(child);
  }})(parseInert(html));
  return sources;
}
// What has no place in an editable letter body that comes from a letter.
const EDITOR_DROP_TAGS=new Set(['SCRIPT','STYLE','LINK','META','BASE','TITLE','IFRAME','FRAME','FRAMESET','OBJECT','EMBED','APPLET','INPUT','TEXTAREA','SELECT','OPTION','TEMPLATE','NOSCRIPT','VIDEO','AUDIO','SOURCE','TRACK','CANVAS','SVG','MATH']);
// The shells whose content is ordinary text of the letter: the shell goes, the content stays.
const EDITOR_UNWRAP_TAGS=new Set(['FORM','FIELDSET','LABEL','DIALOG','OUTPUT','DETAILS','SUMMARY','BUTTON']);
const EDITOR_DROP_ATTRIBUTES=new Set(['srcdoc','srcset','formaction','action','background','poster','ping','id','contenteditable','tabindex','autofocus','accesskey','draggable','is','slot']);
// Classes of the editor itself stay: a letter returned from the queue keeps the place of its signature.
const EDITOR_OWN_CLASSES=new Set(['composer-signature','mail-quote-head']);
// Styles of the letter that stay in the editor: the look of the text, of its
// frame and of the space around it. Everything else goes, above all what can
// name an outside picture or lay the body over the program.
const EDITOR_STYLE_PROPERTIES=new Set(['background-color','border','border-bottom','border-bottom-color','border-bottom-left-radius','border-bottom-right-radius','border-bottom-style','border-bottom-width','border-collapse','border-color','border-left','border-left-color','border-left-style','border-left-width','border-radius','border-right','border-right-color','border-right-style','border-right-width','border-spacing','border-style','border-top','border-top-color','border-top-left-radius','border-top-right-radius','border-top-style','border-top-width','border-width','caption-side','color','direction','empty-cells','font','font-family','font-size','font-style','font-variant','font-weight','hyphens','letter-spacing','line-height','list-style-position','list-style-type','margin','margin-bottom','margin-left','margin-right','margin-top','padding','padding-bottom','padding-left','padding-right','padding-top','table-layout','text-align','text-decoration','text-decoration-color','text-decoration-line','text-decoration-style','text-indent','text-transform','unicode-bidi','vertical-align','white-space','word-break','word-spacing','word-wrap','overflow-wrap']);
// Functions allowed inside a kept style value: they make a plain value out of
// plain values and name no resource.
const EDITOR_STYLE_FUNCTIONS=new Set(['abs','calc','clamp','color','hsl','hsla','hwb','lab','lch','local','max','min','mod','oklab','oklch','rgb','rgba','rem','round','var']);
const EDITOR_SAFE_LINK=new Set(['http','https','mailto','tel']);
// The browser drops control characters and blanks before it reads the scheme
// of a link, so they are dropped before the check as well.
function normalizedLink(value){return String(value||'').replace(/[\u0000- \u007f]+/g,'');}
function schemeOf(value){
  const match=normalizedLink(value).match(/^([a-z][a-z0-9+.-]*):/i);
  return match?match[1].toLowerCase():'';
}
function safeLink(value){const text=String(value||'').trim();return text.startsWith('#')||EDITOR_SAFE_LINK.has(schemeOf(text));}
function safeImageSource(value){return /^(data:image\/|cid:)/i.test(normalizedLink(value));}
// Declarations of a style attribute, split on the semicolons outside quotes and brackets.
function styleDeclarations(style){
  const declarations=[];let current='',quote='',depth=0,previous='';
  for(const char of String(style||'')){
    if(quote){
      current+=char;
      if(char===quote&&previous!=='\\')quote='';
    }else if(char==='"'||char==="'"){
      quote=char;current+=char;
    }else{
      if(char==='(')depth+=1;else if(char===')')depth=Math.max(0,depth-1);
      if(char===';'&&!depth){declarations.push(current);current='';previous=char;continue;}
      current+=char;
    }
    previous=char;
  }
  if(current.trim())declarations.push(current);
  return declarations;
}
function safeStyle(style){
  const kept=[];
  for(const declaration of styleDeclarations(style)){
    const colon=declaration.indexOf(':');
    if(colon===-1)continue;
    const name=declaration.slice(0,colon).trim().toLowerCase(),value=declaration.slice(colon+1).trim();
    // An escape or a comment hides a property or a value from the check.
    const hidden=/[\\@]|\/\*|<!--/i.test(declaration);
    const functions=[...value.matchAll(/([a-z0-9_-]+)\(/gi)].map(match=>match[1].toLowerCase());
    if(hidden||!value||!EDITOR_STYLE_PROPERTIES.has(name)||functions.some(name=>!EDITOR_STYLE_FUNCTIONS.has(name)))continue;
    kept.push(`${name}: ${value}`);
  }
  return kept.join('; ');
}
// In the window the attributes are named nodes; in the test window they are a plain object.
function attributeNames(node){
  const attrs=node.attributes;
  if(!attrs)return [];
  return typeof attrs.item==='function'?Array.from({length:attrs.length},(_,index)=>attrs.item(index).name):Object.keys(attrs);
}
function editorSafeHtml(html){
  const root=parseInert(html);
  (function clean(node){for(const child of [...(node.children||[])]){
    const tag=String(child.tagName).toUpperCase();
    if(EDITOR_DROP_TAGS.has(tag)){child.remove();continue;}
    if(EDITOR_UNWRAP_TAGS.has(tag)){
      clean(child);
      while(child.firstChild)child.before(child.firstChild);
      child.remove();
      continue;
    }
    let dropped=false;
    for(const name of attributeNames(child)){
      const value=String(child.getAttribute(name)??'');
      if(name==='class'){
        const kept=value.split(/\s+/).filter(value=>EDITOR_OWN_CLASSES.has(value));
        if(kept.length)child.setAttribute('class',kept.join(' '));else child.removeAttribute(name);
        continue;
      }
      // A picture with an outside address goes away whole: an empty box would stay otherwise.
      if(tag==='IMG'&&name==='src'&&!safeImageSource(value)){child.remove();dropped=true;break;}
      if(name==='style'){
        const style=safeStyle(value);
        if(style)child.setAttribute('style',style);else child.removeAttribute(name);
        continue;
      }
      if(/^on/i.test(name)||EDITOR_DROP_ATTRIBUTES.has(name)||/^xlink:/i.test(name)||(name==='href'&&!safeLink(value)))child.removeAttribute(name);
    }
    if(dropped)continue;
    clean(child);
  }})(root);
  return inertHtml(root);
}
window.editorSafeHtml=editorSafeHtml;
function draftLetterProblem(request){
  const addresses=[...request.to,...request.cc,...request.bcc];
  if(!addresses.length)return L('Укажите хотя бы одного получателя','Add at least one recipient');
  const invalid=addresses.find(address=>!validAddress(address));
  return invalid?L(`Некорректный адрес: ${invalid}`,`Invalid address: ${invalid}`):null;
}
// The refusal of the core comes with its reason: the user has to finish the letter.
function refusalText(error){
  const shown=window.errorPresentation.presentError(error,{locale:wizardLocale,translations:wizardText});
  return shown.details?`${shown.text} ${shown.details}`:shown.text;
}
function letterTooLarge(name){
  return L(`Не добавлено: ${name} не помещается, всё письмо вместе не должно превышать ${formatBytes(composerBody.MAX_MESSAGE_BYTES)}`,
    `Not attached: ${name} does not fit, the whole letter together must stay under ${formatBytes(composerBody.MAX_MESSAGE_BYTES)}`);
}
/* The draft as a request for the sending queue, with the attachments that could
   be read. `problem` explains why the letter cannot go out as it is. */
async function readDraftLetter(full){
  const letter=await readDraftLetterParts(full);
  // Not for the queue: it says that the editor must not make a text part of
  // the body either.
  letter.textMissing=full.has_text_part===false;
  return letter;
}
async function readDraftLetterParts(full){
  const request={account_id:full.meta.account_id,to:full.meta.to.map(recipientFormat),cc:full.meta.cc.map(recipientFormat),bcc:(full.bcc||[]).map(recipientFormat),
    subject:full.meta.subject||'',
    // The text of a letter that has no text part is taken from its markup; it is
    // not sent as if it were written.
    body_text:full.has_text_part===false?'':full.body_text||'',
    body_html:full.body_html||escapeHtml(full.body_text||'').replace(/\n/g,'<br>'),attachments:[]};
  // Pictures inside the body count first: a letter of pictures alone can be too large.
  let bytes=composerBody.totalMessageBytes([],htmlImageSources(request.body_html));
  if(!composerBody.fitsMessageLimit(bytes,0))return {request,problem:letterTooLarge(L('встроенные картинки','the embedded pictures'))};
  for(const att of full.attachments||[]){
    // Only a part the core has put into the body is not attached a second time.
    if(att.embedded===true)continue;
    const name=att.filename||'attachment';
    // A size the core already knows is checked before the content is read.
    if(att.size!=null&&!composerBody.fitsMessageLimit(bytes,att.size))return {request,problem:letterTooLarge(name)};
    let content;
    try{content=await window.tm.attachmentContent(full.meta.id,att.id);}
    catch(error){
      // The letter is not sent with a part of its attachments; the editor gets what was read.
      return {request,problem:window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText})};
    }
    const size=decodedSize(content.base64);
    if(!composerBody.fitsMessageLimit(bytes,size))return {request,problem:letterTooLarge(name)};
    bytes+=size;
    request.attachments.push({filename:content.filename||name,mime_type:content.mime_type||att.mime_type||'application/octet-stream',base64:content.base64});
  }
  return {request,problem:null};
}
const draftSendKeys=new Map();
async function queueLetter(request,draftId=null){
  const key=draftSendKeys.get(draftId)||`send-${Date.now()}-${Math.random().toString(16).slice(2)}`;
  if(draftId!==null)draftSendKeys.set(draftId,key);
  const queued=await window.tm.sendMessage(request,key,draftId);
  draftSendKeys.delete(draftId);
  showUndoSendCard(queued,request);
  return queued;
}
function showDraftComposer(hint){
  document.getElementById('compTitle').textContent=L('Черновик','Draft');
  const status=document.getElementById('composeStatus');
  status.textContent=hint||'';status.dataset.kind=hint?'error':'';
  scheduleDraftSave();showView('composeView');
}
/* The editor takes the letter as it was read. Nothing is awaited between the
   reset and the last field, so no other letter can get in between. */
function applyDraftToComposer(request,textMissing=false){
  resetComposer();
  loadComposerDraft(request,textMissing);
}
function loadComposerDraft(request,textMissing=request.text_missing){
  const fromSel=document.querySelector('.from-sel');
  if(Array.from(fromSel?.options||[]).some(option=>option.value===String(request.account_id))){fromSel.value=String(request.account_id);window.rememberComposerFrom?.();}
  setRecipients('compTo',request.to);setRecipients('compCc',request.cc);setRecipients('compBcc',request.bcc);
  setRecipientFieldVisible('compCc',recipientModel.compCc.length>0);setRecipientFieldVisible('compBcc',recipientModel.compBcc.length>0);
  document.getElementById('compSubj').value=request.subject||'';
  compEditEl.innerHTML=editorSafeHtml(request.body_html||'');
  window.restoreComposerSignature(request.signature_unedited,request.signature_kind);
  composerTextMissing=textMissing===true;
  composerAttachments=Array.isArray(request.attachments)?request.attachments.map(attachmentForComposer):[];
  compAtt.innerHTML='';
  composerAttachments.forEach(renderComposerAttachment);
}
/* The letter has to be finished by the user: it goes to the editor, unless the
   editor is taken by another letter. */
function finishDraftInEditor(message,request,problem,textMissing=false){
  // The same draft left in the editor is not another letter.
  if(composerHasContent()&&draftBeingSent===message.id){showView('composeView');return;}
  if(composerHasContent()){
    showToast(L('В редакторе есть другое неотправленное письмо. Отправьте или удалите его, чтобы открыть черновик.','The editor holds another unsent letter. Send or delete it before opening the draft.'));
    showView('composeView');return;
  }
  applyDraftToComposer(request,textMissing);
  draftBeingSent=message.id;
  showDraftComposer(problem);
  if(!recipientModel.compTo.length)document.getElementById('compTo')?.focus();
}
/* The draft has served its purpose once the letter is queued. It leaves the
   screen at once, so that a second click finds nothing to send. */
function forgetSentDraft(messageId){
  if(activeMessage?.id===messageId){activeMessage=null;activeFullMessage=null;}
  if(window.paneLetter?.()?.id===messageId){
    window.forgetShownLetter?.();
    // A show of the same letter that has not finished yet has nothing to draw into.
    messageViewGeneration++;
    document.getElementById('tSubject').textContent='';document.getElementById('tbody').innerHTML='';
  }
  window.forgetMessages?.([messageId]);
  window.refreshToolbarForMessage?.();
}
async function discardSentDraft(messageId){
  const failed=()=>{
    window.tm?.uiLog?.(`draft ${messageId} was not moved to Trash after sending`);
    showToast(L('Письмо отправляется, но убрать черновик из папки не удалось. Удалите его вручную.','The letter is being sent, but the draft could not be removed from its folder. Delete it by hand.'));
  };
  let queued;
  try{queued=await window.tm.messageAction([messageId],'trash');}
  catch(error){
    window.tm?.uiLog?.(`draft ${messageId} was not moved to Trash after sending: ${error?.message||error}`);
    failed();return;
  }
  showSkippedMessages(queued);
  if(!queued?.operation_ids?.length&&queued?.skipped)failed();
  try{await window.reloadCoreData?.();}
  catch(error){window.tm?.uiLog?.(`the list was not reloaded after sending draft ${messageId}: ${error?.message||error}`);}
}
// Drafts whose letter the queue has already taken in this session: a draft that
// stayed in its folder must not be sent a second time.
const sentDrafts=new Set();
window.sentDrafts=sentDrafts;
const draftSubmissionRevisions=new Map();
window.draftSubmissionRevisions=draftSubmissionRevisions;
function markDraftSubmitted(messageId){
  draftSubmissionRevisions.set(messageId,(draftSubmissionRevisions.get(messageId)||0)+1);
  sentDrafts.add(messageId);
}
function showDraftCleanupWarning(){
  showToast(L('Не удалось запланировать перенос исходного черновика в корзину. После отправки его можно удалить вручную.',
    'The original draft could not be scheduled for Trash. You can remove it manually after sending.'));
}
function draftQueued(messageId,recorded=false,cleanupFailed=false){
  markDraftSubmitted(messageId);
  forgetSentDraft(messageId);
  if(!recorded)discardSentDraft(messageId);
  else if(cleanupFailed)showDraftCleanupWarning();
}
// Drafts that are being read for sending right now.
const draftsInFlight=new Set();
async function editDraftMessage(message){
  if(!draftMessageModel.isDraftMessage(message,coreFolders)||sentDrafts.has(message.id)||draftsInFlight.has(message.id))return;
  if(composerHasContent()){showView('composeView');if(draftBeingSent!==message.id)showToast(L('Сначала закончите письмо, открытое в редакторе','Finish the letter already open in the editor first'));return;}
  const generation=composerGeneration;
  draftsInFlight.add(message.id);
  try{
    const full=await window.tm.getMessage(message.id);
    if(!draftMessageModel.isDraftMessage(full?.meta,coreFolders))return;
    if(full.body_fetched===false){showToast(L('Тело черновика ещё не загружено. Проверьте связь и повторите','The draft is not downloaded yet. Check the connection and try again'));return;}
    const letter=await readDraftLetter(full);
    if(generation!==composerGeneration||sentDrafts.has(message.id))return;
    if(letter.problem){showToast(letter.problem);return;}
    finishDraftInEditor(message,letter.request,null,letter.textMissing);
  }catch(error){showToast(error);}
  finally{draftsInFlight.delete(message.id);}
}
async function sendDraftMessage(message=activeMessage){
  if(!draftMessageModel.isDraftMessage(message,coreFolders))return;
  if(sentDrafts.has(message.id)){
    showToast(L('Письмо из этого черновика уже отправляется. Сам черновик можно удалить.','The letter from this draft is already on its way. The draft itself can be deleted.'));
    return;
  }
  // The same draft is being sent from the editor right now: the queue must not get the letter twice.
  if(draftBeingSent===message.id&&letterHandedOver(composerGeneration)){
    showToast(L('Письмо из этого черновика уже передаётся в очередь','The letter from this draft is already going to the queue'));
    return;
  }
  if(draftBeingSent===message.id&&composerHasContent()){showView('composeView');return;}
  // One sending of a draft at a time: a second click must not queue the letter twice.
  if(draftsInFlight.has(message.id))return;
  draftsInFlight.add(message.id);
  try{
    let full;
    try{full=await window.tm.getMessage(message.id);}
    catch(error){showToast(error);return;}
    if(full.body_fetched===false){
      showToast(L('Тело черновика ещё не загружено. Проверьте связь и повторите','The draft is not downloaded yet. Check the connection and try again'));
      return;
    }
    let letter;
    try{letter=await readDraftLetter(full);}
    catch(error){letter={request:null,problem:window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText})};}
    if(!letter.request){showToast(letter.problem);return;}
    const problem=letter.problem||draftLetterProblem(letter.request)
      // A hidden copy alone is not enough to send in one click: the user sees no addressee on the letter.
      ||(!letter.request.to.length&&!letter.request.cc.length?L('Укажите получателя в поле "Кому" и отправьте письмо','Add a recipient to To and send the letter'):null);
    if(!problem){
      let queued;
      try{queued=await queueLetter(letter.request,message.id);}
      catch(error){
        // A letter the core refuses to take (an address, the size) is finished in
        // the editor; any other refusal is only reported, the draft stays untouched.
        if(error?.kind==='send_operation_removed'){
          if(composerHasContent()&&draftBeingSent!==message.id){showToast(error);return;}
          finishDraftInEditor(message,letter.request,refusalText(error),letter.textMissing===true);
          if(draftBeingSent===message.id)keepEditorAfterRemovedOperation(error,composerGeneration);
        }
        else if(window.errorPresentation.normalizeApiError(error).kind==='account_config'){finishDraftInEditor(message,letter.request,refusalText(error),letter.textMissing===true);}
        else showToast(error);
        return;
      }
      draftQueued(message.id,queued?.draft_recorded,queued?.draft_cleanup_failed);
      return;
    }
    finishDraftInEditor(message,letter.request,problem,letter.textMissing===true);
  }finally{draftsInFlight.delete(message.id);}
}
window.sendDraftMessage=sendDraftMessage;
// The letter restored from the saved state gets its draft back, as long as the
// draft still exists and the editor still holds that letter.
// The check of the draft of a restored letter that has not answered yet, with the generation of the editor it belongs to.
let draftLinkCheck=null;
window.restoreDraftLink=messageId=>{
  const generation=composerGeneration;
  const check=(async()=>{
    let link=null;
    try{
      const full=await window.tm.getMessage(messageId);
      // The link comes back only while the letter is still a draft.
      if(draftMessageModel.isDraftMessage(full?.meta,coreFolders))link=messageId;
    }catch(error){link=null;}
    if(window.tm?.draftAlreadySubmitted&&(await Promise.resolve(window.tm.draftAlreadySubmitted(messageId)).catch(()=>false))===true){
      if(generation===composerGeneration){
        draftBeingSent=messageId;markDraftSubmitted(messageId);
        showSubmittedEditorNotice();
      }
      return;
    }
    if(link!==null&&generation===composerGeneration&&draftBeingSent===null)draftBeingSent=link;
  })();
  draftLinkCheck={generation,check};
  return check;
};
// Nothing is sent before the check of the draft of a restored letter has answered.
async function settleDraftLink(){
  if(draftLinkCheck&&draftLinkCheck.generation===composerGeneration)await draftLinkCheck.check;
}
// Когда очередь приняла прежнюю версию, сразу сохраняем правки или новое письмо.
function saveLetterOfEditor(acceptedGeneration){
  if(composerFlushes||composerGeneration===handedOverGeneration||
    (composerGeneration===handingOverGeneration&&composerGeneration!==acceptedGeneration)||!composerHasContent())return;
  return saveDraftNow().catch(error=>{window.tm?.uiLog?.(`the letter of the editor was not saved after another letter went out: ${error?.message||error}`);});
}
function saveEditorAfterAttempt(generation){
  if(generation===composerGeneration&&!composerHasContent()){
    cancelDraftAutosave();
    if(composerFlushes)return;
    return saveClearedComposerDraft(generation).catch(error=>showToast(error));
  }
  return saveLetterOfEditor(generation);
}
function acceptStoredComposerVersion(accountId,requestKey){
  // Ядро удаляет совпавшее автосохранение в транзакции постановки письма.
  if(storedComposerDraft?.accountId===accountId&&storedComposerDraft.requestKey===requestKey){
    storedComposerDraft=null;
  }
}
function saveEditorAfterAcceptance(generation,scheduled){
  if(generation===composerGeneration){
    draftBeingSent=null;
    if(scheduled&&composerHasContent()){
      composerDeliveryReview='scheduled';
      showSubmittedEditorNotice();
    }
  }
  return saveEditorAfterAttempt(generation);
}
// The generation of the editor whose letter the queue has already taken, and the
// one being handed over now. Both buttons ask them: a letter goes to the queue
// once, whichever button and whichever click.
let handedOverGeneration=null,handingOverGeneration=null,pendingComposerHandoff=null;
function trackComposerHandoff(work){
  const operation=work();
  const combined=pendingComposerHandoff?Promise.allSettled([pendingComposerHandoff,operation]):operation;
  pendingComposerHandoff=combined;
  const clear=()=>{if(pendingComposerHandoff===combined)pendingComposerHandoff=null;};
  combined.then(clear,clear);
  return operation;
}
function letterHandedOver(generation){return generation===handedOverGeneration||generation===handingOverGeneration;}
function ownsEditorVersion(generation,key){return generation===composerGeneration&&composerRequestKey===key;}
function keepEditorAfterRemovedOperation(error,generation){
  if(error?.kind!=='send_operation_removed'||generation!==composerGeneration)return;
  draftBeingSent=null;
  composerDeliveryReview='removed';
  scheduleDraftSave();
  showSubmittedEditorNotice();
}
function showSubmittedEditorNotice(){
  const status=document.getElementById('composeStatus');
  if(composerDeliveryReview==='removed'){
    status.textContent=L('Предыдущая отправка удалена из Исходящих. Проверьте папку "Отправленные". Если письмо нужно отправить снова, сохраните его как новое.','The previous send was removed from Outbox. Check Sent. If the message needs to be sent again, save it as a new message.');
  }else if(composerDeliveryReview==='scheduled'){
    status.textContent=L('Прежняя версия уже запланирована. Если нужна замена, отмените её в Исходящих. Чтобы отправить отдельное письмо, сохраните правки как новое.','The previous version is already scheduled. Cancel it in Outbox to replace it. To send a separate message, save your edits as a new message.');
  }else if(composerDeliveryReview==='pending_schedule'){
    status.textContent=L('Итог планирования неизвестен. Проверьте Исходящие и Отправленные. Чтобы отправить отдельное письмо, сохраните правки как новое.','The scheduling outcome is unknown. Check Outbox and Sent. To send a separate message, save your edits as a new message.');
  }else{
    status.textContent=L('Этот черновик уже поставлен в очередь. Чтобы отправить правки отдельным письмом, сохраните их как новое письмо.','This draft is already queued. Save your edits as a new message to send them separately.');
  }
  status.dataset.kind='error';
  document.getElementById('compCopySubmitted')?.classList.remove('hidden');
}
function keepOpenComposer(){
  const savingOrRetrying=composerSavingGeneration===composerGeneration||composerRetryGeneration===composerGeneration;
  const handedOverVersion=letterHandedOver(composerGeneration)&&composerRequestKey!==''&&composerRequestKey===composerAttemptedRequestKey;
  if(!composerDeliveryReview&&!savingOrRetrying&&(!composerHasContent()||handedOverVersion))return false;
  showView('composeView');
  if(composerDeliveryReview)showSubmittedEditorNotice();
  else if(savingOrRetrying){const status=document.getElementById('composeStatus');status.textContent=L('Подождите, пока завершится запись письма.','Wait for the message to finish saving.');status.dataset.kind='waiting';}
  else showToast(L('В редакторе уже есть письмо. Чтобы начать новое, отправьте или удалите текущее.','A letter is already open. Send or delete it before starting another.'));
  return true;
}
async function openNewComposer(recipients=[]){
  if(keepOpenComposer())return;
  resetComposer();
  if(recipients.length)setRecipients('compTo',recipients);
  document.getElementById('compTitle').textContent=L('Новое письмо','New message');
  showView('composeView');
  await applyComposerSignature('new');
}
async function saveComposerSendAttempt(generation,key){
  const previousAttempt=composerAttemptedRequestKey;
  if(previousAttempt===key)composerRetryGeneration=generation;
  composerSavingGeneration=generation;
  composerAttemptedRequestKey=key;
  let canSubmit=false;
  try{
    await saveDraftNow();
    canSubmit=ownsEditorVersion(generation,key);
    return canSubmit;
  }finally{
    if(composerSavingGeneration===generation)composerSavingGeneration=null;
    if(!canSubmit&&generation===composerGeneration)composerAttemptedRequestKey=previousAttempt;
    if(composerRetryGeneration!==generation)clearComposerWaitStatus(generation);
  }
}
function clearComposerWaitStatus(generation){
  if(generation===composerGeneration){
    const status=document.getElementById('composeStatus');
    if(status.dataset.kind==='waiting'){status.textContent='';status.dataset.kind='';}
  }
}
function finishComposerHandoff(generation){
  if(composerRetryGeneration===generation)composerRetryGeneration=null;
  if(handingOverGeneration===generation)handingOverGeneration=null;
  clearComposerWaitStatus(generation);
}
document.getElementById('compCopySubmitted').onclick=()=>{
  draftBeingSent=null;
  composerDeliveryReview=null;
  composerRequestKey='';
  document.getElementById('compCopySubmitted').classList.add('hidden');
  document.getElementById('composeStatus').textContent='';
  scheduleDraftSave();
};
document.getElementById('compSend').onclick=()=>trackComposerHandoff(async()=>{
  // Крупный файл может ещё дочитываться: без ожидания письмо ушло бы без него,
  // а вложение легло бы в уже очищенный композер. Если за это время открыли
  // другое письмо, нажатие относилось к прежнему - отправлять нечего.
  const generation=composerGeneration;
  const status=document.getElementById('composeStatus');
  if(letterHandedOver(generation))return;
  if(composerDeliveryReview){showSubmittedEditorNotice();return;}
  status.textContent=L('Подготавливаю письмо…','Preparing the message…');
  await settleDraftLink();
  await settleAttachments();
  if(generation!==composerGeneration||letterHandedOver(generation))return;
  status.textContent='';
  if(sentDrafts.has(draftBeingSent)){showSubmittedEditorNotice();return;}
  let request;
  // S-005: адресаты проверяются до записи операции.
  try{request=composerRequest();}catch(error){showToast(error);return;}
  const key=editorRequestKey();
  // The draft of this letter is captured before the wait: another letter may
  // take the editor while the queue is answering.
  const sentDraft=draftBeingSent;
  let queued;
  handingOverGeneration=generation;
  status.textContent=L('Сохраняю в исходящие…','Saving to Outbox…');
  try{
    if(!await saveComposerSendAttempt(generation,key))return;
    queued=await window.tm.sendMessage(request,key,sentDraft);
    acceptStoredComposerVersion(request.account_id,key);
  }
  catch(error){
    // S-003: письмо не принято - композер и черновик остаются нетронутыми.
    keepEditorAfterRemovedOperation(error,generation);
    showToast(error);return;
  }finally{
    if(handingOverGeneration===generation&&generation===composerGeneration&&!composerDeliveryReview)status.textContent='';
    finishComposerHandoff(generation);
  }
  // S-002: композер очищается только после подтверждённой записи в очередь;
  // очистка снимает и ключ запроса - следующее письмо получит свой. Другое
  // письмо, начатое за время ожидания, остаётся.
  let finalized;
  if(ownsEditorVersion(generation,key)){
    handedOverGeneration=generation;
    cancelDraftAutosave();
    resetComposer();showView('mailView');
  }else finalized=saveEditorAfterAcceptance(generation,false);
  showUndoSendCard(queued,request);
  if(sentDraft!==null)draftQueued(sentDraft,queued?.draft_recorded,queued?.draft_cleanup_failed);
  await finalized;
});
document.getElementById('compSendLater').onclick=()=>trackComposerHandoff(async()=>{
  const generation=composerGeneration;
  // The letter already taken by the queue, or being taken now, is not scheduled
  // twice. The sign is set before the first wait, so a second click sees it.
  if(letterHandedOver(generation))return;
  if(composerDeliveryReview){showSubmittedEditorNotice();return;}
  handingOverGeneration=generation;
  try{
    await settleDraftLink();
    await settleAttachments();
    if(generation!==composerGeneration)return;
    if(sentDrafts.has(draftBeingSent)){showSubmittedEditorNotice();return;}
    const input=document.getElementById('compSendAt'),status=document.getElementById('composeStatus');
    if(input.classList.contains('hidden')){const date=new Date(Date.now()+15*60*1000);date.setSeconds(0,0);input.value=new Date(date.getTime()-date.getTimezoneOffset()*60000).toISOString().slice(0,16);input.min=new Date(Date.now()-new Date().getTimezoneOffset()*60000).toISOString().slice(0,16);input.classList.remove('hidden');input.focus();return;}
    try{
      const date=new Date(input.value);if(Number.isNaN(date.getTime()))throw new Error(L('Выберите дату и время','Choose a date and time'));
      // The draft of this letter is captured before the wait: another letter may take the editor.
      const sentDraft=draftBeingSent,request=composerRequest();
      const key=editorRequestKey();
      composerSchedulingGeneration=generation;
      if(!await saveComposerSendAttempt(generation,key))return;
      const queued=await window.tm.scheduleMessage(request,date.toISOString(),sentDraft,key);
      acceptStoredComposerVersion(request.account_id,key);
      if(composerSchedulingGeneration===generation)composerSchedulingGeneration=null;
      const id=queued?.operation_id??queued;
      // Taken by the queue: its draft leaves the folder at once.
      if(sentDraft!==null)draftQueued(sentDraft,queued?.draft_recorded,queued?.draft_cleanup_failed);
      if(ownsEditorVersion(generation,key)){
        // No other sending of this letter, by either button.
        handedOverGeneration=generation;
        cancelDraftAutosave();
        draftBeingSent=null;
        status.textContent=L(`Запланировано (задача ${id})`,`Scheduled (task ${id})`);status.dataset.kind='success';
        setTimeout(async()=>{
          await settleAttachments();
          if(ownsEditorVersion(generation,key)){
            const composerVisible=document.getElementById('composeView').classList.contains('active');
            resetComposer();
            if(composerVisible)showView('mailView');
          }
        },700);
      }else await saveEditorAfterAcceptance(generation,true);
    }catch(error){if(generation!==composerGeneration)return;keepEditorAfterRemovedOperation(error,generation);if(!composerDeliveryReview){status.textContent=window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText});status.dataset.kind='error';}}
  }finally{
    if(composerSchedulingGeneration===generation){
      composerSchedulingGeneration=null;
      if(generation===composerGeneration)await saveEditorAfterAttempt(generation);
    }
    finishComposerHandoff(generation);
  }
});
document.getElementById('compDeleteDraft').onclick=async()=>{resetComposer();showView('mailView');await writeDraft(null).catch(error=>showToast(error));};
