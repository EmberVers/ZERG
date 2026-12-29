use crate::{Context, jobs::Run};
use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

const DATABASE: &str = "runs.sqlite3";

// Only submitting a new run may create the database or initialize its schema.
pub fn create(ctx: &Context, run: &Run) -> Result<()> {
    Runs::new(Connection::open(ctx.data.join(DATABASE))?, &ctx.session)?.create(&run.run_id, run)
}

pub fn load(ctx: &Context, id: &str) -> Result<Run> {
    open(ctx)?.load(id)
}

pub fn save(ctx: &Context, run: &Run) -> Result<()> {
    open(ctx)?.save(&run.run_id, run)
}

pub fn list(ctx: &Context) -> Result<Vec<String>> {
    if !ctx.data.join(DATABASE).try_exists()? {
        return Ok(Vec::new());
    }
    open(ctx)?.list()
}

pub fn cancel(ctx: &Context, id: &str) -> Result<()> {
    open(ctx)?.set_cancel(id, true)
}

pub fn cancelled(ctx: &Context, id: &str) -> Result<bool> {
    open(ctx)?.cancelled(id)
}

pub fn clear_cancel(ctx: &Context, id: &str) -> Result<()> {
    open(ctx)?.set_cancel(id, false)
}

fn lock_path(ctx: &Context, id: &str) -> Result<PathBuf> {
    let id = Uuid::parse_str(id).context("运行 ID 不是有效的 UUID")?;
    let session = Sha256::digest(ctx.session.as_bytes());
    Ok(ctx.data.join(format!("run-{session:x}-{id}.lock")))
}

pub fn lock(ctx: &Context, id: &str) -> Result<Option<File>> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path(ctx, id)?)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

struct Runs<'a> {
    db: Connection,
    session: &'a str,
}

fn open(ctx: &Context) -> Result<Runs<'_>> {
    Runs::new(
        Connection::open_with_flags(ctx.data.join(DATABASE), OpenFlags::SQLITE_OPEN_READ_WRITE)?,
        &ctx.session,
    )
}

impl<'a> Runs<'a> {
    fn new(db: Connection, session: &'a str) -> Result<Self> {
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(Self { db, session })
    }

    fn create(&self, id: &str, body: &impl Serialize) -> Result<()> {
        self.db.execute_batch(
            "CREATE TABLE IF NOT EXISTS runs(
                 seq INTEGER PRIMARY KEY,
                 id TEXT NOT NULL UNIQUE,
                 session TEXT NOT NULL,
                 body TEXT NOT NULL,
                 cancelled INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS runs_session ON runs(session);",
        )?;
        self.db.execute(
            "INSERT INTO runs(id,session,body) VALUES(?1,?2,?3)",
            params![id, self.session, serde_json::to_string(body)?],
        )?;
        Ok(())
    }

    fn load<T: DeserializeOwned>(&self, id: &str) -> Result<T> {
        let body: String = self
            .db
            .query_row(
                "SELECT body FROM runs WHERE session=?1 AND id=?2",
                [self.session, id],
                |row| row.get(0),
            )
            .optional()?
            .context("当前会话未找到该运行")?;
        Ok(serde_json::from_str(&body)?)
    }

    fn save(&self, id: &str, body: &impl Serialize) -> Result<()> {
        // A coordinator can save an older snapshot after a separate cancel request.
        let changed = self.db.execute(
            "UPDATE runs SET body=?3 WHERE session=?1 AND id=?2",
            params![self.session, id, serde_json::to_string(body)?],
        )?;
        ensure!(changed == 1, "当前会话未找到该运行");
        Ok(())
    }

    fn list(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .db
            .prepare("SELECT id FROM runs WHERE session=?1 ORDER BY seq DESC LIMIT 20")?;
        let ids = stmt.query_map([self.session], |row| row.get(0))?;
        Ok(ids.collect::<rusqlite::Result<_>>()?)
    }

    fn set_cancel(&self, id: &str, flag: bool) -> Result<()> {
        let changed = self.db.execute(
            "UPDATE runs SET cancelled=?3 WHERE session=?1 AND id=?2",
            params![self.session, id, flag],
        )?;
        ensure!(changed == 1, "当前会话未找到该运行");
        Ok(())
    }

    fn cancelled(&self, id: &str) -> Result<bool> {
        self.db
            .query_row(
                "SELECT cancelled FROM runs WHERE session=?1 AND id=?2",
                [self.session, id],
                |row| row.get(0),
            )
            .optional()?
            .context("当前会话未找到该运行")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn duplicate_and_foreign_writes_cannot_replace_a_snapshot() -> Result<()> {
        let mut runs = Runs::new(Connection::open_in_memory()?, "a")?;
        let id = Uuid::new_v4().to_string();
        let body = json!({"state":"运行中","steps":[1,2]});
        runs.create(&id, &body)?;
        assert!(runs.create(&id, &Value::Null).is_err());
        runs.session = "b";
        assert!(runs.create(&id, &Value::Null).is_err());
        assert!(runs.list()?.is_empty());
        assert!(runs.load::<Value>(&id).is_err());
        assert!(runs.save(&id, &Value::Null).is_err());
        assert!(runs.set_cancel(&id, true).is_err());
        assert!(runs.cancelled(&id).is_err());
        runs.session = "a";
        assert_eq!(runs.load::<Value>(&id)?, body);
        assert!(!runs.cancelled(&id)?);
        Ok(())
    }

    #[test]
    fn cancellation_survives_a_stale_save() -> Result<()> {
        let runs = Runs::new(Connection::open_in_memory()?, "a")?;
        let id = Uuid::new_v4().to_string();
        runs.create(&id, &json!({"progress":0}))?;
        let next = json!({"progress":1,"cancelled":false});
        runs.set_cancel(&id, true)?;
        runs.save(&id, &next)?;
        assert!(runs.cancelled(&id)?);
        runs.set_cancel(&id, false)?;
        assert!(!runs.cancelled(&id)?);
        assert_eq!(runs.load::<Value>(&id)?, next);
        Ok(())
    }

    #[test]
    fn list_returns_twenty_newest_creations() -> Result<()> {
        let runs = Runs::new(Connection::open_in_memory()?, "a")?;
        let mut ids = Vec::new();
        for _ in 0..23 {
            let id = Uuid::new_v4().to_string();
            runs.create(&id, &Value::Null)?;
            ids.push(id);
        }
        runs.save(&ids[0], &json!(1))?;
        ids.reverse();
        assert_eq!(runs.list()?, &ids[..20]);
        Ok(())
    }

    #[test]
    fn lock_path_is_canonical_and_session_scoped() -> Result<()> {
        let mut ctx = Context {
            root: PathBuf::new(),
            project: "project".into(),
            session: "a".into(),
            host_access: false,
            data: PathBuf::from("data"),
        };
        assert!(lock_path(&ctx, "../escape").is_err());
        let id = Uuid::new_v4().to_string();
        let first = lock_path(&ctx, &id)?;
        assert_eq!(first.parent(), Some(ctx.data.as_path()));
        assert_eq!(first, lock_path(&ctx, &id.to_uppercase())?);
        ctx.session = "b".into();
        assert_ne!(first, lock_path(&ctx, &id)?);
        Ok(())
    }
}
