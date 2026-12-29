use crate::{
    Context,
    execute::{self, REPLY_BYTES as LIMIT},
    index, tool,
};
use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf, Prefix},
};

pub fn register(tools: &mut Vec<Value>) {
    tools.push(tool(
        "zerg_index",
        "Session index. Choose text, path or 1-12 project paths. UTF-8, 4 MiB total. No secrets.",
        json!({
            "text":{"type":"string"},
            "path":{"type":"string"},
            "paths":{"type":"array","items":{"type":"string","minLength":1},
                     "minItems":1,"maxItems":12,"uniqueItems":true},
            "label":{"type":"string","description":"Optional for text or path only."}
        }),
        &[],
    ));
    tools.push(tool(
        "zerg_search",
        "Search the session index.",
        json!({
            "query": {"type": "string"},
            "source": {"type": "integer"},
            "limit": {"type": "integer", "minimum": 1, "maximum": 12}
        }),
        &["query"],
    ));
    if execute::enabled() {
        tools.push(tool(
            "zerg_execute",
            "Authorized unsandboxed code. Path sets ZERG_FILE. Large outputs indexed. No secrets.",
            execute::properties(),
            execute::REQUIRED,
        ));
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exec {
    language: String,
    code: String,
    path: Option<PathBuf>,
    query: Option<String>,
    timeout_ms: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    source: Option<i64>,
    limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    label: Option<String>,
    text: Option<String>,
    path: Option<PathBuf>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchIndex {
    paths: Vec<String>,
}
const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;

// A drive prefix is the only place a colon cannot select an NTFS stream.
fn check_path(path: &Path) -> Result<()> {
    for part in path.components() {
        if let Component::Prefix(prefix) = part
            && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            && path.is_absolute()
        {
            continue;
        }
        ensure!(
            !part.as_os_str().as_encoded_bytes().contains(&b':'),
            "alternate data streams are not allowed"
        );
    }
    Ok(())
}

#[cfg(windows)]
fn check_windows_name(name: &std::ffi::OsStr) -> Result<()> {
    let name = name.to_string_lossy();
    // Win32 strips trailing dots/spaces and recognizes DOS devices even with extensions.
    ensure!(!name.ends_with(['.', ' ']), "ambiguous Windows path");
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    let numbered = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            let mut chars = n.chars();
            matches!(chars.next(), Some('0'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
        });
    ensure!(
        !numbered
            && !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ),
        "device paths are not allowed"
    );
    Ok(())
}

// Keep this check entirely lexical. Even a failed canonicalize can contact a UNC server.
fn project_candidate(root: &Path, path: &Path) -> Result<PathBuf> {
    check_path(path)?;
    let mut parts = path.components();
    if let Some(Component::Prefix(prefix)) = parts.clone().next() {
        ensure!(
            matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(_, _)),
            "device paths are not allowed"
        );
    }
    if path.is_absolute() {
        // Context stores an ordinary absolute path. Reuse its trusted spelling, including
        // the server and share for UNC projects, never a caller-supplied prefix.
        for expected in root.components() {
            let part = parts.next().context("path is outside the project")?;
            ensure!(
                part == expected
                    || (cfg!(windows)
                        && part.as_os_str().eq_ignore_ascii_case(expected.as_os_str())),
                "path is outside the project"
            );
        }
    }
    let mut relative = PathBuf::new();
    for part in parts {
        match part {
            Component::Normal(name) => {
                #[cfg(windows)]
                check_windows_name(name)?;
                relative.push(name);
            }
            Component::CurDir => {}
            Component::ParentDir => ensure!(relative.pop(), "path is outside the project"),
            Component::RootDir | Component::Prefix(_) => bail!("path is outside the project"),
        }
    }
    Ok(root.join(relative))
}

struct ProjectFile {
    root: PathBuf,
    path: PathBuf,
}

pub(crate) struct CheckedPath {
    pub path: PathBuf,
    pub existing_parent: PathBuf,
}

pub(crate) fn checked_candidate(
    ctx: &Context,
    path: &Path,
    allow_missing: bool,
) -> Result<CheckedPath> {
    let candidate = project_candidate(&ctx.root, path)?;
    ensure!(candidate != ctx.root, "project directory is not a file");
    // Check each component before following it. In particular, do not resolve
    // a junction to a remote share just to discover it is outside the project.
    let mut cursor = ctx.root.clone();
    for part in candidate.strip_prefix(&ctx.root)?.components() {
        cursor.push(part);
        let entry = match std::fs::symlink_metadata(&cursor) {
            Err(e) if allow_missing && e.kind() == std::io::ErrorKind::NotFound => break,
            other => other?,
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            ensure!(
                entry.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "project file crosses a reparse point"
            );
        }
        #[cfg(not(windows))]
        ensure!(!entry.is_symlink(), "project file crosses a symbolic link");
        if cursor == candidate {
            ensure!(entry.is_file(), "path must be a regular file");
        } else {
            ensure!(entry.is_dir(), "path component is not a directory");
        }
    }
    // The cursor ends on the file or the first missing component. Its
    // parent is the last directory verified by this walk, never a fallback
    // after an access error or a reparse point.
    cursor.pop();
    Ok(CheckedPath {
        path: candidate,
        existing_parent: cursor,
    })
}

fn project_file(ctx: &Context, path: &Path) -> Result<ProjectFile> {
    let candidate = checked_candidate(ctx, path, false)?.path;
    let root = ctx.root.canonicalize()?;
    let file = candidate
        .canonicalize()
        .context("cannot resolve project file")?;
    ensure!(file.starts_with(&root), "path is outside the project");
    check_path(&file)?;
    ensure!(file.is_file(), "path must be a regular file");
    Ok(ProjectFile { root, path: file })
}

#[cfg(windows)]
fn opened_path(file: &File) -> Result<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_TYPE_DISK, GetFileType, GetFinalPathNameByHandleW,
    };

    let handle = file.as_raw_handle();
    // SAFETY: file owns the handle for both calls. The buffer length is in UTF-16 units.
    ensure!(
        unsafe { GetFileType(handle) } == FILE_TYPE_DISK,
        "path must be a regular file"
    );
    let mut buf = vec![0u16; 512];
    loop {
        let len =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) }
                as usize;
        if len == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if len < buf.len() {
            return Ok(std::ffi::OsString::from_wide(&buf[..len]).into());
        }
        // On insufficient space the returned size includes the terminator.
        buf.resize(len + 1, 0);
    }
}

