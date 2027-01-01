use super::*;

fn plan(tasks: Value) -> Result<Team> {
    let plan = serde_json::from_value(json!({"tasks":tasks, "max_parallel":1}))?;
    Team::new("owner", &plan, "original intent")
}

fn act(team: &mut Team, session: &str, args: Value) -> Result<Value> {
    // A malformed fixture must not satisfy an expected transition failure.
    team.apply(session, serde_json::from_value(args).expect("valid action"))
}

fn issue(team: &mut Team, task: &str) -> Result<Value> {
    let issued = act(team, "owner", json!({"action":"issue", "task":task}))?;
    Ok(issued["ticket"].clone())
}

fn claim(team: &mut Team, task: &str, ticket: Value) -> Result<Value> {
    let args = json!({"action":"claim", "task":task, "ticket":ticket});
    act(team, &format!("thread-{task}"), args)
}

fn start(team: &mut Team, task: &str) -> Result<()> {
    let ticket = issue(team, task)?;
    claim(team, task, ticket)?;
    Ok(())
}

fn report(team: &mut Team, task: &str, revision: u64, blocked: bool) -> Result<Value> {
    act(
        team,
        &format!("thread-{task}"),
        json!({
            "action":"report", "task":task, "revision":revision, "blocked":blocked,
            "summary":"reviewed", "evidence":"src/lib.rs"
        }),
    )
}

fn revise_a(team: &mut Team) -> Result<Value> {
    act(
        team,
        "owner",
        json!({"action":"revise", "task":"a", "correction":"check again"}),
    )
}

fn assert_actions(view: &Value, next: &str, tasks: &[&str]) {
    assert_eq!(view["next_action"], next);
    let actions: Vec<_> = view["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["next_action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, tasks);
}

#[test]
fn revision_reaches_reverse_order_descendants_only_after_they_stop() -> Result<()> {
    let mut team = plan(json!([
        {"id":"c","prompt":"third","depends_on":["b"]},
        {"id":"b","prompt":"second","depends_on":["a"]},
        {"id":"a","prompt":"first"}
    ]))?;
    assert!(issue(&mut team, "b").is_err());
    for task in ["a", "b"] {
        start(&mut team, task)?;
        report(&mut team, task, 1, false)?;
    }
    start(&mut team, "c")?;
    let running = team.view();
    assert!(revise_a(&mut team).is_err());
    assert_eq!(team.view(), running);
    report(&mut team, "c", 1, false)?;
    assert_eq!(team.view()["ready_to_build"], true);
    let view = revise_a(&mut team)?;
    assert_actions(
        &view,
        "dispatch",
        &["wait_dependencies", "wait_dependencies", "reclaim"],
    );
    assert_eq!(view["ready_to_build"], false);
    for item in view["tasks"].as_array().unwrap() {
        assert_eq!(item["revision"], 2);
        assert_eq!(item["status"], "pending");
        assert!(item.get("summary").is_none() && item.get("evidence").is_none());
        assert_eq!(
            item["thread_id"],
            format!("thread-{}", item["id"].as_str().unwrap())
        );
    }
    assert!(act(&mut team, "thread-c", json!({"action":"claim","task":"c"})).is_err());
    Ok(())
}

