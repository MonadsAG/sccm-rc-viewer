//! Minimal MCP server: newline-delimited JSON-RPC 2.0 over stdio.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::Result;
use sccm_rc_core::agent::proto::Command;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::backend::Backend;
use crate::secrets::{self, Store};
use crate::tools::{self, Call};

const PROTOCOL_VERSION: &str = "2025-06-18";

/// How often `secret_ref` may type the logon password within
/// [`LOGON_WINDOW`]. Nothing tells the server whether Windows accepted it;
/// after a password change every typing is a failed logon, and a client
/// retrying in a loop would lock the domain account. Enough for a logon plus
/// a UAC prompt plus one retry, below common lockout thresholds.
pub const LOGON_USES: usize = 3;
pub const LOGON_WINDOW: Duration = Duration::from_secs(30 * 60);

/// Rolling count of `secret_ref` typings (see [`LOGON_USES`]).
#[derive(Default)]
pub struct LogonBudget {
    uses: VecDeque<Instant>,
}

impl LogonBudget {
    /// Admit `n` more typings at `now`, or refuse them all.
    pub fn admit(&mut self, n: usize, now: Instant) -> Result<(), String> {
        while self
            .uses
            .front()
            .is_some_and(|t| now.duration_since(*t) >= LOGON_WINDOW)
        {
            self.uses.pop_front();
        }
        if self.uses.len() + n > LOGON_USES {
            let wait = self
                .uses
                .front()
                .map(|t| LOGON_WINDOW.saturating_sub(now.duration_since(*t)))
                .unwrap_or(LOGON_WINDOW);
            return Err(format!(
                "secret_ref: the logon password was already typed {} times in the last {} minutes; not typing it again (account lockout risk). If Windows rejected it, the saved password is out of date: log on in the viewer with the new one. Otherwise try again in {} minutes.",
                self.uses.len(),
                LOGON_WINDOW.as_secs() / 60,
                wait.as_secs().div_ceil(60).max(1),
            ));
        }
        self.uses.extend(std::iter::repeat_n(now, n));
        Ok(())
    }
}

pub struct Server {
    backend: Box<dyn Backend + Send>,
    logon_budget: LogonBudget,
    /// Stored passwords for agents (`secret_ref: "<name>"`), in memory.
    secrets: Store,
}

impl Server {
    /// A server reading stored passwords from the Keychain; starts loading
    /// them at once, without waiting.
    pub fn new(backend: Box<dyn Backend + Send>) -> Self {
        Self::with_secrets(backend, Store::new(secrets::Source::keychain()))
    }

    pub fn with_secrets(backend: Box<dyn Backend + Send>, mut secrets: Store) -> Self {
        secrets.start();
        Self {
            backend,
            logon_budget: LogonBudget::default(),
            secrets,
        }
    }

