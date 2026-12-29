use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use wait_timeout::ChildExt;

pub(crate) mod fork;
mod patch;
mod trace;

pub struct Request {
    pub cwd: PathBuf,
    pub write_dirs: Vec<PathBuf>,
    pub title: String,
    pub prompt: String,
    pub effort: String,
    pub timeout_secs: u64,
    pub persistent: bool,
    pub full_context: bool,
    pub writable: bool,
}

#[derive(Debug)]
pub struct Outcome {
    pub thread_id: String,
    pub turn_id: String,
    pub text: String,
    pub archived: bool,
    pub usage: Option<Value>,
}

#[derive(Default)]
struct Turn {
    patches: patch::Patches,
    status: Option<String>,
    text: String,
}

impl Turn {
    fn event_id<'a>(method: &str, p: &'a Value, root: bool) -> Option<&'a str> {
        match method {
            "turn/started" | "turn/completed" => p["turn"]["id"].as_str(),
            "item/completed"
                if p["item"]["type"] == "fileChange"
                    || (root && p["item"]["type"] == "agentMessage") =>
            {
                p["turnId"].as_str()
            }
            _ => None,
        }
    }

    // Child patches count toward delivery, but only the assigned thread
    // supplies the final answer. Apply that rule to both live and replayed items.
    fn observe(&mut self, method: &str, p: &Value, root: bool) {
        if method == "item/completed" {
            self.item(&p["item"], root);
        } else if method == "turn/completed" {
            let turn = &p["turn"];
            if let Some(items) = turn["items"].as_array() {
                for item in items {
                    self.item(item, root);
                }
            }
            self.status = Some(turn["status"].as_str().unwrap_or("unknown").to_owned());
        }
    }

    fn item(&mut self, item: &Value, root: bool) {
        self.patches.observe(item);
        if root
            && item["type"] == "agentMessage"
            && item["phase"] != "commentary"
            && let Some(text) = item["text"].as_str().filter(|s| !s.trim().is_empty())
        {
            self.text = text.to_owned();
        }
    }
}

// Completion notifications can precede the response to turn/start.
#[derive(Default)]
struct Events {
    thread: String,
    turn: String,
    pending: HashMap<String, Turn>,
    // Early usage snapshots must never consume the pending turn capacity.
    usage: HashMap<String, Value>,
    changed: bool,
}

impl Events {
    fn observe(&mut self, method: &str, p: &Value) -> Result<()> {
        if self.thread.is_empty() || p["threadId"] != self.thread {
            return Ok(());
        }
        if method == "thread/tokenUsage/updated" {
            if let Some(id) = p["turnId"].as_str().filter(|id| !id.trim().is_empty())
                && (self.turn.is_empty() || self.turn == id)
                && (!self.turn.is_empty() || self.usage.len() < 16 || self.usage.contains_key(id))
                && let Some(total) = usage_total(&p["tokenUsage"]["total"])
            {
                self.usage.insert(id.to_owned(), total);
            }
            return Ok(());
        }
        let Some(id) = Turn::event_id(method, p, true) else {
            return Ok(());
        };
        if !self.turn.is_empty() && id != self.turn {
            self.changed |= method == "turn/started";
            return Ok(());
        }
        ensure!(
            self.pending.len() < 16 || self.pending.contains_key(id),
            "too many unexpected turns"
        );
        self.pending
            .entry(id.to_owned())
            .or_default()
            .observe(method, p, true);
        Ok(())
    }

    fn done(&self) -> bool {
        self.pending
            .get(&self.turn)
            .is_some_and(|turn| turn.status.is_some())
    }
}

fn usage_total(total: &Value) -> Option<Value> {
    Some(json!({
        "inputTokens": total["inputTokens"].as_u64()?,
        "cachedInputTokens": total["cachedInputTokens"].as_u64()?,
        "outputTokens": total["outputTokens"].as_u64()?,
        "totalTokens": total["totalTokens"].as_u64()?,
    }))
}

struct Client {
    process: Child,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    tx: Option<mpsc::SyncSender<Value>>,
    rx: mpsc::Receiver<Result<Value>>,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    sequence: u64,
    events: Events,
    fork: Option<fork::Monitor>,
    fork_observation_failed: bool,
}

