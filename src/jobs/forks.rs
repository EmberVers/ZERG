//! A single concurrent wave. Shared instructions are separate from all private assignments.
use super::{Plan, foremen, parse_plan, validate};
use crate::{Context, bridge::TICKET_PREFIX, resources, team};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::{collections::HashSet, path::PathBuf};
use uuid::Uuid;

pub(crate) fn validate_forks(ctx: &Context, plan: &Plan) -> Result<Option<PathBuf>> {
    let n = plan.tasks.len();
    ensure!(
        (1..=4).contains(&n) && plan.max_parallel == n,
        "forks require one wave of 1..4 tasks"
    );
    ensure!(!plan.persistent, "fork persistence is managed by ZERG");
    let root = validate(ctx, plan)?;
    let first = &plan.tasks[0];
    for task in &plan.tasks {
        ensure!(
            task.depends_on.is_empty(),
            "forks require independent tasks"
        );
        ensure!(
            task.effort == first.effort && task.writable == first.writable,
            "all forks must have the same effort and write mode"
        );
        ensure!(
            !task.prompt.to_ascii_lowercase().contains(TICKET_PREFIX),
            "do not pass claim tickets to forks"
        );
    }
    if first.writable {
        // File ownership already rejects both equal paths and nested paths.
        foremen::check_ownership(plan)?;
    } else {
        let mut keys = HashSet::new();
        ensure!(
            plan.tasks
                .iter()
                .flat_map(|task| &task.resources)
                .all(|name| keys.insert(resources::key(name))),
            "forks require disjoint resources"
        );
    }
    Ok(root)
}

