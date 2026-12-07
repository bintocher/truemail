// truemail UI module: i18n-onboarding.js
/* welcome wizard */
let wizardText={ru:{},en:{}};
window.localizationReady=Promise.all(['ru','en'].map(async locale=>{const response=await fetch(`locales/${locale}.json?v=20261207-1`);if(!response.ok)throw new Error(`locale ${locale}: HTTP ${response.status}`);wizardText[locale]=await response.json();}));
let wizardLocale='';
let pendingOauthState='';
function wt(key){return (wizardText[wizardLocale]||wizardText.en)[key]||key;}
let uiCatalog={};
// Словаря русских фраз здесь больше нет (ui-language-switch.md, S-002).
// Он подменял любой текстовый узел, совпавший с фразой интерфейса, и поэтому
// переводил пользовательские данные: метку с именем "Настройки", тему письма
// "Календарь", папку ящика "Контакты". Подписи программы переводятся разметкой
// (data-i18n и родственные признаки) и перерисовкой в relocalizeDynamic.
function applyUiCatalog(catalog){
  uiCatalog=catalog||{};
  const palette=document.getElementById('cmdInput');if(palette&&uiCatalog.commandPlaceholder)palette.placeholder=uiCatalog.commandPlaceholder;
  const actionKeys={reply:'actionReply',replyall:'actionReplyAll',forward:'actionForward',archive:'actionArchive',trash:'actionDelete'};
  document.querySelectorAll('.tbrow').forEach(row=>{const key=actionKeys[row.dataset.action];const label=row.querySelector('.nm');if(label&&uiCatalog[key])label.textContent=uiCatalog[key];});
}
window.applyUiCatalog=applyUiCatalog;
function applyWizardLanguage(locale,persist=true){
  wizardLocale=locale;document.documentElement.lang=locale;
  // Кэш ключей контактов палитры включает локализованное название группы
  // (person-search-translit.md, S-012) - при смене языка он устаревает.
  window.invalidatePaletteContactCache?.();
  document.querySelectorAll('[data-i18n]').forEach(el=>{const value=wizardText[locale][el.dataset.i18n];if(value)el.textContent=value;});
  document.querySelectorAll('[data-i18n-placeholder]').forEach(el=>{const value=wizardText[locale][el.dataset.i18nPlaceholder];if(value)el.placeholder=value;});
  document.querySelectorAll('[data-i18n-title]').forEach(el=>{const value=wizardText[locale][el.dataset.i18nTitle];if(value)el.title=value;});
  document.querySelectorAll('[data-i18n-aria]').forEach(el=>{const value=wizardText[locale][el.dataset.i18nAria];if(value)el.setAttribute('aria-label',value);});
  document.querySelectorAll('[data-i18n-tip]').forEach(el=>{const value=wizardText[locale][el.dataset.i18nTip];if(value){el.dataset.tip=value;if(el.hasAttribute('aria-label'))el.setAttribute('aria-label',value);}});
  document.querySelectorAll('[data-i18n-ph]').forEach(el=>{const value=wizardText[locale][el.dataset.i18nPh];if(value)el.dataset.ph=value;});
  document.querySelectorAll('[data-wlang]').forEach(el=>el.classList.toggle('sel',el.dataset.wlang===locale));
  applyUiCatalog(wizardText[locale]);
  if(typeof relocalizeDynamic==='function')relocalizeDynamic();
  window.restoreTitlebarState?.();
  document.getElementById('wzLanguageNext').disabled=false;
  const languageSetting=document.getElementById('languageSetting');if(languageSetting)languageSetting.value=locale;
  if(persist&&window.tmStorageReady){window.tm?.setSetting('locale',locale).catch(console.error);}
}
window.applyWizardLanguage=applyWizardLanguage;
function relocalizeDynamic(){
  try{
    if(typeof setCalendarSidebarOpen==='function')setCalendarSidebarOpen(document.getElementById('calSection')?.classList.contains('sidebar-open'));
    if(typeof renderSmartManagement==='function')renderSmartManagement();
    // Раздел пределов построен подписями каталога: без перерисовки он остался
    // бы на прежнем языке до перезапуска программы.
    window.renderLimitSettings?.();
    if(typeof bindSmartNavigation==='function')bindSmartNavigation();
    if(typeof applyToolbar==='function')applyToolbar();
    if(typeof renderRulesList==='function')renderRulesList();
    // Списки отправителей, игнорируемые переписки и записи автоочистки собраны
    // в коде: без пересборки они остались бы на прежнем языке
    // (blocked-senders.md S-051, ignore-conversation.md S-052,
    // sweep-by-sender.md S-048).
    window.relocalizeSenderSections?.();
    // Раздел "Исходящие", раздел автоответа и история получателей собраны в
    // коде: без пересборки они остались бы на прежнем языке (undo-send.md
    // S-062, out-of-office.md S-071, recipient-history.md S-057).
    window.relocalizeQueueSections?.();
    // Открытый редактор правила и панель ручного прогона собраны в коде:
    // без пересборки они остались бы на прежнем языке (S-083).
    window.relocalizeRuleSection?.();
    window.reloadQuickSteps?.().catch(console.error);
    if(document.getElementById('tasksNav')?.classList.contains('active'))window.openTasksSection?.();
    else if(typeof applyListOptions==='function')applyListOptions(false);
    if(typeof renderContacts==='function')renderContacts();
    if(typeof updateSelectionUi==='function')updateSelectionUi();
    // Подсказка активного фильтра собрана из подписей чекбоксов - после смены
    // языка её надо пересобрать, иначе она осталась бы на прежнем языке.
    if(typeof updateFilterIndicator==='function')updateFilterIndicator();
    window.updateSmartNamePlaceholder?.();
    // Шапка открытого письма не пересобирается при смене языка: тело пришлось
    // бы получать заново. Подпись строки "Ящик" обновляем отдельно.
    window.relocalizeMailboxLine?.();
    // Подписи, собранные в коде при отрисовке: имена системных папок, карточки
    // аккаунтов и списки меток (ui-language-switch.md, S-005, S-007, S-008).
    window.relocalizeFolderTree?.();
    window.relocalizeAccountSettings?.();
    if(typeof renderTagsNav==='function')renderTagsNav();
    if(typeof renderTagSettings==='function')renderTagSettings();
    // Заголовок несёт data-i18n ради первого запуска, поэтому смена языка
    // затирает его подписью "Все входящие". Возвращаем то, что открыто на
    // самом деле - включая имя метки: без этой ветки список метки после смены
    // языка оказывался подписан чужим заголовком.
    const heading=document.querySelector('.listhead h2');
    if(heading){
      // Метка только тогда "открыта", когда не открыты папка и умная папка:
      // переход по уведомлению ставит currentFolderId, но currentTagName от
      // прошлого просмотра не сбрасывает.
      if(currentTagName!=null&&currentFolderId===null&&currentSmartIndex==null)heading.textContent=currentTagName;
      else if(currentFolderId!==null){const folder=coreFolders.find(item=>item.id===currentFolderId);if(folder)heading.textContent=mailFolderPathLabel(folder);}
      else if(currentSmartIndex!=null&&smartFolders[currentSmartIndex])heading.textContent=smartFolderTitle(smartFolders[currentSmartIndex])||messagesTitle();
    }
    // Подзаголовок списка собирает одна и та же функция, что и обычная
    // отрисовка: иначе смена языка в открытой папке подменяла бы число писем
    // числом ящиков (ui-language-switch.md, S-009).
    window.renderListSubtitle?.();
  }catch(error){console.error('relocalize',error);}
}
function wzGo(n){document.querySelectorAll('.wzstep').forEach(s=>s.classList.remove('active'));document.getElementById('wz'+n).classList.add('active');
  document.querySelectorAll('.wzdot').forEach((d,i)=>d.classList.toggle('on',i<n));}

