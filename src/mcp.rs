use crate::{Context, identity::Binding, role};
use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Result, ensure};
use serde_json::{Value, json};

const LATEST: &str = "2025-11-25";
const BATCH_VERSION: &str = "2025-03-26";
const VERSIONS: [&str; 4] = [LATEST, "2025-06-18", BATCH_VERSION, "2024-11-05"];
const MAX_LINE: usize = 8 * 1024 * 1024;
const MAX_WATCHES: usize = 4;

fn check_binding(
    name: &str,
    fixed: Option<&str>,
    current: &str,
    binding: Binding,
    meta: &Value,
    mut manager: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    const DENIED: &str = "conflicting or subordinate MCP identity";
    if !matches!(binding, Binding::Conflict | Binding::Child)
        && fixed.is_none_or(|id| id == current)
    {
        return Ok(());
    }
    ensure!(name != "zerg_role" && !manager(current)?, DENIED);
    // A conflicting ID can be the manager even when ordinary routing chose another ID.
    if matches!(name, "zerg_run" | "zerg_control" | "zerg_team") {
        for id in [fixed, meta["threadId"].as_str(), meta["sessionId"].as_str()]
            .into_iter()
            .flatten()
        {
            ensure!(id == current || !manager(id)?, DENIED);
        }
    }
    Ok(())
}

fn invoke(ctx: &Context, pinned: bool, name: &str, args: Value, meta: &Value) -> Result<Value> {
    let (current, binding) = ctx.for_call(meta, pinned)?;
    // Only an unpinned server without an inherited thread is shared across hosts.
    // Keep metadata precedence for ordinary calls on legacy clients.
    let fixed = pinned || std::env::var("CODEX_THREAD_ID").is_ok_and(|id| !id.trim().is_empty());
    check_binding(
        name,
        fixed.then_some(ctx.session.as_str()),
        &current.session,
        binding,
        meta,
        |id| {
            role::is_manager(&Context {
                session: id.to_owned(),
                ..ctx.clone()
            })
        },
    )?;
    if name == "zerg_role" {
        return role::call(&current, &args, binding == Binding::Host);
    }
    if name == "zerg_hook" && (pinned || binding != Binding::Fallback) {
        ensure!(
            args["session_id"] == current.session,
            "hook session mismatch"
        );
    }
    crate::dispatch(&current, name, args)
}

pub fn serve(ctx: &Context, pinned: bool) -> Result<()> {
    let ctx = ctx.clone();
    let mut server = Server {
        version: None,
        tools: crate::tools(),
        output: Arc::new(Mutex::new(io::stdout())),
        watches: Vec::new(),
        dispatch: Arc::new(move |name, args, meta| invoke(&ctx, pinned, name, args, meta)),
    };
    server.run(io::stdin().lock())
}

type Dispatch = dyn Fn(&str, Value, &Value) -> Result<Value> + Send + Sync;

struct Server<W> {
    version: Option<&'static str>,
    tools: Vec<Value>,
    output: Arc<Mutex<W>>,
    watches: Vec<JoinHandle<()>>,
    dispatch: Arc<Dispatch>,
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}})
}

fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "result":result})
}

fn tool_result(result: Result<Value>) -> Value {
    let (body, failed) = match result {
        Ok(body) => (body, false),
        Err(err) => (json!({"error": format!("{err:#}")}), true),
    };
    json!({"content": [{"type":"text", "text":body.to_string()}], "isError":failed})
}

