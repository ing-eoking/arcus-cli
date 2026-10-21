//! Failure alerts: when a supervised cache server or ZooKeeper node exits, the process that records the exit
//! (the `--supervise`/`--supervise-zk` supervisor, or the agent's reaper / orphan watcher) writes
//! `<home>/alerts/<unix_ms>-<kind>-<name>.json` with rule-based cause hints and the log tail, then posts it to
//! Slack when `<home>/alerts.toml` enables that. Exits that follow an arcus_stop / arcus_zk_stop request
//! (a `stop_requested` marker in the instance/node directory) are recorded as `expected` and not delivered.
//! Nothing here restarts anything. The Slack webhook URL never appears in an alert file, log line or error text.
use super::home::Home;
use super::supervise::{now_rfc3339, ExitRecord};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TAIL_LINES: usize = 30;
/// Lines of each log searched for cause patterns.
const MATCH_LINES: usize = 200;
const SLACK_LOG_LINES: usize = 5;
const SLACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const SLACK_TIMEOUT: Duration = Duration::from_secs(5);
const KERNEL_LOG_TIMEOUT: Duration = Duration::from_secs(3);
/// Written by stop before signalling; consumed when the exit is recorded.
pub const STOP_MARKER: &str = "stop_requested";

const SIGABRT: i32 = 6;
const SIGKILL: i32 = 9;
const SIGSEGV: i32 = 11;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Alert {
    pub id: String,
    pub time: String,
    pub host: String,
    pub kind: String,
    pub name: String,
    pub pid: Option<u32>,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub note: Option<String>,
    pub expected: bool,
    pub cause: Vec<String>,
    pub log_tail: Vec<String>,
    pub log_path: String,
    pub last_exit_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack_sent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack_error: Option<String>,
    #[serde(default)]
    pub acknowledged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged_at: Option<String>,
}

impl Alert {
    /// `exit code N`, `signal N`, or the record's note.
    pub fn how(&self) -> String {
        match (self.code, self.signal) {
            (Some(c), _) => format!("exit code {c}"),
            (_, Some(s)) => format!("signal {s}"),
            _ => self.note.clone().unwrap_or_else(|| "exit status unknown".into()),
        }
    }
}

// ---------------------------------------------------------------- cause hints (pure)

/// Log patterns (matched case-insensitively) and the hint each one gives.
const LOG_RULES: &[(&[&str], &str)] = &[
    (&["ZOO_SESSION_EXPIRED", "session expired"], "ZooKeeper session expired"),
    (&["Heartbeat failure"], "heartbeat failure (hb timeout)"),
    (&["Failed to initialize zk client", "cannot to be ZOO_CONNECTED_STATE"], "cannot reach ZooKeeper"),
    (&["Address already in use"], "port in use"),
    (&["out of memory", "Cannot allocate"], "memory allocation failure"),
    (&["Error parsing config file"], "bad arcus.conf"),
];

/// True if `text` contains `pid` as a whole number (not as part of a longer one).
fn mentions_pid(text: &str, pid: u32) -> bool {
    let p = pid.to_string();
    text.match_indices(&p).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + p.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

/// Kernel log evidence that `pid` (or a memcached) was OOM-killed.
fn kernel_oom(kernel: &str, pid: Option<u32>) -> bool {
    kernel.lines().any(|l| {
        let low = l.to_ascii_lowercase();
        (low.contains("out of memory") || low.contains("oom-kill"))
            && (l.contains("memcached") || pid.is_some_and(|p| mentions_pid(l, p)))
    })
}

/// Rule-based cause hints from the exit status, the log text and (for SIGKILL) the kernel log.
pub fn causes(_code: Option<i32>, signal: Option<i32>, log: &str, kernel: Option<&str>, pid: Option<u32>) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    match signal {
        Some(SIGKILL) if kernel.is_some_and(|k| kernel_oom(k, pid)) => v.push("killed by the OOM killer".into()),
        Some(SIGKILL) => v.push("killed by SIGKILL (manual kill or OOM)".into()),
        Some(s @ (SIGSEGV | SIGABRT)) => v.push(format!("crashed (signal {s}); a core dump may exist")),
        _ => {}
    }
    let low = log.to_ascii_lowercase();
    for (pats, hint) in LOG_RULES {
        if pats.iter().any(|p| low.contains(&p.to_ascii_lowercase())) && !v.iter().any(|h| h == hint) {
            v.push((*hint).to_string());
        }
    }
    v
}

