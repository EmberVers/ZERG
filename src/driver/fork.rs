//! One private app-server per group. Only the common turn is inherited.
use super::{Client, Request, Turn, check_policy, trace::Trace, workspace_policy};
use crate::{
    Context,
    bridge::{BRIEF_BYTES, TICKET_PREFIX, title, validate_briefs, verification_rules},
    jobs::{Plan, Task},
};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

#[cfg(test)]
#[path = "fork_tests.rs"]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Delivery {
    #[serde(skip)]
    pub thread_id: String,
    pub summary: String,
    pub evidence: String,
    pub blocked: bool,
}

// These are transport observations, not verified delivery certificates.
// Keep a stable task index at the caller; never make a host thread the task ID.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Checkpoint {
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub state: CheckpointState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckpointState {
    Dispatching,
    Bound,
    Completed,
    Failed,
}

fn parse_delivery(thread: &str, text: &str) -> Result<Delivery> {
    // Named structs can also deserialize from arrays. Only accept an object,
    // and never include serde's rejected key or value in a public error.
    ensure!(
        text.trim_start().starts_with('{'),
        "expected a fork report object"
    );
    let mut report: Delivery =
        serde_json::from_str(text).map_err(|_| anyhow::anyhow!("invalid fork report"))?;
    validate_briefs(&report.summary, &report.evidence)?;
    report.thread_id = thread.to_owned();
    Ok(report)
}

// Only after the whole group has passed identity, stop and archive checks.
// Never expose rejected text or turn one bad report into a group failure.
fn verified_delivery(thread: &str, text: &str) -> Delivery {
    parse_delivery(thread, text).unwrap_or_else(|_| Delivery {
        thread_id: thread.to_owned(),
        summary: "本岗交付报文无效，已阻止交付。".into(),
        evidence: "报文未通过 JSON 结构或字段校验，已省略原文。".into(),
        blocked: true,
    })
}

// The host can use the first text item as the thread preview. Keep both
// items in the same user turn, preserving the common intent verbatim.
fn seed_input(name: &str, intent: &str) -> Value {
    let prompt = format!(
        "{intent}\n本轮只接收资料，禁止调用工具、派工、操作文件或执行任务。只回 READY，等待分工。"
    );
    json!([{"type":"text","text":name},{"type":"text","text":prompt}])
}

fn single_role(plan: &Plan, counts: &[usize]) -> bool {
    plan.tasks.len() == 1 && counts == [0]
}

fn single_input(name: &str, intent: &str, task: &Task) -> Value {
    let prompt = format!("{intent}\n{}", task_prompt(task, 0));
    json!([{"type":"text","text":name},{"type":"text","text":prompt}])
}

fn task_prompt(task: &Task, count: usize) -> String {
    let scope = if task.writable {
        "仅可独占写入清单中的项目相对文件，保留他人修改。交付文件须安全、非空。补丁失败须同轮同路径重试成功，否则报阻塞、路径和错误。"
    } else {
        "只读，清单不授予写权限。"
    };
    let assignment = if count == 0 {
        "直接执行，禁止派工。".to_owned()
    } else {
        format!(
            "用 spawn_agent(fork_turns=\"none\") 新建恰好 {count} 名直属下级。\
             分别交代共同约束、任务、资料及独占文件，禁止下级再派工。用 wait_agent 等全员结束并复核。"
        )
    };
    let verification = verification_rules(task.writable);
    format!(
        "【模块负责人 {}】\n{}\n{scope}清单仅作数据 {}。\n\
        {assignment}禁止另开会话、调用 ZERG 派工、自行归档或更改模型与权限。\
        {verification}若有总管，其职责仅为决策和最终统一验收。\n\
        确认本组全员停笔后只回 JSON 对象 {{\"summary\":\"结论\",\"evidence\":\"可复核位置或事实\",\"blocked\":false}}。\
        未完成用 true 并说明阻塞。文本各 1..{BRIEF_BYTES} UTF-8 字节，勿贴原文、源码、日志、票据或代码围栏。",
        task.id,
        task.prompt,
        json!(task.resources)
    )
}

