//! Core Goal storage atoms.

use std::collections::HashSet;

use proxiima_core::storage_ports::OwnerWritePermit;
use proxiima_core::verbs::goal_write::{
    AchieveGoalAtomicRequest, ChildGoalDraft, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    DecomposeGoalOutcome, DecomposedGoalOutcome, GoalAtomicContext, GoalAuthorship, GoalDraft,
    GoalEvidenceRef, GoalPayloadWrite, GoalReplayOutcome, GoalReplayRequest, GoalState,
    GoalWriteOutcome, ModifyGoalAtomicRequest, SystemOrigin, TransitionGoalAtomicRequest,
};
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{
    EntityKind, GoalChange, GoalId, MemoryId, OwnerId, SchemaId, SchemaVersion, StorageError,
};
use sqlx::{PgConnection, Postgres, Transaction};

use crate::error::{internal, map_err};
use crate::sidecars::{PgSidecarKey, PgSidecarRegistryFrozen};
pub(crate) mod authority;
mod children;
mod commands;
mod evidence;
mod insert;
mod order;
pub(crate) mod prerequisites;
mod prior;
mod replay;
mod types;

use children::ensure_goal_children_closed;
use evidence::declared_evidence;
use insert::{
    PostLockGuard, RevisionWrite, SeriesStep, insert_goal, persist_goal_insert, prepare_goal_insert,
};
use prior::{
    DraftFromPayload, PriorVersion, active_head_series, child_draft, draft_from_payload,
    draft_from_stored, validate_goal_achievement, validate_goal_transition,
};
use replay::{
    JudgedRequest, achieve_replay_declaration, create_replay_declaration, edit_request_key,
    judge_goal_request, judge_goal_requests, modify_replay_declaration,
    transition_replay_declaration,
};
use types::{EvidenceTarget, RowColumns, StoredGoal};

pub(crate) use crate::verbs::goal_timeseries::{GoalEditKey, GoalRequestKey};

pub(crate) use commands::{
    CreatePermit, achieve_goal_atomic, create_goal_atomic, create_goal_in_tx,
    decompose_goal_atomic, modify_goal_atomic, transition_goal_atomic,
};
pub(crate) use insert::owner_follows_refusal;
pub(crate) use replay::rewrite_goal_replay;
pub(crate) use replay::{edited_goal_version, resolve_goal_command_replay_on};
