use crate::jobs::{Plan, Run, Work};
use anyhow::{Context as _, Result, ensure};
use std::collections::HashSet;

pub(crate) const MAX_PROMPT_BYTES: usize = 24_000;
pub(crate) const MAX_INTENT_BYTES: usize = 12_000;
const RETRY_SEPARATOR: &str = "\n\n[重试补充，原任务及授权范围仍然有效]\n";

pub(crate) fn check_intent(intent: &str) -> Result<()> {
    ensure!(
        !intent.trim().is_empty() && intent.len() <= MAX_INTENT_BYTES,
        "intent must be nonblank and at most {MAX_INTENT_BYTES} UTF-8 bytes"
    );
    Ok(())
}

pub fn validate(plan: &Plan) -> Result<()> {
    let tasks = &plan.tasks;
    ensure!((1..=8).contains(&tasks.len()), "计划必须包含 1 到 8 个任务");
    let ids: HashSet<_> = tasks.iter().map(|t| t.id.as_str()).collect();
    ensure!(ids.len() == tasks.len(), "任务 ID 重复");
    for task in tasks {
        let mut deps = HashSet::new();
        for dep in &task.depends_on {
            ensure!(dep != &task.id, "任务 {} 不能依赖自身", task.id);
            ensure!(
                ids.contains(dep.as_str()),
                "任务 {} 依赖未知任务 {dep}",
                task.id
            );
            ensure!(deps.insert(dep), "任务 {} 重复依赖 {dep}", task.id);
        }
        ensure!(
            task.resources.len() <= 8,
            "任务 {} 最多可指定 8 个资源",
            task.id
        );
        let mut names = HashSet::new();
        for name in &task.resources {
            let key = crate::resources::key(name);
            ensure!(
                !key.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control),
                "任务 {} 的资源名须非空、不含控制符且不超过 128 字节",
                task.id
            );
            ensure!(names.insert(key), "任务 {} 的资源名重复", task.id);
        }
    }

    // With at most eight tasks a direct topological walk also handles forward references.
    let mut done = HashSet::new();
    while done.len() < tasks.len() {
        let next = tasks
            .iter()
            .find(|t| {
                !done.contains(t.id.as_str())
                    && t.depends_on.iter().all(|d| done.contains(d.as_str()))
            })
            .context("任务依赖存在环")?;
        done.insert(next.id.as_str());
    }
    Ok(())
}

fn status<'a>(run: &'a Run, id: &str) -> Option<&'a str> {
    run.tasks
        .iter()
        .find(|w| w.id == id)
        .map(|w| w.status.as_str())
}

fn pending(run: &Run, accepts: impl Fn(&[String]) -> bool) -> Vec<usize> {
    run.tasks
        .iter()
        .enumerate()
        .filter(|(_, w)| w.status == "pending")
        .filter_map(|(index, work)| {
            let task = run.plan.tasks.iter().find(|t| t.id == work.id)?;
            accepts(&task.depends_on).then_some(index)
        })
        .collect()
}

pub fn ready(run: &Run) -> Vec<usize> {
    pending(run, |deps| {
        deps.iter().all(|d| status(run, d) == Some("passed"))
    })
}

pub fn blocked(run: &Run) -> Vec<usize> {
    pending(run, |deps| {
        deps.iter().any(|d| {
            matches!(
                status(run, d),
                Some("failed" | "cancelled" | "blocked" | "uncertain")
            )
        })
    })
}

// Reopen the target and every downstream task, independent of input order.
// Worker retries and sidebar revisions apply different policies to this same set.
pub(crate) fn affected_tasks<'a>(plan: &'a Plan, target: &'a str) -> HashSet<&'a str> {
    let mut affected = HashSet::from([target]);
    loop {
        let before = affected.len();
        for task in &plan.tasks {
            if task
                .depends_on
                .iter()
                .any(|d| affected.contains(d.as_str()))
            {
                affected.insert(task.id.as_str());
            }
        }
        if affected.len() == before {
            return affected;
        }
    }
}

