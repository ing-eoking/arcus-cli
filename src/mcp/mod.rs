//! Minimal synchronous MCP server over stdio: one JSON-RPC message per line.
pub mod alert_tools;
pub mod channel;
pub mod config_tools;
pub mod remote_tools;
pub mod tools;

use crate::server::home::Home;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

const LATEST: &str = "2025-06-18";
/// Claude Code does not register a channel on protocol revision 2026-07-28: do not add it here.
const SUPPORTED: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// Given to Claude as context with the initialize result.
pub const INSTRUCTIONS: &str = "arcus-cli sends ARCUS failure alerts as <channel source=\"arcus\" ...> events. They are one-way \
notifications: show the alert to the user briefly and wait; analyze only when the user asks (use arcus_alerts and the log paths). \
Never restart servers on your own.";

/// The one stdout writer of `--mcp`: responses and channel notifications are written as whole lines under one lock.
#[derive(Clone)]
pub struct Out(Arc<Mutex<Box<dyn Write + Send>>>);
impl Out {
    pub fn new(w: impl Write + Send + 'static) -> Out { Out(Arc::new(Mutex::new(Box::new(w)))) }
    pub fn send(&self, v: &Value) -> io::Result<()> {
        let line = format!("{v}\n");
        let mut w = self.0.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(line.as_bytes())?;
        w.flush()
    }
}

pub struct Ctx {
    pub home: Home,
    /// This MCP server session's temporary gh config dir (`$XDG_RUNTIME_DIR/arcus-cli-gh-<pid>`), used for
    /// a login without a keyring; `None` outside `--mcp` or without a runtime dir.
    pub gh_session_dir: Option<std::path::PathBuf>,
}

impl Ctx {
    /// A context without a session gh dir (`--call`, tests).
    pub fn new(home: Home) -> Ctx { Ctx { home, gh_session_dir: None } }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult { pub text: String, pub structured: Option<Value>, pub is_error: bool }
impl ToolResult {
    pub fn ok(text: impl Into<String>, structured: Option<Value>) -> ToolResult {
        ToolResult { text: text.into(), structured, is_error: false }
    }
    pub fn err(text: impl Into<String>) -> ToolResult {
        ToolResult { text: text.into(), structured: None, is_error: true }
    }
    pub fn to_json(&self) -> Value {
        json!({"text": self.text, "structured": self.structured, "is_error": self.is_error})
    }
    #[allow(dead_code)] // used by the remote client
    pub fn from_json(v: &Value) -> Option<ToolResult> {
        Some(ToolResult {
            text: v.get("text")?.as_str()?.to_string(),
            structured: v.get("structured").filter(|s| !s.is_null()).cloned(),
            is_error: v.get("is_error")?.as_bool()?,
        })
    }
}

pub struct ToolSpec { pub name: &'static str, pub description: &'static str, pub input_schema: Value }

pub trait Tool {
    fn spec(&self) -> ToolSpec;
    fn call(&self, ctx: &Ctx, args: &Value) -> ToolResult;
}

pub fn arg_str(args: &Value, key: &str) -> Result<String, ToolResult> {
    arg_opt_str(args, key).ok_or_else(|| ToolResult::err(format!("missing argument `{key}`; ask the user for it")))
}
pub fn arg_opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}
pub fn arg_u64(args: &Value, key: &str) -> Option<u64> { args.get(key).and_then(Value::as_u64) }
pub fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn reply(id: &Value, result: Value) -> Value { json!({"jsonrpc": "2.0", "id": id, "result": result}) }
fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn call_tool(tools: &[Box<dyn Tool>], ctx: &Ctx, name: &str, args: &Value) -> ToolResult {
    match tools.iter().find(|t| t.spec().name == name) {
        Some(t) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| t.call(ctx, args)))
            .unwrap_or_else(|_| ToolResult::err(format!("tool `{name}` panicked; the server is still running (see stderr)"))),
        None => ToolResult::err(format!("unknown tool `{name}`")),
    }
}

/// Run one tool for `--call`: read a JSON object of arguments, write exactly one result line.
pub fn run_call(tool: &str, mut input: impl io::Read, mut output: impl Write, tools: Vec<Box<dyn Tool>>, ctx: Ctx) -> io::Result<bool> {
    let mut buf = String::new();
    let res = match input.read_to_string(&mut buf) {
        Err(e) => ToolResult::err(format!("cannot read arguments: {e}")),
        Ok(_) => {
            let parsed = if buf.trim().is_empty() { Ok(json!({})) } else { serde_json::from_str::<Value>(&buf) };
            match parsed {
                Ok(a) if a.is_object() => call_tool(&tools, &ctx, tool, &a),
                Ok(_) => ToolResult::err("arguments must be a JSON object"),
                Err(e) => ToolResult::err(format!("invalid arguments JSON: {e}")),
            }
        }
    };
    writeln!(output, "{}", json!({"arcus_call": 1, "tag": crate::TAG, "result": res.to_json()}))?;
    output.flush()?;
    Ok(!res.is_error)
}

