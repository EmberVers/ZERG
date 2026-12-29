use crate::context::{CheckedPath, checked_candidate};
use anyhow::{Context as _, Result, ensure};
use std::{ffi::OsString, path::PathBuf};

#[cfg(windows)]
#[path = "inheritance.rs"]
mod inheritance;

pub fn root(ctx: &crate::Context, value: Option<OsString>) -> Result<PathBuf> {
    let value = value.context("writes require an explicit SWARM_WRITE_ROOT")?;
    ensure!(!value.is_empty(), "empty SWARM_WRITE_ROOT");
    let project = ctx
        .root
        .canonicalize()
        .context("cannot resolve project root")?;
    if value != "@project" {
        let allowed = std::fs::canonicalize(value).context("cannot resolve SWARM_WRITE_ROOT")?;
        ensure!(
            project == allowed,
            "project root does not match SWARM_WRITE_ROOT"
        );
    }
    ensure!(
        project.parent().is_some(),
        "SWARM_WRITE_ROOT cannot be a filesystem root"
    );
    Ok(project)
}

pub(crate) fn files(ctx: &crate::Context, names: &[String]) -> Result<Vec<CheckedPath>> {
    write_paths(names)?
        .into_iter()
        .map(|(name, path)| {
            checked_candidate(ctx, path.as_ref(), true)
                .with_context(|| format!("invalid write resource: {name}"))
        })
        .collect()
}

// Validate the whole declaration before touching the filesystem. Preserve the
// original names for receipts, use normalized separators for every path walk.
pub(crate) fn write_paths(names: &[String]) -> Result<Vec<(&str, String)>> {
    ensure!(!names.is_empty(), "writes require files in resources");
    let mut candidates = Vec::with_capacity(names.len());
    for name in names {
        // Match the separators used by resource locks, but reject traversal before
        // any normalization can collapse an intermediate parent component.
        let path = name.replace('\\', "/");
        let file = path.rsplit('/').next().unwrap_or_default();
        ensure!(
            !path.starts_with('/') && !path.contains(':') && !file.trim().is_empty() && file != ".",
            "expected a project-relative file in resources: {name}"
        );
        for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
            ensure!(part != "..", "parent traversal in resources: {name}");
            ensure!(
                !part.ends_with(['.', ' ']) && !part.contains('\0'),
                "ambiguous path in resources: {name}"
            );
            #[cfg(windows)]
            {
                // An 8.3 alias such as AGENTS~1 can hide a protected directory.
                let alias = part.len() <= 8
                    && part.rsplit_once('~').is_some_and(|(stem, n)| {
                        !stem.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                    });
                ensure!(
                    !alias
                        && !part.contains(['<', '>', '"', '|', '?', '*'])
                        && !part.contains(char::is_control),
                    "ambiguous Windows path in resources: {name}"
                );
            }
            ensure!(
                ![".git", ".codex", ".agents"]
                    .iter()
                    .any(|meta| part.eq_ignore_ascii_case(meta)),
                "protected project metadata in resources: {name}"
            );
        }
        candidates.push((name.as_str(), path));
    }
    Ok(candidates)
}

pub(crate) fn write_dirs(ctx: &crate::Context, names: &[String]) -> Result<Vec<PathBuf>> {
    if crate::driver::host_access() {
        files(ctx, names)?;
        return Ok(Vec::new());
    }
    let mut dirs = parent_dirs(ctx, names)?;
    #[cfg(windows)]
    inheritance::retain_missing(&ctx.root, &mut dirs);
    Ok(dirs)
}

fn parent_dirs(ctx: &crate::Context, names: &[String]) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for file in files(ctx, names)? {
        let dir = file.existing_parent;
        if cfg!(windows) && dir != ctx.root && seen.insert(dir.as_os_str().to_ascii_lowercase()) {
            dirs.push(dir);
        }
    }
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> crate::Context {
        crate::Context {
            root: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"),
            project: String::new(),
            session: String::new(),
            host_access: false,
            data: PathBuf::new(),
        }
    }

    #[test]
    fn project_and_explicit_path_bind_to_the_same_directory() {
        let ctx = context();
        let expected = ctx.root.canonicalize().unwrap();
        assert_eq!(root(&ctx, Some("@project".into())).unwrap(), expected);
        assert_eq!(root(&ctx, Some(expected.clone().into())).unwrap(), expected);
        let parent = ctx.root.parent().unwrap();
        assert_eq!(
            root(&ctx, Some(parent.as_os_str().to_owned()))
                .unwrap_err()
                .to_string(),
            "project root does not match SWARM_WRITE_ROOT"
        );
    }

    #[test]
    fn missing_empty_and_volume_roots_are_rejected() {
        let mut ctx = context();
        for value in [None, Some(OsString::new())] {
            assert!(
                root(&ctx, value)
                    .unwrap_err()
                    .to_string()
                    .contains("SWARM_WRITE_ROOT")
            );
        }
        ctx.root = ctx.root.ancestors().last().unwrap().to_owned();
        assert!(root(&ctx, Some("@project".into())).is_err());
        assert!(root(&ctx, Some(ctx.root.clone().into())).is_err());
    }

    #[test]
    fn accepts_existing_and_new_nested_files() {
        let ctx = context();
        let names = [
            "scope.rs".into(),
            "./scope.rs".into(),
            r"新 目录\二级/文件 名.rs".into(),
            ".gitignore".into(),
            ".agents.md".into(),
        ];
        files(&ctx, &names).unwrap();
        assert!(write_dirs(&ctx, &names).unwrap().is_empty());
    }

    #[test]
    fn uses_only_nearest_existing_parents_in_first_seen_order_on_windows() {
        let mut ctx = context();
        ctx.root.pop();
        let names = [
            "Cargo.toml".into(),
            r"src\driver\missing-p17\nested/file.rs".into(),
            "src/./scope.rs".into(),
            "src//scope.rs".into(),
            "src/driver/another.rs".into(),
            "SRC/other.rs".into(),
        ];
        let dirs = parent_dirs(&ctx, &names).unwrap();
        if cfg!(windows) {
            let src = ctx.root.join("src");
            assert_eq!(dirs, [src.join("driver"), src]);
        } else {
            assert!(dirs.is_empty());
        }
        assert!(!ctx.root.join("src/driver/missing-p17").exists());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_aliases_and_devices_even_under_missing_dirs() {
        let ctx = context();
        for bad in ["GIT~1/config", "new/AGENTS~1/data", "new/NUL.rs", "new/a*"] {
            assert!(write_dirs(&ctx, &[bad.into()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_resource_must_name_a_relative_unprotected_file() {
        let mut ctx = context();
        ctx.root.pop();
        assert!(files(&ctx, &[]).is_err());
        assert!(write_dirs(&ctx, &[]).is_err());
        for bad in [
            "",
            " ",
            ".",
            "src",
            "new/",
            "new/.",
            "new/child\0file",
            "src/scope.rs/child",
            "src/../Cargo.toml",
            r"new\..\file",
            "/file",
            r"\file",
            r"\\host\share\file",
            "C:file",
            "C:/file",
            "file:stream",
            ".git",
            ".GIT/config",
            r"sub\.Codex\config.toml",
            "new/.git/index",
            ".codex",
            ".agents",
            r"src\.AgEnTs\rules",
            ".git./config",
            "new/.codex /config",
            "new/.. /file",
        ] {
            let names = ["src/scope.rs".into(), bad.into()];
            assert!(files(&ctx, &names).is_err(), "{bad}");
            assert!(write_dirs(&ctx, &names).is_err(), "{bad}");
        }
    }
}
