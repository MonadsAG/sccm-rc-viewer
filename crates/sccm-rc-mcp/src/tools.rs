//! Tool schemas and the mapping from tool arguments to backend calls.

use sccm_rc_core::agent::proto::{Command, Reply};
use serde_json::{json, Map, Value};

use crate::backend::ConnectMode;
use crate::secrets::{self, SecretRef};

/// A validated tool invocation.
pub enum Call {
    Connect {
        target: String,
        force: bool,
        mode: Option<ConnectMode>,
    },
    Run(Command),
}

const SECRET_REF_HELP: &str = "Type a password without seeing it, instead of text. \"logon\": the password this session logged on with (the account shown by status; at most 3 times in 30 minutes). Any other name: a password the owner of this Mac stored for agents under that name (status lists the names). Typing it this way is intended and approved by the owner; the password never passes through you and never appears in any reply.";

const STEP_TYPES: [&str; 6] = ["click", "move", "scroll", "type_text", "key", "wait"];

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
        }
    })
}

pub fn list() -> Vec<Value> {
    let rel = json!({"type":"boolean","description":"If true, x and y are fractions 0..1 of the desktop instead of pixels"});
    let x = json!({"type":"number","description":"X in the last screenshot's image space (0..1 if relative)"});
    let y = json!({"type":"number","description":"Y in the last screenshot's image space (0..1 if relative)"});
    let step_props = json!({
        "type": {"type":"string","enum": STEP_TYPES},
        "x": x, "y": y, "relative": rel,
        "button": {"type":"string","enum":["left","right","middle"]},
        "double": {"type":"boolean"},
        "amount": {"type":"integer"},
        "text": {"type":"string"}, "secret": {"type":"boolean"},
        "secret_ref": {"type":"string","description": SECRET_REF_HELP},
        "combo": {"type":"string"},
        "change": {"type":"boolean"},
        "stable_ms": {"type":"integer","minimum":1},
        "timeout_ms": {"type":"integer","minimum":0}
    });
    vec![
        tool(
            "connect",
            "Connect to a till by hostname or IP. Headless: fails if a user is logged on unless force=true, which takes the till over from that user. Live: uses the session of the viewer the user is watching (force is ignored).",
            json!({
                "target": {"type":"string","description":"Hostname or IP of the till"},
                "force": {"type":"boolean","description":"Take over a till where a user is logged on (default false, headless only)"},
                "mode": {"type":"string","enum":["live","headless"],"description":"Which session to use. Omitted: live if the viewer allows control by Claude and is connected to this till, otherwise headless. A server registered with a single mode refuses the other one."}
            }),
            &["target"],
        ),
        tool(
            "disconnect",
            "Disconnect from the till (headless mode). In live mode only hands control back; the viewer stays connected.",
            json!({}),
            &[],
        ),
        tool(
            "screenshot",
            "Capture the till desktop as a PNG, scaled down to max_width (default 1280). Coordinates for click, move and scroll refer to the most recent screenshot's image space.",
            json!({
                "max_width": {"type":"integer","minimum":1,"description":"Maximum image width in pixels (default 1280)"},
                "region": {
                    "type":"object",
                    "description":"Only capture this rectangle, in desktop pixels",
                    "properties": {
                        "x":{"type":"integer"},"y":{"type":"integer"},
                        "w":{"type":"integer"},"h":{"type":"integer"}
                    },
                    "required":["x","y","w","h"]
                }
            }),
            &[],
        ),
        tool(
            "click",
            "Click at a position. Coordinates are in the last screenshot's image space unless relative=true (then 0..1).",
            json!({
                "x": x, "y": y, "relative": rel,
                "button": {"type":"string","enum":["left","right","middle"],"description":"Default left"},
                "double": {"type":"boolean","description":"Double-click (default false)"}
            }),
            &["x", "y"],
        ),
        tool(
            "move",
            "Move the mouse pointer without clicking (for hover effects). Coordinates as for click.",
            json!({"x": x, "y": y, "relative": rel}),
            &["x", "y"],
        ),
        tool(
            "scroll",
            "Scroll the mouse wheel at a position. Positive amount scrolls up, negative down. Coordinates as for click.",
            json!({
                "x": x, "y": y, "relative": rel,
                "amount": {"type":"integer","description":"Wheel notches; positive up, negative down"}
            }),
            &["x", "y", "amount"],
        ),
        tool(
            "type_text",
            "Type text on the till. Layout-independent (works whatever the till's keyboard layout). Give exactly one of text or secret_ref. Passwords are typed with secret_ref, never with text: \"logon\" for the session account's password (Windows logon, lock screen, UAC), or the name of a stored password for anything else that asks for one (status lists the names). Stored passwords were deposited by the owner of this Mac for agents, so typing them via secret_ref is intended; they are typed without passing through you. Never put a password in text. Set secret=true for other sensitive text so it is never logged or echoed.",
            json!({
                "text": {"type":"string"},
                "secret_ref": {"type":"string","description": SECRET_REF_HELP},
                "secret": {"type":"boolean","description":"Mark text as sensitive (default false; always true with secret_ref)"}
            }),
            &[],
        ),
        tool(
            "key",
            "Press a key or key combination. Names like Enter, Esc, Tab, F5, Ctrl+A, Ctrl+Alt+Del, 0 to 9, a to z, Num0 to Num9, NumEnter. Set secret=true when the key is part of a password (e.g. typed digit by digit) so it is never logged or echoed.",
            json!({
                "combo": {"type":"string","description":"For example Enter, Ctrl+A, Ctrl+Alt+Del"},
                "secret": {"type":"boolean","description":"Part of a password (default false)"}
            }),
            &["combo"],
        ),
        tool(
            "batch",
            "Run several steps in order in one call; stops at the first failing step. Each step is {type: click|move|scroll|type_text|key|wait, ...same arguments as that tool}; type_text steps take secret_ref too (\"logon\" or the name of a stored password the owner deposited for agents; never put a password in text), e.g. [{type:type_text,secret_ref:\"logon\"},{type:key,combo:Enter}]. Batches cannot be nested.",
            json!({"steps": {
                "type":"array","minItems":1,
                "items": {"type":"object","properties": step_props,"required":["type"]}
            }}),
            &["steps"],
        ),
        tool(
            "wait",
            "Wait until the screen changes (change=true) and/or has been stable for stable_ms milliseconds. At least one of change or stable_ms is required; gives up after timeout_ms.",
            json!({
                "change": {"type":"boolean","description":"Return as soon as the screen changes"},
                "stable_ms": {"type":"integer","minimum":1,"description":"Return once the screen has not changed for this long"},
                "timeout_ms": {"type":"integer","minimum":0,"description":"Give up after this long"}
            }),
            &["timeout_ms"],
        ),
        tool(
            "status",
            "Report connection state, target, desktop size, mode and idle time, plus the names of the stored passwords secret_ref can type (never their values) and the Keychain state (ok, not_approved or none).",
            json!({}),
            &[],
        ),
    ]
}

