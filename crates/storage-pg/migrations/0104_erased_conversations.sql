-- Remember what a person erased when they deleted a conversation
-- (`Proxiima.Erased.keptOfAnErase`, `Proxiima.Erased.Kept`):
--
-- - `erased_conversation`: one row per erased conversation in a space, with
--   the memory id made at the person's yes (`until_t`) and the database's
--   `clock_timestamp()` read in the same transaction (`said_until`). No words,
--   no title.
-- - `erased_utterance_key`: digests of the request keys (`r:...`) of turns
--   erased under `PersonDeleted`. No words, no title.
--
-- Whole-space erase removes both (`EraseRule::ByOwner`). Aged turns write
-- neither (`Proxiima.Erased.only_a_persons_erase_is_remembered`).
--
-- Additive: no existing row is read or changed.

CREATE TABLE proxiima_core.erased_conversation (
    owner_id uuid NOT NULL,
    conversation_id text NOT NULL,
    until_t uuid NOT NULL,
    said_until timestamptz NOT NULL,
    CONSTRAINT erased_conversation_pkey PRIMARY KEY (owner_id, conversation_id),
    CONSTRAINT erased_conversation_owner_fkey FOREIGN KEY (owner_id) REFERENCES proxiima_core.owners(owner_id),
    CONSTRAINT erased_conversation_id_chk CHECK (
        btrim(conversation_id) = conversation_id AND char_length(conversation_id) > 0
    )
);

CREATE INDEX erased_conversation_until_idx
    ON proxiima_core.erased_conversation USING btree (until_t);

CREATE TABLE proxiima_core.erased_utterance_key (
    owner_id uuid NOT NULL,
    source_id text NOT NULL,
    key_digest text NOT NULL,
    CONSTRAINT erased_utterance_key_pkey PRIMARY KEY (owner_id, source_id, key_digest),
    CONSTRAINT erased_utterance_key_owner_fkey FOREIGN KEY (owner_id) REFERENCES proxiima_core.owners(owner_id),
    CONSTRAINT erased_utterance_key_nonempty_chk CHECK (
        char_length(source_id) > 0 AND char_length(key_digest) > 0
    )
);

ALTER TABLE proxiima_core.erased_conversation ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.erased_conversation FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.erased_utterance_key ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.erased_utterance_key FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.erased_conversation IS 'One row per conversation a person deleted in a space, holding the memory id (`until_t`) and database clock timestamp (`said_until`) made at the yes. Written in platform scope by the host erase calls; read under the owner fence by utterance writes to refuse messages said before `said_until` and floor post-yes ids above `until_t`. Removed by whole-owner erase.';
COMMENT ON TABLE proxiima_core.erased_utterance_key IS 'Request-key digests (`r:...`) of conversation turns a person deleted. Written in platform scope on PersonDeleted erases; read under the owner fence by utterance writes to refuse re-sent erased request keys. Removed by whole-owner erase.';
