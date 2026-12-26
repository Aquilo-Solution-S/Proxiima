use crate::authz::{KeyDeclaration, Replay, ToolAnswer, ToolEffect};
use crate::spiice::SPIICE_0;
use crate::spiice::contract::ResourceContract;
use crate::{ResourceKey, ScopeKey, ToolName};

use super::core_tools;

/// The kind of a [`ToolEffect`] as the manifest spells it, without its replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    ReadOnly,
    Additive,
    /// Widens who can read or join a space or Goal.
    Disclose,
    Destructive,
}

impl EffectKind {
    #[must_use]
    pub const fn of(effect: ToolEffect) -> Self {
        match effect {
            ToolEffect::ReadOnly => Self::ReadOnly,
            ToolEffect::Additive(_) => Self::Additive,
            ToolEffect::Disclose(_) => Self::Disclose,
            ToolEffect::Destructive(_) => Self::Destructive,
        }
    }
}

/// The MCP behaviour hints (`readOnlyHint`, `destructiveHint`,
/// `idempotentHint`, `openWorldHint`) as the wire carries them, beside the
/// effect's kind, which MCP has no hint for.
///
/// A projection of a [`ToolEffect`], never a declaration: nothing reads it
/// back. A read is not destructive; its `idempotent` is `None`, where MCP
/// gives it no meaning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct ToolAnnotations {
    /// `None` for a tool that declares no effect, which every gate reads as a write.
    pub effect: Option<EffectKind>,
    pub read_only: Option<bool>,
    pub destructive: Option<bool>,
    pub idempotent: Option<bool>,
    pub open_world: Option<bool>,
}

impl ToolAnnotations {
    /// A host tool: no `openWorldHint`, since the host did not say what else
    /// its tool reaches.
    #[must_use]
    pub const fn host(effect: ToolEffect) -> Self {
        // `Proxiima.ToolSurface.effectHints`.
        let (destructive, idempotent) = match effect {
            ToolEffect::ReadOnly => (Some(false), None),
            ToolEffect::Additive(replay) => {
                (Some(false), Some(matches!(replay, Replay::Idempotent)))
            }
            ToolEffect::Disclose(replay) | ToolEffect::Destructive(replay) => {
                (Some(true), Some(matches!(replay, Replay::Idempotent)))
            }
        };
        Self {
            effect: Some(EffectKind::of(effect)),
            read_only: Some(effect.is_read_only()),
            destructive,
            idempotent,
            open_world: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreActionMeta {
    pub tool: &'static str,
    pub action: &'static str,
    pub scope_key: &'static str,
    pub produces_schema_ids: &'static [&'static str],
}

/// Spiice #0's `proxiima://` resources, in declaration order.
///
/// The list is the contract's, not a second copy of it: advertising a
/// resource and dispatching it read the same `ResourceContract` entry.
#[must_use = "iterators are lazy and must be consumed"]
pub fn all_core_resources() -> impl Iterator<Item = &'static ResourceContract> {
    SPIICE_0.resources.iter()
}

/// The synthesized guide's canonical key. Its existing transport route
/// supplies the body; it does not add another resource dispatch route.
///
/// # Panics
///
/// If the static guide key is changed to a non-resource scope key.
#[must_use]
pub fn how_to_resource_key() -> ResourceKey {
    let ScopeKey::Resource(key) = ScopeKey::parse(crate::protocol::resource::HOW_TO)
        .expect("the guide resource constant is a resource scope key")
    else {
        unreachable!("the guide resource constant has the resource prefix")
    };
    key
}

#[must_use]
pub const fn how_to_resource_declaration() -> KeyDeclaration {
    KeyDeclaration::shared(Some(ToolEffect::ReadOnly))
}

/// The tool the stock host answers with a signed read link
/// (`Proxiima.Citations.readUrlTool`). A host that answers it itself serves
/// it under this name, with [`READ_URL_EFFECT`] and [`READ_URL_ANSWER`].
pub const READ_URL_TOOL: &str = crate::ledger!(Proxiima.Citations.readUrlTool);

/// What [`READ_URL_TOOL`] does: it reads.
pub const READ_URL_EFFECT: ToolEffect = ToolEffect::ReadOnly;

/// What [`READ_URL_TOOL`] answers: a link that fetches its one file by itself
/// until it expires.
pub const READ_URL_ANSWER: ToolAnswer = ToolAnswer::Credential;

#[must_use = "iterators are lazy and must be consumed"]
pub fn all_core_actions() -> impl Iterator<Item = &'static CoreActionMeta> {
    core_tools::goal::CORE_GOAL_ACTIONS
        .iter()
        .chain(core_tools::fact::CORE_FACT_ACTIONS.iter())
        .chain(core_tools::membership::CORE_MEMBERSHIP_ACTIONS.iter())
        .chain(core_tools::transfer::CORE_TRANSFER_ACTIONS.iter())
        .chain(core_tools::share::CORE_SHARE_ACTIONS.iter())
        .chain(core_tools::upload::CORE_UPLOAD_ACTIONS.iter())
}

