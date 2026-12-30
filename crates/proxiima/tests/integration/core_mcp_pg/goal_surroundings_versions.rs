//! `proxiima://goal/{id}/surroundings` after a revision: the memories that
//! name any version of the asked Goal, each with the version it named.

use super::goal_evidence_kinds::{Env, handle_of};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Edge = (String, String, String);

fn edge(source: &str, target: &str, field: &str) -> Edge {
    (source.to_owned(), target.to_owned(), field.to_owned())
}

/// The edges in the order the page lists them.
fn edges(page: &serde_json::Value) -> Vec<Edge> {
    page["edges"]
        .as_array()
        .expect("edges")
        .iter()
        .map(|pin| {
            let text = |key: &str| pin[key].as_str().expect("an edge field").to_owned();
            (text("source"), text("target"), text("field"))
        })
        .collect()
}

/// The `guided_by` edges alone, sorted.
fn guidance(page: &serde_json::Value) -> Vec<Edge> {
    let mut guidance = edges(page);
    guidance.retain(|(_, _, field)| field == "guided_by");
    guidance.sort_unstable();
    guidance
}

fn sorted<const N: usize>(mut edges: [Edge; N]) -> Vec<Edge> {
    edges.sort_unstable();
    edges.into()
}

fn node<'a>(page: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    page["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|node| node["id"] == id)
        .unwrap_or_else(|| panic!("no node {id}: {page}"))
}

fn assert_absent(page: &serde_json::Value, ids: &[&str]) {
    let text = page.to_string();
    for id in ids {
        assert!(!text.contains(id), "{id} is listed: {page}");
    }
}

async fn around(env: &Env, goal: &str, query: &str) -> TestResult<serde_json::Value> {
    Ok(env
        .read(&format!("proxiima://goal/{goal}/surroundings{query}"))
        .await?)
}

/// A Goal with evidence and a motivation of its own, so that no two Goals of
/// a test are linked unless the test links them.
async fn goal(env: &Env, key: &str) -> TestResult<String> {
    let evidence = env.remember(&format!("{key} evidence")).await?;
    let motive = env.interpret(&format!("{key} motive"), &evidence).await?;
    handle_of(&env.set_goal(&[&evidence], &motive, key).await?)
}

async fn revise(env: &Env, goal: &str, key: &str) -> TestResult<String> {
    handle_of(&env.modify_goal(goal, None, key).await?)
}

/// A Perspective on a subject of its own.
async fn guided(env: &Env, claim: &str, goals: &[&str]) -> TestResult<String> {
    let subject = env.remember(&format!("{claim} subject")).await?;
    handle_of(
        &env.call(
            "core_interpret",
            serde_json::json!({
                "claim": claim, "confidence": 80, "subjects": [subject], "guided_by": goals,
            }),
        )
        .await?,
    )
}

#[tokio::test]
async fn a_perspective_guided_by_an_earlier_version_is_listed_after_a_revision() {
    let env = Env::new("proxiima_surroundings_earlier_version")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let first = goal(&env, "revised").await?;
        let perspective = guided(&env, "guided by the first", &[&first]).await?;
        let replacing = env.remember("replacing evidence").await?;
        let revised = env
            .modify_goal(&first, Some(&[&replacing]), "revised-again")
            .await?;
        let second = handle_of(&revised)?;
        let series = revised["goal_handle"].as_str().ok_or("goal_handle")?;
        for selector in [&second, &first, series] {
            let page = around(&env, selector, "").await?;
            assert_eq!(page["goal"], second, "{page}");
            assert_eq!(
                guidance(&page),
                [edge(&perspective, &first, "guided_by")],
                "{page}"
            );
            assert_eq!(node(&page, &perspective)["distance"], 1, "{page}");
            // The first version is the asked Goal itself, and what it declared
            // before the revision is not what the Goal declares now.
            assert_eq!(node(&page, &first)["distance"], 0, "{page}");
            assert_eq!(node(&page, &first)["kind"], "Goal", "{page}");
            assert!(
                edges(&page).iter().all(|(source, _, _)| source != &first),
                "{page}"
            );
            assert!(
                edges(&page).contains(&edge(&second, &replacing, "evidence_t")),
                "{page}"
            );
        }
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("guidance on an earlier version");
}

