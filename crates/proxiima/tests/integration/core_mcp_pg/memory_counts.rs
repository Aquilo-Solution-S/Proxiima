//! A count of memories answers for every readable space or for one alone.

use super::Role;
use super::decisions::{Shop, TestResult};
use proxiima_core::access::AccessCeiling;
use serde_json::{Value, json};

fn counts(facts: u64, perspectives: u64, goals: u64) -> Value {
    json!({"Fact": facts, "Abstraction": 0, "Perspective": perspectives, "Goal": goals})
}

#[tokio::test]
async fn memories_are_counted_in_every_space_or_in_one() -> TestResult {
    let shop = Shop::new("proxiima_counts_by_space").await?;
    let result: TestResult = async {
        let group = shop.group.into_inner().to_string();
        for (title, space) in [
            ("The kiln is hot", "current"),
            ("The kiln is cold", "current"),
            ("The van is parked", group.as_str()),
        ] {
            shop.call(
                "core_remember",
                json!({"title": title, "body": title, "space": space}),
            )
            .await?;
        }
        shop.call(
            "core_goal",
            json!({"action": "set", "schema_id": "core/simple-text-v1", "title": "Mend the kiln",
                   "text": "Before winter.", "space": group}),
        )
        .await?;

        let counted = async |query: &str| -> TestResult<Value> {
            let uri = format!("proxiima://memories/counts{query}");
            let answer = shop.env.read_as_member(shop.person, &shop.me, &uri).await?;
            Ok(answer["counts"].clone())
        };
        assert_eq!(counted("").await?, counts(3, 0, 1));
        assert_eq!(counted("?space=current").await?, counts(2, 0, 0));
        assert_eq!(counted(&format!("?space={group}")).await?, counts(1, 0, 1));

        let refused = counted(&format!("?space={}", uuid::Uuid::now_v7()))
            .await
            .expect_err("no space of the person");
        assert!(
            refused.to_string().contains("unknown memory space"),
            "{refused}"
        );
        Ok(())
    }
    .await;
    shop.env.shutdown().await;
    result
}

/// What a Goal shows of a space counts there, for a member whose role reads
/// Facts alone, and what one of another space shows does not.
#[tokio::test]
async fn a_shared_goal_counts_in_its_own_space() -> TestResult {
    let facts_alone = Role::new(AccessCeiling::Fact, AccessCeiling::None)?;
    let shop = Shop::with_roles("proxiima_counts_shared", Role::admin(), facts_alone).await?;
    let result: TestResult = async {
        let group = shop.group.into_inner().to_string();
        let fact = json!({"title": "The kiln is hot", "body": "It is hot.", "space": group});
        let fact = shop.call("core_remember", fact).await?;
        let stance = json!({"claim": "The kiln needs care", "confidence": 80,
                            "subjects": [fact["handle"]], "space": group});
        let stance = shop.call("core_interpret", stance).await?;
        let set = async |title: &str, space: &str, motivated_by: Value| -> TestResult<Value> {
            let goal = json!({"action": "set", "schema_id": "core/simple-text-v1", "title": title,
                              "text": title, "space": space, "motivated_by": motivated_by});
            Ok(shop.call("core_goal", goal).await?["goal_handle"].clone())
        };
        let shared = set("Mend the kiln", &group, json!([stance["handle"]])).await?;
        set("Sweep the yard", &group, json!([])).await?;
        let elsewhere = set("Buy a van", "current", json!([])).await?;
        for goal in [&shared, &elsewhere] {
            let access = json!({"action": "grant_access", "goal_handle": goal,
                                "subject": shop.colleague.into_inner().to_string(),
                                "read_ceiling": "Perspective", "write_ceiling": "None",
                                "works_goals": false, "manage": false});
            shop.call("core_goal", access).await?;
        }
        let publish = json!({"action": "publish", "goal_handle": shared,
                             "memory_id": stance["handle"], "permitted_use": "Read"});
        shop.call("core_goal", publish).await?;

        for (query, expected) in [
            (String::new(), counts(1, 1, 2)),
            (format!("?space={group}"), counts(1, 1, 1)),
            ("?space=current".to_owned(), counts(0, 0, 0)),
        ] {
            let uri = format!("proxiima://memories/counts{query}");
            let answer = shop
                .env
                .read_as_member(shop.colleague, &shop.theirs, &uri)
                .await?;
            assert_eq!(answer["counts"], expected, "{uri}");
        }
        Ok(())
    }
    .await;
    shop.env.shutdown().await;
    result
}
