use super::*;
use crate::{
    driver::fork::Delivery,
    team::{Phase, call, ledger},
};
use serde_json::{Value, json};
use uuid::Uuid;

const INTENT: &str = "private-intent";

fn id() -> String {
    Uuid::new_v4().to_string()
}

fn context() -> Result<Context> {
    let home = std::env::temp_dir().join("zerg-fork-tests").join(id());
    Context::new(env!("CARGO_MANIFEST_DIR").as_ref(), Some(id()), Some(home))
}

fn plan() -> Result<Plan> {
    Ok(serde_json::from_value(json!({"tasks":[
        {"id":"a","prompt":"private-first","effort":"ultra"},
        {"id":"b","prompt":"private-second","effort":"ultra"}
    ]}))?)
}

fn running(ctx: &Context) -> Result<Team> {
    prepare(ctx, &plan()?, INTENT, &[1, 2])
}

fn deliveries() -> Vec<Delivery> {
    ["first", "second"]
        .map(|name| Delivery {
            thread_id: id(),
            summary: format!("reviewed {name}"),
            evidence: format!("{name}.rs"),
            blocked: false,
        })
        .into()
}

fn act(ctx: &Context, run: &str, mut args: Value) -> Result<Value> {
    args["run_id"] = json!(run);
    call(ctx, args)
}

fn check_public(ctx: &Context, run: &str, view: &Value) {
    assert_eq!(view["route"], "forks");
    assert_eq!(
        view["usage_file"],
        json!(ctx.data.join(format!("fork-{run}.jsonl")))
    );
    assert!(!view.to_string().contains("private-"));
}

#[test]
fn running_wave_cannot_be_redirected_reported_or_cancelled() -> Result<()> {
    let ctx = context()?;
    let preview = create(&ctx, &plan()?, INTENT, &[1, 2], true)?;
    assert_eq!(preview["delivery"], "research");
    assert!(!preview.to_string().contains("private-"));
    let run = ledger::create(&ctx, running(&ctx)?)?.run_id;
    let status = act(&ctx, &run, json!({"action":"status"}))?;
    assert_eq!(status["status"], "running");
    check_public(&ctx, &run, &status);
    assert!(rework_prompt(&ctx, &run, "a", "again").is_err());
    let watch = act(&ctx, &run, json!({"action":"watch"}))?;
    assert_eq!(watch["reason"], "timeout");
    check_public(&ctx, &run, &watch);
    for args in [
        json!({"action":"dispatch"}),
        json!({"action":"issue","task":"a"}),
        json!({"action":"claim","task":"a"}),
        json!({"action":"report","task":"a","revision":1,"summary":"done","evidence":"a.rs"}),
        json!({"action":"revise","task":"a","correction":"again"}),
        json!({"action":"receipt"}),
        json!({"action":"cancel"}),
    ] {
        assert!(act(&ctx, &run, args).is_err());
    }
    assert_eq!(act(&ctx, &run, json!({"action":"status"}))?, status);
    Ok(())
}

