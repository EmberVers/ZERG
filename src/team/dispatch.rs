//! Reserve one wave before committing the team. Only new reservations produce handoffs.
use super::{Phase, Slot, Team};
use crate::{Context, bridge};
use anyhow::Result;
use serde_json::{Value, json};

// Only committed invitations need titles. Reclaims keep their original thread.
pub(super) fn with_titles(ctx: &Context, mut reply: Value) -> Value {
    let add_title = |invitation: &mut Value| {
        if let Some(task) = invitation.get("task").and_then(Value::as_str) {
            invitation["title"] = json!(bridge::title(ctx, "模块负责人", task));
        }
    };
    if let Some(batch) = reply.get_mut("invitations").and_then(Value::as_array_mut) {
        batch.iter_mut().for_each(add_title);
    } else if reply.get("prompt").is_some() {
        add_title(&mut reply);
    }
    reply
}

impl Team {
    fn dispatch_reply(&self, invitations: Vec<Value>, reclaims: Vec<Value>) -> Value {
        json!({
            "run_id": self.run_id, "route": "foremen", "status": self.status(),
            "delivery": self.delivery(),
            "invitations": invitations, "reclaims": reclaims
        })
    }

    pub(super) fn empty_dispatch(&self) -> Value {
        self.dispatch_reply(Vec::new(), Vec::new())
    }

    pub(super) fn dispatch(&mut self) -> Result<Value> {
        if self.terminal() || self.status() == "blocked" {
            return Ok(self.empty_dispatch());
        }
        let mut invitations = Vec::new();
        let mut reclaims = Vec::new();
        for i in 0..self.progress.len() {
            if !matches!(self.progress[i].phase, Phase::Pending) {
                continue;
            }
            match self.slot(i)? {
                Slot::WaitingDependencies => continue,
                Slot::Full => break,
                Slot::Available => {}
            }
            if let Some(thread_id) = &self.progress[i].thread_id {
                reclaims.push(json!({"task": self.plan.tasks[i].id, "thread_id": thread_id}));
                // A bound thread reserves a slot without a ticket. No ticket is valid here.
                self.progress[i].phase = Phase::Issued {
                    ticket_hash: [0; 32],
                };
            } else {
                let (_, prompt) = self.reserve_invitation(i);
                invitations.push(json!({"task": self.plan.tasks[i].id, "prompt": prompt}));
            }
        }
        Ok(self.dispatch_reply(invitations, reclaims))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::{Action, call, create};
    use uuid::Uuid;

    fn team(tasks: Value, parallel: usize) -> Result<Team> {
        let plan = serde_json::from_value(json!({"tasks": tasks, "max_parallel": parallel}))?;
        Team::new("owner", &plan, "original intent")
    }

    #[test]
    fn only_new_invitations_get_task_titles_on_launch_issue_and_dispatch() -> Result<()> {
        let home = std::env::temp_dir()
            .join("zerg-team-tests")
            .join(Uuid::new_v4().to_string());
        let ctx = Context::new(
            env!("CARGO_MANIFEST_DIR").as_ref(),
            Some("owner".into()),
            Some(home),
        )?;
        let mut plan: crate::jobs::Plan = serde_json::from_value(json!({"tasks":[
            {"id":"a","prompt":"private assignment A"},{"id":"b","prompt":"private assignment B"}
        ]}))?;
        let check = |invitation: &Value, task: &str| {
            assert_eq!(invitation["title"], bridge::title(&ctx, "模块负责人", task));
            let title = invitation["title"].as_str().unwrap();
            assert!(!title.contains(bridge::TICKET_PREFIX));
            assert!(!invitation.to_string().contains("private assignment"));
        };
        let intent = "private assignment instructions";
        let run = create(&ctx, &plan, intent, false, false)?;
        let issued = call(
            &ctx,
            json!({"action":"issue","run_id":run["run_id"],"task":"a"}),
        )?;
        check(&issued, "a");
        let batch = call(&ctx, json!({"action":"dispatch","run_id":run["run_id"]}))?;
        check(&batch["invitations"][0], "b");
        assert!(batch["invitations"][0].get("ticket").is_none());

        plan.request_id = Some(Uuid::new_v4().to_string());
        let launch = || create(&ctx, &plan, intent, false, true);
        let first = launch()?;
        check(&first["invitations"][0], "a");
        check(&first["invitations"][1], "b");
        let replay = launch()?;
        assert_eq!(replay["run_id"], first["run_id"]);
        assert_eq!(replay["invitations"], json!([]));
        Ok(())
    }

    #[test]
    fn dispatch_respects_dependencies_and_never_replays_tickets() -> Result<()> {
        let mut team = team(
            json!([
                {"id":"b","prompt":"later","depends_on":["a"]},
                {"id":"a","prompt":"first"},
                {"id":"c","prompt":"second"},
                {"id":"d","prompt":"third"}
            ]),
            2,
        )?;
        assert!(team.apply("other", Action::Dispatch {}).is_err());
        let batch = team.apply("owner", Action::Dispatch {})?;
        let invitations = batch["invitations"].as_array().unwrap();
        assert_eq!(invitations.len(), 2);
        for (invitation, task) in invitations.iter().zip(["a", "c"]) {
            assert_eq!(invitation["task"], task);
            assert_eq!(invitation.as_object().unwrap().len(), 2);
            let prompt = invitation["prompt"].as_str().unwrap();
            assert_eq!(prompt.matches(crate::bridge::TICKET_PREFIX).count(), 1);
        }
        assert!(batch.get("tasks").is_none());
        let replay = team.empty_dispatch();
        assert_eq!(replay["invitations"], json!([]));
        assert_eq!(replay["reclaims"], json!([]));
        assert_eq!(team.dispatch()?, replay);
        let old = &invitations[0]["prompt"];
        team.revise("a", "lost invitation".into())?;
        let next = team.dispatch()?;
        assert_eq!(next["invitations"].as_array().unwrap().len(), 1);
        assert_eq!(next["invitations"][0]["task"], "a");
        assert_ne!(&next["invitations"][0]["prompt"], old);
        Ok(())
    }

    #[test]
    fn blocked_then_revised_reserves_only_the_original_thread() -> Result<()> {
        let mut team = team(
            json!([{"id":"a","prompt":"first"}, {"id":"b","prompt":"second"}]),
            1,
        )?;
        let ticket = team.issue("a")?["ticket"].as_str().unwrap().to_owned();
        team.apply(
            "original",
            Action::Claim {
                task: "a".into(),
                ticket: Some(ticket.clone()),
            },
        )?;
        team.apply(
            "original",
            Action::Report {
                task: "a".into(),
                revision: 1,
                blocked: true,
                summary: "blocked".into(),
                evidence: "missing input".into(),
            },
        )?;
        assert_eq!(team.dispatch()?, team.empty_dispatch());
        team.revise("a", "input ready".into())?;
        let batch = team.dispatch()?;
        assert_eq!(
            batch["reclaims"],
            json!([{"task":"a","thread_id":"original"}])
        );
        assert_eq!(batch["invitations"], json!([]));
        assert_eq!(team.dispatch()?, team.empty_dispatch());
        assert!(team.issue("b").is_err());
        assert!(team.claimable("other", "a", None).is_err());
        assert!(team.claimable("original", "a", Some(&ticket)).is_err());
        team.claimable("original", "a", None)?;
        team.revise("a", "stop".into())?;
        team.apply("owner", Action::Cancel {})?;
        assert_eq!(team.dispatch()?, team.empty_dispatch());
        Ok(())
    }
}
