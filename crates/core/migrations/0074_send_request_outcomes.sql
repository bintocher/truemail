-- Ключ запроса хранит итог передачи получателю. Дозапись копии имеет свою очередь.
UPDATE send_request_keys AS k
   SET outcome = coalesce((
       SELECT CASE WHEN o.op_kind = 'append_sent' THEN 'sent' ELSE o.status END
         FROM outbox_ops o
        WHERE o.id = k.operation_id AND o.account_id = k.account_id
          AND o.request_key = k.request_key AND o.op_kind IN ('send', 'append_sent')
   ), CASE WHEN k.outcome = 'queued' THEN 'uncertain' ELSE k.outcome END);

CREATE TRIGGER outbox_send_request_outcome_update
AFTER UPDATE OF status, op_kind ON outbox_ops
WHEN NEW.op_kind IN ('send', 'append_sent') AND NEW.request_key IS NOT NULL
BEGIN
    UPDATE send_request_keys
       SET outcome = CASE WHEN NEW.op_kind = 'append_sent' THEN 'sent' ELSE NEW.status END
     WHERE request_key = NEW.request_key AND account_id = NEW.account_id AND operation_id = NEW.id;
END;

CREATE TRIGGER outbox_send_request_outcome_delete
AFTER DELETE ON outbox_ops
WHEN OLD.op_kind IN ('send', 'append_sent') AND OLD.request_key IS NOT NULL
BEGIN
    UPDATE send_request_keys
       SET outcome = CASE
           WHEN OLD.op_kind = 'append_sent' THEN 'sent'
           WHEN OLD.status IN ('pending', 'retry') THEN 'cancelled'
           WHEN OLD.status = 'processing' THEN 'uncertain'
           ELSE OLD.status
       END
     WHERE request_key = OLD.request_key AND account_id = OLD.account_id AND operation_id = OLD.id
       AND outcome <> 'sent';
END;
