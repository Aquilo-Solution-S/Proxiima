-- The original of a decision's sentence keeps who noted it and in which
-- session (`Proxiima.Decisions.StoredWith`). A turn stored later is compared
-- with both, and the version they were read from can be erased first: the share
-- of a private correction erases it
-- (`Causa.Decisions.sharing_first_changes_no_proof`).
--
-- Two columns, because a call without an attested session is known too.
-- `noted_by` is null where nobody knows any more who noted the sentence, and
-- such a sentence stays noted.
ALTER TABLE proxiima_core.decision_sentence_original
    ADD COLUMN noted_by uuid,
    ADD COLUMN noted_via uuid,
    ADD CONSTRAINT decision_sentence_original_writer_chk
        CHECK (noted_by IS NOT NULL OR noted_via IS NULL);

-- A sentence whose version is erased already gets no writer, and neither does
-- a deleted one: a deletion clears both, as it clears the conversation.
UPDATE proxiima_core.decision_sentence_original o
   SET noted_by = m."by", noted_via = m.via
  FROM proxiima_core.memory m
 WHERE m.t = o.noted_in AND o.words IS NOT NULL;
