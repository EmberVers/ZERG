//! A receipt pins a delivered plan and its declared files across a host-run build.
use super::{Action, Baseline, Binding, Outcome, Team, ledger};
use crate::{Context, bridge, context::checked_candidate, scope};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, env, fs::File, io::Read, path::Path};

const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

// Hash the complete ledger state, including the original plan, revisions,
// corrections, bound sessions and briefs. Never return the private plan.
fn snapshot(ctx: &Context, team: &Team) -> Result<[u8; 32]> {
    ensure!(team.owner == ctx.session, "仅计划创建者可以执行此操作");
    ensure!(team.ready(), "须等全部任务交付后再核验");
    ensure!(
        team.progress.iter().all(|p| p.thread_id.is_some()),
        "交付任务缺少认领会话"
    );
    let state = serde_json::to_vec(&("zerg.receipt.v1", &ctx.project, team))?;
    Ok(Sha256::digest(state).into())
}

fn proof(team: &Team, state: &[u8; 32], files: &[Value]) -> Result<String> {
    // Both issuance and acceptance use the locally verified manifest. The
    // immutable plan already binds the delivery type in the v1 digest.
    ensure!(
        matches!(
            (team.delivery(), files.is_empty()),
            ("research", true) | ("implementation", false)
        ),
        "调研只验收只读计划，实现验收须有非空写交付清单"
    );
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(state, files))?)
    ))
}

pub(super) fn get(ctx: &Context, team: &Team, bindings: &[Binding]) -> Result<Value> {
    let state = snapshot(ctx, team)?;
    team.check_bindings(bindings)?;
    let files = manifest(ctx, team)?;
    ensure!(
        snapshot(ctx, &ledger::load(ctx, &team.run_id)?)? == state,
        "交付已变更，请重新核验"
    );
    let mut result = team.view();
    result["proof"] = json!(proof(team, &state, &files)?);
    result["files"] = Value::Array(files);
    ensure!(
        !serde_json::to_string(&result)?
            .to_ascii_lowercase()
            .contains(bridge::TICKET_PREFIX),
        "回执包含票据标记"
    );
    Ok(result)
}

pub(super) fn accept(
    ctx: &Context,
    team: &Team,
    evidence: String,
    expected: String,
) -> Result<Value> {
    let state = snapshot(ctx, team)?;
    ensure!(
        expected.len() == 64
            && expected
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "proof 须为 64 位小写十六进制"
    );
    ensure!(
        !evidence
            .to_ascii_lowercase()
            .contains(bridge::TICKET_PREFIX),
        "证据不得包含票据"
    );
    // No filesystem I/O under the write transaction. A concurrent revision,
    // cancellation or new report must invalidate the entire comparison.
    let actual = proof(team, &state, &manifest(ctx, team)?)?;
    ensure!(expected == actual, "交付或文件已变更，请重新核验并构建");
    ledger::update(ctx, &team.run_id, |current| {
        ensure!(snapshot(ctx, current)? == state, "交付已变更，请重新核验");
        current.apply(
            &ctx.session,
            Action::Accept {
                evidence,
                proof: None,
            },
        )?;
        // Keep the legacy ledger shape and the full caller evidence allowance.
        let Some(Outcome::Accepted { evidence }) = &mut current.outcome else {
            bail!("未记录验收结果");
        };
        evidence.push_str(&format!("\nproof={actual}"));
        Ok(json!({
            "run_id":team.run_id, "status":"accepted", "ready_to_build":false,
            "next_action":"none", "proof":actual, "delivery":current.delivery()
        }))
    })
}

// Context canonicalized this path at startup. Inspect parents first so even
// scope::root(@project) cannot silently follow a replacement junction.
fn check_project_root(root: &Path) -> Result<()> {
    let ancestors: Vec<_> = root.ancestors().collect();
    for dir in ancestors.into_iter().rev().skip(1) {
        let entry = dir.symlink_metadata()?;
        ensure!(entry.is_dir() && !entry.is_symlink(), "项目根目录已变更");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            ensure!(
                entry.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "项目根目录已重定向"
            );
        }
    }
    Ok(())
}

pub(super) fn capture(
    ctx: &Context,
    team: &Team,
    include: impl Fn(usize) -> bool,
) -> Result<Baseline> {
    let (baseline, _) = inspect(ctx, team, include, true)?;
    Ok(baseline)
}

