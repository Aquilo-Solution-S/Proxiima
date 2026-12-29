use std::collections::{HashMap, HashSet};

use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{EntityKind, StorageError};

use uuid::Uuid;

use super::{MigrationInput, MigrationPlan, PgSchemaEvolution, refused};

// `Proxiima.SchemaEvolution.mappingChecks`.
pub(super) fn plan(
    program: &PgSchemaEvolution,
    input: &MigrationInput,
    plan: &MigrationPlan,
) -> Result<(), StorageError> {
    if input.owner != plan.owner {
        return Err(refused("migration input and plan owners differ"));
    }

    let mut source_kinds = HashMap::new();
    let mut source_ids = HashSet::new();
    for source in &input.memories {
        insert_source(
            &mut source_ids,
            &mut source_kinds,
            source.id().into_inner(),
            SourceKind::Memory(source.kind()),
        )?;
    }
    for source in &input.goals {
        insert_source(
            &mut source_ids,
            &mut source_kinds,
            source.id().into_inner(),
            SourceKind::Goal,
        )?;
    }
    for source in &input.blobs {
        insert_source(
            &mut source_ids,
            &mut source_kinds,
            source.id(),
            SourceKind::Blob,
        )?;
    }
    if plan.mappings.len() != source_ids.len()
        || plan.mappings.keys().any(|id| !source_ids.contains(id))
    {
        return Err(refused(
            "migration mappings do not cover exactly the source records",
        ));
    }

    let targets = target_declarations(program);
    let mut referenced_targets = HashMap::<Uuid, Vec<Uuid>>::new();
    for (source, mapping) in &plan.mappings {
        let mut local = HashSet::new();
        for target in mapping.targets() {
            if !local.insert(target) {
                return Err(refused("migration mapping repeats a target identity"));
            }
            referenced_targets.entry(target).or_default().push(*source);
        }
        validate_mapping_kind(*source, mapping, &source_kinds, plan)?;
    }

    for target in &plan.memories {
        validate_memory_target(target, &targets, input, &source_kinds)?;
    }
    for target in &plan.goals {
        validate_goal_target(target, &targets, input, &source_kinds)?;
    }
    for target in &plan.blobs {
        validate_blob_target(target, &targets, input, &source_kinds)?;
    }

    let actual_target_ids = plan
        .memories
        .iter()
        .map(|target| target.id)
        .chain(plan.goals.iter().map(|target| target.id))
        .chain(plan.blobs.iter().map(|target| target.id))
        .collect::<Vec<_>>();
    if actual_target_ids.iter().collect::<HashSet<_>>().len() != actual_target_ids.len() {
        return Err(refused("migration plan repeats a target identity"));
    }
    let actual_targets = actual_target_ids.into_iter().collect::<HashSet<_>>();
    if actual_targets != referenced_targets.keys().copied().collect() {
        return Err(refused(
            "every planned target must be referenced by a source mapping",
        ));
    }

    validate_fact_merges(input, &referenced_targets)?;
    validate_blob_merges(input, &referenced_targets)?;
    validate_retained_state(input, plan, &referenced_targets)?;
    validate_goal_series(input, plan, &referenced_targets)?;
    validate_goal_evidence(input, plan)?;
    let successors = GoalSeriesSuccessors::new(input, plan);
    for target in &plan.goals {
        successors.prerequisites_of(input, &referenced_targets[&target.id], target)?;
        successors.follows_of(input, &referenced_targets[&target.id], target)?;
    }
    Ok(())
}

/// Where each Goal series is after this step, for the prerequisites that
/// name it: a series an earlier step or Owner moved is taken to its terminal
/// series (`MigrationInput::mapped_series`), then each through the series
/// this step places its versions in; a series no step moves stays.
pub(super) struct GoalSeriesSuccessors<'a> {
    earlier: &'a HashMap<Uuid, Vec<Uuid>>,
    this_step: HashMap<Uuid, Vec<Uuid>>,
}

impl<'a> GoalSeriesSuccessors<'a> {
    pub(super) fn new(input: &'a MigrationInput, plan: &MigrationPlan) -> Self {
        let source_series = input
            .goals
            .iter()
            .map(|goal| (goal.id().into_inner(), goal.series()))
            .collect::<HashMap<_, _>>();
        let target_series = plan
            .goals
            .iter()
            .map(|target| (target.id, target.series))
            .collect::<HashMap<_, _>>();
        let mut this_step = HashMap::<Uuid, Vec<Uuid>>::new();
        for (source, mapping) in &plan.mappings {
            let Some(series) = source_series.get(source) else {
                continue;
            };
            for target in mapping.targets() {
                if let Some(target_series) = target_series.get(&target) {
                    let placed = this_step.entry(*series).or_default();
                    if !placed.contains(target_series) {
                        placed.push(*target_series);
                    }
                }
            }
        }
        Self {
            earlier: &input.mapped_series,
            this_step,
        }
    }

    /// The series a prerequisite naming `series` names after this step: the
    /// series itself while it keeps a version, else the one series its Goal
    /// moved to. A series split into several new ones names none of them.
    pub(super) fn successor(&self, series: Uuid) -> Result<Uuid, StorageError> {
        let through_this_step = |id: Uuid| {
            self.this_step
                .get(&id)
                .map_or_else(|| vec![id], Clone::clone)
        };
        let mut after = self
            .earlier
            .get(&series)
            .map_or_else(|| vec![series], Clone::clone)
            .into_iter()
            .flat_map(through_this_step)
            .collect::<Vec<_>>();
        after.sort_unstable();
        after.dedup();
        if after.contains(&series) {
            return Ok(series);
        }
        match after.as_slice() {
            [one] => Ok(*one),
            _ => Err(refused(format!(
                "a Goal waits on series {series}, which this evolution splits into several \
                 series: keep the series (MigrationSeries::Retain) for one of its parts"
            ))),
        }
    }