// A host may reject naming an ephemeral child. Keep that reply separate
// from transport, protocol and observation failures, which must still abort.
fn rpc_result(method: &str, mut msg: Value, redact_error: bool) -> Result<Option<Value>> {
    if let Some(err) = msg.get("error") {
        if redact_error {
            ensure!(
                err.is_object() && msg.get("result").is_none(),
                "invalid app-server error"
            );
            return Ok(None);
        }
        let reason = err["message"].as_str().unwrap_or("request failed");
        bail!("{method}: {}", reason.chars().take(240).collect::<String>());
    }
    let result = msg.get_mut("result").context("missing app-server result")?;
    Ok(Some(result.take()))
}

fn optional_rpc_result(method: &str, reply: Result<Value>, fork: bool) -> Result<Option<Value>> {
    // A failed send, read or notification never constitutes a host rejection.
    let msg = reply?;
    if !fork || method != "thread/name/set" {
        return rpc_result(method, msg, true);
    }
    ensure!(
        msg.get("method").is_none()
            && msg.get("params").is_none()
            && msg.get("jsonrpc").is_none_or(|version| version == "2.0"),
        "invalid app-server response"
    );
    if let Some(err) = msg.get("error") {
        ensure!(
            err["code"].is_i64()
                && err["message"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()),
            "invalid app-server error"
        );
    }
    let result = rpc_result(method, msg, true)?;
    ensure!(
        result.as_ref().is_none_or(Value::is_object),
        "invalid app-server result"
    );
    Ok(result)
}

fn mock_server() -> Result<Option<PathBuf>> {
    let mock = std::env::var_os("SWARM_TEST_SERVER");
    if std::env::var_os("SWARM_TEST_MODE").as_deref() == Some(std::ffi::OsStr::new("1")) {
        let file = PathBuf::from(mock.context("missing SWARM_TEST_SERVER")?);
        ensure!(
            file.is_absolute() && file.is_file(),
            "invalid SWARM_TEST_SERVER path"
        );
        return Ok(Some(file));
    }
    ensure!(
        mock.is_none(),
        "SWARM_TEST_SERVER requires SWARM_TEST_MODE=1"
    );
    Ok(None)
}

// The optional-server list belongs to the configuration inspected at install.
// Keep every server if the user or project may have changed the requirements.
fn optional_servers(cwd: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let requested = std::env::var("ZERG_WORKER_OMIT_MCP").ok()?;
    if requested.is_empty()
        || cwd
            .ancestors()
            .any(|dir| dir.join(".codex/config.toml").try_exists().unwrap_or(true))
    {
        return None;
    }
    let profile = std::env::current_exe().ok()?.with_file_name("runtime.json");
    let profile: Value = serde_json::from_slice(&std::fs::read(profile).ok()?).ok()?;
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".codex")))?;
    let bytes = std::fs::read(home.join("config.toml")).ok()?;
    let expected = profile["config_sha256"].as_str()?;
    let allowed = profile["omit"]
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    (expected == format!("{:x}", Sha256::digest(&bytes)) && requested == allowed.join(","))
        .then_some(requested)
}

