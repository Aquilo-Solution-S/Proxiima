//! Preview the readable consequences of reconsidering an exact memory version.

use std::collections::HashSet;

use proxiima::{CoreMcpErrorKind, ReadPin, ReadSet};
use proxiima_core::{
    DerivedMemory, InterpretationV1, MemoryId, MemoryKind, MemoryTarget, OwnerId, SeriesHandle,
    UserId,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::goal_evidence_kinds::{Env, handle_of};

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

fn impact(id: &str) -> String {
    format!("proxiima://memory/{id}/impact")
}

fn link(
    source: &str,
    kind: &str,
    relation: &str,
    target: &str,
    distance: u8,
    current: bool,
) -> Value {
    json!({
        "source": source, "kind": kind, "relation": relation, "target": target,
        "distance": distance, "is_current": current,
    })
}

/// A current Goal version's evidence link at distance 1: the version keeps
/// `target` in force, and `declared_by` is the version whose row declared it.
fn evidence(source: &str, target: &str, declared_by: &str) -> Value {
    let mut link = link(source, "Goal", "evidence", target, 1, true);
    link["declared_by"] = json!(declared_by);
    link
}

fn assert_complete(page: &Value, expected: &[Value]) {
    let links = page["links"].as_array().expect("links");
    assert_eq!(links.len(), expected.len(), "{page}");
    for reason in expected {
        assert!(links.contains(reason), "missing {reason} in {page}");
    }
    assert_eq!(page["has_more"], false, "{page}");
    assert_eq!(page.get("next_cursor"), Some(&Value::Null), "{page}");
}

#[tokio::test]
async fn impact_follows_exact_motivations_and_only_current_goal_evidence() {
    let env = Env::new("proxiima_impact_paths")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let fact = env.remember("12 entries before noon").await?;
        let estimate = env.derive("12 library visits", &fact).await?;
        let first = env
            .interpret("Shelve books in the morning", &estimate)
            .await?;
        let shelving = handle_of(&env.set_goal(&[], &first, "shelving").await?)?;
        let revised = handle_of(
            &env.call(
                "core_interpret",
                json!({
                    "claim": "Check the other entrances first", "confidence": 80,
                    "subjects": [estimate], "supersedes": first,
                }),
            )
            .await?,
        )?;
        let prior = handle_of(&env.set_goal(&[&fact], &revised, "audit").await?)?;
        let audit = handle_of(
            &env.call(
                "core_goal",
                json!({
                    "action": "modify", "goal": prior, "schema_id": "core/simple-text-v1",
                    "title": "Check all counters", "text": "Audit each entrance", "body": {},
                    "motivated_by": [], "idempotency_key": "audit-all",
                }),
            )
            .await?,
        )?;
        let history = env.history_of(&audit).await?;
        let uri = impact(&fact);
        let page = env.read(&uri).await?;
        assert_eq!(page["memory"], fact);
        assert_eq!(page["store"], 0);
        assert_eq!(page["depth"], 3);
        assert_eq!(page["is_current"], true);
        assert_eq!(page.get("head_after_forget"), Some(&Value::Null));
        let direct = [
            link(&estimate, "Abstraction", "origin", &fact, 1, true),
            // The modify omitted evidence: it keeps what `prior` declared.
            evidence(&audit, &fact, &prior),
        ];
        let shallow = env.read(&format!("{uri}?depth=1")).await?;
        assert_complete(&shallow, &direct);
        assert_eq!(shallow["depth_limited"], true);
        assert_eq!(page["depth_limited"], false);
        assert_eq!(
            env.read(&format!("{uri}?depth=2")).await?["depth_limited"],
            true
        );
        let mut all = Vec::from(direct);
        all.extend([
            link(&first, "Perspective", "subject", &estimate, 2, false),
            link(&revised, "Perspective", "subject", &estimate, 2, true),
            link(&shelving, "Goal", "motivated_by", &first, 3, true),
        ]);
        assert_complete(&page, &all);
        let old = env.read(&impact(&first)).await?;
        assert_eq!(old["is_current"], false);
        assert_complete(
            &old,
            &[link(&shelving, "Goal", "motivated_by", &first, 1, true)],
        );
        let new = env.read(&impact(&revised)).await?;
        assert_eq!(new["head_after_forget"], first);
        assert_complete(&new, &[]);
        assert_eq!(env.history_of(&audit).await?, history);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("impact preserves exact versions and Goal history");
}

#[tokio::test]
async fn preview_predicts_the_head_across_a_forgotten_revision_without_cascading() {
    let env = Env::new("proxiima_impact_forget")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let first = env.remember("North entrance count").await?;
        let revision = |prior: &str, body: &str| {
            env.call(
                "core_remember",
                json!({
                    "title": "Entrance count", "body": body,
                    "supersedes": prior, "idempotency_key": body,
                }),
            )
        };
        let middle = handle_of(&revision(&first, "North and west").await?)?;
        let last = handle_of(&revision(&middle, "All entrances").await?)?;
        let estimate = env.derive("Daily attendance", &last).await?;
        env.call("core_forget", json!({"memory": middle})).await?;

        let head = format!("proxiima://memory/{first}?version=head");
        let preview = env.read(&impact(&last)).await?;
        assert_eq!(preview["is_current"], true);
        assert_eq!(preview["head_after_forget"], first);
        assert_complete(
            &preview,
            &[link(&estimate, "Abstraction", "origin", &last, 1, true)],
        );
        assert_eq!(env.read(&head).await?["handle"], last);
        env.call("core_forget", json!({"memory": last})).await?;
        assert_eq!(
            env.read(&head).await?["handle"],
            preview["head_after_forget"]
        );
        let retained = env.read(&format!("proxiima://memory/{estimate}")).await?;
        assert_eq!(retained["retracted_grounds"]["forgotten"], 1);
        assert_complete(&env.read(&impact(&first)).await?, &[]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("the predicted fallback is the new head and the conclusion survives");
}

#[tokio::test]
async fn impact_omits_session_reads_and_episode_context() {
    let env = Env::new("proxiima_impact_reads")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let count = env.remember("Entrance count").await?;
        let printer = MemoryId::new(env.remember("Printer jam").await?.parse()?);
        let reading = env
            .authz()
            .clone()
            .with_read_set(ReadSet::new([ReadPin::Local {
                memory: MemoryId::new(count.parse()?),
                space: env.owner,
            }])?)?;
        let note = env
            .engine()
            .derive_memory(
                &reading,
                DerivedMemory::interpretation(
                    MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                    env.owner,
                    "Replace the roller",
                    InterpretationV1::fixture(
                        "Replace the roller",
                        80,
                        [(printer, MemoryKind::Fact)],
                    ),
                ),
            )
            .await?
            .memory_id
            .into_inner();
        let read = env
            .read(&format!("proxiima://memory/{note}?neighbor_edges=all"))
            .await?;
        assert!(
            read["neighbor_edges"]
                .as_array()
                .ok_or("edges")?
                .iter()
                .any(|edge| edge["kind"] == "read" && edge["target"] == count)
        );
        assert_complete(&env.read(&impact(&count)).await?, &[]);

        // The episode's write act is a stored reference alongside the subject.
        let episode = env
            .call(
                "core_episode_commit",
                json!({
                    "bind": ["stance:0"],
                    "stance": [{"claim": "Inspect the feed tray", "confidence": 80,
                        "subjects": [printer.into_inner()], "model_id": "test-model"}],
                }),
            )
            .await?;
        let act = episode["write_act"].as_str().ok_or("write act")?;
        assert_eq!(episode["bound"], episode["stances"]);
        assert_complete(&env.read(&impact(act)).await?, &[]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("context alone creates no dependency");
}

#[tokio::test]
async fn impact_pages_only_visible_links_and_refuses_a_private_root() {
    let env = Env::new("proxiima_impact_guest")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let fact = env.remember("Entrance readings").await?;
        let root = env.derive("Total visits", &fact).await?;
        let shared = env.interpret("Publish the total", &root).await?;
        let private = env.interpret("Review the estimate", &root).await?;
        let review = handle_of(&env.set_goal(&[&root], &private, "private-review").await?)?;
        let grant = env.set_goal(&[], &private, "share-totals").await?;
        let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
        env.call(
            "core_goal",
            json!({
                "action": "grant_access", "goal_handle": grant["goal_handle"],
                "subject": guest.into_inner(), "read_ceiling": "Perspective",
                "write_ceiling": "None", "manage": false,
            }),
        )
        .await?;
        for memory in [&root, &shared] {
            env.call(
                "core_goal",
                json!({
                    "action": "publish", "goal_handle": grant["goal_handle"],
                    "memory_id": memory, "permitted_use": "Read",
                }),
            )
            .await?;
        }
        let uri = impact(&root);
        let visible = link(&shared, "Perspective", "subject", &root, 1, true);
        assert_complete(
            &env.read(&format!("{uri}?depth=1")).await?,
            &[
                visible.clone(),
                link(&private, "Perspective", "subject", &root, 1, true),
                evidence(&review, &root, &review),
            ],
        );
        let page = env.read_as(guest, &format!("{uri}?limit=1")).await?;
        assert_complete(&page, &[visible]);
        assert_eq!(page["depth_limited"], false);
        let hidden = env
            .read_as(guest, &impact(&private))
            .await
            .expect_err("private root");
        assert_eq!(hidden.kind(), CoreMcpErrorKind::NotFound);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("hidden paths consume no page slots or cursors");
}

#[tokio::test]
async fn impact_pages_all_201_derivations_and_binds_the_cursor_to_root_and_depth() {
    let env = Env::new("proxiima_impact_pages")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let fact = env.remember("Daily count").await?;
        let other = env.remember("Other count").await?;
        let mut remaining = HashSet::new();
        for n in 0..201 {
            remaining.insert(env.derive(&format!("Estimate {n}"), &fact).await?);
        }
        let uri = impact(&fact);
        let first = env.read(&format!("{uri}?depth=8&limit=1")).await?;
        assert_eq!(first["has_more"], true);
        let cursor = first["next_cursor"].as_str().ok_or("next_cursor")?;
        for invalid in [
            format!("{}?depth=8&cursor={cursor}", impact(&other)),
            format!("{uri}?depth=7&cursor={cursor}"),
            format!("{uri}?depth=0"),
            format!("{uri}?depth=9"),
            format!("{uri}?limit=0"),
        ] {
            let error = env.read(&invalid).await.expect_err("invalid impact query");
            assert_eq!(
                error.kind(),
                CoreMcpErrorKind::InvalidInput,
                "{invalid}: {error}"
            );
        }
        let last = env
            .read(&format!("{uri}?depth=8&limit=200&cursor={cursor}"))
            .await?;
        assert_eq!(last["has_more"], false);
        assert_eq!(last["depth_limited"], false);
        assert_eq!(last.get("next_cursor"), Some(&Value::Null));
        for (page, size) in [(&first, 1), (&last, 200)] {
            assert_eq!(page["depth"], 8);
            let links = page["links"].as_array().ok_or("links")?;
            assert_eq!(links.len(), size);
            for item in links {
                let source = item["source"].as_str().ok_or("source")?;
                assert!(remaining.remove(source), "unexpected or repeated {source}");
                assert_eq!(*item, link(source, "Abstraction", "origin", &fact, 1, true));
            }
        }
        assert!(remaining.is_empty(), "missing {remaining:?}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("complete impact pagination with changing sizes");
}