// --- Выход из повторного мастера (specs/setup-wizard-exit.md) ---
// Возвратное представление, режим обязательности и номер попытки открытия
// мастера запоминаются здесь: кнопка закрытия и Escape восстанавливают прежний
// экран, а поздний ответ команды подключения, запущенной из мастера (S-009,
// account-connect-progress.md, S-016), не должен менять экран мастера, который
// уже закрыт или заново открыт с другим номером попытки.
let wizardReturnView='mailView';
let wizardMandatory=true;
let wizardAttemptGeneration=0;
window.currentWizardAttempt=()=>wizardAttemptGeneration;
// Мастер всё ещё тот же самый экран, что запускал попытку: номер попытки не
// сменился (не было переоткрытия) и представление мастера сейчас показано
// (не было простого закрытия). Оба условия нужны для S-009.
window.isWizardAttemptCurrent=attempt=>attempt===wizardAttemptGeneration&&document.getElementById('welcomeView')?.classList.contains('active');
window.wizardEscapeState=()=>({wizardOpen:document.getElementById('welcomeView')?.classList.contains('active')||false,wizardExitAvailable:!wizardMandatory});
// account-connect-progress.md, S-010, S-016: подключение аккаунта из настроек
// (мастер добавления, а не первичный мастер) использует то же поколение
// попытки, что и первичный мастер, - оба экрана не могут быть открыты
// одновременно, второе поколение заводить незачем. "Экран ещё тот же" здесь
// значит, что диалог добавления аккаунта в настройках не закрыт (см.
// showAccountWizard/closeAccountWizard в этом же файле).
window.isSettingsConnectAttemptCurrent=attempt=>attempt===wizardAttemptGeneration&&document.querySelector('.settings')?.classList.contains('account-wizard-mode');