#[tokio::test]
async fn a_perspective_guided_by_both_versions_has_one_edge_for_each() {
    let env = Env::new("proxiima_surroundings_both_versions")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let first = goal(&env, "twice").await?;
        let earlier = guided(&env, "guided by the first", &[&first]).await?;
        let second = revise(&env, &first, "twice-again").await?;
        let both = guided(&env, "guided by both", &[&first, &second]).await?;
        let expected = sorted([
            edge(&earlier, &first, "guided_by"),
            edge(&both, &first, "guided_by"),
            edge(&both, &second, "guided_by"),
        ]);
        for depth in [1, 3] {
            let whole = around(&env, &second, &format!("?depth={depth}")).await?;
            assert_eq!(whole["has_more"], false, "{whole}");
            assert_eq!(guidance(&whole), expected, "{whole}");
            assert!(
                edges(&whole).iter().all(|(source, _, _)| source != &first),
                "{whole}"
            );

            let mut paged = Vec::new();
            let mut query = format!("?depth={depth}&limit=1");
            for _ in 0..=edges(&whole).len() {
                let page = around(&env, &second, &query).await?;
                paged.extend(edges(&page));
                let Some(cursor) = page["next_cursor"].as_str() else {
                    break;
                };
                query = format!("?depth={depth}&limit=1&cursor={cursor}");
            }
            assert_eq!(paged, edges(&whole), "every edge once, in the same order");
        }
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("guidance on both versions");
}

