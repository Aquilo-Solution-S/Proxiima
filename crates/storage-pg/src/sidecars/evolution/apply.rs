use std::collections::HashMap;

use proxiima_core::{OwnerId, StorageError};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{MigrationInput, MigrationPlan, PgSchemaEvolution, refused};
use crate::error::map_err;
use crate::sidecars::PgSidecarRegistryFrozen;

use super::{finish, write};

pub(super) struct PreviousMappings {
    pub admissions: HashMap<Uuid, Vec<Uuid>>,
    pub series: HashMap<Uuid, Vec<Uuid>>,
}

pub(super) async fn previous_mappings(
    tx: &mut Transaction<'_, Postgres>,
    owner: OwnerId,
    referenced: &[Uuid],
) -> Result<PreviousMappings, StorageError> {
    // `Proxiima.SchemaEvolution.conversionInputs`. Resolve prior chains to their terminal targets.
    let rows: Vec<(Uuid, Option<Uuid>, Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT source_id, source_handle, target_id, target_handle
           FROM proxiima_core.schema_evolution_terminal_mappings($1, $2::uuid[])",
    )
    .bind(owner.into_inner())
    .bind(referenced)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    let mut admissions = HashMap::<Uuid, Vec<Uuid>>::new();
    let mut series = HashMap::<Uuid, Vec<Uuid>>::new();
    for (source, source_series, target, target_series) in rows {
        admissions.entry(source).or_default().push(target);
        if let (Some(source), Some(target)) = (source_series, target_series) {
            series.entry(source).or_default().push(target);
        }
    }
    for targets in admissions.values_mut().chain(series.values_mut()) {
        targets.sort_unstable();
        targets.dedup();
    }
    Ok(PreviousMappings { admissions, series })
}

struct Record {
    kind: &'static str,
    schema: String,
    series: Option<Uuid>,
}
fn source(input: &MigrationInput, id: Uuid) -> Result<Record, StorageError> {
    if let Some(row) = input
        .memories
        .iter()
        .find(|source| source.id().into_inner() == id)
    {
        return Ok(Record {
            kind: "memory",
            schema: row.row.schema_id.clone(),
            series: Some(row.series()),
        });
    }
    if let Some(row) = input
        .goals
        .iter()
        .find(|source| source.id().into_inner() == id)
    {
        return Ok(Record {
            kind: "goal",
            schema: row.schema_id.clone(),
            series: Some(row.series()),
        });
    }
    if let Some(row) = input.blobs.iter().find(|source| source.id() == id) {
        return Ok(Record {
            kind: "blob",
            schema: row.schema_id.clone(),
            series: None,
        });
    }
    Err(refused("migration mapping has no source record"))
}
fn target(plan: &MigrationPlan, id: Uuid) -> Result<Record, StorageError> {
    if let Some(row) = plan.memories.iter().find(|target| target.id == id) {
        return Ok(Record {
            kind: "memory",
            schema: row.payload.schema_id.as_str().to_owned(),
            series: Some(row.series),
        });
    }
    if let Some(row) = plan.goals.iter().find(|target| target.id == id) {
        return Ok(Record {
            kind: "goal",
            schema: row.payload.schema_id.as_str().to_owned(),
            series: Some(row.series),
        });
    }
    if let Some(row) = plan.blobs.iter().find(|target| target.id == id) {
        return Ok(Record {
            kind: "blob",
            schema: row.schema.render(),
            series: None,
        });
    }
    Err(refused("migration mapping has no target record"))
}

pub(super) async fn plan(
    registry: &PgSidecarRegistryFrozen,
    program: &PgSchemaEvolution,
    tx: &mut Transaction<'_, Postgres>,
    input: &MigrationInput,
    plan: &MigrationPlan,
) -> Result<(), StorageError> {
    // Refuses a target it cannot store before the first write.
    let memories = write::memory_writes(registry, program, plan)?;
    for (id, mapping) in &plan.mappings {
        let old = source(input, *id)?;
        for target_id in mapping.targets() {
            let new = target(plan, target_id)?;
            sqlx::query("INSERT INTO proxiima_core.schema_evolution_authority
                (record_kind,source_id,target_id,source_schema,target_schema,source_handle,target_handle,record_owner,primary_target)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)")
                .bind(old.kind).bind(id).bind(target_id).bind(&old.schema).bind(new.schema)
                .bind(old.series).bind(new.series).bind(input.owner.into_inner()).bind(target_id==mapping.primary)
                .execute(&mut **tx).await.map_err(map_err)?;
        }
    }
    write::targets(registry, program, tx, input, plan, &memories).await?;
    memory_replay(tx, input, plan).await?;
    goal_replay(tx, input, plan).await?;
    publications(tx, input, plan).await?;
    super::derived::rebuild(tx, input, plan, program).await?;
    let source_content: Vec<_> = input
        .memories
        .iter()
        .filter_map(|source| source.row.content_id)
        .collect();
    finish::remove_unused_content(tx, &source_content).await?;
    Ok(())
}

