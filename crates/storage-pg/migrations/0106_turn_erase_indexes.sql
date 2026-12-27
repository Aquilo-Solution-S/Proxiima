-- CREATE INDEX takes SHARE until migration commit. Reads continue, writes
-- wait. On one million invented turns this build took 566 ms. With the
-- existing memory indexes, the median of five 20,000-row insert batches
-- rose from 303 to 318 ms (about 0.76 microseconds more per turn).
CREATE INDEX memory_utterance_age_idx ON proxiima_core.memory (owner_id, occurred_at)
    WHERE schema_id = 'core/utterance-v1';
