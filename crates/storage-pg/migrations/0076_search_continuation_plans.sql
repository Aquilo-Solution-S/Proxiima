-- Vector search continuation plans every replica of a store shares: page
-- one's frozen statements and query vectors under a random handle, with the
-- fingerprints a continuation is checked against. A plan lives until
-- expires_at, which each continuation moves on by the plan's time to live, so
-- expires_at also orders the plans by last use. Unlogged: a plan outlives no
-- crash, and its cursor then answers that it expired.
CREATE UNLOGGED TABLE proxiima_core.search_continuation_plans (
    plan_id uuid NOT NULL,
    base_fingerprint text NOT NULL,
    fingerprint text NOT NULL,
    body bytea NOT NULL,
    plan_bytes integer GENERATED ALWAYS AS
        (octet_length(base_fingerprint) + octet_length(fingerprint) + octet_length(body)) STORED,
    expires_at timestamp with time zone NOT NULL,
    CONSTRAINT search_continuation_plans_pkey PRIMARY KEY (plan_id)
);

CREATE INDEX search_continuation_plans_expires_at_idx
    ON proxiima_core.search_continuation_plans
    USING btree (expires_at);

ALTER TABLE proxiima_core.search_continuation_plans ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.search_continuation_plans FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.search_continuation_plans IS 'Vector search continuation plans every replica shares: page one''s frozen statements and query vectors under a random handle. Written when a vector-scored page has a next page, read and extended by each continuation; the store deletes expired plans and the least recently used beyond its bounds when it stores one.';