// ---------------------------------------------------------------- recording

fn unix_ms() -> u128 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0) }

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes; gethostname NUL-terminates on success.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if r != 0 { return "unknown".into(); }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// `(kind, name, home)` of a supervised directory: `<home>/instances/<name>` or `<home>/zk/node<id>`.
fn identify(dir: &Path) -> Option<(&'static str, String, Home)> {
    let name = dir.file_name()?.to_string_lossy().into_owned();
    let parent = dir.parent()?;
    let kind = match parent.file_name()?.to_str()? {
        "instances" => "server",
        "zk" => "zk_node",
        _ => return None,
    };
    Some((kind, name, Home { root: parent.parent()?.to_path_buf() }))
}

fn newest_file(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max().map(|(_, p)| p)
}

fn tail_lines(path: &Path, n: usize) -> Vec<String> {
    super::jobs::tail(path, n).unwrap_or_default().lines().map(str::to_string).collect()
}

/// The log shown in the alert, and every log searched for causes.
fn logs_of(kind: &str, dir: &Path) -> (PathBuf, Vec<PathBuf>) {
    if kind == "zk_node" {
        let p = dir.join("zookeeper.log");
        return (p.clone(), vec![p]);
    }
    let run = dir.join("run.log");
    match newest_file(&dir.join("ARCUSlog")) {
        Some(a) => (a.clone(), vec![a, run]),
        None => (run.clone(), vec![run]),
    }
}

/// Output of `prog args` within `KERNEL_LOG_TIMEOUT`; any failure (missing, denied, slow) is `None`.
fn quiet_output(prog: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(prog).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let mut s = Vec::new(); let _ = out.read_to_end(&mut s); let _ = tx.send(s); });
    let got = rx.recv_timeout(KERNEL_LOG_TIMEOUT).ok();
    if got.is_none() { let _ = child.kill(); }
    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
    got.filter(|_| ok).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Recent kernel log (Linux only); `None` when it cannot be read (e.g. dmesg denied).
fn kernel_log() -> Option<String> {
    if !cfg!(target_os = "linux") { return None; }
    let parts: Vec<String> = [quiet_output("dmesg", &[]), quiet_output("journalctl", &["-k", "--since", "-5min", "--no-pager", "-q"])]
        .into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(d) = path.parent() { std::fs::create_dir_all(d)?; }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| { let _ = std::fs::remove_file(&tmp); })
}

pub fn write_alert(path: &Path, a: &Alert) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(a).map_err(io::Error::other)?)
}

pub fn read_alert(path: &Path) -> Option<Alert> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Builds the alert for the exit `rec` of the process `pid` supervised in `dir`; `kernel` is consulted for SIGKILL.
fn build(dir: &Path, pid: Option<u32>, rec: &ExitRecord, kernel: &dyn Fn() -> Option<String>) -> Option<(Home, Alert)> {
    let (kind, name, home) = identify(dir)?;
    let expected = std::fs::remove_file(dir.join(STOP_MARKER)).is_ok();
    let (log_path, searched) = logs_of(kind, dir);
    let text: String = searched.iter().map(|p| tail_lines(p, MATCH_LINES).join("\n")).collect::<Vec<_>>().join("\n");
    let k = if rec.signal == Some(SIGKILL) { kernel() } else { None };
    let id = format!("{}-{kind}-{name}", unix_ms());
    let alert = Alert {
        id, time: now_rfc3339(), host: hostname(), kind: kind.into(), name, pid,
        code: rec.code, signal: rec.signal, note: rec.note.clone(), expected,
        cause: causes(rec.code, rec.signal, &text, k.as_deref(), pid),
        log_tail: tail_lines(&log_path, TAIL_LINES),
        log_path: log_path.display().to_string(),
        last_exit_path: dir.join("last_exit.json").display().to_string(),
        slack_sent: None, slack_error: None, acknowledged: false, acknowledged_at: None,
    };
    Some((home, alert))
}

