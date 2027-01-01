//! One database per project. The team state machine authorizes individual sessions.
use super::{Team, forks, receipt};
use crate::{Context, resources};
use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::time::Duration;

const DATABASE: &str = "teams.sqlite3";

// 0.10 readers ignore unknown Team fields and can otherwise cancel or revise a
// live fork. Use a distinct outer shape, keeping legacy records byte compatible.
fn encode(team: &Team) -> Result<String> {
    if team.fork.is_some() {
        #[derive(serde::Serialize)]
        struct ForkRecord<'a> {
            forks_v1: &'a Team,
        }
        return Ok(serde_json::to_string(&ForkRecord { forks_v1: team })?);
    }
    Ok(serde_json::to_string(team)?)
}

fn decode(body: &str) -> Result<Team> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Record {
        Fork { forks_v1: Team },
        Sidebar(Team),
    }
    match serde_json::from_str(body)? {
        Record::Fork { forks_v1: team } if team.fork.is_some() => Ok(team),
        Record::Sidebar(team) if team.fork.is_none() => Ok(team),
        _ => anyhow::bail!("计划类型与快照不匹配"),
    }
}

fn open(ctx: &Context, create: bool) -> Result<Connection> {
    let mut flags = OpenFlags::default();
    if !create {
        flags.remove(OpenFlags::SQLITE_OPEN_CREATE);
    }
    let db = Connection::open_with_flags(ctx.data.join(DATABASE), flags)
        .context("无法打开当前项目的模块负责人计划库")?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

// Only create needs the schema check. NULL request IDs never deduplicate.
fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS teams(
             seq INTEGER PRIMARY KEY,
             run_id TEXT UNIQUE NOT NULL,
             owner TEXT NOT NULL,
             request_id TEXT,
             status TEXT NOT NULL,
             completed INTEGER NOT NULL,
             total INTEGER NOT NULL,
             ready INTEGER NOT NULL,
             body TEXT NOT NULL,
             UNIQUE(owner,request_id)
         );
         CREATE INDEX IF NOT EXISTS teams_owner ON teams(owner, seq);
         CREATE TABLE IF NOT EXISTS writes(
             path TEXT PRIMARY KEY NOT NULL,
             run_id TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS writes_run ON writes(run_id);",
    )?;
    Ok(())
}

fn reserve(db: &Connection, run_id: &str, name: &str) -> Result<()> {
    // Match complete path components in either direction. '%' and '_' are literal.
    let key = resources::key(name);
    let added = db.execute(
        "INSERT INTO writes(path,run_id)
         SELECT ?1,?2 WHERE NOT EXISTS(
             SELECT 1 FROM writes
             WHERE instr(path || '/', ?1 || '/') = 1 OR instr(?1 || '/', path || '/') = 1
         )",
        params![key, run_id],
    )?;
    ensure!(added == 1, "计划写资源冲突，请先确认现有计划已停笔并结束");
    Ok(())
}

