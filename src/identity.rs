use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context as _, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(crate) const AGENT_PREFIX: &str = "swarm-agent-";

pub(crate) fn agent_session(session: &str, agent: &str) -> String {
    // Neither component admits NUL. Match the native Hook's isolated journal.
    let digest = Sha256::new()
        .chain_update(session)
        .chain_update([0])
        .chain_update(agent)
        .finalize();
    format!("{AGENT_PREFIX}{digest:x}")
}

pub(crate) fn has_child_marker(event: &Value) -> bool {
    [
        "agent_type",
        "agentType",
        "parent_thread_id",
        "parentThreadId",
        "parent_session_id",
        "parentSessionId",
        "subAgent",
        "sub_agent",
        "subagent",
    ]
    .iter()
    .any(|key| !event[*key].is_null())
        || event["is_subagent"] == true
        || event["isSubagent"] == true
        || event["source"] == "subagent"
        || !event["source"]["subAgent"].is_null()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Binding {
    Host,
    Fallback,
    Conflict,
    Child,
}

// Native hooks and MCP receive untrimmed host identifiers. CLI fallback
// sessions keep their historical trimming and length behavior.
pub(crate) fn valid_host_id(id: &str) -> bool {
    (1..=256).contains(&id.len())
        && id.trim() == id
        && !matches!(id, "." | "..")
        && !id.contains(['/', '\\'])
        && !id.chars().any(char::is_control)
}

fn metadata_id<'a>(meta: &'a Value, key: &str) -> Result<Option<&'a str>> {
    let Some(value) = meta.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let id = value.as_str().context("invalid MCP session key")?;
    ensure!(valid_host_id(id), "invalid MCP session key");
    Ok(Some(id))
}

#[derive(Debug, Clone)]
pub struct Context {
    pub(crate) host_access: bool,
    pub root: PathBuf,
    pub project: String,
    pub session: String,
    pub data: PathBuf,
}

impl Context {
    pub(crate) fn for_call(&self, meta: &Value, pinned: bool) -> Result<(Self, Binding)> {
        ensure!(meta.is_null() || meta.is_object(), "invalid MCP metadata");
        let thread = metadata_id(meta, "threadId")?;
        let session = metadata_id(meta, "sessionId")?;
        let host = thread.or(session);
        ensure!(
            host.is_none_or(|id| !id.starts_with(AGENT_PREFIX)),
            "reserved MCP session key"
        );
        let agent = metadata_id(meta, "agentId")?;
        let agent_id = metadata_id(meta, "agent_id")?;
        ensure!(
            agent.zip(agent_id).is_none_or(|(a, b)| a == b),
            "conflicting MCP agent IDs"
        );
        let mut current = self.clone();
        current.host_access = false;
        if let Some(id) = host
            && !pinned
        {
            id.clone_into(&mut current.session);
        }
        if let Some(id) = agent.or(agent_id) {
            ensure!(
                !pinned || host.is_none_or(|s| s == self.session),
                "conflicting MCP agent session"
            );
            current.session = agent_session(host.unwrap_or(&self.session), id);
            return Ok((current, Binding::Child));
        }
        if has_child_marker(meta) {
            let parent =
                metadata_id(meta, "parentThreadId")?.or(metadata_id(meta, "parent_thread_id")?);
            ensure!(
                thread
                    .zip(parent)
                    .is_some_and(|(id, p)| id != p && id == current.session),
                "missing independent MCP child identity"
            );
            return Ok((current, Binding::Child));
        }
        // Older clients share sessionId across threads and pin ordinary tools.
        // Keep that routing order, but never treat a conflict as authorization.
        let binding = if current.session.starts_with(AGENT_PREFIX) {
            Binding::Child
        } else if thread.zip(session).is_some_and(|(a, b)| a != b)
            || host.is_some_and(|id| id != current.session)
        {
            Binding::Conflict
        } else if host.is_some() {
            Binding::Host
        } else {
            Binding::Fallback
        };
        // Only transport metadata for this turn can opt out of our workspace override.
        let turn = &meta["x-codex-turn-metadata"];
        current.host_access = binding == Binding::Host
            && thread.is_some()
            && session.is_some()
            && turn["thread_id"].as_str() == thread
            && turn["session_id"].as_str() == session
            && turn["turn_id"].as_str().is_some_and(valid_host_id)
            && turn["sandbox_mode"] == "danger-full-access"
            && turn["sandbox"] == "none"
            && turn["auto_review_enabled"] == false;
        Ok((current, binding))
    }

