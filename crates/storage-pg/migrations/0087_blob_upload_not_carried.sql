-- A completed receipt an owner import wrote for a file its archive declared
-- not carried: the receipt stands, and its bytes never reached this store.
-- The column holds the archive's reason, one short lowercase word; a receipt
-- whose bytes the store holds has none.
ALTER TABLE proxiima_core.blob_uploads
    ADD COLUMN not_carried text,
    ADD CONSTRAINT blob_uploads_not_carried_chk CHECK (
        not_carried IS NULL
        OR (status = 'completed' AND not_carried ~ '^[a-z][a-z0-9_]{0,63}$')
    );
