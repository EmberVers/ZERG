//! Evidence from a dedicated fork host. RPC replies can trail the notifications
//! for the very turn they bind. Only a shared setup gives the seed two turns.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};

#[derive(Default)]
struct Turn {
    root: Option<String>, // Only turn/started proves the root.
    completed: Option<bool>,
    measured: bool,
}

#[derive(Default)]
struct Thread {
    turns: BTreeMap<String, Turn>,
    active: bool,
    settings: Option<(String, String)>,
    // Set only by an idle thread/read. A role owns itself and its direct children.
    owner: Option<String>,
    archived: bool,
}

struct Role {
    turn: String,
    task: String,
    parent: Option<String>,
    model: String,
    effort: String,
}

enum Launch {
    Pending,
    Single(String),
    Setup { seed: String, turn: String },
}

impl Launch {
    fn seed(&self) -> Option<&str> {
        match self {
            Self::Pending => None,
            Self::Single(seed) | Self::Setup { seed, .. } => Some(seed),
        }
    }

    fn is_setup(&self, thread: &str, key: &str) -> bool {
        matches!(self, Self::Setup { seed, turn } if seed == thread && turn == key)
    }
}

pub(super) struct Trace {
    file: File,
    launch: Launch,
    roles: BTreeMap<String, Role>,
    threads: BTreeMap<String, Thread>,
}

// The trace is an allowlist, including for failures. Never serialize an RPC
// object, a message, or a server-supplied error into the ledger.
fn label(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.len() <= 128
            && !s.contains(crate::bridge::TICKET_PREFIX)
            && s.chars()
                .all(|c| c.is_alphanumeric() || "_.-/:".contains(c)),
        "invalid fork metadata"
    );
    Ok(s)
}

fn id(v: &Value) -> Result<&str> {
    label(v.as_str().context("missing fork identifier")?)
}

fn usage_row(turn: &str, usage: &Value) -> Result<Value> {
    // Cumulative totals include inherited history. Even equal last samples
    // represent separate requests, so emit one row per notification.
    let number = |key: &str| {
        usage["last"][key]
            .as_u64()
            .context("invalid fork last usage")
    };
    let input = number("inputTokens")?;
    let cached = number("cachedInputTokens")?;
    let output = number("outputTokens")?;
    let total = number("totalTokens")?;
    let window = usage["modelContextWindow"]
        .as_u64()
        .context("missing context window")?;
    ensure!(
        window > 0 && cached <= input && total > 0 && input.checked_add(output) == Some(total),
        "inconsistent fork usage"
    );
    Ok(json!({
        "turn":turn, "modelContextWindow":window,
        "last":{"inputTokens":input,"cachedInputTokens":cached,"outputTokens":output,"totalTokens":total}
    }))
}

impl Trace {
    pub(super) fn new(path: &Path) -> Result<Self> {
        Ok(Self {
            file: File::create_new(path)?,
            launch: Launch::Pending,
            roles: BTreeMap::new(),
            threads: BTreeMap::new(),
        })
    }

    fn record(&mut self, event: &str, thread: &str, mut row: Value) -> Result<()> {
        row["at_ms"] = json!(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis());
        row["event"] = json!(event);
        row["thread"] = json!(thread);
        let mut line = serde_json::to_vec(&row)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        Ok(())
    }

