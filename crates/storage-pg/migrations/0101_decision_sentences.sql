-- A `core/decision-v1` Fact keeps the exact sentences it rests on
-- (`Proxiima.Decisions`).
--
-- A sentence has two rows. `decision_sentence` follows the decision and is
-- what the readers of its space get. `decision_sentence_original` stays with
-- the person who said it. A move out of a personal space blanks the first and
-- leaves the second (`Proxiima.Decisions.afterMove`), so the space that
-- receives a decision never owns a word nobody gave it.
--
-- `decision_statement` is what every reader of the memory gets, the audience
-- of a Goal included. The rest is for the readers of its space.
--
-- Additive: no existing row is read or changed.

CREATE TABLE proxiima_core.decision_statement (
    t uuid NOT NULL,
    statement text NOT NULL,
    -- The sentences this version rests on, by their random slots, in the
    -- order of the ids, so the list does not tell where a blank sentence
    -- stands. A slot may belong to an earlier version or, for a private
    -- correction, to the corrected series. Whoever may correct the decision
    -- reads the whole list, so a correction misses no sentence
    -- (`Causa.Decisions.no_sentence_is_lost_in_silence`). A slot opens no row,
    -- and every read shows an unreadable sentence as a bare count. A decision
    -- and its private correction list the same slots, so whoever holds the raw
    -- rows or both exports can tell that they belong together.
    sentences uuid[] NOT NULL,
    CONSTRAINT decision_statement_pkey PRIMARY KEY (t),
    CONSTRAINT decision_statement_t_fkey FOREIGN KEY (t) REFERENCES proxiima_core.memory(t)
);

CREATE TABLE proxiima_core.decision_v1 (
    t uuid NOT NULL,
    -- As in `decision_statement`: a search reads one table.
    statement text NOT NULL,
    -- The group's version a private correction names.
    corrects uuid,
    -- The words of its filled sentences, for text search alone.
    given_text text,
    embed_text text GENERATED ALWAYS AS (statement) STORED,
    CONSTRAINT decision_v1_pkey PRIMARY KEY (t),
    CONSTRAINT decision_v1_t_fkey FOREIGN KEY (t) REFERENCES proxiima_core.memory(t)
);

CREATE INDEX decision_v1_substring_trgm ON proxiima_core.decision_v1 USING gin (lower(proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(statement, ''::text), NULLIF(given_text, ''::text)])) public.gin_trgm_ops);
CREATE INDEX decision_v1_corrects_idx ON proxiima_core.decision_v1 USING btree (corrects) WHERE (corrects IS NOT NULL);

CREATE TABLE proxiima_core.decision_sentence (
    -- The version that introduced the sentence.
    t uuid NOT NULL,
    slot uuid NOT NULL,
    owner_id uuid NOT NULL,
    words text,
    speaker text,
    proof text,
    said_at timestamp with time zone,
    tool text,
    answers uuid,
    recorded_apart boolean,
    -- Numbers sentences in the order said. The place itself stays with the
    -- original: it tells when a sentence was said and in which turn.
    "position" bigint,
    CONSTRAINT decision_sentence_pkey PRIMARY KEY (t, slot),
    CONSTRAINT decision_sentence_slot_key UNIQUE (slot),
    CONSTRAINT decision_sentence_t_fkey FOREIGN KEY (t) REFERENCES proxiima_core.memory(t) ON DELETE CASCADE,
    CONSTRAINT decision_sentence_owner_fkey FOREIGN KEY (owner_id) REFERENCES proxiima_core.owners(owner_id),
    CONSTRAINT decision_sentence_speaker_chk CHECK (speaker IN ('person', 'agent')),
    CONSTRAINT decision_sentence_proof_chk CHECK (proof IN ('proven', 'noted', 'typed')),
    -- `Proxiima.Decisions.Sentence`: filled, or blank in every column.
    CONSTRAINT decision_sentence_blank_chk CHECK (
        num_nulls(words, speaker, proof, recorded_apart, "position") = 0
        OR num_nonnulls(words, speaker, proof, said_at, tool, answers, recorded_apart, "position") = 0
    )
);

CREATE INDEX decision_sentence_owner_idx ON proxiima_core.decision_sentence USING btree (owner_id);

CREATE TABLE proxiima_core.decision_sentence_original (
    t uuid NOT NULL,
    slot uuid NOT NULL,
    -- The person who said it, whoever holds the decision.
    owner_id uuid NOT NULL,
    words text,
    speaker text,
    proof text,
    said_at timestamp with time zone,
    tool text,
    answers uuid,
    recorded_apart boolean,
    -- Its place in the order said, for good (`Causa.Decisions.place`).
    place bytea,
    -- The stored turn that proves the words. No reference: a sentence
    -- outlives its turn.
    turn uuid,
    conversation_id text,
    -- Whether the group that holds the decision was given the sentence.
    given boolean DEFAULT false NOT NULL,
    -- The version the sentence was first noted in. It never changes, and no
    -- reference: that version can be erased before the sentence.
    noted_in uuid NOT NULL,
    CONSTRAINT decision_sentence_original_pkey PRIMARY KEY (t, slot),
    CONSTRAINT decision_sentence_original_sentence_fkey FOREIGN KEY (t, slot) REFERENCES proxiima_core.decision_sentence(t, slot) ON DELETE CASCADE,
    CONSTRAINT decision_sentence_original_owner_fkey FOREIGN KEY (owner_id) REFERENCES proxiima_core.owners(owner_id),
    CONSTRAINT decision_sentence_original_speaker_chk CHECK (speaker IN ('person', 'agent')),
    CONSTRAINT decision_sentence_original_proof_chk CHECK (proof IN ('proven', 'noted', 'typed')),
    -- `Proxiima.Decisions.Original`: held, or deleted in every column but the
    -- place, which stays only while a group still has the words. It then still
    -- tells its sayer, and nobody else, the time and the turn.
    CONSTRAINT decision_sentence_original_blank_chk CHECK (
        num_nulls(words, speaker, proof, recorded_apart, place) = 0
        OR (num_nonnulls(words, speaker, proof, said_at, tool, answers, recorded_apart,
                         turn, conversation_id) = 0
            AND (place IS NULL OR given))
    )
);

CREATE INDEX decision_sentence_original_owner_idx ON proxiima_core.decision_sentence_original USING btree (owner_id);
-- For the deletion of a conversation, which finds its sentences here. Nothing
-- reads it yet.
CREATE INDEX decision_sentence_original_conversation_idx ON proxiima_core.decision_sentence_original USING hash (conversation_id);

-- The surface row is written with row security off for the table's owner: a
-- fresh store has its policies only after the definitions pass that follows
-- the migrations, and forced security would refuse the row until then.
ALTER TABLE proxiima_core.spiice_surface NO FORCE ROW LEVEL SECURITY;
INSERT INTO proxiima_core.spiice_surface (table_name, spiice_id) VALUES
    ('proxiima_core.decision_v1', 'core');
ALTER TABLE ONLY proxiima_core.spiice_surface FORCE ROW LEVEL SECURITY;

ALTER TABLE proxiima_core.decision_statement ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.decision_statement FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.decision_v1 ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.decision_v1 FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.decision_sentence ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.decision_sentence FORCE ROW LEVEL SECURITY;
ALTER TABLE proxiima_core.decision_sentence_original ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.decision_sentence_original FORCE ROW LEVEL SECURITY;