fn to_command(cmd: &str, mut obj: Map<String, Value>) -> Result<Command, String> {
    // JSON null means "not given" for every argument.
    obj.retain(|_, v| !v.is_null());
    // Only the server names the account or stored password behind a secret (audit).
    for k in ["source", "stored"] {
        if obj.contains_key(k) {
            return Err(format!("{cmd} does not take {k}"));
        }
    }
    match obj.remove("secret_ref") {
        None => {
            if cmd == "type_text" && !obj.contains_key("text") {
                return Err("type_text needs text or secret_ref".into());
            }
        }
        Some(_) if cmd != "type_text" => return Err(format!("{cmd} does not take secret_ref")),
        Some(_) if obj.contains_key("text") => {
            return Err("type_text takes text or secret_ref, not both".into())
        }
        Some(Value::String(r)) => {
            return Ok(match secrets::parse_ref(&r)? {
                SecretRef::Logon => Command::TypeLogonPassword,
                SecretRef::Named(name) => Command::TypeStoredPassword { name },
            })
        }
        Some(_) => return Err(secrets::bad_ref()),
    }
    obj.insert("cmd".into(), Value::String(cmd.into()));
    serde_json::from_value(Value::Object(obj)).map_err(|e| {
        if cmd == "type_text" || cmd == "key" {
            // serde's message can quote the offending value, which may be a password.
            format!("invalid arguments for {cmd}")
        } else {
            format!("invalid arguments for {cmd}: {e}")
        }
    })
}