    /// The prerequisites a target version holds: its source's list, each
    /// series where it is after this step, in the source's order and once.
    /// Every contributor of a merged target must state the same list, and no
    /// target may come to wait on its own series.
    pub(super) fn prerequisites_of(
        &self,
        input: &MigrationInput,
        contributors: &[Uuid],
        target: &super::plan::GoalTarget,
    ) -> Result<Vec<Uuid>, StorageError> {
        let held = self.carried(&target.source.prerequisite_handles)?;
        for contributor in input
            .goals
            .iter()
            .filter(|goal| contributors.contains(&goal.id().into_inner()))
        {
            if self.carried(&contributor.prerequisite_handles)? != held {
                return Err(refused(
                    "schema migration cannot merge Goal versions that wait on different \
                     prerequisites",
                ));
            }
        }
        if held.contains(&target.series) {
            return Err(refused(format!(
                "Goal version {} would wait on its own series: a series it waits on moves \
                 into it",
                target.id
            )));
        }
        Ok(held)
    }

    /// The series a target version follows up: its source's, where that
    /// series is after this step (`Proxiima.Goals.followRevision`), so the
    /// row and a retry's declaration name the same series. Every contributor
    /// of a merged target must follow up the same one, and no target may
    /// come to follow up its own series.
    pub(super) fn follows_of(
        &self,
        input: &MigrationInput,
        contributors: &[Uuid],
        target: &super::plan::GoalTarget,
    ) -> Result<Option<Uuid>, StorageError> {
        let held = target
            .source
            .follows_handle
            .map(|series| self.successor(series))
            .transpose()?;
        for contributor in input
            .goals
            .iter()
            .filter(|goal| contributors.contains(&goal.id().into_inner()))
        {
            let followed = contributor
                .follows_handle
                .map(|series| self.successor(series))
                .transpose()?;
            if followed != held {
                return Err(refused(
                    "schema migration cannot merge Goal versions that follow up different Goals",
                ));
            }
        }
        if held == Some(target.series) {
            return Err(refused(format!(
                "Goal version {} would follow up its own series: the series it follows up \
                 moves into it",
                target.id
            )));
        }
        Ok(held)
    }

    fn carried(&self, handles: &[Uuid]) -> Result<Vec<Uuid>, StorageError> {
        crate::verbs::goal_write::prerequisites::carry(handles, |series| self.successor(series))
    }
}

/// Where the memory a Goal version's evidence `pin` names is after this step.
/// The transaction's terminal mapping for the pin comes first (an earlier
/// step, or an Owner this step processed before), else the pin itself; each
/// of those ids is then taken through this step's mapping, or stays where no
/// source of this step has it. The order matters: a memory an earlier step
/// retained and split is followed into both parts when this step evolves it
/// again, as a split in this step would be. Memory and Goal ids are
/// disjoint, so a mapping keyed by an evidence pin is a memory's.
fn evidence_successors(input: &MigrationInput, plan: &MigrationPlan, pin: Uuid) -> Vec<Uuid> {
    let through_this_step = |id: Uuid| -> Vec<Uuid> {
        plan.mappings
            .get(&id)
            .map_or_else(|| vec![id], |mapping| mapping.targets().collect())
    };
    match input.mapped.get(&pin) {
        Some(earlier) => earlier
            .iter()
            .copied()
            .flat_map(through_this_step)
            .collect(),
        None => through_this_step(pin),
    }
}

/// A Goal version's evidence pin goes only with its memory. The pins whose
/// memory keeps its id stay, as often and in the order the source names them;
/// every pin is where a memory the source pinned is after this step; and every
/// other pin is named once. Checking each target against `target.source`
/// covers every contributor, since merged contributors state the same evidence
/// (`validate_retained_state`).
// `Proxiima.SchemaEvolution.MappingCheck.goalEvidenceGoesWithItsMemory`, `Causa.admitsEvidencePins`.
fn validate_goal_evidence(
    input: &MigrationInput,
    plan: &MigrationPlan,
) -> Result<(), StorageError> {
    for target in &plan.goals {
        let source = &target.source.evidence_t;
        let successors = source
            .iter()
            .map(|pin| (*pin, evidence_successors(input, plan, *pin)))
            .collect::<HashMap<_, _>>();
        // `Causa.keptPin`: a pin the source holds whose memory keeps its id.
        let kept = |pin: &&Uuid| successors.get(pin).is_some_and(|after| after.contains(pin));
        let pins = target
            .pins
            .evidence
            .iter()
            .map(|id| id.into_inner())
            .collect::<Vec<_>>();

        let source_kept = source.iter().filter(kept).collect::<Vec<_>>();
        let target_kept = pins.iter().filter(kept).collect::<Vec<_>>();
        let first_difference = (0..source_kept.len().max(target_kept.len())).find_map(|k| {
            match (source_kept.get(k), target_kept.get(k)) {
                (Some(left), Some(right)) if left == right => None,
                (Some(pin), _) | (None, Some(pin)) => Some(**pin),
                (None, None) => None,
            }
        });
        if let Some(pin) = first_difference {
            let unmoved = !plan.mappings.contains_key(&pin) && !input.mapped.contains_key(&pin);
            return Err(refused(format!(
                "Goal version {} does not keep evidence {pin}, whose memory keeps its id, as \
                 often and where its source has it: pass the source's pins (MigrationGoal::pins) \
                 and change `evidence` only for a memory this evolution gives a new id{}",
                target.id,
                if unmoved {
                    "; a pin on a memory another Owner or a later step moves is rewritten in a \
                     dependent step that reads that mapping (MigrationInput::mapped_one)"
                } else {
                    ""
                }
            )));
        }

        if let Some(pin) = pins
            .iter()
            .find(|pin| !successors.values().any(|after| after.contains(pin)))
        {
            return Err(refused(match successors.get(pin) {
                Some(after) => format!(
                    "Goal version {} keeps evidence {pin} on an id this transaction retires: \
                     re-point it to where its memory is ({after:?}) or leave it out",
                    target.id
                ),
                None => format!(
                    "Goal version {} gains evidence {pin} that no pin of its source leads to: \
                     a version keeps the evidence its source declared",
                    target.id
                ),
            }));
        }

        let mut named = HashSet::new();
        if let Some(twice) = pins
            .iter()
            .filter(|pin| !kept(pin))
            .find(|pin| !named.insert(**pin))
        {
            return Err(refused(format!(
                "Goal version {} names evidence {twice} twice: name a memory that two pinned \
                 memories merge into once",
                target.id
            )));
        }
    }
    Ok(())
}