// `Proxiima.SchemaEvolution.identityRoutes`.
async fn memory_replay(
    tx: &mut Transaction<'_, Postgres>,
    input: &MigrationInput,
    plan: &MigrationPlan,
) -> Result<(), StorageError> {
    for source in &input.memories {
        let mapping = &plan.mappings[&source.id().into_inner()];
        sqlx::query("UPDATE proxiima_core.ingest_keys SET t=$1 WHERE t=$2 AND owner_id=$3")
            .bind(mapping.primary)
            .bind(source.id().into_inner())
            .bind(input.owner.into_inner())
            .execute(&mut **tx)
            .await
            .map_err(map_err)?;
    }
    for target in &plan.memories {
        if let (Some(source), Some(key)) = (&target.source.row.source_id, &target.ingest_key) {
            claim_key(tx, input.owner, source, key, target.id).await?;
        }
    }
    for remap in &plan.fingerprints {
        let source = remap.source();
        let mut held = false;
        for (old, new) in remap.rows() {
            let id: Option<Uuid> = sqlx::query_scalar(
                "SELECT t FROM proxiima_core.ingest_keys
                  WHERE owner_id=$1 AND source_id=$2 AND ingest_key=$3",
            )
            .bind(input.owner.into_inner())
            .bind(&source)
            .bind(&old)
            .fetch_optional(&mut **tx)
            .await
            .map_err(map_err)?;
            let Some(id) = id else { continue };
            if !plan.memories.iter().any(|target| target.id == id) {
                return Err(refused(
                    "request fingerprint names a record outside this migration",
                ));
            }
            claim_key(tx, input.owner, &source, &new, id).await?;
            held = true;
        }
        if !held {
            return Err(refused("declared old request fingerprint is absent"));
        }
    }
    Ok(())
}