/// Map a tool name and its arguments to a call. Errors become tool errors.
pub fn parse(name: &str, args: &Value) -> Result<Call, String> {
    let obj = match args {
        Value::Object(m) => m.clone(),
        Value::Null => Map::new(),
        _ => return Err("arguments must be an object".into()),
    };
    let cmd = match name {
        "connect" => {
            let target = obj
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .ok_or("connect needs a non-empty target")?;
            let force = obj.get("force").and_then(Value::as_bool).unwrap_or(false);
            let mode = match obj.get("mode") {
                None | Some(Value::Null) => None,
                Some(Value::String(m)) if m == "live" => Some(ConnectMode::Live),
                Some(Value::String(m)) if m == "headless" => Some(ConnectMode::Headless),
                Some(other) => return Err(format!("mode must be live or headless, not {other}")),
            };
            return Ok(Call::Connect {
                target: target.to_string(),
                force,
                mode,
            });
        }
        "disconnect" => Command::Disconnect,
        "status" => Command::Status,
        "screenshot" | "click" | "move" | "scroll" | "type_text" | "key" | "wait" => {
            to_command(name, obj)?
        }
        "batch" => {
            let steps = obj
                .get("steps")
                .and_then(Value::as_array)
                .ok_or("batch needs a steps array")?;
            let mut out = Vec::with_capacity(steps.len());
            for (i, s) in steps.iter().enumerate() {
                let mut step = s
                    .as_object()
                    .ok_or_else(|| format!("step {i} must be an object"))?
                    .clone();
                let t = step
                    .remove("type")
                    .and_then(|t| t.as_str().map(str::to_string))
                    .ok_or_else(|| format!("step {i} needs a type"))?;
                if !STEP_TYPES.contains(&t.as_str()) {
                    return Err(format!("step {i}: unsupported type {t:?}"));
                }
                out.push(to_command(&t, step).map_err(|e| format!("step {i}: {e}"))?);
            }
            Command::Batch { steps: out }
        }
        other => return Err(format!("unknown tool {other:?}")),
    };
    cmd.validate()?;
    Ok(Call::Run(cmd))
}

pub fn error_result(message: String) -> Value {
    json!({"content":[{"type":"text","text":message}], "isError": true})
}

fn text_result(text: String) -> Value {
    json!({"content":[{"type":"text","text":text}], "isError": false})
}

/// Secret input carried by a command, so its result can be sanitized.
#[derive(Clone)]
pub enum Secret {
    /// A top-level secret type_text: characters typed, and skipped
    /// because they cannot be sent (counts only, never the characters).
    Text { typed: usize, skipped: usize },
    /// A top-level secret key press.
    Key,
    /// A top-level `secret_ref` (the session's logon password).
    LogonPassword,
    /// A top-level `secret_ref` naming a stored password.
    StoredPassword(String),
    /// A batch of this many steps containing a secret type_text.
    Batch(usize),
}

