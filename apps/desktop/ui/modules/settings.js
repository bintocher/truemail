// truemail UI module: settings.js
/* expert mode toggle */
/* Цвет аккаунта: в строке виден только выбранный, палитра 5x5 - по клику. */
function renderAccountColorPicker(card,account){
  const holder=card.querySelector('.account-colors');
  const current=accountColorById(account.id);
  const button=document.createElement('button');
  button.type='button';button.className='color-current';button.style.background=current;
  button.title=L('Выбрать цвет','Pick a color');
  const grid=document.createElement('div');grid.className='color-grid hidden';
  const close=()=>grid.classList.add('hidden');
  button.onclick=e=>{e.stopPropagation();const open=grid.classList.contains('hidden');closePopupMenus(['color']);if(open){openPopupMenu('color',`color:${account.id}`);grid.classList.remove('hidden');}};
  grid.onclick=e=>e.stopPropagation();
  ACCOUNT_COLORS.forEach(color=>{
    const swatch=document.createElement('button');
    swatch.type='button';swatch.className='color-swatch'+(color.toLowerCase()===String(current).toLowerCase()?' on':'');
    swatch.style.background=color;swatch.title=color;
    swatch.onclick=async()=>{
      try{
        await window.tm.setAccountColor(account.id,color);
        account.color=color;
        card.querySelector('.account-ava').style.background=color;card.querySelector('.account-ava').style.color=contrastOn(color);
        button.style.background=color;
        grid.querySelectorAll('.color-swatch').forEach(s=>s.classList.toggle('on',s===swatch));
        close();
        await window.reloadCoreData?.();
      }catch(error){showToast(error);}
    };
    grid.appendChild(swatch);
  });
  // Обработчик на document живёт ровно столько, сколько живёт сама палитра.
  // Раньше он вешался и не снимался, а renderAccountSettings перерисовывает
  // карточки на каждой фоновой перезагрузке данных: за сутки набегали сотни
  // обработчиков, каждый держал в памяти уже выброшенную из документа палитру со
  // всеми её кнопками, и сборщик мусора не мог их освободить.
  document.addEventListener('click',close);
  colorPickerCleanups.push(()=>document.removeEventListener('click',close));
  holder.append(button,grid);
}
// Снимаем обработчики палитр предыдущего рендера настроек.
const colorPickerCleanups=[];
function releaseAccountColorPickers(){
  colorPickerCleanups.splice(0).forEach(cleanup=>cleanup());
}

// Подробности состояния синхронизации почты в карточке аккаунта
// (mail-sync-visible-state.md, S-009): время последнего успеха, либо
// локализованный текст ошибки по её виду с исходным текстом в подробностях,
// либо, при needs_reauth, сообщение о повторном входе с действием
// переподключения вместо обычного текста ошибки. Текст и действие берутся из
// той же таблицы error-kinds-and-messages.md, что и во всплывающих сообщениях
// (errorPresentation), а не придумываются заново здесь.
function renderAccountSyncState(card,account){
  const el=card.querySelector('.account-sync-state');
  if(!el)return;
  el.innerHTML='';el.classList.remove('reauth');
  const state=window.mailSyncIndicator.resolveSyncIndicator(account,window.mailSyncTransient?.[account.id]);
  if(state.kind==='needs_reauth'||state.kind==='error'){
    const presented=window.errorPresentation.presentError(
      {kind:state.errorKind,message:state.message},
      {locale:wizardLocale,translations:typeof wizardText==='undefined'?undefined:wizardText,connected:true},
    );
    const text=document.createElement('span');text.className='account-sync-text';text.textContent=presented.text;el.appendChild(text);
    if(state.kind==='needs_reauth'){
      el.classList.add('reauth');
      // S-010: то же действие, что и кнопка "Переподключить" в этой же карточке.
      const action=document.createElement('button');action.type='button';action.className='btn sm account-sync-reauth';action.textContent=presented.actionLabel;action.onclick=()=>showAccountWizard(account.email);el.appendChild(action);
    }else{
      const details=document.createElement('details');const summary=document.createElement('summary');summary.textContent=wt('errorDetails');const pre=document.createElement('pre');pre.textContent=state.message||'';details.append(summary,pre);el.appendChild(details);
    }
    return;
  }
  if(state.kind==='ok'){
    const date=window.mailSyncIndicator.parseUtcSqlDate(state.lastSyncAt);
    const text=document.createElement('span');text.className='account-sync-text';
    const formatted=date?date.toLocaleString(document.documentElement.lang):state.lastSyncAt;
    text.textContent=L(`Последняя синхронизация: ${formatted}`,`Last synced: ${formatted}`);
    el.appendChild(text);
  }
}

async function renderSignatureSettings(card,account){const body=card.querySelector('.cb'),panel=document.createElement('section');panel.className='signature-settings';panel.innerHTML=`<div class="t">${L('Подписи','Signatures')}</div><div class="d">${L('Разные подписи для новых писем и ответов.','Separate signatures for new messages and replies.')}</div><div class="signature-grid"></div>`;body.appendChild(panel);const grid=panel.querySelector('.signature-grid');try{const values=await accountSignatures(account.id,true);for(const kind of ['new','reply']){const value=values.find(item=>item.kind===kind)||{body_html:'',enabled:false};const item=document.createElement('div');item.className='signature-item';item.innerHTML=`<div class="signature-item-head"><strong>${kind==='new'?L('Новое письмо','New message'):L('Ответ','Reply')}</strong><label><input type="checkbox"${value.enabled?' checked':''}> ${L('Включена','Enabled')}</label></div><div class="signature-editor" contenteditable="true" data-ph="${L('Текст подписи','Signature text')}"></div><button class="btn sm signature-save" type="button">${L('Сохранить','Save')}</button>`;const editor=item.querySelector('.signature-editor'),enabled=item.querySelector('input');editor.innerHTML=value.body_html||'';item.querySelector('.signature-save').onclick=async()=>{try{await window.tm.saveSignature(account.id,kind,editor.innerHTML,enabled.checked);signatureCache.delete(account.id);await accountSignatures(account.id);showToast(L('Подпись сохранена','Signature saved'));}catch(error){showToast(error);}};grid.appendChild(item);}}catch(error){panel.querySelector('.d').textContent=window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText});}}

// Аккордеон карточек аккаунтов (accounts-accordion-password.md). Состояние -
// вне DOM (S-004): переживает фоновую перерисовку renderAccountSettings, а не
// теряется вместе со старыми карточками. openAccountRestored отделяет "ещё не
// читали localStorage" (undefined) от "уже восстановили и там пусто" (null) -
// иначе каждая перерисовка заново читала бы устаревшее значение хранилища
// поверх того, что пользователь только что переключил в этом сеансе.
const ACCOUNT_ACCORDION_KEY='truemail-account-open';
let openAccountId=null,openAccountRestored=false;
function readOpenAccountStorage(){try{return localStorage.getItem(ACCOUNT_ACCORDION_KEY);}catch(_){return null;}}
function writeOpenAccountStorage(id){try{if(id===null)localStorage.removeItem(ACCOUNT_ACCORDION_KEY);else localStorage.setItem(ACCOUNT_ACCORDION_KEY,String(id));}catch(_){/* S-005: недоступное хранилище не ломает раздел, аккордеон работает в пределах сеанса */}}
function applyOpenAccountDom(){document.querySelectorAll('#set-accounts .account-card').forEach(card=>{const isOpen=Number(card.dataset.accountId)===openAccountId;card.classList.toggle('open',isOpen);const toggle=card.querySelector('.account-toggle');if(toggle){toggle.setAttribute('aria-expanded',String(isOpen));toggle.setAttribute('aria-label',isOpen?L('Свернуть подробности','Collapse details'):L('Показать подробности','Show details'));}});}
function setOpenAccountId(id){openAccountId=id;writeOpenAccountStorage(id);applyOpenAccountDom();}

