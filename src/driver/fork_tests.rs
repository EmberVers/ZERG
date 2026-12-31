use super::*;
use serde_json::{Value, json};

#[test]
fn delivery_limits_each_field_in_utf8_bytes() {
    parse_delivery(
        "worker",
        r#"{"summary":"x","evidence":"y","blocked":false}"#,
    )
    .unwrap();
    let limit = "测".repeat(200);
    for blocked in [false, true] {
        let raw = json!({"summary":limit,"evidence":limit,"blocked":blocked});
        let report = parse_delivery("worker", &raw.to_string()).unwrap();
        assert_eq!(report.thread_id, "worker");
        assert_eq!(report.summary, limit);
        assert_eq!(report.evidence, limit);
        assert_eq!(report.blocked, blocked);
    }
    for key in ["summary", "evidence"] {
        let mut raw = json!({"summary":"x","evidence":"y","blocked":false});
        for bad in [
            "",
            " \t\n　",
            &format!("{limit}x"),
            "ok ```code```",
            "zerg-claim-private",
        ] {
            raw[key] = json!(bad);
            assert!(parse_delivery("worker", &raw.to_string()).is_err());
        }
    }
}

#[test]
fn delivery_requires_one_strict_object_and_redacts_errors() {
    for raw in [
        r#"["private","e",false]"#,
        r#"{"summary":"private","evidence":"e"}"#,
        r#"{"summary":"s","evidence":"e","blocked":"private"}"#,
        r#"{"summary":"s","evidence":"e","blocked":false,"private":1}"#,
        r#"{"summary":"s","evidence":"e","blocked":false,"thread_id":"private"}"#,
        r#"{"summary":"private","summary":"s","evidence":"e","blocked":false}"#,
        r#"{"summary":"s","evidence":"zerg\u002dclaim-private","blocked":true}"#,
        r#"{"summary":"private","evidence":"e","blocked":false} {}"#,
        r#"```json {"summary":"private","evidence":"e","blocked":false} ```"#,
    ] {
        let Err(err) = parse_delivery("worker", raw) else {
            panic!("invalid report accepted");
        };
        assert!(!format!("{err:#}").contains("private"));
    }
}

#[test]
fn verified_reports_block_only_the_malformed_role_and_keep_its_thread() -> Result<()> {
    use crate::bridge::validate_delivery;

    let left = verified_delivery(
        "seed",
        r#"{"summary":"    done","evidence":"checked\r\n\tleft.txt","blocked":false}"#,
    );
    assert_eq!(left.thread_id, "seed");
    assert!(!left.blocked);
    assert_eq!(left.summary, "    done");
    assert_eq!(left.evidence, "checked\r\n\tleft.txt");

    let ctx = Context {
        root: Default::default(),
        project: "project".into(),
        session: "owner".into(),
        host_access: false,
        data: Default::default(),
    };
    let read: Task = serde_json::from_value(json!({"id":"left","prompt":"inspect"}))?;
    validate_delivery(&ctx, &read, left.blocked, &left.summary, &left.evidence)?;
    let task: Task = serde_json::from_value(json!({
        "id":"right","prompt":"write","writable":true,"resources":["right.txt"]
    }))?;
    for raw in [
        "",
        "private",
        r#"{"summary":"private","evidence":"zerg-claim-private","blocked":false}"#,
        r#"{"summary":"private","evidence":"e","blocked":true,"extra":1}"#,
        r#"{"summary":"<PRE>private","evidence":"private","blocked":false}"#,
        r#"{"summary":"private","evidence":"<code class=\"private\">","blocked":true}"#,
        r#"{"summary":"    *** Begin Patch","evidence":"private","blocked":false}"#,
        r#"{"summary":"private","evidence":"diff --git private","blocked":false}"#,
        r#"{"summary":"private","evidence":"{\"ticket\":\"private\"}","blocked":false}"#,
        r#"{"summary":"private\u0000","evidence":"private","blocked":false}"#,
    ] {
        let right = verified_delivery("fork", raw);
        assert_eq!(right.thread_id, "fork");
        assert!(right.blocked);
        assert!(!right.summary.contains("private") && !right.evidence.contains("private"));
        validate_delivery(&ctx, &task, right.blocked, &right.summary, &right.evidence)?;
    }
    Ok(())
}