#[must_use]
pub fn core_action_meta(tool: &str, action: &str) -> Option<&'static CoreActionMeta> {
    all_core_actions().find(|meta| meta.tool == tool && meta.action == action)
}

/// Every scope key a `ToolScope::Palette` can be asked about, for a frozen
/// registry.
///
/// The scope gate is key membership ([`crate::ToolScope::allows`]), and
/// `read_resource` funnels through that same gate with the resource's scope key
/// standing in for a tool name — so a palette assembled from tools alone denies
/// every `proxiima://` read rather than merely not advertising it. Resource keys
/// are therefore part of the canonical enumeration, not an optional extra a
/// caller remembers to append.
///
/// Flat tools contribute their id; dispatchers contribute one `tool:action`
/// leaf per action, because the gate authorizes them at that granularity
/// ([`ToolDescriptor::palette_keys`](crate::catalog::ToolDescriptor::palette_keys),
/// argv-keyed dispatchers included). Sorted by canonical spelling, without
/// duplicates.
#[must_use]
pub fn canonical_scope_keys(registry: &crate::SpiiceRegistryFrozen) -> Vec<ScopeKey> {
    canonical_scope_keys_excluding(registry, &[])
}

/// [`canonical_scope_keys`] minus every id in `exclude`.
///
/// Exclusion is applied to the *tool name* before its actions are expanded, so
/// naming a dispatcher removes all of its leaves in one step and an action
/// added to it later cannot silently re-enter the palette. An exact action
/// key removes only that leaf. Resource keys are
/// excluded by their exact scope key. An entry of `exclude` that is no scope
/// key, or names no registered tool or resource, excludes nothing.
///
/// # Panics
///
/// Never for a registry from `try_freeze`, which checks that every tool name
/// and action is a scope key part.
#[must_use]
pub fn canonical_scope_keys_excluding(
    registry: &crate::SpiiceRegistryFrozen,
    exclude: &[&str],
) -> Vec<ScopeKey> {
    let excluded: std::collections::HashSet<ScopeKey> = exclude
        .iter()
        .filter_map(|id| ScopeKey::parse(id).ok())
        .collect();
    let mut keys = Vec::new();
    for tool in registry.list_mcp_tools() {
        let name = ToolName::parse(tool.name)
            .expect("try_freeze refuses a tool name that is no scope key");
        if excluded.contains(&ScopeKey::Tool(name)) {
            continue;
        }
        keys.extend(
            tool.palette_keys()
                .into_iter()
                .filter(|key| !excluded.contains(key)),
        );
    }
    keys.extend(
        all_core_resources()
            .map(|resource| ScopeKey::Resource(resource.key()))
            .filter(|key| !excluded.contains(key)),
    );
    let guide = ScopeKey::Resource(how_to_resource_key());
    if !excluded.contains(&guide) {
        keys.push(guide);
    }
    keys.sort();
    keys.dedup();
    keys
}