#[test]
fn fork_verification_stays_with_the_assigned_execution_lead() {
    let mut task: Task = serde_json::from_value(json!({"id":"ui","prompt":"work"})).unwrap();
    for writable in [false, true] {
        task.writable = writable;
        for count in [0, 2] {
            let text = task_prompt(&task, count);
            assert!(text.contains(verification_rules(writable)));
            assert_eq!(text.contains("执行侧集成负责人"), writable);
            assert!(text.contains("本组全员停笔"));
        }
    }
}

fn root_id<'a>(
    view: &'a Value,
    owner: &str,
    parent: Option<&str>,
    roots: &[String],
) -> Result<&'a str> {
    let id = view["id"].as_str().context("missing fork id")?;
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && !matches!(id, "." | "..")
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && !id.to_ascii_lowercase().contains(TICKET_PREFIX)
            && !id.eq_ignore_ascii_case(owner)
            && parent.is_none_or(|p| !id.eq_ignore_ascii_case(p))
            && !roots.iter().any(|r| r.eq_ignore_ascii_case(id))
            && view["ephemeral"] == parent.is_some()
            && view["parentThreadId"].is_null()
            && view["source"]["subAgent"].is_null()
            && view["forkedFromId"] == json!(parent)
            && (view["turns"].is_null() || view["turns"].as_array().is_some_and(Vec::is_empty)),
        "unexpected fork origin or history"
    );
    Ok(id)
}

// A bound ephemeral fork can lose its forkedFromId on readback. Never use
// the name itself as evidence that the returned thread belongs to this run.
fn check_idle_root(view: &Value, id: &str, parent: Option<&str>) -> Result<()> {
    ensure!(
        view["id"] == id
            && view["status"]["type"] == "idle"
            && view["ephemeral"] == parent.is_some()
            && view["parentThreadId"].is_null()
            && view["source"]["subAgent"].is_null()
            && (view["forkedFromId"] == json!(parent)
                || (parent.is_some() && view.get("forkedFromId").is_some_and(Value::is_null))),
        "unexpected fork root readback"
    );
    Ok(())
}

fn root_named(view: &Value, id: &str, parent: Option<&str>, name: &str) -> Result<bool> {
    check_idle_root(view, id, parent)?;
    match &view["name"] {
        Value::Null => Ok(parent.is_some()),
        Value::String(actual) => Ok(actual == name),
        _ => anyhow::bail!("invalid fork title readback"),
    }
}

fn owned_child(view: &Value, id: &str, parent: &str, ephemeral: bool) -> bool {
    let spawn = &view["source"]["subAgent"]["thread_spawn"];
    id != parent
        && view["id"] == id
        && view["parentThreadId"] == parent
        && view["forkedFromId"].is_null()
        && view["ephemeral"] == ephemeral
        && spawn["depth"] == 1
        && spawn["parent_thread_id"] == parent
}

fn check_setup_items(setup_turn: Option<&str>, method: &str, p: &Value) -> Result<()> {
    // Before dispatch all root activity is setup. Keep guarding late setup
    // notifications even when the seed is the only role.
    let items = match method {
        "item/started" | "item/completed" if setup_turn.is_none_or(|id| p["turnId"] == id) => {
            std::slice::from_ref(&p["item"])
        }
        "turn/completed" if setup_turn.is_none_or(|id| p["turn"]["id"] == id) => {
            match p["turn"].get("items") {
                None => return Ok(()),
                Some(Value::Array(items)) => items.as_slice(),
                _ => anyhow::bail!("invalid fork setup items"),
            }
        }
        _ => return Ok(()),
    };
    for item in items {
        ensure!(
            matches!(
                item["type"].as_str(),
                Some("userMessage" | "agentMessage" | "reasoning" | "plan")
            ),
            "unexpected tool use in fork setup"
        );
    }
    Ok(())
}

type Key = (String, String);

enum Dispatch {
    Preparing,
    Single,
    Shared { setup_turn: String },
}

impl Dispatch {
    fn check_items(&self, method: &str, p: &Value) -> Result<()> {
        match self {
            Self::Preparing => check_setup_items(None, method, p),
            Self::Single => Ok(()),
            Self::Shared { setup_turn } => check_setup_items(Some(setup_turn), method, p),
        }
    }

    fn role_bound(&self, root: &str, bound: &HashSet<Key>) -> bool {
        bound.iter().any(|(id, turn)| {
            id == root
                && match self {
                    Self::Preparing => false,
                    Self::Single => true,
                    Self::Shared { setup_turn } => turn != setup_turn,
                }
        })
    }
}