#[test]
fn only_private_turn_assigns_the_role_and_files() {
    let mut task: crate::jobs::Task = serde_json::from_value(json!({
        "id":"private-role", "prompt":"private-action", "writable":true,
        "resources":["src/one.rs","src/two.rs"]
    }))
    .unwrap();
    let name = "⏳ 项目 | 共同说明";
    let intent = "  shared-intent\nsecond line  ";
    let input = seed_input(name, intent);
    assert_eq!(input.as_array().unwrap().len(), 2);
    assert_eq!(input[0], json!({"type":"text","text":name}));
    assert_eq!(input[1]["type"], "text");
    let seed = input[1]["text"].as_str().unwrap();
    assert!(seed.starts_with(&format!("{intent}\n")));
    assert!(seed.contains("禁止调用工具") && seed.contains("只回 READY"));
    assert!(!seed.contains("标题已指定"));
    let prompt = task_prompt(&task, 2);
    for field in [&task.id, &task.prompt].into_iter().chain(&task.resources) {
        assert!(!seed.contains(field) && prompt.contains(field));
    }
    for token in [
        "模块负责人",
        "spawn_agent",
        r#"fork_turns="none""#,
        "wait_agent",
        "summary",
        "evidence",
        "blocked",
    ] {
        assert!(prompt.contains(token), "missing {token}");
    }
    for count in 1..=3 {
        let prompt = task_prompt(&task, count);
        assert!(prompt.contains(&format!("恰好 {count} 名直属下级")));
    }
    let direct = task_prompt(&task, 0);
    assert!(direct.contains("直接执行，禁止派工"));
    assert!(!direct.contains("spawn_agent") && !direct.contains("wait_agent"));
    for text in [&prompt, &direct] {
        for token in [
            "独占写入",
            "src/one.rs",
            "src/two.rs",
            "只读自查",
            "预览页面",
            "不编译",
            "不跑公共测试",
            "统一验收",
            "停笔",
        ] {
            assert!(text.contains(token), "missing {token}");
        }
    }
    task.writable = false;
    task.resources.clear();
    for count in 0..=1 {
        let read = task_prompt(&task, count);
        assert!(read.contains("只读，清单不授予写权限") && !read.contains("独占写入"));
    }
}

#[test]
fn only_one_role_without_children_skips_setup() {
    let mut plan: Plan = serde_json::from_value(json!({"tasks":[
        {"id":"job","prompt":"work"}
    ]}))
    .unwrap();
    let name = "🧩 项目 | job";
    let intent = "  shared-intent\nsecond line  ";
    for writable in [false, true] {
        plan.tasks[0].writable = writable;
        if writable {
            plan.tasks[0].resources.push("src/one.rs".into());
        }
        assert!(single_role(&plan, &[0]));
        assert!(!single_role(&plan, &[]));
        assert!(!single_role(&plan, &[1]));
        assert!(!single_role(&plan, &[0, 0]));
        let task = &plan.tasks[0];
        let input = single_input(name, intent, task);
        let body = format!("{intent}\n{}", task_prompt(task, 0));
        assert_eq!(
            input,
            json!([{"type":"text","text":name},{"type":"text","text":body}])
        );
        assert!(!body.contains("READY"));
    }
    plan.tasks.push(plan.tasks[0].clone());
    assert!(!single_role(&plan, &[0]));
    assert!(!single_role(&plan, &[0, 0]));
}

#[test]
fn direct_dispatch_allows_tools_only_after_preparation() {
    let shared = Dispatch::Shared {
        setup_turn: "setup".into(),
    };
    for method in ["item/started", "item/completed", "turn/completed"] {
        let item = json!({"type":"commandExecution"});
        let event = json!({"turnId":"setup","item":item,"turn":{"id":"setup","items":[item]}});
        assert!(Dispatch::Preparing.check_items(method, &event).is_err());
        assert!(shared.check_items(method, &event).is_err());
        Dispatch::Single.check_items(method, &event).unwrap();
    }
}

#[test]
fn cleanup_identifies_bound_roles_but_never_setup_or_unbound_roots() {
    let shared = Dispatch::Shared {
        setup_turn: "setup".into(),
    };
    let mut bound = HashSet::new();
    assert!(!Dispatch::Single.role_bound("seed", &bound));
    bound.insert(("seed".into(), "work".into()));
    assert!(Dispatch::Single.role_bound("seed", &bound));
    assert!(!Dispatch::Single.role_bound("other", &bound));
    bound.clear();
    bound.insert(("seed".into(), "setup".into()));
    assert!(!Dispatch::Preparing.role_bound("seed", &bound));
    assert!(!shared.role_bound("seed", &bound));
    bound.insert(("fork".into(), "other-work".into()));
    assert!(shared.role_bound("fork", &bound));
    assert!(!shared.role_bound("seed", &bound));
    bound.insert(("seed".into(), "work".into()));
    assert!(shared.role_bound("seed", &bound));
}