    pub async fn serve<R, W>(&mut self, mut input: R, mut output: W) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let r = self.run_loop(&mut input, &mut output).await;
        self.shutdown().await;
        r
    }

    /// Shut the backend down (e.g. on a signal, when `serve` was cancelled)
    /// and wipe the stored passwords from memory. Safe to call more than once.
    pub async fn shutdown(&mut self) {
        self.backend.shutdown().await;
        self.secrets.clear();
    }

    async fn run_loop<R, W>(&mut self, input: &mut R, output: &mut W) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if input.read_until(b'\n', &mut buf).await? == 0 {
                return Ok(());
            }
            let resp = match std::str::from_utf8(&buf) {
                Ok(line) if line.trim().is_empty() => continue,
                Ok(line) => self.handle_line(line).await,
                Err(_) => Some(rpc_error(Value::Null, -32700, "parse error: invalid UTF-8")),
            };
            if let Some(resp) = resp {
                let mut s = resp.to_string();
                s.push('\n');
                output.write_all(s.as_bytes()).await?;
                output.flush().await?;
            }
        }
    }

    /// Handle one JSON-RPC message; `None` for notifications.
    pub async fn handle_line(&mut self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if !msg.is_object() {
            return Some(rpc_error(Value::Null, -32600, "invalid request"));
        }
        // Notifications (no id) and stray responses (no method) get no reply.
        let id = msg.get("id").cloned()?;
        let method = msg.get("method").and_then(Value::as_str)?;
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => rpc_ok(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "sccm-rc-mcp", "version": env!("CARGO_PKG_VERSION")}
                }),
            ),
            "ping" => rpc_ok(id, json!({})),
            "tools/list" => rpc_ok(id, json!({"tools": tools::list()})),
            "tools/call" => {
                let result = self.call_tool(&params).await;
                rpc_ok(id, result)
            }
            other => rpc_error(id, -32601, &format!("method not found: {other}")),
        })
    }

    async fn call_tool(&mut self, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return tools::error_result("tools/call needs a tool name".into());
        };
        let args = params.get("arguments").cloned().unwrap_or(Value::Null);
        let call = match tools::parse(name, &args) {
            Ok(c) => c,
            Err(e) => return tools::error_result(e),
        };
        match call {
            Call::Connect {
                target,
                force,
                mode,
            } => {
                tracing::info!(target, force, mode = mode.map(|m| m.name()), "tool connect");
                // Stored passwords saved since the last load become available
                // here. Waits a few seconds at most (an unanswered dialog).
                self.secrets.reload().await;
                let reply = self.backend.connect_as(&target, force, mode).await;
                tools::result(reply, None)
            }
            Call::Run(cmd) => {
                let status = matches!(cmd, Command::Status);
                // Stored passwords come from memory, before anything else:
                // an unknown name must not use up the logon budget.
                let cmd = match self.secrets.resolve(cmd) {
                    Ok(c) => c,
                    Err(e) => return tools::error_result(format!("secret_ref: {e}")),
                };
                // Debug only: it redacts secret text; never serialize a Command here.
                tracing::info!("tool {name}: {cmd:?}");
                let uses = logon_uses(&cmd);
                if uses > 0 {
                    if let Err(e) = self.logon_budget.admit(uses, Instant::now()) {
                        return tools::error_result(e);
                    }
                }
                let secret = tools::secret_input(&cmd);
                let reply = self.backend.run(cmd).await;
                let mut result = tools::result(reply, secret);
                if status {
                    self.secrets.settle().await;
                    append_text(&mut result, &self.secrets.status_text());
                }
                result
            }
        }
    }
}

/// Add a line to the first text item of a tool result.
fn append_text(result: &mut Value, line: &str) {
    if let Some(Value::String(t)) = result.pointer_mut("/content/0/text") {
        t.push('\n');
        t.push_str(line);
    }
}