/// Writes the alert for an exit just recorded in `<dir>/last_exit.json`. Returns the alert file when it should
/// be delivered (not an expected stop); call [`deliver`] with it after the rest of the exit bookkeeping.
pub fn record(dir: &Path, pid: Option<u32>, rec: &ExitRecord) -> Option<PathBuf> {
    record_with(dir, pid, rec, &kernel_log)
}

fn record_with(dir: &Path, pid: Option<u32>, rec: &ExitRecord, kernel: &dyn Fn() -> Option<String>) -> Option<PathBuf> {
    let (home, alert) = build(dir, pid, rec, kernel)?;
    let path = home.alerts_dir().join(format!("{}.json", alert.id));
    if let Err(e) = write_alert(&path, &alert) {
        eprintln!("WARNING: cannot write alert {}: {e}", path.display());
        return None;
    }
    (!alert.expected).then_some(path)
}

// ---------------------------------------------------------------- configuration

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct AlertsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack_webhook: Option<String>,
    #[serde(default)]
    pub slack: bool,
    #[serde(default)]
    pub claude: bool,
}

/// `Ok(None)` when the file does not exist.
pub fn load_config(home: &Home) -> io::Result<Option<AlertsConfig>> {
    match std::fs::read_to_string(home.alerts_file()) {
        Ok(t) => toml::from_str(&t).map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {}", home.alerts_file().display(), e.message()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Writes `alerts.toml` with mode 600.
pub fn save_config(home: &Home, c: &AlertsConfig) -> io::Result<()> {
    super::secret::write_secret(&home.alerts_file(), &toml::to_string(c).map_err(io::Error::other)?)
}

fn valid_webhook(url: &str) -> bool { url.starts_with("https://") && !url.chars().any(char::is_whitespace) }

/// `arcus-cli --alerts-setup`: asks for the webhook URL (hidden input) and the delivery channels, and writes alerts.toml.
pub fn setup_interactive(home: &Home, is_tty: bool) -> io::Result<()> {
    if !is_tty {
        return Err(io::Error::other("--alerts-setup asks for the Slack webhook URL with hidden input; run it in a terminal"));
    }
    let old = load_config(home)?.unwrap_or_default();
    let have = old.slack_webhook.is_some();
    let prompt = if have { "Slack incoming webhook URL (hidden; empty keeps the current one): " } else { "Slack incoming webhook URL (hidden; empty for none): " };
    let url = rpassword::prompt_password(prompt)?.trim().to_string();
    let webhook = if url.is_empty() { old.slack_webhook.clone() } else {
        if !valid_webhook(&url) { return Err(io::Error::new(io::ErrorKind::InvalidInput, "the webhook URL must start with https:// (e.g. https://hooks.slack.com/services/...)")); }
        Some(url)
    };
    let mut stdin = io::stdin().lock();
    let slack = webhook.is_some() && ask_yes_no(&mut stdin, "Post failure alerts to Slack?", true)?;
    let claude = ask_yes_no(&mut stdin, "Show failure alerts to Claude (MCP)?", old.claude || !have)?;
    let c = AlertsConfig { slack_webhook: webhook, slack, claude };
    save_config(home, &c)?;
    eprintln!("Saved {} (mode 600): webhook {}, slack {}, claude {}.", home.alerts_file().display(),
        if c.slack_webhook.is_some() { "set" } else { "not set" }, on_off(c.slack), on_off(c.claude));
    eprintln!("Copy it to other machines with the arcus_alerts_config tool (machines: [...]).");
    Ok(())
}

pub fn on_off(b: bool) -> &'static str { if b { "on" } else { "off" } }

fn ask_yes_no(input: &mut impl BufRead, question: &str, default: bool) -> io::Result<bool> {
    loop {
        eprint!("{question} [{}] ", if default { "Y/n" } else { "y/N" });
        io::stderr().flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 { return Ok(default); }
        match line.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => eprintln!("Please answer y or n."),
        }
    }
}

// ---------------------------------------------------------------- Slack

pub fn slack_text(a: &Alert) -> String {
    let cause = a.cause.first().map(String::as_str).unwrap_or("no cause hint; see the log");
    let tail = &a.log_tail[a.log_tail.len().saturating_sub(SLACK_LOG_LINES)..];
    format!(":rotating_light: ARCUS {} {} on {} exited ({}) — {}\nlog: {}\n```\n{}\n```",
        a.kind, a.name, a.host, a.how(), cause, a.log_path, tail.join("\n"))
}

/// Posts `{"text": text}`; errors never contain the URL.
pub fn post_slack(url: &str, text: &str) -> Result<(), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(SLACK_CONNECT_TIMEOUT))
        .timeout_global(Some(SLACK_TIMEOUT))
        .build().into();
    let body = serde_json::json!({"text": text}).to_string();
    let resp = agent.post(url).content_type("application/json").send(body.as_str())
        .map_err(|e| format!("Slack post failed: {}", super::fetch::transport_reason(&e)))?;
    let code = resp.status().as_u16();
    if (200..300).contains(&code) { Ok(()) } else { Err(format!("Slack post failed: HTTP {code}")) }
}