fn write_frame(output: &Mutex<impl Write>, reply: &Value) -> Result<()> {
    let mut out = output
        .lock()
        .map_err(|_| anyhow::anyhow!("MCP output unavailable"))?;
    serde_json::to_writer(&mut *out, reply)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

impl<W: Write + Send + 'static> Server<W> {
    fn run(&mut self, mut input: impl BufRead) -> Result<()> {
        let mut line = Vec::new();
        loop {
            line.clear();
            let mut limited = input.by_ref().take((MAX_LINE + 1) as u64);
            if limited.read_until(b'\n', &mut line)? == 0 {
                return Ok(());
            }
            // Drain a rejected frame without allocating its remaining bytes.
            let reply = if line.len() > MAX_LINE && !line.ends_with(b"\n") {
                input.skip_until(b'\n')?;
                Some(error(&Value::Null, -32600, "Request exceeds 8 MiB"))
            } else {
                match serde_json::from_slice(&line) {
                    Ok(message) => self.handle(message),
                    Err(_) => Some(error(&Value::Null, -32700, "Parse error")),
                }
            };
            if let Some(reply) = reply {
                write_frame(&self.output, &reply)?;
            }
        }
    }

    fn handle(&mut self, message: Value) -> Option<Value> {
        if let Value::Array(batch) = message {
            if self.version != Some(BATCH_VERSION) || batch.is_empty() || batch.len() > 128 {
                return Some(error(&Value::Null, -32600, "Invalid or unsupported batch"));
            }
            let replies: Vec<_> = batch
                .into_iter()
                .filter_map(|item| self.request(item, true))
                .collect();
            return (!replies.is_empty()).then_some(Value::Array(replies));
        }
        self.request(message, false)
    }

    fn defer_watch(&mut self, id: &Value, args: Value, meta: &Value, batch: bool) -> Result<()> {
        ensure!(
            matches!(args["timeout_ms"].as_u64(), Some(1..=60_000)),
            "timeout_ms must be an integer from 0 to 60000"
        );
        ensure!(args["action"] == "watch", "expected watch for timeout_ms");
        ensure!(!batch, "send a waiting watch outside a batch");
        // Only the reader admits work. Never queue excess waits or join on EOF.
        self.watches.retain(|job| !job.is_finished());
        ensure!(self.watches.len() < MAX_WATCHES, "too many active watches");
        let dispatch = self.dispatch.clone();
        let output = self.output.clone();
        let id = id.clone();
        let meta = meta.clone();
        let job = thread::Builder::new()
            .spawn(move || {
                let result = dispatch("zerg_team", args, &meta);
                let reply = response(&id, tool_result(result));
                if write_frame(&output, &reply).is_err() {
                    eprintln!("ZERG MCP output unavailable");
                }
            })
            .map_err(|_| anyhow::anyhow!("cannot start watch"))?;
        self.watches.push(job);
        Ok(())
    }

    fn request(&mut self, message: Value, batch: bool) -> Option<Value> {
        if message.get("jsonrpc") != Some(&json!("2.0")) {
            return Some(error(&Value::Null, -32600, "Invalid Request"));
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // No outbound requests. Ignore responses rather than replying to them.
            if message.get("id").is_some()
                && (message.get("result").is_some() || message.get("error").is_some())
            {
                return None;
            }
            return Some(error(&Value::Null, -32600, "Invalid Request"));
        };
        // All notifications, including notifications/initialized, are one-way.
        // Never execute a tool without a request ID.
        let id = message.get("id")?;
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return Some(error(&Value::Null, -32600, "Invalid request ID"));
        }
        let params = message.get("params");
        if params.is_some_and(|p| !p.is_object()) {
            return Some(error(id, -32602, "Expected an object for params"));
        }
        let params = params.unwrap_or(&Value::Null);
        let result = match method {
            "ping" => json!({}),
            "initialize" => {
                if self.version.is_some() {
                    return Some(error(id, -32600, "Already initialized"));
                }
                let Some(requested) = params["protocolVersion"].as_str() else {
                    return Some(error(id, -32602, "Expected protocolVersion"));
                };
                let version = VERSIONS
                    .into_iter()
                    .find(|v| *v == requested)
                    .unwrap_or(LATEST);
                self.version = Some(version);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": env!("CARGO_PKG_NAME"), "version": env!("CARGO_PKG_VERSION")}
                })
            }
            "tools/list" | "tools/call" if self.version.is_none() => {
                return Some(error(id, -32002, "Server not initialized"));
            }
            "tools/list" => json!({"tools": self.tools}),
            "tools/call" => {
                let Some(name) = params["name"].as_str() else {
                    return Some(error(id, -32602, "Expected a tool name"));
                };
                if !self.tools.iter().any(|tool| tool["name"] == name) {
                    return Some(error(id, -32602, "Unknown tool"));
                }
                let args = match params.get("arguments") {
                    None => json!({}),
                    Some(value) if value.is_object() => value.clone(),
                    Some(_) => return Some(error(id, -32602, "Expected an object for arguments")),
                };
                // Only absent or integer-zero team timeouts can run inline.
                // Check this before interpreting action, including in legacy batches.
                if name == "zerg_team"
                    && args
                        .get("timeout_ms")
                        .is_some_and(|v| v.as_u64() != Some(0))
                {
                    let Err(err) = self.defer_watch(id, args, &params["_meta"], batch) else {
                        return None;
                    };
                    tool_result(Err(err))
                } else {
                    tool_result((self.dispatch)(name, args, &params["_meta"]))
                }
            }
            _ => return Some(error(id, -32601, "Method not found")),
        };
        Some(response(id, result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_thread_conflicts_protect_both_identities_without_pinning_reads() -> Result<()> {
        let meta = json!({"threadId":"other"});
        let check = |name: &str, fixed: Option<&str>, owner: &str| {
            check_binding(name, fixed, "other", Binding::Host, &meta, |id| {
                Ok(id == owner)
            })
        };
        check("zerg_role", None, "original")?;
        check("zerg_role", Some("other"), "other")?;
        check("zerg_run", None, "original")?;
        check("zerg_info", Some("original"), "original")?;
        assert!(check("zerg_role", Some("original"), "neither").is_err());
        for owner in ["original", "other"] {
            for name in ["zerg_run", "zerg_control", "zerg_team"] {
                assert!(check(name, Some("original"), owner).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn ignored_metadata_cannot_hide_a_manager_during_dispatch() {
        for meta in [
            json!({"threadId":"manager"}),
            json!({"threadId":"ordinary","sessionId":"manager"}),
        ] {
            let result = check_binding(
                "zerg_run",
                Some("ordinary"),
                "ordinary",
                Binding::Conflict,
                &meta,
                |id| Ok(id == "manager"),
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn role_mutations_require_a_single_matching_host_binding() {
        let ctx = Context {
            root: "root".into(),
            project: "project".into(),
            session: "owner".into(),
            host_access: false,
            data: "unused".into(),
        };
        for (pinned, meta) in [
            (false, json!(null)),
            (true, json!({})),
            (true, json!({"threadId":"elsewhere"})),
            (false, json!({"threadId":"owner","sessionId":"shared"})),
            (true, json!({"threadId":"owner","agentId":"worker"})),
            (false, json!({"threadId":"swarm-agent-reserved"})),
            (false, json!({"threadId":"child","parentThreadId":"owner"})),
        ] {
            for action in ["appoint", "release"] {
                let args = json!({"action":action});
                let err = invoke(&ctx, pinned, "zerg_role", args, &meta).unwrap_err();
                let message = err.to_string();
                assert!(message.contains("MCP"));
                assert!(!message.contains("owner") && !message.contains("elsewhere"));
            }
        }
    }

    fn server() -> Server<Vec<u8>> {
        Server {
            version: None,
            tools: vec![json!({"name":"echo","inputSchema":{"type":"object"}})],
            output: Arc::new(Mutex::new(Vec::new())),
            watches: Vec::new(),
            dispatch: Arc::new(|_, args, _| {
                anyhow::ensure!(args["fail"] != true, "test failure");
                Ok(args)
            }),
        }
    }

    fn initialize(version: &str) -> Value {
        json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{
            "protocolVersion":version, "capabilities":{}, "clientInfo":{"name":"test","version":"1"}
        }})
    }

    #[test]
    fn negotiates_versions_and_lists_tools() {
        let list = json!({"jsonrpc":"2.0","id":0,"method":"tools/list"});
        for requested in VERSIONS.into_iter().chain(["unknown"]) {
            let mut s = server();
            assert_eq!(s.handle(list.clone()).unwrap()["error"]["code"], -32002);
            let reply = s.handle(initialize(requested)).unwrap();
            let expected = if requested == "unknown" {
                LATEST
            } else {
                requested
            };
            assert_eq!(reply["id"], "init");
            assert_eq!(reply["result"]["protocolVersion"], expected);
            assert!(
                s.handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                    .is_none()
            );
            assert_eq!(
                s.handle(list.clone()).unwrap()["result"]["tools"][0]["name"],
                "echo"
            );
            assert_eq!(
                s.handle(initialize(requested)).unwrap()["error"]["code"],
                -32600
            );
        }
    }

    #[test]
    fn separates_protocol_and_tool_errors() {
        let mut s = server();
        s.handle(initialize(LATEST));
        let mut call =
            json!({"jsonrpc":"2.0","id":"x","method":"tools/call","params":{"name":"echo"}});
        let reply = s.handle(call.clone()).unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], "{}");
        assert_eq!(reply["result"]["isError"], false);
        call["params"]["arguments"] = json!({"fail":true});
        let reply = s.handle(call.clone()).unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(
            reply["result"]["content"][0]["text"],
            r#"{"error":"test failure"}"#
        );
        call["params"]["arguments"] = json!([]);
        assert_eq!(s.handle(call.clone()).unwrap()["error"]["code"], -32602);
        call["params"] = json!({"name":"missing"});
        assert_eq!(s.handle(call.clone()).unwrap()["error"]["code"], -32602);
        call["method"] = json!("missing");
        assert_eq!(s.handle(call.clone()).unwrap()["error"]["code"], -32601);
        call["id"] = Value::Null;
        assert_eq!(s.handle(call).unwrap()["error"]["code"], -32600);
    }

    #[test]
    fn handles_batches_only_for_march_2025() {
        let notice = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
        for version in VERSIONS {
            let mut s = server();
            s.handle(initialize(version));
            let reply = s.handle(json!([notice, ping])).unwrap();
            if version == BATCH_VERSION {
                assert_eq!(reply, json!([{"jsonrpc":"2.0","id":1,"result":{}}]));
                assert!(s.handle(json!([notice])).is_none());
            } else {
                assert_eq!(reply["error"]["code"], -32600);
            }
        }
    }

    #[test]
    fn recovers_from_corrupt_and_oversize_lines() {
        let mut input = vec![b'x'; MAX_LINE + 12];
        input.extend_from_slice(
            b"\n\xff\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\"}\r\n",
        );
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#);
        let mut server = server();
        server.run(&input[..]).unwrap();
        let output = server.output.lock().unwrap();
        let replies: Vec<Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["error"]["code"], -32600);
        assert_eq!(replies[1]["error"]["code"], -32700);
        assert_eq!(replies[2], json!({"jsonrpc":"2.0","id":8,"result":{}}));
    }
}