/// How many times the command types the logon password.
fn logon_uses(cmd: &Command) -> usize {
    match cmd {
        Command::TypeLogonPassword => 1,
        Command::Batch { steps } => steps.iter().map(logon_uses).sum(),
        _ => 0,
    }
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sccm_rc_core::agent::proto::{Button, Reply};
    use std::sync::{Arc, Mutex};

    struct FakeBackend {
        cmds: Arc<Mutex<Vec<Command>>>,
        reply: Reply,
    }

    #[async_trait]
    impl Backend for FakeBackend {
        async fn connect(&mut self, target: &str, force: bool) -> Reply {
            Reply::Ok {
                text: format!("connected {target} force={force}"),
            }
        }
        async fn run(&mut self, cmd: Command) -> Reply {
            self.cmds.lock().unwrap().push(cmd);
            self.reply.clone()
        }
        async fn shutdown(&mut self) {}
    }

    fn server(reply: Reply) -> (Server, Arc<Mutex<Vec<Command>>>) {
        server_with(reply, secrets::Source::empty())
    }

    fn server_with(reply: Reply, source: secrets::Source) -> (Server, Arc<Mutex<Vec<Command>>>) {
        let cmds = Arc::new(Mutex::new(Vec::new()));
        let s = Server::with_secrets(
            Box::new(FakeBackend {
                cmds: cmds.clone(),
                reply,
            }),
            Store::new(source),
        );
        (s, cmds)
    }

    /// Two stored passwords, `app.admin` and `other`.
    fn two_secrets() -> secrets::Source {
        secrets::Source {
            list: Arc::new(|| Ok(vec!["App.Admin".into(), "other".into()])),
            read: Arc::new(|a| Ok(Some(format!("value-of-{a}")))),
        }
    }

    fn ok() -> Reply {
        Reply::Ok {
            text: "done".into(),
        }
    }

    async fn rpc(s: &mut Server, v: Value) -> Value {
        s.handle_line(&v.to_string()).await.expect("response")
    }

    fn call(name: &str, args: Value) -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})
    }

    #[tokio::test]
    async fn initialize_reports_tools_capability() {
        let (mut s, _) = server(ok());
        let r = rpc(
            &mut s,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        )
        .await;
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["capabilities"], json!({"tools":{}}));
        assert_eq!(r["result"]["serverInfo"]["name"], "sccm-rc-mcp");
        assert!(s
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn tools_list_has_eleven_tools() {
        let (mut s, _) = server(ok());
        let r = rpc(
            &mut s,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await;
        let mut names: Vec<_> = r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                assert!(t["inputSchema"]["type"] == "object");
                assert!(!t["description"].as_str().unwrap().is_empty());
                t["name"].as_str().unwrap().to_string()
            })
            .collect();
        names.sort();
        let mut want = vec![
            "connect",
            "disconnect",
            "screenshot",
            "click",
            "move",
            "scroll",
            "type_text",
            "key",
            "batch",
            "wait",
            "status",
        ];
        want.sort();
        assert_eq!(names, want);
    }

    #[tokio::test]
    async fn click_maps_arguments() {
        let (mut s, cmds) = server(ok());
        let r = rpc(&mut s, call("click", json!({"x":10,"y":20,"double":true}))).await;
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(
            cmds.lock().unwrap().as_slice(),
            [Command::Click {
                x: 10.0,
                y: 20.0,
                relative: false,
                button: Button::Left,
                double: true
            }]
        );
    }

    #[tokio::test]
    async fn secret_text_not_echoed() {
        let (mut s, cmds) = server(Reply::Ok {
            text: "typed hunter22".into(),
        });
        let r = rpc(
            &mut s,
            call("type_text", json!({"text":"hunter22","secret":true})),
        )
        .await;
        let out = r.to_string();
        assert!(!out.contains("hunter22"), "{out}");
        assert!(out.contains("8 characters"), "{out}");
        assert_eq!(cmds.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn secret_ref_is_sent_as_logon_password_command_and_limited() {
        let (mut s, cmds) = server(ok());
        for _ in 0..LOGON_USES {
            let r = rpc(&mut s, call("type_text", json!({"secret_ref":"logon"}))).await;
            assert_eq!(r["result"]["isError"], false, "{r}");
            assert!(r.to_string().contains("logon password (secret)"), "{r}");
        }
        assert_eq!(cmds.lock().unwrap().len(), LOGON_USES);
        assert!(cmds
            .lock()
            .unwrap()
            .iter()
            .all(|c| *c == Command::TypeLogonPassword));
        // One more is refused before anything reaches the backend.
        let r = rpc(
            &mut s,
            call(
                "batch",
                json!({"steps":[{"type":"key","combo":"Tab"},{"type":"type_text","secret_ref":"logon"}]}),
            ),
        )
        .await;
        assert_eq!(r["result"]["isError"], true);
        assert!(r.to_string().contains("lockout"), "{r}");
        assert_eq!(cmds.lock().unwrap().len(), LOGON_USES);
    }

    #[tokio::test]
    async fn stored_passwords_are_typed_by_name_without_limit() {
        let (mut s, cmds) = server_with(ok(), two_secrets());
        rpc(&mut s, call("connect", json!({"target":"t"}))).await;
        for _ in 0..(LOGON_USES * 3) {
            let r = rpc(&mut s, call("type_text", json!({"secret_ref":"APP.admin"}))).await;
            assert_eq!(r["result"]["isError"], false, "{r}");
            assert_eq!(
                r["result"]["content"][0]["text"],
                "typed stored password 'app.admin' (secret)"
            );
            assert!(!r.to_string().contains("value-of"), "{r}");
        }
        let sent = cmds.lock().unwrap().clone();
        assert_eq!(sent.len(), LOGON_USES * 3);
        assert!(sent.iter().all(|c| *c
            == Command::TypeText {
                text: "value-of-App.Admin".into(),
                secret: true,
                source: None,
                stored: Some("app.admin".into()),
            }));
        // Named secrets do not use up the logon password's budget.
        for _ in 0..LOGON_USES {
            let r = rpc(&mut s, call("type_text", json!({"secret_ref":"logon"}))).await;
            assert_eq!(r["result"]["isError"], false, "{r}");
        }
        let r = rpc(&mut s, call("type_text", json!({"secret_ref":"logon"}))).await;
        assert!(r.to_string().contains("lockout"), "{r}");
        // A batch with a stored password.
        let r = rpc(
            &mut s,
            call(
                "batch",
                json!({"steps":[{"type":"type_text","secret_ref":"other"},{"type":"key","combo":"Enter"}]}),
            ),
        )
        .await;
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert!(!r.to_string().contains("value-of"), "{r}");
    }

    #[tokio::test]
    async fn unknown_stored_password_lists_names_and_sends_nothing() {
        let (mut s, cmds) = server_with(ok(), two_secrets());
        rpc(&mut s, call("connect", json!({"target":"t"}))).await;
        let r = rpc(&mut s, call("type_text", json!({"secret_ref":"hunter2"}))).await;
        assert_eq!(r["result"]["isError"], true);
        let t = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(t.contains("available: app.admin, other"), "{t}");
        assert!(!t.contains("hunter2") && !t.contains("value-of"), "{t}");
        let r = rpc(
            &mut s,
            call(
                "batch",
                json!({"steps":[{"type":"key","combo":"Tab"},{"type":"type_text","secret_ref":"nope"}]}),
            ),
        )
        .await;
        assert!(r.to_string().contains("step 1"), "{r}");
        assert!(cmds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn status_lists_stored_password_names_only() {
        let (mut s, _) = server_with(
            Reply::Status {
                connected: false,
                target: None,
                desk_w: 0,
                desk_h: 0,
                mode: "headless".into(),
                idle_s: 0,
                user: None,
            },
            two_secrets(),
        );
        rpc(&mut s, call("connect", json!({"target":"t"}))).await;
        let r = rpc(&mut s, call("status", json!({}))).await;
        assert_eq!(
            r["result"]["content"][0]["text"],
            "not connected, mode headless\nstored passwords: app.admin, other\nkeychain: ok"
        );
        let (mut s, _) = server(ok());
        let r = rpc(&mut s, call("status", json!({}))).await;
        let t = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(t.ends_with("stored passwords: none\nkeychain: none"), "{t}");
    }

    #[test]
    fn logon_budget_window() {
        let t0 = Instant::now();
        let mut b = LogonBudget::default();
        b.admit(2, t0).unwrap();
        // A batch that would go over is refused as a whole.
        assert!(b.admit(2, t0).is_err());
        b.admit(1, t0 + Duration::from_secs(60)).unwrap();
        let e = b.admit(1, t0 + Duration::from_secs(120)).unwrap_err();
        assert!(e.contains("try again in 28 minutes"), "{e}");
        // The first two drop out of the window.
        b.admit(2, t0 + LOGON_WINDOW).unwrap();
        assert!(b.admit(1, t0 + LOGON_WINDOW).is_err());
    }

    #[tokio::test]
    async fn unknown_tool_is_error() {
        let (mut s, cmds) = server(ok());
        let r = rpc(&mut s, call("format_disk", json!({}))).await;
        assert_eq!(r["result"]["isError"], true);
        assert!(cmds.lock().unwrap().is_empty());
        let r = rpc(&mut s, json!({"jsonrpc":"2.0","id":3,"method":"nope"})).await;
        assert_eq!(r["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn invalid_commands_are_tool_errors() {
        let (mut s, cmds) = server(ok());
        for (n, a) in [
            ("wait", json!({"timeout_ms":100})),
            ("batch", json!({"steps":[]})),
            ("batch", json!({"steps":[{"type":"batch","steps":[]}]})),
            ("click", json!({"x":"a","y":1})),
        ] {
            let r = rpc(&mut s, call(n, a.clone())).await;
            assert_eq!(r["result"]["isError"], true, "{n} {a}");
        }
        assert!(cmds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn batch_maps_steps() {
        let (mut s, cmds) = server(ok());
        let r = rpc(
            &mut s,
            call(
                "batch",
                json!({"steps":[{"type":"key","combo":"Enter"},{"type":"wait","stable_ms":200,"timeout_ms":1000}]}),
            ),
        )
        .await;
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(
            cmds.lock().unwrap().as_slice(),
            [Command::Batch {
                steps: vec![
                    Command::Key {
                        combo: "Enter".into(),
                        secret: false,
                    },
                    Command::Wait {
                        change: false,
                        stable_ms: Some(200),
                        timeout_ms: 1000
                    }
                ]
            }]
        );
    }

    #[tokio::test]
    async fn image_and_error_results() {
        let (mut s, _) = server(Reply::Image {
            png_base64: "QUJD".into(),
            desk_w: 1920,
            desk_h: 1080,
            scale: 0.5,
        });
        let r = rpc(&mut s, call("screenshot", json!({}))).await;
        let c = &r["result"]["content"];
        assert_eq!(c[0]["type"], "image");
        assert_eq!(c[0]["data"], "QUJD");
        assert_eq!(c[0]["mimeType"], "image/png");
        assert_eq!(c[1]["text"], "desktop 1920x1080, scale 0.5");

        let (mut s, _) = server(Reply::Error {
            code: sccm_rc_core::agent::proto::ErrorCode::NotConnected,
            message: "no till".into(),
            completed_steps: Some(2),
        });
        let r = rpc(&mut s, call("status", json!({}))).await;
        assert_eq!(r["result"]["isError"], true);
        let t = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(t.contains("no till") && t.contains('2'), "{t}");
    }

    struct Echo;

    #[async_trait]
    impl Backend for Echo {
        async fn connect(&mut self, _: &str, _: bool) -> Reply {
            ok()
        }
        async fn run(&mut self, cmd: Command) -> Reply {
            let text = serde_json::to_string(&cmd).unwrap();
            if matches!(cmd, Command::Batch { ref steps } if steps.len() == 3) {
                Reply::Error {
                    code: sccm_rc_core::agent::proto::ErrorCode::Session,
                    message: text,
                    completed_steps: Some(1),
                }
            } else {
                Reply::Ok { text }
            }
        }
        async fn shutdown(&mut self) {}
    }

    #[tokio::test]
    async fn batch_secret_not_echoed() {
        let mut s = Server::with_secrets(Box::new(Echo), Store::new(secrets::Source::empty()));
        for steps in [
            json!([{"type":"type_text","text":"hunter22","secret":true},{"type":"key","combo":"Enter"}]),
            json!([{"type":"key","combo":"Tab"},{"type":"type_text","text":"hunter22","secret":true},{"type":"key","combo":"Enter"}]),
        ] {
            let r = rpc(&mut s, call("batch", json!({"steps": steps}))).await;
            let out = r.to_string();
            assert!(!out.contains("hunter22"), "{out}");
        }
        // non-secret batch is passed through
        let r = rpc(
            &mut s,
            call("batch", json!({"steps":[{"type":"key","combo":"Tab"}]})),
        )
        .await;
        assert!(r.to_string().contains("Tab"));
    }

    #[tokio::test]
    async fn secret_type_text_parse_error_is_generic() {
        let (mut s, _) = server(ok());
        let r = rpc(
            &mut s,
            call("type_text", json!({"text":"hunter22","secret":"yes"})),
        )
        .await;
        assert_eq!(r["result"]["isError"], true);
        assert!(!r.to_string().contains("hunter22"));
        let r = rpc(
            &mut s,
            call(
                "batch",
                json!({"steps":[{"type":"type_text","text":"hunter22","secret":"yes"}]}),
            ),
        )
        .await;
        assert_eq!(r["result"]["isError"], true);
        assert!(!r.to_string().contains("hunter22"));
    }

    #[tokio::test]
    async fn invalid_utf8_line_is_parse_error_and_loop_continues() {
        let (mut s, _) = server(ok());
        let mut input: Vec<u8> = b"\xff\xfe\n".to_vec();
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n");
        let mut out = Vec::new();
        s.serve(tokio::io::BufReader::new(&input[..]), &mut out)
            .await
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["error"]["code"], -32700);
        assert_eq!(lines[0]["id"], Value::Null);
        assert_eq!(lines[1]["id"], 7);
    }

    #[tokio::test]
    async fn non_object_is_invalid_request_and_responses_ignored() {
        let (mut s, _) = server(ok());
        for bad in ["[1,2]", "42"] {
            let r = s.handle_line(bad).await.unwrap();
            assert_eq!(r["error"]["code"], -32600);
            assert_eq!(r["id"], Value::Null);
        }
        assert!(s
            .handle_line(r#"{"jsonrpc":"2.0","id":5,"result":{}}"#)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn connect_passes_force() {
        let (mut s, _) = server(ok());
        let r = rpc(
            &mut s,
            call("connect", json!({"target":"till1","force":true})),
        )
        .await;
        assert_eq!(
            r["result"]["content"][0]["text"],
            "connected till1 force=true"
        );
    }
}