/// The canonical keys every deployment serves: all declared reads and core
/// resources, including the synthesized guide. Caller scopes remain exact.
///
/// # Panics
///
/// As [`canonical_scope_keys`].
#[must_use]
pub fn canonical_served_read_keys(registry: &crate::SpiiceRegistryFrozen) -> Vec<ScopeKey> {
    let mut keys: Vec<ScopeKey> = registry
        .list_mcp_tools()
        .iter()
        .flat_map(crate::catalog::ToolDescriptor::served_read_keys)
        .chain(
            all_core_resources()
                .filter(|resource| resource.declaration().is_read())
                .map(|resource| ScopeKey::Resource(resource.key())),
        )
        .chain(std::iter::once(ScopeKey::Resource(how_to_resource_key())))
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

#[cfg(test)]
mod effect_tests {
    use super::ToolAnnotations;
    use crate::authz::{ALL_EFFECTS, Replay};

    #[test]
    fn mandatory_served_reads_include_owner_reads_resources_and_the_guide() {
        let registry = crate::SpiiceRegistry::new().freeze_or_panic_for_tests();
        let mandatory = super::canonical_served_read_keys(&registry);
        let canonical = super::canonical_scope_keys(&registry);
        for key in &mandatory {
            assert!(canonical.contains(key), "{key}");
        }
        for text in [
            crate::protocol::tool::CORE_SEARCH_MEMORIES,
            "core_list_members",
            "core_preview_share",
            crate::protocol::resource::MEMORY,
            crate::protocol::resource::HOW_TO,
        ] {
            let key = crate::ScopeKey::parse(text).expect("canonical key");
            assert!(mandatory.contains(&key), "{text}");
        }
        assert!(!mandatory.contains(
            &crate::ScopeKey::parse(crate::protocol::tool::CORE_REMEMBER).expect("write key")
        ));
        for resource in super::all_core_resources() {
            let key = crate::ScopeKey::Resource(resource.key());
            assert_eq!(
                mandatory.contains(&key),
                crate::ServedSurface::Palette(Vec::new()).admits(&key, resource.declaration()),
                "mandatory inventory and empty deployment admission agree for {key}"
            );
        }
        let excluded = super::canonical_scope_keys_excluding(
            &registry,
            &[
                crate::protocol::tool::CORE_MEMBERSHIP,
                crate::protocol::resource::HOW_TO,
            ],
        );
        assert!(!excluded.contains(&crate::ScopeKey::Resource(super::how_to_resource_key())));
        assert!(!excluded.iter().any(|key| matches!(key, crate::ScopeKey::Action { tool, .. } if tool.as_str() == crate::protocol::tool::CORE_MEMBERSHIP)));
    }

    #[test]
    fn registration_projects_reach_independently_of_effect() {
        let registry = crate::SpiiceRegistry::new().freeze_or_panic_for_tests();
        for (name, hints) in [
            (crate::protocol::tool::CORE_SEARCH_MEMORIES, (true, true)),
            (crate::protocol::tool::CORE_UPLOAD, (false, true)),
            (crate::protocol::tool::CORE_THINK, (true, true)),
            (crate::protocol::tool::CORE_DERIVE, (false, true)),
            (crate::protocol::tool::CORE_INTERPRET, (false, true)),
            (crate::protocol::tool::CORE_GOAL, (false, true)),
            (crate::protocol::tool::CORE_MEMORY_SPACES, (true, false)),
        ] {
            let annotations = registry.mcp_tool(name).unwrap().annotations().unwrap();
            assert_eq!(
                (annotations.read_only, annotations.open_world),
                (Some(hints.0), Some(hints.1))
            );
        }
    }

    /// The core keys that widen who reads or joins a space or Goal declare
    /// themselves a disclosure, and no other core key does.
    #[test]
    fn exactly_the_widening_core_keys_disclose() {
        let registry = crate::SpiiceRegistry::new().freeze_or_panic_for_tests();
        let mut disclosing = Vec::new();
        for tool in registry.list_mcp_tools() {
            if tool.action_arg_specs.is_empty() && tool.argv_action_specs.is_empty() {
                if tool.effect.is_some_and(super::ToolEffect::is_disclose) {
                    assert_eq!(
                        tool.effect,
                        Some(super::ToolEffect::Disclose(Replay::NonIdempotent))
                    );
                    disclosing.push(tool.name.to_string());
                }
                continue;
            }
            for (action, effect) in tool.actions() {
                if effect.is_disclose() {
                    // A share names the sentences the group has afterwards.
                    let replay = if tool.name == crate::protocol::tool::CORE_SHARE {
                        Replay::Idempotent
                    } else {
                        Replay::NonIdempotent
                    };
                    assert_eq!(effect, super::ToolEffect::Disclose(replay));
                    disclosing.push(format!("{}:{action}", tool.name));
                }
            }
        }
        disclosing.sort();
        assert_eq!(
            disclosing,
            [
                "core_fork",
                "core_goal:bind_work",
                "core_goal:grant_access",
                "core_goal:publish",
                "core_membership:add_member",
                "core_share:give",
                "core_share:share",
            ]
        );
    }

    /// A client that lists only reads, or only writes, can list every core
    /// tool: none holds both.
    #[test]
    fn no_core_tool_mixes_reads_and_writes() {
        let registry = crate::SpiiceRegistry::new().freeze_or_panic_for_tests();
        for tool in registry.list_mcp_tools() {
            let reads: std::collections::BTreeSet<bool> = tool
                .actions()
                .map(|(_, effect)| effect.is_read_only())
                .collect();
            assert!(reads.len() < 2, "{} reads and writes", tool.name);
        }
    }

    /// The manifest tells a disclosure from a destructive write.
    #[test]
    fn a_disclosure_serializes_as_its_own_kind() {
        let registry = crate::SpiiceRegistry::new().freeze_or_panic_for_tests();
        let kind = |name: &str| {
            serde_json::to_value(registry.mcp_tool(name).unwrap().annotations().unwrap())
                .unwrap()["effect"]
                .clone()
        };
        assert_eq!(kind(crate::protocol::tool::CORE_FORK), "disclose");
        assert_eq!(kind(crate::protocol::tool::CORE_FORGET), "destructive");
    }

    /// The projection never emits a combination MCP gives no meaning:
    /// a read destroys nothing and carries no idempotent hint, a write
    /// carries both.
    #[test]
    fn every_effect_projects_to_one_wire_shape() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        let hints_rows = vectors["Proxiima.ToolSurface.effectHints"]
            .as_array()
            .unwrap();
        let replay_rows = vectors["Proxiima.ToolSurface.replayOf"].as_array().unwrap();
        assert_eq!(hints_rows.len(), ALL_EFFECTS.len());
        assert_eq!(replay_rows.len(), ALL_EFFECTS.len());
        for effect in ALL_EFFECTS {
            let replay = if effect.replay() == Replay::Idempotent {
                "idempotent"
            } else {
                "nonIdempotent"
            };
            let input = crate::authz::effect_vector(effect);
            let hint_row = hints_rows.iter().find(|row| row["in"][0] == input).unwrap();
            let replay_row = replay_rows
                .iter()
                .find(|row| row["in"][0] == input)
                .unwrap();
            let host = ToolAnnotations::host(effect);
            assert_eq!(
                host.read_only,
                hint_row["out"]["readOnly"].as_bool(),
                "{hint_row}"
            );
            assert_eq!(
                host.destructive,
                hint_row["out"]["destructive"].as_bool(),
                "{hint_row}"
            );
            assert_eq!(
                host.idempotent,
                hint_row["out"]["idempotent"].as_bool(),
                "{hint_row}"
            );
            assert_eq!(replay_row["out"], replay, "{replay_row}");
            assert_eq!(host.open_world, None);
        }
    }
}

