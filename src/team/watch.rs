//! Owner-only polling of committed team snapshots. Never hold a lock across a wait.
use super::{Binding, Phase, Team, ledger};
use crate::Context;
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Until {
    #[default]
    Ready,
    Claimed,
    Change,
}

struct Watch<'a> {
    owner: &'a str,
    bindings: &'a [Binding],
    until: Until,
    baseline: Option<String>,
}

pub(super) fn get(
    ctx: &Context,
    mut team: Team,
    bindings: &[Binding],
    until: Until,
    timeout_ms: u64,
    cursor: Option<String>,
) -> Result<Value> {
    ensure!(timeout_ms <= 60_000, "timeout_ms 须在 0..60000 之间");
    if let Some(s) = &cursor {
        ensure!(
            matches!(until, Until::Change)
                && s.len() == 32
                && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "cursor 仅可用于 until=change，请传入上次返回的游标"
        );
    }
    let mut watch = Watch {
        owner: &ctx.session,
        bindings,
        until,
        baseline: cursor,
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Some(mut reply) = watch.observe(&team, Instant::now() >= deadline)? {
            // Reuse the same owner, snapshot and file checks as an explicit receipt.
            // Incomplete evidence must not turn an ordinary watch into a lost reply.
            if matches!(watch.until, Until::Ready)
                && reply["status"] == "delivered"
                && (team.fork.is_none() || reply["stopped"] == true)
            {
                let _ = super::receipt::attach(ctx, &team, bindings, &mut reply);
            }
            return Ok(reply);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(125)));
        team = ledger::load(ctx, &team.run_id)?;
    }
}

// Only public state is relevant. In particular, never hash a ticket or task text.
fn fingerprint(team: &Team, status: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(team.run_id.as_bytes());
    hash.update(status.as_bytes());
    for p in &team.progress {
        hash.update(p.revision.to_le_bytes());
        hash.update(p.phase.status().as_bytes());
        let id = p.thread_id.as_deref().unwrap_or_default();
        hash.update((id.len() as u64).to_le_bytes());
        hash.update(id.as_bytes());
    }
    if let Some(fork) = &team.fork {
        fork.fingerprint_observations(&mut hash);
    }
    format!("{:x}", hash.finalize())[..32].to_owned()
}

// A pending task bound to its old thread still needs a claim for this revision.
// Fresh downstream tasks without a thread have not been dispatched yet.
fn all_claimed(team: &Team) -> bool {
    team.progress.iter().all(|p| match p.phase {
        Phase::Pending => p.thread_id.is_none(),
        Phase::Issued { .. } => false,
        Phase::Running | Phase::Reported { .. } => true,
    })
}

