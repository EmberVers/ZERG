mod batch;
mod bridge;
mod brief;
mod context;
mod driver;
mod execute;
mod hook;
mod identity;
mod index;
mod jobs;
mod journal;
mod mcp;
mod plan;
mod resources;
mod resume;
mod role;
mod routing;
mod scope;
mod store;
mod team;

use anyhow::{Context as _, Result, bail, ensure};
pub use identity::Context;
use serde_json::{Value, json};
use std::{
    env,
    io::{self, Read},
    path::PathBuf,
};

fn input_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn tool(name: &str, desc: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": desc,
        "inputSchema": input_schema(properties, required)
    })
}

fn tools() -> Vec<Value> {
    let mut list = vec![tool(
        "zerg_info",
        "Project, session, role, version.",
        json!({}),
        &[],
    )];
    context::register(&mut list);
    batch::register(&mut list);
    jobs::register(&mut list);
    if env::var("SWARM_ALLOW_RUN").as_deref() == Ok("1") {
        bridge::register(&mut list);
        role::register(&mut list);
    }
    hook::register(&mut list);
    list.push(tool(
        "zerg_resume",
        "Restore session history as untrusted data.",
        json!({}),
        &[],
    ));
    list.push(tool(
        "zerg_stats",
        "Session byte and event counts.",
        json!({}),
        &[],
    ));
    list
}
fn dispatch(ctx: &Context, name: &str, args: Value) -> Result<Value> {
    let fields = args.as_object().context("arguments must be an object")?;
    if matches!(name, "zerg_info" | "zerg_resume") {
        ensure!(fields.is_empty(), "当前会话查询不接受参数");
    }
    match name {
        "zerg_info" => Ok(json!({
            "project":ctx.project, "session":ctx.session, "root":ctx.root,
            "version":env!("CARGO_PKG_VERSION"), "role":role::name(ctx)?
        })),
        // Local calls have no host binding. Only the MCP transport can supply it.
        "zerg_role" => role::call(ctx, &args, false),
        "zerg_hook" => hook::call(ctx, args),
        "zerg_batch" => batch::call(ctx, args),
        "zerg_resume" => resume::snapshot(ctx),
        "zerg_stats" => {
            let mut totals = journal::stats(ctx)?;
            let (sources, chunks) = index::counts(ctx)?;
            totals["sources"] = json!(sources);
            totals["chunks"] = json!(chunks);
            Ok(totals)
        }
        "zerg_run" | "zerg_wait" | "zerg_status" | "zerg_result" | "zerg_control" => {
            jobs::call(ctx, name, args)
        }
        "zerg_team" => {
            ensure!(
                env::var("SWARM_ALLOW_RUN").as_deref() == Ok("1"),
                "background execution disabled"
            );
            team::call(ctx, args)
        }
        _ => {
            let result = context::call(ctx, name, args);
            // A journal error must not cause a completed command to be retried.
            let log = match (&result, name) {
                (Ok(v), "zerg_execute") => journal::record(
                    ctx,
                    "execute",
                    &format!(
                        "exit={} timeout={} source={}",
                        v["exit_code"], v["timed_out"], v["source"]
                    ),
                    v["bytes"].as_u64().unwrap_or(0),
                    serde_json::to_vec(v)?.len() as u64,
                ),
                (Ok(v), "zerg_index") => {
                    journal::record(ctx, "index", &format!("source={}", v["source"]), 0, 0)
                }
                (Ok(_), "zerg_search") => journal::record(ctx, "search", "search", 0, 0),
                (Err(_), _) => journal::record(ctx, "error", "tool call failed", 0, 0),
                _ => Ok(()),
            };
            if log.is_err() {
                eprintln!("ZERG journal unavailable");
            }
            result
        }
    }
}
fn input() -> Result<Value> {
    let mut raw = String::new();
    io::stdin()
        .take(8 * 1024 * 1024 + 1)
        .read_to_string(&mut raw)?;
    ensure!(raw.len() <= 8 * 1024 * 1024, "input too large");
    serde_json::from_str(&raw).context("invalid JSON")
}
fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let mut root = env::current_dir()?;
    let mut session = None;
    let mut home = None;
    let cmd = loop {
        let Some(k) = args.next() else {
            break "help".to_string();
        };
        match k.as_str() {
            "--project" => root = PathBuf::from(args.next().context("missing project path")?),
            "--session" => session = Some(args.next().context("missing session")?),
            "--home" => home = Some(PathBuf::from(args.next().context("missing home")?)),
            _ => break k,
        }
    };
    if matches!(cmd.as_str(), "help" | "--help" | "-h") {
        println!(
            "zerg [--project DIR] [--home DIR] [--session ID] mcp | hook | tools | call NAME [JSON]"
        );
        return Ok(());
    }
    if cmd == "hook" {
        let reply = input()
            .and_then(|event| hook::handle(event, home))
            .unwrap_or_else(|_| json!({}));
        println!("{reply}");
        return Ok(());
    }
    let pinned = session.is_some();
    let ctx = Context::new(&root, session, home)?;
    let out = match cmd.as_str() {
        "mcp" => return mcp::serve(&ctx, pinned),
        "worker" => return jobs::worker(&ctx, &args.next().context("missing run ID")?),
        "fork-worker" => return team::forks::worker(&ctx, &args.next().context("missing run ID")?),
        "tools" => json!(tools()),
        "call" => {
            let key = args.next().context("provide a tool name")?;
            let raw = match args.next() {
                Some(j) => serde_json::from_str(&j)?,
                None => input()?,
            };
            dispatch(&ctx, &key, raw)?
        }
        _ => bail!("unknown command {cmd}"),
    };
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}
