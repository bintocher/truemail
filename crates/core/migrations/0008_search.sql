-- Search documents and their normalized word index live in the Turso file.
CREATE TABLE message_search (
    message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    subject TEXT NOT NULL,
    from_text TEXT NOT NULL,
    to_text TEXT NOT NULL,
    body TEXT NOT NULL DEFAULT '',
    dirty INTEGER NOT NULL DEFAULT 1,
    revision INTEGER NOT NULL DEFAULT 1
);

CREATE INDEX message_search_dirty ON message_search(message_id) WHERE dirty=1;

CREATE TABLE message_search_terms (
    message_id INTEGER NOT NULL REFERENCES message_search(message_id) ON DELETE CASCADE,
    weight INTEGER NOT NULL,
    position INTEGER NOT NULL,
    token TEXT NOT NULL,
    PRIMARY KEY (message_id, weight, position)
);

CREATE INDEX message_search_term ON message_search_terms(token, message_id, weight, position);

CREATE TRIGGER message_search_ai AFTER INSERT ON messages BEGIN
    INSERT INTO message_search(message_id, subject, from_text, to_text, body)
    VALUES (new.id, new.subject, coalesce(new.from_name,'') || ' ' || coalesce(new.from_addr,''),
            coalesce(new.to_addrs,''), '');
END;

CREATE TRIGGER message_search_ad AFTER DELETE ON messages BEGIN
    DELETE FROM message_search WHERE rowid = old.id;
END;

CREATE TRIGGER message_search_au AFTER UPDATE OF subject,from_name,from_addr,to_addrs ON messages BEGIN
    UPDATE message_search
       SET subject = new.subject,
           from_text = coalesce(new.from_name,'') || ' ' || coalesce(new.from_addr,''),
           to_text = coalesce(new.to_addrs,'')
     WHERE rowid = new.id;
END;


CREATE TRIGGER message_search_text_au AFTER UPDATE OF subject,from_text,to_text,body ON message_search
WHEN old.subject IS NOT new.subject OR old.from_text IS NOT new.from_text
  OR old.to_text IS NOT new.to_text OR old.body IS NOT new.body BEGIN
    UPDATE message_search SET dirty=1, revision=revision+1 WHERE message_id=new.message_id;
END;
