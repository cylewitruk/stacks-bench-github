-- Optional comparison enrichment retries without sleeping in the projection loop.
ALTER TABLE worker_attempt_event ADD COLUMN projection_retry_after timestamptz;