fn server_command(
    mock: Option<PathBuf>,
    inherited: impl IntoIterator<Item = OsString>,
    persistent: bool,
    full_context: bool,
    omit_mcp: &str,
) -> Result<Command> {
    let is_mock = mock.is_some();
    let mut cmd = if let Some(file) = mock {
        let mut cmd = Command::new("python");
        cmd.arg("-B")
            .arg(file)
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUNBUFFERED", "1");
        cmd
    } else {
        let mut cmd = Command::new("codex");
        cmd.args([
            "app-server",
            "-c",
            concat!(
                r#"mcp_servers.zerg.disabled_tools=["zerg_execute","zerg_batch","zerg_run","zerg_wait","#,
                r#""zerg_status","zerg_result","zerg_control","zerg_team"]"#,
            ),
            "--listen",
            "stdio://",
        ]);
        if !persistent && !full_context {
            for feature in ["apps", "plugins", "memories"] {
                cmd.args(["--disable", feature]);
            }
            cmd.args(["-c", "mcp_servers.zerg.omit_tools_from=[]"]);
            for name in omit_mcp.split(',').map(str::trim) {
                if !name.is_empty()
                    && !name.eq_ignore_ascii_case("zerg")
                    && !name.eq_ignore_ascii_case("swarm")
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    cmd.arg("-c")
                        .arg(format!("mcp_servers.{name}.enabled=false"));
                }
            }
        }
        // Supply a complete, disabled transport even if the old server is absent.
        let binary = std::env::current_exe().context("locating ZERG executable")?;
        cmd.arg("-c")
            .arg(format!("mcp_servers.swarm.command={}", json!(binary)));
        cmd.args(["-c", "mcp_servers.swarm.enabled=false"]);
        cmd.arg("-c")
            .arg(format!("mcp_servers.zerg.command={}", json!(binary)));
        cmd.args(["-c", r#"mcp_servers.zerg.args=["mcp"]"#]);
        for flag in ["RUN", "WRITE", "EXEC", "PERSIST"] {
            cmd.arg("-c")
                .arg(format!(r#"mcp_servers.zerg.env.SWARM_ALLOW_{flag}="0""#));
        }
        cmd
    };
    cmd.env_remove("CODEX_THREAD_ID")
        .env_remove("ZERG_CONTROLLER_HOST_ACCESS")
        .env_remove("CODEX_TURN_ID");
    for name in inherited {
        let key = name.to_string_lossy().to_ascii_uppercase();
        if key == "SWARM_WRITE_ROOT"
            || key.starts_with("SWARM_ALLOW_")
            || (!is_mock && key.starts_with("SWARM_TEST_"))
        {
            cmd.env_remove(name);
        }
    }
    Ok(cmd)
}

impl Client {
    fn start(req: &Request, cancel: Arc<AtomicBool>) -> Result<Self> {
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(req.timeout_secs))
            .context("invalid timeout")?;
        ensure!(!cancel.load(Ordering::Acquire), "cancelled");
        ensure!(req.timeout_secs > 0, "timeout");
        let mut cmd = server_command(
            mock_server()?,
            std::env::vars_os().map(|(name, _)| name),
            req.persistent,
            req.full_context,
            &optional_servers(&req.cwd).unwrap_or_default(),
        )?;
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut cmd,
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
        );
        let mut child = cmd
            .current_dir(&req.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting codex app-server")?;
        #[cfg(windows)]
        let job = match crate::execute::attach_job(&child) {
            Ok(job) => Some(job),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait_timeout(Duration::from_millis(300));
                return Err(err.context("app-server job"));
            }
        };
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut stdin = child.stdin.take().unwrap();
        // A stalled child must not block the cancellation loop on either pipe.
        let (tx, outgoing) = mpsc::sync_channel::<Value>(8);
        let (incoming, rx) = mpsc::sync_channel(8);
        let client = Self {
            process: child,
            #[cfg(windows)]
            job,
            tx: Some(tx),
            rx,
            deadline,
            cancel,
            sequence: 0,
            events: Events::default(),
            fork: None,
            fork_observation_failed: false,
        };
        std::thread::Builder::new().spawn(move || {
            for msg in outgoing {
                if serde_json::to_writer(&mut stdin, &msg).is_err()
                    || stdin.write_all(b"\n").is_err()
                    || stdin.flush().is_err()
                {
                    break;
                }
            }
        })?;
        std::thread::Builder::new().spawn(move || {
            const MAX: u64 = 8 * 1024 * 1024;
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let packet = (|| -> Result<Value> {
                    let n = stdout.by_ref().take(MAX + 1).read_until(b'\n', &mut buf)?;
                    ensure!(n != 0, "app-server closed");
                    ensure!(n as u64 <= MAX, "app-server message exceeds 8 MiB");
                    Ok(serde_json::from_slice(&buf)?)
                })();
                let failed = packet.is_err();
                if incoming.send(packet).is_err() || failed {
                    break;
                }
            }
        })?;
        Ok(client)
    }

    fn send(&self, message: Value) -> Result<()> {
        self.tx
            .as_ref()
            .unwrap()
            .try_send(message)
            .map_err(|_| anyhow::anyhow!("app-server input unavailable"))
    }

    fn check(&self, until: Instant) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Acquire), "cancelled");
        ensure!(Instant::now() < until, "timeout");
        Ok(())
    }

    fn pump(&mut self, until: Instant) -> Result<Option<Value>> {
        self.check(until)?;
        let slice = until
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        let msg = match self.rx.recv_timeout(slice) {
            Ok(Err(_)) if self.fork.is_some() => bail!("failed to read app-server packet"),
            Ok(msg) => msg?,
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(None),
            Err(_) => bail!("app-server disconnected"),
        };
        let Some(method) = msg["method"].as_str() else {
            return Ok(Some(msg));
        };
        if let Some(id) = msg.get("id") {
            self.send(
                json!({"id":id,"error":{"code":-32601,"message":"Interactive requests denied"}}),
            )?;
        } else if let Some(monitor) = &mut self.fork {
            // The first failure aborts the run. Keep observing during cleanup,
            // but let its RPCs drain their responses even if observation fails again.
            if monitor.observe(method, &msg["params"]).is_err() && !self.fork_observation_failed {
                self.fork_observation_failed = true;
                bail!("fork notification processing failed");
            }
        } else {
            self.events.observe(method, &msg["params"])?;
        }
        Ok(None)
    }

    fn initialize(&mut self) -> Result<()> {
        let mut params = json!({
            "clientInfo": {"name":"zerg","title":"ZERG","version":env!("CARGO_PKG_VERSION")}
        });
        if self.fork.is_some() {
            params["capabilities"] = json!({"experimentalApi":true});
        }
        self.call("initialize", params)?;
        self.send(json!({"method":"initialized","params":{}}))
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let reply = self.request(method, params)?;
        rpc_result(method, reply, self.fork.is_some())?
            .with_context(|| format!("{method}: app-server request failed"))
    }

    fn call_optional(&mut self, method: &str, params: Value) -> Result<Option<Value>> {
        optional_rpc_result(method, self.request(method, params), self.fork.is_some())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let until = self.deadline.min(Instant::now() + Duration::from_secs(90));
        self.check(until)?;
        self.sequence += 1;
        self.send(json!({"id":self.sequence,"method":method,"params":params}))?;
        loop {
            let Some(msg) = self.pump(until)? else {
                continue;
            };
            if msg["id"] == self.sequence {
                return Ok(msg);
            }
        }
    }

    fn archive(&mut self, thread: &str, turn: &str) -> Result<bool> {
        self.deadline = self.deadline.min(Instant::now() + Duration::from_secs(10));
        let view = self.call(
            "thread/read",
            json!({"threadId":thread,"includeTurns":false}),
        )?;
        let list = self.call(
            "thread/turns/list",
            json!({"threadId":thread,"limit":2,"itemsView":"notLoaded"}),
        )?;
        if self.events.changed || !safe_to_archive(thread, turn, &list, &view["thread"]) {
            return Ok(false);
        }
        self.call("thread/archive", json!({"threadId":thread}))?;
        Ok(true)
    }
}