/// Each Goal target series holds every source series that contributes to it
/// whole and in order: as many versions, and the contributors of its `k`-th
/// version from that source are exactly the source's `k`-th version. Both
/// series are ordered by id, the order a read replays.
// `Causa.admitsGoalPlacement`.
fn validate_goal_series(
    input: &MigrationInput,
    plan: &MigrationPlan,
    contributors: &HashMap<Uuid, Vec<Uuid>>,
) -> Result<(), StorageError> {
    let mut sources = HashMap::<Uuid, Vec<Uuid>>::new();
    for goal in &input.goals {
        sources
            .entry(goal.series())
            .or_default()
            .push(goal.id().into_inner());
    }
    for versions in sources.values_mut() {
        versions.sort_unstable();
    }
    let source_series = sources
        .iter()
        .flat_map(|(series, versions)| versions.iter().map(move |version| (*version, *series)))
        .collect::<HashMap<_, _>>();

    let mut targets = HashMap::<Uuid, Vec<Uuid>>::new();
    for target in &plan.goals {
        targets.entry(target.series).or_default().push(target.id);
    }
    for (series, versions) in &mut targets {
        versions.sort_unstable();
        let contributing = versions
            .iter()
            .flat_map(|version| &contributors[version])
            .filter_map(|source| source_series.get(source))
            .collect::<HashSet<_>>();
        for source in contributing {
            let whole = &sources[source];
            let in_order = whole.len() == versions.len()
                && versions.iter().zip(whole).all(|(version, expected)| {
                    contributors[version]
                        .iter()
                        .filter(|c| source_series.get(c) == Some(source))
                        .eq([expected])
                });
            if !in_order {
                return Err(refused(format!(
                    "Goal target series {series} does not hold source series {source} whole and \
                     in order; a Goal's versions move together: reserve one series with \
                     MigrationPlan::new_series and place every version of the Goal in it"
                )));
            }
        }
    }
    Ok(())
}

