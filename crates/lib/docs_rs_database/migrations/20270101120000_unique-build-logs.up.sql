-- Keep only the newest row of each log.
DELETE FROM builds_logs
USING builds_logs AS newer
WHERE newer.build_id = builds_logs.build_id
    AND newer.log_filename = builds_logs.log_filename
    AND newer.id > builds_logs.id;

CREATE UNIQUE INDEX builds_logs_build_id_log_filename_idx
    ON builds_logs (build_id, log_filename);
