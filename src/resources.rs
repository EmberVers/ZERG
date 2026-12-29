//! Names are shared across all projects in one ZERG home. Include the project
//! in a name when unrelated projects should be able to run concurrently.
//! These locks coordinate participating applications only. Leave lock files in
//! place so every process opens the same file, including after a crash.

use std::collections::BTreeSet;
use std::fs::{self, File, TryLockError};
use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use sha2::{Digest, Sha256};

/// Keep all handles alive for the entire protected operation. Closing them
/// releases the OS locks, also on error, unwinding, or process termination.
#[derive(Debug)]
#[must_use]
pub struct Lease {
    _handles: Vec<File>,
}

// Logical lock names, not filesystem paths. Use the same spelling for planning and locking.
pub fn key(name: &str) -> String {
    let path = name.trim().replace('\\', "/").to_lowercase();
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let prefix = if path.starts_with('/') { "/" } else { "" };
    format!("{prefix}{}", parts.join("/"))
}

pub fn acquire(ctx: &crate::Context, names: &[String]) -> Result<Option<Lease>> {
    let mut unique = BTreeSet::new();
    for name in names {
        let key = key(name);
        ensure!(!key.is_empty(), "资源名不能为空");
        unique.insert(key);
    }
    let mut handles = Vec::with_capacity(unique.len());
    if !unique.is_empty() {
        let home = ctx
            .data
            .parent()
            .filter(|p| p.ends_with("projects"))
            .and_then(Path::parent)
            .context("无法确定 ZERG 资源目录")?;
        let dir = home.join("resources");
        fs::create_dir_all(&dir).context("创建 ZERG 资源目录失败")?;
        for name in unique {
            let path = dir.join(format!("{:x}.lock", Sha256::digest(name.as_bytes())));
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("无法打开资源锁 {}", path.display()))?;
            match file.try_lock() {
                Ok(()) => handles.push(file),
                // Return drops every preceding handle, including on an I/O error.
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(err)) => return Err(err).context("获取资源锁失败"),
            }
        }
    }
    Ok(Some(Lease { _handles: handles }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_share_one_key() {
        assert_eq!(key("源码/É.rs"), key("源码/é.rs"));
        for name in [r"A\B", "a/./b", "./a//b", " a/x/../b "] {
            assert_eq!(key(name), "a/b");
        }
        assert_ne!(key("/a/b"), key("a/b"));
        assert_ne!(key("../a/b"), key("a/b"));
    }

    fn home() -> std::path::PathBuf {
        std::env::temp_dir()
            .join("swarm-resource-tests")
            .join(uuid::Uuid::new_v4().to_string())
    }

    fn project(home: &Path, id: &str) -> crate::Context {
        crate::Context {
            root: home.join(id),
            project: id.into(),
            session: format!("session-{id}"),
            host_access: false,
            data: home.join("projects").join(id),
        }
    }

    #[test]
    fn resource_names_span_projects_but_not_homes() -> Result<()> {
        let root = home();
        let a = project(&root, "a");
        let b = project(&root, "b");
        let names = ["UE/编辑器".into()];
        let held = acquire(&a, &[" ue/编辑器 ".into(), "UE/编辑器".into()])?.unwrap();
        assert!(acquire(&b, &names)?.is_none());
        assert!(acquire(&project(&home(), "c"), &names)?.is_some());
        drop(held);
        assert!(acquire(&b, &names)?.is_some());
        let path = root
            .join("resources")
            .join(format!("{:x}.lock", Sha256::digest("ue/编辑器".as_bytes())));
        assert!(path.is_file());
        Ok(())
    }

    #[test]
    fn conflict_releases_all_earlier_handles() -> Result<()> {
        let root = home();
        let a = project(&root, "a");
        let b = project(&root, "b");
        let held = acquire(&a, &["z".into()])?.unwrap();
        let group = ["z".into(), "a".into(), "b".into()];
        assert!(acquire(&b, &group)?.is_none());
        assert!(acquire(&a, &["a".into(), "b".into()])?.is_some());
        drop(held);
        assert!(acquire(&b, &group)?.is_some());
        Ok(())
    }

    #[test]
    fn empty_and_invalid_requests_do_not_touch_disk() -> Result<()> {
        let root = home();
        let ctx = project(&root, "a");
        assert!(acquire(&ctx, &[])?.is_some());
        assert!(acquire(&ctx, &["ok".into(), "  ".into()]).is_err());
        assert!(!root.exists());
        Ok(())
    }
}
