//! Sidebar teams bind by claim. Temporary forks bind only through the local controller.
mod dispatch;
pub(crate) mod forks;
mod ledger;
mod receipt;
#[cfg(test)]
mod tests;
mod watch;

use crate::{Context, bridge, jobs::Plan};
use anyhow::{Context as _, Result, bail, ensure};
pub(crate) use forks::rework_prompt;
pub(crate) use ledger::{History, recent, running_claims};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    task: String,
    thread_id: String,
}

// A stable key order keeps receipt hashes reproducible across ledger reloads.
// A missing file has an entry with no digest, distinct from an empty file.
type Baseline = std::collections::BTreeMap<String, Option<String>>;

// The plan and intent remain immutable, including across corrections and retries.
#[derive(Serialize, Deserialize)]
struct Team {
    run_id: String,
    owner: String,
    plan: Plan,
    intent: String,
    progress: Vec<Progress>,
    outcome: Option<Outcome>,
    // Preserve the v1 receipt digest for existing sidebar plans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fork: Option<forks::State>,
    // Only new managed write plans carry this private part of the snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baseline: Option<Baseline>,
}

#[derive(Serialize, Deserialize)]
enum Outcome {
    Accepted { evidence: String },
    Cancelled,
}

enum Slot {
    Available,
    WaitingDependencies,
    Full,
}

#[derive(Serialize, Deserialize)]
struct Progress {
    revision: u64,
    thread_id: Option<String>,
    corrections: Vec<String>,
    phase: Phase,
}

#[derive(Serialize, Deserialize)]
enum Phase {
    Pending,
    Issued {
        ticket_hash: [u8; 32],
    },
    Running,
    Reported {
        blocked: bool,
        summary: String,
        evidence: String,
    },
}

impl Phase {
    fn status(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Issued { .. } => "issued",
            Self::Running => "running",
            Self::Reported { blocked: true, .. } => "blocked",
            Self::Reported { blocked: false, .. } => "delivered",
        }
    }

    fn delivered(&self) -> bool {
        matches!(self, Self::Reported { blocked: false, .. })
    }
}

impl Team {
    fn new(owner: &str, plan: &Plan, intent: &str) -> Result<Self> {
        ensure!(!plan.tasks.is_empty(), "empty team");
        Ok(Self {
            run_id: Uuid::new_v4().to_string(),
            owner: owner.into(),
            plan: plan.clone(),
            intent: intent.into(),
            progress: plan
                .tasks
                .iter()
                .map(|_| Progress {
                    revision: 1,
                    thread_id: None,
                    corrections: Vec::new(),
                    phase: Phase::Pending,
                })
                .collect(),
            outcome: None,
            fork: None,
            baseline: None,
        })
    }

    fn terminal(&self) -> bool {
        self.outcome.is_some()
    }

