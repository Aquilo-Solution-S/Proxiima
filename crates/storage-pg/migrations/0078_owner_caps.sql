-- A host's cap on what one owner holds. memories bounds the owner's live
-- memories (series heads whose current version is not forgotten) and
-- cited_bytes the bytes of the distinct blobs those memories cite, each sized
-- by the largest declared length of any upload of it, staged or completed; NULL is no cap on that count, and an owner with no
-- row has none. The host writes the caps through proxiima_core.set_owner_cap
-- in platform scope.
--
-- For an owner with a row, memories_held and cited_bytes_held are what it
-- holds now: triggers on memory_head and memory keep them, and the series
-- they count in owner_cap_series and owner_cap_blob, current under the row's lock at each commit.
-- The commit-time check reads them, so a write costs one row update however
-- much the owner holds (definitions/triggers.sql).

CREATE TABLE proxiima_core.owner_cap (
    owner_id uuid NOT NULL,
    memories bigint,
    cited_bytes bigint,
    memories_held bigint DEFAULT 0 NOT NULL,
    cited_bytes_held numeric DEFAULT 0 NOT NULL,
    CONSTRAINT owner_cap_pkey PRIMARY KEY (owner_id),
    CONSTRAINT owner_cap_owner_id_fkey FOREIGN KEY (owner_id)
        REFERENCES proxiima_core.owners (owner_id) ON DELETE CASCADE,
    CONSTRAINT owner_cap_memories_chk CHECK (memories IS NULL OR memories >= 0),
    CONSTRAINT owner_cap_cited_bytes_chk CHECK (cited_bytes IS NULL OR cited_bytes >= 0),
    CONSTRAINT owner_cap_held_chk CHECK (memories_held >= 0 AND cited_bytes_held >= 0)
);

-- The byte totals are numeric: the series of one owner change them one at a
-- time, and an intermediate sum of blobs declared near the bigint limit must
-- not overflow a transaction whose final holdings fit.
--
-- The live series an owner_cap row counts, one row per series, with the blob
-- its current version cites.
CREATE TABLE proxiima_core.owner_cap_series (
    handle uuid NOT NULL,
    owner_id uuid NOT NULL,
    blob_id uuid,
    CONSTRAINT owner_cap_series_pkey PRIMARY KEY (handle),
    CONSTRAINT owner_cap_series_owner_id_fkey FOREIGN KEY (owner_id)
        REFERENCES proxiima_core.owner_cap (owner_id) ON DELETE CASCADE
);

-- The distinct blobs an owner_cap row counts: how many of the owner's counted
-- series cite each, and the bytes charged when the first did. A blob's bytes
-- are sized once, at that first citation, and refunded as recorded when the
-- last citation goes, so an upload that is later erased, rehomed or repointed
-- changes nothing.
CREATE TABLE proxiima_core.owner_cap_blob (
    owner_id uuid NOT NULL,
    blob_id uuid NOT NULL,
    bytes_charged numeric NOT NULL,
    citations bigint NOT NULL,
    CONSTRAINT owner_cap_blob_pkey PRIMARY KEY (owner_id, blob_id),
    CONSTRAINT owner_cap_blob_owner_id_fkey FOREIGN KEY (owner_id)
        REFERENCES proxiima_core.owner_cap (owner_id) ON DELETE CASCADE,
    CONSTRAINT owner_cap_blob_chk CHECK (bytes_charged >= 0 AND citations >= 0)
);

ALTER TABLE proxiima_core.owner_cap ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.owner_cap FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.owner_cap_series ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.owner_cap_series FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.owner_cap_blob ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.owner_cap_blob FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.owner_cap IS 'A host''s per-owner caps on live memories and on the bytes of the blobs they cite; NULL is no cap. Written by the host in platform scope (set_owner_cap). memories_held and cited_bytes_held are maintained by the owner_cap triggers for every owner with a row, and the commit-time check refuses a write that raises one past its cap. Like proxiima_core.owners it outlives whole-owner erase.';
COMMENT ON TABLE proxiima_core.owner_cap_blob IS 'The distinct blobs counted in an owner_cap row, with their citation count and the bytes charged at the first citation; maintained by the owner_cap triggers, never written by a verb.';
COMMENT ON TABLE proxiima_core.owner_cap_series IS 'The live series counted in an owner_cap row, with the blob each cites; maintained by the owner_cap triggers, never written by a verb.';
