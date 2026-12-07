CREATE INDEX idx_messages_account_rfc822_message_id
    ON messages(account_id, rfc822_message_id)
    WHERE rfc822_message_id IS NOT NULL;