#[cfg(target_os = "linux")]
fn opened_path(file: &File) -> Result<PathBuf> {
    use std::os::fd::AsRawFd;
    Ok(std::fs::read_link(format!(
        "/proc/self/fd/{}",
        file.as_raw_fd()
    ))?)
}

#[cfg(target_os = "macos")]
fn opened_path(file: &File) -> Result<PathBuf> {
    use std::os::{fd::AsRawFd, unix::ffi::OsStringExt};
    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    const F_GETPATH: i32 = 50;
    let mut buf = vec![0u8; 1024]; // Darwin MAXPATHLEN
    // SAFETY: file keeps the descriptor live and F_GETPATH writes at most MAXPATHLEN bytes.
    if unsafe { fcntl(file.as_raw_fd(), F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    buf.truncate(
        buf.iter()
            .position(|&c| c == 0)
            .context("invalid file path")?,
    );
    Ok(std::ffi::OsString::from_vec(buf).into())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn opened_path(_: &File) -> Result<PathBuf> {
    bail!("cannot verify the opened file path on this platform")
}

fn open_index_file(project: &ProjectFile) -> Result<File> {
    let file = File::open(&project.path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "path must be a regular file");
    let actual = opened_path(&file).context("cannot verify opened project file")?;
    ensure!(
        actual.starts_with(&project.root),
        "path is outside the project"
    );
    check_path(&actual)?;
    ensure!(
        metadata.len() <= MAX_INDEX_BYTES as u64,
        "file exceeds 4 MiB"
    );
    Ok(file)
}

fn read_index_file(project: &ProjectFile) -> Result<String> {
    read_index_text(open_index_file(project)?)
}

fn read_index_text(reader: impl Read) -> Result<String> {
    // Bound the read even if a log grows after the length check.
    let mut text = String::new();
    reader
        .take(MAX_INDEX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .context("cannot read file as UTF-8")?;
    ensure!(text.len() <= MAX_INDEX_BYTES, "file exceeds 4 MiB");
    Ok(text)
}

fn clip(s: &str, n: usize) -> &str {
    &s[..s.floor_char_boundary(n.min(s.len()))]
}

fn file_label(file: &ProjectFile) -> String {
    file.path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|name| clip(name, 200))
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("file")
        .to_owned()
}

#[cfg(windows)]
fn batch_file_id(file: &File) -> Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the live handle and info is writable for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    ensure!(info.nNumberOfLinks == 1, "hard links are not allowed");
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), id))
}

#[cfg(unix)]
fn batch_file_id(file: &File) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    ensure!(info.nlink() == 1, "hard links are not allowed");
    Ok((info.dev(), info.ino()))
}

#[cfg(not(any(windows, unix)))]
fn batch_file_id(_: &File) -> Result<(u64, u64)> {
    bail!("cannot verify file identity on this platform")
}

