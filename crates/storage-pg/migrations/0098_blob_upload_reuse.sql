-- A receipt that staged its own object here and completed as a mount of an
-- earlier upload of the same file by the same owner in the same store
-- (`Proxiima.Citations.reuseFields`). It reads through
-- `mounted_from_upload_id` like a transfer mount, and still owes
-- `objects/<upload_id>` and `pending/<upload_id>` when it ends
-- (`Proxiima.ObjectMaintenance.owesAtEnd`): a late stage or the presigned
-- transfer can put bytes there after their debt drained.
--
-- Additive: no row is rewritten, every existing row reads as not reused
-- (null), and every existing statement returns what it did. The constraint
-- is validated against the existing rows, which all hold null.
ALTER TABLE proxiima_core.blob_uploads
    ADD COLUMN reused_here boolean,
    ADD CONSTRAINT blob_uploads_reused_here_chk CHECK (
        reused_here IS NULL
        OR (reused_here
            AND status = 'completed' AND completed_at IS NOT NULL
            AND blob_id IS NOT NULL
            AND mounted_from_upload_id IS NOT NULL
            AND not_carried IS NULL
            AND content_hash IS NOT NULL
            AND sha256 IS NOT NULL AND octet_length(sha256) = 32
            AND expected_byte_len IS NOT NULL AND expected_byte_len >= 0)
    );
