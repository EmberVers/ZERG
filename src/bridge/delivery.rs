use super::BRIEF_BYTES;
use crate::{Context, context::checked_candidate, jobs::Task, scope};
use anyhow::{Context as _, Result, ensure};

// These fields are visible in status. Reject pasted blocks without echoing them.
fn check_brief(field: &str, text: &str) -> Result<()> {
    ensure!(
        text.len() <= BRIEF_BYTES && !text.trim().is_empty(),
        "{field} must be nonblank and at most {BRIEF_BYTES} UTF-8 bytes"
    );
    let lower = text.to_ascii_lowercase();
    let pasted = [
        "```",
        "~~~",
        "<pre>",
        "<pre ",
        "<code>",
        "<code ",
        "*** begin patch",
        "diff --git ",
        // Also reject a copied claim or issue response, even without a fence.
        r#""ticket":"#,
        super::TICKET_PREFIX,
    ];
    let has_control = text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'));
    ensure!(
        !has_control && !pasted.iter().any(|marker| lower.contains(*marker)),
        "{field} requires a plain-text brief without source blocks, logs or tickets"
    );
    Ok(())
}

pub(crate) fn validate_briefs(summary: &str, evidence: &str) -> Result<()> {
    check_brief("summary", summary)?;
    check_brief("evidence", evidence)
}

pub fn validate_delivery(
    ctx: &Context,
    task: &Task,
    blocked: bool,
    summary: &str,
    evidence: &str,
) -> Result<()> {
    validate_briefs(summary, evidence)?;
    validate_files(ctx, task, blocked)
}

pub(crate) fn validate_files(ctx: &Context, task: &Task, blocked: bool) -> Result<()> {
    if blocked || !task.writable {
        return Ok(());
    }

    // Scope permits missing paths at planning time. Recheck every component
    // at handoff, now requiring an existing file, without reading its contents.
    for (name, relative) in scope::write_paths(&task.resources)? {
        let path = checked_candidate(ctx, relative.as_ref(), false)
            .with_context(|| format!("missing or unsafe delivery file: {name}"))?
            .path;
        let metadata = path.symlink_metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() > 0,
            "expected a nonempty regular delivery file: {name}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn brief_counts_raw_bytes_and_does_not_echo_rejected_text() {
        let limit = "证".repeat(BRIEF_BYTES / 3);
        check_brief("summary", &limit).unwrap();
        check_brief("evidence", "已复核\r\n    普通说明\n\t补充依据").unwrap();
        let over = limit + " ";
        for value in [
            "  \n",
            &over,
            "```rs\nprivate\n```",
            "~~~",
            "    *** Begin Patch\nprivate",
            "\tdiff --git private",
            "<PRE>private",
            r#"{"action":"claim","ticket":"private"}"#,
            "票据 zerg-claim-private",
            "a\0b",
        ] {
            let err = check_brief("summary", value).unwrap_err();
            assert!(!err.to_string().contains("private"));
        }
    }

    #[test]
    fn only_successful_writes_require_all_declared_files() {
        let ctx = Context {
            root: env!("CARGO_MANIFEST_DIR").into(),
            project: String::new(),
            session: String::new(),
            host_access: false,
            data: Default::default(),
        };
        let mut task: Task = serde_json::from_value(json!({
            "id": "one", "prompt": "inspect", "writable": true,
            "resources": [r"src\scope.rs", "Cargo.toml"]
        }))
        .unwrap();
        let report =
            |task: &Task, blocked| validate_delivery(&ctx, task, blocked, "done", "src/scope.rs");
        report(&task, false).unwrap();
        for invalid in ["missing-delivery-file.test", "src/../Cargo.toml", "src"] {
            task.resources[1] = invalid.into();
            assert!(report(&task, false).is_err());
        }
        task.resources[1] = "missing-delivery-file.test".into();
        report(&task, true).unwrap();
        assert!(validate_delivery(&ctx, &task, true, "blocked", "```").is_err());
        task.writable = false;
        report(&task, false).unwrap();
        assert!(validate_delivery(&ctx, &task, false, "", "src/scope.rs").is_err());
    }
}
