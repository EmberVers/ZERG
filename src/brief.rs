use serde_json::{Value, json};

const BUDGET: usize = 1200;

// Reserve room for JSON escaping. Workers should fit their evidence into one wait.
pub fn target(workers: usize) -> usize {
    (BUDGET / workers.max(1)).min(600) * 4 / 5
}

fn body(text: &str) -> &str {
    let text = text.trim_end_matches(['\r', '\n']);
    let (rest, last) = text.rsplit_once('\n').unwrap_or(("", text));
    if matches!(last, "SWARM_PASS" | "SWARM_FAIL") {
        rest.trim_end_matches(['\r', '\n'])
    } else {
        text
    }
}

// Charge the JSON string contents, including escapes, against the raw byte limit.
fn cost(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
        '\0'..='\x1f' => 6,
        _ => c.len_utf8(),
    }
}

fn take(chars: impl Iterator<Item = char>, budget: usize) -> (usize, usize) {
    let (mut bytes, mut used) = (0, 0);
    for c in chars {
        if used + cost(c) > budget {
            break;
        }
        bytes += c.len_utf8();
        used += cost(c);
    }
    (bytes, used)
}

fn shorten(text: &str, budget: usize, keep_tail: bool) -> (String, usize, bool) {
    let (end, used) = take(text.chars(), budget);
    if end == text.len() || !keep_tail || budget < 15 {
        return (text[..end].into(), used, end < text.len());
    }
    let room = budget - '…'.len_utf8();
    let (head, first) = take(text.chars(), room / 2);
    let (tail, last) = take(text.chars().rev(), room - first);
    (
        format!("{}…{}", &text[..head], &text[text.len() - tail..]),
        first + last + '…'.len_utf8(),
        true,
    )
}

pub fn terminal(run: &crate::jobs::Run) -> Value {
    let mut rows: Vec<_> = run
        .tasks
        .iter()
        .zip(&run.plan.tasks)
        .map(|(work, task)| {
            let weight = match work.status.as_str() {
                "failed" => 3,
                "passed" => 1,
                _ => 2,
            };
            (work, task, body(&work.text), weight)
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.3));
    let mut remaining = BUDGET;
    let mut weights: usize = rows.iter().filter(|r| !r.2.is_empty()).map(|r| r.3).sum();
    let mut tasks = Vec::with_capacity(rows.len());
    for (work, task, text, weight) in rows {
        let limit = if text.is_empty() {
            0
        } else {
            let share = remaining * weight / weights;
            weights -= weight;
            share.min(600 * weight)
        };
        let (summary, used, clipped) = shorten(text, limit, weight > 1);
        remaining -= used;
        tasks.push(json!({
            "id": work.id, "status": work.status, "effort": task.effort,
            "summary": summary, "truncated": clipped || work.storage_truncated
        }));
    }
    json!({"run_id": run.run_id, "status": run.status, "tasks": tasks})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{Run, Work};

    #[test]
    fn exact_final_marker_only() {
        assert_eq!(body("SWARM_FAIL\r\n"), "");
        assert_eq!(body("a\r\nSWARM_PASS\r\n\r\n"), "a");
        assert_eq!(body("SWARM_PASS\nx SWARM_FAIL"), "SWARM_PASS\nx SWARM_FAIL");
        assert_eq!(body("SWARM_PASS "), "SWARM_PASS ");
    }

    #[test]
    fn bounded_failure_first() {
        let mut tasks = Vec::new();
        let mut plan = Vec::new();
        for i in 0..8 {
            let id = i.to_string();
            plan.push(json!({"id":id,"prompt":"private","effort":"high"}));
            tasks.push(Work {
                id,
                thread_id: "private".into(),
                storage_truncated: i == 0,
                status: if i >= 6 { "failed" } else { "passed" }.into(),
                text: match i {
                    0 => "ok\nSWARM_PASS".into(),
                    1 => "SWARM_PASS".into(),
                    _ => format!("src/a.rs:3 {}证据\nSWARM_FAIL", "😀中\n\"\\\0".repeat(5000)),
                },
                ..Work::default()
            });
        }
        let run = Run {
            run_id: "r".into(),
            groups: Vec::new(),
            status: "failed".into(),
            created_ms: 0,
            tasks,
            plan: serde_json::from_value(json!({"tasks":plan})).unwrap(),
        };
        let result = terminal(&run);
        assert!(!result.to_string().contains("private"));
        let rows = result["tasks"].as_array().unwrap();
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[0]["id"], "6");
        assert_eq!(rows[0]["effort"], "high");
        for row in &rows[..2] {
            let s = row["summary"].as_str().unwrap();
            assert!(s.starts_with("src/a.rs:3") && s.ends_with("证据"));
            assert_eq!(row["truncated"], true);
        }
        assert_eq!(rows[2]["summary"], "ok");
        assert_eq!(rows[2]["truncated"], true);
        assert_eq!(rows[3]["truncated"], false);
        assert!(
            rows.iter()
                .map(|r| r["summary"].to_string().len() - 2)
                .sum::<usize>()
                <= BUDGET
        );
    }
}