/// Posts the alert at `path` to Slack if alerts.toml enables it, and records the outcome in the alert file.
pub fn deliver(path: &Path) {
    let Some(mut a) = read_alert(path) else { return };
    let Some(home) = path.parent().and_then(Path::parent).map(|r| Home { root: r.to_path_buf() }) else { return };
    let outcome = match load_config(&home) {
        Ok(Some(AlertsConfig { slack_webhook: Some(url), slack: true, .. })) => post_slack(&url, &slack_text(&a)),
        Ok(Some(c)) if c.slack && c.slack_webhook.is_none() => Err("Slack is enabled but no webhook is set (run arcus-cli --alerts-setup)".into()),
        Ok(_) => Err("Slack delivery is off (run arcus-cli --alerts-setup)".into()),
        Err(_) => Err("cannot read alerts.toml".into()),
    };
    a.slack_sent = Some(outcome.is_ok());
    a.slack_error = outcome.err();
    // Keep an acknowledgement made meanwhile.
    if let Some(cur) = read_alert(path) { a.acknowledged = cur.acknowledged; a.acknowledged_at = cur.acknowledged_at; }
    let _ = write_alert(path, &a);
}

// ---------------------------------------------------------------- listing

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Alerts newest first.
pub fn list(home: &Home, since: Option<&str>, include_expected: bool, limit: usize) -> Vec<Alert> {
    let mut v: Vec<Alert> = std::fs::read_dir(home.alerts_dir()).map(|rd| rd.filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| read_alert(&e.path())).collect()).unwrap_or_default();
    v.retain(|a| (include_expected || !a.expected) && since.is_none_or(|s| a.time.as_str() >= s));
    v.sort_by(|a, b| b.id.cmp(&a.id));
    v.truncate(limit);
    v
}