fn manifest(ctx: &Context, team: &Team) -> Result<Vec<Value>> {
    let (current, files) = inspect(ctx, team, |_| true, false)?;
    verify_changes(team, &current)?;
    Ok(files)
}

fn verify_changes(team: &Team, current: &Baseline) -> Result<()> {
    let Some(baseline) = &team.baseline else {
        return Ok(());
    };
    for task in team.plan.tasks.iter().filter(|t| t.writable) {
        let mut changed = false;
        for name in &task.resources {
            let original = baseline.get(name).context("派工前文件指纹不完整")?;
            let digest = current
                .get(name)
                .and_then(Option::as_ref)
                .context("缺少交付文件指纹")?;
            changed |= original.as_ref() != Some(digest);
        }
        ensure!(
            changed,
            "写岗 {} 的交付文件内容均未变化，至少须新增或修改一个文件",
            task.id
        );
    }
    Ok(())
}

// Hash each file once. Only pre-dispatch inspection permits absent or empty files.
fn inspect(
    ctx: &Context,
    team: &Team,
    include: impl Fn(usize) -> bool,
    before_dispatch: bool,
) -> Result<(Baseline, Vec<Value>)> {
    let mut digests = Baseline::new();
    let mut files = Vec::new();
    let mut tasks = team
        .plan
        .tasks
        .iter()
        .enumerate()
        .filter(|(i, task)| task.writable && include(*i))
        .peekable();
    if tasks.peek().is_none() {
        return Ok((digests, files));
    }
    ensure!(
        env::var("SWARM_ALLOW_WRITE").as_deref() == Ok("1"),
        "workspace writes not enabled"
    );
    check_project_root(&ctx.root)?;
    let root = scope::root(ctx, env::var_os("SWARM_WRITE_ROOT"))?;
    check_project_root(&ctx.root)?;
    let mut seen = HashSet::new();
    let mut remaining = MAX_TOTAL_BYTES;
    for (_, task) in tasks {
        let paths =
            scope::write_paths(&task.resources).map_err(|_| anyhow::anyhow!("交付文件范围无效"))?;
        for (name, relative) in paths {
            // Only an absent component in the checked walk counts as missing.
            // A link, an inaccessible parent or a failed open is never a baseline.
            let path = match checked_candidate(ctx, relative.as_ref(), false) {
                Err(err)
                    if before_dispatch
                        && err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    ensure!(
                        digests.insert(name.to_owned(), None).is_none(),
                        "交付文件重复"
                    );
                    continue;
                }
                Ok(checked) => checked.path,
                Err(_) => bail!("交付文件范围无效"),
            };
            let expected = root.join(path.strip_prefix(&ctx.root)?);
            let resolved = path.canonicalize()?;
            ensure!(
                resolved == expected
                    || (cfg!(windows)
                        && resolved
                            .as_os_str()
                            .eq_ignore_ascii_case(expected.as_os_str())),
                "交付文件路径已重定向"
            );
            let mut options = File::options();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
                };
                options
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            let file = options.open(&path)?;
            let id = file_id(&file, &resolved)?;
            ensure!(seen.insert(id), "交付文件重复");
            let before = file.metadata()?;
            let bytes = before.len();
            ensure!(
                before.is_file() && (before_dispatch || bytes > 0),
                "须交付非空普通文件"
            );
            ensure!(bytes <= remaining, "回执文件合计不得超过 64 MiB");
            remaining -= bytes;
            let sha256 = hash_file(&file, bytes)?;
            let after = file.metadata()?;
            ensure!(
                after.len() == bytes
                    && after.modified()? == before.modified()?
                    && checked_candidate(ctx, relative.as_ref(), false)?.path == path
                    && file_id(&file, &resolved)? == id,
                "读取期间交付文件已变更"
            );
            if !before_dispatch {
                files.push(json!({"path":name, "bytes":bytes, "sha256":sha256}));
            }
            ensure!(
                digests.insert(name.to_owned(), Some(sha256)).is_none(),
                "交付文件重复"
            );
        }
    }
    Ok((digests, files))
}

fn hash_file(file: &File, bytes: u64) -> Result<String> {
    // Probe one byte past the initial length, even if a writer keeps appending.
    let mut input = file.take(bytes + 1);
    let mut hash = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    ensure!(input.limit() == 1, "读取期间交付文件长度已变更");
    Ok(format!("{:x}", hash.finalize()))
}

