use anyhow::{Context as _, Result, bail, ensure};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

// The batch item schema and the single-command tool share one public contract.
pub(crate) const LANGUAGES: [&str; 4] = ["python", "powershell", "shell", "javascript"];
pub(crate) const REQUIRED: &[&str] = &["language", "code"];
pub(crate) const MIN_MS: u64 = 100;
pub(crate) const MAX_MS: u64 = 120_000;
pub(crate) const DEFAULT_MS: u64 = 30_000;
pub(crate) const MAX_QUERY_BYTES: usize = 512;
pub(crate) const REPLY_BYTES: usize = 16 * 1024;

pub(crate) fn enabled() -> bool {
    std::env::var("SWARM_ALLOW_EXEC").as_deref() == Ok("1")
}

pub(crate) fn properties() -> serde_json::Value {
    serde_json::json!({
        "language": {"type": "string", "enum": LANGUAGES},
        "code": {"type": "string"},
        "path": {"type": "string"},
        "query": {"type": "string"},
        "timeout_ms": {"type": "integer", "minimum": MIN_MS, "maximum": MAX_MS}
    })
}

const MAX_CODE: usize = 256 * 1024;
const MAX_OUTPUT: usize = 2 * 1024 * 1024;
const OVERFLOW_TAIL: usize = 4096;
const DRAIN_TIME: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub struct Output {
    pub text: String,
    pub bytes: usize,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
}

// Read one complete UTF-8 script. pwsh -Command - would parse stdin interactively
// and emit terminal control sequences, even for redirected streams.
const PWSH: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$PSStyle.OutputRendering = 'PlainText'
$OutputEncoding = [Console]::InputEncoding = [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$source = [Console]::In.ReadToEnd()
& ([scriptblock]::Create($source))
if ($null -ne $LASTEXITCODE) { exit $LASTEXITCODE }
"#;

pub(crate) fn validate_code(code: &str) -> Result<()> {
    ensure!(!code.trim().is_empty(), "代码不能为空");
    ensure!(code.len() <= MAX_CODE, "代码超过 256 KiB");
    ensure!(!code.contains('\0'), "代码包含 NUL 字符");
    Ok(())
}

fn command(language: &str, code: &str) -> Result<(Command, String)> {
    validate_code(code)?;
    let mut script = code.to_owned();
    let mut cmd = match language.trim().to_ascii_lowercase().as_str() {
        "python" | "py" => {
            let mut cmd = Command::new("python");
            cmd.args(["-B", "-X", "utf8", "-"])
                .env("PYTHONUNBUFFERED", "1")
                .env("PYTHONIOENCODING", "utf-8");
            cmd
        }
        "javascript" | "js" | "node" => {
            let mut cmd = Command::new("node");
            cmd.arg("-");
            cmd
        }
        "powershell" | "pwsh" | "shell" => {
            let mut cmd = Command::new("pwsh");
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", PWSH]);
            cmd
        }
        "cmd" => {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/d", "/q", "/k"]);
            #[cfg(windows)]
            std::os::windows::process::CommandExt::raw_arg(&mut cmd, "chcp 65001>nul");
            script = format!(
                "@echo off\r\n{}\r\n@exit %errorlevel%\r\n",
                code.replace("\r\n", "\n").replace('\n', "\r\n")
            );
            cmd
        }
        _ => bail!("不支持的语言，可用 python、javascript、powershell、shell 或 cmd"),
    };
    cmd.env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut cmd,
        windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
    );
    Ok((cmd, script))
}

#[cfg(windows)]
pub(crate) fn attach_job(child: &std::process::Child) -> Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    // SAFETY: unnamed job, valid default attributes. The only owned handle is
    // transferred to OwnedHandle, so unwinding also terminates assigned children.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(raw, child.as_raw_handle()) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(job)
    }
}

#[derive(Default)]
struct Capture {
    streams: [Vec<u8>; 2],
    tails: [std::collections::VecDeque<u8>; 2],
    bytes: usize,
}

impl Capture {
    fn push(&mut self, index: usize, chunk: &[u8]) {
        let keep = chunk.len().min(MAX_OUTPUT.saturating_sub(self.bytes));
        self.streams[index].extend_from_slice(&chunk[..keep]);
        // Huge builds can end in a single crucial diagnostic. Bound excess
        // independently per stream so verbose stdout cannot evict stderr.
        if keep < chunk.len() {
            let extra = &chunk[keep.max(chunk.len().saturating_sub(OVERFLOW_TAIL))..];
            let tail = &mut self.tails[index];
            tail.drain(..(tail.len() + extra.len()).saturating_sub(OVERFLOW_TAIL));
            tail.extend(extra);
        }
        self.bytes = self.bytes.saturating_add(chunk.len());
    }