#[tokio::test]
async fn a_revised_away_or_forgotten_perspective_is_not_listed() {
    let env = Env::new("proxiima_surroundings_heads_only")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let first = goal(&env, "heads").await?;
        let left = guided(&env, "named the Goal once", &[&first]).await?;
        let subject = env.remember("another subject").await?;
        let left_head = handle_of(
            &env.call(
                "core_interpret",
                serde_json::json!({
                    "claim": "names the Goal no more", "confidence": 80,
                    "subjects": [subject], "supersedes": left,
                }),
            )
            .await?,
        )?;
        let forgotten = guided(&env, "forgotten", &[&first]).await?;
        env.call("core_forget", serde_json::json!({"memory": forgotten}))
            .await?;
        let second = revise(&env, &first, "heads-again").await?;
        let live = guided(&env, "live", &[&second]).await?;

        let page = around(&env, &second, "").await?;
        assert_eq!(
            guidance(&page),
            [edge(&live, &second, "guided_by")],
            "{page}"
        );
        assert_eq!(page["unreadable"], 0, "{page}");
        assert_absent(&page, &[&left, &left_head, &forgotten]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("only live heads");
}

#[tokio::test]
async fn a_perspective_guided_by_another_goal_is_not_listed() {
    let env = Env::new("proxiima_surroundings_other_goal")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let first = goal(&env, "asked").await?;
        let second = revise(&env, &first, "asked-again").await?;
        let own = guided(&env, "guided by the asked Goal", &[&second]).await?;
        let other_first = goal(&env, "other").await?;
        let on_first = guided(&env, "guided by the other", &[&other_first]).await?;
        let other_second = revise(&env, &other_first, "other-again").await?;
        let on_second = guided(&env, "guided by the other's head", &[&other_second]).await?;

        let page = around(&env, &second, "").await?;
        assert_eq!(
            guidance(&page),
            [edge(&own, &second, "guided_by")],
            "{page}"
        );
        assert_absent(&page, &[&on_first, &on_second, &other_first, &other_second]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("only the asked Goal's guidance");
}

fn assert_depth_notice(page: &serde_json::Value, depth: u8) {
    let notice = page["omitted"].as_str().expect("depth notice");
    assert!(!notice.contains("omitted"), "unverified omission: {notice}");
    assert!(
        notice.contains(&format!("limited to depth {depth}")),
        "{notice}"
    );
    assert!(notice.contains(&format!("depth={}", depth + 1)), "{notice}");
}

#[tokio::test]
async fn an_isolated_goal_reports_the_walk_limit_without_claiming_more_pins() {
    let env = Env::new("proxiima_surroundings_isolated")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let created = env
            .call(
                "core_goal",
                serde_json::json!({
                    "action": "set", "schema_id": "core/simple-text-v1",
                    "title": "Isolated", "text": "No links"
                }),
            )
            .await?;
        let goal = handle_of(&created)?;
        let direct = around(&env, &goal, "").await?;
        assert_eq!(direct["nodes"].as_array().ok_or("nodes")?.len(), 1);
        assert!(edges(&direct).is_empty());
        assert_eq!(direct["has_more"], false);
        assert_depth_notice(&direct, 1);
        assert_depth_notice(&around(&env, &goal, "?depth=7").await?, 7);
        assert!(
            around(&env, &goal, "?depth=8")
                .await?
                .get("omitted")
                .is_none()
        );
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("walk coverage on an isolated Goal");
}

/// Only the asked Goal is read by its series. Another Goal on the way is the
/// exact version a memory named, so its revision changes no other answer.
#[tokio::test]
async fn a_revised_neighbour_goal_stays_the_version_that_was_named() {
    let env = Env::new("proxiima_surroundings_neighbour")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let asked = goal(&env, "never revised").await?;
        let first = goal(&env, "neighbour").await?;
        let link = guided(&env, "asked and neighbour", &[&asked, &first]).await?;
        let on_first = guided(&env, "on the neighbour's first", &[&first]).await?;
        let direct = around(&env, &asked, "").await?;
        assert_eq!(direct, around(&env, &asked, "?depth=1").await?);
        assert_eq!(direct, around(&env, &asked, "?version=head").await?);
        assert_eq!(guidance(&direct), [edge(&link, &asked, "guided_by")]);
        assert_absent(&direct, &[&first, &on_first]);
        assert_depth_notice(&direct, 1);
        for node in direct["nodes"].as_array().ok_or("nodes")? {
            let id = node["id"].as_str().ok_or("node id")?;
            let resource = if node["kind"] == "Goal" {
                "goal"
            } else {
                "memory"
            };
            assert_eq!(node["uri"], format!("proxiima://{resource}/{id}"));
            let detail = env.read(node["uri"].as_str().ok_or("node URI")?).await?;
            assert_eq!(detail[resource], id);
            assert_eq!(detail["kind"], node["kind"]);
        }
        let two = around(&env, &asked, "?depth=2").await?;
        assert_eq!(node(&two, &first)["distance"], 2);
        assert_absent(&two, &[&on_first]);
        let before = around(&env, &asked, "?depth=3").await?;
        assert_eq!(
            guidance(&before),
            sorted([
                edge(&link, &asked, "guided_by"),
                edge(&link, &first, "guided_by"),
                edge(&on_first, &first, "guided_by"),
            ]),
            "{before}"
        );

        let second = revise(&env, &first, "neighbour-again").await?;
        let on_second = guided(&env, "on the neighbour's second", &[&second]).await?;
        assert_eq!(around(&env, &asked, "?depth=3").await?, before);

        let late = goal(&env, "set later").await?;
        let late_link = guided(&env, "later and neighbour", &[&late, &second]).await?;
        let page = around(&env, &late, "?depth=3").await?;
        assert_eq!(
            guidance(&page),
            sorted([
                edge(&late_link, &late, "guided_by"),
                edge(&late_link, &second, "guided_by"),
                edge(&on_second, &second, "guided_by"),
            ]),
            "{page}"
        );
        assert_absent(&page, &[&on_first]);
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a neighbour stays exact");
}