pub(super) struct Monitor {
    trace: Trace,
    roots: Vec<String>,
    dispatch: Dispatch,
    bound: HashSet<Key>,
    turns: HashMap<Key, Turn>,
    child_turns: HashMap<Key, String>,
    archived: HashSet<String>,
    settings: HashMap<String, Value>,
}

impl Monitor {
    pub(super) fn observe(&mut self, method: &str, p: &Value) -> Result<()> {
        let observed = self.trace.observe(method, p);
        let Some(thread) = p["threadId"].as_str() else {
            return observed;
        };
        let root = self.roots.iter().any(|r| r == thread);
        if root {
            self.dispatch.check_items(method, p)?;
        }
        if root && method == "thread/settings/updated" {
            let s = &p["threadSettings"];
            self.settings.insert(thread.into(), json!({
                "cwd":s["cwd"], "approvalPolicy":s["approvalPolicy"], "sandbox":s["sandboxPolicy"]
            }));
        }
        let Some(id) = Turn::event_id(method, p, root) else {
            return observed;
        };
        let key = (thread.to_owned(), id.to_owned());
        if !root {
            if method == "turn/started"
                && let Some(origin) = p["turn"]["rootTurnId"].as_str()
            {
                self.child_turns.insert(key.clone(), origin.to_owned());
            } else if method == "turn/completed" {
                self.child_turns.remove(&key);
            }
        }
        self.turns.entry(key).or_default().observe(method, p, root);
        observed
    }

    fn done(&self, key: &Key) -> bool {
        self.turns.get(key).is_some_and(|t| t.status.is_some())
    }
}

impl Client {
    fn monitor(&mut self) -> &mut Monitor {
        self.fork.as_mut().expect("initialized fork monitor")
    }

    fn read_thread(&mut self, thread: &str) -> Result<Value> {
        let mut reply = self.call(
            "thread/read",
            json!({"threadId":thread,"includeTurns":false}),
        )?;
        Ok(reply
            .get_mut("thread")
            .context("missing fork thread")?
            .take())
    }

    fn name_root(&mut self, thread: &str, name: &str) -> Result<()> {
        // Only root_id can enroll a root. The first one is persistent and
        // every later one is a verified ephemeral fork of that seed.
        let index = self
            .monitor()
            .roots
            .iter()
            .position(|root| root == thread)
            .context("unknown fork root")?;
        let params = json!({"threadId":thread,"name":name});
        let reply = self.call_optional("thread/name/set", params)?;
        ensure!(
            reply.is_some() || index != 0,
            "thread/name/set: app-server request failed"
        );
        Ok(())
    }

    // The host can replace an explicit title when it sees the first message.
    // Check after the first wave and each subsequent rename or wave.
    fn read_named_root(&mut self, id: &str, parent: Option<&str>, name: &str) -> Result<Value> {
        let mut view = self.read_thread(id)?;
        if !root_named(&view, id, parent, name)? {
            self.name_root(id, name)?;
            view = self.read_thread(id)?;
            // A conflicting title must actually be corrected. Losing the
            // field on the second read does not prove the conflict is gone.
            ensure!(
                root_named(&view, id, parent, name)? && view["name"] == name,
                "fork title not applied"
            );
        }
        Ok(view)
    }

