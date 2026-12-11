-- `Proxiima.Goals.GoalState` and `Proxiima.Goals.Event`: add `InProgress`
-- alongside `start` and `release` change kinds.
-- `goal_terminal_close_chk` keeps requiring `close_fact_t` strictly on
-- `Achieved` and `Abandoned`, so `InProgress` remains open.
ALTER TYPE proxiima_core.goal_state ADD VALUE 'InProgress' AFTER 'Active';
ALTER TYPE proxiima_core.goal_change_kind ADD VALUE 'start';
ALTER TYPE proxiima_core.goal_change_kind ADD VALUE 'release';
