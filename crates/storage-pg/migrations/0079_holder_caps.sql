-- Caps per holder replace caps per owner (`Proxiima.HolderCaps`). A live
-- memory counts against its holder: the person whose own space holds it; in a
-- group, the writer of its current version while the writer has a role there,
-- otherwise the person the host named as the group's account
-- (proxiima_core.holder_of). The owner caps go with their accounting, and no
-- data moves: the first holder cap counts the store.
DROP TABLE proxiima_core.owner_cap_blob, proxiima_core.owner_cap_series, proxiima_core.owner_cap;
-- Their functions were installed by the definitions pass; a fresh store has
-- none yet. CASCADE takes the constraint triggers that call them.
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_reconcile() CASCADE;
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_reconcile_series(uuid, uuid, uuid, boolean);
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_check() CASCADE;
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_hold_row() CASCADE;
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_hold(uuid);
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_commit_check();
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_flag(text, uuid);
DROP FUNCTION IF EXISTS proxiima_core.set_owner_cap(uuid, bigint, bigint);
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_note_start(uuid);
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_lock_key(uuid);
DROP FUNCTION IF EXISTS proxiima_core.owner_holdings(uuid[]);
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_require_platform();
DROP FUNCTION IF EXISTS proxiima_core.owner_cap_blob_bytes(uuid);

-- A host's cap on what one person holds; NULL is no cap on that count, and a
-- person with no row has none. Written through proxiima_core.set_holder_cap in
-- platform scope.
CREATE TABLE proxiima_core.holder_cap (
    holder_id uuid NOT NULL,
    holder_kind proxiima_core.owner_kind DEFAULT 'personal'::proxiima_core.owner_kind NOT NULL,
    memories bigint,
    cited_bytes bigint,
    CONSTRAINT holder_cap_pkey PRIMARY KEY (holder_id),
    CONSTRAINT holder_cap_holder_fk FOREIGN KEY (holder_id, holder_kind)
        REFERENCES proxiima_core.owners (owner_id, kind),
    CONSTRAINT holder_cap_kind_chk CHECK (holder_kind = 'personal'::proxiima_core.owner_kind),
    CONSTRAINT holder_cap_memories_chk CHECK (memories IS NULL OR memories >= 0),
    CONSTRAINT holder_cap_cited_bytes_chk CHECK (cited_bytes IS NULL OR cited_bytes >= 0),
    CONSTRAINT holder_cap_some_chk CHECK (memories IS NOT NULL OR cited_bytes IS NOT NULL)
);

-- The person a group's memories count against when their writer has no role
-- in it. Set by the host through proxiima_core.set_group_account; the account
-- holds a direct admin row in the group, which cannot end while it is named.
CREATE TABLE proxiima_core.group_account (
    group_id uuid NOT NULL,
    group_kind proxiima_core.owner_kind DEFAULT 'group'::proxiima_core.owner_kind NOT NULL,
    account_id uuid NOT NULL,
    CONSTRAINT group_account_pkey PRIMARY KEY (group_id),
    CONSTRAINT group_account_group_fk FOREIGN KEY (group_id, group_kind)
        REFERENCES proxiima_core.owners (owner_id, kind),
    CONSTRAINT group_account_kind_chk CHECK (group_kind = 'group'::proxiima_core.owner_kind)
);
CREATE INDEX group_account_account_idx ON proxiima_core.group_account USING btree (account_id, group_id);

-- The counters, kept only while some holder has a cap. The byte totals are
-- numeric: a transaction changes them one series at a time, and an
-- intermediate sum of blobs declared near the bigint limit must not overflow
-- a transaction whose final totals fit.
--
-- What one writer's live memories in one space hold: one per series whose
-- current version that writer wrote, and the bytes of the distinct blobs those
-- series cite.
CREATE TABLE proxiima_core.holder_count (
    space_id uuid NOT NULL,
    writer_id uuid NOT NULL,
    memories bigint NOT NULL,
    cited_bytes numeric NOT NULL,
    CONSTRAINT holder_count_pkey PRIMARY KEY (space_id, writer_id),
    CONSTRAINT holder_count_chk CHECK (memories >= 0 AND cited_bytes >= 0)
);
CREATE INDEX holder_count_writer_idx ON proxiima_core.holder_count USING btree (writer_id, space_id);

-- The sum of a space's holder_count rows.
CREATE TABLE proxiima_core.holder_space_count (
    space_id uuid NOT NULL,
    memories bigint NOT NULL,
    cited_bytes numeric NOT NULL,
    CONSTRAINT holder_space_count_pkey PRIMARY KEY (space_id),
    CONSTRAINT holder_space_count_chk CHECK (memories >= 0 AND cited_bytes >= 0)
);

-- The live series the counters count, one row per series, with the space,
-- the writer of its current version and the blob it cites.
CREATE TABLE proxiima_core.holder_series (
    handle uuid NOT NULL,
    space_id uuid NOT NULL,
    writer_id uuid NOT NULL,
    blob_id uuid,
    CONSTRAINT holder_series_pkey PRIMARY KEY (handle)
);

-- The distinct blobs each space and writer cite: how many of the pair's
-- counted series cite each, and the bytes charged when the first did. A blob
-- is sized once, at that first citation, and refunded as recorded when the
-- last goes.
CREATE TABLE proxiima_core.holder_blob (
    space_id uuid NOT NULL,
    writer_id uuid NOT NULL,
    blob_id uuid NOT NULL,
    bytes_charged numeric NOT NULL,
    citations bigint NOT NULL,
    CONSTRAINT holder_blob_pkey PRIMARY KEY (space_id, writer_id, blob_id),
    CONSTRAINT holder_blob_chk CHECK (bytes_charged >= 0 AND citations >= 0)
);

ALTER TABLE proxiima_core.holder_cap ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.holder_cap FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.group_account ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.group_account FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.holder_count ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.holder_count FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.holder_space_count ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.holder_space_count FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.holder_series ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.holder_series FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.holder_blob ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.holder_blob FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.holder_cap IS 'A host''s per-person caps on the live memories that person holds and the bytes they cite; NULL is no cap. Written by the host in platform scope (set_holder_cap). Like proxiima_core.owners it outlives whole-owner erase.';
COMMENT ON TABLE proxiima_core.group_account IS 'The person a group''s memories count against when their writer has no role in it; a direct admin of the group. Written by the host in platform scope (set_group_account).';
COMMENT ON TABLE proxiima_core.holder_count IS 'Live memories and cited bytes per space and writer, kept by the holder triggers while some holder has a cap; never written by a verb.';
COMMENT ON TABLE proxiima_core.holder_space_count IS 'The sum of a space''s holder_count rows, kept beside them by the holder triggers; never written by a verb.';
COMMENT ON TABLE proxiima_core.holder_series IS 'The live series the holder counters count, with the space, writer and blob of each; kept by the holder triggers, never written by a verb.';
COMMENT ON TABLE proxiima_core.holder_blob IS 'The distinct blobs each space and writer cite, with their citation count and the bytes charged at the first citation; kept by the holder triggers, never written by a verb.';