    pub(super) fn observe(&mut self, method: &str, p: &Value) -> Result<()> {
        let thread = match method {
            "thread/started" => id(&p["thread"]["id"])?,
            "turn/started"
            | "turn/completed"
            | "item/started"
            | "item/completed"
            | "thread/tokenUsage/updated"
            | "thread/status/changed"
            | "thread/settings/updated" => id(&p["threadId"])?,
            _ if p["threadId"].is_string() => id(&p["threadId"])?,
            _ => return Ok(()),
        };
        let state = self.threads.entry(thread.to_owned()).or_default();
        let turn = &p["turn"];
        let key = match method {
            "thread/status/changed" => {
                state.active = p["status"]["type"] == "active";
                if state.active {
                    state.owner = None;
                }
                return Ok(());
            }
            "thread/settings/updated" => {
                let settings = &p["threadSettings"];
                if let (Some(model), Some(effort)) =
                    (settings["model"].as_str(), settings["effort"].as_str())
                {
                    state.owner = None;
                    state.settings = Some((label(model)?.into(), label(effort)?.into()));
                }
                return Ok(());
            }
            "turn/started" | "turn/completed" => id(&turn["id"])?,
            "thread/tokenUsage/updated" => id(&p["turnId"])?,
            "item/started" | "item/completed" => {
                // Even if a lifecycle notification is lost, an item in a new
                // turn must not be certified by a previous idle read.
                let key = id(&p["turnId"])?;
                if !state.turns.contains_key(key) {
                    state.owner = None;
                    state.turns.insert(key.into(), Turn::default());
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        ensure!(!state.archived, "activity after fork archive");
        let seen = state.turns.entry(key.to_owned()).or_default();
        match method {
            "turn/started" => {
                let root = id(&turn["rootTurnId"])?;
                ensure!(
                    seen.root.is_none() && seen.completed.is_none(),
                    "unexpected fork turn start"
                );
                seen.root = Some(root.into());
                state.owner = None;
                self.record("started", thread, json!({"turn":key,"rootTurnId":root}))
            }
            "turn/completed" => {
                ensure!(seen.completed.is_none(), "duplicate fork completion");
                if let Some(root) = turn["rootTurnId"].as_str() {
                    ensure!(seen.root.as_deref() == Some(root), "changed fork turn root");
                }
                let ok = turn["status"] == "completed" && turn["error"].is_null();
                seen.completed = Some(ok);
                self.record("ended", thread, json!({"turn":key,"completed":ok}))
            }
            _ => {
                let row = usage_row(key, &p["tokenUsage"])?;
                seen.measured = true;
                self.record("usage", thread, row)
            }
        }
    }

    // Register before turn/start. Never infer a single role from a missing
    // setup reply, or let earlier activity become part of the private turn.
    pub(super) fn start_single(&mut self, thread: &str) -> Result<()> {
        label(thread)?;
        ensure!(
            matches!(self.launch, Launch::Pending)
                && self.roles.is_empty()
                && self.threads.iter().all(|(id, state)| {
                    id == thread && !state.active && !state.archived && state.turns.is_empty()
                }),
            "unexpected single fork launch"
        );
        self.launch = Launch::Single(thread.into());
        Ok(())
    }

    pub(super) fn bind(
        &mut self,
        thread: &str,
        turn: &str,
        task: Option<&str>,
        parent: Option<&str>,
        model: &str,
        effort: &str,
    ) -> Result<()> {
        for s in [thread, turn, model, effort] {
            label(s)?;
        }
        if let Some(task) = task {
            label(task)?;
            match &self.launch {
                Launch::Pending => anyhow::bail!("missing fork setup"),
                Launch::Single(seed) => ensure!(
                    thread == seed && parent.is_none() && self.roles.is_empty(),
                    "unexpected single fork binding"
                ),
                Launch::Setup { seed, turn: setup } => ensure!(
                    parent == (thread != seed).then_some(seed.as_str()) && turn != setup,
                    "unexpected fork role binding"
                ),
            }
            ensure!(
                !self.roles.contains_key(thread)
                    && self
                        .roles
                        .values()
                        .all(|r| r.turn != turn && r.task != task),
                "unexpected fork role binding"
            );
            self.roles.insert(
                thread.into(),
                Role {
                    turn: turn.into(),
                    task: task.into(),
                    parent: parent.map(str::to_owned),
                    model: model.into(),
                    effort: effort.into(),
                },
            );
        } else {
            ensure!(
                matches!(self.launch, Launch::Pending) && parent.is_none(),
                "unexpected fork setup"
            );
            self.launch = Launch::Setup {
                seed: thread.into(),
                turn: turn.into(),
            };
        }
        let state = self.threads.entry(thread.into()).or_default();
        state.owner = None;
        state.turns.entry(turn.into()).or_default();
        self.record(
            "bound",
            thread,
            json!({
                "turn":turn,"task":task,"parent":parent,"model":model,"effort":effort,
                "ephemeral":parent.is_some()
            }),
        )
    }

    pub(super) fn children(&self) -> Vec<String> {
        // An unacknowledged turn/start may have already emitted its own root
        // turn. Never offer that thread to the child cleanup path.
        self.threads
            .iter()
            .filter(|(id, state)| {
                !self.roles.contains_key(*id)
                    && self.launch.seed() != Some(id.as_str())
                    && state
                        .turns
                        .iter()
                        .any(|(key, t)| t.root.as_ref().is_some_and(|r| r != key))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(super) fn active(&self) -> bool {
        self.threads
            .values()
            .any(|s| s.active || s.turns.values().any(|t| t.completed.is_none()))
    }

    // Even a direct child's archive can cascade. Check every observed thread,
    // including those with only a status, an item or a completion. The caller
    // validated roots at creation and rechecks that they are idle.
    pub(super) fn can_archive(&self, roots: &[String], target: &str) -> bool {
        let Some(seed) = roots.first() else {
            return false;
        };
        if self.active() || self.launch.seed().is_some_and(|id| id != seed) {
            return false;
        }
        let archiving_seed = target == seed.as_str();
        if matches!(self.launch, Launch::Single(_)) && (!archiving_seed || roots.len() != 1) {
            return false;
        }
        if !archiving_seed
            && self
                .threads
                .get(target)
                .is_none_or(|state| state.archived || state.owner.as_ref() != Some(seed))
        {
            return false;
        }
        self.threads.iter().all(|(thread, state)| {
            if roots.contains(thread) {
                // Creation or setup can fail before a role exists. Only the
                // bound setup and role turns are safe on an owned root.
                let role = self.roles.get(thread);
                return !state.archived
                    && state.owner.as_ref() == role.map(|_| thread)
                    && state.turns.iter().all(|(key, turn)| {
                        turn.root.as_ref() == Some(key)
                            && (role.is_some_and(|r| &r.turn == key)
                                || self.launch.is_setup(thread, key))
                    });
            }
            let Some(owner) = &state.owner else {
                return false;
            };
            roots.contains(owner)
                && (!archiving_seed || owner != seed || state.archived)
                && self.roles.get(owner).is_some_and(|role| {
                    state
                        .turns
                        .values()
                        .all(|turn| turn.root.as_ref() == Some(&role.turn))
                })
        })
    }

    pub(super) fn identify(&mut self, thread: &str, view: &Value) -> Result<()> {
        let state = self
            .threads
            .get_mut(thread)
            .context("unobserved fork thread")?;
        state.owner = None;
        ensure!(
            view["id"] == thread
                && view["status"]["type"] == "idle"
                && !state.active
                && !state.turns.is_empty()
                && state.turns.values().all(|t| t.completed.is_some()),
            "fork thread is not confirmed idle"
        );
        let (owner, role, parent) = if let Some(role) = self.roles.get(thread) {
            // thread/fork validated the seed before bind. A later thread/read
            // can explicitly clear forkedFromId on an ephemeral role.
            let cleared_origin =
                role.parent.is_some() && view.get("forkedFromId").is_some_and(Value::is_null);
            ensure!(
                view["parentThreadId"].is_null()
                    && view["source"]["subAgent"].is_null()
                    && (cleared_origin || view["forkedFromId"] == json!(role.parent)),
                "fork role origin mismatch"
            );
            (thread, role, role.parent.as_deref())
        } else {
            ensure!(
                !matches!(self.launch, Launch::Single(_)),
                "unexpected single fork child"
            );
            let parent = id(&view["parentThreadId"])?;
            let role = self.roles.get(parent).context("unknown fork parent")?;
            let spawn = &view["source"]["subAgent"]["thread_spawn"];
            ensure!(
                spawn["parent_thread_id"] == parent
                    && spawn["depth"] == 1
                    && view["forkedFromId"].is_null()
                    && state
                        .turns
                        .iter()
                        .all(|(k, t)| { k != &role.turn && t.root.as_ref() == Some(&role.turn) }),
                "fork child origin mismatch"
            );
            (parent, role, Some(parent))
        };
        let ephemeral = role.parent.is_some();
        ensure!(view["ephemeral"] == ephemeral, "fork persistence mismatch");
        // A thread's defaults can differ from a turn's explicit settings.
        // Preserve the readback separately from the requested role settings.
        if let Some((model, effort)) = &state.settings {
            ensure!(
                model == &role.model && effort == &role.effort,
                "fork settings mismatch"
            );
        }
        let read_model = view["model"].as_str().map(label).transpose()?;
        let read_effort = view["reasoningEffort"].as_str().map(label).transpose()?;
        state.owner = Some(owner.to_owned());
        let row = json!({
            "task":role.task,"parent":parent,"model":role.model,"effort":role.effort,
            "readModel":read_model,"readEffort":read_effort,"settingsObserved":state.settings.is_some(),
            "ephemeral":ephemeral,"idle":true
        });
        self.record("identity", thread, row)
    }

    pub(super) fn verify(&self, expected: &[(String, usize)]) -> Result<()> {
        let seed = self.launch.seed().context("missing fork setup")?;
        if matches!(self.launch, Launch::Single(_)) {
            ensure!(
                matches!(expected, [(id, 0)] if id == seed) && self.threads.len() == 1,
                "single fork plan mismatch"
            );
        }
        ensure!(
            !self.active() && self.roles.contains_key(seed),
            "incomplete fork roles"
        );
        let mut remaining: BTreeMap<_, _> = expected.iter().cloned().collect();
        ensure!(
            remaining.len() == expected.len()
                && remaining.keys().eq(self.roles.keys())
                && remaining.values().all(|&n| n <= 3),
            "fork plan mismatch"
        );
        for (thread, state) in &self.threads {
            let owner = state.owner.as_ref().context("unverified fork identity")?;
            if owner != thread {
                let count = remaining.get_mut(owner).context("unknown fork owner")?;
                *count = count.checked_sub(1).context("too many fork children")?;
            }
            for (key, t) in &state.turns {
                ensure!(
                    t.root.is_some() && t.completed == Some(true) && t.measured,
                    "missing fork start, completion or usage"
                );
                if let Some(role) = self.roles.get(thread) {
                    ensure!(
                        (key == &role.turn || self.launch.is_setup(thread, key))
                            && t.root.as_ref() == Some(key),
                        "unexpected fork root turn"
                    );
                }
            }
        }
        ensure!(remaining.values().all(|&n| n == 0), "missing fork children");
        Ok(())
    }

    pub(super) fn owned_by(&self, thread: &str, role: &str) -> bool {
        self.threads.get(thread).and_then(|s| s.owner.as_deref()) == Some(role)
    }

    pub(super) fn archived(&mut self, thread: &str) -> Result<()> {
        if let Launch::Single(seed) = &self.launch {
            ensure!(
                self.can_archive(std::slice::from_ref(seed), thread),
                "unexpected single fork archive"
            );
        }
        let state = self
            .threads
            .get_mut(thread)
            .context("unobserved fork archive")?;
        let owner = state.owner.as_ref().context("unverified fork archive")?;
        ensure!(
            !state.archived && self.launch.seed() == Some(owner.as_str()),
            "unexpected fork archive"
        );
        state.archived = true;
        self.record("archived", thread, json!({}))
    }
}

#[cfg(test)]
#[path = "trace_tests.rs"]
mod tests;

#[cfg(test)]
mod archive_tests {
    use super::*;

    fn fresh() -> Result<Trace> {
        let dir = std::env::current_exe()?.with_file_name("zerg-trace-tests");
        std::fs::create_dir_all(&dir)?;
        Trace::new(&dir.join(format!("{}.jsonl", uuid::Uuid::new_v4())))
    }

    fn finished(t: &mut Trace, thread: &str, turn: &str, root: &str) -> Result<()> {
        let mut event = json!({"threadId":thread,"turn":{"id":turn,"rootTurnId":root}});
        t.observe("turn/started", &event)?;
        event["turn"]["status"] = json!("completed");
        t.observe("turn/completed", &event)
    }

    #[test]
    fn only_clean_created_roots_and_bound_setup_can_precede_dispatch() -> Result<()> {
        let mut t = fresh()?;
        let roots = ["seed".to_owned(), "fork".to_owned()];
        assert!(!t.can_archive(&[], "seed"));
        assert!(t.can_archive(&roots[..1], "seed"));
        assert!(!t.can_archive(&roots[..1], "unknown"));
        t.bind("seed", "setup", None, None, "model", "high")?;
        assert!(!t.can_archive(&roots[..1], "seed"));
        finished(&mut t, "seed", "setup", "setup")?;
        t.observe("thread/started", &json!({"thread":{"id":"fork"}}))?;
        assert!(t.can_archive(&roots, "seed"));
        assert!(!t.can_archive(&roots, "fork"));
        assert!(!t.can_archive(&roots[1..], "fork"));
        assert!(!t.can_archive(&roots[..1], "seed"));
        finished(&mut t, "fork", "unbound", "unbound")?;
        assert!(t.children().is_empty());
        assert!(!t.can_archive(&roots, "seed"));
        Ok(())
    }

    #[test]
    fn unclassified_notifications_block_cascade_even_without_a_child_start() -> Result<()> {
        let mut t = fresh()?;
        for method in ["item/started", "item/completed"] {
            assert!(t.observe(method, &json!({"turnId":"a"})).is_err());
        }
        for (method, event) in [
            ("thread/started", json!({"thread":{"id":"unknown"}})),
            ("thread/name/updated", json!({"threadId":"unknown"})),
            (
                "thread/status/changed",
                json!({"threadId":"unknown","status":{"type":"idle"}}),
            ),
            ("item/completed", json!({"threadId":"unknown","turnId":"a"})),
            (
                "turn/completed",
                json!({"threadId":"unknown","turn":{"id":"a","status":"completed"}}),
            ),
        ] {
            let mut t = fresh()?;
            t.observe(method, &event)?;
            assert!(t.children().is_empty());
            assert!(!t.can_archive(&["seed".into()], "seed"), "{method}");
        }
        Ok(())
    }

    fn dispatched() -> Result<(Trace, [String; 2])> {
        let mut t = fresh()?;
        let roots = ["seed".to_owned(), "fork".to_owned()];
        t.bind("seed", "setup", None, None, "model", "high")?;
        finished(&mut t, "seed", "setup", "setup")?;
        for (id, turn, parent) in [("seed", "left", None), ("fork", "right", Some("seed"))] {
            t.bind(id, turn, Some(id), parent, "model", "high")?;
            finished(&mut t, id, turn, turn)?;
            assert!(!t.can_archive(&roots, "seed"));
            t.identify(
                id,
                &json!({"id":id,"status":{"type":"idle"},
                    "ephemeral":parent.is_some(),"forkedFromId":parent}),
            )?;
        }
        assert!(t.can_archive(&roots, "seed"));
        assert!(!t.can_archive(&roots, "fork"));
        Ok((t, roots))
    }

    fn child(id: &str, parent: &str) -> Value {
        json!({"id":id,"parentThreadId":parent,"status":{"type":"idle"},
            "ephemeral":parent == "fork",
            "source":{"subAgent":{"thread_spawn":{"parent_thread_id":parent,"depth":1}}}})
    }

    #[test]
    fn direct_roles_still_require_usage_identity_and_exact_child_counts() -> Result<()> {
        let (mut t, roots) = dispatched()?;
        let direct = [("seed".into(), 0), ("fork".into(), 0)];
        let mixed = [("seed".into(), 0), ("fork".into(), 1)];
        let usage = |thread: &str, turn: &str| {
            json!({"threadId":thread,"turnId":turn,"tokenUsage":{"modelContextWindow":100,
                "last":{"inputTokens":1,"cachedInputTokens":0,"outputTokens":1,"totalTokens":2}}})
        };
        assert!(t.verify(&direct).is_err());
        for (thread, turn) in [("seed", "setup"), ("seed", "left"), ("fork", "right")] {
            t.observe("thread/tokenUsage/updated", &usage(thread, turn))?;
        }
        t.verify(&direct)?;
        assert!(t.verify(&mixed).is_err());
        finished(&mut t, "two", "b", "right")?;
        t.observe("thread/tokenUsage/updated", &usage("two", "b"))?;
        assert!(t.verify(&mixed).is_err());
        assert!(!t.can_archive(&roots, "seed"));
        t.identify("two", &child("two", "fork"))?;
        assert!(t.verify(&direct).is_err());
        t.verify(&mixed)?;
        assert!(t.can_archive(&roots, "seed"));
        Ok(())
    }

    #[test]
    fn unknown_descendants_block_even_a_verified_child_archive() -> Result<()> {
        let (mut t, roots) = dispatched()?;
        finished(&mut t, "one", "a", "left")?;
        t.identify("one", &child("one", "seed"))?;
        assert!(t.can_archive(&roots, "one"));
        t.observe("thread/started", &json!({"thread":child("unknown", "one")}))?;
        assert!(!t.can_archive(&roots, "one"));
        finished(&mut t, "unknown", "nested", "left")?;
        let mut nested = child("unknown", "one");
        nested["source"]["subAgent"]["thread_spawn"]["depth"] = json!(2);
        assert!(t.identify("unknown", &nested).is_err());
        for id in ["seed", "one", "unknown"] {
            assert!(!t.can_archive(&roots, id));
        }
        Ok(())
    }

    #[test]
    fn cascade_requires_idle_identities_and_persistent_child_archives() -> Result<()> {
        let (mut t, roots) = dispatched()?;
        finished(&mut t, "one", "a", "left")?;
        assert!(!t.can_archive(&roots, "one"));
        t.identify("one", &child("one", "seed"))?;
        assert!(!t.can_archive(&roots, "seed"));
        assert!(t.can_archive(&roots, "one"));
        finished(&mut t, "two", "b", "right")?;
        assert!(!t.can_archive(&roots, "one"));
        let view = child("two", "fork");
        t.identify("two", &view)?;
        assert!(!t.can_archive(&roots, "two"));
        assert!(t.can_archive(&roots, "one"));
        for status in ["active", "idle"] {
            t.observe(
                "thread/status/changed",
                &json!({"threadId":"two","status":{"type":status}}),
            )?;
            assert!(!t.can_archive(&roots, "one"));
        }
        t.identify("two", &view)?;
        finished(&mut t, "three", "c", "left")?;
        t.identify("three", &child("three", "seed"))?;
        assert!(t.can_archive(&roots, "one"));
        t.archived("one")?;
        assert!(!t.can_archive(&roots, "one"));
        assert!(!t.can_archive(&roots, "seed"));
        assert!(t.can_archive(&roots, "three"));
        t.archived("three")?;
        assert!(t.can_archive(&roots, "seed"));
        t.observe(
            "turn/completed",
            &json!({"threadId":"two","turn":{"id":"late","status":"completed"}}),
        )?;
        assert!(!t.can_archive(&roots, "seed"));
        Ok(())
    }
}