// Последние данные карточек аккаунтов (ui-language-switch.md, S-007). Смена
// языка перерисовывает карточки по ним, не обращаясь заново к ядру.
let lastAccountSettingsData=null;
window.relocalizeAccountSettings=function(){
  if(!lastAccountSettingsData)return;
  const {accounts,foldersByAccount,calendars}=lastAccountSettingsData;
  renderAccountSettings(accounts,foldersByAccount,calendars);
};
function renderAccountCacheSettings(card,account,folders){
  if(!window.tm?.accountCacheStatus||!window.tm?.setAccountCacheFolders)return;
  const panel=document.createElement('details');
  panel.className='account-cache-panel';
  panel.innerHTML=`<summary>${L('Папки и заполнение кэша','Cache folders and coverage')}</summary>
    <p class="d cache-progress" aria-live="polite"></p>
    <label class="cache-folder-choice"><input type="checkbox" class="cache-all"> ${L('Загружать содержимое заранее во всех папках','Download bodies ahead of time in every folder')}</label>
    <div class="cache-folders unified-accounts"></div>
    <button class="btn sm cache-save" type="button">${L('Сохранить папки','Save folders')}</button>`;
  card.querySelector('.account-retention').after(panel);
  const metrics=panel.querySelector('.cache-progress'),all=panel.querySelector('.cache-all');
  const list=panel.querySelector('.cache-folders'),save=panel.querySelector('.cache-save');
  const choices=[];
  for(const {folder} of folderTreeRows(folders)){
    const row=document.createElement('label');
    row.className='cache-folder-choice';
    const input=document.createElement('input');input.type='checkbox';
    const label=document.createElement('span');label.textContent=mailFolderPathLabel(folder);
    row.append(input,label);list.appendChild(row);choices.push({id:folder.id,input});
  }
  let loaded=false,saving=false,request=null;
  save.disabled=true;
  const updateInputs=()=>{for(const {input} of choices)input.disabled=all.checked||!loaded;save.disabled=saving||!loaded;};
  all.disabled=true;
  updateInputs();
  all.onchange=updateInputs;
  const refresh=async()=>{
    if(!panel.open||request)return request;
    if(!loaded)metrics.textContent=L('Подсчитываем сохранённые письма…','Counting downloaded messages…');
    request=(async()=>{
      try{
        const data=await window.tm.accountCacheStatus(account.id);
        if(!panel.isConnected||!data)return;
        if(!loaded){
          all.checked=data.folder_ids==null;
          const selected=new Set(data.folder_ids||[]);
          choices.forEach(({id,input})=>{input.checked=all.checked||selected.has(id);});
          loaded=true;all.disabled=false;updateInputs();
        }
        const {downloaded_messages:done,known_messages:total,estimated_message_bytes:bytes,large_missing_messages:large,prefetch_max_bytes:max}=data;
        const estimate=formatBytes(bytes),limit=formatBytes(max);
        metrics.textContent=L(
          `По данным кэша скачано ${done} из ${total} писем в локальном списке. Оценка объёма ${estimate}. Писем больше ${limit}, ожидающих открытия: ${large}.`,
          `The cache records ${done} of ${total} known messages as downloaded. Estimated message data ${estimate}. ${large} messages larger than ${limit} still download when opened.`);
      }catch(error){metrics.textContent=String(error?.message||error);}
    })().finally(()=>{request=null;});
    return request;
  };
  panel.addEventListener('toggle',()=>{if(panel.open)refresh();});
  panel.refreshCacheStatus=refresh;
  save.onclick=async()=>{
    saving=true;updateInputs();
    try{
      await window.tm.setAccountCacheFolders(account.id,all.checked?null:choices.filter(({input})=>input.checked).map(({id})=>id));
      showToast(L('Папки для загрузки сохранены','Folders saved'));
      if(request)await request;
      await refresh();
    }catch(error){showToast(error);}
    finally{saving=false;updateInputs();}
  };
}
window.refreshAccountCacheStatus=id=>{
  const panel=document.querySelector(`.account-card[data-account-id="${id}"] .account-cache-panel`);
  if(panel?.open)panel.refreshCacheStatus?.();
};

