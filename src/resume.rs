use crate::{Context, jobs, journal, store, team};
use anyhow::Result;
use serde_json::{Value, json};
use uuid::Uuid;

pub fn snapshot(ctx: &Context) -> Result<Value> {
    read(ctx, team::History::Recent)
}

pub fn hook_snapshot(ctx: &Context) -> Result<Value> {
    read(ctx, team::History::Hook)
}

fn read(ctx: &Context, history: team::History) -> Result<Value> {
    let mut snapshot = journal::resume(ctx)?;
    // The role is current session state, never inferred from journal entries.
    snapshot["role"] = json!(crate::role::name(ctx)?);
    let mut recent = Vec::new();
    for id in store::list(ctx).unwrap_or_default().into_iter().take(3) {
        recent.push(match jobs::read(ctx, &id) {
            Ok(run) => progress(&id, &run.status, &run.tasks),
            Err(_) => progress(&id, "unavailable", &[]),
        });
    }
    snapshot["recent_runs"] = Value::Array(recent);
    // A malformed or busy team journal must not prevent ordinary session recovery.
    if let Ok(teams) = team::recent(ctx, history)
        && !teams.is_empty()
    {
        snapshot["recent_teams"] = Value::Array(teams);
    }
    if let Ok(claims) = team::running_claims(ctx)
        && !claims.is_empty()
    {
        snapshot["running_claims"] = Value::Array(claims);
    }
    Ok(snapshot)
}

// Only IDs, bounded counters and a review flag cross the hook boundary. Never paste a stored
// assignment, correction, issue ticket or delivery into a resumed supervisor.
#[cfg(test)]
pub fn team_hint(snapshot: &Value) -> Option<Value> {
    team_hints(snapshot).into_iter().next()
}

pub fn team_hints(snapshot: &Value) -> Vec<Value> {
    snapshot["recent_teams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| !matches!(row["status"].as_str(), Some("accepted" | "cancelled")))
        .filter_map(|row| {
            let id = Uuid::parse_str(row["run_id"].as_str()?).ok()?;
            let total = row["total"].as_u64().filter(|n| (1..=8).contains(n))?;
            let delivered = row["completed"].as_u64().filter(|n| *n <= total)?;
            let ready_to_review =
                row["status"] == "delivered" && delivered == total && row["ready_to_build"] == true;
            Some(json!({
                "run_id": id.to_string(), "delivered": delivered, "total": total,
                "ready_to_review": ready_to_review
            }))
        })
        .take(3)
        .collect()
}

pub fn claim_hints(snapshot: &Value) -> Vec<Value> {
    snapshot["running_claims"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = Uuid::parse_str(row["run_id"].as_str()?).ok()?;
            let task = row["task"].as_str().filter(|s| {
                !s.is_empty()
                    && s.len() <= 48
                    && s.chars().all(|c| c.is_alphanumeric() || "_-.".contains(c))
            })?;
            let revision = row["revision"].as_u64().filter(|n| *n > 0)?;
            Some(json!({"run_id":id.to_string(),"task":task,"revision":revision}))
        })
        .take(3)
        .collect()
}

fn progress(id: &str, status: &str, tasks: &[jobs::Work]) -> Value {
    let tasks: Vec<_> = tasks
        .iter()
        .map(|task| json!({"id": task.id, "status": task.status, "attempt": task.attempt}))
        .collect();
    json!({"run_id": id, "status": status, "tasks": tasks})
}