function currentViewId(){const active=document.querySelector('.view.active');return active&&active.id!=='welcomeView'?active.id:'mailView';}

// S-010: временные сообщения и незавершённое состояние подключения из
// предыдущего открытия не должны быть видны в новом открытии мастера. В
// частности, закрытие мастера кнопкой или Escape во время незавершённого
// запроса подключения (S-003, S-004) не должно оставлять кнопку "Подключить"
// заблокированной при следующем открытии - её мог заблокировать брошенный
// запрос прежнего поколения попытки.
function clearWizardTransientMessages(){
  document.querySelectorAll('#welcomeView .wz-connect-status').forEach(el=>{el.textContent='';delete el.dataset.kind;});
  const connectButton=document.getElementById('wzConnect');if(connectButton)window.setConnectBusy?.(connectButton,null,null,false);
  const confirmButton=document.getElementById('wzConfirm');if(confirmButton)window.setConnectBusy?.(confirmButton,null,null,false);
  window.setConnectWaitCancellable?.('wzConnectCancel',null);
  document.getElementById('wzCodeBox')?.classList.add('hidden');
  const oauthCode=document.getElementById('wzOauthCode');if(oauthCode)oauthCode.value='';
  pendingOauthState='';
}

function updateWizardCloseButton(visible){
  const button=document.getElementById('wzClose');
  if(!button)return;
  button.classList.toggle('hidden',!visible);
  button.disabled=!visible;
}

// S-008, S-012: пересчитывает готовность окна нового письма по сохранённому
// признаку настройки и наличию аккаунта (а не по устаревшим window-флагам),
// затем один раз предлагает обработать очередь ожидающих файлов. Общая для
// закрытия повторного мастера и для позднего ответа подключения, который
// пришёл уже после закрытия мастера.
async function refreshComposerReadiness(){
  let completed=false;
  try{completed=(await window.tm?.getSetting('onboarding_completed'))==='true';}
  catch(error){console.error(error);}
  window.tmOnboardingDone=completed;
  window.tmComposerReady=completed&&typeof coreAccounts!=='undefined'&&coreAccounts.length>0;
  window.consumePendingAttachments?.();
}
window.refreshComposerReadiness=refreshComposerReadiness;

// Пока открыт мастер, файлы из меню "Отправить" ждут в очереди ядра: композер
// поверх незаконченной настройки выдёргивал бы пользователя из мастера.
// Обязательность мастера и разрешение выхода определяются заново по
// сохранённому onboarding_completed при каждом открытии (S-007) - вызывающий
// код не решает это сам, чтобы устаревший вызов не включил выход не вовремя.
function showWizard(step=1){
  wizardAttemptGeneration++;
  const openedFromView=currentViewId();
  clearWizardTransientMessages();
  window.tmComposerReady=false;showView('welcomeView');wzGo(step);
  // Безопасный дефолт синхронно, пока не пришёл ответ ядра: и кнопка, и Escape
  // должны считать мастер обязательным, а не донашивать решение предыдущего
  // открытия (S-002, S-005).
  wizardMandatory=true;
  updateWizardCloseButton(false);
  Promise.resolve(window.tm?.getSetting('onboarding_completed')).then(value=>{
    wizardMandatory=!wizardExit.wizardExitAllowed(value);
    wizardReturnView=wizardMandatory?'mailView':openedFromView;
    updateWizardCloseButton(!wizardMandatory);
  }).catch(error=>{console.error(error);wizardMandatory=true;wizardReturnView='mailView';updateWizardCloseButton(false);});
}
window.showWizard=showWizard;

