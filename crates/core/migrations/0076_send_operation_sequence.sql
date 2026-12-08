CREATE TABLE send_operation_sequence (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    last_id INTEGER NOT NULL
);

INSERT INTO send_operation_sequence(singleton, last_id)
VALUES (1, max(
    coalesce((SELECT max(id) FROM outbox_ops), 0),
    coalesce((SELECT max(operation_id) FROM send_request_keys), 0)
));