#[test]
fn issued_slots_limit_new_invitations_and_ticketless_reclaims() -> Result<()> {
    let mut team = plan(json!([
        {"id":"a","prompt":"one"},
        {"id":"b","prompt":"two"},
        {"id":"c","prompt":"both","depends_on":["b","a"]}
    ]))?;
    assert_actions(
        &team.view(),
        "dispatch",
        &["issue", "issue", "wait_dependencies"],
    );
    let old = issue(&mut team, "a")?;
    assert_actions(
        &team.view(),
        "wait",
        &["wait_claim", "wait_slot", "wait_dependencies"],
    );
    assert!(issue(&mut team, "b").is_err());
    revise_a(&mut team)?;
    let new = issue(&mut team, "a")?;
    assert!(claim(&mut team, "a", old).is_err());
    claim(&mut team, "a", new)?;
    report(&mut team, "a", 2, false)?;
    revise_a(&mut team)?;
    let ticket = issue(&mut team, "b")?;
    let reclaim = json!({"action":"claim","task":"a"});
    assert!(act(&mut team, "thread-a", reclaim.clone()).is_err());
    claim(&mut team, "b", ticket)?;
    assert_actions(
        &team.view(),
        "wait",
        &["wait_slot", "wait_report", "wait_dependencies"],
    );
    assert!(act(&mut team, "thread-a", reclaim.clone()).is_err());
    report(&mut team, "b", 1, false)?;
    assert_actions(
        &team.view(),
        "dispatch",
        &["reclaim", "none", "wait_dependencies"],
    );
    assert!(issue(&mut team, "c").is_err());
    assert_eq!(act(&mut team, "thread-a", reclaim)?["revision"], 3);
    report(&mut team, "a", 3, false)?;
    assert_actions(&team.view(), "dispatch", &["none", "none", "issue"]);
    issue(&mut team, "c")?;
    Ok(())
}

#[test]
fn blocked_precedes_dispatch_until_cancelled() -> Result<()> {
    let mut team = plan(json!([{"id":"a","prompt":"one"},{"id":"b","prompt":"two"}]))?;
    start(&mut team, "a")?;
    report(&mut team, "a", 1, true)?;
    let status = act(&mut team, "owner", json!({"action":"status"}))?;
    assert_actions(&status, "review_blocked", &["review_blocked", "issue"]);
    let cancelled = act(&mut team, "owner", json!({"action":"cancel"}))?;
    assert_actions(&cancelled, "none", &["none", "none"]);
    assert!(issue(&mut team, "b").is_err());
    Ok(())
}

#[test]
fn blocked_and_stale_reports_cannot_authorize_acceptance() -> Result<()> {
    let mut team = plan(json!([{"id":"a","prompt":"one"}]))?;
    let accept = json!({"action":"accept","evidence":"reviewed findings"});
    start(&mut team, "a")?;
    report(&mut team, "a", 1, true)?;
    assert!(act(&mut team, "owner", accept.clone()).is_err());
    revise_a(&mut team)?;
    act(&mut team, "thread-a", json!({"action":"claim","task":"a"}))?;
    assert!(report(&mut team, "a", 1, false).is_err());
    assert_eq!(team.view()["ready_to_build"], false);
    report(&mut team, "a", 2, false)?;
    let view = act(&mut team, "owner", json!({"action":"status"}))?;
    assert_eq!(view["status"], "delivered");
    assert_eq!(view["delivery"], "research");
    assert_eq!(view["ready_to_build"], true);
    assert_actions(&view, "review", &["none"]);
    let accepted = act(&mut team, "owner", accept)?;
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(accepted["delivery"], "research");
    assert!(accepted.get("proof").is_none());
    assert_actions(&accepted, "none", &["none"]);
    assert!(revise_a(&mut team).is_err());
    Ok(())
}

#[test]
fn mixed_plan_keeps_implementation_in_view_and_legacy_acceptance() -> Result<()> {
    let mut team = plan(json!([
        {"id":"a","prompt":"review"},
        {"id":"b","prompt":"edit","writable":true,"resources":["src/lib.rs"]}
    ]))?;
    assert_eq!(team.view()["delivery"], "implementation");
    for task in ["a", "b"] {
        start(&mut team, task)?;
        report(&mut team, task, 1, false)?;
    }
    let view = act(&mut team, "owner", json!({"action":"status"}))?;
    assert_eq!(view["status"], "delivered");
    assert_eq!(view["ready_to_build"], true);
    assert_actions(&view, "review", &["none", "none"]);
    let accepted = act(
        &mut team,
        "owner",
        json!({"action":"accept","evidence":"build passed"}),
    )?;
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(accepted["delivery"], "implementation");
    assert!(accepted.get("proof").is_none());
    Ok(())
}