pub fn ack(home: &Home, id: &str) -> io::Result<Alert> {
    if !valid_id(id) { return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid alert id `{id}`"))); }
    let path = home.alerts_dir().join(format!("{id}.json"));
    let mut a = read_alert(&path).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("alert `{id}` not found")))?;
    if !a.acknowledged { a.acknowledged = true; a.acknowledged_at = Some(now_rfc3339()); write_alert(&path, &a)?; }
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    fn tmp_home(tag: &str) -> Home {
        let root = std::env::temp_dir().join(format!("arcus-alert-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Home::new(Some(root)).unwrap()
    }

    #[test]
    fn cause_table() {
        let none: Option<&str> = None;
        type Case<'a> = (Option<i32>, Option<i32>, &'a str, Option<&'a str>, Option<u32>, &'a [&'a str]);
        let cases: &[Case] = &[
            (Some(0), None, "", none, Some(1), &[]),
            (None, Some(9), "", none, Some(42), &["killed by SIGKILL (manual kill or OOM)"]),
            (None, Some(9), "", Some("Out of memory: Killed process 42 (memcached)"), Some(42), &["killed by the OOM killer"]),
            (None, Some(9), "", Some("Memory cgroup out of memory: Killed process 4242 (java)"), Some(42), &["killed by SIGKILL (manual kill or OOM)"]),
            (None, Some(9), "", Some("oom-kill:constraint=CONSTRAINT_NONE,task=memcached,pid=7"), Some(42), &["killed by the OOM killer"]),
            (None, Some(9), "", Some("oom-kill:task=java,pid=42,uid=1"), Some(42), &["killed by the OOM killer"]),
            (None, Some(11), "", none, None, &["crashed (signal 11); a core dump may exist"]),
            (None, Some(6), "", none, None, &["crashed (signal 6); a core dump may exist"]),
            (None, Some(15), "", none, None, &[]),
            (Some(1), None, "zk: ZOO_SESSION_EXPIRED state", none, None, &["ZooKeeper session expired"]),
            (Some(1), None, "Session expired for /arcus", none, None, &["ZooKeeper session expired"]),
            (Some(1), None, "Heartbeat failure. hb_timeout=2000", none, None, &["heartbeat failure (hb timeout)"]),
            (Some(1), None, "Failed to initialize zk client", none, None, &["cannot reach ZooKeeper"]),
            (Some(1), None, "zk cannot to be ZOO_CONNECTED_STATE", none, None, &["cannot reach ZooKeeper"]),
            (Some(71), None, "failed to listen on TCP port 11211: Address already in use", none, None, &["port in use"]),
            (Some(1), None, "Out of memory allocating", none, None, &["memory allocation failure"]),
            (Some(1), None, "mmap: Cannot allocate memory", none, None, &["memory allocation failure"]),
            (Some(1), None, "Error parsing config file arcus.conf", none, None, &["bad arcus.conf"]),
            (None, Some(6), "Heartbeat failure\nAddress already in use", none, None,
                &["crashed (signal 6); a core dump may exist", "heartbeat failure (hb timeout)", "port in use"]),
            (Some(1), None, "out of memory\nCannot allocate", none, None, &["memory allocation failure"]),
        ];
        for (code, sig, log, kernel, pid, want) in cases {
            assert_eq!(causes(*code, *sig, log, *kernel, *pid), want.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                "code {code:?} signal {sig:?} log {log:?} kernel {kernel:?}");
        }
    }

    fn instance_dir(home: &Home, name: &str) -> PathBuf {
        let d = home.root.join("instances").join(name);
        std::fs::create_dir_all(d.join("ARCUSlog")).unwrap();
        d
    }

    fn rec(code: Option<i32>, signal: Option<i32>) -> ExitRecord { ExitRecord { time: "t".into(), code, signal, note: None } }

    #[test]
    fn alert_for_exit_code_server() {
        let home = tmp_home("code");
        let d = instance_dir(&home, "c1");
        let lines: String = (0..40).map(|i| format!("line {i}\n")).collect();
        std::fs::write(d.join("ARCUSlog").join("arcus.log"), format!("{lines}Heartbeat failure\n")).unwrap();
        let p = record_with(&d, Some(7), &rec(Some(1), None), &|| panic!("no kernel log for an exit code")).unwrap();
        assert!(p.starts_with(home.alerts_dir()));
        let a = read_alert(&p).unwrap();
        assert_eq!(p.file_stem().unwrap().to_str().unwrap(), a.id);
        assert!(a.id.ends_with("-server-c1"), "{}", a.id);
        assert_eq!((a.kind.as_str(), a.name.as_str(), a.pid, a.code, a.signal, a.expected), ("server", "c1", Some(7), Some(1), None, false));
        assert_eq!(a.cause, vec!["heartbeat failure (hb timeout)"]);
        assert_eq!(a.log_tail.len(), TAIL_LINES);
        assert_eq!(a.log_tail.last().unwrap(), "Heartbeat failure");
        assert!(a.log_path.ends_with("ARCUSlog/arcus.log"));
        assert!(a.last_exit_path.ends_with("instances/c1/last_exit.json"));
        assert!(a.time.ends_with('Z') && !a.host.is_empty());
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn alert_for_signal_zk_node_uses_kernel_log() {
        let home = tmp_home("sig");
        let d = home.zk_dir().join("node2");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("zookeeper.log"), "starting\n").unwrap();
        let p = record_with(&d, Some(42), &rec(None, Some(9)), &|| Some("Out of memory: Killed process 42 (java)".into())).unwrap();
        let a = read_alert(&p).unwrap();
        assert_eq!((a.kind.as_str(), a.name.as_str(), a.signal), ("zk_node", "node2", Some(9)));
        assert_eq!(a.cause, vec!["killed by the OOM killer"]);
        assert!(a.log_path.ends_with("node2/zookeeper.log"));
        assert_eq!(a.log_tail, vec!["starting"]);
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn expected_stop_is_recorded_not_delivered() {
        let home = tmp_home("exp");
        let d = instance_dir(&home, "e1");
        std::fs::write(d.join(STOP_MARKER), "").unwrap();
        assert_eq!(record_with(&d, Some(1), &rec(Some(0), None), &|| None), None);
        assert!(!d.join(STOP_MARKER).exists(), "marker consumed");
        let all = list(&home, None, true, 20);
        assert_eq!(all.len(), 1);
        assert!(all[0].expected && all[0].slack_sent.is_none());
        assert!(list(&home, None, false, 20).is_empty());
        // the next exit is not expected any more
        assert!(record_with(&d, Some(1), &rec(Some(1), None), &|| None).is_some());
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn unknown_dir_is_ignored() {
        let home = tmp_home("unk");
        let d = home.root.join("elsewhere").join("x");
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(record_with(&d, None, &rec(Some(1), None), &|| None), None);
        let _ = std::fs::remove_dir_all(&home.root);
    }

    /// Answers one HTTP request with `status`; returns the URL and a receiver for the raw request.
    fn serve_once(status: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 { break; }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(h) = text.find("\r\n\r\n") {
                    let len = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                    if buf.len() >= h + 4 + len { break; }
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
            let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        });
        (format!("http://127.0.0.1:{port}/services/T000/B000/SECRETTOKEN"), rx)
    }

    #[test]
    fn slack_post_and_outcome_recorded() {
        let home = tmp_home("slack");
        let d = instance_dir(&home, "s1");
        std::fs::write(d.join("run.log"), (0..10).map(|i| format!("r{i}\n")).collect::<String>()).unwrap();
        let (url, rx) = serve_once("200 OK");
        save_config(&home, &AlertsConfig { slack_webhook: Some(url), slack: true, claude: false }).unwrap();
        let p = record_with(&d, Some(5), &rec(None, Some(11)), &|| None).unwrap();
        deliver(&p);
        let req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(req.starts_with("POST /services/T000/B000/SECRETTOKEN"), "{req}");
        let body: serde_json::Value = serde_json::from_str(&req[req.find("\r\n\r\n").unwrap() + 4..]).unwrap();
        let text = body["text"].as_str().unwrap();
        assert!(text.starts_with(":rotating_light: ARCUS server s1 on "), "{text}");
        assert!(text.contains("exited (signal 11) — crashed (signal 11); a core dump may exist"), "{text}");
        assert!(text.contains("run.log") && text.contains("```\nr5\nr6\nr7\nr8\nr9\n```") && !text.contains("r4"), "{text}");
        let a = read_alert(&p).unwrap();
        assert_eq!((a.slack_sent, a.slack_error.clone()), (Some(true), None));
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn slack_failure_recorded_without_url() {
        let home = tmp_home("slackfail");
        let d = instance_dir(&home, "f1");
        let (url, _rx) = serve_once("500 Internal Server Error");
        save_config(&home, &AlertsConfig { slack_webhook: Some(url), slack: true, claude: false }).unwrap();
        let p = record_with(&d, None, &rec(Some(1), None), &|| None).unwrap();
        deliver(&p);
        let raw = std::fs::read_to_string(&p).unwrap();
        let a = read_alert(&p).unwrap();
        assert_eq!(a.slack_sent, Some(false));
        assert!(a.slack_error.as_deref().unwrap().contains("HTTP 500"));
        // connection refused: nothing listens
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let e = post_slack(&format!("http://127.0.0.1:{port}/services/SECRETTOKEN"), "x").unwrap_err();
        assert!(!e.contains("SECRETTOKEN") && !e.contains("127.0.0.1"), "{e}");
        assert!(!raw.contains("SECRETTOKEN") && !raw.contains("hooks"), "{raw}");
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn slack_off_or_missing_config_does_not_post() {
        let home = tmp_home("slackoff");
        let d = instance_dir(&home, "o1");
        let p = record_with(&d, None, &rec(Some(1), None), &|| None).unwrap();
        deliver(&p);
        assert_eq!(read_alert(&p).unwrap().slack_sent, Some(false));
        let (url, rx) = serve_once("200 OK");
        save_config(&home, &AlertsConfig { slack_webhook: Some(url), slack: false, claude: true }).unwrap();
        deliver(&p);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "posted although slack = false");
        let a = read_alert(&p).unwrap();
        assert!(a.slack_sent == Some(false) && !a.slack_error.unwrap().contains("127.0.0.1"));
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn config_file_mode_600_and_roundtrip() {
        let home = tmp_home("cfg");
        assert_eq!(load_config(&home).unwrap(), None);
        let c = AlertsConfig { slack_webhook: Some("https://hooks.slack.com/services/X".into()), slack: true, claude: false };
        save_config(&home, &c).unwrap();
        assert_eq!(std::fs::metadata(home.alerts_file()).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load_config(&home).unwrap(), Some(c));
        std::fs::write(home.alerts_file(), "slack = true\n").unwrap();
        assert_eq!(load_config(&home).unwrap(), Some(AlertsConfig { slack_webhook: None, slack: true, claude: false }));
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn setup_refuses_without_tty() {
        let home = tmp_home("tty");
        let e = setup_interactive(&home, false).unwrap_err();
        assert!(e.to_string().contains("terminal"), "{e}");
        assert!(!home.alerts_file().exists());
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn yes_no_answers() {
        let ask = |input: &str, d: bool| ask_yes_no(&mut io::Cursor::new(input.as_bytes().to_vec()), "q", d).unwrap();
        assert!(ask("y\n", false) && !ask("n\n", true) && ask("\n", true) && !ask("", false) && ask("what\nyes\n", false));
    }

    #[test]
    fn list_filters_and_ack() {
        let home = tmp_home("list");
        let mk = |id: &str, time: &str, expected: bool| {
            let a = Alert { id: id.into(), time: time.into(), host: "h".into(), kind: "server".into(), name: "n".into(), pid: None,
                code: Some(1), signal: None, note: None, expected, cause: vec![], log_tail: vec![], log_path: "l".into(),
                last_exit_path: "e".into(), slack_sent: None, slack_error: None, acknowledged: false, acknowledged_at: None };
            write_alert(&home.alerts_dir().join(format!("{id}.json")), &a).unwrap();
        };
        mk("100-server-n", "2026-01-01T00:00:00Z", false);
        mk("200-server-n", "2026-01-02T00:00:00Z", true);
        mk("300-server-n", "2026-01-03T00:00:00Z", false);
        let ids = |v: Vec<Alert>| v.into_iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids(list(&home, None, false, 20)), ["300-server-n", "100-server-n"]);
        assert_eq!(ids(list(&home, None, true, 2)), ["300-server-n", "200-server-n"]);
        assert_eq!(ids(list(&home, Some("2026-01-02T00:00:00Z"), false, 20)), ["300-server-n"]);
        let a = ack(&home, "100-server-n").unwrap();
        assert!(a.acknowledged && a.acknowledged_at.is_some());
        assert!(read_alert(&home.alerts_dir().join("100-server-n.json")).unwrap().acknowledged);
        assert_eq!(ack(&home, "nope").unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(ack(&home, "../x").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let _ = std::fs::remove_dir_all(&home.root);
    }
}
