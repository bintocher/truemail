// truemail UI module: activity-log.js
// Журнал событий строки статуса: уведомления, ошибки и действия программы.
// В нижней строке окна видна последняя актуальная запись. История открывается
// по щелчку на строке (issue #120).
// Здесь только чистые функции над состоянием журнала; отрисовка - в composer.js.
// Размер журнала задаёт предел limit_activity_log_entries, своего числа тут нет.
// См. specs/status-activity-log.md.
'use strict';
(function(root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  else root.activityLogModel = api;
})(typeof globalThis !== 'undefined' ? globalThis : this, function() {
  function isObsoleteHistoryEntry(entry) {
    // Старые версии сохраняли эти записи без признака временного уведомления.
    if (['Синхронизация восстановлена.', 'Sync recovered.'].includes(entry.actionStatus)) return true;
    if (entry.kind === 'timeout' && /Предыдущая проверка почтового ящика ещё выполняется|транспорт \(mail-queue\):/.test(entry.details || '')) return true;
    if (entry.kind === 'storage_error' && /pool timed out while waiting for an open connection|database (?:table |schema )?is locked/i.test(entry.details || '')) return true;
    if (entry.kind === 'notice' && /^(Итог отправки неизвестен для |Sending outcome unknown for )/.test(entry.text)) return true;
    return entry.kind === 'notice' && [
      'Действие с письмом остановлено. Сервер изменил номера писем. Обновите папку и проверьте письмо перед повтором.',
      'An action was stopped because the server changed message identifiers. Refresh the folder and check the message before retrying.',
    ].includes(entry.text);
  }

  function createLog() {
    return {entries: [], sequence: 0, unseenError: false};
  }

  // Одинаковой считается запись того же вида, того же ящика, с тем же текстом
  // и тем же действием - повтор такой записи новой строки не заводит. Ключ key
  // различает записи с одинаковым текстом, но разным предметом действия: две
  // отправки с одной темой - это две отмены, а не одна.
  function fingerprint(item) {
    return JSON.stringify([
      item.level || 'info',
      item.kind || 'notice',
      item.accountId ?? null,
      item.countRepeats === false && item.kind !== 'unknown' ? '' : item.text || '',
      item.action || '',
      item.key ?? null,
      item.syncScope ?? null,
    ]);
  }

  // Действие повторной записи. Пока прежнее действие выполняется, его не
  // трогаем: иначе повтор сообщения снял бы ожидание и разрешил второе нажатие.
  // Иначе действие берётся из нового события - в том числе заново появляется у
  // записи, чьё прежнее действие уже выполнено.
  function repeatAction(entry, item, callbacks) {
    if (entry.actionState === 'pending') return {};
    return {
      level: item.level || entry.level,
      hasAction: Boolean(item.hasAction),
      action: item.action,
      actionLabel: item.actionLabel,
      retryAt: item.retryAt ?? null,
      actionUntil: item.actionUntil ?? null,
      callbacks,
      actionState: '',
      actionStatus: '',
    };
  }

  function limitEntries(entries, capacity, now = Date.now()) {
    const limit = Number(capacity);
    if (!Number.isFinite(limit) || limit < 1 || entries.length <= limit) return entries;
    const undo = entries.filter(entry => entry.hasAction && entry.actionUntil > now);
    const active = entries.filter(entry => entry.transient && !undo.includes(entry));
    const kept = new Set([...undo, ...active].slice(0, limit));
    for (const entry of entries) {
      if (kept.size >= limit) break;
      kept.add(entry);
    }
    return entries.filter(entry => kept.has(entry));
  }

  // Добавить запись. Новая запись встаёт первой. Повтор уже записанной
  // поднимает её наверх и увеличивает счётчик; ошибка синхронизации ещё одного
  // ящика того же вида дописывается в уже висящую запись (G3 из
  // error-kinds-and-messages.md), а не заводит вторую.
  function addEntry(log, item, now, capacity, formatAccounts) {
    const entries = log?.entries || [];
    const unseenError = Boolean(log?.unseenError) || item.level === 'error';
    let sequence = log?.sequence || 0;
    function keepEntry(entry,merged) {
      const rest = entries.filter(previous => previous.id !== entry.id);
      return {log: {entries: limitEntries([entry, ...rest], capacity, now), sequence, unseenError}, id: entry.id, entry, merged};
    }
    const grouped = item.groupByKind && item.accountId != null
      ? entries.find(entry => entry.groupByKind && entry.kind === item.kind &&
          entry.syncScope === item.syncScope)
      : null;
    if (grouped) {
      const accounts = [...(grouped.accounts || [])];
      const included = (grouped.accountIds || []).some(id => Number(id) === Number(item.accountId));
      if (!included && item.accounts?.[0]) accounts.push(item.accounts[0]);
      const merged = {
        ...grouped,
        accounts,
        accountIds: included ? grouped.accountIds : [...grouped.accountIds, item.accountId],
        activeSyncIds: item.syncScope
          ? [...new Set([...grouped.activeSyncIds, Number(item.accountId)])]
          : undefined,
        // После завершённого действия прежние обработчики своё отработали:
        // новое событие приносит свой. Иначе - обработчик нового ящика
        // дописывается, а повтор уже учтённого ящика второй не заводит (G3).
        callbacks: grouped.actionState && grouped.actionState !== 'pending'
          ? (item.callbacks || [item.callback]).filter(Boolean)
          : included
            ? grouped.callbacks
            : [...grouped.callbacks, ...(item.callbacks || [item.callback]).filter(Boolean)],
        // Подробности относились к первому ящику и вводили бы в заблуждение
        // насчёт второго - у объединённой записи их нет (G4).
        details: included ? grouped.details : '',
        text: typeof formatAccounts === 'function'
          ? formatAccounts(grouped.baseText || item.baseText, accounts, item)
          : grouped.text,
        count: included && !grouped.transient ? grouped.count + 1 : grouped.count,
        time: now,
      };
      Object.assign(merged, repeatAction(grouped, item, merged.callbacks));
      if (item.syncScope && merged.activeSyncIds.length < merged.accountIds.length) {
        merged.actionStatus = grouped.actionStatus;
      }
      return keepEntry(merged, true);
    }
    const print = fingerprint(item);
    const repeated = entries.find(entry => entry.fingerprint === print);
    if (repeated) {
      const merged = {
        ...repeated,
        text: item.text || repeated.text,
        details: item.details || repeated.details,
        count: repeated.transient || repeated.countRepeats === false ? repeated.count : repeated.count + 1,
        time: Math.max(repeated.time, now),
        ...repeatAction(repeated, item, (item.callbacks || [item.callback]).filter(Boolean)),
      };
      return keepEntry(merged, true);
    }
    sequence += 1;
    const entry = {
      ...item,
      id: `activity-${sequence}`,
      level: item.level || 'info',
      fingerprint: print,
      count: 1,
      time: now,
      accountIds: item.accountId == null ? [] : [item.accountId],
      activeSyncIds: item.syncScope ? [Number(item.accountId)] : undefined,
      callbacks: (item.callbacks || [item.callback]).filter(Boolean),
      actionUntil: item.actionUntil ?? null,
      actionState: '',
      actionStatus: '',
    };
    delete entry.callback;
    return keepEntry(entry, false);
  }

  function mapEntry(log, id, change) {
    return {...log, entries: (log?.entries || []).map(entry => entry.id === id ? change({...entry}) : entry)};
  }

  // Поправить запись на месте, не поднимая её: так идёт обратный отсчёт окна
  // отмены отправки.
  function updateEntry(log, id, patch) {
    return mapEntry(log, id, entry => ({...entry, ...patch}));
  }

  // Действие доступно, пока оно есть у записи и не вышел его срок. Истёкшая
  // отмена остаётся в журнале просто строкой истории.
  function actionAvailable(entry, now) {
    if (!entry?.hasAction || !(entry.callbacks || []).length) return false;
    if (entry.actionUntil != null && Number(entry.actionUntil) <= now) return false;
    if (entry.action === 'wait') {
      const until = entry.retryAt ? Date.parse(entry.retryAt) : 0;
      if (!until || until > now) return false;
    }
    return entry.actionState !== 'pending';
  }

  function beginAction(log, id, pendingText) {
    return mapEntry(log, id, entry => ({...entry, actionState: 'pending', actionStatus: pendingText}));
  }

  // Итог действия. Успех снимает действие и дописывает итог, сама запись
  // остаётся в истории как была; отказ заменяет запись новой ошибкой с её
  // собственным действием.
  function finishAction(log, id, outcome, now) {
    const next = mapEntry(log, id, entry => {
      if (entry.transient) {
        return outcome.ok
          ? {...entry, actionState: '', actionStatus: ''}
          : {...entry, actionState: 'failed', actionStatus: outcome.item?.text || ''};
      }
      if (outcome.ok) {
        return {...entry, level: 'info', details: '', hasAction: false,
          actionState: 'success', actionStatus: outcome.text, time: now};
      }
      const item = outcome.item || {};
      // Ключ предмета и сроки относились к прежнему действию: у новой причины
      // свои, иначе она не склеилась бы со своим повтором и получила бы чужое
      // истёкшее окно отмены.
      const failed = {...entry, ...item, id: entry.id, level: item.level || 'error',
        key: item.key ?? null, actionUntil: item.actionUntil ?? null, retryAt: item.retryAt ?? null,
        callbacks: (item.callbacks || [item.callback]).filter(Boolean),
        actionState: 'failed', actionStatus: '', time: now};
      delete failed.callback;
      // Запись сменила текст и вид - ключ повтора считается заново, иначе
      // повтор прежней причины склеился бы с записью уже другой причины.
      failed.fingerprint = fingerprint(failed);
      return failed;
    });
    if (!outcome.ok) next.unseenError = true;
    return next;
  }

  function markSeen(log) {
    return {...log, unseenError: false};
  }

  function clearLog(log) {
    return {...createLog(), sequence: log?.sequence || 0};
  }

  function withEntries(log, entries) {
    return {...log, entries, unseenError: log.unseenError && entries.some(entry => entry.level === 'error')};
  }

  function removeEntries(log, predicate) {
    return withEntries(log, log.entries.filter(entry => !predicate(entry)));
  }

  function resolveSync(log, accountId, scope, finishedAt, unresolvedKinds, allMailFolders = false) {
    const entries = log.entries.flatMap(entry => {
      if (unresolvedKinds.has(entry.kind)) return entry;
      if (scope === 'mail' && entry.kind === 'mail_queue_busy' && Number(entry.accountId) === Number(accountId) &&
          entry.time <= finishedAt) return [];
      if (scope === 'mail' && allMailFolders && entry.time <= finishedAt &&
          Number(entry.accountId) === Number(accountId) && typeof entry.key === 'string' &&
          entry.key.startsWith(`${accountId}:`)) return [];
      if (entry.syncScope !== scope || !entry.activeSyncIds?.includes(Number(accountId))) return entry;
      const activeSyncIds = entry.activeSyncIds.filter(id => id !== Number(accountId));
      return activeSyncIds.length ? {...entry, activeSyncIds} : [];
    });
    return withEntries(log, entries);
  }

  function resolveImapReconciliation(log, accountId, finishedAt) {
    return removeEntries(log, entry => entry.kind === 'imap_reconciliation' &&
      entry.accountId === accountId && entry.time <= finishedAt);
  }

  function latestEntry(log) {
    return log?.entries?.find(entry => !entry.historyOnly) || null;
  }

  return {
    createLog,
    fingerprint,
    addEntry,
    updateEntry,
    actionAvailable,
    beginAction,
    finishAction,
    isObsoleteHistoryEntry,
    markSeen,
    clearLog,
    limitEntries,
    removeEntries,
    resolveSync,
    resolveImapReconciliation,
    latestEntry,
  };
});
