use crate::Context;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::time::Duration;

pub fn record(
    ctx: &Context,
    kind: &str,
    summary: &str,
    input_bytes: u64,
    returned_bytes: u64,
) -> Result<()> {
    append(
        &open(ctx)?,
        &ctx.session,
        kind,
        summary,
        input_bytes,
        returned_bytes,
    )
}

pub fn resume(ctx: &Context) -> Result<Value> {
    snapshot(&mut open(ctx)?, &ctx.session)
}

pub fn stats(ctx: &Context) -> Result<Value> {
    totals(&open(ctx)?, &ctx.session)
}

fn open(ctx: &Context) -> Result<Connection> {
    initialize(Connection::open(ctx.data.join("journal.sqlite3"))?)
}

fn initialize(db: Connection) -> Result<Connection> {
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS events(
             seq INTEGER PRIMARY KEY,
             session TEXT NOT NULL,
             kind TEXT NOT NULL,
             summary TEXT NOT NULL,
             produced_bytes INTEGER NOT NULL,
             returned_bytes INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS events_session ON events(session);
         CREATE INDEX IF NOT EXISTS events_tasks ON events(session) WHERE kind='task';",
    )?;
    Ok(db)
}

fn append(
    db: &Connection,
    session: &str,
    kind: &str,
    summary: &str,
    input_bytes: u64,
    returned_bytes: u64,
) -> Result<()> {
    let summary = &summary[..summary.floor_char_boundary(512)];
    db.execute(
        "INSERT INTO events(session,kind,summary,produced_bytes,returned_bytes)
         VALUES(?1,?2,?3,?4,?5)",
        params![session, kind, summary, input_bytes, returned_bytes],
    )?;
    Ok(())
}

fn snapshot(db: &mut Connection, session: &str) -> Result<Value> {
    // Keep the task and the tail consistent even when a hook appends concurrently.
    let tx = db.transaction()?;
    let latest_task: Option<String> = tx
        .query_row(
            "SELECT summary FROM events WHERE session=?1 AND kind='task' ORDER BY seq DESC LIMIT 1",
            [session],
            |row| row.get(0),
        )
        .optional()?;
    let mut recent = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT kind,summary,seq FROM events WHERE session=?1 ORDER BY seq DESC LIMIT 8",
        )?;
        let mut rows = stmt.query([session])?;
        while let Some(row) = rows.next()? {
            recent.push(json!({
                "kind": row.get::<_, String>(0)?,
                "summary": row.get::<_, String>(1)?,
                "seq": row.get::<_, i64>(2)?,
            }));
        }
    }
    tx.commit()?;
    recent.reverse();
    Ok(json!({"session": session, "latest_task": latest_task, "recent": recent}))
}

fn totals(db: &Connection, session: &str) -> Result<Value> {
    let (events, executions, produced, returned): (u64, u64, u64, u64) = db.query_row(
        "SELECT count(*),
                count(*) FILTER (WHERE kind='execute'),
                coalesce(sum(produced_bytes) FILTER (WHERE kind='execute'), 0),
                coalesce(sum(returned_bytes) FILTER (WHERE kind='execute'), 0)
         FROM events WHERE session=?1",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    Ok(json!({
        "events": events,
        "executions": executions,
        "produced_bytes": produced,
        "returned_bytes": returned,
        "saved_bytes": produced.saturating_sub(returned),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_task_survives_the_tail_and_sessions_are_isolated() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        assert_eq!(
            snapshot(&mut db, "a")?,
            json!({"session":"a","latest_task":null,"recent":[]})
        );
        append(&db, "a", "task", "old", 0, 0)?;
        append(&db, "a", "task", "current", 0, 0)?;
        for i in 1..=9 {
            append(&db, "a", "note", &i.to_string(), 0, 0)?;
        }
        append(&db, "b", "task", "private", 0, 0)?;
        let state = snapshot(&mut db, "a")?;
        assert_eq!(state["latest_task"], "current");
        let tail = state["recent"].as_array().unwrap();
        assert_eq!(tail.len(), 8);
        for (i, item) in tail.iter().enumerate() {
            assert_eq!(
                item,
                &json!({"kind":"note","summary":(i+2).to_string(),"seq":i+4})
            );
        }
        Ok(())
    }

    #[test]
    fn summaries_end_at_a_utf8_boundary() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        let prefix = "字".repeat(170);
        append(&db, "a", "task", &format!("{prefix}🦀"), 0, 0)?;
        let state = snapshot(&mut db, "a")?;
        assert_eq!(state["latest_task"], prefix);
        assert_eq!(state["recent"][0]["summary"], prefix);
        Ok(())
    }

    #[test]
    fn duplicates_count_and_only_executions_contribute_bytes() -> Result<()> {
        let db = initialize(Connection::open_in_memory()?)?;
        assert_eq!(
            totals(&db, "a")?,
            json!({
                "events":0, "executions":0, "produced_bytes":0, "returned_bytes":0, "saved_bytes":0
            })
        );
        append(&db, "b", "execute", "other", 1000, 0)?;
        append(&db, "a", "task", "task", 500, 100)?;
        for _ in 0..2 {
            append(&db, "a", "execute", "same", 100, 20)?;
        }
        assert_eq!(
            totals(&db, "a")?,
            json!({
                "events":3, "executions":2, "produced_bytes":200, "returned_bytes":40, "saved_bytes":160
            })
        );
        append(&db, "a", "execute", "expanded", 0, 200)?;
        assert_eq!(totals(&db, "a")?["saved_bytes"], 0);
        Ok(())
    }
}
