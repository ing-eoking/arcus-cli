//! Claude Code channel (research preview): new failure alerts are pushed into the Claude Code session as
//! `notifications/claude/channel` lines on the MCP stdout, when `alerts.toml` has `claude = true`.
//! A background thread of the `--mcp` process polls this computer's alerts and, over ssh, those of every
//! registered machine where arcus_host_check found arcus-cli; a machine that stops answering is reported as
//! unreachable. Per-source cursors in `<home>/alerts/pushed.json` keep a restarted server from pushing the
//! same alerts again. Nothing here restarts anything, and nothing but JSON-RPC lines is written to stdout.
use super::{Ctx, Out};
use crate::remote::forward::{forward_checked, ssh_config_path};
use crate::remote::machines::machines_with_arcus_cli;
use crate::remote::ssh::{SshError, SystemRunner};
use crate::server::alert::{self, Alert, AlertsConfig};
use crate::server::home::Home;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Consecutive unreachable polls before a machine is reported down.
const DOWN_AFTER: u32 = 2;
/// At most this many new alerts per source and poll (the newest); the rest are in arcus_alerts.
const PER_POLL: usize = 20;
/// `machine` meta value for this computer.
const LOCAL: &str = "local";

fn valid_meta_key(k: &str) -> bool { !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') }

/// A channel notification line; meta keys other than `[A-Za-z0-9_]+` are left out (Claude Code drops them).
pub fn notification(content: &str, meta: &[(&str, &str)]) -> Value {
    let meta: Map<String, Value> = meta.iter().filter(|(k, _)| valid_meta_key(k))
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string()))).collect();
    json!({"jsonrpc": "2.0", "method": "notifications/claude/channel", "params": {"content": content, "meta": meta}})
}

fn alert_notification(a: &Alert, machine: &str) -> Value {
    let place = if machine == LOCAL { format!("this computer ({})", a.host) } else { format!("machine `{machine}` ({})", a.host) };
    let cause = if a.cause.is_empty() { "no cause hint; see the log".to_string() } else { a.cause.join("; ") };
    let details = if machine == LOCAL { "arcus_alerts".to_string() } else { format!("arcus_alerts with machine \"{machine}\"") };
    let content = format!("ARCUS {} `{}` on {place} exited ({}) at {}: {cause}\nlog: {}\nalert id: {} (details: {details})",
        a.kind, a.name, a.how(), a.time, a.log_path, a.id);
    notification(&content, &[("severity", "error"), ("kind", &a.kind), ("name", &a.name), ("machine", machine), ("alert_id", &a.id)])
}

fn machine_notification(machine: &str, kind: &str, severity: &str, content: &str) -> Value {
    notification(content, &[("severity", severity), ("kind", kind), ("name", machine), ("machine", machine)])
}

/// Why a machine could not be polled.
#[derive(Debug, Clone, PartialEq)]
pub enum PollError {
    /// No answer (unreachable, timeout, ssh failed).
    Down(String),
    /// ssh works but needs the user (authentication, host key): reported once, never as down.
    Config(String),
    /// Nothing to poll there (e.g. arcus-cli missing or too old): skipped quietly.
    Skip,
}

pub fn poll_error(e: SshError) -> PollError {
    match e {
        SshError::Unreachable(m) => PollError::Down(m),
        SshError::Remote { status: 255, stderr } => PollError::Down(stderr.lines().next().unwrap_or("ssh failed").trim().to_string()),
        SshError::Remote { .. } => PollError::Skip,
        SshError::AuthFailed { hint } => PollError::Config(format!("ssh authentication failed: {hint}")),
        SshError::HostKeyUnknown { .. } | SshError::HostKeyManual { .. } =>
            PollError::Config("its ssh host key is not verified yet (arcus_host_check, with the user's agreement)".into()),
        SshError::HostKeyChanged => PollError::Config("its ssh host key has CHANGED (possible man-in-the-middle); the user must verify the machine".into()),
    }
}

/// Where the watcher gets alerts from (faked in tests).
pub trait Sources {
    fn config(&self) -> Option<AlertsConfig>;
    /// This computer's delivered (not expected) alerts with an id after `after`.
    fn local(&self, after: &str) -> Vec<Alert>;
    /// Machines to poll.
    fn machines(&self) -> Vec<String>;
    fn remote(&self, machine: &str, after: &str) -> Result<Vec<Alert>, PollError>;
    fn post_slack(&self, url: &str, text: &str);
}

