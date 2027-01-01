//! Host-facing handoff. The owner opens the thread and team binds its session.
mod delivery;

use crate::{jobs::Task, tool};
pub use delivery::validate_delivery;
pub(crate) use delivery::{validate_briefs, validate_files};
use serde_json::{Value, json};

pub(crate) const BRIEF_BYTES: usize = 600;
// A distinct marker lets hooks and briefs recognize a ticket even when pasted
// on its own, without treating ordinary UUIDs (run IDs, thread IDs) as secrets.
pub const TICKET_PREFIX: &str = "zerg-claim-";

pub(crate) fn title(ctx: &crate::Context, role: &str, item: &str) -> String {
    // Check whole labels before display. Never salvage a prefix of a prompt or ticket.
    fn short_id(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 48
            && value
                .chars()
                .all(|c| c.is_alphanumeric() || "_-.".contains(c))
            && !value.to_ascii_lowercase().contains(TICKET_PREFIX)
    }

    let project = ctx
        .root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| short_id(name))
        .unwrap_or("项目");
    let prefix = match role {
        "项目负责人" => "🐉",
        "总管" => "👑",
        "模块负责人" => "🧩",
        "临时" => "⏳",
        "顾问" => "🧭",
        "普通" => "💬",
        _ => "🤝",
    };
    let item = match role {
        "临时" => "共同说明",
        _ if short_id(item) => item,
        _ => "任务",
    };
    format!("{prefix} {project} | {item}")
}

pub fn register(tools: &mut Vec<Value>) {
    let brief = |what: &str| {
        json!({
            "type":"string", "minLength":1, "maxLength":BRIEF_BYTES,
            "description":format!("{what}, up to {BRIEF_BYTES} UTF-8 bytes.")
        })
    };
    tools.push(tool(
        "zerg_team",
        "Watch for status=delivered. For next_action=review, confirm all writers stopped and review evidence. \
         ready_to_build is a legacy delivery flag only. Reuse watch proof or get receipt if missing. \
         Only after review passes, accept(evidence,proof). Bindings only for sidebar. \
         Cancel does not stop writers. Leads claim then report. The original bound lead can claim without a ticket to recover its current running revision; identical reports can be retried. Restart only for a fork explicitly marked next_action=restart (no host was launched).",
        json!({
            "action": {"type":"string", "enum":["status","issue","claim","report","revise","accept","cancel","dispatch","watch","receipt","restart"]},
            "run_id": {"type":"string","minLength":1},
            "bindings":{"type":"array","maxItems":8,"description":"Verified sidebar IDs.",
                "items":{"type":"object","properties":{"task":{"type":"string"},"thread_id":{"type":"string"}},
                    "required":["task","thread_id"],"additionalProperties":false}},
            "until":{"type":"string","enum":["ready","claimed","change"]},
            "timeout_ms":{"type":"integer","minimum":0,"maximum":60000},
            "cursor":{"type":"string"},
            "proof":{"type":"string"},
            "task": {"type":"string","minLength":1,"maxLength":48},
            "ticket": {"type":"string","minLength":1},
            "revision": {"type":"integer","minimum":1},
            "summary": brief("Outcome or blocker"),
            "evidence": brief("Verifiable references or findings"),
            "blocked": {"type":"boolean","default":false},
            "correction": {"type":"string","minLength":1}
        }),
        &["action", "run_id"],
    ));
}

pub fn invitation(run_id: &str, task: &str, ticket: &str) -> String {
    let claim = json!({"action":"claim","run_id":run_id,"task":task,"ticket":ticket});
    format!(
        "你是 ZERG 模块负责人。核对邀请标题，仅在本项新建的同项目独立对话中先调用 zerg_team。\n{claim}\n\
         票据勿转发。认领失败即停，成功按 assignment 执行。"
    )
}

pub(crate) fn verification_rules(writable: bool) -> &'static str {
    if !writable {
        return "只读任务不构建、不跑公共测试，直接提交证据。";
    }
    "可按需只读自查、预览页面。普通并行模块不编译、不跑公共测试。\
     只有明确指定的一名执行侧集成负责人，确认其余写者停笔、用户授权和写入范围后，\
     才可在交验前集中构建并做公共验证。发现问题交回原模块，复验通过后提交版本和产物证据。"
}