// Validate the actual handle, not just the pathname checked before open.
#[cfg(windows)]
fn file_id(file: &File, resolved: &Path) -> Result<(u64, u64)> {
    use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_TYPE_DISK,
        GetFileInformationByHandle, GetFileType, GetFinalPathNameByHandleW,
    };
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let expected: Vec<_> = resolved.as_os_str().encode_wide().collect();
    let mut buf = vec![0; expected.len() + 1];
    // SAFETY: file keeps the handle live. Both outputs are allocated above,
    // and the path buffer length is measured in UTF-16 code units.
    let valid = unsafe {
        GetFileType(handle) == FILE_TYPE_DISK
            && GetFileInformationByHandle(handle, &mut info) != 0
            && GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) as usize
                == expected.len()
    };
    ensure!(
        valid
            && buf[..expected.len()] == expected[..]
            && info.nNumberOfLinks == 1
            && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "无法核实交付文件路径或存在链接"
    );
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

#[cfg(unix)]
fn file_id(file: &File, resolved: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    let path = resolved.symlink_metadata()?;
    ensure!(
        path.is_file()
            && info.nlink() == 1
            && info.dev() == path.dev()
            && info.ino() == path.ino()
            && resolved.canonicalize()? == resolved,
        "无法核实交付文件路径或存在链接"
    );
    Ok((info.dev(), info.ino()))
}

#[cfg(not(any(unix, windows)))]
fn file_id(_: &File, _: &Path) -> Result<(u64, u64)> {
    bail!("当前平台无法核实交付文件路径")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_writer_must_change_content_or_add_a_file() -> Result<()> {
        let plan = serde_json::from_value(json!({"tasks":[
            {"id":"read","prompt":"review"},
            {"id":"one","prompt":"edit","writable":true,"resources":["new","kept"]},
            {"id":"two","prompt":"edit","writable":true,"resources":["other"]}
        ]}))?;
        let mut team = Team::new("owner", &plan, "intent")?;
        let mut current = Baseline::from([
            ("new".into(), Some("a".repeat(64))),
            ("kept".into(), Some("b".repeat(64))),
            ("other".into(), Some("c".repeat(64))),
        ]);
        verify_changes(&team, &current)?;
        let mut baseline = current.clone();
        baseline.insert("new".into(), None);
        team.baseline = Some(baseline);
        assert!(team.view().get("baseline").is_none());
        let error = verify_changes(&team, &current).unwrap_err().to_string();
        assert!(error.contains("two") && error.contains("未变化"));

        current.insert("other".into(), Some("d".repeat(64)));
        verify_changes(&team, &current)?;
        team.baseline.as_mut().unwrap().remove("kept");
        assert!(verify_changes(&team, &current).is_err());
        Ok(())
    }

    #[test]
    fn capture_filters_by_original_index_before_requiring_write_access() -> Result<()> {
        let plan = serde_json::from_value(json!({"tasks":[
            {"id":"read","prompt":"review"},
            {"id":"write","prompt":"edit","writable":true,"resources":["src/lib.rs"]}
        ]}))?;
        let team = Team::new("owner", &plan, "intent")?;
        let ctx = Context {
            root: Default::default(),
            project: String::new(),
            session: String::new(),
            host_access: false,
            data: Default::default(),
        };
        assert!(capture(&ctx, &team, |index| index == 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn proof_requires_a_matching_manifest_and_preserves_v1_bytes() -> Result<()> {
        let plan = serde_json::from_value(json!({"tasks":[
            {"id":"read","prompt":"review"},
            {"id":"write","prompt":"edit","writable":true,"resources":["src/lib.rs"]}
        ]}))?;
        let mut team = Team::new("owner", &plan, "intent")?;
        let state = [7u8; 32];
        let files = [json!({"path":"src/lib.rs","bytes":1,"sha256":"a".repeat(64)})];
        assert!(proof(&team, &state, &[]).is_err());
        let legacy = Sha256::digest(serde_json::to_vec(&(&state, &files))?);
        assert_eq!(proof(&team, &state, &files)?, format!("{legacy:x}"));

        team.plan.tasks[1].writable = false;
        assert!(proof(&team, &state, &files).is_err());
        assert!(proof(&team, &state, &[]).is_ok());
        Ok(())
    }
}