    // Derive this from the immutable plan, keeping existing receipt digests valid.
    fn delivery(&self) -> &'static str {
        if self.plan.tasks.iter().any(|task| task.writable) {
            "implementation"
        } else {
            "research"
        }
    }

    fn completed(&self) -> usize {
        self.progress.iter().filter(|p| p.phase.delivered()).count()
    }

    fn ready(&self) -> bool {
        !self.terminal()
            && self.fork.as_ref().is_none_or(forks::State::stopped)
            && self.completed() == self.progress.len()
    }

    fn status(&self) -> &'static str {
        match self.outcome {
            Some(Outcome::Accepted { .. }) => "accepted",
            Some(Outcome::Cancelled) => "cancelled",
            None if self.ready() => "delivered",
            None => ["blocked", "running", "issued"]
                .into_iter()
                .find(|s| self.progress.iter().any(|p| p.phase.status() == *s))
                .unwrap_or("pending"),
        }
    }

    fn tasks(&self) -> Vec<Value> {
        self.plan
            .tasks
            .iter()
            .zip(&self.progress)
            .enumerate()
            .map(|(i, (task, p))| {
                let mut row = json!({
                    "id": task.id, "effort": task.effort,
                    "status": p.phase.status(), "revision": p.revision,
                    "depends_on": task.depends_on
                });
                if let Some(id) = &p.thread_id {
                    row["thread_id"] = json!(id);
                }
                if let Some(fork) = &self.fork {
                    row["subagents"] = json!(fork.counts.get(i));
                    if let Some(observation) = fork.observation(i) {
                        row["observation"] = json!(observation);
                    }
                }
                if let Phase::Reported {
                    summary, evidence, ..
                } = &p.phase
                {
                    row["summary"] = json!(summary);
                    row["evidence"] = json!(evidence);
                }
                row
            })
            .collect()
    }

    fn task_action(&self, i: usize) -> &'static str {
        if self.terminal() {
            return "none";
        }
        let p = &self.progress[i];
        match p.phase {
            Phase::Pending => match self.slot(i) {
                // An unknown dependency cannot be counted as delivered.
                Ok(Slot::WaitingDependencies) | Err(_) => "wait_dependencies",
                Ok(Slot::Full) => "wait_slot",
                Ok(Slot::Available) if p.thread_id.is_some() => "reclaim",
                Ok(Slot::Available) => "issue",
            },
            Phase::Issued { .. } => "wait_claim",
            Phase::Running if self.fork.is_some() => "wait",
            Phase::Running => "wait_report",
            Phase::Reported { blocked: true, .. } => "review_blocked",
            Phase::Reported { blocked: false, .. } => "none",
        }
    }

    fn next_action(&self, status: &str) -> &'static str {
        match status {
            "accepted" | "cancelled" => "none",
            "delivered" => "review",
            "blocked" => "review_blocked",
            _ if (0..self.progress.len())
                .any(|i| matches!(self.task_action(i), "issue" | "reclaim")) =>
            {
                "dispatch"
            }
            _ => "wait",
        }
    }

    fn tasks_with_actions(&self) -> Vec<Value> {
        let mut tasks = self.tasks();
        for (i, row) in tasks.iter_mut().enumerate() {
            row["next_action"] = json!(self.task_action(i));
        }
        tasks
    }

    fn view(&self) -> Value {
        let status = self.status();
        let mut view = json!({
            "route": "foremen", "run_id": self.run_id, "status": status,
            "delivery": self.delivery(),
            "ready_to_build": status == "delivered", "next_action": self.next_action(status),
            "tasks": self.tasks_with_actions()
        });
        if let Some(fork) = &self.fork {
            fork.annotate(&mut view);
        } else if matches!(self.outcome, Some(Outcome::Cancelled)) {
            view["notice"] = json!(
                "计划已取消，外部会话不会自动停止。请通知各模块负责人并确认全部停笔后再安排写入。"
            );
        }
        view
    }
}

pub fn create(
    ctx: &Context,
    plan: &Plan,
    intent: &str,
    dry_run: bool,
    launch: bool,
) -> Result<Value> {
    let mut team = Team::new(&ctx.session, plan, intent)?;
    if dry_run {
        return Ok(json!({
            "route":"foremen", "dry_run":true, "delivery":team.delivery(), "tasks":team.tasks()
        }));
    }
    if !launch {
        return Ok(ledger::create(ctx, team)?.view());
    }
    // Commit reservations and issued hashes together. A replay returns the
    // original run, so none of this candidate's invitations may escape.
    let run_id = team.run_id.clone();
    let first = team.dispatch()?;
    let saved = ledger::create(ctx, team)?;
    Ok(if saved.run_id == run_id {
        dispatch::with_titles(ctx, first)
    } else {
        saved.empty_dispatch()
    })
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Status {},
    Dispatch {},
    Watch {
        bindings: Vec<Binding>,
        #[serde(default)]
        until: watch::Until,
        #[serde(default)]
        timeout_ms: u64,
        cursor: Option<String>,
    },
    Receipt {
        bindings: Vec<Binding>,
    },
    Issue {
        task: String,
    },
    Claim {
        task: String,
        ticket: Option<String>,
    },
    Report {
        task: String,
        revision: u64,
        summary: String,
        evidence: String,
        #[serde(default)]
        blocked: bool,
    },
    Revise {
        task: String,
        correction: String,
    },
    Accept {
        evidence: String,
        proof: Option<String>,
    },
    Cancel {},
    Restart {},
}