pub(super) fn create(ctx: &Context, mut team: Team) -> Result<Team> {
    ensure!(team.owner == ctx.session, "计划创建者不匹配");
    let mut db = open(ctx, true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize(&tx)?;
    let previous: Option<String> = tx
        .query_row(
            "SELECT body FROM teams WHERE owner=?1 AND request_id=?2",
            params![team.owner, team.plan.request_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(body) = previous {
        let saved = decode(&body)?;
        ensure!(
            saved.owner == ctx.session
                && saved.intent == team.intent
                && saved.fork.as_ref().map(|s| &s.counts) == team.fork.as_ref().map(|s| &s.counts)
                && serde_json::to_vec(&saved.plan)? == serde_json::to_vec(&team.plan)?,
            "request_id 已用于不同的计划"
        );
        tx.commit()?;
        return Ok(saved);
    }
    // Reserve first so an overlapping run cannot finish during capture and
    // supply this run's changes. A failed inspection rolls back every reservation.
    for task in team.plan.tasks.iter().filter(|task| task.writable) {
        for name in &task.resources {
            reserve(&tx, &team.run_id, name)?;
        }
    }
    // Both topologies commit here before invitations escape or a worker starts.
    if team.plan.tasks.iter().any(|t| t.writable) && crate::role::is_manager(ctx)? {
        team.baseline = Some(receipt::capture(ctx, &team, |_| true)?);
        if let Some(state) = &mut team.fork {
            state.refresh_start();
        }
    }
    tx.execute(
        "INSERT INTO teams(run_id,owner,request_id,status,completed,total,ready,body)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            team.run_id,
            team.owner,
            team.plan.request_id,
            team.status(),
            team.completed(),
            team.progress.len(),
            team.ready(),
            encode(&team)?
        ],
    )?;
    tx.commit()?;
    Ok(team)
}

fn snapshot(db: &Connection, run_id: &str) -> Result<Team> {
    let body: String = db
        .query_row("SELECT body FROM teams WHERE run_id=?1", [run_id], |row| {
            row.get(0)
        })
        .optional()?
        .context("当前项目未找到该计划")?;
    let team = decode(&body)?;
    ensure!(
        team.run_id == run_id
            && !team.progress.is_empty()
            && team.progress.len() == team.plan.tasks.len(),
        "计划快照不完整"
    );
    Ok(team)
}

pub(super) fn load(ctx: &Context, run_id: &str) -> Result<Team> {
    let team = snapshot(&open(ctx, false)?, run_id)?;
    if forks::recover(ctx, &team)? {
        return snapshot(&open(ctx, false)?, run_id);
    }
    Ok(team)
}

// Observe the snapshot and its reservations together. Planning a rework
// (including a dry run) must never recover or cancel the source controller.
pub(super) fn rework_source(ctx: &Context, run_id: &str) -> Result<(Team, bool)> {
    let mut db = open(ctx, false)?;
    let tx = db.transaction()?;
    let reserved = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM writes WHERE run_id=?1)
             FROM teams WHERE run_id=?1 AND owner=?2",
            params![run_id, ctx.session],
            |row| row.get(0),
        )
        .optional()?
        .context("当前项目和会话未创建该计划")?;
    let team = snapshot(&tx, run_id)?;
    ensure!(team.owner == ctx.session, "计划创建者不匹配");
    Ok((team, reserved))
}

pub(crate) enum History {
    Recent,
    Hook,
}

// Read only the projection committed alongside each snapshot. A blocked team
// remains a fallback only while it is in the owner's recent history.
fn latest(db: &Connection, owner: &str, history: History) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(match history {
        History::Recent => {
            "SELECT run_id,status,completed,total,ready FROM teams
             WHERE owner=?1 ORDER BY seq DESC LIMIT 3"
        }
        History::Hook => {
            "SELECT run_id,status,completed,total,ready FROM teams
             WHERE owner=?1 AND (
                 status IN ('delivered','running','issued','pending')
                 OR (status='blocked' AND seq IN (
                     SELECT seq FROM teams WHERE owner=?1 ORDER BY seq DESC LIMIT 3
                 ))
             )
             ORDER BY CASE status WHEN 'delivered' THEN 0 WHEN 'running' THEN 1 WHEN 'blocked' THEN 3 ELSE 2 END, seq DESC LIMIT 3"
        }
    })?;
    stmt.query_map([owner], |row| {
        Ok(json!({
            "run_id": row.get::<_, String>(0)?,
            "status": row.get::<_, String>(1)?,
            "completed": row.get::<_, usize>(2)?,
            "total": row.get::<_, usize>(3)?,
            "ready_to_build": row.get::<_, bool>(4)?
        }))
    })?
    .collect()
}

pub(crate) fn recent(ctx: &Context, history: History) -> Result<Vec<Value>> {
    let path = ctx.data.join(DATABASE);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::ZERO)?;
    match latest(&db, &ctx.session, history) {
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            ) =>
        {
            Ok(Vec::new())
        }
        rows => Ok(rows?),
    }
}

