//! Dispatch follows the caller's plan. Only dependencies and locks constrain concurrency.
use crate::jobs::{Plan, Task};

/// Validated plans have at most eight tasks. Each bit represents one task.
#[derive(Clone, Default)]
struct Constraints {
    upstream: usize,
    locks: usize,
}

fn constraints(tasks: &[Task]) -> Vec<Constraints> {
    let mut rules = vec![Constraints::default(); tasks.len()];
    for (i, task) in tasks.iter().enumerate() {
        for (j, other) in tasks.iter().enumerate() {
            if task.depends_on.contains(&other.id) {
                rules[i].upstream |= 1 << j;
            }
        }
    }
    // Only dependencies are transitive. Add resource conflicts after closure.
    for k in 0..tasks.len() {
        let upstream = rules[k].upstream;
        for rule in &mut rules {
            if rule.upstream & (1 << k) != 0 {
                rule.upstream |= upstream;
            }
        }
    }
    let locks: Vec<Vec<_>> = tasks
        .iter()
        .map(|t| {
            t.resources
                .iter()
                .map(|r| crate::resources::key(r))
                .collect()
        })
        .collect();
    for (i, names) in locks.iter().enumerate() {
        for (j, other) in locks[..i].iter().enumerate() {
            if names.iter().any(|key| other.contains(key)) {
                rules[i].locks |= 1 << j;
                rules[j].locks |= 1 << i;
            }
        }
    }
    rules
}

fn width(rules: &[Constraints]) -> usize {
    (1usize..(1usize << rules.len()))
        .filter(|&set| {
            rules
                .iter()
                .enumerate()
                .all(|(i, rule)| set & (1 << i) == 0 || set & (rule.upstream | rule.locks) == 0)
        })
        .map(|set| set.count_ones() as usize)
        .max()
        .unwrap_or(1)
}

/// Upper bound for a validated plan. The executor still acquires real locks.
pub fn capacity(plan: &Plan) -> usize {
    width(&constraints(&plan.tasks)).min(plan.max_parallel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_graph_and_resource_conflicts_limit_width() {
        let mut plan: Plan = serde_json::from_value(json!({"max_parallel":4,"tasks":[
            {"id":"a","prompt":"a","depends_on":["b"]},
            {"id":"b","prompt":"b","depends_on":["c"]},
            {"id":"c","prompt":"c","resources":["src/A.rs"]},
            {"id":"d","prompt":"d","resources":["src/a.rs"]}
        ]}))
        .unwrap();
        assert_eq!(capacity(&plan), 2);
        plan.tasks[0].depends_on.clear();
        assert_eq!(capacity(&plan), 3);
        plan.tasks[1].depends_on.clear();
        assert_eq!(capacity(&plan), 3);
        plan.tasks[3].resources.clear();
        assert_eq!(capacity(&plan), 4);
        plan.max_parallel = 1;
        assert_eq!(capacity(&plan), 1);
    }
}
