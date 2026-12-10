-- The number of memory series whose owner a committed transaction moved,
-- since the store began: what a transfer or group move adds is in
-- `count_owner_moves` (storage-pg `access/transfer.rs`). A host reads it
-- through proxiima_core.memory_owner_moves().
CREATE TABLE proxiima_core.memory_owner_move_count (
    one boolean DEFAULT true NOT NULL,
    moves bigint NOT NULL,
    CONSTRAINT memory_owner_move_count_pkey PRIMARY KEY (one),
    CONSTRAINT memory_owner_move_count_one_check CHECK (one),
    CONSTRAINT memory_owner_move_count_moves_check CHECK ((moves >= 0))
);

-- Seeded before row security: a fresh store has no policies until the
-- definitions pass installs them.
INSERT INTO proxiima_core.memory_owner_move_count (moves) VALUES (0);

ALTER TABLE proxiima_core.memory_owner_move_count ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.memory_owner_move_count FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.memory_owner_move_count IS 'One row: the number of memory series whose owner a committed transfer or group move moved, since the store began. Added to in platform scope by the transaction that moves the heads, so it never falls and a rolled-back move adds nothing; read through proxiima_core.memory_owner_moves(). About no owner, so no owner verb reaches it.';