#[cfg(test)]
mod scope_key_tests {
    use super::{all_core_resources, canonical_scope_keys, canonical_scope_keys_excluding};
    use crate::{ScopeKey, SpiiceRegistry};

    fn default_registry() -> crate::SpiiceRegistryFrozen {
        SpiiceRegistry::default()
            .try_freeze()
            .expect("the default registry seals")
    }

    /// `ResourceContract::key` parses the declared spelling and panics on
    /// anything else; this is the table that keeps it from ever doing so.
    #[test]
    fn every_core_resource_declares_a_resource_key() {
        let mut seen = 0;
        for resource in all_core_resources() {
            assert_eq!(
                resource.key().to_string(),
                resource.scope_key,
                "{} prints as the string it declares",
                resource.name
            );
            seen += 1;
        }
        assert!(seen > 0, "the table is not empty");
    }

    /// The canonical external strings did not change: every key of the
    /// default registry's palette prints as the string that parses to it,
    /// and the palette is sorted by that string without duplicates.
    #[test]
    fn every_canonical_key_round_trips_through_its_canonical_string() {
        let keys = canonical_scope_keys(&default_registry());
        assert!(!keys.is_empty());
        for key in &keys {
            let text = key.to_string();
            let parsed = ScopeKey::parse(&text).expect("a canonical key parses");
            assert_eq!(&parsed, key, "{text}");
            assert_eq!(parsed.to_string(), text);
        }
        let spelled: Vec<String> = keys.iter().map(ToString::to_string).collect();
        let mut sorted = spelled.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(spelled, sorted, "key order is the order of the strings");
    }

    #[test]
    fn excluding_an_exact_action_key_keeps_its_siblings() {
        let registry = default_registry();
        let excluded = "core_membership:remove_member";
        let sibling = "core_membership:add_member";
        let all = canonical_scope_keys(&registry);
        let excluded = ScopeKey::parse(excluded).expect("write action key");
        let sibling = ScopeKey::parse(sibling).expect("sibling action key");
        assert!(all.contains(&excluded));
        assert!(all.contains(&sibling));
        let without = canonical_scope_keys_excluding(&registry, &["core_membership:remove_member"]);
        assert!(!without.contains(&excluded));
        assert!(without.contains(&sibling));
        assert_eq!(without.len() + 1, all.len());
    }

    /// Excluding a dispatcher removes its leaves; an entry that is no key, or
    /// names nothing, excludes nothing and does not fail.
    #[test]
    fn exclusion_takes_a_tool_or_a_resource_and_ignores_text_that_is_no_key() {
        let registry = default_registry();
        let all = canonical_scope_keys(&registry);
        let leaf = ScopeKey::parse("core_goal:set").expect("a leaf");
        let resource = ScopeKey::parse("resource:memory").expect("a resource");
        assert!(all.contains(&leaf));
        assert!(all.contains(&resource));

        let without = canonical_scope_keys_excluding(
            &registry,
            &[
                "core_goal",
                "resource:memory",
                "",
                "a:b:c",
                "not a key",
                "nope",
            ],
        );
        assert!(!without.contains(&leaf));
        assert!(!without.contains(&resource));
        assert!(
            without.iter().all(|key| all.contains(key)),
            "exclusion never adds a key"
        );
        assert_eq!(
            canonical_scope_keys_excluding(&registry, &["", "a:b:c", "not a key", "nope"]),
            all
        );
    }
}