function renderAccountCalendarSummary(card,folderCount,calendars){
  card.querySelector('.account-stats').textContent=accountCards.accountStatsText(folderCount,calendars.length,wizardLocale);
  const chips=card.querySelector('.account-calendars');
  chips.replaceChildren();
  for(const calendar of calendars.length?calendars:[{name:L('Календарь ещё синхронизируется','Calendar is still syncing')}]){
    const chip=document.createElement('span');
    chip.className='calendar-chip';chip.textContent=calendar.name;chips.appendChild(chip);
  }
  return chips;
}
window.refreshAccountCalendarSettings=calendars=>{
  if(!lastAccountSettingsData)return;
  lastAccountSettingsData.calendars=calendars;
  const {accounts,foldersByAccount}=lastAccountSettingsData;
  accounts.forEach((account,index)=>{
    const card=document.querySelector(`.account-card[data-account-id="${account.id}"]`);
    if(card)renderAccountCalendarSummary(card,(foldersByAccount[index]||[]).length,calendars.filter(calendar=>calendar.account_id===account.id));
  });
};
function renderAccountSettings(accounts,foldersByAccount,calendars){
  lastAccountSettingsData={accounts,foldersByAccount,calendars};
  releaseAccountColorPickers();
  const page=document.getElementById('set-accounts');page.querySelectorAll('.account-card').forEach(card=>card.remove());
  accounts.forEach((account,index)=>{const folders=foldersByAccount[index]||[],accountCalendars=calendars.filter(cal=>cal.account_id===account.id);const card=document.createElement('div');card.className='card account-card';card.dataset.noI18n='1';card.dataset.accountId=String(account.id);const canChangePassword=accountCards.canChangeAccountPassword(account.auth_kind);card.innerHTML=`<div class="ch"><button type="button" class="iconbtn account-toggle" aria-expanded="false" aria-controls="acc-cb-${account.id}"><i data-i="down"></i></button><span class="ava ava-26 account-ava" style="background:${accountColorById(account.id)};color:${contrastOn(accountColorById(account.id))}"></span><div class="grow"><div class="account-name"></div><div class="account-email"></div><div class="account-stats"></div><div class="account-sync-state"></div></div><div class="account-actions"><button type="button" class="btn sm account-rename"><i data-i="edit"></i>${L('Переименовать','Rename')}</button><button type="button" class="btn sm account-folders"><i data-i="folder"></i>${L('Папки','Folders')}</button><button type="button" class="btn sm account-reconnect"><i data-i="lock"></i>${L('Переподключить','Reconnect')}</button>${canChangePassword?`<button type="button" class="btn sm account-password"><i data-i="key"></i>${L('Сменить пароль','Change password')}</button>`:''}</div></div><div class="cb" id="acc-cb-${account.id}"><div class="frow"><div class="fl"><div class="t">${L('Цвет аккаунта','Account color')}</div><div class="d">${L('Для аватаров писем и панели папок.','For message avatars and the folder panel.')}</div></div><div class="fc"><div class="account-colors"></div></div></div><div class="t" style="margin-top:14px">${L('Хранить письма локально','Keep mail locally')}</div><div class="d">${L('Письма за выбранный период доступны в локальном списке. Скачанное содержимое можно открыть без интернета. Более старые письма доступны при прокрутке папки до конца.','The selected period controls the local mail list. Downloaded contents open offline. Scroll to the end of a folder to load older messages.')}</div><div class="account-retention"><input type="number" class="inp ret-num" min="1" max="999" value="1"><select class="sel ret-unit"><option value="1">${L('дней','days')}</option><option value="7">${L('недель','weeks')}</option><option value="30">${L('месяцев','months')}</option></select><label class="ret-unlim"><input type="checkbox" class="ret-unlimited"> ${L('без ограничений','no limit')}</label></div><div class="frow account-tls-row" style="margin-top:14px"><div class="fl"><div class="t">${L('Не проверять сертификат сервера','Do not check the server certificate')}</div><div class="d">${L('Нужно только для сервера с самоподписанным сертификатом. Пока проверка выключена, подмену сервера между программой и почтой ничто не выдаст: пароль и письма уйдут тому, кто подменил.','Needed only for a server with a self-signed certificate. While the check is off, nothing reveals a server substituted between the app and your mail: the password and messages go to whoever substituted it.')}</div></div><div class="fc"><div class="toggle account-tls-toggle"></div></div></div><div class="t" style="margin-top:14px">${L('Календари и адресные книги определяются автоматически по адресу аккаунта.','Calendars and address books are detected automatically from the account address.')}</div><div class="account-calendars"></div></div>`;card.querySelector('.ava').textContent=(account.display_name||account.email)[0].toUpperCase();card.querySelector('.account-toggle').setAttribute('aria-label',L('Показать подробности','Show details'));card.querySelector('.account-name').textContent=account.display_name||account.email;const emailCell=card.querySelector('.account-email');emailCell.textContent=account.email;emailCell.title=account.email;renderAccountSyncState(card,account);card.querySelector('.account-rename').onclick=async()=>{const name=prompt(L('Название аккаунта','Account name'),account.display_name||account.email);if(!name||name.trim()===account.display_name)return;try{await window.tm.renameAccount(account.id,name.trim());await window.reloadCoreData();showToast(L('Название аккаунта сохранено','Account name saved'));}catch(error){showToast(error);}};card.querySelector('.account-folders').onclick=()=>setSection('folders');card.querySelector('.account-reconnect').onclick=()=>showAccountWizard(account.email);card.querySelector('.account-password')?.addEventListener('click',()=>openChangePasswordDialog(account));
  // Состояние занимает отдельную строку карточки: длинная причина ошибки не
  // сжимает имя аккаунта и кнопки действий в шапке.
  const syncState=card.querySelector('.account-sync-state');
  card.querySelector('.ch').after(syncState);
  if(accountCards.isOAuthAccount(account.auth_kind)){
    const reconnect=card.querySelector('.account-reconnect');
    reconnect.lastChild.textContent=wt('accountOauthReauth');
  }
  // Аккордеон (S-002, S-006 accounts-accordion-password.md): переключение
  // только по выделенной кнопке и свободной области шапки, не по кнопкам действий.
  card.querySelector('.ch').addEventListener('click',event=>{if(event.target.closest('.account-actions'))return;setOpenAccountId(accountCards.nextOpenAccountId(openAccountId,account.id));});
  const chips=renderAccountCalendarSummary(card,folders.length,accountCalendars);
  renderAccountColorPicker(card,account);
  if(account.backend_kind!=='jmap'&&['yandex','icloud','mailru','outlook','generic'].includes(account.provider)){
    const addresses=document.createElement('details');
    addresses.innerHTML=`<summary>${L('Адреса календаря и контактов','Calendar and contacts addresses')}</summary>
      <p class="d">${L('Пустые поля означают автоматический поиск. Указывайте только серверы, которым доверяете учётные данные этого ящика.','Leave fields empty for automatic discovery. Enter only servers you trust with this account’s credentials.')}</p>
      <label>CalDAV <input class="inp dav-calendar" type="url" placeholder="https://"></label>
      <label>CardDAV <input class="inp dav-contacts" type="url" placeholder="https://"></label>
      <button type="button" class="btn sm">${L('Сохранить адреса','Save addresses')}</button>`;
    const calendar=addresses.querySelector('.dav-calendar'),contacts=addresses.querySelector('.dav-contacts');
    calendar.value=account.caldav_url||'';
    contacts.value=account.carddav_url||'';
    const save=addresses.querySelector('button');
    save.onclick=async()=>{
      if(!calendar.reportValidity()||!contacts.reportValidity())return;
      save.disabled=true;
      try{
        await window.tm.configureAccountDav(account.id,calendar.value.trim()||null,contacts.value.trim()||null);
        await window.reloadCoreData();
        showToast(L('Адреса сохранены','Addresses saved'));
      }catch(error){showToast(error);}
      finally{save.disabled=false;}
    };
    chips.after(addresses);
  }
  // Глубина кэша: раскладываем retention_days на число + единицу (дни/недели/месяцы).
  // Проверка сертификата (issue #118): решение принадлежит ящику и хранится
  // в его записи. Отказ ядра возвращает переключатель в прежнее положение -
  // иначе человек думал бы, что проверка выключена, а она осталась.
  // Выключатель показывается только там, где он действительно работает:
  // соединения IMAP и SMTP. Транспорт Exchange (WinHTTP) такой настройки не
  // даёт вовсе, а у JMAP и почты по OAuth серверы с настоящим сертификатом -
  // показать переключатель, который ни на что не влияет, значит соврать.
  const tlsRow=card.querySelector('.account-tls-row');
  const tlsSupported=account.backend_kind==='imap';
  if(tlsRow&&!tlsSupported)tlsRow.remove();
  const tlsToggle=tlsSupported?card.querySelector('.account-tls-toggle'):null;
  if(tlsToggle){
    tlsToggle.classList.toggle('on',!!account.tls_insecure);
    tlsToggle.addEventListener('click',async()=>{
      const next=!tlsToggle.classList.contains('on');
      tlsToggle.classList.toggle('on',next);
      try{
        await window.tm.setAccountTlsInsecure(account.id,next);
        await window.reloadCoreData();
        showToast(next
          ?L('Сертификат этого ящика больше не проверяется','The certificate of this mailbox is no longer checked')
          :L('Проверка сертификата включена','Certificate checking is on'));
      }catch(error){
        tlsToggle.classList.toggle('on',!next);
        showToast(error);
      }
    });
  }
  const retNum=card.querySelector('.ret-num'),retUnit=card.querySelector('.ret-unit'),retUnlim=card.querySelector('.ret-unlimited');
  const days=Number(account.retention_days)||0;
  if(days<=0){retUnlim.checked=true;retNum.value=1;retUnit.value='1';}
  else if(days%30===0){retNum.value=days/30;retUnit.value='30';}
  else if(days%7===0){retNum.value=days/7;retUnit.value='7';}
  else{retNum.value=days;retUnit.value='1';}
  const applyRetention=async()=>{retNum.disabled=retUnlim.checked;retUnit.disabled=retUnlim.checked;const value=retUnlim.checked?0:Math.max(1,Number(retNum.value)||1)*Number(retUnit.value);try{await window.tm.setAccountRetention(account.id,value);account.retention_days=value;window.refreshAccountCacheStatus(account.id);showToast(value?L(`Кэш: хранить ${value} дн.`,`Cache: keep ${value} days`):L('Кэш без ограничений','Cache without limit'));}catch(error){showToast(error);}};
  retNum.disabled=retUnlim.checked;retUnit.disabled=retUnlim.checked;
  retNum.onchange=applyRetention;retUnit.onchange=applyRetention;retUnlim.onchange=applyRetention;
  renderAccountCacheSettings(card,account,folders);
  renderSignatureSettings(card,account);
  renderIcons(card);page.appendChild(card);});
  // Восстановление состояния аккордеона (S-001, S-003, S-004): читаем
  // localStorage один раз за сеанс, дальше держим значение в памяти.
  if(!openAccountRestored){openAccountId=accountCards.restoreOpenAccountId(readOpenAccountStorage(),accounts.map(a=>a.id));if(openAccountId===null)writeOpenAccountStorage(null);openAccountRestored=true;}
  else if(openAccountId!==null&&!accounts.some(a=>a.id===openAccountId)){openAccountId=null;writeOpenAccountStorage(null);}
  applyOpenAccountDom();
  const foldersByIdForLabels=new Map(foldersByAccount.flat().map(folder=>[folder.id,folder]));
  const mapping=document.getElementById('set-folders');mapping.querySelectorAll('.mapping-generated').forEach(el=>el.remove());accounts.forEach((account,index)=>{const card=document.createElement('div');card.className='card mapping-generated';card.dataset.noI18n='1';card.innerHTML=`<div class="ch">${escapeHtml(account.email)}</div><div class="cb"></div>`;const body=card.querySelector('.cb'),folders=sortedFolders(foldersByAccount[index]||[]),roleTitles=smartIsEnglish()?{inbox:'Inbox',sent:'Sent',drafts:'Drafts',archive:'Archive',spam:'Spam',trash:'Trash'}:{inbox:'Входящие',sent:'Отправленные',drafts:'Черновики',archive:'Архив',spam:'Спам',trash:'Корзина'};['inbox','sent','drafts','archive','spam','trash'].forEach(role=>{const row=document.createElement('div');row.className='map-row map-2';row.innerHTML=`<div class="role">${roleTitles[role]}</div><select class="sel"><option value="">${L('Не назначено','Not assigned')}</option>${folders.map(folder=>`<option value="${folder.id}"${folder.role===role?' selected':''}>${escapeHtml(folderNames.folderPathLabel(folder,foldersByIdForLabels))}</option>`).join('')}</select>`;row.querySelector('select').onchange=async()=>{const value=row.querySelector('select').value;try{await window.tm?.setFolderRole(account.id,role,value?+value:null);await window.reloadCoreData?.();showToast(L('Сопоставление папки сохранено','Folder mapping saved'));}catch(error){showToast(error);}};body.appendChild(row);});mapping.appendChild(card);});
  const unified=document.getElementById('set-unified');unified.querySelectorAll('.unified-generated').forEach(el=>el.remove());const info=document.createElement('div');info.className='card unified-generated';info.dataset.noI18n='1';info.innerHTML=`<div class="ch"><span class="grow">${L('Источники писем для умных папок','Message sources for smart folders')}</span><span class="source-count"></span></div><div class="cb"><div class="unified-toolbar"><button type="button" class="btn sm" data-source-mode="all">${L('Выбрать все','Select all')}</button><button type="button" class="btn sm" data-source-mode="standard">${L('Только стандартные','Standard only')}</button></div><div class="unified-accounts"></div></div>`;const roleNames=smartIsEnglish()?{inbox:'Inbox',sent:'Sent',drafts:'Drafts',archive:'Archive',spam:'Spam',trash:'Trash'}:{inbox:'Входящие',sent:'Отправленные',drafts:'Черновики',archive:'Архив',spam:'Спам',trash:'Корзина'};window.coreUnifiedSettings=window.coreUnifiedSettings||{};// reloadList=true только когда пользователь сам поменял состав источников:
// filterSmart с resetScroll=true сбрасывает позицию списка и счётчик автодобора,
// а настройки перерисовываются на каждой фоновой перезагрузке данных - оттуда
// перезапускать список писем нельзя.
const refreshSourceCount=(reloadList=false)=>{const enabled=coreFolders.filter(folder=>window.coreUnifiedSettings[folder.id]!=='0').length;info.querySelector('.source-count').textContent=L(`${enabled} из ${coreFolders.length} включено`,`${enabled} of ${coreFolders.length} enabled`);if(reloadList&&currentSmartIndex!==null)filterSmart(currentSmartIndex);
  // Состав источников - такой же вход счёта, как условия самой умной папки:
  // ядро отбрасывает письма исключённых папок. Пересчёт зовём здесь, а не в
  // setSource: кнопки "выбрать все" и "только стандартные" переключают источники
  // пачкой, и на каждую папку проход по базе не нужен.
  if(reloadList)window.refreshSmartCounts?.(true);};const setSource=async(folder,enabled)=>{await window.tm.setUnifiedSource(folder.id,enabled);window.coreUnifiedSettings[folder.id]=enabled?'1':'0';const checkbox=info.querySelector(`[data-source-folder="${folder.id}"]`);if(checkbox)checkbox.checked=enabled;};const groups=info.querySelector('.unified-accounts');
  // Список источников сортируется по показанной подписи, поверх порядка ролей;
  // общая sortedFolders (mail.js) не меняется - её использует ещё панель папок.
  const sourceSortedFolders=list=>list.map(folder=>({folder,label:folderNames.folderPathLabel(folder,foldersByIdForLabels)})).sort(folderNames.compareFolderLabels).map(item=>item.folder);
  accounts.forEach((account,index)=>{const section=document.createElement('section');section.className='unified-account';const title=document.createElement('div');title.className='unified-account-title';title.textContent=account.email;section.appendChild(title);sourceSortedFolders(foldersByAccount[index]||[]).forEach(folder=>{const row=document.createElement('label');row.className='unified-source';const enabled=window.coreUnifiedSettings[folder.id]!=='0';row.innerHTML=`<input type="checkbox" data-source-folder="${folder.id}"${enabled?' checked':''}><span class="source-path"></span><span class="source-role"></span>`;row.querySelector('.source-path').textContent=folderNames.folderPathLabel(folder,foldersByIdForLabels);row.querySelector('.source-role').textContent=roleNames[folder.role]||L('Без роли','No role');row.querySelector('input').onchange=async event=>{try{await setSource(folder,event.target.checked);refreshSourceCount(true);}catch(error){event.target.checked=!event.target.checked;showToast(error);}};section.appendChild(row);});groups.appendChild(section);});info.querySelector('[data-source-mode="all"]').onclick=async()=>{try{await Promise.all(coreFolders.map(folder=>setSource(folder,true)));refreshSourceCount(true);}catch(error){showToast(error);}};info.querySelector('[data-source-mode="standard"]').onclick=async()=>{try{await Promise.all(coreFolders.map(folder=>setSource(folder,Boolean(folder.role))));refreshSourceCount(true);}catch(error){showToast(error);}};refreshSourceCount();unified.appendChild(info);
  const from=document.querySelector('.from-sel');if(from){const chosen=from.value||window.composerFromValue?.()||'';from.innerHTML=accounts.map(account=>`<option value="${account.id}">${escapeHtml(account.email)}</option>`).join('');if(window.pendingComposerDraft?.account_id){from.value=String(window.pendingComposerDraft.account_id);window.rememberComposerFrom?.();}else if(Array.from(from.options||[]).some(option=>option.value===chosen))from.value=chosen;from.onchange=()=>{window.rememberComposerFrom?.();if(document.getElementById('composeView').classList.contains('active')){scheduleDraftSave();applyComposerSignature(composerSignatureKind);}};}
  if(window.pendingComposerDraft){const draft=window.pendingComposerDraft;window.restoreComposerRequestKey?.(draft.request_key,draft.needs_delivery_review,draft.send_attempted,draft.scheduled_prior_version);setRecipients('compTo',draft.to||'');setRecipients('compCc',draft.cc||'');setRecipients('compBcc',draft.bcc||'');setRecipientFieldVisible('compCc',Array.isArray(draft.cc)?draft.cc.length>0:Boolean(draft.cc));setRecipientFieldVisible('compBcc',Array.isArray(draft.bcc)?draft.bcc.length>0:Boolean(draft.bcc));document.getElementById('compSubj').value=draft.subject||'';compEditEl.innerHTML=window.editorSafeHtml?window.editorSafeHtml(draft.body_html||''):(draft.body_html||'');window.restoreComposerSignature?.(draft.signature_unedited,draft.signature_kind);composerTextMissing=draft.text_missing===true;composerAttachments=Array.isArray(draft.attachments)?draft.attachments.map(attachmentForComposer):[];compAtt.innerHTML='';composerAttachments.forEach(renderComposerAttachment);window.pendingComposerDraft=null;if(Number.isInteger(draft.draft_message_id)&&draft.draft_message_id>0)window.restoreDraftLink?.(draft.draft_message_id);}
}
// Диалог тихой смены пароля (S-009 - S-018, accounts-accordion-password.md).
// Разметка - #pwOverlay в index.html; сама операция идёт в ядре одним вызовом
// changeAccountPassword(accountId, password), без мастера и без переподключения.
function pwDialogLock(locked){
  document.getElementById('pwInput').disabled=locked;
  document.getElementById('pwSubmit').disabled=locked;
  document.getElementById('pwCancel').disabled=locked;
  document.getElementById('pwClose').disabled=locked;
  // Пока идёт проверка на сервере, диалог не закрывается (S-009): общий
  // обработчик Escape кликает по кнопке отмены, а она в этот момент отключена,
  // поэтому клик ничего не делает. Признак data-lock оставлен для наглядности
  // состояния в разметке.
  document.getElementById('pwOverlay').dataset.lock=locked?'1':'';
}
function closeChangePasswordDialog(){
  const overlay=document.getElementById('pwOverlay');
  if(overlay.dataset.lock==='1')return;
  overlay.classList.remove('open');
  document.getElementById('pwInput').value='';
  const status=document.getElementById('pwStatus');status.textContent='';status.dataset.kind='';
}
function openChangePasswordDialog(account){
  const overlay=document.getElementById('pwOverlay');
  document.getElementById('pwTitle').textContent=L('Сменить пароль','Change password');
  document.getElementById('pwAccount').textContent=account.display_name||account.email;
  document.getElementById('pwFieldLabel').textContent=L('Новый пароль','New password');
  document.getElementById('pwSubmitLabel').textContent=L('Проверить и сохранить','Check and save');
  document.getElementById('pwCancel').textContent=L('Отмена','Cancel');
  document.getElementById('pwClose').setAttribute('aria-label',L('Закрыть','Close'));
  const status=document.getElementById('pwStatus');status.textContent='';status.dataset.kind='';
  document.getElementById('pwInput').value='';
  overlay.dataset.accountId=String(account.id);
  pwDialogLock(false);
  overlay.classList.add('open');
  document.getElementById('pwInput').focus();
}
document.getElementById('pwClose').onclick=closeChangePasswordDialog;
document.getElementById('pwCancel').onclick=closeChangePasswordDialog;
document.getElementById('pwOverlay').addEventListener('click',event=>{if(event.target.id==='pwOverlay')closeChangePasswordDialog();});
document.getElementById('pwSubmit').onclick=async()=>{
  const overlay=document.getElementById('pwOverlay'),accountId=Number(overlay.dataset.accountId),password=document.getElementById('pwInput').value,status=document.getElementById('pwStatus');
  if(!password){status.textContent=L('Введите новый пароль','Enter the new password');status.dataset.kind='error';return;}
  pwDialogLock(true);status.dataset.kind='';status.textContent=L('Проверяю…','Checking…');
  try{
    await window.tm.changeAccountPassword(accountId,password);
    document.getElementById('pwInput').value='';
    overlay.classList.remove('open');
    showToast(L('Пароль сохранён','Password saved'));
  }catch(error){
    document.getElementById('pwInput').value='';
    status.dataset.kind='error';
    // Неверные учётные данные - единственный код с отдельным текстом (S-012);
    // остальные коды показываются как есть, интерфейс различает их не по тексту.
    // missing_secret_ref означает, что у аккаунта нет сохранённой ссылки на
    // пароль: менять нечего, помогает только переподключение.
    status.textContent=error?.code==='invalid_credentials'?L('Пароль не подошёл, прежний пароль сохранён','The password did not work, the previous password is kept')
      :error?.code==='missing_secret_ref'?L('У аккаунта нет сохранённого пароля, нужно переподключить ящик','The account has no stored password, reconnect the mailbox')
      :(error?.message||String(error));
    document.getElementById('pwInput').focus();
  }finally{
    pwDialogLock(false);
  }
};

