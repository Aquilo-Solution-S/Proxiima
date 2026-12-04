-- A host's cap on the live memories one space holds, whoever holds them
-- (`Proxiima.HolderCaps.holderCapRefuses`). A space with no row has no cap.
-- Written through proxiima_core.set_space_cap in platform scope; checked at
-- commit against the space's total in holder_space_count, which the holder
-- counters keep while some holder or space has a cap.
CREATE TABLE proxiima_core.space_cap (
    space_id uuid NOT NULL,
    memories bigint NOT NULL,
    CONSTRAINT space_cap_pkey PRIMARY KEY (space_id),
    CONSTRAINT space_cap_space_fk FOREIGN KEY (space_id)
        REFERENCES proxiima_core.owners (owner_id),
    CONSTRAINT space_cap_memories_chk CHECK (memories >= 0)
);

ALTER TABLE proxiima_core.space_cap ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.space_cap FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.space_cap IS 'A host''s per-space cap on the live memories the space holds, whoever wrote them. Written by the host in platform scope (set_space_cap). Like proxiima_core.owners it outlives whole-owner erase.';
