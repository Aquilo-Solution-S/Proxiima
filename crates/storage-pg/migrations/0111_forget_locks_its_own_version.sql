-- A forget locks its series and its version, as an erase does. This trigger
-- also looked up and locked every memory derived from the forgotten one. That
-- served a refusal which is long gone: a forgotten memory still grounds what
-- was derived from it. On a large store the lookup read the whole table.
DROP TRIGGER IF EXISTS memory_forget_grounding ON proxiima_core.memory;
DROP FUNCTION IF EXISTS proxiima_core.cooled_forget_grounding();