let storageStatusRequest=null,storageStatusTimer=null;
function storageSettingsVisible(){return !document.hidden&&document.querySelector('#settingsView.active #set-storage.active');}
window.scheduleStorageStatus=function(){
  if(storageStatusTimer!==null||!storageSettingsVisible())return;
  storageStatusTimer=setTimeout(()=>{
    storageStatusTimer=null;
    window.refreshStorageStatus(true);
  },5000);
};
window.refreshStorageStatus=async function(changed=false){
  if(!storageSettingsVisible()||!window.tm?.storageStatus)return;
  if(storageStatusRequest){
    if(!changed)return storageStatusRequest;
    await storageStatusRequest;
    return window.refreshStorageStatus();
  }
  storageStatusRequest=window.tm.storageStatus()
    .then(applyStorageStatus)
    .catch(error=>{if(storageSettingsVisible())showToast(error);})
    .finally(()=>{storageStatusRequest=null;});
  return storageStatusRequest;
};
function applyStorageStatus(storage){document.querySelector('.storage-big').textContent=formatBytes(storage.total_bytes);const path=document.querySelector('#set-storage .d.mono');if(path)path.textContent=storage.data_dir;document.querySelector('.storage-sub').textContent=`${wizardLocale==='en'?'database':'база'} ${formatBytes(storage.database_bytes)} · ${wizardLocale==='en'?'files':'файлы'} ${formatBytes(storage.blob_bytes)}`;const measured=Math.max(1,(storage.database_bytes||0)+(storage.blob_bytes||0));const db=document.querySelector('.usebar .seg-db'),blob=document.querySelector('.usebar .seg-blob');if(db)db.style.width=`${100*(storage.database_bytes||0)/measured}%`;if(blob)blob.style.width=`${100*(storage.blob_bytes||0)/measured}%`;}