fn validate_retained_state(
    input: &MigrationInput,
    plan: &MigrationPlan,
    contributors: &HashMap<Uuid, Vec<Uuid>>,
) -> Result<(), StorageError> {
    for target in &plan.memories {
        let sources = &contributors[&target.id];
        if !sources.contains(&target.source.id().into_inner()) {
            return Err(refused(
                "memory target attribution must come from a mapped contributor",
            ));
        }
        let forgotten = target.source.row.forgotten_at.is_some();
        if input
            .memories
            .iter()
            .filter(|m| sources.contains(&m.id().into_inner()))
            .any(|m| m.row.forgotten_at.is_some() != forgotten)
        {
            return Err(refused(
                "schema migration cannot merge live and forgotten memories",
            ));
        }
    }
    for target in &plan.goals {
        let sources = &contributors[&target.id];
        if !sources.contains(&target.source.id().into_inner()) {
            return Err(refused(
                "Goal target attribution must come from a mapped contributor",
            ));
        }
        // A target series holds each source series whole, so one version
        // decides for its series.
        if input
            .goals
            .iter()
            .filter(|g| sources.contains(&g.id().into_inner()))
            .any(|g| g.forgotten_at.is_some() != target.source.forgotten_at.is_some())
        {
            return Err(refused(
                "schema migration cannot merge live and forgotten Goals",
            ));
        }
        if input
            .goals
            .iter()
            .filter(|g| sources.contains(&g.id().into_inner()))
            .any(|g| g.state != target.source.state)
        {
            return Err(refused(
                "schema migration cannot merge different Goal lifecycle states",
            ));
        }
        if input
            .goals
            .iter()
            .filter(|g| sources.contains(&g.id().into_inner()))
            .any(|g| {
                g.evidence_t != target.source.evidence_t
                    || g.evidence_cleared != target.source.evidence_cleared
            })
        {
            return Err(refused(
                "schema migration cannot merge Goal versions that state different evidence",
            ));
        }
        // `Proxiima.Goals.changeRecord`: the target keeps one stored change,
        // so its contributors must have stored the same one, an unrecorded
        // change included; none is chosen over another.
        if input
            .goals
            .iter()
            .filter(|g| sources.contains(&g.id().into_inner()))
            .any(|g| g.change != target.source.change)
        {
            return Err(refused(
                "schema migration cannot merge Goal versions that record different changes",
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum SourceKind {
    Memory(EntityKind),
    Goal,
    Blob,
}

fn insert_source(
    ids: &mut HashSet<Uuid>,
    kinds: &mut HashMap<Uuid, SourceKind>,
    id: Uuid,
    kind: SourceKind,
) -> Result<(), StorageError> {
    if !ids.insert(id) || kinds.insert(id, kind).is_some() {
        return Err(refused(
            "source identity is duplicated across migration inputs",
        ));
    }
    Ok(())
}

fn validate_mapping_kind(
    source: Uuid,
    mapping: &super::plan::IdentityMapping,
    source_kinds: &HashMap<Uuid, SourceKind>,
    plan: &MigrationPlan,
) -> Result<(), StorageError> {
    let kind = source_kinds
        .get(&source)
        .ok_or_else(|| refused("mapping names an unknown source"))?;
    let targets = mapping.targets().collect::<HashSet<_>>();
    let matching = plan
        .memories
        .iter()
        .filter(|target| targets.contains(&target.id))
        .map(|target| SourceKind::Memory(target.source.kind()))
        .chain(
            plan.goals
                .iter()
                .filter(|target| targets.contains(&target.id))
                .map(|_| SourceKind::Goal),
        )
        .chain(
            plan.blobs
                .iter()
                .filter(|target| targets.contains(&target.id))
                .map(|_| SourceKind::Blob),
        );
    for target_kind in matching {
        if !same_kind(*kind, target_kind) {
            return Err(refused("migration changes an admission kind"));
        }
    }
    Ok(())
}

fn same_kind(left: SourceKind, right: SourceKind) -> bool {
    match (left, right) {
        (SourceKind::Memory(a), SourceKind::Memory(b)) => a == b,
        (SourceKind::Goal, SourceKind::Goal) | (SourceKind::Blob, SourceKind::Blob) => true,
        _ => false,
    }
}

type TargetDecl = (
    proxiima_core::SchemaId,
    proxiima_core::SchemaVersion,
    PayloadKind,
);

fn target_declarations(program: &PgSchemaEvolution) -> Vec<TargetDecl> {
    program
        .declaration
        .targets
        .iter()
        .map(|target| (target.schema_id(), target.schema_version(), target.kind))
        .collect()
}

fn declared(targets: &[TargetDecl], schema: &str, version: u32, kind: PayloadKind) -> bool {
    targets.iter().any(|(id, target_version, target_kind)| {
        id.as_str() == schema && target_version.into_inner() == version && *target_kind == kind
    })
}

fn validate_memory_target(
    target: &super::plan::MemoryTarget,
    declarations: &[TargetDecl],
    input: &MigrationInput,
    source_kinds: &HashMap<Uuid, SourceKind>,
) -> Result<(), StorageError> {
    let source = input
        .memories
        .iter()
        .find(|source| source.id() == target.source.id())
        .ok_or_else(|| refused("memory target basis is not a migration source"))?;
    if target.source.owner() != input.owner
        || source.owner() != input.owner
        || source.kind() != target.source.kind()
    {
        return Err(refused(
            "memory target owner or source payload is inconsistent",
        ));
    }
    if let Some(kind) = source_kinds.get(&target.id)
        && (target.source.id().into_inner() != target.id
            || !same_kind(*kind, SourceKind::Memory(target.source.kind())))
    {
        return Err(refused("retained memory target does not match its source"));
    }
    if target.payload.kind == PayloadKind::Goal {
        return Err(refused("Goal payload cannot be a memory target"));
    }
    if !declared(
        declarations,
        target.payload.schema_id.as_str(),
        target.payload.schema_version.into_inner(),
        target.payload.kind,
    ) {
        return Err(refused(
            "memory target schema is not a declared evolution target",
        ));
    }
    let expected = match target.source.kind() {
        EntityKind::Fact => PayloadKind::Fact,
        EntityKind::Abstraction => PayloadKind::Abstraction,
        EntityKind::Perspective => PayloadKind::Perspective,
        EntityKind::Goal => return Err(refused("Goal cannot be a memory target")),
    };
    if target.payload.kind != expected {
        return Err(refused("retained memory identity changes kind"));
    }
    Ok(())
}

fn validate_goal_target(
    target: &super::plan::GoalTarget,
    declarations: &[TargetDecl],
    input: &MigrationInput,
    source_kinds: &HashMap<Uuid, SourceKind>,
) -> Result<(), StorageError> {
    let source = input
        .goals
        .iter()
        .find(|source| source.id() == target.source.id())
        .ok_or_else(|| refused("Goal target basis is not a migration source"))?;
    if target.source.owner() != input.owner
        || source.owner() != input.owner
        || target
            .payload
            .sidecar_payload
            .as_ref()
            .map(|payload| payload.kind)
            != Some(PayloadKind::Goal)
    {
        return Err(refused(
            "Goal target owner or typed payload is inconsistent",
        ));
    }
    if let Some(kind) = source_kinds.get(&target.id)
        && (target.source.id().into_inner() != target.id || !same_kind(*kind, SourceKind::Goal))
    {
        return Err(refused("retained Goal target does not match its source"));
    }
    if !declared(
        declarations,
        target.payload.schema_id.as_str(),
        target.payload.schema_version.into_inner(),
        PayloadKind::Goal,
    ) {
        return Err(refused(
            "Goal target schema is not a declared evolution target",
        ));
    }
    Ok(())
}

fn validate_blob_target(
    target: &super::plan::BlobTarget,
    declarations: &[TargetDecl],
    input: &MigrationInput,
    source_kinds: &HashMap<Uuid, SourceKind>,
) -> Result<(), StorageError> {
    let source = input
        .blobs
        .iter()
        .find(|source| source.id() == target.source.id())
        .ok_or_else(|| refused("blob target basis is not a migration source"))?;
    if target.source.owner() != input.owner
        || source.owner() != input.owner
        || target.source.content_hash().is_empty()
        || source.content_hash().is_empty()
    {
        return Err(refused("blob target owner or immutable bytes are invalid"));
    }
    if let Some(kind) = source_kinds.get(&target.id)
        && (target.source.id() != target.id || !same_kind(*kind, SourceKind::Blob))
    {
        return Err(refused("retained blob target does not match its source"));
    }
    if !declared(
        declarations,
        &target.schema.render(),
        target.schema.schema_version().into_inner(),
        PayloadKind::CitedObject,
    ) {
        return Err(refused(
            "blob target schema is not a declared evolution target",
        ));
    }
    Ok(())
}

fn validate_fact_merges(
    input: &MigrationInput,
    references: &HashMap<Uuid, Vec<Uuid>>,
) -> Result<(), StorageError> {
    for (target, sources) in references {
        let facts = sources
            .iter()
            .filter_map(|source| {
                input
                    .memories
                    .iter()
                    .find(|candidate| candidate.id().into_inner() == *source)
            })
            .filter(|memory| memory.kind() == EntityKind::Fact)
            .collect::<Vec<_>>();
        if facts.len() > 1 {
            let first = facts[0].row().source_id();
            if facts.iter().any(|memory| memory.row().source_id() != first) {
                return Err(refused(format!(
                    "Fact merge target {target} combines different source IDs"
                )));
            }
        }
    }
    Ok(())
}

fn validate_blob_merges(
    input: &MigrationInput,
    references: &HashMap<Uuid, Vec<Uuid>>,
) -> Result<(), StorageError> {
    for sources in references.values() {
        let blobs = sources
            .iter()
            .filter_map(|source| {
                input
                    .blobs
                    .iter()
                    .find(|candidate| candidate.id() == *source)
            })
            .collect::<Vec<_>>();
        if let Some(first) = blobs.first()
            && blobs
                .iter()
                .any(|blob| blob.content_hash() != first.content_hash())
        {
            return Err(refused("blob merge changes immutable content bytes"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{SourceKind, same_kind};
    use crate::sidecars::evolution::plan::{
        GoalTarget, IdentityMapping, MigrationGoalPins, MigrationPins, MigrationPlacement,
        MigrationPlan,
    };
    use crate::sidecars::evolution::rows::{MigrationGoal, test_goal, test_memory};
    use crate::sidecars::evolution::{MigrationInput, PgMigrationSchemas, PgSchemaEvolution};
    use proxiima_core::memory::payloads::AgentNoteV1;
    use proxiima_core::spiice::{
        EmbeddingRecipe, Provenance, SchemaContract, SchemaEvolution, SchemaRef,
        SearchProjectionDecl, TransferRule,
    };
    use proxiima_core::{EntityKind, OwnerId};
    use uuid::Uuid;

    const TARGET: SchemaContract = SchemaContract {
        id: SchemaRef::new("core", "agent-note", 1),
        kind: proxiima_core::verbs::schema::PayloadKind::Fact,
        sidecar_table: None,
        search: SearchProjectionDecl::None {
            why: "test",
            tag_column: None,
        },
        embedding: EmbeddingRecipe::Never { why: "test" },
        transfer: TransferRule::StaysOnKey,
        provenance: Provenance::None,
        surfaces: &[],
        natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
    };
    const DECLARATION: SchemaEvolution =
        SchemaEvolution::new("test-evolution", &[], &[TARGET], 1, &[], "test", "test");

    fn input(
        owner: OwnerId,
        memories: Vec<crate::sidecars::evolution::MigrationMemory>,
    ) -> MigrationInput {
        MigrationInput {
            owner,
            memories,
            goals: Vec::new(),
            blobs: Vec::new(),
            mapped: std::collections::HashMap::default(),
            mapped_series: std::collections::HashMap::default(),
        }
    }

    fn program() -> PgSchemaEvolution {
        PgSchemaEvolution::new(&DECLARATION, PgMigrationSchemas::new(), |_, _| Ok(()))
    }

    fn payload() -> AgentNoteV1 {
        AgentNoteV1 {
            note_id: Uuid::nil(),
            title: "title".into(),
            body: "body".into(),
            tags: Vec::new(),
            idempotency_key: None,
        }
    }

    #[test]
    fn mapping_kind_is_closed() {
        assert!(same_kind(
            SourceKind::Memory(EntityKind::Fact),
            SourceKind::Memory(EntityKind::Fact)
        ));
        assert!(!same_kind(
            SourceKind::Memory(EntityKind::Fact),
            SourceKind::Memory(EntityKind::Abstraction)
        ));
        assert!(!same_kind(SourceKind::Goal, SourceKind::Blob));
    }

    #[test]
    fn mappings_must_cover_every_source() {
        let owner = OwnerId::new(Uuid::new_v4());
        let source = test_memory(owner, Uuid::new_v4(), EntityKind::Fact, Some("source"));
        let plan = MigrationPlan::new(owner, 1);
        let error = super::plan(&program(), &input(owner, vec![source]), &plan)
            .expect_err("an unmapped source is refused");
        assert!(error.to_string().contains("cover exactly"));
    }

    #[test]
    fn merging_cannot_reexpose_forgotten_contributors() {
        let owner = OwnerId::new(Uuid::new_v4());
        let first = test_memory(owner, Uuid::new_v4(), EntityKind::Fact, Some("source"));
        let mut second = test_memory(owner, Uuid::new_v4(), EntityKind::Fact, Some("source"));
        second.row.forgotten_at = Some(time::OffsetDateTime::UNIX_EPOCH);
        let mut plan = MigrationPlan::new(owner, 1);
        let target = plan
            .fact(
                &first,
                payload(),
                MigrationPlacement::RETAIN,
                MigrationPins::default(),
            )
            .unwrap();
        plan.map_memory(&first, target, &[]).unwrap();
        plan.map_memory(&second, target, &[]).unwrap();
        let error = super::plan(&program(), &input(owner, vec![first, second]), &plan).unwrap_err();
        assert!(error.to_string().contains("live and forgotten"), "{error}");
    }

    #[test]
    fn refused_duplicate_mapping_keeps_the_original_choice() {
        let owner = OwnerId::new(Uuid::new_v4());
        let source = test_memory(owner, Uuid::new_v4(), EntityKind::Fact, Some("source"));
        let mut plan = MigrationPlan::new(owner, 1);
        plan.map_memory(&source, source.id(), &[]).unwrap();
        assert!(
            plan.map_memory(&source, proxiima_core::MemoryId::new(Uuid::new_v4()), &[])
                .is_err()
        );
        assert_eq!(
            plan.mappings[&source.id().into_inner()].primary,
            source.id().into_inner()
        );
    }

    #[test]
    fn duplicate_actual_target_ids_are_rejected() {
        let owner = OwnerId::new(Uuid::new_v4());
        let source = test_memory(owner, Uuid::new_v4(), EntityKind::Fact, Some("source"));
        let mut plan = MigrationPlan::new(owner, 1);
        let target = plan
            .fact(
                &source,
                payload(),
                MigrationPlacement::RETAIN,
                MigrationPins::default(),
            )
            .unwrap();
        plan.fact(
            &source,
            payload(),
            MigrationPlacement::RETAIN,
            MigrationPins::default(),
        )
        .unwrap();
        plan.map_memory(&source, target, &[]).unwrap();
        let error = super::plan(&program(), &input(owner, vec![source]), &plan)
            .expect_err("duplicate target rows are refused");
        assert!(error.to_string().contains("target identity"), "{error}");
    }

    #[test]
    fn layer_and_owner_conservation_are_checked_at_plan_validation() {
        let owner = OwnerId::new(Uuid::new_v4());
        let source = test_memory(
            owner,
            Uuid::new_v4(),
            EntityKind::Abstraction,
            Some("source"),
        );
        let mut plan = MigrationPlan::new(owner, 1);
        let error = plan
            .fact(
                &source,
                payload(),
                MigrationPlacement::RETAIN,
                MigrationPins::default(),
            )
            .expect_err("a Fact API cannot rewrite an Abstraction");
        assert!(error.to_string().contains("layer"));

        let foreign = test_memory(
            OwnerId::new(Uuid::new_v4()),
            Uuid::new_v4(),
            EntityKind::Fact,
            Some("foreign"),
        );
        let mut plan = MigrationPlan::new(owner, 1);
        let target = plan
            .fact(
                &foreign,
                payload(),
                MigrationPlacement::RETAIN,
                MigrationPins::default(),
            )
            .unwrap();
        plan.map_memory(&foreign, target, &[]).unwrap();
        let error = super::plan(&program(), &input(owner, vec![foreign]), &plan)
            .expect_err("a foreign source owner is refused");
        assert!(error.to_string().contains("owner"));
    }

    #[test]
    fn fact_merge_requires_one_source_id_but_allows_same_source_id() {
        let owner = OwnerId::new(Uuid::new_v4());
        let first = test_memory(owner, Uuid::new_v4(), EntityKind::Fact, Some("same"));
        let second = test_memory(owner, Uuid::new_v4(), EntityKind::Fact, Some("same"));
        let mut plan = MigrationPlan::new(owner, 1);
        let target = plan
            .fact(
                &first,
                payload(),
                MigrationPlacement::RETAIN,
                MigrationPins::default(),
            )
            .unwrap();
        plan.map_memory(&first, target, &[]).unwrap();
        plan.map_memory(&second, target, &[]).unwrap();
        super::plan(
            &program(),
            &input(owner, vec![first.clone(), second.clone()]),
            &plan,
        )
        .expect("same source id merge is allowed");

        let different = test_memory(owner, Uuid::new_v4(), EntityKind::Fact, Some("different"));
        let mut plan = MigrationPlan::new(owner, 1);
        let target = plan
            .fact(
                &first,
                payload(),
                MigrationPlacement::RETAIN,
                MigrationPins::default(),
            )
            .unwrap();
        plan.map_memory(&first, target, &[]).unwrap();
        plan.map_memory(&different, target, &[]).unwrap();
        let error = super::plan(&program(), &input(owner, vec![first, different]), &plan)
            .expect_err("different source IDs cannot merge");
        assert!(error.to_string().contains("different source IDs"));
    }

    fn goal_target(source: &MigrationGoal, id: Uuid, series: Uuid) -> GoalTarget {
        GoalTarget {
            source: source.clone(),
            id,
            series,
            payload: proxiima_core::verbs::goal_write::GoalPayloadWrite {
                schema_id: proxiima_core::SchemaId::new("test/goal-v2".to_owned()),
                schema_version: proxiima_core::SchemaVersion::new(2),
                title: "goal".to_owned(),
                text: String::new(),
                payload: Vec::new(),
                sidecar_payload: None,
            },
            pins: MigrationGoalPins::default(),
        }
    }

    /// One placed version of the ledger: `[target series, source series, source version]`.
    type Placed = [u8; 3];

    #[derive(serde::Deserialize)]
    struct Placement {
        plan: Vec<Placed>,
        admitted: bool,
    }

    #[derive(serde::Deserialize)]
    struct Placements {
        source_lengths: Vec<u8>,
        placements: Vec<Placement>,
    }

    /// The ledger's placements whose answer `validate_goal_series` does not
    /// give. Each vector becomes its arguments: the input holds every source
    /// series whole, the targets take ids that ascend in the vector's order,
    /// and each target's one contributor is its placed source version.
    fn disagreements(placements: &Placements) -> Vec<Vec<Placed>> {
        let owner = OwnerId::new(Uuid::new_v4());
        let source_version = |series: u8, version: u8| {
            Uuid::from_u128(u128::from(series) << 8 | u128::from(version) | 1 << 16)
        };
        let goals = placements
            .source_lengths
            .iter()
            .zip(0u8..)
            .flat_map(|(length, series)| {
                (0..*length).map(move |version| {
                    test_goal(
                        owner,
                        Uuid::from_u128(u128::from(series) | 2 << 16),
                        source_version(series, version),
                    )
                })
            })
            .collect::<Vec<_>>();
        let input = MigrationInput {
            goals,
            ..input(owner, Vec::new())
        };
        placements
            .placements
            .iter()
            .filter(|placement| {
                let mut plan = MigrationPlan::new(owner, 1);
                let mut contributors = HashMap::new();
                for (&[series, from, version], k) in placement.plan.iter().zip(0u128..) {
                    let source = input
                        .goals
                        .iter()
                        .find(|goal| goal.id().into_inner() == source_version(from, version))
                        .expect("a placed version names a source version");
                    let id = Uuid::from_u128(k | 3 << 16);
                    plan.goals.push(goal_target(
                        source,
                        id,
                        Uuid::from_u128(u128::from(series) | 4 << 16),
                    ));
                    contributors.insert(id, vec![source.id().into_inner()]);
                }
                super::validate_goal_series(&input, &plan, &contributors).is_ok()
                    != placement.admitted
            })
            .map(|placement| placement.plan.clone())
            .collect()
    }

    fn ledger_placements() -> Placements {
        serde_json::from_str(include_str!(
            "../../../tests/golden/goal_series_placements.json"
        ))
        .expect("the golden placements parse")
    }

    /// `lean/scripts/GoalSeriesPlacements.lean`: every placement the ledger
    /// generates gets `Causa.admitsGoalPlacement`'s answer from the check.
    #[test]
    fn the_series_check_answers_every_ledger_placement_as_the_ledger_does() {
        let placements = ledger_placements();
        for answer in [true, false] {
            assert!(
                placements.placements.iter().any(|p| p.admitted == answer),
                "the golden file holds no placement answered {answer}"
            );
        }
        assert_eq!(disagreements(&placements), Vec::<Vec<Placed>>::new());
    }

    #[test]
    fn a_planted_wrong_answer_is_reported() {
        let mut placements = ledger_placements();
        let planted = placements
            .placements
            .iter_mut()
            .find(|p| p.plan.len() == 2 && p.admitted)
            .expect("the golden file holds a whole move");
        planted.admitted = false;
        let planted = planted.plan.clone();
        assert_eq!(disagreements(&placements), vec![planted]);
    }

    /// Two one-version Goals that state the same evidence merged into one
    /// target, the second changed by `differ`.
    fn merge(differ: fn(&mut MigrationGoal)) -> Result<(), proxiima_core::StorageError> {
        let owner = OwnerId::new(Uuid::new_v4());
        let mut first = test_goal(owner, Uuid::new_v4(), Uuid::new_v4());
        first.evidence_t = vec![Uuid::new_v4()];
        let mut second = test_goal(owner, Uuid::new_v4(), Uuid::new_v4());
        second.evidence_t.clone_from(&first.evidence_t);
        differ(&mut second);
        let mut plan = MigrationPlan::new(owner, 1);
        let target = Uuid::new_v4();
        plan.goals
            .push(goal_target(&first, target, plan.new_series()));
        let contributors = HashMap::from([(
            target,
            vec![first.id().into_inner(), second.id().into_inner()],
        )]);
        let input = MigrationInput {
            goals: vec![first, second],
            ..input(owner, Vec::new())
        };
        super::validate_retained_state(&input, &plan, &contributors)?;
        super::validate_goal_series(&input, &plan, &contributors)
    }

    #[test]
    fn a_merged_goal_keeps_one_statement_of_evidence() {
        merge(|_| {}).expect("contributors that state the same evidence merge");
        let error = merge(|second| second.evidence_t.clear())
            .expect_err("contributors that state different evidence are refused");
        assert!(error.to_string().contains("different evidence"), "{error}");
    }

    #[test]
    fn a_live_goal_and_a_forgotten_one_do_not_merge() {
        let error = merge(|second| second.forgotten_at = Some(time::OffsetDateTime::UNIX_EPOCH))
            .expect_err("one is forgotten");
        assert!(error.to_string().contains("live and forgotten"), "{error}");
    }

    #[test]
    fn two_series_merge_version_by_version_and_not_across() {
        let owner = OwnerId::new(Uuid::new_v4());
        let (a, b) = (Uuid::from_u128(1 << 16), Uuid::from_u128(2 << 16));
        let version = |series: Uuid, k: u128| Uuid::from_u128(series.as_u128() | k);
        let input = MigrationInput {
            goals: [a, b]
                .into_iter()
                .flat_map(|series| {
                    (1..=2).map(move |k| test_goal(owner, series, version(series, k)))
                })
                .collect(),
            ..input(owner, Vec::new())
        };
        let placed = |pairs: [[u128; 2]; 2]| {
            let mut plan = MigrationPlan::new(owner, 1);
            let series = plan.new_series();
            let mut contributors = HashMap::new();
            for ([from_a, from_b], k) in pairs.into_iter().zip(1u128..) {
                let id = Uuid::from_u128(k | 3 << 16);
                let source = input
                    .goals
                    .iter()
                    .find(|g| g.id().into_inner() == version(a, from_a))
                    .unwrap();
                plan.goals.push(goal_target(source, id, series));
                contributors.insert(id, vec![version(a, from_a), version(b, from_b)]);
            }
            super::validate_goal_series(&input, &plan, &contributors)
        };
        placed([[1, 1], [2, 2]]).expect("version by version is admitted");
        let error =
            placed([[1, 2], [2, 1]]).expect_err("versions merged across positions are refused");
        assert!(error.to_string().contains("whole and in order"), "{error}");
    }

    /// One pin list of the ledger: the source's, where memories 1 and 2 are
    /// after the step, the target's, and `Causa.admitsEvidencePins`'s answer.
    #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
    struct PinVector {
        source: Vec<u8>,
        successors: [Vec<u8>; 2],
        target: Vec<u8>,
        admitted: bool,
    }

    /// One mark of the ledger: `Causa.evolvedStoredRow`'s cleared mark for a
    /// source row and the pins the plan leaves it.
    #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
    struct MarkVector {
        achieved: bool,
        source: Vec<u8>,
        cleared: bool,
        target: Vec<u8>,
        mark: bool,
    }

    #[derive(serde::Deserialize)]
    struct EvidenceVectors {
        pins: Vec<PinVector>,
        marks: Vec<MarkVector>,
    }

    fn ledger_evidence() -> EvidenceVectors {
        serde_json::from_str(include_str!(
            "../../../tests/golden/goal_evidence_pins.json"
        ))
        .expect("the golden evidence vectors parse")
    }

    /// The ledger's small ids as memory ids of the store.
    fn memory(id: u8) -> Uuid {
        Uuid::from_u128(u128::from(id) | 5 << 16)
    }

    fn memories(ids: &[u8]) -> Vec<Uuid> {
        ids.iter().copied().map(memory).collect()
    }

    /// One Goal version whose row declares `source`, and a plan that leaves it
    /// `target`.
    fn evidence_target(owner: OwnerId, source: Vec<Uuid>, target: &[Uuid]) -> GoalTarget {
        let mut goal = test_goal(owner, Uuid::from_u128(6 << 16), Uuid::from_u128(7 << 16));
        goal.evidence_t = source;
        let mut target_version = goal_target(&goal, goal.id().into_inner(), goal.series());
        target_version.pins.evidence = target
            .iter()
            .copied()
            .map(proxiima_core::MemoryId::new)
            .collect();
        target_version
    }

    /// The ledger's pin lists whose answer `validate_goal_evidence` does not
    /// give. Memories 1 and 2 are sources of the step, mapped to the targets
    /// the vector names; the first is the primary.
    fn evidence_disagreements(vectors: &[PinVector]) -> Vec<PinVector> {
        let owner = OwnerId::new(Uuid::new_v4());
        vectors
            .iter()
            .filter(|vector| {
                let mut plan = MigrationPlan::new(owner, 1);
                for (handle, after) in [1, 2].into_iter().zip(&vector.successors) {
                    let mut targets = after.iter().copied().map(memory);
                    let primary = targets.next().expect("a memory goes somewhere");
                    plan.mappings.insert(
                        memory(handle),
                        IdentityMapping {
                            primary,
                            additional: targets.collect(),
                        },
                    );
                }
                plan.goals.push(evidence_target(
                    owner,
                    memories(&vector.source),
                    &memories(&vector.target),
                ));
                super::validate_goal_evidence(&input(owner, Vec::new()), &plan).is_ok()
                    != vector.admitted
            })
            .cloned()
            .collect()
    }

    /// Test 8, `lean/scripts/GoalEvidencePins.lean`: every pin list the ledger
    /// generates gets `Causa.admitsEvidencePins`'s answer from the check.
    #[test]
    fn the_evidence_check_answers_every_ledger_pin_list_as_the_ledger_does() {
        let vectors = ledger_evidence().pins;
        for answer in [true, false] {
            assert!(
                vectors.iter().any(|v| v.admitted == answer),
                "the golden file holds no pin list answered {answer}"
            );
        }
        assert_eq!(evidence_disagreements(&vectors), Vec::new());
    }

    /// Test 9: a vector whose answer is flipped is reported.
    #[test]
    fn a_planted_wrong_evidence_answer_is_reported() {
        let mut vectors = ledger_evidence().pins;
        let planted = vectors
            .iter_mut()
            .find(|v| {
                v.source == [1, 2] && v.target == [11] && v.successors == [vec![11], vec![11]]
            })
            .expect("the golden file holds a merge named once");
        assert!(planted.admitted, "the ledger admits a merge named once");
        planted.admitted = false;
        let planted = planted.clone();
        assert_eq!(evidence_disagreements(&vectors), vec![planted]);
    }

    /// The memories of test 10, as small ids (`memory`).
    const A: u8 = 1;
    const B: u8 = 2;
    const Q: u8 = 3;
    const R: u8 = 4;

    /// One case of test 10: its name, the source's pins, the transaction's
    /// earlier mappings, this step's mappings, the target's pins, and a part
    /// of the verdict.
    type Case = (
        &'static str,
        &'static [u8],
        &'static [(u8, u8)],
        &'static [(u8, u8)],
        &'static [u8],
        &'static str,
    );

    /// Test 10's cases: a memory that is no source of the step, one the
    /// transaction mapped already (an earlier step, or an Owner this step
    /// processed before), two such memories merged, one the transaction
    /// mapped to a memory this step moves again, and one an earlier step
    /// retained and split. The last pins the lookup order of
    /// `evidence_successors`: the transaction's mapping comes before this
    /// step's, so the part split off earlier counts as a successor, as a part
    /// split off by this step would.
    const TRANSACTION_MAPPING_CASES: [Case; 13] = [
        ("no source, kept", &[A], &[], &[], &[A], "admitted"),
        ("no source, dropped", &[A], &[], &[], &[], "dependent step"),
        (
            "mapped earlier, re-pointed",
            &[A],
            &[(A, Q)],
            &[],
            &[Q],
            "admitted",
        ),
        (
            "mapped earlier, dropped",
            &[A],
            &[(A, Q)],
            &[],
            &[],
            "admitted",
        ),
        (
            "mapped earlier, old id kept",
            &[A],
            &[(A, Q)],
            &[],
            &[A],
            "retires",
        ),
        (
            "retained earlier, dropped",
            &[A],
            &[(A, A)],
            &[],
            &[],
            "keeps its id",
        ),
        (
            "merged earlier, named twice",
            &[A, B],
            &[(A, Q), (B, Q)],
            &[],
            &[Q, Q],
            "twice",
        ),
        (
            "merged earlier, named once",
            &[A, B],
            &[(A, Q), (B, Q)],
            &[],
            &[Q],
            "admitted",
        ),
        (
            "moved again, re-pointed",
            &[A],
            &[(A, Q)],
            &[(Q, R)],
            &[R],
            "admitted",
        ),
        (
            "moved again, dropped",
            &[A],
            &[(A, Q)],
            &[(Q, R)],
            &[],
            "admitted",
        ),
        (
            "moved again, left on the earlier id",
            &[A],
            &[(A, Q)],
            &[(Q, R)],
            &[Q],
            "no pin of its source",
        ),
        (
            "stored twice, kept twice",
            &[A, A],
            &[],
            &[],
            &[A, A],
            "admitted",
        ),
        (
            "retained and split earlier, evolved again",
            &[A],
            &[(A, A), (A, B)],
            &[(A, A), (B, Q)],
            &[A, Q],
            "admitted",
        ),
    ];

    /// Test 10: where a memory is, from the plan and the transaction's
    /// mappings, in the cases the vectors do not reach
    /// (`TRANSACTION_MAPPING_CASES`).
    #[test]
    fn a_pin_follows_the_transactions_mappings() {
        let owner = OwnerId::new(Uuid::new_v4());
        for (case, source, earlier, moved, target, expected) in TRANSACTION_MAPPING_CASES {
            let verdict = evidence_verdict(owner, source, earlier, moved, target);
            assert!(verdict.contains(expected), "{case}: {verdict}");
        }
    }

    /// `validate_goal_evidence`'s verdict on one Goal version that declares
    /// `source` and is left `target`, given the transaction's `earlier`
    /// mappings and this step's `moved` ones: `admitted` or the refusal.
    fn evidence_verdict(
        owner: OwnerId,
        source: &[u8],
        earlier: &[(u8, u8)],
        moved: &[(u8, u8)],
        target: &[u8],
    ) -> String {
        let mut input = input(owner, Vec::new());
        for (from, to) in earlier {
            input
                .mapped
                .entry(memory(*from))
                .or_default()
                .push(memory(*to));
        }
        let mut plan = MigrationPlan::new(owner, 1);
        for (from, to) in moved {
            plan.mappings.insert(
                memory(*from),
                IdentityMapping {
                    primary: memory(*to),
                    additional: Vec::new(),
                },
            );
        }
        plan.goals
            .push(evidence_target(owner, memories(source), &memories(target)));
        match super::validate_goal_evidence(&input, &plan) {
            Ok(()) => "admitted".to_owned(),
            Err(error) => error.to_string(),
        }
    }

    /// The ledger's marks whose answer `GoalTarget::evidence_cleared` does not
    /// give.
    fn mark_disagreements(vectors: &[MarkVector]) -> Vec<MarkVector> {
        let owner = OwnerId::new(Uuid::new_v4());
        vectors
            .iter()
            .filter(|vector| {
                let mut target =
                    evidence_target(owner, memories(&vector.source), &memories(&vector.target));
                target.source.evidence_cleared = vector.cleared;
                target.source.state = if vector.achieved {
                    proxiima_core::verbs::goal_write::GoalState::Achieved
                } else {
                    proxiima_core::verbs::goal_write::GoalState::Active
                };
                target.evidence_cleared() != vector.mark
            })
            .cloned()
            .collect()
    }

    /// Test 11, `Causa.evolvedStoredRow`: the runner marks a stored row as
    /// the ledger does, and a planted wrong answer is reported.
    #[test]
    fn the_runner_marks_every_ledger_row_as_the_ledger_does() {
        let mut vectors = ledger_evidence().marks;
        assert_eq!(vectors.len(), 16, "every row the generator writes");
        assert_eq!(mark_disagreements(&vectors), Vec::new());
        let planted = vectors
            .iter_mut()
            .find(|v| !v.achieved && v.source == [1] && !v.cleared && v.target.is_empty())
            .expect("the golden file holds an emptied revision");
        assert!(planted.mark, "an emptied revision is marked");
        planted.mark = false;
        let planted = planted.clone();
        assert_eq!(mark_disagreements(&vectors), vec![planted]);
    }
}