#[derive(Serialize, Deserialize, Default, PartialEq, Debug)]
struct Pushed {
    #[serde(default)]
    local: Option<String>,
    #[serde(default)]
    machines: BTreeMap<String, String>,
}

pub struct Watcher<S: Sources> {
    src: S,
    state: PathBuf,
    /// Cursor of a source without one in pushed.json: only alerts after the session start.
    start: String,
    /// Alerts up to here are never pushed: moved forward while claude delivery is off.
    floor: String,
    failures: HashMap<String, u32>,
    down: HashSet<String>,
    config_reported: HashSet<String>,
}

/// Newest-first or unsorted alerts after `cursor`, oldest first.
fn fresh(mut v: Vec<Alert>, cursor: &str) -> Vec<Alert> {
    v.retain(|a| a.id.as_str() > cursor && !a.expected);
    v.sort_by(|a, b| a.id.cmp(&b.id));
    v.dedup_by(|a, b| a.id == b.id);
    let n = v.len().saturating_sub(PER_POLL);
    v.split_off(n)
}

impl<S: Sources> Watcher<S> {
    pub fn new(src: S, state: PathBuf, start_ms: u128) -> Self {
        Watcher { src, state, start: start_ms.to_string(), floor: String::new(),
            failures: HashMap::new(), down: HashSet::new(), config_reported: HashSet::new() }
    }

    fn cursor(&self, stored: Option<&String>) -> String {
        let c = stored.cloned().unwrap_or_else(|| self.start.clone());
        if c < self.floor { self.floor.clone() } else { c }
    }

    fn load(&self) -> Pushed {
        std::fs::read(&self.state).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn save(&self, p: &Pushed) {
        let Ok(b) = serde_json::to_vec_pretty(p) else { return };
        if let Some(d) = self.state.parent() { let _ = std::fs::create_dir_all(d); }
        let tmp = self.state.with_extension(format!("json.tmp.{}", std::process::id()));
        if std::fs::write(&tmp, b).is_err() || std::fs::rename(&tmp, &self.state).is_err() { let _ = std::fs::remove_file(&tmp); }
    }

    fn slack(&self, cfg: &AlertsConfig, text: &str) {
        if let (true, Some(url)) = (cfg.slack, cfg.slack_webhook.as_deref()) { self.src.post_slack(url, text); }
    }

    /// One poll; returns the notifications to push.
    pub fn tick(&mut self, now_ms: u128) -> Vec<Value> {
        let Some(cfg) = self.src.config().filter(|c| c.claude) else {
            self.floor = now_ms.to_string();
            return vec![];
        };
        let before = self.load();
        let mut pushed = self.load();
        let mut out = Vec::new();
        let cur = self.cursor(pushed.local.as_ref());
        let new = fresh(self.src.local(&cur), &cur);
        if let Some(last) = new.last() { pushed.local = Some(last.id.clone()); }
        out.extend(new.iter().map(|a| alert_notification(a, LOCAL)));
        for m in self.src.machines() {
            let cur = self.cursor(pushed.machines.get(&m));
            match self.src.remote(&m, &cur) {
                Ok(list) => {
                    self.failures.remove(&m);
                    self.config_reported.remove(&m);
                    if self.down.remove(&m) {
                        let text = format!("machine `{m}` answers again");
                        out.push(machine_notification(&m, "machine_up", "info", &text));
                        self.slack(&cfg, &format!(":white_check_mark: ARCUS {text}"));
                    }
                    let new = fresh(list, &cur);
                    if let Some(last) = new.last() { pushed.machines.insert(m.clone(), last.id.clone()); }
                    out.extend(new.iter().map(|a| alert_notification(a, &m)));
                }
                Err(PollError::Down(why)) => {
                    let n = self.failures.entry(m.clone()).or_insert(0);
                    *n += 1;
                    if *n >= DOWN_AFTER && self.down.insert(m.clone()) {
                        let text = format!("machine `{m}` unreachable ({DOWN_AFTER} polls failed): {why}");
                        out.push(machine_notification(&m, "machine_down", "error", &text));
                        self.slack(&cfg, &format!(":rotating_light: ARCUS {text}"));
                    }
                }
                Err(PollError::Config(why)) => {
                    self.failures.remove(&m);
                    if self.config_reported.insert(m.clone()) {
                        let text = format!("cannot poll alerts on machine `{m}`: {why}");
                        out.push(machine_notification(&m, "machine_config", "warning", &text));
                    }
                }
                Err(PollError::Skip) => {}
            }
        }
        if pushed != before { self.save(&pushed); }
        out
    }
}

/// The real sources: this computer's alerts dir, and `arcus_alerts` forwarded over ssh (never asking for a password).
pub struct LiveSources { ctx: Ctx, ssh_config: PathBuf }

impl LiveSources {
    pub fn new(home: Home) -> LiveSources { LiveSources { ctx: Ctx::new(home), ssh_config: ssh_config_path() } }
}

impl Sources for LiveSources {
    fn config(&self) -> Option<AlertsConfig> { alert::load_config(&self.ctx.home).ok().flatten() }
    fn local(&self, after: &str) -> Vec<Alert> {
        let mut v = alert::list(&self.ctx.home, None, false, usize::MAX);
        v.retain(|a| a.id.as_str() > after);
        v.truncate(PER_POLL);
        v
    }
    fn machines(&self) -> Vec<String> { machines_with_arcus_cli(&self.ctx.home) }
    fn remote(&self, machine: &str, after: &str) -> Result<Vec<Alert>, PollError> {
        let args = json!({"after_id": after, "limit": PER_POLL});
        match forward_checked(&self.ctx, "arcus_alerts", &args, machine, &SystemRunner, &self.ssh_config, true) {
            Ok(r) if !r.is_error => Ok(r.structured.as_ref().and_then(|s| s.get("alerts")).and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect()).unwrap_or_default()),
            Ok(_) => Err(PollError::Skip),
            Err(e) => Err(poll_error(e)),
        }
    }
    fn post_slack(&self, url: &str, text: &str) {
        if let Err(e) = alert::post_slack(url, text) { eprintln!("WARNING: {e}"); }
    }
}