const filterMenu=document.getElementById('filterMenu'),sortMenu=document.getElementById('sortMenu'),filterButton=document.getElementById('filterBtn'),sortButton=document.getElementById('sortBtn');
// Открыли фильтр - сразу ставим курсор в поле ввода: набирать текст можно
// не целясь мышью. Фокус даём после снятия hidden, скрытый элемент его не берёт.
filterButton.onclick=e=>{e.stopPropagation();const opened=filterMenu.classList.contains('hidden');closePopupMenus(['filter']);if(opened){openPopupMenu('filter','filter');filterMenu.classList.remove('hidden');const input=document.getElementById('filterText');input?.focus();input?.select();}};sortButton.onclick=e=>{e.stopPropagation();const opened=sortMenu.classList.contains('hidden');closePopupMenus(['sort']);if(opened){openPopupMenu('sort','sort');sortMenu.classList.remove('hidden');}};
function applyListOptions(resetScroll=false,title=null){if(resetScroll){stickyReadIds.clear();window.resetAutoFill?.();window.forgetHiddenAnchor?.();}
  // Открытый раздел "Дела" перечитывает себя сам: иначе любое действие
  // выбрасывало бы пользователя в умную папку (S-043, S-051).
  if(window.refreshTasksSection?.())return;
  // Смена представления перечитывает закреплённые письма этого представления:
  // повторный вызов с тем же видом ничего не запрашивает (S-009, S-014).
  window.refreshPinnedForView?.();let rows=currentTagName!=null?messages.filter(m=>(m.labels||[]).includes(currentTagName)):currentFolderId!==null?messages.filter(m=>m.folder_id===currentFolderId):smartRows(currentSmartIndex??0);
  // Строки раздела "Дела" собраны из дел, а не из страниц списка: в папках,
  // метках и умных папках им делать нечего.
  rows=rows.filter(m=>!m._taskSource);
  // Закреплённые письма представления приходят отдельным перечнем и проходят
  // те же фильтры и ту же сортировку, что и обычные (S-037).
  {const pinnedView=window.pinnedViewMessages||[];if(pinnedView.length){const present=new Set(rows.map(m=>m.id));rows=rows.concat(pinnedView.filter(m=>!present.has(m.id)));}}
  // Отбор и сортировка списка выполняются одной функцией модуля закрепления:
  // вторая копия тех же правил разошлась бы с первой при первом же изменении
  // (S-030 - S-037).
  const active=[...filterMenu.querySelectorAll('input[type="checkbox"]:checked')].map(input=>input.dataset.filter);
  const listOptions={unread:active.includes('unread'),attachments:active.includes('attachments'),flagged:active.includes('flagged'),sort:sortMenu.dataset.sort||'date-desc',locale:wizardLocale};
  rows=pinMessageModel.filterMessages(rows,listOptions);
  // Удержать письма, прочитанные в этом показе списка: они выпали из smartRows
  // (умная папка "непрочитанные") или из unread-фильтра только из-за смены seen.
  if(stickyReadIds.size){const present=new Set(rows.map(m=>m.id));stickyReadIds.forEach(id=>{if(present.has(id))return;const held=messages.find(m=>m.id===id);if(!held)return;
    // Удерживаем письмо, только если оно всё ещё принадлежит текущему списку -
    // иначе перемещённое (архив/корзина) всплыло бы в чужой папке.
    const belongs=currentTagName!=null?(held.labels||[]).includes(currentTagName):currentFolderId!==null?held.folder_id===currentFolderId:true;
    if(belongs)rows.push(held);});}
  const filterText=(document.getElementById('filterText')?.value||'').trim();if(filterText)rows=rows.filter(m=>matchQ(`${m.from?.name||''} ${m.from?.email||''} ${m.subject||''} ${m.preview||''}`,filterText));
  // Удержанные письма приходят после отбора, поэтому порядок собирается ещё
  // раз той же функцией, но уже без фильтров.
  rows=pinMessageModel.filterMessages(rows,{sort:listOptions.sort,locale:listOptions.locale});
  renderMessageList(rows,title||document.querySelector('.listhead h2').textContent,resetScroll);window.updateFilterIndicator?.();}
// Кнопка сброса фильтра появляется рядом с воронкой, только когда фильтр
// действительно что-то отсекает. При наведении показывает, какие условия стоят -
// иначе пользователю пришлось бы открывать меню, чтобы это вспомнить.
const filterClearWrap=document.getElementById('filterClearWrap'),filterClearButton=document.getElementById('filterClearBtn'),filterActiveTip=document.getElementById('filterActiveTip');
function activeFilterList(){
  const labels=[...filterMenu.querySelectorAll('input[type="checkbox"]:checked')].map(input=>input.parentElement.querySelector('span')?.textContent?.trim()||input.dataset.filter);
  const text=(document.getElementById('filterText')?.value||'').trim();
  if(text)labels.unshift(`${L('Текст','Text')}: "${text}"`);
  return labels;
}
function updateFilterIndicator(){
  if(!filterClearWrap)return;
  const labels=activeFilterList();
  filterClearWrap.classList.toggle('hidden',labels.length===0);
  if(!labels.length||!filterActiveTip)return;
  filterActiveTip.innerHTML='';
  const head=document.createElement('div');head.className='filter-active-head';head.textContent=L('Активные фильтры','Active filters');filterActiveTip.appendChild(head);
  labels.forEach(label=>{const row=document.createElement('div');row.className='filter-active-row';row.textContent=label;filterActiveTip.appendChild(row);});
}
window.updateFilterIndicator=updateFilterIndicator;
filterClearButton?.addEventListener('click',event=>{
  event.stopPropagation();
  filterMenu.querySelectorAll('input[type="checkbox"]').forEach(input=>{input.checked=false;});
  const text=document.getElementById('filterText');if(text)text.value='';
  applyListOptions(true);
});
filterMenu.querySelectorAll('input[type="checkbox"]').forEach(input=>input.onchange=()=>applyListOptions(true));document.getElementById('filterText')?.addEventListener('input',()=>applyListOptions(true));sortMenu.querySelectorAll('button').forEach(button=>button.onclick=()=>{sortMenu.dataset.sort=button.dataset.sort;sortMenu.classList.add('hidden');applyListOptions(true);});

/* Ширины панелей. Пользователь задаёт их только мышью - за край панели;
   значения хранятся скрыто в настройках и восстанавливаются при старте. */