pub fn reset(run: &mut Run, target: &str, supplement: Option<String>) -> Result<()> {
    ensure!(
        matches!(run.status.as_str(), "failed" | "cancelled"),
        "只有失败或取消的运行可以重试"
    );
    validate(&run.plan)?;
    ensure!(
        run.tasks.len() == run.plan.tasks.len()
            && run.plan.tasks.iter().all(|t| status(run, &t.id).is_some()),
        "运行记录与计划不一致"
    );
    let index = run
        .plan
        .tasks
        .iter()
        .position(|t| t.id == target)
        .context("未找到重试任务")?;
    ensure!(
        matches!(status(run, target), Some("failed" | "cancelled")),
        "只可重试失败或取消的任务"
    );

    let affected = affected_tasks(&run.plan, target);
    // Check the entire branch before changing the prompt or any execution record.
    for work in &run.tasks {
        if affected.contains(work.id.as_str()) {
            ensure!(work.attempt < 3, "任务 {} 已达 3 次执行上限", work.id);
        }
    }
    if let Some(extra) = &supplement {
        let current = &run.plan.tasks[index].prompt;
        ensure!(!extra.trim().is_empty(), "重试补充不能为空");
        ensure!(
            current.len() + RETRY_SEPARATOR.len() + extra.len() <= MAX_PROMPT_BYTES,
            "任务指令含重试补充不得超过 {MAX_PROMPT_BYTES} 字节"
        );
    }
    for work in &mut run.tasks {
        if affected.contains(work.id.as_str()) {
            *work = Work {
                id: work.id.clone(),
                status: "pending".into(),
                attempt: work.attempt,
                ..Work::default()
            };
        }
    }
    if let Some(extra) = supplement {
        let prompt = &mut run.plan.tasks[index].prompt;
        prompt.push_str(RETRY_SEPARATOR);
        prompt.push_str(&extra);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn task(id: &str, deps: &[&str]) -> Value {
        json!({"id":id,"prompt":"original","depends_on":deps})
    }

    fn plan(tasks: Vec<Value>) -> Plan {
        serde_json::from_value(json!({"tasks":tasks})).unwrap()
    }

    fn example() -> Run {
        let plan = plan(vec![
            task("leaf", &["middle"]),
            task("middle", &["root"]),
            task("root", &[]),
            task("other", &[]),
            task("join", &["root", "other"]),
        ]);
        let tasks: Vec<_> = plan
            .tasks
            .iter()
            .map(|t| Work {
                id: t.id.clone(),
                status: "pending".into(),
                ..Work::default()
            })
            .collect();
        serde_json::from_value(json!({
            "run_id":"example","created_ms":0,"status":"failed","tasks":tasks,"plan":plan
        }))
        .unwrap()
    }

    #[test]
    fn rejects_invalid_graphs_but_allows_forward_references() {
        assert!(validate(&example().plan).is_ok());
        for graph in [
            vec![],
            (0..9).map(|i| task(&i.to_string(), &[])).collect(),
            vec![task("a", &[]), task("a", &[])],
            vec![task("a", &["a"])],
            vec![task("a", &["b"])],
            vec![task("a", &["b", "b"]), task("b", &[])],
            vec![
                task("a", &["b"]),
                task("b", &["c"]),
                task("c", &["a"]),
                task("ok", &[]),
            ],
        ] {
            assert!(validate(&plan(graph)).is_err());
        }
    }

    #[test]
    fn resource_limits_are_per_task_and_count_utf8_bytes() {
        let mut p = plan(vec![task("a", &[]), task("b", &[])]);
        p.tasks[1].resources = vec!["GPU".into()];
        p.tasks[0].resources = vec!["gpu".into(), "🦀".repeat(32)];
        assert!(validate(&p).is_ok());
        for bad in [
            vec![" ".into()],
            vec!["a\nb".into()],
            vec!["GPU".into(), "gpu".into()],
            vec!["字".repeat(43)],
            (0..9).map(|i| i.to_string()).collect(),
        ] {
            p.tasks[0].resources = bad;
            assert!(validate(&p).is_err());
        }
    }

    #[test]
    fn scheduling_uses_direct_predecessors_and_pending_state_only() {
        let mut run = example();
        assert_eq!(ready(&run), [2, 3]);
        run.tasks[3].status = "passed".into();
        for s in ["failed", "cancelled", "blocked", "uncertain"] {
            run.tasks[2].status = s.into();
            assert!(ready(&run).is_empty());
            assert_eq!(blocked(&run), [1, 4]);
        }
        run.tasks[1].status = "blocked".into();
        assert_eq!(blocked(&run), [0, 4]);
        run.tasks[2].status = "passed".into();
        assert_eq!(ready(&run), [4]);
    }

    #[test]
    fn retry_resets_only_the_branch_and_keeps_attempts() -> Result<()> {
        let mut run = example();
        for (i, w) in run.tasks.iter_mut().enumerate() {
            w.status = ["blocked", "blocked", "failed", "passed", "blocked"][i].into();
            w.attempt = if i == 3 { 3 } else { 2 };
            w.thread_id = "previous".into();
            w.turn_id = "previous".into();
            w.archived = true;
            w.started_ms = 1;
            w.finished_ms = 2;
            w.text = "old".into();
        }
        let other = serde_json::to_value(&run.tasks[3])?;
        reset(&mut run, "root", Some("new".into()))?;
        assert_eq!(run.status, "failed");
        assert_eq!(
            run.plan.tasks[2].prompt,
            format!("original{RETRY_SEPARATOR}new")
        );
        assert_eq!(run.plan.tasks[1].prompt, "original");
        assert_eq!(serde_json::to_value(&run.tasks[3])?, other);
        for i in [0, 1, 2, 4] {
            let expected = Work {
                id: run.plan.tasks[i].id.clone(),
                status: "pending".into(),
                attempt: 2,
                ..Work::default()
            };
            assert_eq!(
                serde_json::to_value(&run.tasks[i])?,
                serde_json::to_value(expected)?
            );
        }
        Ok(())
    }

    #[test]
    fn retries_preserve_history_and_bound_the_complete_prompt() -> Result<()> {
        let mut run = example();
        run.tasks[2].status = "failed".into();
        run.tasks[2].attempt = 1;
        let first = " 原样保留空格和换行\n";
        reset(&mut run, "root", Some(first.into()))?;
        run.tasks[2].status = "failed".into();
        run.tasks[2].attempt = 2;
        let prefix = format!("original{RETRY_SEPARATOR}{first}{RETRY_SEPARATOR}");
        let last = format!(
            "{}字",
            "x".repeat(MAX_PROMPT_BYTES - prefix.len() - "字".len())
        );
        let before = serde_json::to_value(&run)?;
        for invalid in [String::new(), " \t\n".into(), format!("{last}x")] {
            assert!(reset(&mut run, "root", Some(invalid)).is_err());
            assert_eq!(serde_json::to_value(&run)?, before);
        }
        reset(&mut run, "root", Some(last.clone()))?;
        assert_eq!(run.plan.tasks[2].prompt, format!("{prefix}{last}"));
        Ok(())
    }

    #[test]
    fn retry_rejections_are_atomic() -> Result<()> {
        let mut run = example();
        run.tasks[2].status = "cancelled".into();
        run.status = "running".into();
        assert!(reset(&mut run, "root", None).is_err());
        run.status = "cancelled".into();
        assert!(reset(&mut run, "middle", None).is_err());
        assert!(reset(&mut run, "missing", None).is_err());
        for index in [0, 2] {
            run.tasks[index].attempt = 3;
            let before = serde_json::to_value(&run)?;
            assert!(reset(&mut run, "root", Some("new".into())).is_err());
            assert_eq!(serde_json::to_value(&run)?, before);
            run.tasks[index].attempt = 2;
        }
        reset(&mut run, "root", None)?;
        assert_eq!(run.status, "cancelled");
        assert_eq!(run.plan.tasks[2].prompt, "original");
        Ok(())
    }
}