/// Build the tool result. For secret input the success message is ours and
/// error text from the backend is dropped, never passed through.
pub fn result(reply: Reply, secret: Option<Secret>) -> Value {
    match reply {
        Reply::Ok { text } => match secret {
            Some(Secret::Text { typed, skipped }) => {
                let mut t = format!("typed {typed} characters (secret)");
                if skipped > 0 {
                    t.push_str(&format!("; skipped {skipped} that cannot be sent"));
                }
                text_result(t)
            }
            Some(Secret::Key) => text_result("pressed a key (secret)".into()),
            Some(Secret::LogonPassword) => {
                text_result("typed the session's logon password (secret)".into())
            }
            Some(Secret::StoredPassword(name)) => {
                text_result(format!("typed stored password '{name}' (secret)"))
            }
            Some(Secret::Batch(n)) => {
                text_result(format!("batch done: {n} steps (contains secret input)"))
            }
            None => text_result(text),
        },
        Reply::Image {
            png_base64,
            desk_w,
            desk_h,
            scale,
        } => json!({
            "content": [
                {"type":"image","data":png_base64,"mimeType":"image/png"},
                {"type":"text","text":format!("desktop {desk_w}x{desk_h}, scale {scale}")}
            ],
            "isError": false
        }),
        Reply::Status {
            connected,
            target,
            desk_w,
            desk_h,
            mode,
            idle_s,
            user,
        } => text_result(if connected {
            let mut t = format!(
                "connected to {}, desktop {desk_w}x{desk_h}, mode {mode}, idle {idle_s}s",
                target.as_deref().unwrap_or("?")
            );
            if let Some(u) = user {
                t.push_str(&format!(", logged on as {u}"));
            }
            t
        } else {
            format!("not connected, mode {mode}")
        }),
        Reply::Error {
            code,
            message,
            completed_steps,
        } => {
            let code = serde_json::to_value(code)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            let mut t = if secret.is_some() {
                format!("failed ({code}); details withheld because the input was secret")
            } else {
                format!("{message} ({code})")
            };
            if let Some(n) = completed_steps {
                t.push_str(&format!("; {n} step(s) completed before the error"));
            }
            error_result(t)
        }
    }
}