pub fn compact(snapshot: &Value) -> Value {
    let Some(runs) = snapshot["recent_runs"].as_array() else {
        return json!([]);
    };
    let mut recent = Vec::new();
    for run in runs
        .iter()
        .filter(|r| !matches!(r["status"].as_str(), Some("passed" | "cancelled")))
        .take(2)
    {
        // Only canonical UUIDs and known states may reach the hook context.
        let Some(id) = run["run_id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
            continue;
        };
        let status = run["status"]
            .as_str()
            .filter(|s| matches!(*s, "queued" | "running" | "failed" | "uncertain"))
            .unwrap_or("unavailable");
        let tasks = run["tasks"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let completed = tasks
            .iter()
            .filter(|task| task["status"] == "passed")
            .count();
        recent.push(json!({
            "run_id": id.to_string(), "status": status,
            "completed": completed, "total": tasks.len()
        }));
    }
    Value::Array(recent)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "12345678-1234-4321-8765-123456789abc";

    #[test]
    fn team_hint_is_bounded_and_does_not_copy_private_fields() {
        let mut s = json!({"recent_teams":[{"run_id":ID, "total":5, "completed":4,
            "ready_to_build":true, "evidence":"private","ticket":"private","status":"delivered"}]});
        assert_eq!(
            team_hint(&s),
            Some(json!({"run_id":ID,"delivered":4,"total":5,"ready_to_review":false}))
        );
        s["recent_teams"][0]["completed"] = json!(6);
        assert!(team_hint(&s).is_none());
        s["recent_teams"][0]["total"] = json!(6);
        s["recent_teams"][0]["run_id"] = json!("not a team ID");
        assert!(team_hint(&s).is_none());
    }

    #[test]
    fn team_hint_requires_consistent_delivery_and_skips_closed_teams() {
        let mut s = json!({"recent_teams":[
            {"status":"accepted"}, {"status":"cancelled"},
            {"run_id":ID,"total":1,"completed":1,"status":"delivered","ready_to_build":true}
        ]});
        assert_eq!(
            team_hint(&s),
            Some(json!({"run_id":ID,"delivered":1,"total":1,"ready_to_review":true}))
        );
        s["recent_teams"][2]["ready_to_build"] = json!(false);
        assert_eq!(team_hint(&s).unwrap()["ready_to_review"], false);
        s["recent_teams"][2]["ready_to_build"] = json!(true);
        for status in ["pending", "running", "blocked", "unknown"] {
            s["recent_teams"][2]["status"] = json!(status);
            assert_eq!(team_hint(&s).unwrap()["ready_to_review"], false);
        }
        s["recent_teams"][2]["status"] = json!("cancelled");
        assert!(team_hint(&s).is_none());
    }

    #[test]
    fn progress_exposes_only_task_metadata() {
        let task = jobs::Work {
            id: "p8".into(),
            status: "running".into(),
            attempt: 2,
            text: "private result".into(),
            thread_id: "private thread".into(),
            ..Default::default()
        };
        assert_eq!(
            progress(ID, "uncertain", &[task]),
            json!({"run_id": ID, "status": "uncertain", "tasks": [
                {"id": "p8", "status": "running", "attempt": 2}
            ]})
        );
    }

    #[test]
    fn hook_limits_runs_and_counts_passed_tasks() {
        let other = "aaaaaaaa-1234-4321-8765-123456789abc";
        let snapshot = json!({"latest_task": "private prompt", "recent_runs": [
            progress(ID,"passed",&[]),
            progress(other,"cancelled",&[]),
            {"run_id": ID, "status": "uncertain", "tasks": [
                {"id": "private id", "status": "passed", "text": "private result"},
                {"status": "running"}, {"status": "failed"}
            ]},
            progress(other, "unavailable", &[]),
            progress(ID, "queued", &[])
        ]});
        assert_eq!(
            compact(&snapshot),
            json!([
                {"run_id": ID, "status": "uncertain", "completed": 1, "total": 3},
                {"run_id": other, "status": "unavailable", "completed": 0, "total": 0}
            ])
        );
    }

    #[test]
    fn hook_never_echoes_arbitrary_strings() {
        assert_eq!(compact(&json!({})), json!([]));
        let text = "private\n".repeat(1024);
        let snapshot = json!({"recent_runs": [
            progress(&text, "running", &[]),
            progress(ID, &text, &[])
        ]});
        assert_eq!(
            compact(&snapshot),
            json!([{"run_id": ID, "status": "unavailable", "completed": 0, "total": 0}])
        );
    }
}

#[cfg(test)]
mod replay_tests {
    use super::*;
    #[test]
    fn recovery_hints_include_multiple_unreviewed_waves_and_only_bound_claim_metadata() {
        let rows = json!({"recent_teams": [
            {"run_id":"12345678-1234-4321-8765-123456789abc","status":"delivered","total":2,"completed":2,"ready_to_build":true},
            {"run_id":"aaaaaaaa-1234-4321-8765-123456789abc","status":"delivered","total":1,"completed":1,"ready_to_build":true}
        ],"running_claims":[
            {"run_id":"12345678-1234-4321-8765-123456789abc","task":"write.模块","revision":2,"prompt":"private"},
            {"run_id":"aaaaaaaa-1234-4321-8765-123456789abc","task":"bad\nname","revision":2}
        ]});
        assert_eq!(team_hints(&rows).len(), 2);
        let claims = claim_hints(&rows);
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0]["task"], "write.模块");
        assert!(claims[0].get("prompt").is_none());
    }
}