fn index_paths(ctx: &Context, paths: Vec<String>) -> Result<Value> {
    ensure!((1..=12).contains(&paths.len()), "expected 1..12 paths");
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::with_capacity(paths.len());
    let mut total = 0;
    for path in paths {
        ensure!(
            !path.is_empty() && !path.contains(['*', '?', '[', ']', '{', '}']),
            "expected an explicit file path without wildcards"
        );
        let project = project_file(ctx, Path::new(&path))?;
        let file = open_index_file(&project)?;
        ensure!(seen.insert(batch_file_id(&file)?), "duplicate project file");
        let text = read_index_text(file.take((MAX_INDEX_BYTES - total) as u64 + 1))?;
        ensure!(!text.is_empty(), "cannot index an empty file");
        total += text.len();
        ensure!(total <= MAX_INDEX_BYTES, "files exceed 4 MiB in total");
        entries.push((file_label(&project), text));
    }
    let sources: Vec<_> = index::add_batch(ctx, &entries)?
        .into_iter()
        .zip(entries)
        .map(|(source, (label, text))| json!({"source":source,"label":label,"bytes":text.len()}))
        .collect();
    Ok(json!({"sources":sources}))
}

fn preview(out: &crate::execute::Output, queried: bool, matches: &Value) -> String {
    if out.exit_code == Some(0) && !out.timed_out && matches.get(0).is_some() {
        return String::new();
    }
    // Leave room for 10,000 bytes of matches even at 6x JSON escaping.
    // Keep both ends on errors: the last lines often contain the failure.
    let budget = if queried { 768 } else { 2048 };
    let s = &out.text;
    if s.len() <= budget {
        return s.clone();
    }
    let head = clip(s, budget / 3);
    let tail = &s[s.ceil_char_boundary(s.len() - budget * 2 / 3)..];
    format!("{head}\n[…]\n{tail}")
}