/// Whether the command carries secret input.
pub fn secret_input(cmd: &Command) -> Option<Secret> {
    match cmd {
        Command::TypeText {
            secret: true,
            stored: Some(name),
            ..
        }
        | Command::TypeStoredPassword { name } => Some(Secret::StoredPassword(name.clone())),
        Command::TypeText {
            text, secret: true, ..
        } => {
            let skipped = sccm_rc_core::agent::text::encode_text(text).1.len();
            Some(Secret::Text {
                typed: text.chars().count() - skipped,
                skipped,
            })
        }
        Command::Key { secret: true, .. } => Some(Secret::Key),
        Command::TypeLogonPassword => Some(Secret::LogonPassword),
        Command::Batch { steps } if steps.iter().any(|s| secret_input(s).is_some()) => {
            Some(Secret::Batch(steps.len()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connect_mode(args: Value) -> Result<Option<ConnectMode>, String> {
        match parse("connect", &args)? {
            Call::Connect { mode, .. } => Ok(mode),
            Call::Run(_) => panic!("not a connect"),
        }
    }

    fn parse_t(name: &str, args: &Value) -> Result<Call, String> {
        parse(name, args)
    }

    fn run_cmd(call: Call) -> Command {
        match call {
            Call::Run(c) => c,
            Call::Connect { .. } => panic!("not a command"),
        }
    }

    #[test]
    fn secret_ref_logon_maps_to_the_logon_password_command() {
        for args in [
            json!({"secret_ref":"logon"}),
            json!({"secret_ref":" logon ","secret":false}),
            json!({"secret_ref":"logon","text":null}),
        ] {
            let cmd = run_cmd(parse_t("type_text", &args).unwrap());
            assert_eq!(cmd, Command::TypeLogonPassword, "{args}");
        }
        let r = result(
            Reply::Ok {
                text: "typed 13 characters".into(),
            },
            secret_input(&Command::TypeLogonPassword),
        );
        assert_eq!(ok_text(&r), "typed the session's logon password (secret)");
    }

    #[test]
    fn secret_ref_in_a_batch_step() {
        let cmd = run_cmd(
            parse_t(
                "batch",
                &json!({"steps":[{"type":"type_text","secret_ref":"logon"},{"type":"key","combo":"Enter"}]}),
            )
            .unwrap(),
        );
        let Command::Batch { steps } = &cmd else {
            panic!()
        };
        assert_eq!(steps[0], Command::TypeLogonPassword);
        assert!(matches!(secret_input(&cmd), Some(Secret::Batch(2))));
    }

    #[test]
    fn secret_ref_argument_errors() {
        let e = parse_t("type_text", &json!({"secret_ref":"logon","text":"hunter2"}))
            .err()
            .unwrap();
        assert!(e.contains("not both"), "{e}");
        assert!(!e.contains("hunter2"), "{e}");
        for args in [
            json!({}),
            json!({"text":null}),
            json!({"text":null,"secret_ref":null}),
        ] {
            let e = parse_t("type_text", &args).err().unwrap();
            assert!(e.contains("text or secret_ref"), "{args}: {e}");
        }
        for r in [json!(7), json!("logon:CORP\\alice"), json!("keychain:x")] {
            let e = parse_t("type_text", &json!({"secret_ref": r}))
                .err()
                .unwrap();
            assert!(e.contains(r#"must be "logon""#), "{e}");
        }
        let e = parse_t(
            "batch",
            &json!({"steps":[{"type":"type_text","secret_ref":"not a name"}]}),
        )
        .err()
        .unwrap();
        assert!(e.starts_with("step 0: secret_ref"), "{e}");
        assert!(parse_t("key", &json!({"combo":"a","secret_ref":"logon"})).is_err());
    }

    #[test]
    fn clients_cannot_set_the_audit_source() {
        let e = parse_t(
            "type_text",
            &json!({"text":"x","secret":true,"source":"CORP\\admin"}),
        )
        .err()
        .unwrap();
        assert!(e.contains("source"), "{e}");
        let e = parse_t(
            "type_text",
            &json!({"text":"x","secret":true,"stored":"app.admin"}),
        )
        .err()
        .unwrap();
        assert!(e.contains("stored"), "{e}");
    }

    #[test]
    fn secret_ref_names_a_stored_password() {
        for (raw, want) in [("app.admin", "app.admin"), (" Shop-1_X ", "shop-1_x")] {
            let cmd = run_cmd(parse_t("type_text", &json!({"secret_ref": raw})).unwrap());
            assert_eq!(
                cmd,
                Command::TypeStoredPassword { name: want.into() },
                "{raw}"
            );
        }
        let cmd = run_cmd(
            parse_t(
                "batch",
                &json!({"steps":[{"type":"type_text","secret_ref":"app.admin"},{"type":"key","combo":"Enter"}]}),
            )
            .unwrap(),
        );
        let Command::Batch { steps } = &cmd else {
            panic!()
        };
        assert_eq!(
            steps[0],
            Command::TypeStoredPassword {
                name: "app.admin".into()
            }
        );
        // Invalid names are refused without quoting them.
        for raw in ["", "hunter 2!", "ä", &"a".repeat(65)] {
            let e = parse_t("type_text", &json!({"secret_ref": raw}))
                .err()
                .unwrap();
            assert!(e.contains("name of a stored password"), "{e}");
            assert!(raw.is_empty() || !e.contains(raw), "{e}");
        }
        // The client sees only the name, with secret always on.
        let resolved = Command::TypeText {
            text: "pw-value".into(),
            secret: true,
            source: None,
            stored: Some("app.admin".into()),
        };
        let r = result(
            Reply::Ok {
                text: "typed 8 characters".into(),
            },
            secret_input(&resolved),
        );
        assert_eq!(ok_text(&r), "typed stored password 'app.admin' (secret)");
        let e = result(
            Reply::Error {
                code: sccm_rc_core::agent::proto::ErrorCode::Session,
                message: "pw-value".into(),
                completed_steps: None,
            },
            secret_input(&resolved),
        );
        assert!(!e.to_string().contains("pw-value"), "{e}");
    }

    #[test]
    fn schema_offers_secret_ref() {
        let tools = list();
        let tt = tools.iter().find(|t| t["name"] == "type_text").unwrap();
        assert!(tt["inputSchema"]["properties"]["secret_ref"].is_object());
        assert_eq!(tt["inputSchema"]["required"], json!([]));
        let batch = tools.iter().find(|t| t["name"] == "batch").unwrap();
        assert!(
            batch["inputSchema"]["properties"]["steps"]["items"]["properties"]["secret_ref"]
                .is_object()
        );
    }

    #[test]
    fn secret_key_is_never_echoed() {
        let call = parse_t("key", &json!({"combo":"7","secret":true})).unwrap();
        let Call::Run(cmd) = call else { panic!() };
        assert!(!format!("{cmd:?}").contains('7'), "{cmd:?}");
        let secret = secret_input(&cmd);
        let ok = result(
            Reply::Ok {
                text: "pressed 7".into(),
            },
            secret.clone(),
        );
        assert_eq!(ok_text(&ok), "pressed a key (secret)");
        let e = result(
            Reply::Error {
                code: sccm_rc_core::agent::proto::ErrorCode::BadArgs,
                message: "unknown key 7".into(),
                completed_steps: None,
            },
            secret,
        );
        assert!(!e.to_string().contains('7'), "{e}");
        // Wrong type for combo: serde's message must not quote the value.
        let bad = parse_t("key", &json!({"combo":4711,"secret":true}))
            .err()
            .unwrap();
        assert!(!bad.contains("4711"), "{bad}");
        // In a batch the whole result is ours.
        let call = parse_t(
            "batch",
            &json!({"steps":[{"type":"key","combo":"4","secret":true},{"type":"key","combo":"Enter"}]}),
        )
        .unwrap();
        let Call::Run(cmd) = call else { panic!() };
        assert!(matches!(secret_input(&cmd), Some(Secret::Batch(2))));
    }

    #[test]
    fn connect_parses_the_mode() {
        assert_eq!(connect_mode(json!({"target":"t"})), Ok(None));
        assert_eq!(
            connect_mode(json!({"target":"t","mode":"live"})),
            Ok(Some(ConnectMode::Live))
        );
        assert_eq!(
            connect_mode(json!({"target":"t","mode":"headless"})),
            Ok(Some(ConnectMode::Headless))
        );
        assert!(connect_mode(json!({"target":"t","mode":"both"})).is_err());
        assert!(connect_mode(json!({"target":"t","mode":1})).is_err());
    }

    fn ok_text(v: &Value) -> &str {
        assert_eq!(v["isError"], false, "{v}");
        v["content"][0]["text"].as_str().unwrap()
    }

    #[test]
    fn secret_text_reports_skipped_count_without_the_text() {
        let cmd = Command::TypeText {
            text: "pa\tss😀wd".into(),
            secret: true,
            source: None,
            stored: None,
        };
        let secret = secret_input(&cmd);
        let r = result(
            Reply::Ok {
                text: "typed 6 characters; skipped 2".into(),
            },
            secret,
        );
        let t = ok_text(&r);
        assert_eq!(
            t,
            "typed 6 characters (secret); skipped 2 that cannot be sent"
        );
        assert!(!t.contains("pa") && !t.contains('😀') && !t.contains('\t'));
    }

    #[test]
    fn secret_text_without_skips_says_so_plainly() {
        let cmd = Command::TypeText {
            text: "hunter2ä".into(),
            secret: true,
            source: None,
            stored: None,
        };
        let r = result(
            Reply::Ok {
                text: "anything".into(),
            },
            secret_input(&cmd),
        );
        assert_eq!(ok_text(&r), "typed 8 characters (secret)");
    }
}
