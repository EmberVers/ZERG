use super::Trace;
use anyhow::Result;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
use uuid::Uuid;

// Synthetic protocol notifications. Subagents do not emit thread/started.
type Turn = (&'static str, &'static str, &'static str); // thread, turn, root turn
const COMMON: Turn = ("seed", "setup", "setup");
const FIRST: Turn = ("seed", "left", "left");
const SECOND: Turn = ("fork", "right", "right");
const CHILD: Turn = ("one", "a", "left");
const TEMP_CHILD: Turn = ("two", "b", "right");
const PRIVATE: &str = "private-test-payload";

fn fresh() -> Result<(Trace, PathBuf)> {
    let dir = std::env::current_exe()?.with_file_name("zerg-trace-tests");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.jsonl", Uuid::new_v4()));
    Ok((Trace::new(&path)?, path))
}

fn state(t: &mut Trace, (thread, id, root): Turn, status: &str) -> Result<()> {
    let method = if status == "inProgress" {
        "turn/started"
    } else {
        "turn/completed"
    };
    let error = if status == "failed" {
        json!({"message": PRIVATE})
    } else {
        Value::Null
    };
    t.observe(
        method,
        &json!({"threadId":thread,
        "turn":{"id":id,"rootTurnId":root,"status":status,"error":error}}),
    )
}

fn usage((thread, id, _): Turn) -> Value {
    json!({"threadId":thread,"turnId":id,"tokenUsage":{
        "last":{"inputTokens":10,"cachedInputTokens":4,"outputTokens":3,
            "totalTokens":13,"reasoningOutputTokens":1,"extra":PRIVATE},
        "total":{"inputTokens":1000,"cachedInputTokens":40,"outputTokens":30,"totalTokens":1030},
        "modelContextWindow":258400}})
}

fn finish(t: &mut Trace, turn: Turn) -> Result<()> {
    t.observe("thread/tokenUsage/updated", &usage(turn))?;
    state(t, turn, "completed")
}

fn child(id: &str, parent: &str, ephemeral: bool) -> Value {
    json!({"id":id,"ephemeral":ephemeral,"parentThreadId":parent,"forkedFromId":null,
        "status":{"type":"idle"},"preview":PRIVATE,
        "source":{"subAgent":{"thread_spawn":{"depth":1,"parent_thread_id":parent,
            "agent_path":format!("/root/{id}")}}}})
}

fn expected() -> [(String, usize); 2] {
    [("seed".into(), 1), ("fork".into(), 1)]
}

// The setup completes before its RPC returns. The two jobs then interleave.
fn jobs(t: &mut Trace) -> Result<()> {
    state(t, COMMON, "inProgress")?;
    finish(t, COMMON)?;
    t.bind("seed", "setup", None, None, "model", "high")?;
    state(t, SECOND, "inProgress")?;
    t.bind(
        "fork",
        "right",
        Some("second"),
        Some("seed"),
        "model",
        "high",
    )?;
    t.bind("seed", "left", Some("first"), None, "model", "high")?;
    state(t, FIRST, "inProgress")?;
    t.observe("thread/tokenUsage/updated", &usage(FIRST))?;
    state(t, CHILD, "inProgress")?;
    state(t, TEMP_CHILD, "inProgress")?;
    finish(t, TEMP_CHILD)?;
    finish(t, SECOND)?;
    finish(t, FIRST)
}

fn identify(t: &mut Trace, one: &Value) -> Result<()> {
    for (id, forked) in [("seed", None), ("fork", Some("seed"))] {
        t.identify(
            id,
            &json!({"id":id,"source":"vscode","parentThreadId":null,
            "forkedFromId":forked,"ephemeral":forked.is_some(),"status":{"type":"idle"}}),
        )?;
    }
    t.identify("two", &child("two", "fork", true))?;
    t.identify("one", one)
}

#[test]
fn early_events_keep_each_last_and_require_every_writer_to_stop() -> Result<()> {
    let (mut t, path) = fresh()?;
    assert!(Trace::new(&path).is_err());
    jobs(&mut t)?;
    let mut children = t.children();
    children.sort();
    assert_eq!(children, ["one", "two"]);
    assert!(t.active());
    assert!(t.verify(&expected()).is_err());
    t.observe(
        "item/completed",
        &json!({"threadId":"one","turnId":"a",
        "item":{"type":"agentMessage","text":PRIVATE}}),
    )?;
    finish(&mut t, CHILD)?;
    assert!(!t.active());
    assert!(t.verify(&expected()).is_err());
    identify(&mut t, &child("one", "seed", false))?;
    t.verify(&expected())?;
    assert!(t.verify(&[("seed".into(), 2), ("fork".into(), 1)]).is_err());
    assert!(t.archived("two").is_err());
    assert!(t.archived("fork").is_err());
    t.archived("one")?;
    t.archived("seed")?;
    drop(t);

    let raw = fs::read_to_string(path)?;
    assert!(!raw.contains(PRIVATE));
    let rows = raw
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert!(
        rows.iter()
            .all(|r| r["at_ms"].is_u64() && r["thread"].is_string())
    );
    let count = |event: &str| rows.iter().filter(|r| r["event"] == event).count();
    assert_eq!(
        (count("started"), count("ended"), count("archived")),
        (5, 5, 2)
    );
    assert_eq!((count("bound"), count("identity")), (3, 4));
    let mut turns = Vec::new();
    for row in rows.iter().filter(|r| r["event"] == "usage") {
        assert_eq!(
            row["last"],
            json!({"inputTokens":10,"cachedInputTokens":4,
            "outputTokens":3,"totalTokens":13})
        );
        assert_eq!(row["modelContextWindow"], 258400);
        assert!(row.get("total").is_none());
        turns.push(row["turn"].as_str().unwrap());
    }
    turns.sort();
    assert_eq!(turns, ["a", "b", "left", "left", "right", "setup"]);
    Ok(())
}

#[test]
fn single_role_name_updates_never_prove_ownership_or_enter_the_trace() -> Result<()> {
    let (mut t, path) = fresh()?;
    let renamed = |id: &str| json!({"threadId":id,"threadName":PRIVATE});
    for (turn, task) in [(COMMON, None), (FIRST, Some("first"))] {
        t.observe("thread/name/updated", &renamed("seed"))?;
        t.bind("seed", turn.1, task, None, "model", "high")?;
        state(&mut t, turn, "inProgress")?;
        finish(&mut t, turn)?;
    }
    state(&mut t, CHILD, "inProgress")?;
    finish(&mut t, CHILD)?;
    t.observe("thread/name/updated", &renamed("one"))?;
    let expected = [("seed".to_owned(), 1)];
    assert!(t.verify(&expected).is_err());
    assert!(t.archived("seed").is_err());
    assert!(t.archived("one").is_err());
    t.identify(
        "seed",
        &json!({"id":"seed","ephemeral":false,"status":{"type":"idle"},"name":PRIVATE}),
    )?;
    t.identify("one", &child("one", "seed", false))?;
    t.observe("thread/name/updated", &renamed("one"))?;
    t.verify(&expected)?;
    t.archived("one")?;
    t.archived("seed")?;
    drop(t);
    assert!(!fs::read_to_string(path)?.contains(PRIVATE));
    Ok(())
}

#[test]
fn bound_fork_accepts_null_readback_but_rejects_conflicting_origin() -> Result<()> {
    let (mut t, _) = fresh()?;
    jobs(&mut t)?;
    finish(&mut t, CHILD)?;
    t.identify("one", &child("one", "seed", false))?;
    t.identify("two", &child("two", "fork", true))?;
    t.identify(
        "seed",
        &json!({"id":"seed","source":"vscode","parentThreadId":null,
            "forkedFromId":null,"ephemeral":false,"status":{"type":"idle"}}),
    )?;
    let mut view = json!({"id":"fork","source":"vscode","parentThreadId":null,
        "forkedFromId":null,"ephemeral":true,"status":{"type":"idle"}});
    t.identify("fork", &view)?;
    t.verify(&expected())?;
    view["forkedFromId"] = json!("foreign");
    assert!(t.identify("fork", &view).is_err());
    assert!(t.verify(&expected()).is_err());
    view.as_object_mut().unwrap().remove("forkedFromId");
    assert!(t.identify("fork", &view).is_err());
    Ok(())
}

#[test]
fn resumed_child_needs_a_fresh_read_and_unknown_threads_block_verification() -> Result<()> {
    let (mut t, _) = fresh()?;
    jobs(&mut t)?;
    finish(&mut t, CHILD)?;
    let view = child("one", "seed", false);
    identify(&mut t, &view)?;
    t.verify(&expected())?;
    for status in ["active", "idle"] {
        t.observe(
            "thread/status/changed",
            &json!({"threadId":"one","status":{"type":status}}),
        )?;
        assert_eq!(t.active(), status == "active");
        assert!(t.verify(&expected()).is_err());
    }
    assert!(t.archived("one").is_err());
    t.identify("one", &view)?;
    t.verify(&expected())?;
    t.observe(
        "thread/status/changed",
        &json!({"threadId":"unknown","status":{"type":"idle"}}),
    )?;
    assert!(t.verify(&expected()).is_err());
    Ok(())
}

#[test]
fn failed_start_never_offers_an_unbound_root_for_child_cleanup() -> Result<()> {
    let (mut t, _) = fresh()?;
    state(&mut t, COMMON, "inProgress")?;
    finish(&mut t, COMMON)?;
    t.bind("seed", "setup", None, None, "model", "high")?;
    state(&mut t, SECOND, "inProgress")?;
    assert!(t.children().is_empty());
    Ok(())
}

#[test]
fn idle_identity_must_match_the_exact_direct_child() -> Result<()> {
    for (pointer, bad) in [
        ("/id", json!("foreign")),
        ("/status/type", json!("active")),
        ("/parentThreadId", json!("fork")),
        (
            "/source/subAgent/thread_spawn/parent_thread_id",
            json!("fork"),
        ),
        ("/source/subAgent/thread_spawn/depth", json!(2)),
        ("/ephemeral", json!(true)),
        ("/forkedFromId", json!("seed")),
    ] {
        let (mut t, _) = fresh()?;
        jobs(&mut t)?;
        finish(&mut t, CHILD)?;
        let mut view = child("one", "seed", false);
        *view.pointer_mut(pointer).unwrap() = bad;
        assert!(
            identify(&mut t, &view)
                .and_then(|_| t.verify(&expected()))
                .is_err(),
            "{pointer}"
        );
    }
    // A self-consistent thread/read response still must match the observed root turn.
    let (mut t, _) = fresh()?;
    jobs(&mut t)?;
    finish(&mut t, CHILD)?;
    assert!(
        identify(&mut t, &child("one", "fork", true))
            .and_then(|_| t.verify(&expected()))
            .is_err()
    );
    Ok(())
}

#[test]
fn failed_turn_or_invalid_last_cannot_be_certified_by_total() -> Result<()> {
    let (mut t, _) = fresh()?;
    jobs(&mut t)?;
    state(&mut t, CHILD, "completed")?;
    identify(&mut t, &child("one", "seed", false))?;
    assert!(t.verify(&expected()).is_err());

    for (status, bad) in [
        ("failed", None),
        ("completed", Some(("/last", Value::Null))),
        ("completed", Some(("/last/outputTokens", json!(-1)))),
        ("completed", Some(("/modelContextWindow", json!(0)))),
    ] {
        let (mut t, path) = fresh()?;
        jobs(&mut t)?;
        let mut update = usage(CHILD);
        if let Some((pointer, value)) = bad {
            *update["tokenUsage"].pointer_mut(pointer).unwrap() = value;
        }
        let error = t
            .observe("thread/tokenUsage/updated", &update)
            .and_then(|_| state(&mut t, CHILD, status))
            .and_then(|_| identify(&mut t, &child("one", "seed", false)))
            .and_then(|_| t.verify(&expected()))
            .unwrap_err();
        assert!(!format!("{error:#}").contains(PRIVATE));
        drop(t);
        assert!(!fs::read_to_string(path)?.contains(PRIVATE));
    }
    Ok(())
}