pub(super) fn create(
    ctx: &Context,
    mut args: Value,
    mode: Option<&str>,
    dry_run: bool,
) -> Result<Value> {
    ensure!(mode == Some("swarm"), "forks require mode swarm");
    let fields = args.as_object_mut().context("expected a plan object")?;
    ensure!(
        !fields.contains_key("persistent"),
        "omit persistent for forks"
    );
    let intent = super::parse_team_fields(fields)?;
    ensure!(
        !intent.to_ascii_lowercase().contains(TICKET_PREFIX),
        "provide shared intent without tickets"
    );
    let rework_from = fields
        .remove("rework_from")
        .map(|v| {
            v.as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .context("rework_from must be a UUID string")
        })
        .transpose()?
        .map(|id| id.to_string());
    let tasks = fields
        .get_mut("tasks")
        .and_then(Value::as_array_mut)
        .context("missing tasks")?;
    let n = tasks.len();
    ensure!((1..=4).contains(&n), "forks require 1..4 tasks");
    let mut counts = Vec::with_capacity(n);
    for task in tasks {
        let task = task.as_object_mut().context("expected task object")?;
        let count = match task.remove("subagents") {
            Some(v) => v
                .as_u64()
                .filter(|&i| i <= 3)
                .context("subagents must be an integer from 0 to 3")?,
            None => 0,
        };
        counts.push(count as usize);
        if let Some(run_id) = &rework_from {
            let id = task
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .context("fork rework requires the original task id")?;
            let correction = task
                .get("prompt")
                .and_then(Value::as_str)
                .filter(|s| {
                    !s.trim().is_empty()
                        && s.len() <= crate::plan::MAX_PROMPT_BYTES
                        && !s.to_ascii_lowercase().contains(TICKET_PREFIX)
                })
                .context("fork rework requires a correction without tickets, up to 24000 bytes")?;
            let prompt = team::rework_prompt(ctx, run_id, id, correction)?;
            task.insert("prompt".into(), Value::String(prompt));
        }
    }
    fields.entry("timeout_secs").or_insert(json!(900));
    fields.entry("max_parallel").or_insert(json!(n));
    let mut plan = parse_plan(args)?;
    ensure!(
        (n..=4).contains(&plan.max_parallel),
        "forks require max_parallel in {n}..=4 for {n} tasks"
    );
    plan.max_parallel = n;
    team::forks::create(ctx, &plan, &intent, &counts, dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context {
        Context {
            root: PathBuf::new(),
            project: "test".into(),
            session: "owner".into(),
            host_access: false,
            data: PathBuf::new(),
        }
    }

    #[test]
    fn single_fork_stays_in_one_wave() {
        let ctx = context();
        let mut plan = json!({"intent":"shared",
            "tasks":[{"id":"x","prompt":"private-one","subagents":3}]});
        let view = create(&ctx, plan.clone(), Some("swarm"), true).unwrap();
        assert_eq!(view["route"], "forks");
        assert_eq!(view["max_parallel"], 1);
        assert_eq!(view["tasks"].as_array().unwrap().len(), 1);
        assert!(!view.to_string().contains("private-one"));
        plan["max_parallel"] = json!(2);
        let view = create(&ctx, plan, Some("swarm"), true).unwrap();
        assert_eq!(view["max_parallel"], 1);
    }

    #[test]
    fn three_forks_use_one_wave_with_spare_capacity() -> Result<()> {
        let ctx = context();
        let mut plan = json!({"topology":"forks","mode":"swarm","delivery":"research",
        "dry_run":true,"intent":"shared","tasks":[
            {"id":"a","prompt":"first","resources":["src"]},
            {"id":"b","prompt":"second","resources":["src/a"]},
            {"id":"c","prompt":"third"}
        ]});
        assert_eq!(crate::jobs::run(&ctx, plan.clone())?["max_parallel"], 3);
        for cap in [3, 4] {
            plan["max_parallel"] = json!(cap);
            let view = crate::jobs::run(&ctx, plan.clone())?;
            assert_eq!(view["route"], "forks");
            assert_eq!(view["max_parallel"], 3);
            assert_eq!(view["tasks"].as_array().unwrap().len(), 3);
        }
        for cap in [
            json!(2),
            json!(5),
            json!(3.5),
            json!("4"),
            json!(true),
            Value::Null,
        ] {
            plan["max_parallel"] = cap;
            assert!(crate::jobs::run(&ctx, plan.clone()).is_err());
        }
        Ok(())
    }

    #[test]
    fn direct_by_default_with_exact_optional_child_counts() {
        let ctx = context();
        let plan = json!({"intent":"shared","tasks":[
            {"id":"a","prompt":"first"},
            {"id":"b","prompt":"second","subagents":0},
            {"id":"c","prompt":"third","subagents":1},
            {"id":"d","prompt":"fourth","subagents":3}
        ]});
        let view = create(&ctx, plan.clone(), Some("swarm"), true).unwrap();
        for (i, n) in [0, 0, 1, 3].into_iter().enumerate() {
            assert_eq!(view["tasks"][i]["subagents"], n);
        }
        for invalid in [
            json!(-1),
            json!(4),
            json!(1.5),
            json!("1"),
            json!(false),
            Value::Null,
        ] {
            let mut bad = plan.clone();
            bad["tasks"][0]["subagents"] = invalid;
            let err = create(&ctx, bad, Some("swarm"), true).unwrap_err();
            assert!(err.to_string().contains("subagents"));
        }
    }

    #[test]
    fn rework_rejects_invalid_source_and_correction_before_lookup() {
        let ctx = context();
        let mut plan = json!({"intent":"shared","tasks":[{"id":"x","prompt":"fix"}]});
        for value in [Value::Null, json!(1), json!(""), json!("bad-id"), json!([])] {
            plan["rework_from"] = value;
            let err = create(&ctx, plan.clone(), Some("swarm"), true).unwrap_err();
            assert!(err.to_string().contains("rework_from"));
        }
        plan["rework_from"] = json!(Uuid::new_v4().to_string());
        for value in [
            Value::Null,
            json!(" "),
            json!("ZERG-CLAIM-secret"),
            json!("x".repeat(crate::plan::MAX_PROMPT_BYTES + 1)),
        ] {
            plan["tasks"][0]["prompt"] = value;
            let err = create(&ctx, plan.clone(), Some("swarm"), true).unwrap_err();
            assert!(err.to_string().contains("correction"));
        }
    }

    #[test]
    fn no_implicit_downgrade_or_partial_waves() {
        let ctx = context();
        let plan = json!({"topology":"forks","mode":"swarm","dry_run":true,"intent":"shared",
            "tasks":[{"id":"x","prompt":"private-one","subagents":2,"resources":["a"]},
                     {"id":"y","prompt":"private-two"}]});
        let view = crate::jobs::run(&ctx, plan.clone()).unwrap();
        assert_eq!(view["route"], "forks");
        assert!(!view.to_string().contains("private") && view.get("run_id").is_none());
        for (path, value) in [
            ("/mode", json!("auto")),
            ("/max_parallel", json!(1)),
            ("/persistent", json!(false)),
            ("/launch", json!(true)),
            ("/wait_ms", json!(0)),
            ("/intent", json!("ZERG-CLAIM-secret")),
            ("/tasks/0/id", json!("x-ZeRg-CLAIM-x")),
            ("/tasks/0/resources", json!(["Zerg-Claim-secret"])),
            ("/request_id", Value::Null),
            ("/tasks/1/effort", json!("low")),
            ("/tasks/1/depends_on", json!(["x"])),
            ("/tasks/1/resources", json!(["./A"])),
            ("/tasks/1/rounds", json!(0)),
            ("/tasks/1/prompt", json!("zerg-claim-x")),
        ] {
            let mut invalid = plan.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            invalid.pointer_mut(parent).unwrap()[key] = value;
            assert!(crate::jobs::run(&ctx, invalid).is_err(), "{path}");
        }
    }
}
