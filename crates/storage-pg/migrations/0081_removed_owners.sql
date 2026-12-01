-- A person the host removed. The whole personal owner erase marks the owner
-- here, in its own transaction and under the exclusive owner fence. Every
-- acquisition of an owner fence but the erase's own refuses a marked owner,
-- and so does the registration of a marked id as an owner of any kind
-- (`Proxiima.ErasureExport.removedOwnerOrder`). An owner the store never held
-- is marked too, so a first write that races its erase is refused. The table
-- holds the id alone: every owner scope reads it.
CREATE TABLE proxiima_core.removed_owners (
    owner_id uuid NOT NULL,
    CONSTRAINT removed_owners_pkey PRIMARY KEY (owner_id)
);

ALTER TABLE proxiima_core.removed_owners ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.removed_owners FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.removed_owners IS 'The ids of the persons a whole personal owner erase removed. Written by the erase in platform scope; read by every owner fence acquisition but the erase''s own, which refuses a removed owner, and by the owners registration guard, which refuses to register one. Like proxiima_core.owners it outlives whole-owner erase.';
