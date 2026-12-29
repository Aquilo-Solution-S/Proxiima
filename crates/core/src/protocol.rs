//! Typed protocol identifiers shared by core MCP catalogs, profiles, and
//! resource routing.

pub mod tool {
    pub const CORE_SEARCH_MEMORIES: &str = "core_search_memories";
    pub const CORE_RECALL: &str = "core_recall";
    pub const CORE_THINK: &str = "core_think";
    pub const CORE_MEMORY_SPACES: &str = "core_memory_spaces";
    pub const CORE_REMEMBER: &str = "core_remember";
    pub const CORE_DECIDE: &str = "core_decide";
    pub const CORE_EPISODE_COMMIT: &str = "core_episode_commit";
    pub const CORE_RECORD_UTTERANCE: &str = "core_record_utterance";
    pub const CORE_RECORD_UTTERANCE_BATCH: &str = "core_record_utterance_batch";
    pub const CORE_DERIVE: &str = "core_derive";
    pub const CORE_INTERPRET: &str = "core_interpret";
    pub const CORE_GOAL: &str = "core_goal";
    pub const CORE_FORK: &str = "core_fork";
    pub const CORE_FACT: &str = "core_fact";
    pub const CORE_MEMBERSHIP: &str = "core_membership";
    pub const CORE_LIST_MEMBERS: &str = "core_list_members";
    pub const CORE_TRANSFER: &str = "core_transfer";
    pub const CORE_PREVIEW_SHARE: &str = "core_preview_share";
    pub const CORE_SHARE: &str = "core_share";
    pub const CORE_UPLOAD: &str = "core_upload";
    pub const CORE_FORGET: &str = "core_forget";
    pub const CORE_RESTORE: &str = "core_restore";
    pub const CORE_RETENTION: &str = "core_retention";
    pub const CORE_SET_RETENTION: &str = "core_set_retention";
}

pub mod action {
    pub const CORE_FACT_CITATION_OF_FACT: &str = "core_fact:citation_of_fact";
    pub const CORE_FACT_FACTS_CITING_OBJECT: &str = "core_fact:facts_citing_object";

    pub const CORE_GOAL_SET: &str = "core_goal:set";
    pub const CORE_GOAL_START: &str = "core_goal:start";
    pub const CORE_GOAL_RELEASE: &str = "core_goal:release";
    pub const CORE_GOAL_PAUSE: &str = "core_goal:pause";
    pub const CORE_GOAL_RESUME: &str = "core_goal:resume";
    pub const CORE_GOAL_ABANDON: &str = "core_goal:abandon";
    pub const CORE_GOAL_MODIFY: &str = "core_goal:modify";
    pub const CORE_GOAL_MARK_ACHIEVED: &str = "core_goal:mark_achieved";
    pub const CORE_GOAL_DECOMPOSE: &str = "core_goal:decompose";
    pub const CORE_GOAL_GRANT_ACCESS: &str = "core_goal:grant_access";
    pub const CORE_GOAL_REVOKE_ACCESS: &str = "core_goal:revoke_access";
    pub const CORE_GOAL_PUBLISH: &str = "core_goal:publish";
    pub const CORE_GOAL_UNPUBLISH: &str = "core_goal:unpublish";
    pub const CORE_GOAL_BIND_WORK: &str = "core_goal:bind_work";
    pub const CORE_GOAL_UNBIND_WORK: &str = "core_goal:unbind_work";

    pub const CORE_MEMBERSHIP_ADD_MEMBER: &str = "core_membership:add_member";
    pub const CORE_MEMBERSHIP_REMOVE_MEMBER: &str = "core_membership:remove_member";

    pub const CORE_TRANSFER_TO_OWNER: &str = "core_transfer:transfer_to_owner";

    pub const CORE_SHARE_SHARE: &str = "core_share:share";
    pub const CORE_SHARE_GIVE: &str = "core_share:give";
    pub const CORE_SHARE_TAKE_BACK: &str = "core_share:take_back";

    pub const CORE_UPLOAD_PREPARE: &str = "core_upload:prepare";
    pub const CORE_UPLOAD_COMPLETE: &str = "core_upload:complete";
    pub const CORE_UPLOAD_ABORT: &str = "core_upload:abort";
    pub const CORE_FORK: &str = "core_fork";
}

pub mod resource {
    pub const HOW_TO: &str = crate::ledger!(Proxiima.ToolSurface.guideScopeKey);
    pub const MEMORY: &str = "resource:memory";
    pub const MEMORIES: &str = "resource:memories";
    pub const CONVERSATION: &str = "resource:conversation";
    pub const MEMORY_IMPACT: &str = "resource:memory-impact";
    pub const MEMORY_WHY: &str = "resource:memory-why";
    pub const MEMORY_LINEAGE: &str = "resource:memory-lineage";
    pub const MEMORY_COUNTS: &str = "resource:memory-counts";
    pub const MEMORY_RETRACTED_GROUNDS: &str = "resource:memory-retracted-grounds";
    pub const MEMORY_FORGOTTEN: &str = "resource:memory-forgotten";
    pub const TOOLS: &str = "resource:tools";
    pub const GRAPH: &str = "resource:graph";
    pub const SCHEMAS: &str = "resource:schemas";
    pub const SCHEMA: &str = "resource:schema";
    pub const GOALS: &str = "resource:goals";
    pub const GOAL: &str = "resource:goal";
    pub const GOAL_SURROUNDINGS: &str = "resource:goal-surroundings";
    pub const GOAL_VERSIONS: &str = "resource:goal-versions";
}

pub mod profile {
    pub const FULL: &str = crate::ledger!(Proxiima.ToolSurface.fullProfile);
    pub const MEMORY: &str = crate::ledger!(Proxiima.ToolSurface.memoryProfile);
}