    pub fn new(root: &Path, session: Option<String>, home: Option<PathBuf>) -> Result<Self> {
        let root = canonical_root(root)?;
        let project = project_key(&root);
        let session = session_id(session, env::var_os("CODEX_THREAD_ID"))?;
        let home = home
            .or_else(|| env_path("ZERG_HOME").or_else(|| env_path("SWARM_HOME")))
            .or_else(default_home)
            .context("无法确定 ZERG 数据目录，请设置 SWARM_HOME")?;
        ensure!(!home.as_os_str().is_empty(), "ZERG 数据目录不能为空");
        let data = std::path::absolute(home)?.join("projects").join(&project);
        fs::create_dir_all(&data)
            .with_context(|| format!("无法创建项目数据目录 {}", data.display()))?;
        Ok(Self {
            host_access: false,
            root,
            project,
            session,
            data,
        })
    }
}

fn canonical_root(root: &Path) -> Result<PathBuf> {
    let path = root
        .canonicalize()
        .with_context(|| format!("无法解析项目目录 {}", root.display()))?;
    ensure!(path.is_dir(), "项目路径不是目录 {}", root.display());
    #[cfg(windows)]
    let path = ordinary_path(path)?;
    Ok(path)
}

// Windows canonicalize returns verbatim paths, which some child processes reject.
#[cfg(windows)]
fn ordinary_path(path: PathBuf) -> Result<PathBuf> {
    use std::path::{Component, Prefix};

    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Ok(path);
    };
    let mut out = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", drive as char)),
        Prefix::VerbatimUNC(server, share) => {
            let mut unc = OsString::from(r"\\");
            unc.push(server);
            unc.push(r"\");
            unc.push(share);
            unc
        }
        Prefix::Disk(_) | Prefix::UNC(_, _) => return Ok(path),
        _ => anyhow::bail!("无法转换为普通 Windows 目录 {}", path.display()),
    };
    out.push(parts.as_path());
    Ok(PathBuf::from(out))
}

fn project_key(root: &Path) -> String {
    // Fold only the key. The original directory spelling is used to launch tools.
    #[cfg(windows)]
    let folded = root.to_str().map(str::to_lowercase);
    #[cfg(windows)]
    let root = folded.as_deref().map(Path::new).unwrap_or(root);
    format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()))
}