// A resumed module lead can retrieve the original running task even when its
// claim response was lost. This is a read-only projection of the canonical ledger,
// not a new invitation. Only an exact bound session is eligible.
pub(crate) fn running_claims(ctx: &Context) -> Result<Vec<Value>> {
    let path = ctx.data.join(DATABASE);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::ZERO)?;
    let mut stmt = db.prepare(
        "SELECT run_id,body FROM teams WHERE status IN ('running','blocked') ORDER BY seq DESC",
    )?;
    let mut rows = stmt.query([])?;
    let mut claims = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let body: String = row.get(1)?;
        let Ok(team) = decode(&body) else { continue };
        if team.run_id != id || team.fork.is_some() || team.terminal() || team.owner == ctx.session
        {
            continue;
        }
        for (task, p) in team.plan.tasks.iter().zip(&team.progress) {
            if matches!(p.phase, super::Phase::Running)
                && p.thread_id.as_deref() == Some(&ctx.session)
            {
                claims.push(json!({"run_id": id, "task": task.id, "revision": p.revision}));
                if claims.len() == 3 {
                    return Ok(claims);
                }
            }
        }
    }
    Ok(claims)
}

pub(super) fn update(
    ctx: &Context,
    run_id: &str,
    mutate: impl FnOnce(&mut Team) -> Result<Value>,
) -> Result<Value> {
    let mut db = open(ctx, false)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut team = snapshot(&tx, run_id)?;
    let result = mutate(&mut team)?;
    tx.execute(
        "UPDATE teams SET status=?2,completed=?3,ready=?4,body=?5 WHERE run_id=?1",
        params![
            run_id,
            team.status(),
            team.completed(),
            team.ready(),
            encode(&team)?
        ],
    )?;
    if team.terminal() {
        tx.execute("DELETE FROM writes WHERE run_id=?1", [run_id])?;
    }
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_reads_three_owner_rows_without_decoding_private_snapshots() -> Result<()> {
        let db = Connection::open_in_memory()?;
        initialize(&db)?;
        for (run_id, owner) in [("1", "a"), ("2", "a"), ("3", "a"), ("4", "a"), ("5", "b")] {
            db.execute(
                "INSERT INTO teams(run_id,owner,status,completed,total,ready,body)
                 VALUES(?1,?2,'running',1,2,0,'private')",
                [run_id, owner],
            )?;
        }
        let expected = ["4", "3", "2"].map(|id| {
            json!({
                "run_id":id, "status":"running", "completed":1, "total":2, "ready_to_build":false
            })
        });
        assert_eq!(latest(&db, "a", History::Recent)?, expected);
        assert!(latest(&db, "unknown", History::Recent)?.is_empty());
        Ok(())
    }

    #[test]
    fn hook_finds_open_work_beyond_recent_history_without_reviving_old_blocks() -> Result<()> {
        let db = Connection::open_in_memory()?;
        initialize(&db)?;
        db.execute_batch(
            "INSERT INTO teams(run_id,owner,status,completed,total,ready,body) VALUES
             ('old','a','blocked',0,1,0,'private'),
             ('work','a','delivered',1,1,1,'private'),
             ('done','a','accepted',1,1,0,'private'),
             ('stop','a','cancelled',0,1,0,'private'),
             ('last','a','accepted',1,1,0,'private'),
             ('other','b','running',0,1,0,'private');",
        )?;
        let hook = || latest(&db, "a", History::Hook);
        let recent = latest(&db, "a", History::Recent)?;
        assert_eq!(recent.len(), 3);
        assert_eq!(recent[0]["run_id"], "last");
        assert_eq!(hook()?[0]["run_id"], "work");
        db.execute("UPDATE teams SET status='blocked' WHERE run_id='last'", [])?;
        db.execute(
            "UPDATE teams SET status='running',completed=0,ready=0 WHERE run_id='work'",
            [],
        )?;
        assert_eq!(hook()?[0]["run_id"], "work");
        db.execute(
            "UPDATE teams SET status='cancelled' WHERE run_id='work'",
            [],
        )?;
        assert_eq!(hook()?[0]["run_id"], "last");
        db.execute(
            "UPDATE teams SET status='cancelled' WHERE run_id='last'",
            [],
        )?;
        assert!(hook()?.is_empty());
        Ok(())
    }

    #[test]
    fn write_conflicts_are_component_aware_and_roll_back() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        initialize(&db)?;
        reserve(&db, "a", r"Src\A_%.rs")?;
        for name in ["src", "src/./a_%.rs", "src/a_%.rs/x"] {
            let tx = db.transaction()?;
            reserve(&tx, "b", "src/a10.rs")?;
            assert!(reserve(&tx, "b", name).is_err());
            tx.rollback()?;
        }
        reserve(&db, "c", "src/a_%.rs.bak")?;
        Ok(())
    }
}