fn safe_to_archive(thread: &str, turn: &str, list: &Value, view: &Value) -> bool {
    list["data"]
        .as_array()
        .is_some_and(|rows| rows.len() == 1 && rows[0]["id"] == turn)
        && list["nextCursor"].is_null()
        && view["id"] == thread
        && view["ephemeral"] != true
        && view["parentThreadId"].is_null()
        && matches!(view["status"]["type"].as_str(), Some("idle" | "notLoaded"))
}

impl Drop for Client {
    fn drop(&mut self) {
        if !self.events.turn.is_empty() && !self.events.done() {
            let _ = self.send(json!({"id":self.sequence+1, "method":"turn/interrupt",
                "params":{"threadId":self.events.thread,"turnId":self.events.turn}}));
        }
        self.tx.take();
        let _ = self.process.wait_timeout(Duration::from_millis(250));
        #[cfg(windows)]
        drop(self.job.take());
        if !matches!(self.process.try_wait(), Ok(Some(_))) {
            let _ = self.process.kill();
            let _ = self.process.wait_timeout(Duration::from_millis(250));
        }
    }
}

fn default_model(models: &Value, effort: &str) -> Result<String> {
    let row = models["data"]
        .as_array()
        .and_then(|rows| rows.iter().find(|m| m["isDefault"] == true))
        .context("missing default model")?;
    ensure!(
        row["supportedReasoningEfforts"]
            .as_array()
            .is_some_and(|rows| { rows.iter().any(|e| e["reasoningEffort"] == effort) }),
        "unsupported effort: {effort}"
    );
    Ok(row["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing model id")?
        .to_owned())
}

pub(crate) fn host_access() -> bool {
    std::env::var("ZERG_CONTROLLER_HOST_ACCESS").as_deref() == Ok("1")
}

