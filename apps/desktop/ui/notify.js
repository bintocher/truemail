// Логика окна собственных уведомлений truemail.
(function () {
  const tauri = window.__TAURI__;
  if (!tauri) return;
  const invoke = tauri.core.invoke;
  const listen = tauri.event.listen;
  const stack = document.getElementById("stack");
  const MAX_CARDS = 4;
  const AUTO_CLOSE_MS = 12000;

  function escapeHtml(value) {
    return String(value == null ? "" : value)
      .replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  }

  function remaining() {
    return stack.querySelectorAll(".card:not(.leaving)").length;
  }

  // Окно всегда ровно по высоте карточек - иначе прозрачный остаток
  // перехватывает клики по главному окну.
  function syncSize() {
    const height = Math.ceil(stack.getBoundingClientRect().height);
    invoke("notify_resize", { height: Math.max(height, 1) }).catch(() => {});
  }

  function dismiss(card) {
    if (card.dataset.leaving) return;
    card.dataset.leaving = "1";
    card.classList.add("leaving");
    clearTimeout(card._timer);
    setTimeout(() => {
      card.remove();
      // Когда карточек не осталось - прячем окно.
      const hasMore = remaining() > 0;
      if (hasMore) syncSize();
      invoke("notify_close", { hasMore }).catch(() => {});
    }, 190);
  }

  function cardAction(card, actions, perform, {refresh = false, keepOpen = false} = {}) {
    return async () => {
      if (card._actionPending || card.dataset.leaving) return;
      card._actionPending = true;
      clearTimeout(card._timer);
      actions.querySelectorAll("button").forEach(button => { button.disabled = true; });
      card.querySelector(".rsvp-error")?.remove();
      try {
        await perform();
        if (refresh) {
          // Команда уже выполнена. Ошибка доставки события не должна предлагать выполнить её повторно.
          await tauri.event.emit("truemail-data-changed", null).catch(console.error);
        }
        if (keepOpen) card._timer = setTimeout(() => dismiss(card), AUTO_CLOSE_MS);
        else dismiss(card);
      } catch (error) {
        const status = document.createElement("div");
        status.className = "rsvp-error";
        status.textContent = error?.message || String(error);
        card.insertBefore(status, actions);
      } finally {
        card._actionPending = false;
        if (!card.dataset.leaving) {
          actions.querySelectorAll("button").forEach(button => { button.disabled = false; });
          syncSize();
        }
      }
    };
  }

  function addCard(data) {
    const isEvent = data.kind === "event";
    const isChange = data.kind === "event-change";
    const isTask = data.kind === "task";
    const isTaskBundle = data.kind === "task-bundle";
    // Язык приходит вместе с событием: разметка окна уведомлений объявлена
    // русской, и карточка дела иначе всегда была бы русской.
    const lang = (data.lang || document.documentElement.lang) === "en" ? "en" : "ru";
    const taskCard = isTask ? flagDueDatesModel.reminderCard({
      message_id: data.message_id,
      subject: data.subject,
      from_name: data.sender_name ?? data.preview,
      from_addr: data.sender_address ?? null,
      due_at: data.due_at ?? data.details,
    }, lang) : null;
    const bundleCard = isTaskBundle ? flagDueDatesModel.missedSummary(data.count, lang) : null;
    const shown = taskCard ? {...data, ...taskCard} : bundleCard ? {...data, ...bundleCard} : data;
    const card = document.createElement("div");
    // Отмену встречи выделяем тревожным акцентом - в отличие от переноса
    // или смены места, её лучше явно отличить визуально от прочих карточек.
    card.className = "card" + (isChange && data.change === "cancelled" ? " cancel" : "");
    const brandName = isTask||isTaskBundle ? (lang === "en" ? "Tasks" : "Дела") : isEvent ? "Напоминание" : isChange ? (data.brand || "Календарь") : "truemail";
    const icon = isTask||isTaskBundle ? "!" : isEvent ? "◷" : isChange ? (data.change === "cancelled" ? "✕" : "▤") : "✉";
    card.innerHTML =
      `<div class="head"><div class="brand"><span class="dot">${icon}</span><span>${escapeHtml(brandName)}</span></div>` +
      `<button class="close-x" title="${lang === "en" ? "Close" : "Закрыть"}">×</button></div>` +
      `<div class="title"></div><div class="subject"></div>` +
      (shown.preview ? `<div class="preview"></div>` : "") +
      (shown.details ? `<div class="details"></div>` : "") +
      `<div class="actions"></div>`;
    card.querySelector(".title").textContent = shown.title || "";
    card.querySelector(".subject").textContent = shown.subject || "";
    if (shown.preview) card.querySelector(".preview").textContent = shown.preview;
    if (shown.details) card.querySelector(".details").textContent = shown.details;

    const actions = card.querySelector(".actions");
    const run = (command, args, options) => cardAction(card, actions, () => invoke(command, args), options);
    const openCard = (messageId, eventId = null) => run("notify_open", {messageId, eventId});
    if (isEvent) {
      const urls = Array.isArray(data.urls) ? data.urls : [];
      urls.forEach((url, i) => {
        const label = urls.length === 1 ? "Присоединиться" : linkLabel(url);
        const b = mkBtn(label, i === 0, run("open_external_url", {url}, {keepOpen: true}));
        b.title = url;
        actions.appendChild(b);
      });
      const open = mkBtn("Открыть", urls.length === 0, openCard(null));
      actions.appendChild(open);
    } else if (isChange) {
      // Кнопки ответа на приглашение - только когда организатор реально ждёт
      // ответа (см. resolve_my_attendance в ядре) и карточка не про отмену:
      // отвечать на отменённую встречу нечем. Подписи уже локализованы на
      // стороне Rust (тот же каталог, что и title/subject этой карточки).
      if (data.needs_response && data.change !== "cancelled") {
        const labels = data.rsvp_labels || {};
        const respond = response => run("respond_to_event", {eventId: data.event_id, response}, {refresh: true});
        actions.appendChild(mkBtn(labels.accepted || "Пойду", true, respond("accepted")));
        actions.appendChild(mkBtn(labels.tentative || "Возможно", false, respond("tentative")));
        actions.appendChild(mkBtn(labels.declined || "Не пойду", false, respond("declined")));
      }
      // "Прочитано" тут не применима (она про письма) - только переход в
      // календарь на дату встречи и закрытие карточки.
      const open = mkBtn("Открыть", !data.needs_response, openCard(null, data.event_id ?? null));
      actions.appendChild(open);
    } else if (isTask) {
      const handlers = {
        open: openCard(data.message_id),
        snooze: run("snooze_task_reminder", {messageId: data.message_id}, {refresh: true}),
        done: run("complete_message_task", {messageId: data.message_id}, {refresh: true}),
      };
      taskCard.actions.forEach((action, index) => actions.appendChild(mkBtn(action.title, index === 0, handlers[action.id])));
    } else if (isTaskBundle) {
      actions.appendChild(mkBtn(bundleCard.action, true,
        cardAction(card, actions, () => tauri.event.emit("truemail-open-tasks", null))));
    } else {
      actions.appendChild(mkBtn("Открыть", true, openCard(data.message_id ?? null)));
      if (data.message_id != null) actions.appendChild(mkBtn("Прочитано", false,
        run("mark_seen", {messageId: data.message_id, seen: true}, {refresh: true})));
    }
    const close = mkBtn(lang === "en" ? "Close" : "Закрыть", false, () => dismiss(card));
    actions.appendChild(close);
    card.querySelector(".close-x").onclick = () => dismiss(card);

    stack.appendChild(card);
    while (stack.querySelectorAll(".card").length > MAX_CARDS) {
      stack.firstElementChild.remove();
    }
    card._timer = setTimeout(() => dismiss(card), AUTO_CLOSE_MS);
    syncSize();
  }

  function linkLabel(url) {
    try { return new URL(url).hostname.replace(/^www\./, ""); }
    catch { return "Ссылка"; }
  }

  function mkBtn(label, primary, onClick) {
    const b = document.createElement("button");
    b.className = "btn" + (primary ? " primary" : "");
    b.textContent = label;
    b.onclick = onClick;
    return b;
  }

  listen("notify-push", (event) => {
    try { addCard(event.payload || {}); } catch (e) { console.error(e); }
  });
})();