#[test]
fn sidebar_ready_watch_reuses_receipt_only_for_current_revision() -> Result<()> {
    let home = std::env::temp_dir()
        .join("zerg-team-tests")
        .join(Uuid::new_v4().to_string());
    let ctx = Context::new(
        env!("CARGO_MANIFEST_DIR").as_ref(),
        Some("owner".into()),
        Some(home),
    )?;
    let mut team = plan(json!([{"id":"a","prompt":"review"}]))?;
    start(&mut team, "a")?;
    report(&mut team, "a", 1, false)?;
    let saved = ledger::create(&ctx, team)?;
    let run_id = saved.run_id.clone();
    let bindings = json!([{"task":"a","thread_id":"thread-a"}]);
    let watch = json!({"action":"watch","run_id":run_id,"bindings":bindings});
    let ready = call(&ctx, watch.clone())?;
    let receipt = call(
        &ctx,
        json!({"action":"receipt","run_id":run_id,"bindings":bindings}),
    )?;
    assert_eq!(ready["reason"], "ready");
    for response in [&ready, &receipt] {
        assert_eq!(response["delivery"], "research");
        assert_eq!(response["status"], "delivered");
        assert_eq!(response["ready_to_build"], true);
        assert_actions(response, "review", &["none"]);
    }
    assert_eq!(ready["proof"], receipt["proof"]);
    assert_eq!(ready["tasks"], receipt["tasks"]);
    assert_eq!(ready["files"], json!([]));

    ledger::update(&ctx, &run_id, |team| {
        revise_a(team)?;
        act(team, "thread-a", json!({"action":"claim","task":"a"}))?;
        report(team, "a", 2, false)
    })?;
    // Simulate a revision committed between observing delivery and checking the receipt.
    let mapping: Vec<Binding> = serde_json::from_value(bindings)?;
    let stale = watch::get(&ctx, saved, &mapping, watch::Until::default(), 0, None)?;
    assert_eq!(stale["reason"], "ready");
    assert_eq!(stale["tasks"], ready["tasks"]);
    assert!(stale.get("proof").is_none() && stale.get("files").is_none());

    let brief = "x".repeat(bridge::BRIEF_BYTES);
    let accept = |proof: &Value| {
        call(
            &ctx,
            json!({"action":"accept","run_id":run_id,"evidence":brief,"proof":proof}),
        )
    };
    let error = accept(&ready["proof"]).unwrap_err().to_string();
    assert!(error.contains("已变更") && !error.contains("构建"));
    let fresh = call(&ctx, watch)?;
    let accepted = accept(&fresh["proof"])?;
    assert_eq!(accepted["status"], "accepted");
    assert!(accepted.get("tasks").is_none());
    let Some(Outcome::Accepted { evidence }) = ledger::load(&ctx, &run_id)?.outcome else {
        panic!("missing acceptance");
    };
    let proof = fresh["proof"].as_str().unwrap();
    assert_eq!(evidence, format!("{brief}\nproof={proof}"));
    Ok(())
}

#[test]
fn replay_and_unrelated_revision_preserve_managed_writes() -> Result<()> {
    let home = std::env::temp_dir()
        .join("zerg-team-tests")
        .join(Uuid::new_v4().to_string());
    let ctx = Context::new(
        env!("CARGO_MANIFEST_DIR").as_ref(),
        Some("owner".into()),
        Some(home),
    )?;
    let mut team = plan(json!([
        {"id":"a","prompt":"edit","writable":true,"resources":["src/lib.rs"]},
        {"id":"b","prompt":"review"}
    ]))?;
    team.plan.request_id = Some(Uuid::new_v4().to_string());
    for task in ["a", "b"] {
        start(&mut team, task)?;
        report(&mut team, task, 1, false)?;
    }
    assert!(serde_json::to_value(&team)?.get("baseline").is_none());
    // Seed a managed record, then exercise the public path after role release.
    team.baseline = Some(Baseline::from([("src/lib.rs".into(), None)]));
    let saved = ledger::create(&ctx, team)?;
    let replay = create(&ctx, &saved.plan, &saved.intent, false, true)?;
    assert_eq!(replay["run_id"], saved.run_id);
    assert_eq!(replay["invitations"], json!([]));
    let accept = json!({"action":"accept","run_id":saved.run_id,"evidence":"checked"});
    assert!(
        call(&ctx, accept)
            .unwrap_err()
            .to_string()
            .contains("proof")
    );
    let revise = json!({"action":"revise","run_id":saved.run_id,"task":"b","correction":"again"});
    let view = call(&ctx, revise)?;
    assert_eq!(view["tasks"][0]["revision"], 1);
    assert_eq!(view["tasks"][1]["revision"], 2);
    assert!(view.get("baseline").is_none());
    assert_eq!(ledger::load(&ctx, &saved.run_id)?.baseline, saved.baseline);
    Ok(())
}

