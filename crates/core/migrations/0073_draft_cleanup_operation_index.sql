CREATE INDEX idx_draft_submissions_cleanup_operation
    ON draft_submissions(cleanup_operation_id) WHERE cleanup_operation_id IS NOT NULL;