impl Action {
    // Only gate public requests. Proof verification runs before acceptance.
    fn check_role(&self, is_manager: impl FnOnce() -> Result<bool>) -> Result<()> {
        let reason = match self {
            Self::Claim { .. } | Self::Report { .. } => "总管不能代替模块负责人认领或交付任务",
            Self::Accept { proof: None, .. } => {
                "总管验收须先获取 receipt，再提交 evidence 和 proof"
            }
            _ => return Ok(()),
        };
        ensure!(!is_manager()?, "{reason}");
        Ok(())
    }
}

pub fn call(ctx: &Context, mut args: Value) -> Result<Value> {
    let fields = args.as_object_mut().context("expected team arguments")?;
    let Some(Value::String(run_id)) = fields.remove("run_id") else {
        bail!("run_id is required");
    };
    let run_id = Uuid::parse_str(&run_id)
        .context("invalid run_id")?
        .to_string();
    ensure!(!fields.values().any(Value::is_null), "null team argument");
    // A serde struct can also deserialize from a positional array. Require
    // named fields for each host-supplied identity.
    if let Some(entries) = fields.get("bindings").and_then(Value::as_array) {
        ensure!(entries.iter().all(Value::is_object), "invalid bindings");
    }
    let mut team = ledger::load(ctx, &run_id)?;
    if team.fork.is_some() {
        ensure!(team.owner == ctx.session, "仅计划创建者可以执行此操作");
        if matches!(
            fields.get("action").and_then(Value::as_str),
            Some("watch" | "receipt")
        ) {
            fields.entry("bindings").or_insert_with(|| json!([]));
        }
    }
    // Do not echo untrusted arguments (especially claim tickets) into errors.
    let action: Action = serde_json::from_value(args)
        .map_err(|_| anyhow::anyhow!("invalid zerg_team action or arguments"))?;
    action.check_role(|| crate::role::is_manager(ctx))?;

    let session = &ctx.session;
    let action = match action {
        Action::Status {} => return team.apply(session, action),
        Action::Watch {
            bindings,
            until,
            timeout_ms,
            cursor,
        } => {
            if team.fork.is_some() {
                ensure!(
                    !matches!(until, watch::Until::Claimed),
                    "forks 无需认领，请等待 ready 或 change"
                );
            }
            return watch::get(ctx, team, &bindings, until, timeout_ms, cursor);
        }
        Action::Receipt { bindings } => {
            let mut reply = team.view();
            receipt::attach(ctx, &team, &bindings, &mut reply)?;
            return Ok(reply);
        }
        Action::Accept {
            evidence,
            proof: Some(proof),
        } => {
            return receipt::accept(ctx, &team, evidence, proof);
        }
        Action::Restart {} if team.fork.is_some() => {
            return forks::restart(ctx, &team);
        }
        Action::Cancel {} if team.fork.is_some() => {
            return ledger::update(ctx, &run_id, |current| forks::cancel(current, session));
        }
        Action::Accept { proof: None, .. } if team.fork.is_some() => {
            bail!("forks 须凭 receipt 的 proof 验收");
        }
        Action::Accept { proof: None, .. } if team.baseline.is_some() => {
            bail!("受管写计划须凭 receipt 的 proof 验收");
        }
        _ if team.fork.is_some() => bail!("forks 不支持手动派工、认领、交付或返工"),
        Action::Revise { .. } if team.baseline.is_some() => {
            // Reuse the state machine's exact dependency closure and stop checks.
            // Capture outside the write lock, then commit only against this snapshot.
            let original = serde_json::to_vec(&team)?;
            let revisions: Vec<_> = team.progress.iter().map(|p| p.revision).collect();
            let reply = team.apply(session, action)?;
            let refresh =
                receipt::capture(ctx, &team, |i| team.progress[i].revision != revisions[i])?;
            team.baseline
                .as_mut()
                .context("缺少写计划基线")?
                .extend(refresh);
            return ledger::update(ctx, &run_id, |current| {
                ensure!(
                    serde_json::to_vec(current)? == original,
                    "计划已变更，请重新发起返工"
                );
                *current = team;
                Ok(reply)
            });
        }
        other => other,
    };
    // File checks happen outside the write lock. Recheck all authorization and
    // state under the lock, including the revision if a concurrent report won.
    match &action {
        Action::Claim { task, ticket } => {
            let i = team.claimable(session, task, ticket.as_deref())?;
            let task = &team.plan.tasks[i];
            if task.writable {
                ensure!(
                    std::env::var("SWARM_ALLOW_WRITE").as_deref() == Ok("1"),
                    "workspace writes not enabled"
                );
                crate::scope::root(ctx, std::env::var_os("SWARM_WRITE_ROOT"))?;
                crate::scope::files(ctx, &task.resources)?;
            }
        }
        Action::Report {
            task,
            revision,
            summary,
            evidence,
            blocked,
        } => {
            let (i, replay) =
                team.reportable(session, task, *revision, *blocked, summary, evidence)?;
            if !replay {
                bridge::validate_delivery(ctx, &team.plan.tasks[i], *blocked, summary, evidence)?;
            }
        }
        _ => {}
    }
    let reply = ledger::update(ctx, &run_id, |team| {
        ensure!(team.fork.is_none(), "forks 不支持手工修改");
        team.apply(session, action)
    })?;
    Ok(dispatch::with_titles(ctx, reply))
}

