-- An owner import places each object under a lease: a purge debt marked with
-- the import that holds it, which no drain removes before `lease_until`. The
-- lease runs to that deadline whatever becomes of the import, so a write still
-- in flight lands while it runs; the drain then removes the object unless a
-- receipt names its key. `lease_until` is the lease's own clock, apart from
-- the retry schedule in `next_attempt_at`.
--
-- `purge_claimed_until` is one drain's claim on a deletion in flight: no other
-- drain deletes the key, and no import leases it, until the claimant settles
-- the debt or the claim ends.
ALTER TABLE proxiima_core.cold_purge_pending
    ADD COLUMN import_lease uuid,
    ADD COLUMN lease_until timestamptz,
    ADD COLUMN purge_claimed_until timestamptz,
    ADD CONSTRAINT cold_purge_pending_lease_chk
        CHECK ((import_lease IS NULL) = (lease_until IS NULL));
