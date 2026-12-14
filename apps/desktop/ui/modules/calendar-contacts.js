// truemail UI module: calendar-contacts.js
/* calendar */
const cg=document.getElementById('calgrid');
let calendarCursor=new Date();
function parseDavDate(value,localDateOnly=false){
  if(!value)return null;
  const text=localDateOnly?String(value).replace(/^(\d{4})-(\d{2})-(\d{2})$/,'$1$2$3'):String(value);
  const compact=text.match(/^(\d{4})(\d{2})(\d{2})(?:T(\d{2})(\d{2})(\d{2}))?/);
  if(compact){
    const parts=[+compact[1],+compact[2]-1,+compact[3],+(compact[4]||0),+(compact[5]||0),+(compact[6]||0)];
    return /Z$/i.test(value)?new Date(Date.UTC(...parts)):new Date(...parts);
  }
  const date=new Date(value);
  return Number.isNaN(date.getTime())?null:date;
}
function isDateOnlyValue(value){return /^\d{4}-\d{2}-\d{2}$/.test(String(value||''))||/^\d{8}$/.test(String(value||''));}
function occurrenceDateValue(date,dateOnly){return dateOnly?calendarDateKey(date):date.toISOString();}
function expandCalendarEvents(events,rangeStart,rangeEnd,{limit=Infinity,include=()=>true,parseDate=parseDavDate}={}){
  const recurrenceKey=(event,date)=>JSON.stringify([event.calendar_id,event.uid||'',date.getTime()]);
  const overrides=new Map(),output=[];events.filter(event=>event.recurrence_id).forEach(event=>{const date=parseDate(event.recurrence_id);if(date)overrides.set(recurrenceKey(event,date),event);});
  const add=(event,date)=>{
    if(output.length>=limit||date<rangeStart||date>=rangeEnd)return;
    const override=overrides.get(recurrenceKey(event,date));
    const sourceStart=parseDate(event.dtstart),sourceEnd=parseDate(event.dtend);
    const dateOnly=Boolean(event.all_day)||isDateOnlyValue(event.dtstart);
    const dtstart=override?.dtstart||occurrenceDateValue(date,dateOnly);
    const occurrenceStart=parseDate(dtstart);
    let dtend=override?.dtend||event.dtend||null;
    if(!override?.dtend&&sourceStart&&sourceEnd&&sourceEnd>sourceStart&&occurrenceStart){
      dtend=occurrenceDateValue(new Date(occurrenceStart.getTime()+(sourceEnd-sourceStart)),dateOnly);
    }
    const occurrence={...event,...(override||{}),dtstart,dtend};
    if(include(occurrence))output.push(occurrence);
  };
  events.filter(event=>!event.recurrence_id).forEach(event=>{const first=parseDate(event.dtstart);if(!first)return;const excluded=new Set(String(event.exdates||'').split(',').map(value=>parseDate(value)).filter(Boolean).map(date=>date.getTime()));if(!excluded.has(first.getTime()))add(event,first);
    String(event.rdates||'').split(',').map(value=>parseDate(value)).filter(Boolean).forEach(date=>{if(!excluded.has(date.getTime()))add(event,date);});if(!event.rrule)return;
    const rule=Object.fromEntries(String(event.rrule).split(';').map(part=>part.split('=',2)));const frequency=rule.FREQ,interval=Math.max(1,+rule.INTERVAL||1),count=+rule.COUNT||Infinity,until=parseDate(rule.UNTIL)||rangeEnd,byDay=(rule.BYDAY||'').split(',').filter(Boolean).map(value=>value.slice(-2)),byMonthDay=(rule.BYMONTHDAY||'').split(',').map(Number).filter(Number.isFinite);const weekDays=['SU','MO','TU','WE','TH','FR','SA'];let emitted=1,cursor=new Date(first);cursor.setDate(cursor.getDate()+1);for(let scanned=0;output.length<limit&&cursor<=until&&cursor<rangeEnd&&emitted<count&&scanned<36600;scanned++,cursor.setDate(cursor.getDate()+1)){const days=Math.floor((cursor-first)/86400000),months=(cursor.getFullYear()-first.getFullYear())*12+cursor.getMonth()-first.getMonth(),years=cursor.getFullYear()-first.getFullYear();let matches=false;if(frequency==='DAILY')matches=days%interval===0;else if(frequency==='WEEKLY')matches=Math.floor(days/7)%interval===0&&(byDay.length?byDay.includes(weekDays[cursor.getDay()]):cursor.getDay()===first.getDay());else if(frequency==='MONTHLY')matches=months>=0&&months%interval===0&&(byMonthDay.length?byMonthDay.includes(cursor.getDate()):cursor.getDate()===first.getDate());else if(frequency==='YEARLY')matches=years>=0&&years%interval===0&&cursor.getMonth()===first.getMonth()&&cursor.getDate()===first.getDate();if(matches){emitted++;if(!excluded.has(cursor.getTime()))add(event,new Date(cursor));}}
  });
  overrides.forEach(event=>{const date=parseDate(event.dtstart);if(date&&!output.some(item=>item.id===event.id))add(event,date);});return output;
}
function localeName(date,options){return new Intl.DateTimeFormat(wizardLocale||'ru',options).format(date);}
// Заголовок календаря зависит от вида: день - "срд, 20 июля", месяц/неделя - "июль 2026".
// Общая функция, чтобы заголовок совпадал и при клике по кнопке вида, и при восстановлении вида на старте.
function calendarTitleText(view){if(view==='day'){const wd=localeName(calendarCursor,{weekday:'short'}).replace('.','');return `${wizardLocale==='ru'?wd.slice(0,2):wd.slice(0,3)}, ${localeName(calendarCursor,{day:'numeric',month:'long'})}`;}return localeName(calendarCursor,{month:'long',year:'numeric'});}
function calendarDateKey(date){const pad=value=>String(value).padStart(2,'0');return `${date.getFullYear()}-${pad(date.getMonth()+1)}-${pad(date.getDate())}`;}
function upcomingCalendarCount(events,today){
  const parseDate=value=>parseDavDate(value,true);
  const isUpcoming=event=>{
    const start=parseDate(event.dtstart),end=parseDate(event.dtend);
    return event.status!=='cancelled'&&start!==null&&(start>=today||end>today);
  };
  const series=new Map();
  const overridesWithoutUid=[];
  let count=0;
  for(const event of events){
    if(event.status==='cancelled'&&!event.recurrence_id)continue;
    if(event.recurrence_id&&!event.uid){
      overridesWithoutUid.push(event);
      continue;
    }
    if(event.rrule||event.rdates||event.recurrence_id){
      const key=JSON.stringify([event.calendar_id,event.uid||event.id]);
      if(!series.has(key))series.set(key,{master:null,events:[]});
      const group=series.get(key);
      if(!event.recurrence_id)group.master=event;
      group.events.push(event);
    }else if(isUpcoming(event))count++;
  }
  for(const event of overridesWithoutUid){
    const originalStart=parseDate(event.recurrence_id);
    const originalEnd=new Date(originalStart?.getTime()+1);
    // У старой записи сначала ищем подходящую серию без UID. Если её нет,
    // используем серию с UID только при единственном совпадении.
    const matches=[...series.values()].filter(({master})=>originalStart
      &&master&&master.calendar_id===event.calendar_id
      &&expandCalendarEvents([{...master,exdates:null}],originalStart,originalEnd,{limit:1,parseDate}).length);
    const withoutUid=matches.filter(({master})=>!master.uid);
    const candidates=withoutUid.length?withoutUid:matches;
    if(candidates.length===1){
      const [{master,events}]=candidates;
      events.push({...event,uid:master.uid});
    }else if(isUpcoming(event))count++;
  }
  // Каждая серия занимает одно место в счётчике, пока у неё есть встреча.
  for(const {events} of series.values()){
    let duration=0;
    for(const event of events){
      const start=parseDate(event.dtstart),end=parseDate(event.dtend);
      if(start&&end)duration=Math.max(duration,end-start);
    }
    const rangeStart=new Date(today.getTime()-duration);
    if(expandCalendarEvents(events,rangeStart,Infinity,{limit:1,include:isUpcoming,parseDate}).length)count++;
  }
  return count;
}
let calendarNavCountTimer;
function renderCalendarNavCount(events,now=new Date()){
  const count=document.querySelector('[data-nav="calendar"] .count');
  if(!count)return;
  const today=new Date(now.getFullYear(),now.getMonth(),now.getDate());
  count.textContent=upcomingCalendarCount(events,today)||'';
  const tomorrow=new Date(today.getFullYear(),today.getMonth(),today.getDate()+1);
  clearTimeout(calendarNavCountTimer);
  calendarNavCountTimer=setTimeout(()=>{
    if(coreAccounts.length)renderCalendarNavCount(coreCalendarData.events||[]);
  },tomorrow-now);
}
function visibleCalendarEvents(data=coreCalendarData){const calendars=data?.calendars||[],events=data?.events||[];if(!calendars.length)return events;const visibleIds=new Set(calendars.filter(calendar=>calendar.visible!==false).map(calendar=>calendar.id));return events.filter(event=>visibleIds.has(event.calendar_id));}
const calSidebar=document.getElementById('calendarSidebar'),calSidebarList=document.getElementById('calendarSidebarList'),calSidebarToggle=document.getElementById('calSidebarToggle');
function setCalendarSidebarOpen(open){document.getElementById('calSection').classList.toggle('sidebar-open',open);calSidebarToggle.setAttribute('aria-expanded',String(open));calSidebarToggle.dataset.i18nTitle=open?'calendarSidebarHide':'calendarSidebarShow';const english=document.documentElement.lang==='en';calSidebarToggle.title=open?(english?'Hide calendars':'Скрыть календари'):(english?'Show calendars':'Показать календари');localStorage.setItem('calendar_sidebar_open',open?'1':'0');}
async function setCalendarsVisible(ids,visible){const changed=(coreCalendarData.calendars||[]).filter(calendar=>ids.includes(calendar.id));changed.forEach(calendar=>{calendar.visible=visible;});renderCalendarData();try{await Promise.all(changed.map(calendar=>window.tm.setCalendarVisible(calendar.id,visible)));}catch(error){await window.reloadCoreData?.();showToast(error);}}
function calendarSidebarRow(label,color,checked,onChange,className){const row=document.createElement('label');row.className=className;const input=document.createElement('input');input.type='checkbox';input.checked=checked;input.onchange=()=>onChange(input.checked);const dot=document.createElement('span');dot.className=className==='cal-account-title'?'cal-account-dot':'cal-source-dot';dot.style.background=color;const text=document.createElement('span');text.className=className==='cal-account-title'?'cal-account-label':'cal-source-label';text.textContent=label;text.title=label;row.append(input,dot,text);return {row,input};}
function renderCalendarSidebar(){if(!calSidebarList)return;calSidebarList.innerHTML='';const calendars=coreCalendarData.calendars||[];const accounts=[...coreAccounts,...calendars.filter(calendar=>!coreAccounts.some(account=>account.id===calendar.account_id)).map(calendar=>({id:calendar.account_id,email:L('Неизвестный аккаунт','Unknown account')}))].filter((account,index,array)=>array.findIndex(item=>item.id===account.id)===index);accounts.forEach(account=>{const sources=calendars.filter(calendar=>calendar.account_id===account.id);if(!sources.length)return;const group=document.createElement('div');group.className='cal-account';const enabled=sources.filter(calendar=>calendar.visible!==false).length,accountRow=calendarSidebarRow(account.display_name||account.email,accountColorById(account.id),enabled===sources.length,value=>setCalendarsVisible(sources.map(calendar=>calendar.id),value),'cal-account-title');accountRow.input.indeterminate=enabled>0&&enabled<sources.length;group.appendChild(accountRow.row);sources.forEach(calendar=>{const sourceRow=calendarSidebarRow(calendar.name,calendar.color||accountColorById(account.id),calendar.visible!==false,value=>setCalendarsVisible([calendar.id],value),'cal-source');group.appendChild(sourceRow.row);});calSidebarList.appendChild(group);});if(!calendars.length){const empty=document.createElement('div');empty.className='cal-sidebar-empty';empty.textContent=L('Календари ещё синхронизируются…','Calendars are still syncing…');calSidebarList.appendChild(empty);}}
calSidebarToggle.onclick=()=>setCalendarSidebarOpen(!document.getElementById('calSection').classList.contains('sidebar-open'));
document.getElementById('calSidebarClose').onclick=()=>setCalendarSidebarOpen(false);
setCalendarSidebarOpen(localStorage.getItem('calendar_sidebar_open')==='1');
function renderCalendarData(data=coreCalendarData){
  coreCalendarData=data||{calendars:[],events:[]};renderCalendarSidebar();const allEvents=coreCalendarData.events||[],events=visibleCalendarEvents(coreCalendarData),visibleCalendars=(coreCalendarData.calendars||[]).filter(calendar=>calendar.visible!==false);
  const year=calendarCursor.getFullYear(),month=calendarCursor.getMonth(),displayEvents=expandCalendarEvents(events,new Date(year,month-1,20),new Date(year,month+2,10));
  document.getElementById('calTitle').textContent=calendarTitleText(document.getElementById('calSection')?.dataset.cv||'month');
  cg.innerHTML='';const start=(new Date(year,month,1).getDay()+6)%7,days=new Date(year,month+1,0).getDate(),prevDays=new Date(year,month,0).getDate();
  let visibleEvents=0;for(let i=0;i<42;i++){const day=i-start+1,current=i>=start&&day<=days,date=new Date(year,month,current?day:day<1?day:day);const number=current?day:day<1?prevDays+day:day-days;
    const cell=document.createElement('div');cell.className='calcell'+(!current?' other':'')+(new Date().toDateString()===date.toDateString()?' today':'');cell.innerHTML=`<div class="d${current?'':' d-dim'}">${number}</div>`;
    if(current){cell.dataset.date=calendarDateKey(date);cell.onclick=()=>{calendarCursor=new Date(date);};displayEvents.filter(event=>parseDavDate(event.dtstart)?.toDateString()===date.toDateString()).forEach((event,index)=>{visibleEvents++;const item=document.createElement('div');item.className=`ev ev-c${index%4}`;item.dataset.eventId=event.id;item.dataset.eventStart=event.dtstart;item.draggable=true;item.title=L('Перетащите на другую дату','Drag to another date');item.textContent=event.summary;item.style.cssText=eventColorStyle(event);cell.appendChild(item);});}cg.appendChild(cell);}
  const info=document.getElementById('calSyncInfo');if(info){const dated=events.map(event=>({date:parseDavDate(event.dtstart)})).filter(item=>item.date).sort((a,b)=>b.date-a.date),latest=dated[0];info.textContent=L(`${visibleCalendars.length} календаря · ${events.length} событий${visibleEvents?'':latest?' · показать последние':' · событий нет'}`,`${visibleCalendars.length} calendars · ${events.length} events${visibleEvents?'':latest?' · show latest':' · no events'}`);info.classList.toggle('clickable',!visibleEvents&&Boolean(latest));info.onclick=!visibleEvents&&latest?()=>{calendarCursor=new Date(latest.date.getFullYear(),latest.date.getMonth(),1);renderCalendarData();}:null;info.title=!visibleEvents&&latest?L(`Перейти к ${localeName(latest.date,{month:'long',year:'numeric'})}`,`Go to ${localeName(latest.date,{month:'long',year:'numeric'})}`):'';}
  renderWeekDay(events);
  renderCalendarNavCount(allEvents);
}
const WK_HOUR_MIN=32; // минимальная высота часа в px - меньше получасовые события становятся нечитаемыми, дальше включаем прокрутку
let WK_HOUR=48; // высота одного часа в пикселях, пересчитывается под высоту области показа и число рабочих часов (зеркалится в --wk-hour в CSS)
let calendarHourStartMinutes=8*60,calendarHourEndMinutes=20*60;
function parseCalendarClock(value,fallback){const match=String(value||'').match(/^(\d{2}):(\d{2})$/);if(!match)return fallback;const minutes=Number(match[1])*60+Number(match[2]);return Number.isFinite(minutes)&&minutes>=0&&minutes<24*60?minutes:fallback;}
function calendarRangeHeight(){return (calendarHourEndMinutes-calendarHourStartMinutes)/60*WK_HOUR;}
// Высота часа = доступная высота вида (неделя/день) / число отображаемых часов, чтобы сетка
// заполняла всю область без пустого хвоста и без лишней прокрутки. Меряем контейнер активного
// вида (у недели и дня одна и та же область), при недоступности/скрытости - оставляем текущее значение.
function computeWkHour(){
  const view=document.getElementById('calSection')?.dataset.cv,hours=(calendarHourEndMinutes-calendarHourStartMinutes)/60;
  const container=document.querySelector(view==='day'?'#calday .wk-scroll':'#calweek .wk-scroll');
  if(!container||!(hours>0))return;
  const available=container.clientHeight;
  if(available>0)WK_HOUR=Math.max(WK_HOUR_MIN,Math.floor(available/hours));
  document.getElementById('calSection')?.style.setProperty('--wk-hour',`${WK_HOUR}px`);
}
window.applyCalendarHourRange=function(startValue='08:00',endValue='20:00',persist=false){const startInput=document.getElementById('calendarHourStart'),endInput=document.getElementById('calendarHourEnd'),status=document.getElementById('calendarHoursStatus'),start=parseCalendarClock(startValue,8*60),end=parseCalendarClock(endValue,20*60);if(startInput)startInput.value=startValue;if(endInput)endInput.value=endValue;if(startInput&&endInput){startInput.max=endInput.value;endInput.min=startInput.value;}if(start>=end){if(status){status.textContent=L('Время «с» должно быть раньше времени «по».','Start time must be earlier than end time.');status.dataset.kind='error';}return false;}calendarHourStartMinutes=start;calendarHourEndMinutes=end;if(status){status.textContent='';status.dataset.kind='';}if(persist){window.tm?.setSetting('calendar_hour_start',startValue).catch(console.error);window.tm?.setSetting('calendar_hour_end',endValue).catch(console.error);renderWeekDay(visibleCalendarEvents());}return true;};
const calendarHourStartInput=document.getElementById('calendarHourStart'),calendarHourEndInput=document.getElementById('calendarHourEnd');
if(calendarHourStartInput&&calendarHourEndInput){const applyHours=()=>window.applyCalendarHourRange(calendarHourStartInput.value,calendarHourEndInput.value,true);calendarHourStartInput.onchange=applyHours;calendarHourEndInput.onchange=applyHours;}
// Интервал события: начало и конец (dtend или +30 мин по умолчанию).
function eventInterval(event){const start=parseDavDate(event.dtstart);if(!start)return null;let end=event.dtend?parseDavDate(event.dtend):null;if(!end||end<=start)end=new Date(start.getTime()+30*60000);return {event,start,end};}
// Раскладка пересекающихся событий по колонкам: каждое кладём в первую свободную
// колонку кластера; ширина колонки = 100%/число колонок кластера. Наложений нет.
function layoutColumns(items){
  const sorted=items.map(it=>({...it,s:it.start.getTime(),e:it.end.getTime()})).sort((a,b)=>a.s-b.s||a.e-b.e);
  let cluster=[],clusterEnd=-Infinity;
  const flush=()=>{const colEnds=[];cluster.forEach(it=>{let col=0;for(;col<colEnds.length;col++)if(colEnds[col]<=it.s)break;it.col=col;colEnds[col]=it.e;});const cols=colEnds.length;cluster.forEach(it=>it.cols=cols);};
  sorted.forEach(it=>{if(it.s>=clusterEnd&&cluster.length){flush();cluster=[];clusterEnd=-Infinity;}cluster.push(it);clusterEnd=Math.max(clusterEnd,it.e);});
  if(cluster.length)flush();
  return sorted;
}
// HTML событий одного дня: top/height по времени, left/width по колонкам.
function renderDayColumn(dayStart,items){
  const viewStart=new Date(dayStart);viewStart.setMinutes(calendarHourStartMinutes);const viewEnd=new Date(dayStart);viewEnd.setMinutes(calendarHourEndMinutes);
  const clipped=items.map(it=>({...it,start:it.start<viewStart?viewStart:it.start,end:it.end>viewEnd?viewEnd:it.end})).filter(it=>it.end>it.start);
  return layoutColumns(clipped).map(it=>{
    const minutesTop=(it.start-viewStart)/60000;
    const durationMin=Math.max((it.end-it.start)/60000,20);
    const top=minutesTop/60*WK_HOUR,height=durationMin/60*WK_HOUR;
    const width=100/it.cols,left=it.col*width;
    const color=eventAccountColor(it.event);
    const paint=color?`border-left:3px solid ${color};background:${color}22;`:'';
    const style=`top:${top}px;height:${Math.max(height-2,16)}px;left:calc(${left}% + 2px);width:calc(${width}% - 4px);${paint}`;
    return `<div class="wk-ev" draggable="true" data-event-id="${it.event.id}" data-event-start="${escapeHtml(it.event.dtstart)}" style="${style}" title="${escapeHtml(L('Перетащите на другое время','Drag to another time'))}">${escapeHtml(it.event.summary)}</div>`;
  }).join('');
}
function timesColumn(){let out=`<div class="wk-times" style="min-height:${calendarRangeHeight()}px">`;for(let minute=calendarHourStartMinutes;minute<calendarHourEndMinutes;minute+=60){const hour=Math.floor(minute/60),mins=minute%60,top=(minute-calendarHourStartMinutes)/60*WK_HOUR;out+=`<div class="wk-tlabel" style="top:${top}px">${String(hour).padStart(2,'0')}:${String(mins).padStart(2,'0')}</div>`;}return out+'</div>';}
function renderWeekDay(events){
  computeWkHour();
  const base=new Date(calendarCursor),monday=new Date(base);monday.setDate(base.getDate()-((base.getDay()+6)%7));
  const expanded=expandCalendarEvents(events,new Date(monday.getFullYear(),monday.getMonth(),monday.getDate()-1),new Date(monday.getFullYear(),monday.getMonth(),monday.getDate()+9));
  const intervals=expanded.map(eventInterval).filter(Boolean);
  const dayItems=(d)=>{const next=new Date(d.getFullYear(),d.getMonth(),d.getDate()+1);return intervals.filter(it=>it.start<next&&it.end>d);};
  // Неделя
  let head='<div class="wk-corner"></div>',cols='';
  for(let i=0;i<7;i++){const d=new Date(monday);d.setDate(monday.getDate()+i);const wd=localeName(d,{weekday:'short'}).replace('.','');const today=new Date().toDateString()===d.toDateString();head+=`<div class="wk-dayhd${today?' today':''}">${wizardLocale==='ru'?wd.slice(0,2):wd.slice(0,3)}<b>${d.getDate()}</b></div>`;const day=new Date(d.getFullYear(),d.getMonth(),d.getDate());cols+=`<div class="wk-daycol" data-date="${calendarDateKey(day)}" style="min-height:${calendarRangeHeight()}px">${renderDayColumn(day,dayItems(day))}</div>`;}
  document.getElementById('calweek').innerHTML=`<div class="wk-head">${head}</div><div class="wk-scroll">${timesColumn()}<div class="wk-cols">${cols}</div></div>`;
  // День
  const dayD=new Date(base.getFullYear(),base.getMonth(),base.getDate()),dToday=new Date().toDateString()===base.toDateString(),dwd=localeName(base,{weekday:'short'}).replace('.','');
  document.getElementById('calday').innerHTML=`<div class="wk-head wk-head-day"><div class="wk-corner"></div><div class="wk-dayhd${dToday?' today':''}">${wizardLocale==='ru'?dwd.slice(0,2):dwd.slice(0,3)}<b>${base.getDate()}</b></div></div><div class="wk-scroll">${timesColumn()}<div class="wk-cols wk-cols-day"><div class="wk-daycol" data-date="${calendarDateKey(dayD)}" style="min-height:${calendarRangeHeight()}px">${renderDayColumn(dayD,dayItems(dayD))}</div></div></div>`;
}
// Один обработчик на весь модуль (не внутри renderWeekDay - иначе слушатели копились бы
// при каждой перерисовке): пересчитываем высоту часа при ресайзе окна, только если сейчас
// показан вид неделя/день (в месяце сетка адаптивна чисто через CSS grid, JS не нужен).
let calResizeTimer=null;
window.addEventListener('resize',()=>{
  clearTimeout(calResizeTimer);
  calResizeTimer=setTimeout(()=>{if(document.getElementById('calSection')?.dataset.cv!=='month')renderWeekDay(visibleCalendarEvents());},150);
});
function escapeHtml(value){return String(value||'').replace(/[&<>"']/g,ch=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[ch]));}
// Цвет события = цвет его аккаунта (через календарь), как у писем в списке.
function eventAccountColor(event){const cal=(coreCalendarData.calendars||[]).find(item=>item.id===event.calendar_id);return cal?accountColorById(cal.account_id):null;}
function eventColorStyle(event){const color=eventAccountColor(event);return color?`border-left:3px solid ${color};background:${color}22`:'';}
const calendarSection=document.getElementById('calSection');
calendarSection.addEventListener('dragstart',event=>{const item=event.target.closest('.ev,.wk-ev');if(!item)return;item.classList.add('dragging');event.dataTransfer.effectAllowed='move';event.dataTransfer.setData('application/x-truemail-event',JSON.stringify({id:Number(item.dataset.eventId),start:item.dataset.eventStart}));});
calendarSection.addEventListener('dragend',event=>{event.target.closest('.ev,.wk-ev')?.classList.remove('dragging');calendarSection.querySelectorAll('.drop-hi').forEach(item=>item.classList.remove('drop-hi'));});
calendarSection.addEventListener('dragover',event=>{const target=event.target.closest('.calcell[data-date],.wk-daycol[data-date]');if(!target)return;event.preventDefault();event.dataTransfer.dropEffect='move';calendarSection.querySelectorAll('.drop-hi').forEach(item=>item.classList.toggle('drop-hi',item===target));});
calendarSection.addEventListener('dragleave',event=>{const target=event.target.closest('.calcell[data-date],.wk-daycol[data-date]');if(target&&!target.contains(event.relatedTarget))target.classList.remove('drop-hi');});
calendarSection.addEventListener('drop',event=>{const target=event.target.closest('.calcell[data-date],.wk-daycol[data-date]');if(!target)return;event.preventDefault();target.classList.remove('drop-hi');let payload;try{payload=JSON.parse(event.dataTransfer.getData('application/x-truemail-event'));}catch(_){return;}let destination=target.dataset.date;if(target.classList.contains('wk-daycol')){const match=destination.match(/^(\d{4})-(\d{2})-(\d{2})$/),date=new Date(+match[1],+match[2]-1,+match[3]),minutes=Math.max(calendarHourStartMinutes,Math.min(calendarHourEndMinutes-15,calendarHourStartMinutes+Math.round(((event.clientY-target.getBoundingClientRect().top)/WK_HOUR*60)/15)*15));date.setMinutes(minutes);destination=date.toISOString();}window.calendarDropJustHappened=true;setTimeout(()=>{window.calendarDropJustHappened=false;},100);window.prepareCalendarEventMove?.(payload.id,payload.start,destination);});
// Перейти в раздел календаря на дату события (вызывается из своего уведомления
// об изменении встречи через bridge). startIso уже пришла свежей из БД на
// момент клика (см. notify_open в Rust) - искать событие в coreCalendarData
// не нужно, достаточно просто встать курсором на присланную дату.
window.openCalendarEventById=function(eventId,startIso){
  goCal();
  const date=startIso?parseDavDate(startIso):null;
  if(!date)return;
  calendarCursor=new Date(date);
  const view=document.getElementById('calSection')?.dataset.cv||'month';
  if(view==='month')renderCalendarData();
  else{renderWeekDay(visibleCalendarEvents());document.getElementById('calTitle').textContent=calendarTitleText(view);}
};

/* contacts */
const cts=[];
const cgrid=document.getElementById('cgrid');
cts.forEach(([n,e,c])=>{const ini=n.split(' ').map(x=>x[0]).join('');const card=document.createElement('div');card.className='ccard';
  card.innerHTML=`<span class="ava ava-c${c}">${ini}</span><div><div class="cn">${n}</div><div class="ce">${e}</div></div>`;cgrid.appendChild(card);});

/* nav sections (mail/calendar/contacts) */
document.querySelectorAll('.navitem[data-nav]').forEach(n=>n.onclick=()=>{
  document.querySelectorAll('.navitem').forEach(x=>x.classList.remove('active'));n.classList.add('active');
  const app=document.getElementById('app'),enteringCalendar=n.dataset.nav==='calendar'&&!app.classList.contains('calmode');
  app.classList.toggle('calmode',n.dataset.nav==='calendar');app.classList.toggle('contactsmode',n.dataset.nav==='contacts');
  // При первом входе в раздел календаря сетка недели/дня могла быть отрисована ещё скрытой
  // (высота области = 0), поэтому пересчитываем высоту часа теперь, когда область уже видна.
  if(enteringCalendar&&document.getElementById('calSection')?.dataset.cv!=='month')renderWeekDay(visibleCalendarEvents());});
/* account collapse */
// Делегирование: работает и для аккаунтов, отрисованных динамически после загрузки.
function accountNavIsOpen(accountId){try{const saved=JSON.parse(localStorage.getItem('account_nav_open')||'{}');return saved[String(accountId)]!==false;}catch(_){return true;}}
function saveAccountNavOpen(accountId,open){try{const saved=JSON.parse(localStorage.getItem('account_nav_open')||'{}');saved[String(accountId)]=open;localStorage.setItem('account_nav_open',JSON.stringify(saved));}catch(_){}}
document.addEventListener('click',event=>{const h=event.target.closest('.acc-h');if(!h)return;const open=h.classList.toggle('open');h.nextElementSibling?.classList.toggle('open',open);if(h.dataset.accountId)saveAccountNavOpen(h.dataset.accountId,open);});

/* collapsible sidebar groups */
document.querySelectorAll('.nav .navlabel').forEach(lbl=>{
  lbl.classList.add('clp');
  const chev=document.createElement('span');chev.className='clp-chev';chev.innerHTML=ic.down;lbl.insertBefore(chev,lbl.firstChild);
  lbl.addEventListener('click',e=>{ if(e.target.closest('.add'))return;
    lbl.classList.toggle('collapsed');const hide=lbl.classList.contains('collapsed');let el=lbl.nextElementSibling;
    while(el&&!el.classList.contains('navlabel')){ if(el.classList.contains('navitem')||el.classList.contains('acc-h')||el.classList.contains('acc-sub'))el.classList.toggle('grouphide',hide); el=el.nextElementSibling; } });
});

/* custom right-click menu (suppress browser default) */
const ctxmenu=document.getElementById('ctxmenu'),ctxsmart=document.getElementById('ctxsmart'),ctxfolder=document.getElementById('ctxfolder'),ctxcontact=document.getElementById('ctxcontact'),ctxtag=document.getElementById('ctxtag');
let contextFolder=null,contextFolderOpen=null,contextContact=null,contextTag=null;
// Единая точка закрытия вспомогательных меню (specs/single-popup-menu.md).
// Реестр знает, где искать узел каждого меню и как его закрыть; решение о том,
// что закрыть, принимает чистый модуль popup-menus.js. Узлы ищутся лениво: часть
// меню создаётся модулями, которые подключаются позже этого файла.
const POPUP_MENU_REGISTRY={
  message:{find:()=>[ctxmenu],isOpen:n=>n.classList.contains('open'),close:n=>n.classList.remove('open')},
  smart:{find:()=>[ctxsmart],isOpen:n=>n.classList.contains('open'),close:n=>n.classList.remove('open')},
  folder:{find:()=>[ctxfolder],isOpen:n=>n.classList.contains('open'),close:n=>n.classList.remove('open')},
  tag:{find:()=>[ctxtag],isOpen:n=>n.classList.contains('open'),close:n=>n.classList.remove('open')},
  contact:{find:()=>[ctxcontact],isOpen:n=>n.classList.contains('open'),close:n=>n.classList.remove('open')},
  attachment:{find:()=>[...document.querySelectorAll('.att-menu:not(.flag-menu)')],isOpen:()=>true,close:n=>n.remove()},
  flag:{find:()=>[...document.querySelectorAll('.flag-menu')],isOpen:()=>true,close:n=>n.remove()},
  more:{find:()=>[document.getElementById('threadMoreMenu')],isOpen:n=>n.classList.contains('open'),close:n=>{n.classList.remove('open');document.getElementById('threadMoreButton')?.setAttribute('aria-expanded','false');}},
  filter:{find:()=>[document.getElementById('filterMenu')],isOpen:n=>!n.classList.contains('hidden'),close:n=>n.classList.add('hidden')},
  sort:{find:()=>[document.getElementById('sortMenu')],isOpen:n=>!n.classList.contains('hidden'),close:n=>n.classList.add('hidden')},
  icon:{find:()=>[document.getElementById('smartIcons')],isOpen:n=>!n.classList.contains('hidden'),close:n=>n.classList.add('hidden')},
  color:{find:()=>[...document.querySelectorAll('.color-grid')],isOpen:n=>!n.classList.contains('hidden'),close:n=>n.classList.add('hidden')},
};
// Элемент, для которого открыто текущее меню: по нему отличаем повторный правый
// клик по тому же письму или папке от клика по соседнему (S-004).
let popupMenuAnchor={id:null,key:null};
// Меняется при каждом открытии и закрытии меню. Подменю меток ждёт ответа ядра
// и по этому счётчику узнаёт, что за время ожидания состав меню сменился.
let popupMenuEpoch=0;
function popupMenuNodes(id){return (POPUP_MENU_REGISTRY[id]?.find()||[]).filter(Boolean);}
function popupMenuIsOpen(id){const entry=POPUP_MENU_REGISTRY[id];return popupMenuNodes(id).some(node=>entry.isOpen(node));}
function openPopupMenuIds(){return POPUP_MENU_IDS.filter(popupMenuIsOpen);}
// Отсутствующий узел не мешает закрыть остальные меню (S-019).
// The letter the context menu of the list was opened for. It is active only
// while the menu is open: the reading pane acts on the letter it shows.
let contextLetter=null;
window.contextMenuLetter=()=>contextLetter;
function closePopupMenus(ids){
  const closing=withDependentMenus(ids);
  closing.forEach(id=>{const entry=POPUP_MENU_REGISTRY[id];if(!entry)return;popupMenuNodes(id).forEach(node=>{if(entry.isOpen(node)){entry.close(node);popupMenuEpoch++;}});});
  if(closing.includes('message'))window.restoreActiveToShown?.();
}
function applyPopupMenuAction(action){const plan=planPopupMenus(openPopupMenuIds(),action);closePopupMenus(plan.close);return plan;}
// Вызывается перед показом любого меню семейства: закрывает все прочие (S-002).
// key - элемент, к которому привязано меню; hover - открытие подменю наведением.
function openPopupMenu(id,key=null,hover=false){
  const sameTarget=popupMenuAnchor.id===id&&popupMenuAnchor.key===key&&key!==null&&popupMenuIsOpen(id);
  const plan=applyPopupMenuAction({type:'open',id,sameTarget,hover});
  popupMenuEpoch++;
  if(!hover)popupMenuAnchor={id,key};
  return plan;
}
// Какое меню содержит узел: клик внутри открытого меню закрывают его пункты, а
// не общий обработчик (S-014, S-015).
function popupMenuAtNode(node){return openPopupMenuIds().find(id=>popupMenuNodes(id).some(menu=>menu.contains(node)))||null;}
// Escape: пока открыто хотя бы одно меню, модальные окна не трогаем (S-011, S-012).
// Событие помечаем, чтобы второй обработчик Escape не закрыл окно следом.
function handlePopupMenusEscape(event){
  if(event?.popupMenusClosed)return true;
  if(!openPopupMenuIds().length)return false;
  applyPopupMenuAction({type:'escape'});
  popupMenuAnchor={id:null,key:null};
  if(event)event.popupMenusClosed=true;
  return true;
}
function posMenu(menu,e){menu.classList.add('open');const w=menu.offsetWidth,h=menu.offsetHeight;menu.style.left=Math.max(8,Math.min(e.clientX,window.innerWidth-w-8))+'px';menu.style.top=Math.max(8,Math.min(e.clientY,window.innerHeight-h-8))+'px';}
document.addEventListener('contextmenu',e=>{if(e.target.closest('input,textarea,select,[contenteditable="true"]'))return;e.preventDefault();
  // Разделитель закреплённой части и заголовок группы дел занимают строку
  // списка, но письмом не являются: без номера письма меню открывалось бы для
  // ранее выбранного письма с пунктами удаления и снятия флажка.
  const msg=e.target.closest('.msg[data-message-id]'),smart=e.target.closest('[data-smart-index]'),contactCard=e.target.closest('.ccard[data-contact-id]'),tagRow=e.target.closest('.tag-row');
  if(msg){const id=Number(msg.dataset.messageId);openPopupMenu('message',`message:${id}`);contextLetter=messages.find(item=>item.id===id)||currentMessageRows.find(item=>item?.id===id)||lastListRows.find(item=>item?.id===id)||null;
    // The row is still on the screen, but the letter is gone from the data: the menu would act on another letter.
    if(!contextLetter){closePopupMenus(['message']);return;}
    activeMessage=contextLetter;buildContextMenu();posMenu(ctxmenu,e);}else if(tagRow){contextTag=coreTags.find(tag=>tag.id===Number(tagRow.dataset.tagId))||null;if(contextTag){openPopupMenu('tag',`tag:${contextTag.id}`);posMenu(ctxtag,e);}}else if(smart){openPopupMenu('smart',`smart:${smart.dataset.smartIndex}`);ctxsmart.dataset.index=smart.dataset.smartIndex;window.syncSmartContextMenu?.(Number(smart.dataset.smartIndex));posMenu(ctxsmart,e);}else if(contactCard){contextContact=coreContacts.find(contact=>contact.id===Number(contactCard.dataset.contactId))||null;if(contextContact){openPopupMenu('contact',`contact:${contextContact.id}`);const hasEmail=Boolean(contextContact.emails?.[0]?.email);ctxcontact.querySelectorAll('[data-contact-action="compose"],[data-contact-action="copy"]').forEach(item=>item.classList.toggle('disabled',!hasEmail));posMenu(ctxcontact,e);}}else{applyPopupMenuAction({type:'outside'});popupMenuAnchor={id:null,key:null};} });
// Меню, которые остаются открытыми при клике внутри них: в фильтре стоят поле
// ввода и переключатели, в подменю меток за одно открытие отмечают несколько
// меток (S-015). Остальные закрываются выбранным пунктом (S-022) - на своих
// обработчиках пунктов это не держится: smart-rules.js переписывает onclick
// пунктов меню умной папки своим действием.
const POPUP_MENUS_KEEP_ON_INNER_CLICK=new Set(['filter','flag']);
document.addEventListener('click',event=>{
  const inside=popupMenuAtNode(event.target);
  if(inside){
    if(POPUP_MENUS_KEEP_ON_INNER_CLICK.has(inside)||event.target.closest('.tmi-check'))return;
    closePopupMenus([inside]);
  }else{
    applyPopupMenuAction({type:'outside'});
  }
  popupMenuAnchor={id:null,key:null};
});
// Esc закрывает верхнее открытое окно: сначала вспомогательные меню, затем
// модалки, и только когда над мастером ничего не осталось - повторный мастер
// первичной настройки (setup-wizard-exit.md, S-006, S-011). Проверка мастера
// встроена последним шагом в этот же единый обработчик, а не заведена
// отдельным слушателем keydown.
document.addEventListener('keydown',e=>{
  if(e.key!=='Escape')return;
  if(handlePopupMenusEscape(e))return;
  const overlays=[...document.querySelectorAll('.raw-overlay,.overlay.open')];
  const top=overlays[overlays.length-1];
  if(top){
    e.preventDefault();
    // .raw-overlay всегда создаётся заново - его можно удалять. Постоянные окна
    // (.overlay: auxOverlay, smartOverlay, linkOverlay и др.) только скрываем,
    // иначе повторно не откроются. Динамические .overlay закрываем их же кнопкой.
    if(top.classList.contains('raw-overlay')){top.remove();return;}
    const closer=top.querySelector('.label-cancel,.template-close,.snooze-cancel,.confirm-cancel');
    if(closer)closer.click();else top.classList.remove('open');
    return;
  }
  const wizardState=window.wizardEscapeState?.();
  const editingField=Boolean(document.activeElement?.closest?.('#welcomeView')&&document.activeElement.matches('input,textarea,select,[contenteditable="true"]'));
  if(wizardExit.wizardEscapeAction({wizardOpen:wizardState?.wizardOpen,wizardExitAvailable:wizardState?.wizardExitAvailable,editingField})==='wizard'){
    e.preventDefault();
    window.closeWizard?.();
  }
});
[ctxsmart,ctxfolder,ctxcontact,ctxtag].forEach(m=>m.querySelectorAll('.tmi:not(.tmi-check)').forEach(i=>i.onclick=()=>m.classList.remove('open')));
ctxtag.querySelectorAll('[data-tag-action]').forEach(item=>item.addEventListener('click',async()=>{if(!contextTag)return;const action=item.dataset.tagAction;if(action==='open'){filterTag(contextTag);return;}if(action==='edit'){openLabelEditor(contextTag);return;}if(action==='delete'){if(!await confirmAction(L(`Удалить метку «${contextTag.name}»? Она снимется со всех писем.`,`Delete tag "${contextTag.name}"? It will be removed from all messages.`)))return;try{await window.tm.deleteLabel(contextTag.id);if(currentTagName===contextTag.name)currentTagName=null;await window.reloadCoreData();showToast(L('Метка удалена','Tag deleted'));}catch(error){showToast(error);}}}));
// Создание тега и сворачивание раздела.
document.getElementById('addTag')?.addEventListener('click',()=>openLabelCreator(null));
// Меню флажков (пользовательских меток) для письма.
// Номер открытия подменю меток: список меток приходит из ядра асинхронно, и к
// этому моменту родительское меню может закрыться, а подменю - открыться заново
// от другого пункта. Узел добавляем, только если наше открытие последнее (S-010).
let flagMenuTicket=0;
async function openFlagMenu(message,event,hover=false){
  if(!message){showToast(L('Сначала выберите письмо','Select a message first'));return;}
  const ticket=++flagMenuTicket;
  openPopupMenu('flag',`flag:${message.id}`,hover);
  const epoch=popupMenuEpoch;
  let labels=[],active=[];
  try{[labels,active]=await Promise.all([window.tm.listLabels(),window.tm.messageLabelIds(message.id)]);}catch(error){showToast(error);return;}
  // Родитель закрылся, сменился на меню другого письма или подменю открывали
  // заново - показывать нечего (S-009).
  if(ticket!==flagMenuTicket||epoch!==popupMenuEpoch)return;
  if(hover&&(!popupMenuIsOpen('message')||popupMenuAnchor.key!==`message:${message.id}`))return;
  const activeSet=new Set(active);
  // Имена меток - пользовательские данные: словарь автоперевода их не трогает.
  const menu=document.createElement('div');menu.className='att-menu flag-menu';menu.dataset.noI18n='1';
  labels.forEach(label=>{
    const item=document.createElement('button');item.type='button';item.className='flag-item';
    item.innerHTML='<span class="flag-dot"></span><span class="flag-name"></span><span class="flag-check"></span>';
    item.querySelector('.flag-dot').style.background=label.color||'#888';
    item.querySelector('.flag-name').textContent=label.name;
    item.querySelector('.flag-check').textContent=activeSet.has(label.id)?'✓':'';
    item.onclick=async e=>{e.stopPropagation();const on=!activeSet.has(label.id);try{await window.tm.toggleMessageLabel(message.id,label.id,on);if(on)activeSet.add(label.id);else activeSet.delete(label.id);item.querySelector('.flag-check').textContent=on?'✓':'';await window.reloadCoreData?.();}catch(error){showToast(error);}};
    menu.appendChild(item);
  });
  if(labels.length){const sep=document.createElement('div');sep.className='tmsep';menu.appendChild(sep);}
  const create=document.createElement('button');create.type='button';create.className='flag-item flag-create';create.innerHTML=`<span class="flag-dot flag-dot-new"></span><span>${L('Создать метку…','Create label…')}</span>`;
  create.onclick=e=>{e.stopPropagation();menu.remove();openLabelCreator(message);};
  menu.appendChild(create);
  document.querySelectorAll('.flag-menu').forEach(node=>node.remove());
  document.body.appendChild(menu);
  const w=menu.offsetWidth,h=menu.offsetHeight;
  menu.style.left=Math.min(event.clientX,innerWidth-w-8)+'px';menu.style.top=Math.min(event.clientY,innerHeight-h-8)+'px';
}
// Создание метки: имя + цвет (16 нейтральных).
function openLabelCreator(message){
  const overlay=document.createElement('div');overlay.className='raw-overlay';
  overlay.innerHTML=`<div class="label-box"><h3>${L('Новая метка','New label')}</h3><input class="inp label-name" placeholder="${L('Название метки','Label name')}" maxlength="40"><div class="label-colors"></div><div class="label-actions"><button type="button" class="btn label-cancel">${L('Отмена','Cancel')}</button><button type="button" class="btn primary label-save">${L('Создать','Create')}</button></div></div>`;
  document.body.appendChild(overlay);
  let chosen=ACCOUNT_COLORS[0];
  const colors=overlay.querySelector('.label-colors');
  ACCOUNT_COLORS.forEach((color,index)=>{const swatch=document.createElement('button');swatch.type='button';swatch.className='color-swatch'+(index===0?' on':'');swatch.style.background=color;swatch.onclick=()=>{chosen=color;colors.querySelectorAll('.color-swatch').forEach(item=>item.classList.toggle('on',item===swatch));};colors.appendChild(swatch);});
  const close=()=>overlay.remove();
  overlay.querySelector('.label-cancel').onclick=close;
  overlay.onclick=e=>{if(e.target===overlay)close();};
  overlay.querySelector('.label-save').onclick=async()=>{const name=overlay.querySelector('.label-name').value.trim();if(!name){showToast(L('Введите название метки','Enter a label name'));return;}try{const id=await window.tm.createLabel(name,chosen);if(message)await window.tm.toggleMessageLabel(message.id,id,true);await window.reloadCoreData?.();close();showToast(L('Метка создана','Label created'));}catch(error){showToast(error);}};
  overlay.querySelector('.label-name').focus();
}
// Редактор существующего тега: имя, цвет, удаление.
function openLabelEditor(label){
  const overlay=document.createElement('div');overlay.className='raw-overlay';
  overlay.innerHTML=`<div class="label-box"><h3>${L('Метка','Tag')}</h3><input class="inp label-name" placeholder="${L('Название метки','Label name')}" maxlength="40"><div class="label-colors"></div><div class="label-actions"><button type="button" class="btn danger-btn label-delete">${L('Удалить','Delete')}</button><span class="grow"></span><button type="button" class="btn label-cancel">${L('Отмена','Cancel')}</button><button type="button" class="btn primary label-save">${L('Сохранить','Save')}</button></div></div>`;
  document.body.appendChild(overlay);
  overlay.querySelector('.label-name').value=label.name||'';
  let chosen=label.color||ACCOUNT_COLORS[0];
  const colors=overlay.querySelector('.label-colors');
  ACCOUNT_COLORS.forEach(color=>{const swatch=document.createElement('button');swatch.type='button';swatch.className='color-swatch'+(color===chosen?' on':'');swatch.style.background=color;swatch.onclick=()=>{chosen=color;colors.querySelectorAll('.color-swatch').forEach(item=>item.classList.toggle('on',item===swatch));};colors.appendChild(swatch);});
  const close=()=>overlay.remove();
  overlay.querySelector('.label-cancel').onclick=close;
  overlay.onclick=e=>{if(e.target===overlay)close();};
  overlay.querySelector('.label-delete').onclick=async()=>{if(!await confirmAction(L(`Удалить метку «${label.name}»? Она снимется со всех писем.`,`Delete tag "${label.name}"? It will be removed from all messages.`)))return;try{await window.tm.deleteLabel(label.id);if(currentTagName===label.name)currentTagName=null;await window.reloadCoreData?.();close();showToast(L('Метка удалена','Tag deleted'));}catch(error){showToast(error);}};
  overlay.querySelector('.label-save').onclick=async()=>{const name=overlay.querySelector('.label-name').value.trim();if(!name){showToast(L('Введите название метки','Enter a label name'));return;}try{await window.tm.updateLabel(label.id,name,chosen);if(currentTagName===label.name)currentTagName=name;await window.reloadCoreData?.();close();showToast(L('Метка обновлена','Tag updated'));}catch(error){showToast(error);}};
  overlay.querySelector('.label-name').focus();
}
// ПКМ-меню письма = все действия панели письма (tbActions, даже выключенные) + доп.
function buildContextMenu(){
  ctxmenu.innerHTML='';
  // A draft is an unsent letter: the menu offers sending instead of replies.
  const draft=draftMessageModel.isDraftMessage(activeMessage,coreFolders);
  if(draft){const item=document.createElement('div');item.className='tmi';item.dataset.contextAction='send-draft';item.innerHTML=`<i data-i="send"></i>${escapeHtml(L('Отправить','Send'))}`;ctxmenu.appendChild(item);}
  if(draft){const item=document.createElement('div');item.className='tmi';item.dataset.contextAction='edit-draft';item.innerHTML=`<i data-i="edit"></i>${escapeHtml(L('Редактировать черновик','Edit draft'))}`;ctxmenu.appendChild(item);}
  tbActions.filter(action=>!draft||draftMessageModel.DRAFT_ACTIONS.has(action.k)).forEach(action=>{const item=document.createElement('div');item.className='tmi';item.dataset.contextAction=action.k;item.innerHTML=`<i data-i="${action.i||action.k}"></i>${escapeHtml(tbLabel(action))}`;ctxmenu.appendChild(item);});
  const sep=document.createElement('div');sep.className='tmsep';ctxmenu.appendChild(sep);
  (smartIsEnglish()?[['flag','flag','Add tag'],['important-toggle','check','Set or clear flag'],['pin-message','pin','Pin or unpin'],['task-edit','cal','Remind about message'],['raw','edit','View source'],['eml','download','Save as .eml'],['create-rule','filter','Create rule'],['block-sender','shield','Block sender'],['ignore-conversation','snooze','Ignore conversation'],['sweep-sender','trash','Clean up by sender'],['delete-forever','trash','Delete permanently']]:[['flag','flag','Добавить метку'],['important-toggle','check','Поставить или снять флажок'],['pin-message','pin','Закрепить или открепить'],['task-edit','cal','Напомнить о письме'],['raw','edit','Исходный текст'],['eml','download','Сохранить как .eml'],['create-rule','filter','Создать правило'],['block-sender','shield','Заблокировать отправителя'],['ignore-conversation','snooze','Игнорировать переписку'],['sweep-sender','trash','Автоочистка по отправителю'],['delete-forever','trash','Удалить навсегда']]).filter(([act])=>!draft||draftMessageModel.DRAFT_ACTIONS.has(act)).forEach(([act,icon,label])=>{const item=document.createElement('div');item.className='tmi'+(act==='flag'?' has-submenu':'');item.dataset.contextAction=act;item.innerHTML=`<i data-i="${icon}"></i>${label}`;if(act==='flag')item.addEventListener('mouseenter',()=>{if(activeMessage){const rect=item.getBoundingClientRect();openFlagMenu(activeMessage,{clientX:rect.right+2,clientY:rect.top},true);}});ctxmenu.appendChild(item);});
  renderIcons(ctxmenu);
}
// Пункт меню письма закрывает и само меню, и открытое подменю меток (S-008).
// An item acts on the letter the menu was opened for; once the item has run,
// the letter of the reading pane is active again.
ctxmenu.addEventListener('click',async event=>{const item=event.target.closest('[data-context-action]');if(!item)return;const letter=contextLetter;closePopupMenus(['message']);if(letter)activeMessage=letter;const action=item.dataset.contextAction;
  // The selection of the list counts only when the letter under the cursor is one of the selected.
  const targets=letter&&!selectedMessageIds.has(letter.id)?[letter.id]:null;
  const idsOf=()=>targets||(selectedMessageIds.size?[...selectedMessageIds]:activeMessage?[activeMessage.id]:[]);
  try{
  if(action==='raw'){openRawViewer(activeMessage?.id);return;}
  if(action==='eml'){saveMessageAsEml(activeMessage?.id);return;}
  if(action==='create-rule'){openRuleEditor(activeMessage);return;}
  // S-013: безвозвратное удаление доступно только этим явно названным пунктом
  // и только с подтверждением - из переноса в корзину оно не получается.
  if(action==='delete-forever'){const ids=idsOf();window.deleteMessagesForever?.(ids);return;}
  if(action==='important-toggle'&&activeMessage){const ids=idsOf();window.setMessagesFlaggedFromUi?.(ids,!activeMessage.flags?.flagged,activeMessage);return;}
  if(action==='pin-message'&&activeMessage){const ids=idsOf();window.setMessagesPinnedFromUi?.(ids,!activeMessage.pinned_at);return;}
  if(action==='task-edit'&&activeMessage){window.openMessageTaskEditor?.(activeMessage);return;}
  if(action.startsWith('quick-step:')){window.executeQuickStep?.(Number(action.slice(11)),targets);return;}
  if(action==='flag'){openFlagMenu(activeMessage,event);return;}
  if(targets&&['archive','trash','spam'].includes(action)){performMessageActionForIds(action,targets);return;}
  await executeToolbarAction(action,true,targets,letter);
  }finally{window.restoreActiveToShown?.();}
});
ctxfolder.querySelectorAll('[data-folder-action]').forEach(item=>item.addEventListener('click',async()=>{if(item.classList.contains('disabled')||!contextFolder)return;const action=item.dataset.folderAction;if(action==='open'){contextFolderOpen?.();return;}if(action==='settings'){showView('settingsView');setSection('folders');return;}if(action==='count-total'||action==='count-unread'){const key=action==='count-total'?'t':'u';const set=new Set((folderCounterModes[contextFolder.id]||'u').split('').filter(c=>c==='u'||c==='t'));set.has(key)?set.delete(key):set.add(key);folderCounterModes[contextFolder.id]=['u','t'].filter(k=>set.has(k)).join('')||'n';window.tm.setSetting('folder_counters',JSON.stringify(folderCounterModes)).catch(console.error);item.classList.toggle('on',set.has(key));updateFolderBadge(document.querySelector(`.folder-row[data-folder-id="${contextFolder.id}"]`),contextFolder);return;}if(action==='create'){const name=prompt(L(`Имя новой папки внутри «${contextFolder.display_name}»`,`New folder name inside "${contextFolder.display_name}"`),'');if(!name||!name.trim())return;try{await window.tm.createFolder(contextFolder.account_id,contextFolder.id,name.trim());await window.reloadCoreData();showToast(L('Папка создана на сервере','Folder created on the server'));}catch(error){showToast(error);}return;}
  if(action==='rename'){const name=prompt(L('Новое имя папки','New folder name'),contextFolder.display_name);if(!name||name.trim()===contextFolder.display_name)return;try{await window.tm.renameFolder(contextFolder.id,name.trim());await window.reloadCoreData();showToast(L('Папка переименована на сервере','Folder renamed on the server'));}catch(error){showToast(error);}return;}if(action==='delete'){if(!await confirmAction(L(`Удалить папку «${contextFolder.display_name}» на сервере? Письма внутри также будут удалены.`,`Delete the folder "${contextFolder.display_name}" on the server? Messages inside will also be deleted.`)))return;try{await window.tm.deleteFolder(contextFolder.id);await window.reloadCoreData();showToast(L('Папка удалена на сервере','Folder deleted on the server'));}catch(error){showToast(error);}}}));
ctxcontact.querySelectorAll('[data-contact-action]').forEach(item=>item.addEventListener('click',async()=>{if(item.classList.contains('disabled')||!contextContact)return;const action=item.dataset.contactAction,email=contextContact.emails?.[0]?.email;if(action==='edit'){openContactEditor(contextContact);return;}if(action==='compose'){await openNewComposer([{name:contextContact.display_name||'',email}]);return;}if(action==='copy'){try{await navigator.clipboard.writeText(email);showToast(L('Email скопирован','Email copied'));}catch(error){showToast(error);}return;}if(action==='delete'){if(!await confirmAction(L(`Удалить контакт «${contextContact.display_name||email||''}»?`,`Delete contact "${contextContact.display_name||email||''}"?`)))return;try{await window.tm.deleteContact(contextContact.id);await window.reloadCoreData();showToast(L('Контакт удалён','Contact deleted'));}catch(error){showToast(error);}}}));