pub fn call(ctx: &Context, name: &str, args: Value) -> Result<Value> {
    match name {
        "zerg_index" => {
            if args.get("paths").is_some() {
                let BatchIndex { paths } = serde_json::from_value(args)
                    .context("supply paths alone as an array of project file names")?;
                return index_paths(ctx, paths);
            }
            let Index { label, text, path } = serde_json::from_value(args)?;
            let (label, text) = match (text, path) {
                (Some(text), None) => (label.unwrap_or_else(|| "text".into()), text),
                (None, Some(path)) => {
                    let file = project_file(ctx, &path)?;
                    let label = label.unwrap_or_else(|| file_label(&file));
                    (label, read_index_file(&file)?)
                }
                _ => bail!("specify exactly one of text, path or paths"),
            };
            ensure!(
                !label.trim().is_empty()
                    && label.len() <= 200
                    && !text.is_empty()
                    && text.len() <= MAX_INDEX_BYTES,
                "label: 1..200 bytes, text: 1..4194304 bytes"
            );
            let id = index::add(ctx, &label, &text)?;
            Ok(json!({"source":id,"bytes":text.len()}))
        }
        "zerg_search" => {
            let Search {
                query,
                source,
                limit,
            } = serde_json::from_value(args)?;
            let n = limit.unwrap_or(6);
            ensure!(
                (1..=12).contains(&n)
                    && query.len() <= execute::MAX_QUERY_BYTES
                    && (!query.trim().is_empty() || source.is_some()),
                "specify query (up to 512 bytes) or source and a limit in 1..12"
            );
            index::search(ctx, &query, source, n)
        }
        "zerg_execute" => {
            ensure!(execute::enabled(), "execution not enabled for this process");
            let Exec {
                language,
                code,
                path,
                query,
                timeout_ms,
            } = serde_json::from_value(args)?;
            let timeout = timeout_ms.unwrap_or(execute::DEFAULT_MS);
            ensure!(
                (execute::MIN_MS..=execute::MAX_MS).contains(&timeout)
                    && query.as_deref().unwrap_or_default().len() <= execute::MAX_QUERY_BYTES,
                "invalid query or timeout"
            );
            let path = path.as_deref().map(|p| project_file(ctx, p)).transpose()?;
            let out = execute::run(
                ctx,
                &language,
                &code,
                timeout,
                path.as_ref().map(|f| f.path.as_path()),
            )?;
            let query = query.as_deref().unwrap_or_default().trim();
            let cut = !query.is_empty()
                || out.truncated
                || out.text.len() > LIMIT - 512
                || serde_json::to_string(&out.text)?.len() > LIMIT - 512;
            let mut result = json!({"bytes":out.bytes,"exit_code":out.exit_code,"timed_out":out.timed_out,
                "truncated":cut,"capture_truncated":out.truncated,"source":null});
            if cut && !out.text.is_empty() {
                // Never run the command again on an indexing error.
                match index::add(ctx, &format!("{language} output"), &out.text) {
                    Ok(id) => {
                        result["source"] = json!(id);
                        if !query.is_empty() {
                            match index::search(ctx, query, Some(id), 6) {
                                Ok(rows) => result["matches"] = rows,
                                Err(_) => {
                                    result["warning"] =
                                        json!("search failed; command already executed")
                                }
                            }
                        }
                    }
                    Err(_) => result["warning"] = json!("index failed; command already executed"),
                }
            }
            result["text"] = json!(if cut {
                preview(&out, !query.is_empty(), &result["matches"])
            } else {
                out.text
            });
            ensure!(
                serde_json::to_vec(&result)?.len() <= LIMIT,
                "reply exceeds limit; command already executed"
            );
            Ok(result)
        }
        _ => bail!("unknown tool {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_preview_keeps_diagnostics_with_escaped_matches() -> Result<()> {
        let text = format!("启动{}失败🦀", "\u{1}".repeat(3000));
        let mut out = crate::execute::Output {
            bytes: text.len(),
            text,
            exit_code: Some(0),
            timed_out: false,
            truncated: false,
        };
        let hits = json!([{"source":42,"text":"x".repeat(9900)}]);
        assert!(preview(&out, true, &hits).is_empty());
        assert!(preview(&out, true, &json!([])).ends_with("失败🦀"));
        for (code, timeout) in [(Some(17), false), (None, true)] {
            out.exit_code = code;
            out.timed_out = timeout;
            let text = preview(&out, true, &hits);
            assert!(text.starts_with("启动") && text.ends_with("失败🦀") && text.contains("[…]"));
            assert!(serde_json::to_vec(&json!({"text":text,"matches":hits}))?.len() <= LIMIT - 512);
        }
        Ok(())
    }

    #[test]
    fn candidate_stays_inside_project_at_every_step() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest = root.join("Cargo.toml");
        assert_eq!(project_candidate(root, &manifest)?, manifest);
        assert_eq!(
            project_candidate(root, Path::new("src/../Cargo.toml"))?,
            manifest
        );
        for path in [
            PathBuf::from("../outside"),
            PathBuf::from("src/../../outside"),
            root.join("../outside"),
            root.join("..")
                .join(root.file_name().unwrap())
                .join("Cargo.toml"),
            root.with_file_name("swarm-other").join("Cargo.toml"),
            PathBuf::from("Cargo.toml:stream"),
        ] {
            assert!(project_candidate(root, &path).is_err(), "{path:?}");
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_prefixes_are_checked_without_filesystem_access() -> Result<()> {
        let root = Path::new(r"C:\work\repo");
        assert_eq!(
            project_candidate(root, Path::new("c:/WORK/repo/src/lib.rs"))?,
            root.join(r"src\lib.rs")
        );
        for path in [
            r"\\server\share\repo\file",
            "//server/share/repo/file",
            r"\\?\C:\work\repo\file",
            r"\\?\UNC\server\share\repo\file",
            r"\\.\pipe\file",
            r"\??\C:\work\repo\file",
            r"\work\repo\file",
            r"C:file",
            r"Z:\work\repo\file",
            r"C:\work\repo-other\file",
            r"C:\work\repo\..\repo\file",
            r"src\.. \file",
            r"src\nul.txt",
            r"COM1",
            r"LPT².log",
        ] {
            assert!(project_candidate(root, Path::new(path)).is_err(), "{path}");
        }
        let unc = Path::new(r"\\server\share\repo");
        assert_eq!(project_candidate(unc, &unc.join("file"))?, unc.join("file"));
        assert!(project_candidate(unc, Path::new(r"\\other\share\repo\file")).is_err());
        assert!(project_candidate(unc, Path::new(r"\\server\other\repo\file")).is_err());
        Ok(())
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn index_verifies_the_opened_file_against_the_saved_root() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
        let mut project = ProjectFile {
            path: root.join("Cargo.toml"),
            root: root.clone(),
        };
        assert!(!read_index_file(&project)?.is_empty());
        // Simulate a successful precheck followed by opening a file outside the saved root.
        project.root = root.join("src").canonicalize()?;
        let err = read_index_file(&project).unwrap_err();
        assert_eq!(err.to_string(), "path is outside the project");
        project.path = project.root.clone();
        assert!(read_index_file(&project).is_err());
        Ok(())
    }

    #[test]
    fn index_bounds_growth_after_metadata_check() -> Result<()> {
        let limit = MAX_INDEX_BYTES as u64;
        let exact = std::io::repeat(b'x').take(limit);
        assert_eq!(read_index_text(exact)?.len(), MAX_INDEX_BYTES);
        let mut growing = std::io::repeat(b'x').take(limit + 10);
        assert!(read_index_text(&mut growing).is_err());
        assert_eq!(growing.limit(), 9);
        Ok(())
    }
}