fn thread_options(
    effort: &str,
    dirs: &[PathBuf],
    compact: bool,
    writable: bool,
    native: bool,
) -> Value {
    let mut params = json!({"approvalPolicy":"never","config":{"model_reasoning_effort":effort}});
    // Leave the profile to Codex. Never request an elevated sandbox.
    if !writable || !native {
        params["sandbox"] = json!(if writable {
            "workspace-write"
        } else {
            "read-only"
        });
        params["config"]["sandbox_workspace_write"] = json!({
            "writable_roots":dirs,"network_access":false,
            "exclude_tmpdir_env_var":true,"exclude_slash_tmp":true});
    }
    if compact {
        // Use a dotted override. Replacing the features table also resets
        // app-server's lean profile, including disabled plugins and memories.
        params["config"]["features.compress_skill_paths"] = json!(true);
    }
    params
}

fn workspace_policy(dirs: &[PathBuf]) -> Value {
    json!({"type":"workspaceWrite","writableRoots":dirs,"networkAccess":false,
        "excludeTmpdirEnvVar":true,"excludeSlashTmp":true})
}

fn check_policy(
    result: &Value,
    cwd: &std::path::Path,
    writable: bool,
    dirs: &[PathBuf],
) -> Result<()> {
    let sandbox = &result["sandbox"];
    ensure!(
        result["cwd"].as_str().map(std::path::Path::new) == Some(cwd)
            && result["approvalPolicy"] == "never",
        "unexpected workspace or approval policy"
    );
    if writable && host_access() {
        ensure!(
            *sandbox == json!({"type":"dangerFullAccess"}),
            "unexpected host sandbox"
        );
    } else if writable {
        ensure!(
            *sandbox == workspace_policy(dirs),
            "unexpected workspace-write sandbox or writable roots"
        );
    } else {
        ensure!(
            dirs.is_empty() && sandbox["type"] == "readOnly" && sandbox["networkAccess"] == false,
            "unexpected read-only sandbox"
        );
    }
    Ok(())
}

