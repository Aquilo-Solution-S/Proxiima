-- The embedding version of a head whose vectors are of the text's passages, one
-- for each. A head with another version, or none, has vectors of an earlier
-- server, which embedded a text whole: reconciliation queues it again, and they
-- answer searches until the new ones are stored. It names the version, because
-- an earlier server that embeds the text once more moves `embedding_version`
-- and leaves this one behind.
--
-- A text that fits a passage, 300 characters, has the vector of its only passage
-- already and is not embedded again.
ALTER TABLE proxiima_core.embedding_heads
    ADD COLUMN passages_version integer;

WITH short AS (
    SELECT t FROM proxiima_core.agent_note_v1 WHERE char_length(embed_text) <= 300
    UNION ALL
    SELECT t FROM proxiima_core.agent_derivation_v1 WHERE char_length(embed_text) <= 300
    UNION ALL
    SELECT t FROM proxiima_core.interpretation_v1 WHERE char_length(embed_text) <= 300
    UNION ALL
    SELECT t FROM proxiima_core.utterance_v1 WHERE char_length(embed_text) <= 300
    UNION ALL
    SELECT t FROM proxiima_core.decision_v1 WHERE char_length(embed_text) <= 300
    UNION ALL
    SELECT t FROM proxiima_core.goal WHERE char_length(embed_text) <= 300
)
UPDATE proxiima_core.embedding_heads head
   SET passages_version = head.embedding_version
  FROM short
 WHERE short.t = head.entity_id;
