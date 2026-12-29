use std::collections::{BTreeMap, HashSet};

use serde_json::Value;
use sha2::{Digest, Sha256};

const MAX_ITEMS: usize = 4096;
const MAX_FAILURES: usize = 512;

// Hash the entire ID or path so truncating a diagnostic never merges files.
type Key = [u8; 32];

#[derive(Default)]
pub(super) struct Patches {
    seen: HashSet<Key>,
    pending: BTreeMap<Key, String>,
    overflow: bool,
}

impl Patches {
    pub(super) fn observe(&mut self, item: &Value) {
        if self.overflow || item["type"] != "fileChange" {
            return;
        }
        // turn/completed may replay only part of the item/completed stream.
        if let Some(id) = item["id"].as_str().filter(|id| !id.trim().is_empty()) {
            if !self.seen.insert(Sha256::digest(id).into()) {
                return;
            }
            if self.seen.len() > MAX_ITEMS {
                self.overflow = true;
                return;
            }
        }

        let status = item["status"]
            .as_str()
            .filter(|s| {
                (1..=32).contains(&s.len())
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
            .unwrap_or("unknown");
        let Some(changes) = item["changes"].as_array().filter(|a| !a.is_empty()) else {
            self.change(status, "");
            return;
        };
        for change in changes {
            let path = change["path"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                .unwrap_or_default();
            self.change(status, path);
            if self.overflow {
                break;
            }
        }
    }

    fn change(&mut self, status: &str, path: &str) {
        #[cfg(windows)]
        let key: Key = Sha256::digest(path.replace('\\', "/")).into();
        #[cfg(not(windows))]
        let key: Key = Sha256::digest(path).into();
        if status == "completed" {
            // A pathless success cannot establish which file was repaired.
            if !path.is_empty() {
                self.pending.remove(&key);
            }
            return;
        }
        let label = if path.is_empty() {
            "<unknown path>".to_owned()
        } else if let Some((start, ch)) = path.char_indices().rev().nth(120) {
            format!("…{}", &path[start + ch.len_utf8()..])
        } else {
            path.to_owned()
        };
        self.pending.insert(key, format!("{status} {label}"));
        self.overflow = self.pending.len() > MAX_FAILURES;
    }

    pub(super) fn failure(&self) -> Option<String> {
        let mut issues: Vec<_> = self.pending.values().take(3).map(String::as_str).collect();
        if self.pending.len() > issues.len() {
            issues.push("…");
        }
        if self.overflow {
            issues.push("tracking limit exceeded");
        }
        (!issues.is_empty()).then(|| format!("fileChange {}", issues.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(id: &str, status: &str, path: &str) -> Value {
        json!({"type":"fileChange","id":id,"status":status,"changes":[{"path":path}]})
    }

    #[test]
    fn partial_replay_cannot_undo_recovery_or_hide_a_new_failure() {
        let mut patches = Patches::default();
        let failed = item("1", "failed", "a");
        let fixed = item("2", "completed", "a");
        for event in [&failed, &fixed, &failed] {
            patches.observe(event);
        }
        assert_eq!(patches.failure(), None);
        patches.observe(&item("3", "declined", "a"));
        patches.observe(&fixed);
        assert_eq!(patches.failure().as_deref(), Some("fileChange declined a"));
    }

    #[test]
    fn only_completed_clears_each_matching_path() {
        let mut patches = Patches::default();
        patches.observe(&json!({"type":"fileChange","status":"failed",
            "changes":[{"path":"a"},{"path":"b","diff":"private"}]}));
        patches.observe(&item("1", "completed", "a"));
        patches.observe(&item("2", "completed", "other/b"));
        assert_eq!(patches.failure().as_deref(), Some("fileChange failed b"));
        patches.observe(&item("3", "unexpected", "b"));
        assert_eq!(
            patches.failure().as_deref(),
            Some("fileChange unexpected b")
        );
        patches.observe(&item("4", "completed", "b"));
        assert_eq!(patches.failure(), None);
    }

    #[test]
    fn malformed_items_do_not_disclose_free_text_or_clear_unknown_paths() {
        let mut patches = Patches::default();
        patches.observe(&json!({"type":"commandExecution","status":"failed"}));
        assert_eq!(patches.failure(), None);
        patches.observe(&json!({"type":"fileChange","status":"private error","changes":[]}));
        patches.observe(&json!({"type":"fileChange","message":"private",
            "changes":[{},{"path":"  "}]}));
        patches.observe(&item("1", "completed", ""));
        patches.observe(&item("2", "completed", "a"));
        assert_eq!(
            patches.failure().as_deref(),
            Some("fileChange unknown <unknown path>")
        );
    }

    #[test]
    fn long_paths_with_identical_display_tails_are_distinct() {
        let mut patches = Patches::default();
        let tail = "目录/".repeat(200) + "a.rs";
        patches.observe(&item("1", "failed", &format!("a/{tail}")));
        patches.observe(&item("2", "completed", &format!("b/{tail}")));
        let message = patches.failure().unwrap();
        assert!(message.ends_with("a.rs") && message.chars().count() < 150);
        patches.observe(&item("3", "completed", &format!("a/{tail}")));
        assert_eq!(patches.failure(), None);
    }

    #[test]
    fn excess_failures_cannot_be_silently_dropped() {
        let mut patches = Patches::default();
        for i in 0..=MAX_FAILURES {
            patches.observe(&item("", "failed", &i.to_string()));
        }
        patches.observe(&item("", "completed", "0"));
        assert!(patches.failure().unwrap().contains("limit"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_accept_both_separators() {
        let mut patches = Patches::default();
        patches.observe(&item("1", "failed", r"D:\root\a"));
        patches.observe(&item("2", "completed", "D:/root/a"));
        assert_eq!(patches.failure(), None);
    }
}