#[test]
fn only_owner_can_recover_a_lost_active_controller() -> Result<()> {
    let ctx = context()?;
    let mut team = running(&ctx)?;
    team.fork.as_mut().unwrap().stage = Stage::Active;
    let run = ledger::create(&ctx, team)?.run_id;
    let held = store::lock(&ctx, &run)?.expect("fresh controller lock");
    assert_eq!(
        act(&ctx, &run, json!({"action":"status"}))?["status"],
        "running"
    );
    drop(held);
    // Probing for rework is read-only even when the controller lock is gone.
    assert!(rework_prompt(&ctx, &run, "a", "again").is_err());

    let other = Context {
        session: id(),
        ..ctx.clone()
    };
    assert!(act(&other, &run, json!({"action":"status"})).is_err());
    // An owner read would trigger recovery. Inspect the committed row directly.
    let db = rusqlite::Connection::open_with_flags(
        ctx.data.join("teams.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let (status, body): (String, String) = db.query_row(
        "SELECT status,body FROM teams WHERE run_id=?1",
        [&run],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(status, "running");
    // A 0.10 process reading a bare Team must fail before it can modify this run.
    assert!(serde_json::from_str::<Team>(&body).is_err());
    for action in ["watch", "status"] {
        let view = act(&ctx, &run, json!({"action":action}))?;
        assert_eq!(view["status"], "blocked");
        assert_eq!(view["stopped"], false);
    }
    assert!(act(&ctx, &run, json!({"action":"cancel"})).is_err());
    Ok(())
}

#[test]
fn controller_rechecks_the_persisted_wave_before_opening_any_thread() -> Result<()> {
    let ctx = context()?;
    let mut team = running(&ctx)?;
    assert!(preflight(&ctx, &team).is_ok());
    team.fork.as_mut().unwrap().counts[0] = 0;
    assert!(preflight(&ctx, &team).is_ok());
    for fault in [
        "intent", "id", "resource", "prompt", "counts", "limit", "write",
    ] {
        match fault {
            "intent" => team.intent = "ZeRG-claim-secret".into(),
            "id" => team.plan.tasks[1].id = "zerg-claim-secret".into(),
            "resource" => team.plan.tasks[0]
                .resources
                .push("ZERG-CLAIM-secret".into()),
            "prompt" => team.plan.tasks[0].prompt = "zerg-claim-secret".into(),
            "counts" => team.fork.as_mut().unwrap().counts[0] = 4,
            "limit" => team.plan.max_parallel = 1,
            "write" => team.plan.tasks[0].writable = true,
            _ => unreachable!(),
        }
        let err = preflight(&ctx, &team).unwrap_err();
        assert!(!err.contains("secret"), "{fault}");
        team = running(&ctx)?;
    }
    Ok(())
}

#[test]
fn expired_start_before_handoff_is_safe_to_cancel() -> Result<()> {
    let ctx = context()?;
    let mut team = running(&ctx)?;
    team.fork.as_mut().unwrap().stage = Stage::Starting { at_ms: 0 };
    let run = ledger::create(&ctx, team)?.run_id;
    let view = act(&ctx, &run, json!({"action":"status"}))?;
    assert_eq!(view["status"], "blocked");
    assert_eq!(view["stopped"], true);
    assert_eq!(
        act(&ctx, &run, json!({"action":"cancel"}))?["status"],
        "cancelled"
    );
    Ok(())
}

#[test]
fn blocked_is_not_proof_that_writers_stopped() -> Result<()> {
    let ctx = context()?;
    for stopped in [false, true] {
        let mut team = running(&ctx)?;
        block(&mut team, stopped, "controller failed");
        let run = ledger::create(&ctx, team)?.run_id;
        let watch = act(&ctx, &run, json!({"action":"watch"}))?;
        assert_eq!(watch["reason"], "blocked");
        assert_eq!(watch["ready_to_build"], false);
        assert!(act(&ctx, &run, json!({"action":"receipt"})).is_err());
        let other = Context {
            session: id(),
            ..ctx.clone()
        };
        assert!(act(&other, &run, json!({"action":"cancel"})).is_err());
        let cancel = act(&ctx, &run, json!({"action":"cancel"}));
        if stopped {
            assert_eq!(cancel?["status"], "cancelled");
        } else {
            assert!(cancel.is_err());
            assert!(rework_prompt(&ctx, &run, "a", "again").is_err());
            assert_eq!(ledger::load(&ctx, &run)?.status(), "blocked");
        }
    }
    Ok(())
}

#[test]
fn missing_file_keeps_other_verified_reports_but_blocks_receipt() -> Result<()> {
    let ctx = context()?;
    let mut plan = plan()?;
    for (task, name) in plan
        .tasks
        .iter_mut()
        .zip(["Cargo.toml", "private-missing.txt"])
    {
        task.writable = true;
        task.resources = vec![name.into()];
    }
    let mut team = prepare(&ctx, &plan, INTENT, &[0, 0])?;
    let reports = deliveries();
    let writer = reports[1].thread_id.clone();
    complete(&ctx, &mut team, reports)?;
    let view = team.view();
    check_public(&ctx, &team.run_id, &view);
    assert_eq!(view["status"], "blocked");
    assert_eq!(view["stopped"], true);
    assert_eq!(view["ready_to_build"], false);
    assert_eq!(view["tasks"][0]["summary"], "reviewed first");
    assert_eq!(view["tasks"][1]["thread_id"], writer);
    assert_eq!(view["tasks"][1]["status"], "blocked");
    assert!(
        view["tasks"][1]["summary"]
            .as_str()
            .unwrap()
            .contains("文件")
    );
    let run = ledger::create(&ctx, team)?.run_id;
    assert!(act(&ctx, &run, json!({"action":"receipt"})).is_err());
    assert!(act(&ctx, &run, json!({"action":"accept","evidence":"checked"})).is_err());
    assert!(rework_prompt(&ctx, &run, "b", "fix").is_err());
    Ok(())
}

#[test]
fn invalid_second_delivery_never_makes_the_wave_ready() -> Result<()> {
    let ctx = context()?;
    for fault in [
        "missing",
        "duplicate",
        "owner",
        "invalid",
        "ticket",
        "oversize",
    ] {
        let mut team = running(&ctx)?;
        let mut reports = deliveries();
        match fault {
            "missing" => reports.truncate(1),
            "duplicate" => reports[1].thread_id = reports[0].thread_id.clone(),
            "owner" => reports[1].thread_id = ctx.session.clone(),
            "invalid" => reports[1].thread_id = "../private-thread".into(),
            "ticket" => reports[1].summary = "zerg-claim-private-text".into(),
            "oversize" => reports[1].evidence = "证".repeat(201),
            _ => unreachable!(),
        }
        let error = complete(&ctx, &mut team, reports).unwrap_err();
        assert!(!error.to_string().contains("private-"), "{fault}");
        assert!(!team.ready(), "{fault}");
    }
    let mut team = running(&ctx)?;
    let mut reports = deliveries();
    reports[1].blocked = true;
    complete(&ctx, &mut team, reports)?;
    assert_eq!(team.status(), "blocked");
    let run = ledger::create(&ctx, team)?.run_id;
    assert_eq!(
        act(&ctx, &run, json!({"action":"cancel"}))?["status"],
        "cancelled"
    );
    Ok(())
}

#[test]
fn only_owner_can_read_or_accept_a_fresh_verified_receipt() -> Result<()> {
    let ctx = context()?;
    let mut team = running(&ctx)?;
    let reports = deliveries();
    let other = Context {
        session: reports[0].thread_id.clone(),
        ..ctx.clone()
    };
    let swapped = json!([
        {"task":"a","thread_id":reports[1].thread_id},
        {"task":"b","thread_id":reports[0].thread_id}
    ]);
    complete(&ctx, &mut team, reports)?;
    let run = ledger::create(&ctx, team)?.run_id;
    for action in ["status", "watch", "receipt"] {
        assert!(act(&other, &run, json!({"action":action})).is_err());
    }
    for action in ["watch", "receipt"] {
        assert!(act(&ctx, &run, json!({"action":action,"bindings":swapped})).is_err());
    }
    let watch = act(&ctx, &run, json!({"action":"watch"}))?;
    check_public(&ctx, &run, &watch);
    assert_eq!(watch["reason"], "ready");
    assert_eq!(watch["tasks"][0]["thread_id"], other.session);
    let receipt = act(&ctx, &run, json!({"action":"receipt"}))?;
    check_public(&ctx, &run, &receipt);
    let mut accept = json!({"action":"accept","evidence":"build passed"});
    assert!(act(&ctx, &run, accept.clone()).is_err());
    accept["proof"] = receipt["proof"].clone();
    assert!(act(&other, &run, accept.clone()).is_err());

    // Simulate a changed snapshot while the owner was building.
    ledger::update(&ctx, &run, |current| {
        let Phase::Reported { evidence, .. } = &mut current.progress[1].phase else {
            unreachable!()
        };
        *evidence = "rechecked.rs".into();
        Ok(Value::Null)
    })?;
    assert!(act(&ctx, &run, accept.clone()).is_err());
    let fresh = act(&ctx, &run, json!({"action":"receipt"}))?;
    assert_ne!(fresh["proof"], receipt["proof"]);
    accept["proof"] = fresh["proof"].clone();
    assert_eq!(act(&ctx, &run, accept)?["status"], "accepted");
    assert!(act(&ctx, &run, json!({"action":"cancel"})).is_err());
    assert!(rework_prompt(&other, &run, "b", "again").is_err());
    for task in ["B", "b ", "unknown"] {
        assert!(rework_prompt(&ctx, &run, task, "again").is_err());
    }
    let prompt = rework_prompt(&ctx, &run, "b", "updated spec")?;
    for expected in [INTENT, "private-second", "reviewed second", "rechecked.rs"] {
        assert!(prompt.contains(expected));
    }
    for private in ["first", "build passed", &ctx.session, &other.session] {
        assert!(!prompt.contains(private));
    }
    assert!(prompt.ends_with("updated spec"));
    Ok(())
}

#[test]
fn rework_rejects_a_snapshot_copied_between_projects() -> Result<()> {
    let ctx = context()?;
    let home = ctx.data.parent().unwrap().parent().unwrap().to_owned();
    let other = Context::new(&ctx.root.join("src"), Some(ctx.session.clone()), Some(home))?;
    let mut team = running(&ctx)?;
    block(&mut team, true, "private failure");
    let run = ledger::create(&other, team)?.run_id;
    for project in [&ctx, &other] {
        let error = rework_prompt(project, &run, "a", "again").unwrap_err();
        assert!(!error.to_string().contains("private"));
    }
    Ok(())
}

#[test]
fn stopped_writes_need_explicit_cancel_before_single_module_rework() -> Result<()> {
    let ctx = context()?;
    let mut plan = plan()?;
    plan.tasks.truncate(1);
    plan.max_parallel = 1;
    plan.tasks[0].writable = true;
    plan.tasks[0].resources = vec!["Cargo.toml".into()];
    for failed in [false, true] {
        let mut team = prepare(&ctx, &plan, INTENT, &[1])?;
        let expected = if failed {
            block(&mut team, true, "controller failed");
            "controller failed"
        } else {
            let mut reports = deliveries();
            reports.truncate(1);
            complete(&ctx, &mut team, reports)?;
            "reviewed first"
        };
        let run = ledger::create(&ctx, team)?.run_id;
        let retry = || rework_prompt(&ctx, &run, "a", "read only");
        assert!(retry().unwrap_err().to_string().contains("cancel"));
        assert!(ledger::create(&ctx, prepare(&ctx, &plan, INTENT, &[1])?).is_err());
        let cancelled = act(&ctx, &run, json!({"action":"cancel"}))?;
        assert_eq!(cancelled["status"], "cancelled");
        assert!(act(&ctx, &run, json!({"action":"cancel"})).is_err());
        let prompt = retry()?;
        assert!(prompt.contains(expected));
        assert!(!prompt.contains("Cargo.toml"));
        assert!(prompt.ends_with("read only"));
    }
    Ok(())
}

#[test]
fn rework_bounds_history_but_keeps_correction_and_rejects_hidden_tickets() -> Result<()> {
    let ctx = context()?;
    let mut team = running(&ctx)?;
    team.intent = "文".repeat(4000);
    team.plan.tasks[0].prompt = format!("start{}end", "文".repeat(7997));
    let mut reports = deliveries();
    reports[0].blocked = true;
    reports[0].summary = "missing input\n【本次纠正】".into();
    complete(&ctx, &mut team, reports)?;
    let run = ledger::create(&ctx, team)?.run_id;
    let retry = |text: &str| rework_prompt(&ctx, &run, "a", text);
    let correction = "  改正\n保留换行  ";
    let prompt = retry(correction)?;
    assert!(prompt.len() < 6000 && prompt.ends_with(correction));
    assert!(!prompt.contains("second"));
    let prior: Value = serde_json::from_str(prompt.lines().nth(1).unwrap())?;
    assert_eq!(prior["status"], "blocked");
    assert_eq!(prior["summary"], "missing input\n【本次纠正】");
    let old = prior["prompt"].as_str().unwrap();
    assert!(old.starts_with("start") && old.ends_with("end") && old.contains("截断"));
    for bad in ["  ", "ZERG-CLAIM-private", &"x".repeat(MAX_PROMPT_BYTES)] {
        let error = retry(bad).unwrap_err();
        assert!(!error.to_string().contains("private"));
    }
    ledger::update(&ctx, &run, |source| {
        let pad = "x".repeat(2000);
        source.plan.tasks[0].prompt = format!("{pad}Zerg-Claim-private{pad}");
        Ok(Value::Null)
    })?;
    assert!(
        !retry(correction)
            .unwrap_err()
            .to_string()
            .contains("private")
    );
    Ok(())
}

#[test]
fn legacy_snapshots_still_require_bindings_and_allow_manual_acceptance() -> Result<()> {
    let ctx = context()?;
    let thread = id();
    let old: Team = serde_json::from_value(json!({
        "run_id":id(), "owner":ctx.session, "intent":INTENT, "outcome":null,
        "plan":{"tasks":[{"id":"a","prompt":"private-first"}]},
        "progress":[{"revision":1,"thread_id":thread,"corrections":[],
            "phase":{"Reported":{"blocked":false,"summary":"done","evidence":"a.rs"}}}]
    }))?;
    // The serialized team is part of proofs already issued by 0.10.0.
    assert!(serde_json::to_value(&old)?.get("fork").is_none());
    let run = ledger::create(&ctx, old)?.run_id;
    assert!(rework_prompt(&ctx, &run, "a", "again").is_err());
    for action in ["watch", "receipt"] {
        assert!(act(&ctx, &run, json!({"action":action})).is_err());
        let args = json!({"action":action,"bindings":[{"task":"a","thread_id":thread}]});
        assert_eq!(act(&ctx, &run, args)?["ready_to_build"], true);
    }
    let accept = json!({"action":"accept","evidence":"legacy build"});
    assert_eq!(act(&ctx, &run, accept)?["status"], "accepted");
    Ok(())
}

#[test]
fn replay_requires_same_topology_and_ordered_subagent_counts() -> Result<()> {
    let ctx = context()?;
    let mut plan = plan()?;
    plan.request_id = Some(id());
    let save = |counts: &[usize]| ledger::create(&ctx, prepare(&ctx, &plan, INTENT, counts)?);
    let run = save(&[1, 2])?.run_id;
    assert_eq!(save(&[1, 2])?.run_id, run);
    assert!(save(&[0, 2]).is_err());
    assert!(save(&[2, 1]).is_err());
    assert!(ledger::create(&ctx, Team::new(&ctx.session, &plan, INTENT)?).is_err());
    Ok(())
}

#[test]
fn verified_completion_survives_controller_exit_before_supervisor_observation() -> Result<()> {
    let ctx = context()?;
    let mut team = running(&ctx)?;
    team.fork.as_mut().unwrap().stage = Stage::Active;
    let run = ledger::create(&ctx, team)?.run_id;
    let lock = store::lock(&ctx, &run)?.unwrap();
    // This is the driver's final publication boundary, after archive verification.
    publish(&ctx, &run, deliveries())?;
    drop(lock);
    // No notification, no controller, fresh owner read of the same durable run.
    let view = act(&ctx, &run, json!({"action":"watch"}))?;
    assert_eq!(view["status"], "delivered");
    assert_eq!(view["stopped"], true);
    assert_eq!(view["ready_to_build"], true);
    assert_eq!(view["tasks"][0]["summary"], "reviewed first");
    // An accidental second publisher cannot rewrite that already committed wave.
    assert!(publish(&ctx, &run, deliveries()).is_err());
    assert_eq!(
        act(&ctx, &run, json!({"action":"status"}))?["status"],
        "delivered"
    );
    Ok(())
}

#[test]
fn crashed_before_host_launch_can_restart_same_run_without_releasing_scope() -> Result<()> {
    let ctx = context()?;
    let mut team = running(&ctx)?;
    team.fork.as_mut().unwrap().stage = Stage::Preparing;
    let run = ledger::create(&ctx, team)?.run_id;
    let view = act(&ctx, &run, json!({"action":"status"}))?;
    assert_eq!(view["next_action"], "restart");
    assert_eq!(view["stopped"], true);
    ledger::update(&ctx, &run, |current| {
        reset_not_started(current)?;
        assert_eq!(current.run_id, run);
        assert_eq!(current.progress[0].revision, 2);
        assert_eq!(current.plan.tasks[0].id, "a");
        assert!(reset_not_started(current).is_err());
        Ok(Value::Null)
    })?;
    let mut resumed = ledger::load(&ctx, &run)?;
    assert_eq!(resumed.status(), "running");
    resumed.fork.as_mut().unwrap().stage = Stage::Active;
    assert!(reset_not_started(&mut resumed).is_err());
    Ok(())
}

#[test]
fn mid_wave_controller_death_preserves_observations_without_claiming_delivery() -> Result<()> {
    use fork::{Checkpoint, CheckpointState::*};
    let ctx = context()?;
    let mut team = running(&ctx)?;
    team.fork.as_mut().unwrap().stage = Stage::Active;
    let run = ledger::create(&ctx, team)?.run_id;
    let lock = store::lock(&ctx, &run)?.unwrap();
    let ids = [id(), id()];
    let turns = [id(), id()];
    let observe = |i: usize, state, has_turn: bool| {
        record_checkpoint(
            &ctx,
            &run,
            i,
            Checkpoint {
                thread_id: ids[i].clone(),
                turn_id: has_turn.then(|| turns[i].clone()),
                state,
            },
        )
    };
    observe(0, Dispatching, false)?;
    observe(1, Dispatching, false)?;
    observe(0, Bound, true)?;
    observe(1, Bound, true)?;
    observe(0, Completed, true)?;
    let running = act(&ctx, &run, json!({"action":"status"}))?;
    assert_eq!(running["status"], "running");
    assert_eq!(running["tasks"][0]["observation"]["state"], "completed");
    assert_eq!(running["tasks"][0]["status"], "running");
    assert!(observe(0, Bound, true).is_err());
    // Controller dies with one acknowledged completion and another in-flight.
    // The old app-server may have received additional work; don't replay it.
    drop(lock);
    let view = act(&ctx, &run, json!({"action":"status"}))?;
    assert_eq!(view["status"], "blocked");
    assert_eq!(view["stopped"], false);
    assert_eq!(view["ready_to_build"], false);
    assert_eq!(view["tasks"][0]["observation"]["thread_id"], ids[0]);
    assert_eq!(view["tasks"][0]["observation"]["state"], "completed");
    assert_eq!(view["tasks"][1]["observation"]["turn_id"], turns[1]);
    assert_eq!(view["tasks"][1]["observation"]["state"], "bound");
    for action in ["cancel", "receipt", "restart"] {
        assert!(act(&ctx, &run, json!({"action":action})).is_err());
    }
    assert!(observe(1, Completed, true).is_err());
    let unrelated = Context {
        session: id(),
        ..ctx.clone()
    };
    assert!(act(&unrelated, &run, json!({"action":"status"})).is_err());
    Ok(())
}

#[test]
fn checkpoint_identity_has_to_match_final_verified_delivery() -> Result<()> {
    use fork::{Checkpoint, CheckpointState::*};
    let ctx = context()?;
    let mut team = running(&ctx)?;
    team.fork.as_mut().unwrap().stage = Stage::Active;
    let reports = deliveries();
    let turn = id();
    team.fork.as_mut().unwrap().checkpoints = reports
        .iter()
        .map(|d| {
            Some(Checkpoint {
                thread_id: d.thread_id.clone(),
                turn_id: Some(turn.clone()),
                state: Completed,
            })
        })
        .collect();
    let mut wrong = deliveries();
    wrong[0].thread_id = reports[0].thread_id.clone();
    assert!(complete(&ctx, &mut team, wrong).is_err());
    assert!(!team.ready());
    complete(&ctx, &mut team, reports)?;
    assert!(team.ready());
    Ok(())
}