const NAV_WIDTH_MIN=180,NAV_WIDTH_MAX=420,LIST_WIDTH_MIN=280,LIST_WIDTH_MAX=760;
function setSidebarWidth(value,persist=true){
  value=Math.max(NAV_WIDTH_MIN,Math.min(NAV_WIDTH_MAX,Math.round(+value)||250));
  root.style.setProperty('--nav-w',`${value}px`);
  if(persist)window.tm?.setSetting('sidebar_width',String(value)).catch(console.error);
}
function setListWidth(value,persist=true){
  value=Math.max(LIST_WIDTH_MIN,Math.min(LIST_WIDTH_MAX,Math.round(+value)||392));
  root.style.setProperty('--list-w',`${value}px`);
  if(persist)window.tm?.setSetting('list_width',String(value)).catch(console.error);
}
/* Тянем за разделитель: ширина = позиция курсора минус левый край панели. */
function bindResizer(element,apply){
  if(!element)return;
  element.addEventListener('pointerdown',e=>{element.classList.add('dragging');element.setPointerCapture(e.pointerId);});
  element.addEventListener('pointermove',e=>{if(element.hasPointerCapture(e.pointerId))apply(e.clientX,false);});
  element.addEventListener('pointerup',e=>{if(!element.hasPointerCapture(e.pointerId))return;element.releasePointerCapture(e.pointerId);element.classList.remove('dragging');apply(e.clientX,true);});
}
bindResizer(document.getElementById('navResizer'),(x,persist)=>setSidebarWidth(x,persist));
bindResizer(document.getElementById('listResizer'),(x,persist)=>{
  const navWidth=parseInt(getComputedStyle(root).getPropertyValue('--nav-w'),10)||250;
  setListWidth(x-navWidth,persist);
});

function setUiScale(value,persist=true){value=Math.max(50,Math.min(250,+value||100));document.getElementById('uiScale').value=value;root.style.setProperty('--fs',`${13.5*value/100}px`);document.querySelectorAll('#scalePresets button').forEach(b=>b.classList.toggle('on',+b.dataset.scale===value));if(persist)window.tm?.setSetting('ui_scale',String(value)).catch(console.error);}document.getElementById('uiScale').oninput=e=>setUiScale(e.target.value);document.querySelectorAll('#scalePresets button').forEach(b=>b.onclick=()=>setUiScale(b.dataset.scale));

async function refreshApiSettings(){if(!window.tm?.externalApiStatus)return;try{const [status,clients,audit]=await Promise.all([window.tm.externalApiStatus(),window.tm.listApiClients(),window.tm.listApiAudit(50)]);const state=document.getElementById('apiState'),toggle=document.getElementById('apiToggle'),port=document.getElementById('apiPort'),url=document.getElementById('apiUrl');state.textContent=status.running?L('Запущен','Running'):L('Остановлен','Stopped');state.classList.toggle('on',status.running);toggle.textContent=status.running?L('Остановить','Stop'):L('Запустить','Start');toggle.dataset.running=status.running?'1':'0';port.disabled=status.running;if(status.port)port.value=status.port;url.textContent=status.url||'';const list=document.getElementById('apiClientList');list.innerHTML='';clients.forEach(client=>{const row=document.createElement('div');row.className='api-client-row';const text=document.createElement('div');text.className='grow';const name=document.createElement('div');name.className='t';name.textContent=client.name;const caps=document.createElement('div');caps.className='api-caps-text';caps.textContent=`${client.caps.join(', ')}${client.last_used?` · ${L('последний вызов','last call')}: ${client.last_used}`:''}`;text.append(name,caps);const revoke=document.createElement('button');revoke.className='btn sm danger-btn';revoke.textContent=L('Отозвать','Revoke');revoke.onclick=async()=>{if(!await confirmAction(L(`Отозвать токен «${client.name}»?`,`Revoke token "${client.name}"?`)))return;await window.tm.revokeApiClient(client.id);await refreshApiSettings();};row.append(text,revoke);list.appendChild(row);});if(!clients.length)list.textContent=L('Клиентов пока нет.','No clients yet.');const auditList=document.getElementById('apiAuditList');auditList.innerHTML='';audit.forEach(entry=>{const row=document.createElement('div');row.className='api-audit-row';const time=document.createElement('span');time.className='api-audit-time';time.textContent=entry.at;const detail=document.createElement('div');detail.className='grow';const action=document.createElement('div');action.className='t';action.textContent=`${entry.client_name||L('Удалённый клиент','Revoked client')} · ${entry.action}`;const body=document.createElement('div');body.className='api-audit-detail';body.textContent=entry.detail||'';detail.append(action,body);row.append(time,detail);auditList.appendChild(row);});if(!audit.length)auditList.textContent=L('Вызовов пока нет.','No calls yet.');}catch(error){showToast(error);}}
document.querySelector('[data-set="api"]')?.addEventListener('click',refreshApiSettings);
document.getElementById('apiToggle').onclick=async()=>{const button=document.getElementById('apiToggle');try{button.disabled=true;if(button.dataset.running==='1')await window.tm.stopExternalApi();else await window.tm.startExternalApi(Number(document.getElementById('apiPort').value)||34981);await refreshApiSettings();}catch(error){showToast(error);}finally{button.disabled=false;}};
document.getElementById('apiClientCreate').onclick=async()=>{const name=document.getElementById('apiClientName').value.trim(),caps=[...document.querySelectorAll('#apiCaps input:checked')].map(input=>input.value);try{const created=await window.tm.createApiClient(name,caps);document.getElementById('apiToken').value=created.token;document.getElementById('apiTokenBox').classList.remove('hidden');document.getElementById('apiClientName').value='';await refreshApiSettings();}catch(error){showToast(error);}};
document.getElementById('apiTokenCopy').onclick=async()=>{const token=document.getElementById('apiToken').value;if(token){await navigator.clipboard.writeText(token);showToast(L('Токен скопирован','Token copied'));}};
document.getElementById('apiAuditRefresh').onclick=refreshApiSettings;
document.getElementById('apiAuditClear').onclick=async()=>{if(await confirmAction(L('Очистить журнал вызовов API?','Clear the API call log?'))){await window.tm.clearApiAudit();await refreshApiSettings();}};

function confirmAction(message){return new Promise(resolve=>{const overlay=document.createElement('div');overlay.className='overlay open';const modal=document.createElement('div');modal.className='modal compact-modal';const body=document.createElement('div');body.className='mb';body.textContent=message;const foot=document.createElement('div');foot.className='mf';const ok=document.createElement('button');ok.className='btn primary';ok.textContent=L('Продолжить','Continue');const cancel=document.createElement('button');cancel.className='btn confirm-cancel';cancel.textContent=L('Отмена','Cancel');const done=value=>{overlay.remove();resolve(value);};ok.onclick=()=>done(true);cancel.onclick=()=>done(false);overlay.onclick=e=>{if(e.target===overlay)done(false);};foot.append(ok,cancel);modal.append(body,foot);overlay.appendChild(modal);document.body.appendChild(overlay);cancel.focus();});}
document.getElementById('openDataDir').onclick=()=>window.tm?.openDataDir().catch(error=>showToast(error));document.getElementById('changeDataDir').onclick=async()=>{try{const current=document.querySelector('#set-storage .d.mono').textContent,chosen=await window.tm.chooseDataDir(current);if(chosen){await window.tm.moveStorage(chosen);showToast(L('Данные перенесены, новый путь уже используется.','Data moved, the new path is now in use.'));document.querySelector('#set-storage .d.mono').textContent=chosen;await window.refreshStorageStatus(true);}}catch(error){showToast(error);}};document.querySelectorAll('[data-clear]').forEach(button=>button.onclick=async()=>{if(!await confirmAction(L('Очистить загруженное содержимое писем? Его можно будет снова загрузить с сервера.','Clear downloaded mail content? It can be downloaded again from the server.')))return;try{await window.tm.clearLocalData(button.dataset.clear);await Promise.all([window.reloadCoreData(),window.refreshStorageStatus(true)]);showToast(L('Локальные данные очищены','Local data cleared'));}catch(error){showToast(error);}});
// Сбор диагностики (specs/diagnostics-bundle.md). Список категорий и текст
// предупреждения статичны (S-014) - хранятся в diagnostics-categories.js,
// отдельная команда ядра для показа диалога не нужна.
const diagnosticsCategoryLabels={
  diagnosticsCategoryEmail:L('адреса электронной почты','email addresses'),
  diagnosticsCategoryHost:L('домены и имена серверов','domains and server names'),
  diagnosticsCategoryPath:L('пути к файлам и папкам на диске','file and folder paths on disk'),
  diagnosticsCategoryFolder:L('имена папок почтового ящика','mailbox folder names'),
  diagnosticsCategoryIds:L('внутренние идентификаторы аккаунтов, писем и папок','internal account, message and folder identifiers'),
  diagnosticsCategorySecret:L('пароли, токены доступа и ключи','passwords, access tokens and keys'),
};
function openDiagnosticsDialog(){
  document.getElementById('diagTitle').textContent=L('Перед сбором диагностики','Before collecting diagnostics');
  document.getElementById('diagIntro').textContent=L('В архив попадут журналы работы приложения. Следующие сведения в них будут заменены псевдонимами:','The archive will include application logs. The following details in them will be replaced with aliases:');
  const list=document.getElementById('diagCategories');list.innerHTML='';
  window.diagnosticsCategories.DIAGNOSTICS_CATEGORY_KEYS.forEach(key=>{const item=document.createElement('li');item.textContent=diagnosticsCategoryLabels[key];list.appendChild(item);});
  document.getElementById('diagCaveat').textContent=L('Это не гарантирует, что в архиве не останется иных сведений: произвольный текст ответа сервера в журнале по категориям не разбирается.','This does not guarantee no other details remain: arbitrary server response text in the log is not parsed by category.');
  document.getElementById('diagStartLabel').textContent=L('Собрать','Collect');
  document.getElementById('diagCancel').textContent=L('Отмена','Cancel');
  document.getElementById('diagOverlay').classList.add('open');
}
function closeDiagnosticsDialog(){document.getElementById('diagOverlay').classList.remove('open');}
document.getElementById('collectDiagnostics').onclick=openDiagnosticsDialog;
document.getElementById('diagClose').onclick=closeDiagnosticsDialog;
document.getElementById('diagCancel').onclick=closeDiagnosticsDialog;
document.getElementById('diagStart').onclick=async()=>{
  closeDiagnosticsDialog();
  const button=document.getElementById('collectDiagnostics'),status=document.getElementById('diagStatus');
  // S-001: одновременно разрешён только один сбор - кнопка отключается сразу.
  button.disabled=true;status.textContent=L('Собираю диагностику…','Collecting diagnostics…');status.dataset.kind='';
  try{
    const result=await window.tm.createDiagnosticsBundle();
    // skipped_files - число пропущенных журналов (usize в Rust), а не список:
    // .length здесь всегда undefined, поэтому предупреждение о частичном
    // архиве (S-008) не показывалось бы вовсе.
    const skipped=result.skipped_files||0;
    if(skipped){
      status.textContent=L(`Архив собран частично: не удалось прочитать ${skipped} журн. Сохранён: ${result.archive_path}`,`Archive collected partially: ${skipped} log file(s) could not be read. Saved: ${result.archive_path}`);
      status.dataset.kind='warning';
    }else{
      status.textContent=L(`Архив диагностики сохранён: ${result.archive_path}`,`Diagnostics archive saved: ${result.archive_path}`);
      status.dataset.kind='success';
    }
    if(!result.folder_opened)status.textContent+=' '+L('Папку с архивом не удалось открыть автоматически.','The archive folder could not be opened automatically.');
  }catch(error){
    status.textContent='';status.dataset.kind='';showToast(error);
  }finally{
    button.disabled=false;
  }
};
document.getElementById('exportKeyBackup').onclick=async()=>{
  const passwordInput=document.getElementById('keyBackupPassword'),confirmInput=document.getElementById('keyBackupPasswordConfirm'),status=document.getElementById('keyBackupStatus'),button=document.getElementById('exportKeyBackup');
  const password=passwordInput.value;
  if(password.length<12){status.textContent=L('Пароль должен содержать не менее 12 символов.','The password must contain at least 12 characters.');status.dataset.kind='error';return;}
  if(password!==confirmInput.value){status.textContent=L('Пароли не совпадают.','Passwords do not match.');status.dataset.kind='error';return;}
  try{
    const path=await window.tm.saveFileDialog('truemail-keys.tmkeys');if(!path)return;
    button.disabled=true;status.textContent=L('Шифрую backup ключей…','Encrypting key backup…');status.dataset.kind='';
    await window.tm.exportKeyBackup(path,password);status.textContent=L('Backup ключей сохранён. Храните файл и пароль отдельно.','Key backup saved. Keep the file and password separately.');status.dataset.kind='success';
  }catch(error){status.textContent=window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText});status.dataset.kind='error';}
  finally{passwordInput.value='';confirmInput.value='';button.disabled=false;}
};

