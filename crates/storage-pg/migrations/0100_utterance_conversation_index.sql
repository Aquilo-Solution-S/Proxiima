-- The conversation read finds a conversation's turns by its ID. A hash index takes
-- an ID of any length.
CREATE INDEX utterance_v1_conversation_idx
    ON proxiima_core.utterance_v1 USING hash (conversation_id);