fn now_ms() -> u128 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0) }

/// Starts the watcher thread; it pushes through `out` every `interval` until a write fails.
pub fn spawn(home: Home, out: Out, interval: Duration) {
    let state = home.alerts_dir().join("pushed.json");
    let spawned = std::thread::Builder::new().name("arcus-alert-watch".into()).spawn(move || {
        let mut w = Watcher::new(LiveSources::new(home), state, now_ms());
        loop {
            let notes = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| w.tick(now_ms()))).unwrap_or_default();
            for n in notes {
                if out.send(&n).is_err() { return; }
            }
            std::thread::sleep(interval);
        }
    });
    if let Err(e) = spawned { eprintln!("WARNING: cannot start the alert watcher: {e}"); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn alert(id: &str) -> Alert {
        Alert { id: id.into(), time: "2026-10-21T00:00:00Z".into(), host: "h1".into(), kind: "server".into(), name: "c1".into(),
            pid: Some(1), code: None, signal: Some(11), note: None, expected: false, cause: vec!["crashed (signal 11)".into()],
            log_tail: vec![], log_path: "/l/arcus.log".into(), last_exit_path: "/l/last_exit.json".into(),
            slack_sent: None, slack_error: None, acknowledged: false, acknowledged_at: None }
    }

    #[derive(Default)]
    struct Fake {
        cfg: RefCell<Option<AlertsConfig>>,
        local: RefCell<Vec<Alert>>,
        remote: RefCell<BTreeMap<String, Result<Vec<Alert>, PollError>>>,
        asked: RefCell<Vec<(String, String)>>,
        slack: RefCell<Vec<String>>,
    }
    impl Sources for &Fake {
        fn config(&self) -> Option<AlertsConfig> { self.cfg.borrow().clone() }
        fn local(&self, after: &str) -> Vec<Alert> { self.asked.borrow_mut().push((LOCAL.into(), after.into())); self.local.borrow().clone() }
        fn machines(&self) -> Vec<String> { self.remote.borrow().keys().cloned().collect() }
        fn remote(&self, m: &str, after: &str) -> Result<Vec<Alert>, PollError> {
            self.asked.borrow_mut().push((m.into(), after.into()));
            self.remote.borrow()[m].clone()
        }
        fn post_slack(&self, _url: &str, text: &str) { self.slack.borrow_mut().push(text.into()); }
    }

    fn state(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("arcus-chan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("alerts").join("pushed.json")
    }
    fn on(slack: bool) -> Option<AlertsConfig> {
        Some(AlertsConfig { slack_webhook: Some("https://hooks.slack.com/services/X".into()), slack, claude: true })
    }
    fn ids(v: &[Value]) -> Vec<String> { v.iter().map(|n| n["params"]["meta"]["alert_id"].as_str().unwrap_or("-").to_string()).collect() }

    #[test]
    fn notification_line_format_and_meta_keys() {
        let n = notification("hello", &[("severity", "error"), ("alert_id", "1-a"), ("bad-key", "x"), ("", "y"), ("k.v", "z")]);
        let line = n.to_string();
        assert!(!line.contains('\n'));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v, json!({"jsonrpc": "2.0", "method": "notifications/claude/channel",
            "params": {"content": "hello", "meta": {"severity": "error", "alert_id": "1-a"}}}));
        assert!(v.get("id").is_none());
        let a = alert_notification(&alert("1700000000000-server-c1"), "dev-1");
        let meta = &a["params"]["meta"];
        assert_eq!((meta["kind"].as_str(), meta["name"].as_str(), meta["machine"].as_str(), meta["severity"].as_str()),
            (Some("server"), Some("c1"), Some("dev-1"), Some("error")));
        let c = a["params"]["content"].as_str().unwrap();
        assert!(c.contains("`c1` on machine `dev-1` (h1) exited (signal 11)") && c.contains("/l/arcus.log") && c.contains("machine \"dev-1\""), "{c}");
    }

    #[test]
    fn pushes_new_alerts_once_and_respects_cursor() {
        let f = Fake::default();
        *f.cfg.borrow_mut() = on(false);
        *f.local.borrow_mut() = vec![alert("1500-server-old"), alert("2500-server-b"), alert("2100-server-a")];
        let mut exp = alert("2200-server-x");
        exp.expected = true;
        f.local.borrow_mut().push(exp);
        let st = state("cursor");
        let mut w = Watcher::new(&f, st.clone(), 2000);
        assert_eq!(ids(&w.tick(2001)), ["2100-server-a", "2500-server-b"], "only after session start, oldest first, not expected");
        assert_eq!(f.asked.borrow()[0], (LOCAL.to_string(), "2000".to_string()));
        assert!(w.tick(2002).is_empty(), "pushed once");
        assert_eq!(f.asked.borrow().last().unwrap().1, "2500-server-b");
        f.local.borrow_mut().push(alert("2600-server-c"));
        assert_eq!(ids(&w.tick(2003)), ["2600-server-c"]);
        // a restarted server keeps the cursor
        let mut w2 = Watcher::new(&f, st.clone(), 9000);
        assert!(w2.tick(9001).is_empty());
        assert_eq!(f.asked.borrow().last().unwrap().1, "2600-server-c", "the stored cursor wins over the session start");
        let _ = std::fs::remove_dir_all(st.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn remote_alerts_use_per_machine_cursors() {
        let f = Fake::default();
        *f.cfg.borrow_mut() = on(false);
        f.remote.borrow_mut().insert("dev-1".into(), Ok(vec![alert("3000-server-r")]));
        let st = state("remote");
        let mut w = Watcher::new(&f, st.clone(), 2000);
        let n = w.tick(2001);
        assert_eq!(ids(&n), ["3000-server-r"]);
        assert_eq!(n[0]["params"]["meta"]["machine"], "dev-1");
        assert!(w.tick(2002).is_empty());
        assert_eq!(f.asked.borrow().last().unwrap(), &("dev-1".to_string(), "3000-server-r".to_string()));
        let saved: Pushed = serde_json::from_slice(&std::fs::read(&st).unwrap()).unwrap();
        assert_eq!(saved.machines["dev-1"], "3000-server-r");
        assert_eq!(saved.local, None);
        let _ = std::fs::remove_dir_all(st.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn unreachable_after_two_failures_then_recovery() {
        let f = Fake::default();
        *f.cfg.borrow_mut() = on(true);
        let down = || Err(PollError::Down("ssh: connect to host h port 22: Connection timed out".into()));
        f.remote.borrow_mut().insert("dev-1".into(), down());
        let st = state("down");
        let mut w = Watcher::new(&f, st.clone(), 2000);
        assert!(w.tick(1).is_empty(), "one failure is not down yet");
        let n = w.tick(2);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0]["params"]["meta"]["kind"], "machine_down");
        assert!(n[0]["params"]["content"].as_str().unwrap().contains("machine `dev-1` unreachable"));
        assert_eq!(f.slack.borrow().len(), 1);
        assert!(w.tick(3).is_empty(), "reported once while down");
        f.remote.borrow_mut().insert("dev-1".into(), Ok(vec![]));
        let n = w.tick(4);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0]["params"]["meta"]["kind"], "machine_up");
        assert_eq!(f.slack.borrow().len(), 2);
        assert!(w.tick(5).is_empty());
        // a single failure after recovery does not alert; failures must be consecutive
        f.remote.borrow_mut().insert("dev-1".into(), down());
        assert!(w.tick(6).is_empty());
        f.remote.borrow_mut().insert("dev-1".into(), Ok(vec![]));
        assert!(w.tick(7).is_empty());
        f.remote.borrow_mut().insert("dev-1".into(), down());
        assert!(w.tick(8).is_empty());
        let _ = std::fs::remove_dir_all(st.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn config_problem_is_reported_once_and_never_as_down() {
        let f = Fake::default();
        *f.cfg.borrow_mut() = on(true);
        f.remote.borrow_mut().insert("dev-1".into(), Err(PollError::Config("ssh authentication failed".into())));
        f.remote.borrow_mut().insert("dev-2".into(), Err(PollError::Skip));
        let mut w = Watcher::new(&f, state("cfg"), 2000);
        let n = w.tick(1);
        assert_eq!(n.len(), 1);
        assert_eq!((n[0]["params"]["meta"]["kind"].as_str(), n[0]["params"]["meta"]["severity"].as_str()), (Some("machine_config"), Some("warning")));
        for t in 2..5 { assert!(w.tick(t).is_empty()); }
        assert!(f.slack.borrow().is_empty());
    }

    #[test]
    fn claude_off_pushes_nothing_and_skips_the_backlog() {
        let f = Fake::default();
        *f.cfg.borrow_mut() = Some(AlertsConfig { slack_webhook: None, slack: false, claude: false });
        *f.local.borrow_mut() = vec![alert("3000-server-a")];
        f.remote.borrow_mut().insert("dev-1".into(), Err(PollError::Down("x".into())));
        let st = state("off");
        let mut w = Watcher::new(&f, st.clone(), 2000);
        for t in 0..3 { assert!(w.tick(3500 + t).is_empty()); }
        assert!(f.asked.borrow().is_empty(), "nothing polled while off");
        *f.cfg.borrow_mut() = None;
        assert!(w.tick(3600).is_empty(), "no alerts.toml: off");
        *f.cfg.borrow_mut() = on(false);
        f.remote.borrow_mut().insert("dev-1".into(), Ok(vec![]));
        f.local.borrow_mut().push(alert("3700-server-b"));
        assert_eq!(ids(&w.tick(3800)), ["3700-server-b"], "alerts from while it was off are not replayed");
        assert_eq!(serde_json::from_slice::<Pushed>(&std::fs::read(&st).unwrap()).unwrap().local.as_deref(), Some("3700-server-b"));
        let _ = std::fs::remove_dir_all(st.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn poll_error_classification() {
        assert!(matches!(poll_error(SshError::Unreachable("timed out".into())), PollError::Down(_)));
        assert!(matches!(poll_error(SshError::Remote { status: 255, stderr: "Connection closed".into() }), PollError::Down(_)));
        assert!(matches!(poll_error(SshError::AuthFailed { hint: "h".into() }), PollError::Config(_)));
        assert!(matches!(poll_error(SshError::HostKeyChanged), PollError::Config(_)));
        assert!(matches!(poll_error(SshError::HostKeyUnknown { fingerprint: "f".into() }), PollError::Config(_)));
        assert_eq!(poll_error(SshError::Remote { status: 1, stderr: String::new() }), PollError::Skip);
    }
}
