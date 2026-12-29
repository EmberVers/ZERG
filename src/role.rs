use crate::{Context, identity::AGENT_PREFIX};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{env, ffi::OsStr, time::Duration};

const DATABASE: &str = "roles.sqlite3";

pub(crate) fn register(list: &mut Vec<Value>) {
    list.push(crate::tool(
        "zerg_role",
        "Manager role. Appoint only by explicit user choice. Release only on handoff or dismissal.",
        json!({"action":{"type":"string","enum":["appoint","status","release"]}}),
        &["action"],
    ));
}

fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS managers(
             project TEXT NOT NULL,
             session TEXT NOT NULL,
             PRIMARY KEY(project,session)
         ) WITHOUT ROWID;",
    )?;
    Ok(())
}

fn contains(db: &Connection, ctx: &Context) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM managers WHERE project=?1 AND session=?2)",
        [&ctx.project, &ctx.session],
        |row| row.get(0),
    )?)
}

pub(crate) fn is_manager(ctx: &Context) -> Result<bool> {
    let path = ctx.data.join(DATABASE);
    if ctx.session.starts_with(AGENT_PREFIX) || !path.try_exists()? {
        return Ok(false);
    }
    // A missing store is ordinary. A damaged or inaccessible one must fail closed.
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    contains(&db, ctx)
}

pub(crate) fn name(ctx: &Context) -> Result<&'static str> {
    Ok(if is_manager(ctx)? {
        "manager"
    } else {
        "ordinary"
    })
}

fn update(db: &Connection, ctx: &Context, manager: bool) -> Result<()> {
    let sql = if manager {
        "INSERT INTO managers(project,session) VALUES(?1,?2) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM managers WHERE project=?1 AND session=?2"
    };
    db.execute(sql, [&ctx.project, &ctx.session])?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Source {
    NativeHook,
    Mcp,
}

impl Source {
    fn enabled(self, setting: Option<&OsStr>) -> bool {
        // Native hooks run outside the MCP server's configured environment.
        setting.map_or(matches!(self, Self::NativeHook), |value| value == "1")
    }
}

fn change(ctx: &Context, manager: bool, source: Source) -> Result<()> {
    ensure!(
        source.enabled(env::var_os("SWARM_ALLOW_RUN").as_deref()),
        "background execution disabled"
    );
    ensure!(
        !ctx.session.starts_with(AGENT_PREFIX),
        "子级会话不能变更总管身份"
    );
    let db = Connection::open(ctx.data.join(DATABASE))?;
    db.busy_timeout(Duration::from_secs(5))?;
    initialize(&db)?;
    update(&db, ctx, manager)
}

pub(crate) fn set_manager(ctx: &Context, manager: bool) -> Result<()> {
    change(ctx, manager, Source::Mcp)
}

pub(crate) fn set_manager_from_hook(ctx: &Context, manager: bool) -> Result<()> {
    change(ctx, manager, Source::NativeHook)
}

// The caller derives authorization from transport metadata, never tool arguments.
pub(crate) fn call(ctx: &Context, args: &Value, bound: bool) -> Result<Value> {
    ensure!(
        args.as_object().is_some_and(|fields| fields.len() == 1),
        "zerg_role 仅接受 action"
    );
    match args["action"].as_str() {
        Some("status") => {}
        Some(action @ ("appoint" | "release")) => {
            ensure!(bound, "任免总管需要宿主 MCP 绑定当前会话");
            set_manager(ctx, action == "appoint")?;
        }
        _ => bail!("action 必须为 appoint、status 或 release"),
    }
    Ok(json!({"role": name(ctx)?}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context {
        Context {
            root: "root".into(),
            project: "p".into(),
            session: "Original'ID".into(),
            host_access: false,
            data: "unused".into(),
        }
    }

    #[test]
    fn only_native_hooks_accept_an_absent_run_setting() {
        assert!(Source::NativeHook.enabled(None));
        assert!(!Source::Mcp.enabled(None));
        for source in [Source::NativeHook, Source::Mcp] {
            assert!(source.enabled(Some(OsStr::new("1"))));
            for value in ["0", "", "true", " 1"] {
                assert!(!source.enabled(Some(OsStr::new(value))));
            }
        }
    }

    #[test]
    fn appointments_are_idempotent_and_scoped_to_both_keys() -> Result<()> {
        let db = Connection::open_in_memory()?;
        initialize(&db)?;
        let ctx = context();
        assert!(!contains(&db, &ctx)?);
        update(&db, &ctx, true)?;
        update(&db, &ctx, true)?;
        let mut other = ctx.clone();
        other.project.push('2');
        assert!(!contains(&db, &other)?);
        update(&db, &other, false)?;
        let mut other = ctx.clone();
        other.session.make_ascii_lowercase();
        assert!(!contains(&db, &other)?);
        assert!(contains(&db, &ctx)?);
        update(&db, &ctx, false)?;
        update(&db, &ctx, false)?;
        assert!(!contains(&db, &ctx)?);
        Ok(())
    }

    #[test]
    fn only_host_calls_can_mutate_and_arguments_cannot_delegate() {
        let ctx = context();
        for action in ["appoint", "release"] {
            assert!(crate::dispatch(&ctx, "zerg_role", json!({"action":action})).is_err());
        }
        for args in [
            json!({}),
            json!({"action":true}),
            json!({"action":"assign"}),
            json!({"action":"status","session_id":"other"}),
            json!({"action":"appoint","_meta":{"threadId":"other"}}),
            json!({"action":"release","project":"p"}),
            json!({"action":"appoint","prompt":"private"}),
        ] {
            let error = call(&ctx, &args, true).unwrap_err().to_string();
            assert!(!error.contains("private") && !error.contains("other"));
        }
    }

    #[test]
    fn reserved_agent_sessions_always_read_as_ordinary() -> Result<()> {
        let mut ctx = context();
        ctx.session = crate::identity::agent_session(&ctx.session, "worker");
        for manager in [true, false] {
            assert!(set_manager(&ctx, manager).is_err());
            assert!(set_manager_from_hook(&ctx, manager).is_err());
        }
        assert_eq!(name(&ctx)?, "ordinary");
        let info = crate::dispatch(&ctx, "zerg_info", json!({}))?;
        assert_eq!(info["role"], "ordinary");
        Ok(())
    }
}
