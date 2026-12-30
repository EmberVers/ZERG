//! Foremen keep every assignment, even when several checks could fit in one worker.
use super::{Plan, parse_plan, validate_plan};
use crate::{Context, resources, routing};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::path::PathBuf;

const LIMIT: usize = 8;

pub(super) fn create(
    ctx: &Context,
    mut args: Value,
    mode: Option<&str>,
    dry_run: bool,
) -> Result<Value> {
    let auto = match mode {
        Some("auto") => true,
        Some("swarm") => false,
        _ => anyhow::bail!("foremen require mode auto or swarm"),
    };
    let fields = args.as_object_mut().context("expected a plan object")?;
    for key in ["wait_ms", "timeout_secs", "persistent"] {
        ensure!(!fields.contains_key(key), "{key} is for workers only");
    }
    let launch = match fields.remove("launch") {
        Some(v) => v.as_bool().context("launch must be a boolean")?,
        None => false,
    };
    let intent = super::parse_team_fields(fields)?;
    let has_cap = fields.contains_key("max_parallel");
    let mut plan = parse_plan(args)?;
    if !has_cap {
        plan.max_parallel = plan.tasks.len();
    }
    validate_plan(ctx, &plan, LIMIT)?;
    check_ownership(&plan)?;
    if auto && routing::capacity(&plan) == 1 {
        let tasks: Vec<_> = plan
            .tasks
            .iter()
            .map(|t| json!({"id":t.id,"effort":t.effort}))
            .collect();
        return Ok(json!({"route":"direct","dry_run":dry_run,"tasks":tasks,
            "workers":0,"max_parallel":0,"reason":"没有可同时执行的岗位"}));
    }
    crate::team::create(ctx, &plan, &intent, dry_run, launch)
}

pub(super) fn check_ownership(plan: &Plan) -> Result<()> {
    let mut files: Vec<PathBuf> = Vec::new();
    for task in plan.tasks.iter().filter(|t| t.writable) {
        for name in &task.resources {
            let file = PathBuf::from(resources::key(name));
            // New files need not exist yet. A file cannot also be a parent directory.
            ensure!(
                !files
                    .iter()
                    .any(|other| other.starts_with(&file) || file.starts_with(other)),
                "overlapping write resources"
            );
            files.push(file);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> Context {
        Context {
            root: PathBuf::new(),
            project: "project".into(),
            session: "owner".into(),
            host_access: false,
            data: PathBuf::new(),
        }
    }

    #[test]
    fn launch_is_foremen_only_and_never_issues_on_preview_or_direct() -> Result<()> {
        let ctx = owner();
        let mut args = json!({
            "topology":"foremen", "mode":"swarm", "dry_run":true, "launch":true,
            "intent":"private", "tasks":[{"id":"a","prompt":"private","kind":"quick"}]
        });
        let preview = crate::jobs::run(&ctx, args.clone())?;
        assert_eq!(preview["tasks"][0]["status"], "pending");
        assert!(preview.get("run_id").is_none() && preview.get("invitations").is_none());
        args["dry_run"] = json!(false);
        args["mode"] = json!("auto");
        let direct = crate::jobs::run(&ctx, args.clone())?;
        assert_eq!(direct["route"], "direct");
        assert!(direct.get("run_id").is_none() && direct.get("invitations").is_none());
        for invalid in [Value::Null, json!("bad"), json!(7)] {
            let mut request = args.clone();
            request["request_id"] = invalid;
            assert!(crate::jobs::run(&ctx, request).is_err());
        }
        args["launch"] = json!("true");
        assert!(crate::jobs::run(&ctx, args.clone()).is_err());
        args["launch"] = json!(true);
        args["dry_run"] = json!(true);
        args["topology"] = json!("workers");
        args.as_object_mut().unwrap().remove("intent");
        assert!(crate::jobs::run(&ctx, args).is_err());
        Ok(())
    }

    #[test]
    fn independent_tasks_keep_their_owners_under_a_smaller_cap() -> Result<()> {
        let ctx = owner();
        let tasks: Vec<_> = (0..5)
            .map(|i| {
                json!({"id":i.to_string(),"prompt":"private",
                    "kind":if i < 3 {"quick"} else {"work"}})
            })
            .collect();
        let mut args = json!({"topology":"foremen","mode":"auto","intent":"private",
            "tasks":tasks,"dry_run":true});
        let preview = crate::jobs::run(&ctx, args.clone())?;
        assert_eq!(preview["route"], "foremen");
        assert_eq!(preview["tasks"].as_array().unwrap().len(), 5);
        assert!(!preview.to_string().contains("private"));
        args["max_parallel"] = json!(4);
        assert_eq!(crate::jobs::run(&ctx, args.clone())?["route"], "foremen");
        args["max_parallel"] = json!(5);
        args["topology"] = json!("workers");
        args.as_object_mut().unwrap().remove("intent");
        assert!(crate::jobs::run(&ctx, args).is_err());
        Ok(())
    }

    #[test]
    fn ownership_and_dependency_bounds() -> Result<()> {
        let mut plan = parse_plan(json!({"max_parallel":8,"tasks":[
            {"id":"a","prompt":"a","kind":"deep","depends_on":["b"]},
            {"id":"b","prompt":"b","kind":"deep"},
            {"id":"c","prompt":"c","rounds":1}
        ]}))?;
        assert_eq!(routing::capacity(&plan), 2);
        plan.tasks[0].depends_on.clear();
        plan.tasks[0].resources.push("./src/A".into());
        plan.tasks[1].resources.push(r"src\a".into());
        assert_eq!(routing::capacity(&plan), 2);
        check_ownership(&plan)?;
        for task in &mut plan.tasks[..2] {
            task.writable = true;
        }
        assert!(check_ownership(&plan).is_err());
        plan.tasks[1].resources[0] = "src/a/file".into();
        assert!(check_ownership(&plan).is_err());
        plan.tasks.swap(0, 1);
        assert!(check_ownership(&plan).is_err());
        plan.tasks.swap(0, 1);
        plan.tasks[1].resources[0] = "src/ab".into();
        check_ownership(&plan)?;
        assert_eq!(routing::capacity(&plan), 3);
        Ok(())
    }
}