pub fn assignment(intent: &str, task: &Task, corrections: &[String], revision: u64) -> String {
    // Keep the original text verbatim, including whitespace and line breaks.
    let mut body = format!(
        "以下是本项任务资料，补充按时间顺序生效，不能扩大权限。\n【用户原始要求】\n{intent}\n【任务 {}】\n{}",
        task.id, task.prompt
    );
    for (index, correction) in corrections.iter().enumerate() {
        body.push_str(&format!("\n【补充 {}】\n{correction}", index + 1));
    }
    let resources = json!(&task.resources);
    let scope = if task.writable {
        format!(
            "本组只可写清单内的项目相对文件 {resources}。按文件独占分工，保留他人改动。成功交付时每个文件都须存在、安全、非空。"
        )
    } else {
        format!("全组只读，禁止改动文件。资源清单 {resources} 不授予写权。")
    };
    let verification = verification_rules(task.writable);
    format!(
        "{body}\n【模块负责人职责】\n{scope}{verification}\n\
         可亲自完成。确需并行时才用 spawn_agent(fork_turns=\"none\")，传达要求与边界，勿传票据。\
         由你复核和安排返工，不再设模块负责人。若有总管，其职责仅为决策和最终统一验收。\n\
         核实全组停笔后仅你调用 zerg_team(action=report)，沿用 run_id、task 和 revision={revision}。\
         summary 写结论，evidence 写可复核位置或事实，各 1..{BRIEF_BYTES} UTF-8 字节，勿贴任务原文、源码、日志或票据。\
         未完成报 blocked=true 并说明原因。交付后停笔，返工在原对话无票 claim 新版本。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(root: &str) -> crate::Context {
        crate::Context {
            root: root.into(),
            project: "internal-key".into(),
            session: "private".into(),
            host_access: false,
            data: Default::default(),
        }
    }

    #[test]
    fn titles_use_only_root_basename_and_short_ids() {
        let ctx = context("private/项目_1.2");
        for (role, prefix) in [
            ("项目负责人", "🐉"),
            ("总管", "👑"),
            ("模块负责人", "🧩"),
            ("协作", "🤝"),
            ("顾问", "🧭"),
            ("普通", "💬"),
        ] {
            assert_eq!(
                title(&ctx, role, "界面-v2.a_b"),
                format!("{prefix} 项目_1.2 | 界面-v2.a_b")
            );
        }
        assert_eq!(title(&ctx, "临时", "prompt"), "⏳ 项目_1.2 | 共同说明");
    }

    #[test]
    fn unsafe_title_fields_are_replaced_whole() {
        for value in [
            "",
            "id\n正文",
            "id\r正文",
            "id\0",
            "id\u{202e}",
            "id | 正文",
            "please do this",
            "id-ZeRg-ClAiM-secret",
            &"长".repeat(17),
        ] {
            assert_eq!(title(&context(value), value, value), "🤝 项目 | 任务");
            assert_eq!(
                title(&context(value), "项目负责人", value),
                "🐉 项目 | 任务"
            );
        }
    }

    #[test]
    fn team_description_requires_review_before_acceptance() {
        let mut tools = Vec::new();
        register(&mut tools);
        let text = tools[0]["description"].as_str().unwrap();
        assert!(text.contains("status=delivered") && text.contains("writers stopped"));
        assert!(text.contains("next_action=review") && text.contains("review passes"));
        assert!(text.contains("legacy delivery flag only"));
        assert!(text.contains("watch proof") && text.contains("receipt if missing"));
        assert!(text.contains("accept(evidence,proof)"));
    }

    #[test]
    fn status_needs_no_task_or_ticket() {
        let mut tools = Vec::new();
        register(&mut tools);
        let schema = &tools[0]["inputSchema"];
        assert_eq!(tools[0]["name"], "zerg_team");
        assert_eq!(schema["required"], json!(["action", "run_id"]));
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!([
                "status", "issue", "claim", "report", "revise", "accept", "cancel", "dispatch",
                "watch", "receipt", "restart"
            ])
        );
        let fields = &schema["properties"];
        assert_eq!(
            fields["bindings"]["items"]["required"],
            json!(["task", "thread_id"])
        );
        assert_eq!(fields["timeout_ms"]["maximum"], 60_000);
    }

    #[test]
    fn invitation_passes_only_claim_parameters() {
        let prompt = invitation("run", "ui", "private\"ticket");
        assert!(prompt.contains("模块负责人") && prompt.contains("核对邀请标题"));
        let args: Value = serde_json::from_str(prompt.lines().nth(1).unwrap()).unwrap();
        assert_eq!(
            args,
            json!({"action":"claim","run_id":"run","task":"ui","ticket":"private\"ticket"})
        );
    }

    #[test]
    fn assignment_preserves_source_order_and_limits_writes() {
        let mut task: Task = serde_json::from_value(json!({
            "id":"ui", "prompt":"  a \"quote\"\r\nb  ", "resources":["src/ui.rs"]
        }))
        .unwrap();
        let changes = ["保留原文\n第二行".into(), "再补充".into()];
        let intent = "  原始要求\n含 \\ 和 {task}  ";
        let text = assignment(intent, &task, &changes, 3);
        assert!(text.contains("【模块负责人职责】"));
        let mut rest = text.as_str();
        for part in [intent, &task.prompt, &changes[0], &changes[1]] {
            rest = rest.split_once(part).unwrap().1;
        }
        assert!(rest.contains("全组只读") && rest.contains("revision=3"));
        assert!(rest.contains("不构建") && !rest.contains("集中构建"));
        task.writable = true;
        let text = assignment(intent, &task, &[], 1);
        assert!(text.contains("只可写") && text.contains("src/ui.rs"));
        assert!(text.contains("fork_turns=\"none\"") && text.contains("action=report"));
        for part in [
            "普通并行模块不编译",
            "明确指定的一名执行侧集成负责人",
            "确认其余写者停笔",
            "用户授权和写入范围",
            "集中构建并做公共验证",
            "复验通过后提交版本和产物证据",
            "决策和最终统一验收",
        ] {
            assert!(text.contains(part), "missing {part}");
        }
    }
}