let tooltipPortal=null;document.addEventListener('mouseover',e=>{const help=e.target.closest('.help[data-tip]');if(!help)return;tooltipPortal=document.createElement('div');tooltipPortal.className='help-portal';tooltipPortal.textContent=help.dataset.tip;document.body.appendChild(tooltipPortal);const rect=help.getBoundingClientRect(),box=tooltipPortal.getBoundingClientRect();let left=Math.max(12,Math.min(window.innerWidth-box.width-12,rect.left+rect.width/2-box.width/2)),top=rect.top-box.height-10;if(top<12)top=rect.bottom+10;tooltipPortal.style.left=`${left}px`;tooltipPortal.style.top=`${top}px`;});document.addEventListener('mouseout',e=>{if(e.target.closest('.help[data-tip]')){tooltipPortal?.remove();tooltipPortal=null;}});

document.getElementById('expertToggle').addEventListener('click',()=>{
  const enabled=document.getElementById('expertToggle').classList.contains('on');
  root.setAttribute('data-mode',enabled?'expert':'simple');
  window.tm?.setSetting('expert_mode',enabled?'1':'0').catch(console.error);});

// Автозапуск при старте системы. Глобальный обработчик (.toggle) уже переключил
// класс к моменту вызова, поэтому читаем итоговое состояние.
const previewLinesSel=document.getElementById('previewLines');
if(previewLinesSel){previewLinesSel.onchange=()=>{const n=previewLinesSel.value;document.documentElement.style.setProperty('--preview-lines',n);window.tm?.setSetting('preview_lines',n).catch(console.error);};}
const autostartToggle=document.getElementById('autostartToggle');
if(autostartToggle){
  autostartToggle.addEventListener('click',async()=>{
    const enabled=autostartToggle.classList.contains('on');
    try{await window.tm.setAutostart(enabled);}
    catch(error){autostartToggle.classList.toggle('on');showToast(error);}
  });
}
const closeActionSelect=document.getElementById('windowCloseAction');
const minimizeActionSelect=document.getElementById('windowMinimizeAction');
for(const [select,key] of [[closeActionSelect,'window_close_action'],[minimizeActionSelect,'window_minimize_action']]){
  if(!select)continue;
  select.addEventListener('change',async()=>{
    const previous=select.dataset.savedValue||'tray';
    select.disabled=true;
    try{
      await window.tm.setSetting(key,select.value);
      select.dataset.savedValue=select.value;
    }catch(error){
      select.value=previous;
      showToast(error);
    }finally{
      select.disabled=false;
    }
  });
}
// Пункт truemail в меню "Отправить" проводника. Меню есть только в Windows,
// на остальных системах строку настройки не показываем вовсе.
const sendToRow=document.getElementById('sendToRow');
const windowsHost=/win/i.test(navigator.userAgentData?.platform||navigator.platform||'');
if(sendToRow)sendToRow.classList.toggle('hidden',!windowsHost);
const sendToToggle=windowsHost?document.getElementById('sendToToggle'):null;
if(sendToToggle){
  sendToToggle.addEventListener('click',async()=>{
    const enabled=sendToToggle.classList.contains('on');
    try{await window.tm.setSendtoShortcut(enabled);}
    catch(error){sendToToggle.classList.toggle('on');showToast(error);}
  });
}
// Состояние обеих системных галочек читаем у ядра, а не из настроек: источник
// правды - реестр и папка SendTo. Вызов идёт после инициализации моста, иначе
// window.tm ещё не существует и галочки остаются выключенными.
function refreshSystemIntegrationToggles(){
  if(autostartToggle)window.tm?.getAutostart?.().then(on=>autostartToggle.classList.toggle('on',!!on)).catch(console.error);
  if(sendToToggle)window.tm?.getSendtoShortcut?.().then(on=>sendToToggle.classList.toggle('on',!!on)).catch(console.error);
}
window.refreshSystemIntegrationToggles=refreshSystemIntegrationToggles;
const checkUpdatesButton=document.getElementById('checkUpdates');
if(checkUpdatesButton)checkUpdatesButton.onclick=async()=>{const status=document.getElementById('updateStatus');checkUpdatesButton.disabled=true;if(status)status.textContent=L('Проверяю новую версию…','Checking for a new version…');try{const info=await window.tm.checkForUpdate();if(info.available_version){if(status)status.textContent=L(`Доступна версия ${info.available_version}`,`Version ${info.available_version} is available`);window.showUpdateButton?.(info.available_version,info.downloaded,info.notes);showToast(L(`Доступен truemail ${info.available_version}`,`truemail ${info.available_version} is available`),L('Обновить','Update'),async()=>{if(status)status.textContent=L('Скачиваю и устанавливаю обновление…','Downloading and installing the update…');if(window.startUpdateInstall)await window.startUpdateInstall();else await window.tm.installUpdate();});}else if(status)status.textContent=L(`Установлена актуальная версия ${info.current_version}`,`Version ${info.current_version} is up to date`);}catch(error){if(status)status.textContent=window.errorPresentation.errorText(error,{locale:wizardLocale,translations:wizardText});}finally{checkUpdatesButton.disabled=false;}};
const conversationsToggle=document.getElementById('conversationsToggle');
if(conversationsToggle){
  conversationsToggle.addEventListener('click',()=>{
    conversationsEnabled=conversationsToggle.classList.contains('on');
    if(!conversationsEnabled)expandedConversations.clear();
    window.tm?.setSetting('show_conversations',conversationsEnabled?'1':'0').catch(console.error);
    if(lastListRows.length)renderMessageList(lastListRows,lastListTitle);
  });
}