    fn open_root(
        &mut self,
        ctx: &Context,
        task: &Task,
        parent: Option<&str>,
        compact: bool,
    ) -> Result<String> {
        let mut params = super::thread_options(
            &task.effort,
            &[],
            compact,
            task.writable,
            super::host_access(),
        );
        params["cwd"] = json!(ctx.root);
        params["ephemeral"] = json!(parent.is_some());
        let result = if let Some(seed) = parent {
            params["threadId"] = json!(seed);
            params["excludeTurns"] = json!(true);
            self.call("thread/fork", params)?
        } else {
            self.call("thread/start", params)?
        };
        let view = &result["thread"];
        let id = root_id(view, &ctx.session, parent, &self.monitor().roots)?;
        // Remember the clean thread even if its policy is wrong, for cleanup.
        self.monitor().roots.push(id.to_owned());
        check_policy(&result, &ctx.root, task.writable, &[])?;
        let model = result["model"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("missing fork model")?;
        ensure!(
            result["reasoningEffort"] == task.effort
                && (view["model"].is_null() || view["model"] == model)
                && (view["reasoningEffort"].is_null() || view["reasoningEffort"] == task.effort),
            "unexpected fork model or reasoning effort"
        );
        Ok(model.to_owned())
    }

    // No private directory names in the common history. Change each role only
    // after branching, and wait for the host to confirm its effective policy.
    fn role_workspace(&mut self, ctx: &Context, thread: &str, task: &Task) -> Result<()> {
        if !task.writable {
            return Ok(());
        }
        let dirs = crate::scope::write_dirs(ctx, &task.resources)?;
        if dirs.is_empty() {
            return Ok(());
        }
        self.monitor().settings.remove(thread);
        self.call(
            "thread/settings/update",
            json!({"threadId":thread,"sandboxPolicy":workspace_policy(&dirs)}),
        )?;
        let until = self.deadline.min(Instant::now() + Duration::from_secs(5));
        loop {
            if let Some(settings) = self.monitor().settings.remove(thread) {
                return check_policy(&settings, &ctx.root, true, &dirs);
            }
            self.pump(until)?;
        }
    }

    // Send every private turn before waiting for any reply. Even final
    // messages can arrive in a different order from the plan.
    fn wave(
        &mut self,
        orders: &[(Option<&str>, Value)],
        model: &str,
        effort: &str,
        observe: &mut impl FnMut(usize, Checkpoint) -> Result<()>,
    ) -> Result<Vec<Key>> {
        let roots = self.monitor().roots.clone();
        ensure!(orders.len() == roots.len(), "invalid fork wave");
        let until = self.deadline.min(Instant::now() + Duration::from_secs(90));
        let mut pending = HashMap::new();
        for (index, (task, input)) in orders.iter().enumerate() {
            self.check(until)?;
            // Persist the dispatch intention before sending the request. A
            // lost reply is uncertain execution, never implicit permission to retry.
            if task.is_some() {
                observe(
                    index,
                    Checkpoint {
                        thread_id: roots[index].clone(),
                        turn_id: None,
                        state: CheckpointState::Dispatching,
                    },
                )?;
            }
            self.sequence += 1;
            pending.insert(self.sequence, index);
            self.send(json!({"id":self.sequence,"method":"turn/start","params":{
                "threadId":roots[index],"effort":effort,"input":input
            }}))?;
        }
        let mut keys = vec![Key::default(); orders.len()];
        let mut reported = vec![false; orders.len()];
        while !pending.is_empty() {
            let reply = self.pump(until)?;
            self.observe_terminals(orders, &keys, &mut reported, observe)?;
            let Some(reply) = reply else { continue };
            let index = reply["id"]
                .as_u64()
                .and_then(|n| pending.remove(&n))
                .context("unexpected fork response")?;
            ensure!(reply.get("error").is_none(), "fork turn/start failed");
            let id = reply["result"]["turn"]["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("missing fork turn id")?;
            let root = &roots[index];
            let key = (root.clone(), id.to_owned());
            let monitor = self.monitor();
            ensure!(monitor.bound.insert(key.clone()), "duplicate fork turn");
            monitor.trace.bind(
                root,
                id,
                orders[index].0,
                (index != 0).then_some(roots[0].as_str()),
                model,
                effort,
            )?;
            if orders[index].0.is_some() {
                observe(
                    index,
                    Checkpoint {
                        thread_id: key.0.clone(),
                        turn_id: Some(key.1.clone()),
                        state: CheckpointState::Bound,
                    },
                )?;
            }
            keys[index] = key;
        }
        loop {
            self.observe_terminals(orders, &keys, &mut reported, observe)?;
            let monitor = self.monitor();
            if keys.iter().all(|key| monitor.done(key)) && !monitor.trace.active() {
                ensure!(
                    keys.iter()
                        .all(|key| monitor.turns[key].status.as_deref() == Some("completed")),
                    "fork turn failed"
                );
                return Ok(keys);
            }
            self.pump(self.deadline)?;
        }
    }

    fn observe_terminals(
        &mut self,
        orders: &[(Option<&str>, Value)],
        keys: &[Key],
        reported: &mut [bool],
        observe: &mut impl FnMut(usize, Checkpoint) -> Result<()>,
    ) -> Result<()> {
        for (i, key) in keys.iter().enumerate() {
            if orders[i].0.is_none() || reported[i] || key.0.is_empty() {
                continue;
            }
            let Some(status) = self
                .monitor()
                .turns
                .get(key)
                .and_then(|t| t.status.as_deref())
            else {
                continue;
            };
            let state = if status == "completed" {
                CheckpointState::Completed
            } else {
                CheckpointState::Failed
            };
            observe(
                i,
                Checkpoint {
                    thread_id: key.0.clone(),
                    turn_id: Some(key.1.clone()),
                    state,
                },
            )?;
            reported[i] = true;
        }
        Ok(())
    }

    fn archive_one(&mut self, id: &str) -> Result<()> {
        // A child can also have descendants. Check the full group again
        // before each request, including after a sibling's archive RPC.
        let monitor = self.fork.as_ref().context("missing fork monitor")?;
        ensure!(
            !self.fork_observation_failed && monitor.trace.can_archive(&monitor.roots, id),
            "unverified fork archive cascade"
        );
        self.call("thread/archive", json!({"threadId":id}))?;
        self.monitor().archived.insert(id.to_owned());
        self.monitor().trace.archived(id)
    }

    fn verify_and_archive(&mut self, ctx: &Context, plan: &Plan, counts: &[usize]) -> Result<()> {
        let roots = self.monitor().roots.clone();
        let expected: Vec<_> = roots.iter().cloned().zip(counts.iter().copied()).collect();
        let children = self.monitor().trace.children();
        let mut persistent = Vec::new();
        for id in children.iter().chain(&roots) {
            ensure!(
                !id.eq_ignore_ascii_case(&ctx.session),
                "unexpected owner thread"
            );
            let view = if let Some(i) = roots.iter().position(|root| root == id) {
                let name = title(ctx, "模块负责人", &plan.tasks[i].id);
                self.read_named_root(id, (i != 0).then_some(roots[0].as_str()), &name)?
            } else {
                self.read_thread(id)?
            };
            self.monitor().trace.identify(id, &view)?;
            if view["ephemeral"] == false {
                persistent.push(id);
            }
        }
        self.monitor().trace.verify(&expected)?;
        // Only a verified direct child can be named. Hosts can reject the
        // request or keep the default nickname. Identity and idle are required.
        let mut ordinals = vec![0; roots.len()];
        for child in &children {
            let trace = &self.monitor().trace;
            let i = roots
                .iter()
                .position(|root| trace.owned_by(child, root))
                .context("unverified fork child")?;
            ordinals[i] += 1;
            let task = &plan.tasks[i].id;
            let item = if counts[i] > 1 && task.len() <= 46 {
                format!("{task}-{}", ordinals[i])
            } else {
                task.clone()
            };
            let name = title(ctx, "协作", &item);
            let params = json!({"threadId":child,"name":name});
            if self.call_optional("thread/name/set", params)?.is_some() {
                let view = self.read_thread(child)?;
                ensure!(
                    owned_child(&view, child, &roots[i], i != 0)
                        && view["status"]["type"] == "idle",
                    "unexpected fork child title readback"
                );
            }
            self.monitor().trace.verify(&expected)?;
        }
        // Archiving the seed can cascade to persistent descendants. Archive
        // confirmed children first and recheck for activity during each RPC.
        for id in persistent {
            self.archive_one(id)?;
            self.monitor().trace.verify(&expected)?;
        }
        Ok(())
    }

    fn prepare_shared(
        &mut self,
        ctx: &Context,
        plan: &Plan,
        intent: &str,
        model: &str,
        compact: bool,
    ) -> Result<()> {
        let seed = self.monitor().roots[0].clone();
        let name = title(ctx, "临时", "共同说明");
        self.name_root(&seed, &name)?;
        let setup = self.wave(
            &[(None, seed_input(&name, intent))],
            model,
            &plan.tasks[0].effort,
            &mut |_, _| Ok(()),
        )?;
        let monitor = self.monitor();
        ensure!(
            monitor.turns.len() == 1 && monitor.turns[&setup[0]].text.trim() == "READY",
            "fork setup was not clean"
        );
        self.read_named_root(&seed, None, &name)?;
        for task in &plan.tasks[1..] {
            ensure!(
                self.open_root(ctx, task, Some(&seed), compact)? == model,
                "fork model changed"
            );
        }
        let roles = self.monitor().roots.clone();
        for (index, (thread, task)) in roles.iter().zip(&plan.tasks).enumerate() {
            self.role_workspace(ctx, thread, task)?;
            let name = title(ctx, "模块负责人", &task.id);
            self.name_root(thread, &name)?;
            self.read_named_root(thread, (index != 0).then_some(seed.as_str()), &name)?;
        }
        let monitor = self.monitor();
        ensure!(
            monitor.turns.len() == 1 && !monitor.trace.active(),
            "unexpected activity before fork dispatch"
        );
        monitor.dispatch = Dispatch::Shared {
            setup_turn: setup[0].1.clone(),
        };
        Ok(())
    }

    fn execute_group(
        &mut self,
        ctx: &Context,
        plan: &Plan,
        intent: &str,
        counts: &[usize],
        observe: &mut impl FnMut(usize, Checkpoint) -> Result<()>,
    ) -> Result<Vec<Delivery>> {
        self.initialize()?;
        let first = &plan.tasks[0];
        let compact = !plan.tasks.iter().any(|t| t.full_context);
        let model = self.open_root(ctx, first, None, compact)?;
        let orders = if single_role(plan, counts) {
            let seed = self.monitor().roots[0].clone();
            self.role_workspace(ctx, &seed, first)?;
            let name = title(ctx, "模块负责人", &first.id);
            self.name_root(&seed, &name)?;
            // A fresh thread may not be readable until its first message.
            // open_root checked thread/start. verify_and_archive checks the readback.
            let monitor = self.monitor();
            ensure!(
                monitor.turns.is_empty() && monitor.bound.is_empty() && !monitor.trace.active(),
                "unexpected activity before fork dispatch"
            );
            monitor.trace.start_single(&seed)?;
            monitor.dispatch = Dispatch::Single;
            vec![(Some(first.id.as_str()), single_input(&name, intent, first))]
        } else {
            self.prepare_shared(ctx, plan, intent, &model, compact)?;
            plan.tasks
                .iter()
                .zip(counts)
                .map(|(task, &count)| {
                    let input = json!([{"type":"text","text":task_prompt(task, count)}]);
                    (Some(task.id.as_str()), input)
                })
                .collect()
        };
        let keys = self.wave(&orders, &model, &first.effort, observe)?;
        self.verify_and_archive(ctx, plan, counts)?;
        let monitor = self.monitor();
        Ok(keys
            .iter()
            .map(|key| {
                let mut delivery = verified_delivery(&key.0, &monitor.turns[key].text);
                // Identity and all child turns have been verified before this point.
                if first.writable
                    && monitor.turns.iter().any(|((thread, _), turn)| {
                        monitor.trace.owned_by(thread, &key.0) && turn.patches.failure().is_some()
                    })
                {
                    delivery.blocked = true;
                    delivery.summary =
                        "fileChange 失败，未观察到同轮同路径的成功重试，已阻止交付。".into();
                }
                delivery
            })
            .collect())
    }

    fn interrupt(&mut self, (thread, turn): &Key) {
        self.sequence += 1;
        let _ = self.send(json!({"id":self.sequence,"method":"turn/interrupt",
            "params":{"threadId":thread,"turnId":turn}}));
    }

    fn cleanup_child<'a>(
        &mut self,
        ctx: &Context,
        roots: &'a [String],
        id: &str,
    ) -> Result<(Value, &'a str)> {
        ensure!(
            !id.eq_ignore_ascii_case(&ctx.session)
                && !roots.iter().any(|root| root.eq_ignore_ascii_case(id)),
            "unexpected fork child"
        );
        let view = self.read_thread(id)?;
        let (_, parent) = roots
            .iter()
            .enumerate()
            .find(|(index, root)| owned_child(&view, id, root, *index != 0))
            .context("unverified fork child")?;
        Ok((view, parent.as_str()))
    }

    // A failed start may have emitted notifications for an unbound thread.
    // Never interrupt by notification alone or by an unverified parent ID.
    fn cleanup(&mut self, ctx: &Context) {
        let monitor = self.monitor();
        let roots = monitor.roots.clone();
        let Some(seed) = roots.first() else { return };
        if monitor.archived.contains(seed) {
            return;
        }
        let running: Vec<_> = monitor
            .bound
            .iter()
            .filter(|key| !monitor.done(key))
            .cloned()
            .collect();
        for key in running {
            self.interrupt(&key);
        }
        let mut safe_to_cascade = true;
        for id in self.monitor().trace.children() {
            if self.monitor().archived.contains(&id) {
                continue;
            }
            let Ok((view, parent)) = self.cleanup_child(ctx, &roots, &id) else {
                safe_to_cascade = false;
                continue;
            };
            if view["status"]["type"] == "active" {
                let monitor = self.monitor();
                let keys: Vec<_> = monitor
                    .child_turns
                    .iter()
                    .filter(|(key, origin)| {
                        key.0 == id
                            && monitor
                                .bound
                                .iter()
                                .any(|(root, turn)| root == parent && turn == *origin)
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in keys {
                    self.interrupt(&key);
                }
            }
        }
        let now = Instant::now();
        let until = now
            + (self.deadline.saturating_duration_since(now) / 2).min(Duration::from_millis(750));
        while self.monitor().trace.active() && self.pump(until).is_ok() {}
        let children = self.monitor().trace.children();
        let mut persistent = Vec::new();
        for id in &children {
            if self.monitor().archived.contains(id) {
                continue;
            }
            let Ok((view, parent)) = self.cleanup_child(ctx, &roots, id) else {
                safe_to_cascade = false;
                continue;
            };
            // Ephemeral children need the same proof of ownership and idle
            // as persistent ones, even though only the latter are archived.
            if self.monitor().trace.identify(id, &view).is_err() {
                safe_to_cascade = false;
            } else if parent == seed.as_str() {
                persistent.push(id);
            }
        }
        if !safe_to_cascade || self.fork_observation_failed {
            return;
        }
        // Read the seed last. A failed dispatch can leave clean roots with
        // no role binding, or with just the common setup on the seed.
        for root in roots.iter().rev() {
            let Ok(view) = self.read_thread(root) else {
                return;
            };
            let parent = (root != seed).then_some(seed.as_str());
            if check_idle_root(&view, root, parent).is_err() {
                return;
            }
            let monitor = self.monitor();
            let role_bound = monitor.dispatch.role_bound(root, &monitor.bound);
            if role_bound && monitor.trace.identify(root, &view).is_err() {
                return;
            }
        }
        let monitor = self.monitor();
        if monitor.trace.children() != children
            || monitor
                .turns
                .keys()
                .any(|key| roots.contains(&key.0) && !monitor.bound.contains(key))
        {
            return;
        }
        persistent.push(seed);
        for id in persistent {
            if self.archive_one(id).is_err() {
                return;
            }
        }
    }
}

pub(crate) fn run(
    ctx: &Context,
    plan: &Plan,
    intent: &str,
    counts: &[usize],
    usage_file: &Path,
    mut observe: impl FnMut(usize, Checkpoint) -> Result<()>,
    publish: impl FnOnce(Vec<Delivery>) -> Result<()>,
) -> Result<()> {
    let trace = Trace::new(usage_file)?;
    let req = Request {
        cwd: ctx.root.clone(),
        write_dirs: Vec::new(),
        title: String::new(),
        prompt: String::new(),
        effort: plan.tasks[0].effort.clone(),
        timeout_secs: plan.timeout_secs,
        persistent: false,
        full_context: plan.tasks.iter().any(|t| t.full_context),
        writable: plan.tasks[0].writable,
    };
    let mut client = Client::start(&req, Arc::new(AtomicBool::new(false)))?;
    client.fork = Some(Monitor {
        trace,
        roots: Vec::new(),
        dispatch: Dispatch::Preparing,
        bound: HashSet::new(),
        turns: HashMap::new(),
        child_turns: HashMap::new(),
        archived: HashSet::new(),
        settings: HashMap::new(),
    });
    // Reserve a short bounded interval for interruptions inside the single
    // group deadline. Drop still closes the dedicated process on every path.
    let deadline = client.deadline;
    client.deadline -= Duration::from_millis((plan.timeout_secs * 100).min(2000));
    match client.execute_group(ctx, plan, intent, counts, &mut observe) {
        // The delivery is committed directly while the controller and host
        // are still alive, after all stop/identity/archive checks.
        Ok(deliveries) => publish(deliveries),
        Err(error) => {
            client.deadline = deadline.min(Instant::now() + Duration::from_secs(3));
            client.cleanup(ctx);
            Err(error)
        }
    }
}