// S-003, S-004: общая функция для кнопки закрытия и для Escape
// (calendar-contacts.js, единый обработчик). Обязательный мастер выхода не
// даёт (S-005) - onboarding_completed при выходе не меняется.
function closeWizard(){
  if(wizardMandatory)return false;
  const target=document.getElementById(wizardReturnView)?wizardReturnView:'mailView';
  showView(target);
  refreshComposerReadiness();
  return true;
}
window.closeWizard=closeWizard;
document.getElementById('wzClose').onclick=closeWizard;
document.querySelectorAll('[data-wz]').forEach(b=>b.onclick=()=>wzGo(b.dataset.wz));
document.querySelectorAll('[data-wlang]').forEach(o=>o.onclick=async()=>{await window.localizationReady;applyWizardLanguage(o.dataset.wlang);});
if(wizardLocale&&wizardText[wizardLocale])applyWizardLanguage(wizardLocale,false);
document.getElementById('languageSetting').onchange=async e=>{await window.localizationReady;applyWizardLanguage(e.target.value);};
document.querySelectorAll('[data-wtheme]').forEach(o=>o.onclick=()=>{document.querySelectorAll('[data-wtheme]').forEach(x=>x.classList.toggle('sel',x===o));setTheme(o.dataset.wtheme);});
async function finishOnboarding(){try{await window.tm?.setSetting('onboarding_completed','true');await window.reloadCoreData?.();}catch(e){console.error(e);}showView('mailView');
  // Программу могли запустить из меню "Отправить" ещё до настройки: файлы всё
  // это время ждали в ядре, теперь есть куда их вложить.
  window.tmOnboardingDone=true;window.tmComposerReady=coreAccounts.length>0;
  window.consumePendingAttachments?.();
  // Пункт "Отправить" программа заводит сама при первом запуске, а автозапуск
  // мог включиться раньше: после мастера показываем настоящее состояние обеих
  // галочек, не дожидаясь перезапуска.
  window.refreshSystemIntegrationToggles?.();}
document.getElementById('wzFinish').onclick=finishOnboarding;
document.getElementById('restartWizard').onclick=()=>showWizard(window.tmStorageReady?5:1);

const entropyTargetBytes=4*1024;
const entropyChunks=[];
let entropyBytes=0;
let entropyEvents=0;
let lastEntropySample=null;
let selectedDataDir='';
let selectedBackupPath='';
const entropyPad=document.getElementById('entropyPad');
const entropyProgress=document.getElementById('entropyProgress');
const entropyCaption=document.getElementById('entropyCaption');
const createKeysButton=document.getElementById('wzCreateKeys');

function configureStorageWizard(status){
  window.tmStorageReady=Boolean(status.ready);
  selectedDataDir=status.data_dir||'';
  document.getElementById('wzDataDir').value=selectedDataDir;
  const storagePath=document.querySelector('#set-storage .d.mono');if(storagePath)storagePath.textContent=selectedDataDir;
}
window.configureStorageWizard=configureStorageWizard;