fn session_id(explicit: Option<String>, thread: Option<OsString>) -> Result<String> {
    static TEMPORARY: LazyLock<String> = LazyLock::new(|| Uuid::new_v4().to_string());
    for value in [explicit.map(OsString::from), thread].into_iter().flatten() {
        let value = value.to_str().context("会话 ID 不是有效的 Unicode")?;
        ensure!(!value.chars().any(char::is_control), "会话 ID 含控制字符");
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        ensure!(
            !matches!(value, "." | "..") && !value.contains(['/', '\\']),
            "会话 ID 无效"
        );
        return Ok(value.to_owned());
    }
    Ok(TEMPORARY.clone())
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn default_home() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = env_path("LOCALAPPDATA")
        .or_else(|| env_path("USERPROFILE").map(|p| p.join("AppData/Local")));
    #[cfg(target_os = "macos")]
    let base = env_path("HOME").map(|p| p.join("Library/Application Support"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let base =
        env_path("XDG_DATA_HOME").or_else(|| env_path("HOME").map(|p| p.join(".local/share")));
    Some(base?.join("Swarm"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn process_context() -> Context {
        Context {
            host_access: false,
            root: "root".into(),
            project: "project".into(),
            session: "process".into(),
            data: "unused".into(),
        }
    }

    #[test]
    fn native_access_is_bound_to_the_current_host_turn() -> Result<()> {
        let meta = json!({"threadId":"t","sessionId":"t","x-codex-turn-metadata":{
            "thread_id":"t","session_id":"t","turn_id":"u","sandbox":"none",
            "sandbox_mode":"danger-full-access","auto_review_enabled":false}});
        let (host, _) = process_context().for_call(&meta, false)?;
        assert!(host.host_access);
        assert!(!host.for_call(&Value::Null, false)?.0.host_access);
        for (field, value) in [
            ("thread_id", json!("other")),
            ("session_id", json!("other")),
            ("turn_id", json!("")),
            ("sandbox", json!("windows")),
            ("sandbox_mode", json!("read-only")),
            ("sandbox_mode", json!("workspace-write")),
            ("auto_review_enabled", json!(true)),
        ] {
            let mut other = meta.clone();
            other["x-codex-turn-metadata"][field] = value;
            assert!(!host.for_call(&other, false)?.0.host_access);
        }
        let mut child = meta;
        child["agentId"] = json!("child");
        assert!(!host.for_call(&child, false)?.0.host_access);
        Ok(())
    }

    #[test]
    fn metadata_precedence_does_not_authorize_conflicting_or_missing_bindings() -> Result<()> {
        let ctx = process_context();
        let shared = json!({"threadId":"one","sessionId":"shared"});
        for (meta, pinned, expected, binding) in [
            (json!(null), false, "process", Binding::Fallback),
            (json!({}), true, "process", Binding::Fallback),
            (json!({"sessionId":"one"}), false, "one", Binding::Host),
            (json!({"threadId":"one"}), false, "one", Binding::Host),
            (
                json!({"threadId":"one"}),
                true,
                "process",
                Binding::Conflict,
            ),
            (shared.clone(), false, "one", Binding::Conflict),
            (shared, true, "process", Binding::Conflict),
        ] {
            let (current, state) = ctx.for_call(&meta, pinned)?;
            assert_eq!(current.session, expected);
            assert_eq!(state, binding);
        }
        let matching = json!({"threadId":"process","sessionId":"process"});
        assert_eq!(ctx.for_call(&matching, true)?.1, Binding::Host);
        Ok(())
    }

    #[test]
    fn malformed_or_ambiguous_identities_never_fall_back_to_a_parent() {
        let ctx = process_context();
        for meta in [
            json!([]),
            json!({"threadId":" a","sessionId":"process"}),
            json!({"threadId":"process","sessionId":123}),
            json!({"threadId":".."}),
            json!({"sessionId":"swarm-agent-reserved"}),
            json!({"threadId":"a\nb"}),
            json!({"threadId":"a".repeat(257)}),
            json!({"threadId":"process","agent_id":"x","agentId":"y"}),
            json!({"threadId":"process","parentThreadId":"process"}),
            json!({"threadId":"process","source":{"subAgent":{}}}),
            json!({"threadId":"process","parent_session_id":"process"}),
        ] {
            for pinned in [false, true] {
                assert!(ctx.for_call(&meta, pinned).is_err());
            }
        }
    }

    #[test]
    fn agent_calls_have_isolated_journal_keys() -> Result<()> {
        let ctx = process_context();
        let key = agent_session("one", "worker");
        for meta in [
            json!({"threadId":"one","agentId":"worker"}),
            json!({"sessionId":"one","agent_id":"worker"}),
        ] {
            let (current, binding) = ctx.for_call(&meta, false)?;
            assert_eq!(binding, Binding::Child);
            assert_eq!(current.session, key);
            assert_ne!(current.session, agent_session("two", "worker"));
            assert!(ctx.for_call(&meta, true).is_err());
        }
        let meta = json!({"threadId":"new","parentThreadId":"process"});
        let (current, binding) = ctx.for_call(&meta, false)?;
        assert_eq!(current.session, "new");
        assert_eq!(binding, Binding::Child);
        assert!(ctx.for_call(&meta, true).is_err());
        Ok(())
    }

    #[test]
    fn project_identity_follows_the_directory() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let key = project_key(&canonical_root(root)?);
        assert_eq!(key, project_key(&canonical_root(&root.join("src/.."))?));
        assert_ne!(key, project_key(&canonical_root(&root.join("src"))?));
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(canonical_root(&root.join("Cargo.toml")).is_err());
        assert!(canonical_root(&root.join("Cargo.toml/invalid")).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_keeps_usable_paths_and_folds_project_keys() -> Result<()> {
        let drive = ordinary_path(PathBuf::from(r"\\?\D:\Repo\项目"))?;
        assert_eq!(drive, Path::new(r"D:\Repo\项目"));
        assert_eq!(project_key(&drive), project_key(Path::new(r"d:\REPO\项目")));
        assert_eq!(
            ordinary_path(PathBuf::from(r"\\?\UNC\host\share\Repo"))?,
            Path::new(r"\\host\share\Repo")
        );
        Ok(())
    }

    #[test]
    fn session_precedence_and_process_fallback() -> Result<()> {
        assert_eq!(
            session_id(Some("手动".into()), Some("thread".into()))?,
            "手动"
        );
        assert_eq!(
            session_id(Some(" ".into()), Some("thread".into()))?,
            "thread"
        );
        let temporary = session_id(None, None)?;
        assert_eq!(temporary, session_id(None, Some("".into()))?);
        assert_eq!(Uuid::parse_str(&temporary)?.get_version_num(), 4);
        for invalid in ["a\n", "\0", "..", "a/b", r"a\b"] {
            assert!(session_id(Some(invalid.into()), Some("thread".into())).is_err());
        }
        Ok(())
    }
}