#[test]
fn shared_dispatch_still_guards_late_setup_items() {
    for method in ["item/started", "item/completed"] {
        let mut p = json!({"turnId":"setup","item":{"type":"agentMessage"}});
        check_setup_items(None, method, &p).unwrap();
        for item in ["collabAgentToolCall", "fileChange"] {
            p["item"]["type"] = json!(item);
            p["turnId"] = json!("setup");
            assert!(check_setup_items(None, method, &p).is_err());
            assert!(check_setup_items(Some("setup"), method, &p).is_err());
            p["turnId"] = json!("private");
            assert!(check_setup_items(None, method, &p).is_err());
            check_setup_items(Some("setup"), method, &p).unwrap();
        }
    }
}

#[test]
fn completed_setup_cannot_hide_a_tool_between_allowed_items() {
    let check = |setup, p: &Value| check_setup_items(setup, "turn/completed", p);
    let clean = json!({"turn":{"id":"setup","items":[
        {"type":"userMessage"}, {"type":"reasoning"}, {"type":"plan"},
        {"type":"agentMessage","text":"READY"}
    ]}});
    check(None, &clean).unwrap();
    check(Some("setup"), &clean).unwrap();
    check(None, &json!({"turn":{"id":"setup"}})).unwrap();
    let malformed = json!({"turn":{"id":"setup","items":{"type":"commandExecution"}}});
    assert!(check(None, &malformed).is_err());
    for kind in [
        "commandExecution",
        "collabAgentToolCall",
        "fileChange",
        "unknown",
    ] {
        let mut p = clean.clone();
        p["turn"]["items"][1]["type"] = json!(kind);
        // A turn completion has a nested id. A stray outer id must not bypass the check.
        p["turnId"] = json!("private");
        assert!(check(None, &p).is_err());
        assert!(check(Some("setup"), &p).is_err());
        p["turn"]["id"] = json!("private");
        check(Some("setup"), &p).unwrap();
    }
}

#[test]
fn only_a_matching_idle_root_may_have_its_title_repaired() {
    let name = "🧩 项目 | job";
    for (id, parent) in [("seed", None), ("fork", Some("seed"))] {
        let mut view = json!({
            "id":id,"ephemeral":parent.is_some(),"forkedFromId":parent,
            "name":name,"preview":"first line\nbody","status":{"type":"idle"}
        });
        assert!(root_named(&view, id, parent, name).unwrap());
        view["forkedFromId"] = Value::Null;
        assert!(root_named(&view, id, parent, name).unwrap());
        view["preview"] = json!(name);
        view["name"] = json!("stale-title");
        assert!(!root_named(&view, id, parent, name).unwrap());
        view["name"] = json!({"name":name});
        assert!(root_named(&view, id, parent, name).is_err());
        view["name"] = Value::Null;
        assert_eq!(
            root_named(&view, id, parent, name).unwrap(),
            parent.is_some()
        );
        view.as_object_mut().unwrap().remove("name");
        assert_eq!(
            root_named(&view, id, parent, name).unwrap(),
            parent.is_some()
        );
        for (field, value) in [
            ("id", json!("private-owner")),
            ("ephemeral", json!(parent.is_none())),
            ("forkedFromId", json!("private-other")),
            ("parentThreadId", json!("private-other")),
            ("source", json!({"subAgent":{}})),
            ("status", json!({"type":"active"})),
        ] {
            let mut bad = view.clone();
            bad[field] = value;
            let err = root_named(&bad, id, parent, name).unwrap_err();
            assert!(!format!("{err:#}").contains("private"));
        }
        if parent.is_some() {
            view.as_object_mut().unwrap().remove("forkedFromId");
            assert!(root_named(&view, id, parent, name).is_err());
        }
    }
}

