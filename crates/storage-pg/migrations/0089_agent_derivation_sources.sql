-- A derivation's sources are its memory's `origins`. The sidecar's copy of
-- them goes, so a derivation names its sources in one place.
ALTER TABLE proxiima_core.agent_derivation_v1 DROP COLUMN source_memory_ids;