async fn claim_key(
    tx: &mut Transaction<'_, Postgres>,
    owner: OwnerId,
    source: &str,
    key: &str,
    target: Uuid,
) -> Result<(), StorageError> {
    sqlx::query("INSERT INTO proxiima_core.ingest_keys(owner_id,source_id,ingest_key,t) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
        .bind(owner.into_inner()).bind(source).bind(key).bind(target).execute(&mut **tx).await.map_err(map_err)?;
    let stored:Uuid=sqlx::query_scalar("SELECT t FROM proxiima_core.ingest_keys WHERE owner_id=$1 AND source_id=$2 AND ingest_key=$3")
        .bind(owner.into_inner()).bind(source).bind(key).fetch_one(&mut **tx).await.map_err(map_err)?;
    if stored != target {
        return Err(refused(
            "migration replay key collides with another admission",
        ));
    }
    Ok(())
}

async fn goal_replay(
    tx: &mut Transaction<'_, Postgres>,
    input: &MigrationInput,
    plan: &MigrationPlan,
) -> Result<(), StorageError> {
    let map = |id: Uuid| -> Result<Uuid, StorageError> {
        if let Some(mapping) = plan.mappings.get(&id) {
            return Ok(mapping.primary);
        }
        input.mapped_one(id)
    };
    let successors = super::validate::GoalSeriesSuccessors::new(input, plan);
    let sources: Vec<Uuid> = input
        .goals
        .iter()
        .map(|source| source.id().into_inner())
        .collect();
    // A declaration moves with its result, and an edit's also with its
    // predecessor, whose migrated version an exact retry names. A step moves
    // a Goal's series whole (`Causa.admitsGoalPlacement`), so the predecessor
    // moves without its result only in a store whose series an evolution
    // parted before that check. The predecessor's columns, not the body's,
    // say where the edit hangs, so a declaration an earlier release wrote
    // moves with the rest.
    let declarations: Vec<(Uuid, bool, String, Option<Uuid>, serde_json::Value)> = sqlx::query_as(
        "SELECT goal_t, edit_request, request_id, prior_goal_t, declaration
           FROM proxiima_core.goal_replay_declaration
          WHERE owner_id = $1 AND (goal_t = ANY($2) OR prior_goal_t = ANY($2))",
    )
    .bind(input.owner.into_inner())
    .bind(&sources)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)?;
    for (goal_t, edit_request, request, prior, declaration) in declarations {
        // The result's primary target when the result itself moves.
        let result = plan
            .mappings
            .get(&goal_t)
            .map(|mapping| {
                plan.goals
                    .iter()
                    .find(|target| target.id == mapping.primary)
                    .ok_or_else(|| refused("missing Goal replay target"))
            })
            .transpose()?;
        // An edit's predecessor and its series, as the migrated version has them.
        let prior = prior.map(map).transpose()?;
        let series: Option<Uuid> = match prior {
            Some(prior) => Some(
                sqlx::query_scalar(
                    "SELECT handle FROM proxiima_core.goal WHERE owner_id = $1 AND t = $2",
                )
                .bind(input.owner.into_inner())
                .bind(prior)
                .fetch_one(&mut **tx)
                .await
                .map_err(map_err)?,
            ),
            None => None,
        };
        let rewritten = crate::verbs::goal_write::rewrite_goal_replay(
            declaration,
            result.map(|target| &target.payload),
            &map,
            &map,
            &|series| successors.successor(series),
        )?;
        sqlx::query("UPDATE proxiima_core.goal_replay_declaration SET goal_t=$1,declaration=$2,prior_goal_t=$3,prior_handle=$4 WHERE owner_id=$5 AND goal_t=$6 AND edit_request=$7 AND request_id=$8")
            .bind(result.map_or(goal_t, |target| target.id)).bind(rewritten).bind(prior).bind(series).bind(input.owner.into_inner()).bind(goal_t).bind(edit_request).bind(request).execute(&mut **tx).await.map_err(map_err)?;
    }
    Ok(())
}

/// `Proxiima.SchemaEvolution.identityRoutes`. Link captures without rewriting or publishing them.
/// This relation grants no read or write authority and is not an ordinary-read alias.
async fn publications(
    tx: &mut Transaction<'_, Postgres>,
    input: &MigrationInput,
    plan: &MigrationPlan,
) -> Result<(), StorageError> {
    for source in &input.memories {
        let mapping = &plan.mappings[&source.id().into_inner()];
        for target in mapping.targets() {
            sqlx::query("INSERT INTO proxiima_core.schema_evolution_publication(publication_t,memory_t)
                SELECT t,$1 FROM proxiima_core.publication_origin WHERE t=$2
                UNION SELECT publication_t,$1 FROM proxiima_core.schema_evolution_publication WHERE memory_t=$2
                ON CONFLICT DO NOTHING")
                .bind(target).bind(source.id().into_inner()).execute(&mut **tx).await.map_err(map_err)?;
        }
    }
    Ok(())
}

pub(super) async fn record_completion(
    tx: &mut Transaction<'_, Postgres>,
    program: &PgSchemaEvolution,
) -> Result<(), StorageError> {
    let targets: Vec<_> = program
        .declaration
        .targets
        .iter()
        .map(|schema| schema.id.render())
        .collect();
    let kinds: Vec<_> = program
        .declaration
        .targets
        .iter()
        .map(|s| super::kind_name(s.kind))
        .collect();
    for source in program.declaration.sources {
        sqlx::query("INSERT INTO proxiima_core.schema_evolution(source_schema_id,evolution_id,spiice_id,target_schema_ids,source_kind,target_kinds) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(source.id.render()).bind(program.declaration.id).bind(source.id.spiice).bind(&targets)
            .bind(super::kind_name(source.kind)).bind(&kinds)
            .execute(&mut **tx).await.map_err(map_err)?;
    }
    Ok(())
}

pub(super) async fn finish(
    registry: &PgSidecarRegistryFrozen,
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(), StorageError> {
    finish::finish(registry, tx).await
}