#[test]
fn roots_must_be_fresh_and_only_temporary_forks_may_inherit_the_seed() {
    let owner = "private-owner";
    for (id, parent) in [("seed", None), ("fork", Some("seed"))] {
        let roots: Vec<String> = parent.into_iter().map(String::from).collect();
        let view = json!({
            "id":id, "ephemeral":parent.is_some(), "parentThreadId":null,
            "forkedFromId":parent, "turns":[]
        });
        assert_eq!(root_id(&view, owner, parent, &roots).unwrap(), id);
        let mut known = roots.clone();
        known.push(id.to_owned());
        assert!(root_id(&view, owner, parent, &known).is_err());
        if parent.is_some() {
            let mut unrelated = view.clone();
            unrelated["forkedFromId"] = Value::Null;
            assert!(root_id(&unrelated, owner, parent, &roots).is_err());
        }
        for (key, value) in [
            ("id", json!(owner.to_ascii_uppercase())),
            ("id", json!("")),
            ("ephemeral", json!(parent.is_none())),
            ("parentThreadId", json!("private-parent")),
            ("forkedFromId", json!("private-other")),
            ("turns", json!([{"text":"private-history"}])),
        ] {
            let mut bad = view.clone();
            bad[key] = value;
            let err = root_id(&bad, owner, parent, &roots).unwrap_err();
            assert!(!format!("{err:#}").to_ascii_lowercase().contains("private"));
        }
    }
}

#[test]
fn child_identity_is_independent_of_turn_completion() {
    for ephemeral in [true, false] {
        let view = json!({
            "id":"child", "parentThreadId":"owner", "ephemeral":ephemeral,
            "source":{"subAgent":{"thread_spawn":{
                "parent_thread_id":"owner", "depth":1, "agent_path":"/root/check"
            }}},
            "status":{"type":"active"}, "forkedFromId":null
        });
        assert!(owned_child(&view, "child", "owner", ephemeral));
        let mut renamed = view.clone();
        renamed["name"] = json!("host-default");
        assert!(owned_child(&renamed, "child", "owner", ephemeral));
        assert!(!owned_child(&view, "child", "owner", !ephemeral));
        assert!(!owned_child(&view, "child", "other", ephemeral));
        let mut same = view.clone();
        same["id"] = json!("owner");
        assert!(!owned_child(&same, "owner", "owner", ephemeral));
        for (path, value) in [
            ("/id", json!("other")),
            ("/parentThreadId", json!("other")),
            (
                "/source/subAgent/thread_spawn/parent_thread_id",
                json!("other"),
            ),
            ("/source/subAgent/thread_spawn/depth", json!(2)),
            ("/source", json!("cli")),
            ("/forkedFromId", json!("owner")),
            ("/ephemeral", Value::Null),
        ] {
            let mut bad = view.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(!owned_child(&bad, "child", "owner", ephemeral), "{path}");
        }
    }
}

#[test]
fn host_must_return_only_the_requested_workspace_policy() {
    let cwd = std::env::current_dir().unwrap();
    let mut result = json!({
        "cwd":cwd, "approvalPolicy":"never",
        "sandbox":{"type":"workspaceWrite","networkAccess":false,"writableRoots":[],
            "excludeTmpdirEnvVar":true,"excludeSlashTmp":true}
    });
    check_policy(&result, &cwd, true, &[]).unwrap();
    let dirs = [cwd.join("src")];
    let mut scoped = result.clone();
    scoped["sandbox"]["writableRoots"] = json!(dirs);
    check_policy(&scoped, &cwd, true, &dirs).unwrap();
    assert!(check_policy(&result, &cwd, true, &dirs).is_err());
    assert!(check_policy(&scoped, &cwd, true, &[cwd.join("other")]).is_err());
    assert!(check_policy(&result, &cwd, false, &[]).is_err());
    for (path, value) in [
        ("/cwd", json!(cwd.join("other"))),
        ("/approvalPolicy", json!("on-request")),
        ("/sandbox/type", json!("dangerFullAccess")),
        ("/sandbox/networkAccess", json!(true)),
        ("/sandbox/writableRoots", json!([cwd.join("..")])),
        ("/sandbox/excludeTmpdirEnvVar", json!(false)),
        ("/sandbox/excludeSlashTmp", json!(false)),
    ] {
        let mut bad = result.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(check_policy(&bad, &cwd, true, &[]).is_err(), "{path}");
    }
    result["sandbox"] = json!({"type":"readOnly","networkAccess":false});
    check_policy(&result, &cwd, false, &[]).unwrap();
    assert!(check_policy(&result, &cwd, true, &[]).is_err());
    result["sandbox"]["networkAccess"] = json!(true);
    assert!(check_policy(&result, &cwd, false, &[]).is_err());
}