// ---------- Раздел "Пределы и сроки" ----------
// Поля строятся по перечню ядра: границы, подписи и рабочие значения приходят
// оттуда одной командой. Разметка полей здесь не описана намеренно - иначе
// число предела появилось бы в интерфейсе второй копией, как это уже было с
// закреплениями и окном отмены отправки.
function renderLimitSettings(){
  const host=document.getElementById('limitsBody');
  if(!host)return;
  host.innerHTML=limitsModel.limitSectionRows().map(section=>{
    const rows=section.fields.map(field=>`<div class="frow"><div class="fl"><div class="t">${escapeHtml(wt(field.title_key))}</div><div class="d">${escapeHtml(wt(field.hint_key))}</div></div><div class="fc"><input type="number" class="inp" data-limit="${escapeHtml(field.key)}" min="${field.min}" max="${field.max}" step="1" value="${field.value}"><span class="d">${escapeHtml(wt(field.unit_key))}</span></div></div>`).join('');
    return `<div class="card mt-20"><div class="ch">${escapeHtml(wt(section.titleKey))}</div><div class="cb"><div class="d">${escapeHtml(wt(section.hintKey))}</div>${rows}</div></div>`;
  }).join('');
}
window.renderLimitSettings=renderLimitSettings;

// Значение поля идёт в проверку как есть: приведение к числу превращало бы
// очищенное поле в ноль, а ноль у большинства пределов выключал бы то, что
// они ограничивают.
document.getElementById('limitsBody')?.addEventListener('change',async event=>{
  const field=event.target.closest('input[data-limit]');
  if(!field)return;
  const key=field.dataset.limit;
  const raw=String(field.value||'').trim();
  if(!raw||!limitsModel.withinLimit(key,raw)){
    showToast(limitsModel.limitErrorText(key,wizardLocale,wt));
    field.value=String(limitsModel.limitValue(key));
    return;
  }
  try{
    const saved=await limitsModel.saveLimit(window.tm,key,raw);
    field.value=String(saved);
    applyLimitsToFields();
    // Размер журнала и число видимых строк действуют сразу, а не со
    // следующего события.
    window.renderActivity?.();
  }catch(error){
    // Отказ ядра объясняется его же текстом: границы одни, и объяснение одно.
    showToast(error);
    field.value=String(limitsModel.limitValue(key));
  }
});

// Поля, границы которых заданы пределами: окно отмены отправки и размер первой
// страницы списка. Прежде и то, и другое стояло числом - в атрибутах разметки
// и в мосте.
function applyLimitsToFields(){
  window.corePageSize=limitsModel.limitValue(limitsModel.KEYS.messageFirstPage)??window.corePageSize;
  const undo=document.getElementById('undoSendSeconds');
  if(undo){
    const bounds=window.outboxModel.undoSecondsBounds();
    if(bounds.min!==null)undo.min=String(bounds.min);
    if(bounds.max!==null)undo.max=String(bounds.max);
  }
}

// Перечитать пределы из ядра. Вызывается при старте до первой отрисовки списка.
window.reloadLimitSettings=async function(){
  if(!window.tm?.limitSettings)return;
  try{
    limitsModel.applyLimits(await window.tm.limitSettings());
    applyLimitsToFields();
    renderLimitSettings();
  }catch(error){console.error(error);}
};

const notifyPositionSelect=document.getElementById('notifyPosition');
if(notifyPositionSelect)notifyPositionSelect.onchange=e=>{window.tm?.setNotifyPosition(e.target.value).catch(console.error);};

window.applyCoreSettings=function(settings){
  refreshSystemIntegrationToggles();
  if(closeActionSelect){
    closeActionSelect.value=settings.window_close_action==='exit'?'exit':'tray';
    closeActionSelect.dataset.savedValue=closeActionSelect.value;
  }
  if(minimizeActionSelect){
    const mode=settings.window_minimize_action??(settings.minimize_to_tray==='0'?'both':'tray');
    minimizeActionSelect.value=['taskbar','both'].includes(mode)?mode:'tray';
    minimizeActionSelect.dataset.savedValue=minimizeActionSelect.value;
  }
  try{folderCounterModes=JSON.parse(settings.folder_counters||'{}')||{};}catch(_){folderCounterModes={};}
  try{smartCounterModes=JSON.parse(settings.smart_counters||'{}')||{};}catch(_){smartCounterModes={};}
  window.refreshSmartCounts?.();
  if(settings.external_api_port)document.getElementById('apiPort').value=settings.external_api_port;if(settings.external_api_enabled==='1')window.tm?.startExternalApi(Number(settings.external_api_port)||34981).then(refreshApiSettings).catch(console.error);
  // Без сохранённого значения показываем платформенный дефолт (как в NotifyAnchor).
  if(notifyPositionSelect)notifyPositionSelect.value=settings.notify_position||(/mac/i.test(navigator.platform)?'top-right':'bottom-right');
  if(settings.theme)setTheme(settings.theme,false);
  if(settings.density)setDensity(settings.density,false);
  if(settings.accent)setAccent(settings.accent,false);
  const expert=settings.expert_mode==='1';
  document.getElementById('expertToggle').classList.toggle('on',expert);
  root.setAttribute('data-mode',expert?'expert':'simple');
  if(settings.preview_lines){document.documentElement.style.setProperty('--preview-lines',settings.preview_lines);const sel=document.getElementById('previewLines');if(sel)sel.value=settings.preview_lines;}
  window.applyCalendarHourRange?.(settings.calendar_hour_start||'08:00',settings.calendar_hour_end||'20:00',false);
  // Вид календаря (месяц/неделя/день): восстанавливаем до первой отрисовки данных, чтобы не мигало дефолтом.
  const calendarView=['month','week','day'].includes(settings.calendar_view)?settings.calendar_view:'month';
  document.getElementById('calSection').dataset.cv=calendarView;
  document.querySelectorAll('#calViews button').forEach(b=>b.classList.toggle('on',b.dataset.cv===calendarView));
  if(settings.contacts_view==='table'){document.getElementById('cgrid')?.classList.add('table-view');const sw=document.getElementById('contactViewSwitch');if(sw)sw.querySelectorAll('button').forEach(b=>b.classList.toggle('on',b.dataset.cview==='table'));}
  conversationsEnabled=settings.show_conversations==='1';const convToggle=document.getElementById('conversationsToggle');if(convToggle)convToggle.classList.toggle('on',conversationsEnabled);
  if(settings.sidebar_width)setSidebarWidth(settings.sidebar_width,false);
  if(settings.list_width)setListWidth(settings.list_width,false);
  if(settings.ui_scale)setUiScale(settings.ui_scale,false);
  if(settings.toolbar_layout){try{const state=JSON.parse(settings.toolbar_layout);state.actions?.forEach(action=>{const row=tbList.querySelector(`[data-action="${action.key}"]`);if(row){row.classList.toggle('off',!action.visible);row.querySelector('.toggle').classList.toggle('on',action.visible);row.dataset.labels=action.labels||state.labels||'text';row.querySelector('.action-label-mode').textContent=row.dataset.labels==='icons'?'Только значок':'Значок + текст';tbList.appendChild(row);}});document.querySelectorAll('#toolbarAlign button').forEach(b=>b.classList.toggle('on',b.dataset.align===state.align));applyToolbar();}catch(e){console.error(e);}}
  if(settings.smart_folders_ui){try{const saved=JSON.parse(settings.smart_folders_ui);smartFolders.splice(0,smartFolders.length,...normalizedSmartFolders(saved,true));renderSmartManagement();bindSmartNavigation();persistSmartFolders().then(()=>window.tm.setSetting('smart_folders_ui','')).catch(console.error);}catch(e){console.error(e);}}
  const legacyUnified=Object.entries(settings).filter(([key,value])=>key.startsWith('unified_')&&/^\d+$/.test(key.slice(8))&&(value==='0'||value==='1'));if(legacyUnified.length){window.coreUnifiedSettings=window.coreUnifiedSettings||{};Promise.all(legacyUnified.map(([key,value])=>{const folderId=Number(key.slice(8)),included=value!=='0';window.coreUnifiedSettings[folderId]=included?'1':'0';return window.tm.setUnifiedSource(folderId,included).then(()=>window.tm.setSetting(key,''));})).then(()=>{if(currentSmartIndex!==null)filterSmart(currentSmartIndex,false);}).catch(console.error);}
  if(settings.composer_draft){try{window.pendingComposerDraft=JSON.parse(settings.composer_draft);}catch(e){console.error(e);}}
  if(settings.search_history){try{const saved=JSON.parse(settings.search_history);if(Array.isArray(saved))searchHistory=saved.filter(value=>typeof value==='string').slice(0,10);}catch(e){console.error(e);}}
};