fn digest(ticket: &str) -> [u8; 32] {
    Sha256::digest(ticket.as_bytes()).into()
}

impl Team {
    fn index(&self, task: &str) -> Result<usize> {
        self.plan
            .tasks
            .iter()
            .position(|t| t.id == task)
            .context("unknown task")
    }

    fn check_bindings(&self, bindings: &[Binding]) -> Result<()> {
        if self.fork.is_some() && bindings.is_empty() {
            // The controller commits the full verified mapping in one transaction.
            if self.progress.iter().all(|p| p.thread_id.is_none()) {
                ensure!(self.completed() == 0, "forks 缺少已核验的会话");
                return Ok(());
            }
            let internal = self
                .plan
                .tasks
                .iter()
                .zip(&self.progress)
                .map(|(t, p)| {
                    Ok(Binding {
                        task: t.id.clone(),
                        thread_id: p.thread_id.clone().context("forks 会话绑定不完整")?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            return self.check_mapping(&internal);
        }
        self.check_mapping(bindings)
    }

    fn check_mapping(&self, bindings: &[Binding]) -> Result<()> {
        // Until first claim only the host knows which thread received a ticket.
        // Keep requiring the same complete mapping after reports and revisions.
        let expected = self
            .progress
            .iter()
            .filter(|p| p.thread_id.is_some() || !matches!(p.phase, Phase::Pending))
            .count();
        ensure!(bindings.len() == expected, "bindings 须完整覆盖已派任务");
        let mut tasks = HashSet::new();
        let mut threads = HashSet::new();
        for binding in bindings {
            let id = binding.thread_id.as_str();
            let i = self.index(&binding.task)?;
            let p = &self.progress[i];
            ensure!(
                tasks.insert(i)
                    && threads.insert(id)
                    && id != self.owner
                    && !id.is_empty()
                    && id == id.trim()
                    && !matches!(id, "." | "..")
                    && !id.contains(['/', '\\'])
                    && !id.chars().any(char::is_control),
                "bindings 含重复或无效的任务或会话"
            );
            match &p.thread_id {
                Some(bound) => ensure!(bound == id, "bindings 与认领会话不符"),
                None => ensure!(
                    matches!(p.phase, Phase::Issued { .. }),
                    "bindings 含未派任务"
                ),
            }
        }
        Ok(())
    }

    fn slot(&self, i: usize) -> Result<Slot> {
        for dep in &self.plan.tasks[i].depends_on {
            if !self.progress[self.index(dep)?].phase.delivered() {
                return Ok(Slot::WaitingDependencies);
            }
        }
        // Ignore the current reservation. A manual reclaim needs a free slot.
        let busy = self
            .progress
            .iter()
            .enumerate()
            .filter(|(j, p)| *j != i && matches!(p.phase, Phase::Issued { .. } | Phase::Running))
            .count();
        Ok(if busy < self.plan.max_parallel {
            Slot::Available
        } else {
            Slot::Full
        })
    }

    fn check_slot(&self, i: usize) -> Result<()> {
        match self.slot(i)? {
            Slot::Available => Ok(()),
            Slot::WaitingDependencies => bail!("上游尚未全部交付"),
            Slot::Full => bail!("已达到 max_parallel 并发上限"),
        }
    }

    fn claimable(&self, session: &str, task: &str, ticket: Option<&str>) -> Result<usize> {
        ensure!(!self.terminal(), "计划已结束");
        ensure!(self.owner != session, "创建者不能认领任务");
        let i = self.index(task)?;
        let p = &self.progress[i];
        match (&p.phase, p.thread_id.as_deref(), ticket) {
            // A bound session can resume its exact running revision following a
            // lost response / restart. No new invitation or slot is consumed.
            (Phase::Running, Some(id), None) if id == session => return Ok(i),
            (Phase::Issued { ticket_hash }, None, Some(value)) if digest(value) == *ticket_hash => {
                ensure!(
                    !self
                        .progress
                        .iter()
                        .any(|p| p.thread_id.as_deref() == Some(session)),
                    "一个独立会话只能认领一项任务"
                );
            }
            // Manual reclaims use Pending. Dispatch also reserves a slot for
            // the original thread, which still claims without a ticket.
            (Phase::Pending | Phase::Issued { .. }, Some(id), None) if id == session => {}
            _ => bail!("认领失败，请检查会话、任务状态和一次性票据"),
        }
        self.check_slot(i)?;
        Ok(i)
    }

    fn reportable(
        &self,
        session: &str,
        task: &str,
        revision: u64,
        blocked: bool,
        summary: &str,
        evidence: &str,
    ) -> Result<(usize, bool)> {
        let i = self.index(task)?;
        let p = &self.progress[i];
        ensure!(
            p.thread_id.as_deref() == Some(session),
            "仅认领会话可以交付"
        );
        ensure!(revision == p.revision, "交付 revision 已失效");
        match &p.phase {
            Phase::Reported {
                blocked: old,
                summary: prior,
                evidence: proof,
            } => {
                ensure!(
                    *old == blocked && prior == summary && proof == evidence,
                    "本轮交付已经记录，不可覆盖；请主管发起返工"
                );
                // Identical receipt replay is read-only, also after acceptance.
                Ok((i, true))
            }
            Phase::Running => {
                ensure!(!self.terminal(), "计划已结束");
                Ok((i, false))
            }
            _ => bail!("任务未在执行"),
        }
    }

    fn revise(&mut self, task: &str, correction: String) -> Result<()> {
        ensure!(!correction.trim().is_empty(), "返工要求不能为空");
        let i = self.index(task)?;
        let affected = crate::plan::affected_tasks(&self.plan, task);
        for (t, p) in self.plan.tasks.iter().zip(&self.progress) {
            if affected.contains(t.id.as_str()) && matches!(p.phase, Phase::Running) {
                bail!(
                    "请先通知 {} 的原会话停笔并 report（未完成用 blocked=true），再返工并由原会话重新 claim",
                    t.id
                );
            }
        }
        self.progress[i].corrections.push(correction);
        for (t, p) in self.plan.tasks.iter().zip(&mut self.progress) {
            if affected.contains(t.id.as_str()) {
                p.revision += 1;
                // Discard tickets and reports, keep each thread and its own instructions.
                p.phase = Phase::Pending;
            }
        }
        Ok(())
    }

    fn issue(&mut self, task: &str) -> Result<Value> {
        let i = self.index(task)?;
        let p = &self.progress[i];
        ensure!(
            matches!(p.phase, Phase::Pending),
            "该任务已有票据或已认领，不能重复签发"
        );
        ensure!(
            p.thread_id.is_none(),
            "请原模块负责人在原会话重新 claim，无需票据"
        );
        self.check_slot(i)?;
        let (ticket, prompt) = self.reserve_invitation(i);
        Ok(json!({
            "run_id": self.run_id, "task": task, "revision": self.progress[i].revision,
            "status": "issued", "ticket": ticket, "prompt": prompt
        }))
    }

    // Both admission paths have selected an unbound pending task with a free slot.
    fn reserve_invitation(&mut self, i: usize) -> (String, String) {
        let task = &self.plan.tasks[i].id;
        let ticket = format!("{}{}", bridge::TICKET_PREFIX, Uuid::new_v4());
        let prompt = bridge::invitation(&self.run_id, task, &ticket);
        self.progress[i].phase = Phase::Issued {
            ticket_hash: digest(&ticket),
        };
        (ticket, prompt)
    }

    // Both callers verify ownership under the ledger lock before recording acceptance.
    fn record_acceptance(&mut self, mut evidence: String, proof: Option<&str>) -> Result<()> {
        ensure!(self.ready(), "须等全部任务交付后再统一验收");
        ensure!(
            !evidence.trim().is_empty() && evidence.len() <= bridge::BRIEF_BYTES,
            "验收证据须为 1..600 字节"
        );
        // Preserve the full caller allowance and the original ledger format.
        if let Some(proof) = proof {
            evidence.push_str("\nproof=");
            evidence.push_str(proof);
        }
        self.outcome = Some(Outcome::Accepted { evidence });
        Ok(())
    }

    fn apply(&mut self, session: &str, action: Action) -> Result<Value> {
        if !matches!(action, Action::Claim { .. } | Action::Report { .. }) {
            ensure!(session == self.owner, "仅计划创建者可以执行此操作");
            ensure!(
                !self.terminal() || matches!(action, Action::Status {}),
                "计划已结束"
            );
        }
        match action {
            Action::Status {} => {}
            Action::Dispatch {} => return self.dispatch(),
            Action::Issue { task } => return self.issue(&task),
            Action::Claim { task, ticket } => {
                let i = self.claimable(session, &task, ticket.as_deref())?;
                let p = &mut self.progress[i];
                p.thread_id = Some(session.to_owned());
                p.phase = Phase::Running;
                let assignment = bridge::assignment(
                    &self.intent,
                    &self.plan.tasks[i],
                    &p.corrections,
                    p.revision,
                );
                return Ok(json!({
                    "run_id": self.run_id, "task": task, "revision": p.revision,
                    "status": "running", "assignment": assignment
                }));
            }
            Action::Report {
                task,
                revision,
                summary,
                evidence,
                blocked,
            } => {
                let (i, replay) =
                    self.reportable(session, &task, revision, blocked, &summary, &evidence)?;
                if replay {
                    return Ok(json!({
                        "run_id": self.run_id, "task": task, "revision": revision,
                        "status": self.progress[i].phase.status()
                    }));
                }
                let phase = Phase::Reported {
                    blocked,
                    summary,
                    evidence,
                };
                let status = phase.status();
                self.progress[i].phase = phase;
                return Ok(json!({
                    "run_id": self.run_id, "task": task, "revision": revision, "status": status
                }));
            }
            Action::Revise { task, correction } => self.revise(&task, correction)?,
            Action::Watch { .. }
            | Action::Restart {}
            | Action::Receipt { .. }
            | Action::Accept { proof: Some(_), .. } => {
                bail!("操作须经专用核验入口");
            }
            Action::Accept {
                evidence,
                proof: None,
            } => self.record_acceptance(evidence, None)?,
            Action::Cancel {} => self.outcome = Some(Outcome::Cancelled),
        }
        Ok(self.view())
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;

    fn binding(task: &str, thread_id: &str) -> Binding {
        Binding {
            task: task.into(),
            thread_id: thread_id.into(),
        }
    }

    #[test]
    fn manager_cannot_claim_report_or_bypass_receipt() -> Result<()> {
        for args in [
            json!({"action":"claim","task":"a","ticket":"private"}),
            json!({"action":"claim","task":"a"}),
            json!({"action":"report","task":"a","revision":1,"summary":"done","evidence":"a.rs"}),
            json!({"action":"accept","evidence":"checked"}),
        ] {
            let action: Action = serde_json::from_value(args)?;
            action.check_role(|| Ok(false))?;
            let denied = action.check_role(|| Ok(true)).unwrap_err();
            assert!(!denied.to_string().contains("private"));
            assert!(action.check_role(|| bail!("unknown role")).is_err());
        }
        for args in [
            json!({"action":"revise","task":"a","correction":"again"}),
            json!({"action":"accept","evidence":"checked","proof":"0".repeat(64)}),
        ] {
            let action: Action = serde_json::from_value(args)?;
            action.check_role(|| Ok(true))?;
        }
        Ok(())
    }

    #[test]
    fn bindings_cover_every_invitation_and_survive_revisions() -> Result<()> {
        let plan = serde_json::from_value(json!({"tasks":[
            {"id":"a","prompt":"first"}, {"id":"b","prompt":"second"},
            {"id":"c","prompt":"later","depends_on":["a"]}
        ]}))?;
        let mut team = Team::new("owner", &plan, "intent")?;
        team.check_bindings(&[])?;
        let ticket = team.issue("a")?["ticket"].as_str().unwrap().to_owned();
        team.issue("b")?;
        let valid = [binding("b", "two"), binding("a", "one")];
        team.check_bindings(&valid)?;
        assert!(team.check_bindings(&valid[..1]).is_err());
        for other in [
            binding("a", "two"),
            binding("b", "one"),
            binding("c", "one"),
            binding("unknown", "one"),
            binding("a", "owner"),
            binding("a", " "),
        ] {
            assert!(team.check_bindings(&[binding("b", "two"), other]).is_err());
        }
        team.apply(
            "one",
            Action::Claim {
                task: "a".into(),
                ticket: Some(ticket),
            },
        )?;
        team.check_bindings(&valid)?;
        let wrong = [binding("b", "two"), binding("a", "private-mismatch")];
        let error = team.check_bindings(&wrong).unwrap_err();
        assert!(!error.to_string().contains("private-mismatch"));
        team.apply(
            "one",
            Action::Report {
                task: "a".into(),
                revision: 1,
                summary: "done".into(),
                evidence: "source".into(),
                blocked: false,
            },
        )?;
        team.revise("a", "again".into())?;
        team.check_bindings(&valid)?;
        assert!(team.check_bindings(&valid[..1]).is_err());
        assert!(team.check_bindings(&wrong).is_err());
        Ok(())
    }

    #[test]
    fn bindings_are_required_and_proof_cannot_skip_receipt_verification() -> Result<()> {
        for args in [
            json!({"action":"watch"}),
            json!({"action":"receipt"}),
            json!({"action":"watch","bindings":[{"task":"a","thread_id":"one","extra":true}]}),
        ] {
            assert!(serde_json::from_value::<Action>(args).is_err());
        }
        let watch: Action = serde_json::from_value(json!({"action":"watch","bindings":[]}))?;
        assert!(matches!(
            watch,
            Action::Watch {
                until: watch::Until::Ready,
                timeout_ms: 0,
                cursor: None,
                ..
            }
        ));
        let plan = serde_json::from_value(json!({"tasks":[{"id":"a","prompt":"check"}]}))?;
        let mut team = Team::new("owner", &plan, "intent")?;
        team.progress[0].phase = Phase::Reported {
            blocked: false,
            summary: "done".into(),
            evidence: "source".into(),
        };
        assert!(team.check_bindings(&[]).is_err());
        assert!(team.check_bindings(&[binding("a", "one")]).is_err());
        team.progress[0].thread_id = Some("one".into());
        let action = serde_json::from_value(json!({
            "action":"accept", "evidence":"build passed", "proof":"0".repeat(64)
        }))?;
        assert!(team.apply("owner", action).is_err());
        assert!(team.ready());
        team.apply(
            "owner",
            Action::Accept {
                evidence: "build passed".into(),
                proof: None,
            },
        )?;
        assert_eq!(team.status(), "accepted");
        Ok(())
    }
}
