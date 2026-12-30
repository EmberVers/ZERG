//! Logical names are shared across one ZERG home. Writes lock the actual
//! target path, even when two projects reach it from different roots. Writers
//! also share the legacy name lock to exclude old writers and logical claims.
//! These locks coordinate participating applications only. Leave lock files in
//! place so every process opens the same file, including after a crash.

use std::collections::BTreeMap;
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

fn file_key(root: &Path, file: crate::context::CheckedPath) -> Result<Vec<u8>> {
    let target = match file.path.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let tail = file.path.strip_prefix(&file.existing_parent)?;
            file.existing_parent.canonicalize()?.join(tail)
        }
        Err(err) => return Err(err.into()),
    };
    ensure!(
        target.starts_with(root),
        "write target outside approved root"
    );
    // NUL cannot occur in a logical resource. Keep existing logical hashes intact.
    let mut bytes = vec![0];
    #[cfg(windows)]
    let target = target
        .to_str()
        .context("invalid write path")?
        .to_lowercase();
    #[cfg(windows)]
    bytes.extend_from_slice(target.as_bytes());
    #[cfg(not(windows))]
    bytes.extend_from_slice(target.as_os_str().as_encoded_bytes());
    Ok(bytes)
}

pub(crate) fn acquire(
    ctx: &crate::Context,
    tasks: &[crate::jobs::Task],
    write_root: Option<&Path>,
) -> Result<Option<Lease>> {
    enum Mode {
        Shared,
        Exclusive,
    }
    let mut unique = BTreeMap::new();
    for task in tasks {
        if task.writable {
            let root = write_root.context("missing approved write root")?;
            for file in crate::scope::files(ctx, &task.resources)? {
                unique.insert(file_key(root, file)?, Mode::Exclusive);
            }
        }
        for name in &task.resources {
            let key = key(name);
            ensure!(!key.is_empty() && !key.contains('\0'), "无效资源名");
            // A logical claim in the same batch always takes precedence.
            if task.writable {
                unique.entry(key.into_bytes()).or_insert(Mode::Shared);
            } else {
                unique.insert(key.into_bytes(), Mode::Exclusive);
            }
        }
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
        for (name, mode) in unique {
            let path = dir.join(format!("{:x}.lock", Sha256::digest(name)));
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("无法打开资源锁 {}", path.display()))?;
            let result = match mode {
                Mode::Shared => file.try_lock_shared(),
                Mode::Exclusive => file.try_lock(),
            };
            match result {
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

    fn lock(ctx: &crate::Context, names: &[String], writable: bool) -> Result<Option<Lease>> {
        let task = serde_json::from_value(serde_json::json!({
            "id":"job", "prompt":"work", "resources":names, "writable":writable
        }))?;
        let root = writable.then(|| ctx.root.canonicalize()).transpose()?;
        acquire(ctx, &[task], root.as_deref())
    }

    #[test]
    fn file_locks_follow_targets_across_project_roots_and_creation() -> Result<()> {
        let root = home();
        let a = project(&root, "a");
        let b = project(&root, "b");
        let mut nested = project(&root, "nested");
        nested.root = a.root.join("src");
        fs::create_dir_all(&nested.root)?;
        fs::create_dir_all(&b.root)?;
        let names = ["src/new/file.rs".into()];
        let alias = [r".\new//file.rs".into()];
        let held = lock(&a, &names, true)?.unwrap();
        assert!(lock(&b, &names, true)?.is_some());
        assert!(lock(&a, &names, false)?.is_none());
        assert!(lock(&b, &names, false)?.is_none());
        assert!(lock(&nested, &alias, true)?.is_none());
        assert!(!nested.root.join("new").exists());
        fs::create_dir(nested.root.join("new"))?;
        fs::write(nested.root.join("new/file.rs"), "content")?;
        assert!(lock(&nested, &alias, true)?.is_none());
        #[cfg(windows)]
        assert!(lock(&nested, &["NEW/FILE.rs".into()], true)?.is_none());
        drop(held);
        assert!(lock(&nested, &alias, true)?.is_some());
        let logical = lock(&b, &names, false)?.unwrap();
        assert!(lock(&a, &names, true)?.is_none());
        drop(logical);
        assert!(lock(&a, &names, true)?.is_some());
        Ok(())
    }

    #[test]
    fn legacy_writer_conflicts_in_both_orders() -> Result<()> {
        let root = home();
        let ctx = project(&root, "a");
        fs::create_dir_all(ctx.root.join("src"))?;
        let dir = root.join("resources");
        fs::create_dir_all(&dir)?;
        let names = [r".\src//File.rs".into()];
        let legacy =
            File::create_new(dir.join(format!("{:x}.lock", Sha256::digest(b"src/file.rs"))))?;
        legacy.try_lock()?;
        assert!(lock(&ctx, &names, true)?.is_none());
        legacy.unlock()?;

        // Retrying also checks that the failed attempt released the physical lock.
        let held = lock(&ctx, &names, true)?.unwrap();
        assert!(matches!(legacy.try_lock(), Err(TryLockError::WouldBlock)));
        drop(held);
        legacy.try_lock()?;
        Ok(())
    }

    #[test]
    fn file_locks_reject_invalid_paths_before_opening_locks() -> Result<()> {
        let root = home();
        let ctx = project(&root, "a");
        fs::create_dir_all(ctx.root.join("src"))?;
        for bad in ["src", "src/../x", ".git/config", "/x", "a:stream"] {
            assert!(lock(&ctx, &["ok".into(), bad.into()], true).is_err());
        }
        assert!(!root.join("resources").exists());
        Ok(())
    }

    #[test]
    fn resource_names_span_projects_but_not_homes() -> Result<()> {
        let root = home();
        let a = project(&root, "a");
        let b = project(&root, "b");
        let names = ["UE/编辑器".into()];
        let held = lock(&a, &[" ue/编辑器 ".into(), "UE/编辑器".into()], false)?.unwrap();
        assert!(lock(&b, &names, false)?.is_none());
        assert!(lock(&project(&home(), "c"), &names, false)?.is_some());
        drop(held);
        assert!(lock(&b, &names, false)?.is_some());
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
        let held = lock(&a, &["z".into()], false)?.unwrap();
        let group = ["z".into(), "a".into(), "b".into()];
        assert!(lock(&b, &group, false)?.is_none());
        assert!(lock(&a, &["a".into(), "b".into()], false)?.is_some());
        drop(held);
        assert!(lock(&b, &group, false)?.is_some());
        Ok(())
    }

    #[test]
    fn empty_and_invalid_requests_do_not_touch_disk() -> Result<()> {
        let root = home();
        let ctx = project(&root, "a");
        assert!(lock(&ctx, &[], false)?.is_some());
        assert!(lock(&ctx, &["ok".into(), "  ".into()], false).is_err());
        assert!(!root.exists());
        Ok(())
    }
}