fn handle(msg: &Value, tools: &[Box<dyn Tool>], ctx: &Ctx) -> Option<Value> {
    let id = msg.get("id")?; // notifications get no response
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").unwrap_or(&Value::Null);
    Some(match method {
        "initialize" => {
            let v = params.get("protocolVersion").and_then(Value::as_str)
                .filter(|v| SUPPORTED.contains(v)).unwrap_or(LATEST);
            reply(id, json!({
                "protocolVersion": v,
                "capabilities": {"tools": {}, "experimental": {"claude/channel": {}}},
                "serverInfo": {"name": "arcus-cli", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => reply(id, json!({})),
        "tools/list" => {
            let list: Vec<Value> = tools.iter().map(|t| {
                let s = t.spec();
                json!({"name": s.name, "description": s.description, "inputSchema": s.input_schema})
            }).collect();
            reply(id, json!({"tools": list}))
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let empty = json!({});
            let args = params.get("arguments").filter(|a| a.is_object()).unwrap_or(&empty);
            let res = call_tool(tools, ctx, name, args);
            let mut out = json!({"content": [{"type": "text", "text": res.text}], "isError": res.is_error});
            if let Some(s) = res.structured { out["structuredContent"] = s; }
            reply(id, out)
        }
        _ => error(id, -32601, &format!("method not found: {method}")),
    })
}

/// Serves requests from `input`, writing responses through `out`. `on_initialized` runs when the client sends
/// `notifications/initialized` (notifications may be pushed only after that).
pub fn serve(input: impl BufRead, out: &Out, tools: Vec<Box<dyn Tool>>, ctx: Ctx, on_initialized: &mut dyn FnMut()) -> io::Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() { continue; }
        let resp = match serde_json::from_str::<Value>(&line) {
            Err(e) => Some(error(&Value::Null, -32700, &format!("parse error: {e}"))),
            Ok(msg) if msg.is_object() => {
                if msg.get("id").is_none() && msg.get("method").and_then(Value::as_str) == Some("notifications/initialized") {
                    on_initialized();
                }
                handle(&msg, &tools, &ctx)
            }
            Ok(_) => Some(error(&Value::Null, -32600, "invalid request")),
        };
        if let Some(r) = resp { out.send(&r)?; }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::home::InstanceName;
    use serde_json::{json, Value};
    use std::io::Cursor;

    struct Echo;
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "echo", description: "Echo text", input_schema: json!({"type":"object"}) }
        }
        fn call(&self, _ctx: &Ctx, args: &Value) -> ToolResult {
            match arg_str(args, "text") { Ok(t) => ToolResult::ok(t, None), Err(e) => e }
        }
    }

    struct Boom;
    impl Tool for Boom {
        fn spec(&self) -> ToolSpec { ToolSpec { name: "boom", description: "Panics", input_schema: json!({"type":"object"}) } }
        fn call(&self, _ctx: &Ctx, _args: &Value) -> ToolResult { panic!("kaboom") }
    }

    /// A writer whose bytes the test can read back.
    #[derive(Clone, Default)]
    pub(crate) struct SharedBuf(pub std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl io::Write for SharedBuf {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> { self.0.lock().unwrap().extend_from_slice(b); Ok(b.len()) }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    impl SharedBuf {
        pub(crate) fn text(&self) -> String { String::from_utf8(self.0.lock().unwrap().clone()).unwrap() }
    }

    fn raw_counting(lines: &[&str], inits: &mut usize) -> String {
        let dir = std::env::temp_dir().join(format!("arcus-cli-mcp-test-{}", std::process::id()));
        let ctx = Ctx::new(crate::server::home::Home::new(Some(dir)).unwrap());
        let buf = SharedBuf::default();
        let input = lines.join("\n") + "\n";
        serve(Cursor::new(input), &Out::new(buf.clone()), vec![Box::new(Echo), Box::new(Boom)], ctx, &mut || *inits += 1).unwrap();
        buf.text()
    }
    fn raw(lines: &[&str]) -> String { raw_counting(lines, &mut 0) }
    fn run(lines: &[&str]) -> Vec<Value> {
        raw(lines).lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    #[test] fn initialize_and_list() {
        let out = run(&[r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
                        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(out[0]["result"]["serverInfo"]["name"], "arcus-cli");
        assert_eq!(out[1]["result"]["tools"][0]["name"], "echo");
        assert_eq!(out[1]["result"]["tools"][0]["inputSchema"]["type"], "object");
    }
    #[test] fn initialize_declares_claude_channel_and_instructions() {
        let mut inits = 0;
        let out: Vec<Value> = raw_counting(&[r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28"}}"#,
                        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#], &mut inits)
            .lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let r = &out[0]["result"];
        assert_eq!(r["capabilities"]["experimental"]["claude/channel"], json!({}));
        assert_eq!(r["capabilities"]["tools"], json!({}));
        assert_ne!(r["protocolVersion"], "2026-07-28", "channels are not registered on that revision");
        let i = r["instructions"].as_str().unwrap();
        assert!(i.contains("<channel source=\"arcus\"") && i.contains("Never restart servers on your own"), "{i}");
        assert_eq!(inits, 1, "notifications/initialized reported once");
    }
    #[test] fn writer_never_interleaves_lines() {
        let buf = SharedBuf::default();
        let out = Out::new(buf.clone());
        let threads: Vec<_> = (0..8).map(|t| {
            let o = out.clone();
            std::thread::spawn(move || for i in 0..200 { o.send(&json!({"t": t, "i": i, "pad": "x".repeat(500)})).unwrap(); })
        }).collect();
        for t in threads { t.join().unwrap(); }
        let text = buf.text();
        assert_eq!(text.lines().count(), 1600);
        for l in text.lines() { assert_eq!(serde_json::from_str::<Value>(l).unwrap()["pad"].as_str().unwrap().len(), 500); }
    }
    #[test] fn initialize_unknown_version_falls_back() {
        let out = run(&[r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
                        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#]);
        assert_eq!(out[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(out[1]["result"], json!({}));
    }
    #[test] fn call_and_errors() {
        let out = run(&[r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"text":"hi"}}}"#,
                        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
                        r#"{"jsonrpc":"2.0","id":5,"method":"bogus"}"#, "not json"]);
        assert_eq!(out[0]["result"]["content"][0]["text"], "hi");
        assert_eq!(out[0]["result"]["isError"], false);
        assert_eq!(out[1]["result"]["isError"], true);
        assert_eq!(out[2]["error"]["code"], -32601);
        assert_eq!(out[3]["error"]["code"], -32700);
        assert_eq!(out[3]["id"], Value::Null);
    }
    #[test] fn panicking_tool_returns_error_and_server_continues() {
        let out = run(&[r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"boom","arguments":{}}}"#,
                        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"text":"still"}}}"#]);
        assert_eq!(out[0]["result"]["isError"], true);
        assert!(out[0]["result"]["content"][0]["text"].as_str().unwrap().contains("panicked"));
        assert_eq!(out[1]["result"]["content"][0]["text"], "still");
    }
    #[test] fn every_output_line_is_json() {
        let s = raw(&[r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, "garbage",
                      r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#]);
        assert!(s.ends_with('\n'));
        for l in s.lines() { serde_json::from_str::<Value>(l).unwrap(); }
        assert_eq!(s.lines().count(), 3);
    }
    #[test] fn instance_name_rules() {
        assert!(InstanceName::parse("cache-1_a").is_ok());
        for bad in ["", "../x", "a/b", "a b", ".", &"x".repeat(65)] { assert!(InstanceName::parse(bad).is_err(), "{bad}"); }
    }
    #[test] fn missing_arg_tells_ai_to_ask() {
        assert!(arg_str(&json!({}), "service_code").unwrap_err().text.contains("ask the user"));
    }
    #[test] fn home_layout() {
        let dir = std::env::temp_dir().join(format!("arcus-cli-home-test-{}", std::process::id()));
        let h = crate::server::home::Home::new(Some(dir.clone())).unwrap();
        assert!(dir.is_dir());
        assert_eq!(h.build_prefix("k"), dir.join("builds/k"));
        assert_eq!(h.instance(&InstanceName::parse("a").unwrap()), dir.join("instances/a"));
        assert_eq!(h.jobs(), dir.join("jobs"));
    }

    fn call_out(tool: &str, input: &str) -> (bool, String) {
        let dir = std::env::temp_dir().join(format!("arcus-cli-call-test-{}", std::process::id()));
        let ctx = Ctx::new(crate::server::home::Home::new(Some(dir)).unwrap());
        let mut out = Vec::new();
        let ok = run_call(tool, Cursor::new(input.to_string()), &mut out, vec![Box::new(Echo), Box::new(Boom)], ctx).unwrap();
        (ok, String::from_utf8(out).unwrap())
    }
    #[test] fn tool_result_roundtrip() {
        let r = ToolResult { text: "t".into(), structured: Some(json!({"a":1})), is_error: true };
        assert_eq!(ToolResult::from_json(&r.to_json()).unwrap(), r);
    }
    #[test] fn call_runs_tool_and_prints_one_line() {
        let (ok, out) = call_out("echo", r#"{"text":"hi"}"#);
        assert!(ok);
        assert_eq!(out.lines().count(), 1);
        let v: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["arcus_call"], 1);
        assert_eq!(v["result"]["text"], "hi");
        assert!(!v["tag"].as_str().unwrap().is_empty());
    }
    #[test] fn call_unknown_tool_is_error() {
        let (ok, out) = call_out("nope", "{}");
        assert!(!ok);
        assert_eq!(out.lines().count(), 1);
        let v: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["result"]["is_error"], true);
    }
    #[test] fn call_catches_panic_and_bad_input() {
        let (ok, out) = call_out("boom", "");
        assert!(!ok);
        assert_eq!(out.lines().count(), 1);
        let (ok, out) = call_out("echo", "not json");
        assert!(!ok);
        assert_eq!(out.lines().count(), 1);
    }
}