    fn text(&self) -> String {
        fn decode(bytes: &[u8]) -> String {
            match std::str::from_utf8(bytes) {
                Ok(s) => s.to_owned(),
                Err(e) if e.error_len().is_none() => String::from_utf8_lossy(bytes).into_owned(),
                Err(_) => encoding_rs::GBK.decode(bytes).0.into_owned(),
            }
        }
        let mut text = String::new();
        for i in 0..2 {
            if self.streams[i].is_empty() && self.tails[i].is_empty() {
                continue;
            }
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&decode(&self.streams[i]));
            if !self.tails[i].is_empty() {
                let bytes: Vec<u8> = self.tails[i].iter().copied().collect();
                text.push_str("\n[output exceeded capture limit; retained tail]\n");
                text.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
        text
    }
}

fn drain(mut pipe: impl Read, index: usize, capture: Arc<Mutex<Capture>>) -> io::Result<()> {
    let mut buf = [0; 16 * 1024];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => capture.lock().unwrap().push(index, &buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn configure_env(cmd: &mut Command, path: Option<&Path>, keys: impl IntoIterator<Item = OsString>) {
    for key in keys {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name == "SWARM_WRITE_ROOT"
            || name.starts_with("SWARM_ALLOW_")
            || name.starts_with("SWARM_TEST_")
        {
            cmd.env_remove(key);
        }
    }
    for key in ["ZERG_FILE", "SWARM_FILE", "CTX_FILE"] {
        if let Some(path) = path {
            cmd.env(key, path);
        } else {
            cmd.env_remove(key);
        }
    }
}

pub fn run(
    ctx: &crate::Context,
    language: &str,
    code: &str,
    timeout_ms: u64,
    path: Option<&Path>,
) -> Result<Output> {
    ensure!(cfg!(windows), "执行器仅支持 Windows");
    let (mut cmd, script) = command(language, code)?;
    configure_env(&mut cmd, path, std::env::vars_os().map(|(key, _)| key));
    let start = Instant::now();
    let mut child = cmd
        .current_dir(&ctx.root)
        .spawn()
        .context("无法启动解释器")?;
    // All interpreters wait for stdin. Never send user code until the job owns
    // the process, and fail closed if the host does not support containment.
    #[cfg(windows)]
    let job = match attach_job(&child) {
        Ok(job) => job,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait_timeout(DRAIN_TIME);
            return Err(e.context("无法管理解释器进程树"));
        }
    };
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let capture = Arc::new(Mutex::new(Capture::default()));
    let (send, recv) = mpsc::channel();
    for (index, pipe) in [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)]
        .into_iter()
        .enumerate()
    {
        let copy = Arc::clone(&capture);
        let tx = send.clone();
        thread::Builder::new().spawn(move || {
            let _ = tx.send(drain(pipe, index, copy));
        })?;
    }
    // The writer can also block if a script exits early or stops reading stdin.
    thread::Builder::new().spawn(move || {
        let result = stdin.write_all(script.as_bytes());
        drop(stdin);
        let _ = send.send(result);
    })?;

    let budget = Duration::from_millis(timeout_ms).saturating_sub(start.elapsed());
    let status = child.wait_timeout(budget)?;
    // Close the job even after a successful exit. Descendants may still hold
    // stdout/stderr open; joining pipe threads unconditionally could hang MCP.
    #[cfg(windows)]
    drop(job);
    if status.is_none() {
        let _ = child.wait_timeout(DRAIN_TIME);
    }
    let end = Instant::now() + DRAIN_TIME;
    let mut incomplete = false;
    for _ in 0..3 {
        match recv.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(Ok(())) => {}
            Ok(Err(e)) if status.is_some_and(|s| s.success()) => {
                return Err(e).context("解释器管道读写失败");
            }
            Ok(Err(_)) => incomplete = true,
            Err(_) => {
                incomplete = true;
                break;
            }
        }
    }
    let data = capture.lock().unwrap();
    Ok(Output {
        text: data.text(),
        bytes: data.bytes,
        exit_code: status.and_then(|s| s.code()),
        timed_out: status.is_none(),
        truncated: incomplete || data.bytes > MAX_OUTPUT,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_aliases_override_or_block_inheritance() {
        let file = Path::new(r"D:\输入 文件.txt");
        for path in [Some(file), None] {
            let (mut cmd, _) = command("python", "pass").unwrap();
            configure_env(&mut cmd, path, []);
            for key in ["ZERG_FILE", "SWARM_FILE", "CTX_FILE"] {
                let entry = cmd.get_envs().find(|(name, _)| *name == key);
                assert_eq!(entry.unwrap().1, path.map(Path::as_os_str));
            }
        }
    }

    #[test]
    fn strips_control_variables_case_insensitively() {
        let mut cmd = Command::new("python");
        let keys = ["SWARM_ALLOW_EXEC", "Swarm_Test_Mode", "SWARM_TESTING"];
        configure_env(&mut cmd, None, keys.map(OsString::from));
        for key in &keys[..2] {
            assert!(
                cmd.get_envs()
                    .any(|(name, value)| name == *key && value.is_none())
            );
        }
        assert!(!cmd.get_envs().any(|(name, _)| name == "SWARM_TESTING"));
    }

    #[test]
    fn capture_shares_a_budget_and_keeps_counting() {
        let mut c = Capture::default();
        c.push(1, b"err");
        c.push(0, &vec![b'x'; MAX_OUTPUT]);
        c.push(1, b"more");
        assert_eq!(c.streams[0].len(), MAX_OUTPUT - 3);
        assert_eq!(c.streams[1], b"err");
        assert_eq!(c.bytes, MAX_OUTPUT + 7);
        assert!(c.text().ends_with("more"));
    }

    #[test]
    fn preserves_tail_on_both_pipes_after_overflow() {
        let mut c = Capture::default();
        c.push(0, &vec![b'x'; MAX_OUTPUT + 10000]);
        c.push(1, "最后报错".as_bytes());
        c.push(0, b"BUILD FAILED");
        assert_eq!(c.tails[0].len(), OVERFLOW_TAIL);
        let output = c.text();
        assert!(output.contains("BUILD FAILED"));
        assert!(output.ends_with("最后报错"));
    }

    #[test]
    fn decodes_streams_separately() {
        let mut c = Capture::default();
        c.push(0, "中文".as_bytes());
        c.push(1, &encoding_rs::GBK.encode("错误").0);
        assert_eq!(c.text(), "中文\n错误");
    }

    #[test]
    fn rejects_bad_inputs_before_starting_a_process() {
        assert!(command("python", "").is_err());
        assert!(command("python", &"x".repeat(MAX_CODE + 1)).is_err());
        assert!(command("unknown", "echo").is_err());
        assert!(command("pwsh", "a\0b").is_err());
    }
}