document.getElementById('wzChooseDataDir').onclick=async()=>{
  const status=document.getElementById('wzStorageStatus');
  try{
    const chosen=await window.tm?.chooseDataDir(document.getElementById('wzDataDir').value||window.tmDefaultDataDir);
    if(typeof chosen==='string'&&chosen){document.getElementById('wzDataDir').value=chosen;selectedDataDir=chosen;status.textContent='';}
  }catch(error){status.textContent=window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText});status.dataset.kind='error';}
};
document.getElementById('wzChooseBackup').onclick=async()=>{
  const status=document.getElementById('wzRestoreStatus');
  try{
    const chosen=await window.tm?.chooseKeyBackup(selectedBackupPath||selectedDataDir);
    if(typeof chosen==='string'&&chosen){selectedBackupPath=chosen;document.getElementById('wzBackupPath').value=chosen;status.textContent='';}
  }catch(error){status.textContent=window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText});status.dataset.kind='error';}
};
document.getElementById('wzRestoreKeys').onclick=async()=>{
  const button=document.getElementById('wzRestoreKeys'),status=document.getElementById('wzRestoreStatus'),passwordInput=document.getElementById('wzRestorePassword');
  selectedDataDir=document.getElementById('wzDataDir').value.trim();const password=passwordInput.value;
  if(!selectedDataDir||!selectedBackupPath||!password){status.textContent=wizardLocale==='en'?'Choose the data folder and key backup, then enter its password.':'Выберите папку архива и backup ключей, затем введите пароль.';status.dataset.kind='error';return;}
  try{
    button.disabled=true;status.textContent=wizardLocale==='en'?'Opening encrypted archive…':'Открываю зашифрованный архив…';status.dataset.kind='';
    await window.tm.restoreKeyBackup(selectedDataDir,selectedBackupPath,password);
    passwordInput.value='';window.tmStorageReady=true;status.textContent='';configureStorageWizard(await window.tm.bootstrapStatus());wzGo(5);
  }catch(error){passwordInput.value='';status.textContent=window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText});status.dataset.kind='error';}
  finally{button.disabled=false;}
};
document.getElementById('wzStorageNext').onclick=()=>{
  const input=document.getElementById('wzDataDir');
  const status=document.getElementById('wzStorageStatus');
  selectedDataDir=input.value.trim();
  if(!selectedDataDir){status.textContent=wt('storageRequired');status.dataset.kind='error';return;}
  status.textContent='';wzGo(3);
};

entropyPad.addEventListener('pointermove',event=>{
  if(!event.isTrusted||entropyBytes>=entropyTargetBytes||window.tmStorageReady)return;
  const now=performance.now();
  const sample=[event.clientX,event.clientY,event.screenX,event.screenY,event.movementX,event.movementY,Math.floor(now*1000),Math.floor((now%1)*0xffffffff),event.buttons];
  if(lastEntropySample&&sample[0]===lastEntropySample[0]&&sample[1]===lastEntropySample[1]&&sample[6]===lastEntropySample[6])return;
  const bytes=new Uint8Array(40);
  const view=new DataView(bytes.buffer);
  sample.forEach((value,index)=>view.setInt32(index*4,value|0,true));
  view.setUint32(36,entropyEvents++,true);
  entropyChunks.push(bytes);entropyBytes+=bytes.length;lastEntropySample=sample;
  const rect=entropyPad.getBoundingClientRect();
  const cursor=document.getElementById('entropyCursor');cursor.style.left=`${event.clientX-rect.left}px`;cursor.style.top=`${event.clientY-rect.top}px`;
  const percent=Math.min(100,Math.floor(entropyBytes/entropyTargetBytes*100));
  entropyProgress.style.width=`${percent}%`;entropyCaption.textContent=`${percent}%`;
  if(percent===100){createKeysButton.disabled=false;document.getElementById('entropyHint').classList.add('hidden');}
});