#[test]
fn lost_claim_and_report_responses_replay_from_ledger() -> Result<()> {
    let home = std::env::temp_dir()
        .join("zerg-replay-tests")
        .join(Uuid::new_v4().to_string());
    let owner = Context::new(
        env!("CARGO_MANIFEST_DIR").as_ref(),
        Some("owner".into()),
        Some(home.clone()),
    )?;
    let saved = ledger::create(
        &owner,
        plan(json!([
            {"id":"write","prompt":"original assignment"},
            {"id":"compile","prompt":"compile after write","depends_on":["write"]},
            {"id":"test","prompt":"test after compile","depends_on":["compile"]}
        ]))?,
    )?;
    let run = &saved.run_id;
    let lead = || {
        Context::new(
            env!("CARGO_MANIFEST_DIR").as_ref(),
            Some("lead-write".into()),
            Some(home.clone()),
        )
    };
    let invoke = |ctx: &Context, mut args: Value| -> Result<Value> {
        args["run_id"] = json!(run);
        call(ctx, args)
    };
    let issued = invoke(&owner, json!({"action":"issue","task":"write"}))?;
    let claim = invoke(
        &lead()?,
        json!({
            "action":"claim","task":"write","ticket":issued["ticket"]
        }),
    )?;
    // Restart from the same DB and same host session without the old response.
    assert_eq!(
        ledger::running_claims(&lead()?)?,
        vec![json!({"run_id":run,"task":"write","revision":1})]
    );
    assert!(ledger::running_claims(&owner)?.is_empty());
    let resumed = invoke(&lead()?, json!({"action":"claim","task":"write"}))?;
    assert_eq!(resumed, claim);
    let foreign = Context {
        session: "foreign".into(),
        ..lead()?
    };
    assert!(invoke(&foreign, json!({"action":"claim","task":"write"})).is_err());
    assert!(invoke(&owner, json!({"action":"issue","task":"compile"})).is_err());
    let delivery = json!({"action":"report","task":"write","revision":1,
        "summary":"done","evidence":"verified source"});
    let recorded = invoke(&lead()?, delivery.clone())?;
    let cursor_replay = invoke(&lead()?, delivery.clone())?;
    assert_eq!(recorded, cursor_replay);
    assert!(ledger::running_claims(&lead()?)?.is_empty());
    let mut changed = delivery.clone();
    changed["summary"] = json!("different");
    assert!(invoke(&lead()?, changed).is_err());
    assert!(invoke(&foreign, delivery.clone()).is_err());
    let watch = invoke(
        &owner,
        json!({"action":"watch","bindings":[
            {"task":"write","thread_id":"lead-write"}
        ]}),
    )?;
    assert_eq!(watch["reason"], "dispatch");
    assert!(invoke(&owner, json!({"action":"issue","task":"test"})).is_err());
    invoke(
        &owner,
        json!({"action":"revise","task":"write","correction":"fix"}),
    )?;
    let next = invoke(&lead()?, json!({"action":"claim","task":"write"}))?;
    assert_eq!(next["revision"], 2);
    assert!(invoke(&lead()?, delivery).is_err());
    Ok(())
}
