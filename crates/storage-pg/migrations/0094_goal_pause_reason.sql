-- `Proxiima.Goals.changeFields` and `Proxiima.Goals.pauseReasonMax`:
-- a goal pause carries the caller's trimmed, non-blank reason of at most 1000
-- characters. Enforce on every new write immediately (`NOT VALID`) while
-- keeping pre-migration pause rows as `NULL` (read as a typed unknown rather
-- than an invented string). The trimmed character set matches Rust's
-- `char::is_whitespace` (Unicode `White_Space`) so the database backstop and
-- the Rust spring apply one rule.
ALTER TABLE proxiima_core.goal_change_v1
    ADD COLUMN reason text;

ALTER TABLE proxiima_core.goal_change_v1
    ADD CONSTRAINT goal_change_v1_reason_chk CHECK (
        ((change_kind = 'pause'::proxiima_core.goal_change_kind) = (reason IS NOT NULL))
        AND (
            (reason IS NULL)
            OR (
                (btrim(reason, U&'\0009\000A\000B\000C\000D\0020\0085\00A0\1680\2000\2001\2002\2003\2004\2005\2006\2007\2008\2009\200A\2028\2029\202F\205F\3000') = reason)
                AND (char_length(reason) BETWEEN 1 AND 1000)
            )
        )
    ) NOT VALID;