let entropyCreationStarted=false;
async function createStorageFromEntropy(){
  const status=document.getElementById('wzEntropyStatus');
  if(entropyCreationStarted||entropyBytes<entropyTargetBytes||!selectedDataDir)return;entropyCreationStarted=true;
  const entropy=new Uint8Array(entropyBytes);let offset=0;
  for(const chunk of entropyChunks){entropy.set(chunk,offset);offset+=chunk.length;}
  try{
    createKeysButton.disabled=true;status.textContent=wt('creatingStorage');status.dataset.kind='';
    await window.tm.initializeStorage(selectedDataDir,wizardLocale||'ru',Array.from(entropy));
    window.tmStorageReady=true;entropy.fill(0);entropyChunks.forEach(chunk=>chunk.fill(0));entropyChunks.length=0;entropyBytes=0;lastEntropySample=null;status.textContent='';wzGo(5);
  }catch(error){entropy.fill(0);entropyCreationStarted=false;createKeysButton.disabled=false;status.textContent=window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText});status.dataset.kind='error';}
}
createKeysButton.onclick=createStorageFromEntropy;
function showAccountWizard(prefillEmail=''){
  // S-010, S-016: новое открытие диалога добавления аккаунта в настройках -
  // новое поколение попытки (общее с первичным мастером, см. пояснение выше
  // у isSettingsConnectAttemptCurrent) - поздний ответ прежнего открытия не
  // должен тронуть уже другой (или закрытый) экран.
  wizardAttemptGeneration++;
  accountOauthState='';accountPasswordProvider='generic';
  const status=document.getElementById('accountOauthStatus'),start=document.getElementById('accountOauthStart'),confirm=document.getElementById('accountOauthConfirm'),code=document.getElementById('accountOauthCode');
  status.textContent='';status.dataset.kind='';window.setConnectBusy?.(start,null,null,false);window.setConnectBusy?.(confirm,null,null,false);window.setConnectBusy?.(document.getElementById('accountPasswordConfirm'),null,null,false);window.setConnectWaitCancellable?.('accountOauthCancel',null);code.value='';document.getElementById('accountEmail').value=typeof prefillEmail==='string'?prefillEmail:'';document.getElementById('accountConnectionDetectRow').classList.remove('hidden');document.getElementById('accountCodeRow').classList.add('hidden');document.getElementById('accountPasswordRow').classList.add('hidden');document.getElementById('accountPassword').value='';
  document.querySelector('.settings').classList.add('account-wizard-mode');showView('settingsView');setSection('addacct');
}
function closeAccountWizard(){document.querySelector('.settings').classList.remove('account-wizard-mode');setSection('accounts');}
window.showAccountWizard=showAccountWizard;
document.getElementById('addAcct').onclick=showAccountWizard;
document.getElementById('settingsAddAccount').onclick=showAccountWizard;
document.querySelector('[data-set="addacct"]')?.addEventListener('click',showAccountWizard);
document.getElementById('accountWizardCancel').onclick=closeAccountWizard;

window.clearDemoData=function(preserveMessage=false,mailOnly=false,preserveList=false){
  if(mailOnly){
    document.querySelectorAll('.acc-h,.acc-sub').forEach(el=>el.remove());
    if(!preserveList&&!window.messageListRenderHeld?.())document.getElementById('msgs').innerHTML='';
    return;
  }
  document.querySelectorAll('.acc-h,.acc-sub,.acct-row').forEach(el=>el.remove());
  document.querySelectorAll('.nav .count').forEach(el=>{el.textContent='';});
  // Пока кнопка указателя прижата к списку, разметку не сносим: замена узлов
  // между прижатием и отпусканием съедает нажатие, и письмо не открывается
  // (specs/message-click-not-lost.md). Список перестроится после нажатия.
  if(!window.messageListRenderHeld?.())document.getElementById('msgs').innerHTML='';
  if(!preserveMessage){window.forgetShownLetter?.();document.getElementById('tSubject').textContent='';const actions=document.querySelector('.thread .actions');if(actions)actions.classList.add('hidden');document.getElementById('tbody').innerHTML='';}
  ['calgrid','calweek','calday','cgrid'].forEach(id=>{const el=document.getElementById(id);if(el)el.innerHTML='';});
  const contactCount=document.querySelector('.ct-count');if(contactCount)contactCount.textContent=wizardLocale==='en'?'0 contacts':'0 контактов';
  document.getElementById('acctDetail')?.remove();
  document.querySelectorAll('#set-folders .card,#set-unified .card,#set-calendars .card').forEach(card=>{if(card.querySelector('.acct-line'))card.remove();});
  document.querySelectorAll('#set-storage .acct-line').forEach(row=>row.closest('.frow')?.remove());
  const storageSize=document.querySelector('.storage-big');if(storageSize)storageSize.textContent='0 Б';
  document.querySelectorAll('.legend').forEach(legend=>legend.remove());
  const from=document.querySelector('.from-sel');if(from)from.innerHTML='';
  const signature=document.querySelector('.compose .sig');if(signature)signature.textContent='';
};
window.showEmptyMailbox=function(){
  window.clearDemoData();
  document.getElementById('tbody').innerHTML=`<div class="mail-empty"><div class="wz-logo brand-mark">${document.querySelector('.wz-logo.brand-mark').innerHTML}</div><h2>${wizardLocale==='en'?'No accounts connected':'Нет подключённых аккаунтов'}</h2><p>${wizardLocale==='en'?'Connect an account to load your data.':'Подключите аккаунт, чтобы загрузить данные.'}</p><button class="btn primary" id="emptyConnect">${wizardLocale==='en'?'Connect account':'Подключить аккаунт'}</button></div>`;
  document.getElementById('emptyConnect').onclick=showAccountWizard;
};