impl Watch<'_> {
    fn observe(&mut self, team: &Team, expired: bool) -> Result<Option<Value>> {
        ensure!(team.owner == self.owner, "仅计划创建者可以执行此操作");
        team.check_bindings(self.bindings)?;
        let status = team.status();
        let next = team.next_action(status);
        let cursor = fingerprint(team, status);
        let reason = match status {
            "accepted" | "cancelled" | "blocked" => status,
            "delivered" => "ready",
            _ if next == "dispatch" => "dispatch",
            "running" if matches!(self.until, Until::Claimed) && all_claimed(team) => "claimed",
            _ if matches!(self.until, Until::Change)
                && self.baseline.as_ref().is_some_and(|old| old != &cursor) =>
            {
                "changed"
            }
            _ if expired => "timeout",
            _ => {
                self.baseline.get_or_insert(cursor);
                return Ok(None);
            }
        };
        let mut reply = json!({
            "run_id":team.run_id, "status":status, "next_action":next, "delivery":team.delivery(),
            "ready_to_build":status == "delivered", "reason":reason, "cursor":cursor
        });
        if matches!(reason, "ready" | "blocked" | "dispatch" | "changed") {
            reply["tasks"] = Value::Array(team.tasks_with_actions());
        }
        // Status and controller stop information must describe the same snapshot.
        if let Some(fork) = &team.fork {
            fork.annotate(&mut reply);
        }
        Ok(Some(reply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::Outcome;

    fn setup() -> Result<(Team, [Binding; 3])> {
        let plan = serde_json::from_value(json!({
            "max_parallel":2,
            "tasks":[
                {"id":"a", "prompt":"first"},
                {"id":"b", "prompt":"second"},
                {"id":"c", "prompt":"third", "depends_on":["a","b"]}
            ]
        }))?;
        let mut team = Team::new("owner", &plan, "private intent")?;
        let bindings = ["a", "b", "c"].map(|task| Binding {
            task: task.into(),
            thread_id: format!("thread-{task}"),
        });
        team.progress[0].thread_id = Some(bindings[0].thread_id.clone());
        team.progress[0].phase = Phase::Running;
        team.progress[1].phase = Phase::Issued {
            ticket_hash: [1; 32],
        };
        Ok((team, bindings))
    }

    fn watcher(bindings: &[Binding], until: Until) -> Watch<'_> {
        Watch {
            owner: "owner",
            bindings,
            until,
            baseline: None,
        }
    }

    fn report(blocked: bool) -> Phase {
        Phase::Reported {
            blocked,
            summary: "done".into(),
            evidence: "ref".into(),
        }
    }

    #[test]
    fn claimed_waits_for_reclaims_but_not_fresh_dependencies() -> Result<()> {
        let (mut team, bindings) = setup()?;
        let mut watch = watcher(&bindings[..2], Until::Claimed);
        assert!(watch.observe(&team, false)?.is_none());
        team.progress[1].thread_id = Some(bindings[1].thread_id.clone());
        team.progress[1].revision += 1;
        let timeout = watch.observe(&team, true)?.unwrap();
        assert_eq!(timeout["reason"], "timeout");
        assert_eq!(timeout["delivery"], "research");
        assert!(timeout.get("tasks").is_none());
        team.progress[1].phase = Phase::Running;
        assert_eq!(watch.observe(&team, true)?.unwrap()["reason"], "claimed");
        team.progress[2].thread_id = Some(bindings[2].thread_id.clone());
        team.progress[2].revision += 1;
        watch.bindings = &bindings;
        assert!(watch.observe(&team, false)?.is_none());
        team.progress[0].phase = report(false);
        team.progress[1].phase = report(false);
        assert_eq!(watch.observe(&team, true)?.unwrap()["reason"], "dispatch");
        Ok(())
    }

    #[test]
    fn change_tracks_public_state_and_rechecks_each_snapshot() -> Result<()> {
        let (mut team, bindings) = setup()?;
        let mut watch = watcher(&bindings[..2], Until::Change);
        assert!(watch.observe(&team, false)?.is_none());
        team.progress[1].phase = Phase::Issued {
            ticket_hash: [2; 32],
        };
        assert!(watch.observe(&team, false)?.is_none());
        let same = watch.observe(&team, true)?.unwrap();
        let old = same["cursor"].as_str().unwrap();
        assert_eq!(old.len(), 32);
        assert_eq!(same["reason"], "timeout");
        watch.baseline = Some(old.to_owned());
        team.progress[1].revision += 1;
        let changed = watch.observe(&team, true)?.unwrap();
        assert_eq!(changed["reason"], "changed");
        assert_ne!(changed["cursor"], same["cursor"]);
        team.progress[1].thread_id = Some("wrong-session".into());
        team.progress[1].phase = report(true);
        assert!(watch.observe(&team, true).is_err());
        team.progress[1].thread_id = Some(bindings[1].thread_id.clone());
        watch.owner = "other";
        assert!(watch.observe(&team, true).is_err());
        Ok(())
    }

    #[test]
    fn ready_skips_partial_reports_but_wakes_for_owner_actions() -> Result<()> {
        let (mut team, bindings) = setup()?;
        team.plan.tasks[2].writable = true;
        team.plan.tasks[2].resources.push("src/lib.rs".into());
        let mut watch = watcher(&bindings[..2], Until::default());
        team.progress[1].thread_id = Some(bindings[1].thread_id.clone());
        team.progress[1].phase = Phase::Running;
        team.progress[0].phase = report(false);
        assert!(watch.observe(&team, false)?.is_none());
        team.progress[1].phase = report(false);
        assert_eq!(watch.observe(&team, false)?.unwrap()["reason"], "dispatch");
        team.progress[2].thread_id = Some(bindings[2].thread_id.clone());
        watch.bindings = &bindings;
        for (blocked, reason, status, next) in [
            (true, "blocked", "blocked", "review_blocked"),
            (false, "ready", "delivered", "review"),
        ] {
            team.progress[2].phase = report(blocked);
            let result = watch.observe(&team, true)?.unwrap();
            assert_eq!(result["reason"], reason);
            assert_eq!(result["status"], status);
            assert_eq!(result["next_action"], next);
            assert_eq!(result["delivery"], "implementation");
            assert_eq!(result["ready_to_build"], !blocked);
            assert_eq!(result["tasks"], team.view()["tasks"]);
        }
        team.outcome = Some(Outcome::Accepted {
            evidence: "verified".into(),
        });
        let accepted = watch.observe(&team, true)?.unwrap();
        assert_eq!(accepted["reason"], "accepted");
        assert_eq!(accepted["next_action"], "none");
        assert_eq!(accepted["ready_to_build"], false);
        team.outcome = Some(Outcome::Cancelled);
        let cancelled = watch.observe(&team, true)?.unwrap();
        assert_eq!(cancelled["reason"], "cancelled");
        assert_eq!(cancelled["next_action"], "none");
        assert_eq!(cancelled["ready_to_build"], false);
        Ok(())
    }
}