pub fn run(req: Request, cancel: Arc<AtomicBool>, notify: impl Fn(&str, &str)) -> Result<Outcome> {
    let mut client = Client::start(&req, cancel)?;
    client.initialize()?;
    let model = default_model(
        &client.call("model/list", json!({"limit":100}))?,
        &req.effort,
    )?;
    let mut params = thread_options(
        &req.effort,
        &req.write_dirs,
        !req.persistent && !req.full_context,
        req.writable,
        host_access(),
    );
    params["cwd"] = json!(req.cwd);
    params["model"] = json!(model);
    params["ephemeral"] = json!(!req.persistent);
    let started = client.call("thread/start", params)?;
    check_policy(&started, &req.cwd, req.writable, &req.write_dirs)?;
    let row = &started["thread"];
    let thread_id = row["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing thread id")?
        .to_owned();
    ensure!(
        row["ephemeral"].as_bool() == Some(!req.persistent)
            && row["parentThreadId"].is_null()
            && row["turns"].as_array().is_none_or(Vec::is_empty),
        "unexpected thread state"
    );
    client.events.thread = thread_id.clone();
    notify(&thread_id, "");
    let name = json!({"threadId":thread_id,"name":req.title});
    if req.persistent {
        client.call("thread/name/set", name)?;
    } else {
        let _ = client.call_optional("thread/name/set", name)?;
    }
    let response = client.call(
        "turn/start",
        json!({
            "threadId":thread_id, "model":model, "effort":req.effort,
            "input":[{"type":"text","text":req.prompt}]
        }),
    )?;
    let turn_id = response["turn"]["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing turn id")?
        .to_owned();
    client.events.turn = turn_id.clone();
    notify(&thread_id, &turn_id);
    while !client.events.done() {
        client.pump(client.deadline)?;
    }
    let turn = &client.events.pending[&turn_id];
    let status = turn.status.as_deref().unwrap_or("unknown");
    ensure!(status == "completed", "turn ended with status {status}");
    ensure!(
        !turn.text.trim().is_empty(),
        "turn completed without final text"
    );
    // A final marker cannot vouch for a rejected patch. Preserve the original
    // diagnostic and usage, and let the ordinary dependency gate see failure.
    let text = match turn.patches.failure() {
        Some(reason) if req.writable => {
            let report = turn.text.trim_end();
            let body = match report.lines().last().map(str::trim) {
                Some("SWARM_PASS" | "SWARM_FAIL") => {
                    report.rsplit_once('\n').map_or("", |(body, _)| body)
                }
                _ => report,
            };
            format!("{reason}\n{body}\nSWARM_FAIL")
        }
        _ => turn.text.clone(),
    };
    let archived = req.persistent && client.archive(&thread_id, &turn_id).unwrap_or(false);
    Ok(Outcome {
        usage: client.events.usage.remove(&turn_id),
        thread_id,
        turn_id,
        text,
        archived,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_worker_naming_preserves_legacy_replies() -> Result<()> {
        let method = "thread/name/set";
        let denied = json!({"error":{"message":"private"}});
        assert_eq!(optional_rpc_result(method, Ok(denied), false)?, None);
        assert_eq!(
            optional_rpc_result(method, Ok(json!({"result":null})), false)?,
            Some(Value::Null)
        );
        Ok(())
    }

    #[test]
    fn optional_fork_naming_only_tolerates_host_rejection() -> Result<()> {
        let method = "thread/name/set";
        let denied = json!({"error":{"code":-32600,"message":"private"}});
        assert_eq!(optional_rpc_result(method, Ok(denied.clone()), true)?, None);
        assert!(rpc_result(method, denied, false).is_err());
        let mock = json!({"id":5,"error":{"code":-1,"message":"private-server-error"}});
        assert_eq!(optional_rpc_result(method, Ok(mock), true)?, None);
        assert_eq!(
            optional_rpc_result(method, Ok(json!({"result":{}})), true)?,
            Some(json!({}))
        );
        for bad in [
            json!({}),
            json!({"error":null}),
            json!({"error":{}}),
            json!({"error":{"message":"private"}}),
            json!({"error":{"code":"-1","message":"private"}}),
            json!({"error":{"code":-1,"message":" "}}),
            json!({"error":{"code":-1,"message":false}}),
            json!({"error":{"code":-1,"message":"private"},"result":{}}),
            json!({"error":{"code":-1,"message":"private"},"params":{}}),
            json!({"jsonrpc":"1.0","error":{"code":-1,"message":"private"}}),
            json!({"result":"private"}),
            json!({"result":null}),
        ] {
            let error = optional_rpc_result(method, Ok(bad), true).unwrap_err();
            assert!(!error.to_string().contains("private"));
        }
        for failure in [
            "app-server disconnected",
            "fork notification processing failed",
        ] {
            let reply = Err(anyhow::anyhow!(failure));
            let error = optional_rpc_result(method, reply, true).unwrap_err();
            assert_eq!(error.to_string(), failure);
        }
        Ok(())
    }

    #[test]
    fn compact_skill_paths_preserve_the_feature_table_and_policy() {
        let dirs = [std::env::current_dir().unwrap().join("src")];
        let full = thread_options("high", &dirs, false, true, false);
        let mut compact = thread_options("high", &dirs, true, true, false);
        assert!(compact["config"].get("features").is_none());
        assert_eq!(
            compact["config"]
                .as_object_mut()
                .unwrap()
                .remove("features.compress_skill_paths"),
            Some(json!(true))
        );
        assert_eq!(compact, full);
        assert_eq!(
            full["config"]["sandbox_workspace_write"]["writable_roots"],
            json!(dirs)
        );
        assert_eq!(full["sandbox"], "workspace-write");
        let host = thread_options("high", &dirs, true, true, true);
        assert!(host.get("sandbox").is_none());
        assert!(host["config"].get("sandbox_workspace_write").is_none());
        assert_eq!(
            thread_options("high", &[], true, false, true)["sandbox"],
            "read-only"
        );
    }

    #[test]
    fn child_cannot_inherit_zerg_dispatch() -> Result<()> {
        let names = ["SWARM_WRITE_ROOT", "SWARM_ALLOW_FUTURE", "SWARM_TEST_MODE"];
        let cmd = server_command(None, names.map(OsString::from), false, false, "")?;
        let mut args = cmd.get_args();
        assert_eq!(args.next().unwrap(), "app-server");
        assert_eq!(args.next().unwrap(), "-c");
        let config = args.next().unwrap().to_str().unwrap();
        let tools = config
            .strip_prefix("mcp_servers.zerg.disabled_tools=")
            .unwrap();
        let disabled = serde_json::from_str::<Vec<String>>(tools)?;
        assert_eq!(
            disabled,
            [
                "zerg_execute",
                "zerg_batch",
                "zerg_run",
                "zerg_wait",
                "zerg_status",
                "zerg_result",
                "zerg_control",
                "zerg_team"
            ]
        );
        for tool in [
            "zerg_hook",
            "zerg_info",
            "zerg_search",
            "zerg_stats",
            "zerg_resume",
        ] {
            assert!(!disabled.iter().any(|name| name == tool));
        }
        let args: Vec<_> = args.map(|arg| arg.to_str().unwrap()).collect();
        assert!(args.contains(&r#"mcp_servers.zerg.args=["mcp"]"#));
        let binary = json!(std::env::current_exe()?);
        assert!(args.contains(&format!("mcp_servers.zerg.command={binary}").as_str()));
        for flag in ["RUN", "WRITE", "EXEC", "PERSIST"] {
            let setting = format!(r#"mcp_servers.zerg.env.SWARM_ALLOW_{flag}="0""#);
            assert!(args.contains(&setting.as_str()));
        }
        let removed = |cmd: &Command, name: &str| {
            cmd.get_envs()
                .any(|(key, value)| key == name && value.is_none())
        };
        assert!(names.iter().all(|name| removed(&cmd, name)));
        let mock = server_command(
            Some("mock.py".into()),
            names.map(OsString::from),
            false,
            false,
            "extra",
        )?;
        assert_eq!(mock.get_args().count(), 2);
        assert!(removed(&mock, "SWARM_WRITE_ROOT"));
        assert!(removed(&mock, "SWARM_ALLOW_FUTURE"));
        assert!(!removed(&mock, "SWARM_TEST_MODE"));
        Ok(())
    }

    #[test]
    fn legacy_dispatch_is_always_disabled_in_children() -> Result<()> {
        let cmd = server_command(None, [], false, false, "")?;
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.contains(&"mcp_servers.swarm.enabled=false"));
        assert!(
            args.iter()
                .any(|a| a.starts_with("mcp_servers.swarm.command="))
        );
        Ok(())
    }

    #[test]
    fn only_temporary_code_workers_trim_context() -> Result<()> {
        let omit = " foo-1,Bar_2,,zerg,swarm,ZERG,SwArm,a.b,x=y,bad name,中文";
        let light = server_command(None, [], false, false, omit)?;
        let args: Vec<_> = light.get_args().map(|a| a.to_str().unwrap()).collect();
        let start = args.iter().position(|a| *a == "--disable").unwrap();
        let extra = [
            "--disable",
            "apps",
            "--disable",
            "plugins",
            "--disable",
            "memories",
            "-c",
            "mcp_servers.zerg.omit_tools_from=[]",
            "-c",
            "mcp_servers.foo-1.enabled=false",
            "-c",
            "mcp_servers.Bar_2.enabled=false",
        ];
        assert_eq!(&args[start..start + extra.len()], extra.as_slice());
        let common = [&args[..start], &args[start + extra.len()..]].concat();
        assert!(
            common
                .iter()
                .any(|a| a.starts_with("mcp_servers.zerg.disabled_tools="))
        );
        assert!(common.contains(&"mcp_servers.swarm.enabled=false"));
        for (persistent, full_context) in [(false, true), (true, false), (true, true)] {
            let cmd = server_command(None, [], persistent, full_context, omit)?;
            let full: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            assert_eq!(full, common);
            assert!(!full.contains(&"--disable"));
            assert_eq!(
                full.iter()
                    .filter(|a| a.ends_with(".enabled=false"))
                    .count(),
                1
            );
        }
        Ok(())
    }

    #[test]
    fn only_the_default_models_supported_efforts_are_allowed() {
        let models = json!({"data":[{"id":"a","isDefault":false},{"id":"b","isDefault":true,
            "supportedReasoningEfforts":[{"reasoningEffort":"medium"}]}]});
        assert_eq!(default_model(&models, "medium").unwrap(), "b");
        assert!(default_model(&models, "high").is_err());
    }

    #[test]
    fn child_turn_keeps_patch_failures_without_taking_over_the_report() {
        let message = json!({"type":"agentMessage","text":"report"});
        let event = json!({"turnId":"t","item":message});
        assert_eq!(Turn::event_id("item/completed", &event, true), Some("t"));
        assert_eq!(Turn::event_id("item/completed", &event, false), None);
        let done = json!({"turn":{"id":"t","status":"completed","items":[
            message, {"type":"fileChange","status":"failed","changes":[{"path":"a.rs"}]},
            {"type":"agentMessage","phase":"commentary","text":"ignore"}
        ]}});
        for root in [false, true] {
            let mut turn = Turn::default();
            turn.observe("turn/completed", &done, root);
            assert_eq!(turn.status.as_deref(), Some("completed"));
            assert_eq!(turn.text, if root { "report" } else { "" });
            assert!(turn.patches.failure().unwrap().contains("a.rs"));
        }
    }

    #[test]
    fn usage_keeps_last_valid_matching_snapshot() -> Result<()> {
        let mut events = Events {
            thread: "thread".into(),
            ..Events::default()
        };
        let method = "thread/tokenUsage/updated";
        let total =
            json!({"inputTokens":10,"cachedInputTokens":2,"outputTokens":3,"totalTokens":13});
        let mut p = json!({"threadId":"thread","turnId":"t","tokenUsage":{"total":total}});
        events.observe(method, &p)?;
        events.turn = "t".into();
        assert_eq!(events.usage["t"], total);
        p["tokenUsage"]["total"]["outputTokens"] = json!(4);
        p["tokenUsage"]["total"]["totalTokens"] = json!(14);
        let expected = p["tokenUsage"]["total"].clone();
        p["tokenUsage"]["total"]["reasoningOutputTokens"] = json!(1);
        events.observe(method, &p)?;
        events.observe(method, &p)?;
        for bad in [json!(-1), json!(1.5), json!("4"), Value::Null] {
            p["tokenUsage"]["total"]["outputTokens"] = bad;
            events.observe(method, &p)?;
        }
        p["tokenUsage"] = json!({"last":total});
        events.observe(method, &p)?;
        p["tokenUsage"] = json!({"total":total});
        p["threadId"] = json!("other");
        events.observe(method, &p)?;
        p["threadId"] = json!("thread");
        p["turnId"] = json!("other");
        events.observe(method, &p)?;
        assert_eq!(events.usage["t"], expected);
        assert_eq!(events.usage.len(), 1);
        Ok(())
    }

    #[test]
    fn early_usage_cannot_exhaust_pending_turns() -> Result<()> {
        let mut events = Events {
            thread: "thread".into(),
            ..Events::default()
        };
        for i in 0..32 {
            events.observe("thread/tokenUsage/updated", &json!({
                "threadId":"thread","turnId":i.to_string(),
                "tokenUsage":{"total":{"inputTokens":1,"cachedInputTokens":0,"outputTokens":0,"totalTokens":1}}
            }))?;
        }
        assert!(events.pending.is_empty());
        events.turn = "t".into();
        events.observe(
            "turn/completed",
            &json!({"threadId":"thread","turn":{"id":"t","status":"completed"}}),
        )?;
        assert!(events.done());
        assert!(!events.usage.contains_key("t"));
        Ok(())
    }

    #[test]
    fn matches_early_notifications_by_both_ids() -> Result<()> {
        let mut events = Events {
            thread: "thread".into(),
            ..Events::default()
        };
        events.observe(
            "turn/completed",
            &json!({"threadId":"other","turn":{"id":"t","status":"completed"}}),
        )?;
        events.observe("item/completed", &json!({"threadId":"thread","turnId":"t","item":{"type":"agentMessage","text":"answer"}}))?;
        events.turn = "t".into();
        events.observe(
            "turn/completed",
            &json!({"threadId":"thread","turn":{"id":"other","status":"completed"}}),
        )?;
        assert!(!events.done());
        events.observe(
            "turn/completed",
            &json!({"threadId":"thread","turn":{"id":"t","status":"completed","items":[]}}),
        )?;
        assert!(events.done());
        assert_eq!(events.pending["t"].text, "answer");
        Ok(())
    }

    #[test]
    fn only_archive_the_same_idle_single_turn_thread() {
        let list = json!({"data":[{"id":"t"}]});
        let view = json!({"id":"a","status":{"type":"idle"}});
        assert!(safe_to_archive("a", "t", &list, &view));
        assert!(!safe_to_archive("b", "t", &list, &view));
        assert!(!safe_to_archive("a", "other", &list, &view));
        assert!(!safe_to_archive(
            "a",
            "t",
            &json!({"data":[{"id":"t"},{"id":"new"}]}),
            &view
        ));
        assert!(!safe_to_archive(
            "a",
            "t",
            &json!({"data":[{"id":"t"}],"nextCursor":"more"}),
            &view
        ));
        for patch in [
            json!({"parentThreadId":"other"}),
            json!({"status":{"type":"active"}}),
            json!({"ephemeral":true}),
        ] {
            let mut bad = view.clone();
            bad.as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            assert!(!safe_to_archive("a", "t", &list, &bad));
        }
    }
}
