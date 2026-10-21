//! Failure alerts: when a supervised cache server or ZooKeeper node exits, the process that records the exit
//! (the `--supervise`/`--supervise-zk` supervisor, or the agent's reaper / orphan watcher) writes
//! `<home>/alerts/<unix_ms>-<kind>-<name>.json` with rule-based cause hints and the log tail, then posts it to
//! Slack when `<home>/alerts.toml` enables that. Exits that follow an arcus_stop / arcus_zk_stop request
//! (a `stop_requested` marker in the instance/node directory) are recorded as `expected` and not delivered.
//! Nothing here restarts anything. The Slack webhook URL never appears in an alert file, log line or error text.
use super::home::Home;
use super::supervise::{now_rfc3339, ExitRecord};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TAIL_LINES: usize = 30;
const SLACK_LOG_LINES: usize = 5;
const SLACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const SLACK_TIMEOUT: Duration = Duration::from_secs(5);
const KERNEL_LOG_TIMEOUT: Duration = Duration::from_secs(3);
/// Written by stop before signalling; consumed when the exit is recorded.
pub const STOP_MARKER: &str = "stop_requested";

const SIGABRT: i32 = libc::SIGABRT;
const SIGKILL: i32 = libc::SIGKILL;
const SIGSEGV: i32 = libc::SIGSEGV;
const SIGBUS: i32 = libc::SIGBUS;
const SIGILL: i32 = libc::SIGILL;
/// Written by run_supervised before the run starts: log lengths at that moment.
pub const OFFSETS: &str = "run_offset.json";
/// A stop marker older than this does not make an exit expected.
const MARKER_MAX_AGE: i64 = 600;
/// At most this much of each log (from its end) is searched for causes.
const MATCH_BYTES: u64 = 256 * 1024;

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

const SIGKILL_HINT: &str = "killed by SIGKILL (manual kill or OOM)";
const OOM_HINT: &str = "killed by the OOM killer";

/// Signals that mean the process crashed; such an exit always alerts, even after a stop request.
fn is_crash(signal: Option<i32>) -> bool { matches!(signal, Some(SIGSEGV | SIGABRT | SIGBUS | SIGILL)) }

/// True if `line` contains `<prefix><pid>` with no digit right after (and, for `pid=`, no letter right before).
fn names_pid(line: &str, prefix: &str, pid: u32) -> bool {
    let pat = format!("{prefix}{pid}");
    line.match_indices(&pat).any(|(i, _)| {
        let before = line[..i].chars().next_back();
        let after = line[i + pat.len()..].chars().next();
        !after.is_some_and(|c| c.is_ascii_digit()) && !before.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// Kernel log evidence that `pid` (or, for a cache server, a memcached) was OOM-killed.
pub fn kernel_oom(kernel: &str, pid: Option<u32>, kind: &str) -> bool {
    kernel.lines().any(|l| {
        let low = l.to_ascii_lowercase();
        (low.contains("out of memory") || low.contains("oom-kill"))
            && ((kind == "server" && l.contains("memcached"))
                || pid.is_some_and(|p| names_pid(l, "pid=", p) || names_pid(l, "process ", p)))
    })
}

/// Rule-based cause hints from the exit status and the log text this run wrote. A SIGKILL gets the generic
/// hint; delivery replaces it with [`OOM_HINT`] when the kernel log shows an OOM kill.
pub fn causes(_code: Option<i32>, signal: Option<i32>, log: &str) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    match signal {
        Some(SIGKILL) => v.push(SIGKILL_HINT.into()),
        Some(s) if is_crash(Some(s)) => v.push(format!("crashed (signal {s}); a core dump may exist")),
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

/// Seconds since the Unix epoch of an RFC 3339 time (`2026-10-21T09:00:00Z`, `...T09:00:00.5+09:00`).
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't') || b[13] != b':' || b[16] != b':' { return None; }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes().all(|c| c.is_ascii_digit()).then(|| t.parse().ok()).flatten()
    };
    let (y, mo, d, h, mi, se) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13)?, num(14..16)?, num(17..19)?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let mdays = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if !(1..=12).contains(&mo) || d < 1 || d > mdays[(mo - 1) as usize] || h > 23 || mi > 59 || se > 60 { return None; }
    let mut rest = &s[19..];
    if let Some(f) = rest.strip_prefix('.') {
        let n = f.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 { return None; }
        rest = &f[n..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? { b'+' => 1, b'-' => -1, _ => return None };
            let o = rest.as_bytes();
            if o.len() != 6 || o[3] != b':' { return None; }
            let (oh, om): (i64, i64) = (rest[1..3].parse().ok()?, rest[4..6].parse().ok()?);
            if oh > 23 || om > 59 || !rest[1..3].bytes().chain(rest[4..6].bytes()).all(|c| c.is_ascii_digit()) { return None; }
            sign * (oh * 3600 + om * 60)
        }
    };
    // Days from civil (Howard Hinnant).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se - offset)
}

// ---------------------------------------------------------------- recording

fn unix_ms() -> u128 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0) }
fn unix_secs() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }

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

fn files_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_file()).collect()).unwrap_or_default()
}

fn newest_file(dir: &Path) -> Option<PathBuf> {
    files_in(dir).into_iter().filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p))).max().map(|(_, p)| p)
}

fn tail_lines(path: &Path, n: usize) -> Vec<String> {
    super::jobs::tail(path, n).unwrap_or_default().lines().map(str::to_string).collect()
}

/// Every log a run in `dir` writes to (searched for causes).
fn run_logs(dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![dir.join("run.log"), dir.join("zookeeper.log")];
    let mut arcus = files_in(&dir.join("ARCUSlog"));
    arcus.sort();
    v.extend(arcus);
    v
}

/// The log shown in the alert.
fn shown_log(kind: &str, dir: &Path) -> PathBuf {
    if kind == "zk_node" { return dir.join("zookeeper.log"); }
    newest_file(&dir.join("ARCUSlog")).unwrap_or_else(|| dir.join("run.log"))
}

/// Records the current length of every log in `dir`, before a new run starts: causes are later matched
/// only on what that run wrote (the logs append across restarts).
pub fn snapshot_logs(dir: &Path) {
    let m: BTreeMap<String, u64> = run_logs(dir).into_iter()
        .filter_map(|p| Some((p.display().to_string(), std::fs::metadata(&p).ok()?.len()))).collect();
    if let Ok(b) = serde_json::to_vec(&m) { let _ = write_atomic(&dir.join(OFFSETS), &b); }
}

/// Text appended to `path` after `offset` (at most the last `MATCH_BYTES` of it).
fn text_after(path: &Path, offset: u64) -> String {
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let offset = if offset > len { 0 } else { offset }; // truncated or replaced: all of it is new
    let start = offset.max(len.saturating_sub(MATCH_BYTES));
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_to_end(&mut buf).is_err() { return String::new(); }
    String::from_utf8_lossy(&buf).into_owned()
}

/// What this run wrote to its logs (all of a log without a recorded offset).
fn run_text(dir: &Path) -> String {
    let offsets: BTreeMap<String, u64> = std::fs::read(dir.join(OFFSETS)).ok()
        .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    run_logs(dir).iter().map(|p| text_after(p, offsets.get(&p.display().to_string()).copied().unwrap_or(0)))
        .collect::<Vec<_>>().join("\n")
}

/// Consumes the stop marker; the exit is expected if the marker is recent and the exit is not a crash.
fn expected_stop(dir: &Path, signal: Option<i32>, now: i64) -> bool {
    let marker = std::fs::read_to_string(dir.join(STOP_MARKER)).ok();
    let _ = std::fs::remove_file(dir.join(STOP_MARKER));
    let fresh = marker.and_then(|t| parse_rfc3339(t.trim())).is_some_and(|t| t <= now + 60 && now - t <= MARKER_MAX_AGE);
    fresh && !is_crash(signal)
}

/// Output of `prog args` within `KERNEL_LOG_TIMEOUT`, possibly empty; `None` when it cannot run, is slow or exits non-zero.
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

/// `journal` is journalctl's output (`None` if it failed). Only a failed journalctl falls back to dmesg: empty
/// journalctl output means there are no recent kernel messages. Empty text is `None`.
fn pick_kernel_log(journal: Option<String>, dmesg: &dyn Fn() -> Option<String>) -> Option<String> {
    match journal {
        Some(j) => Some(j),
        None => dmesg(),
    }.filter(|t| !t.trim().is_empty())
}

/// Recent kernel log (Linux only): `journalctl -k`, or `dmesg` when journalctl fails; `None` when there is nothing.
fn kernel_log() -> Option<String> {
    if !cfg!(target_os = "linux") { return None; }
    pick_kernel_log(quiet_output("journalctl", &["-k", "--since", "-5min", "--no-pager", "-q"]), &|| quiet_output("dmesg", &[]))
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

/// Builds the alert for the exit `rec` of the process `pid` supervised in `dir`.
fn build(dir: &Path, pid: Option<u32>, rec: &ExitRecord) -> Option<(Home, Alert)> {
    let (kind, name, home) = identify(dir)?;
    let expected = expected_stop(dir, rec.signal, unix_secs());
    let log_path = shown_log(kind, dir);
    let id = format!("{}-{kind}-{name}", unix_ms());
    let alert = Alert {
        id, time: now_rfc3339(), host: hostname(), kind: kind.into(), name, pid,
        code: rec.code, signal: rec.signal, note: rec.note.clone(), expected,
        cause: causes(rec.code, rec.signal, &run_text(dir)),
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
    let (home, alert) = build(dir, pid, rec)?;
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
/// For a SIGKILL the kernel log is checked first (here, not while recording the exit, as it can be slow).
pub fn deliver(path: &Path) { deliver_with(path, &kernel_log) }

fn deliver_with(path: &Path, kernel: &dyn Fn() -> Option<String>) {
    let Some(mut a) = read_alert(path) else { return };
    if a.signal == Some(SIGKILL) && a.cause.iter().any(|c| c == SIGKILL_HINT)
        && kernel().is_some_and(|k| kernel_oom(&k, a.pid, &a.kind)) {
        for c in a.cause.iter_mut().filter(|c| *c == SIGKILL_HINT) { *c = OOM_HINT.into(); }
    }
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

/// Alerts newest first; `since` is seconds since the Unix epoch (see [`parse_rfc3339`]).
pub fn list(home: &Home, since: Option<i64>, include_expected: bool, limit: usize) -> Vec<Alert> {
    let mut v: Vec<Alert> = std::fs::read_dir(home.alerts_dir()).map(|rd| rd.filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| read_alert(&e.path())).collect()).unwrap_or_default();
    v.retain(|a| (include_expected || !a.expected) && since.is_none_or(|s| parse_rfc3339(&a.time).is_none_or(|t| t >= s)));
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
        type Case<'a> = (Option<i32>, Option<i32>, &'a str, &'a [&'a str]);
        let cases: &[Case] = &[
            (Some(0), None, "", &[]),
            (None, Some(9), "", &["killed by SIGKILL (manual kill or OOM)"]),
            (None, Some(11), "", &["crashed (signal 11); a core dump may exist"]),
            (None, Some(6), "", &["crashed (signal 6); a core dump may exist"]),
            (None, Some(libc::SIGBUS), "", &[]),
            (None, Some(15), "", &[]),
            (Some(1), None, "zk: ZOO_SESSION_EXPIRED state", &["ZooKeeper session expired"]),
            (Some(1), None, "Session expired for /arcus", &["ZooKeeper session expired"]),
            (Some(1), None, "Heartbeat failure. hb_timeout=2000", &["heartbeat failure (hb timeout)"]),
            (Some(1), None, "Failed to initialize zk client", &["cannot reach ZooKeeper"]),
            (Some(1), None, "zk cannot to be ZOO_CONNECTED_STATE", &["cannot reach ZooKeeper"]),
            (Some(71), None, "failed to listen on TCP port 11211: Address already in use", &["port in use"]),
            (Some(1), None, "Out of memory allocating", &["memory allocation failure"]),
            (Some(1), None, "mmap: Cannot allocate memory", &["memory allocation failure"]),
            (Some(1), None, "Error parsing config file arcus.conf", &["bad arcus.conf"]),
            (None, Some(6), "Heartbeat failure\nAddress already in use",
                &["crashed (signal 6); a core dump may exist", "heartbeat failure (hb timeout)", "port in use"]),
            (Some(1), None, "out of memory\nCannot allocate", &["memory allocation failure"]),
        ];
        for (code, sig, log, want) in cases {
            let mut want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
            if *sig == Some(libc::SIGBUS) { want = vec![format!("crashed (signal {}); a core dump may exist", libc::SIGBUS)]; }
            assert_eq!(causes(*code, *sig, log), want, "code {code:?} signal {sig:?} log {log:?}");
        }
    }

    #[test]
    fn kernel_oom_table() {
        let cases: &[(&str, Option<u32>, &str, bool)] = &[
            ("Out of memory: Killed process 42 (memcached)", Some(42), "server", true),
            ("Out of memory: Killed process 42 (java)", Some(42), "zk_node", true),
            ("Memory cgroup out of memory: Killed process 4242 (java)", Some(42), "zk_node", false),
            ("oom-kill:constraint=CONSTRAINT_NONE,task=memcached,pid=7", Some(42), "server", true),
            ("oom-kill:constraint=CONSTRAINT_NONE,task=memcached,pid=7", Some(42), "zk_node", false),
            ("oom-kill:task=java,pid=42,uid=1", Some(42), "zk_node", true),
            ("oom-kill:task=java,ppid=42,pid=9", Some(42), "zk_node", false),
            ("Out of memory: 42 pages", Some(42), "zk_node", false),
            ("Killed process 42 (java) for some other reason", Some(42), "zk_node", false),
            ("Out of memory: Killed process 42 (java)", None, "zk_node", false),
        ];
        for (k, pid, kind, want) in cases {
            assert_eq!(kernel_oom(k, *pid, kind), *want, "{k} pid {pid:?} {kind}");
        }
    }

    #[test]
    fn kernel_log_falls_back_to_dmesg_only_when_journalctl_fails() {
        let dmesg = || Some("dmesg text".to_string());
        assert_eq!(pick_kernel_log(Some("journal".into()), &|| panic!("dmesg must not run")), Some("journal".into()));
        assert_eq!(pick_kernel_log(Some("  \n".into()), &|| panic!("empty journal means no recent messages")), None);
        assert_eq!(pick_kernel_log(None, &dmesg), Some("dmesg text".into()));
        assert_eq!(pick_kernel_log(None, &|| Some(" \n".into())), None);
        assert_eq!(pick_kernel_log(None, &|| None), None);
    }

    #[test]
    fn rfc3339_parsing() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2024-02-29T12:34:56Z"), Some(1_709_210_096));
        assert_eq!(parse_rfc3339("2024-02-29T21:34:56+09:00"), Some(1_709_210_096));
        assert_eq!(parse_rfc3339("2024-02-29T12:04:56.123-00:30"), Some(1_709_210_096));
        assert_eq!(parse_rfc3339(&now_rfc3339()).map(|t| (t - unix_secs()).abs() <= 2), Some(true));
        for bad in ["", "2024-02-29", "2024-02-30T00:00:00Z", "2024-02-29T12:34:56", "2024-02-29 12:34:56Z",
            "2024-02-29T12:34:56+0900", "2024-13-01T00:00:00Z", "2024-02-29T12:34:56.Z", "+024-02-29T12:34:56Z"] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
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
        let p = record(&d, Some(7), &rec(Some(1), None)).unwrap();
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
    fn causes_only_from_the_current_run() {
        let home = tmp_home("offset");
        let d = instance_dir(&home, "o1");
        std::fs::write(d.join("run.log"), "failed to listen: Address already in use\n").unwrap();
        std::fs::write(d.join("ARCUSlog").join("old.log"), "Heartbeat failure\n").unwrap();
        snapshot_logs(&d);
        use std::io::Write as _;
        std::fs::OpenOptions::new().append(true).open(d.join("run.log")).unwrap().write_all(b"started\n").unwrap();
        std::fs::write(d.join("ARCUSlog").join("new.log"), "Error parsing config file\n").unwrap();
        let a = read_alert(&record(&d, None, &rec(Some(1), None)).unwrap()).unwrap();
        assert_eq!(a.cause, vec!["bad arcus.conf"], "stale lines before the offset must not count");
        // log_tail still shows the end of the shown log, old lines included
        let a2 = { std::fs::remove_file(d.join("ARCUSlog").join("new.log")).unwrap(); std::fs::remove_file(d.join("ARCUSlog").join("old.log")).unwrap();
            read_alert(&record(&d, None, &rec(Some(1), None)).unwrap()).unwrap() };
        assert!(a2.cause.is_empty(), "{:?}", a2.cause);
        assert_eq!(a2.log_tail, vec!["failed to listen: Address already in use", "started"]);
        // without an offsets file (older supervisor) the whole log counts
        std::fs::remove_file(d.join(OFFSETS)).unwrap();
        assert_eq!(read_alert(&record(&d, None, &rec(Some(1), None)).unwrap()).unwrap().cause, vec!["port in use"]);
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn sigkill_zk_node_refined_by_kernel_log_at_delivery() {
        let home = tmp_home("sig");
        let d = home.zk_dir().join("node2");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("zookeeper.log"), "starting\n").unwrap();
        let p = record(&d, Some(42), &rec(None, Some(9))).unwrap();
        let a = read_alert(&p).unwrap();
        assert_eq!((a.kind.as_str(), a.name.as_str(), a.signal), ("zk_node", "node2", Some(9)));
        assert_eq!(a.cause, vec![SIGKILL_HINT]);
        assert!(a.log_path.ends_with("node2/zookeeper.log"));
        assert_eq!(a.log_tail, vec!["starting"]);
        deliver_with(&p, &|| Some("Out of memory: Killed process 42 (java)".into()));
        assert_eq!(read_alert(&p).unwrap().cause, vec![OOM_HINT]);
        let p = record(&d, Some(43), &rec(None, Some(9))).unwrap();
        deliver_with(&p, &|| None); // kernel log unreadable: silent, generic hint stays
        assert_eq!(read_alert(&p).unwrap().cause, vec![SIGKILL_HINT]);
        let p = record(&d, Some(44), &rec(Some(1), None)).unwrap();
        deliver_with(&p, &|| panic!("no kernel log for an exit code"));
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn expected_stop_is_recorded_not_delivered() {
        let home = tmp_home("exp");
        let d = instance_dir(&home, "e1");
        std::fs::write(d.join(STOP_MARKER), now_rfc3339()).unwrap();
        assert_eq!(record(&d, Some(1), &rec(Some(0), None)), None);
        assert!(!d.join(STOP_MARKER).exists(), "marker consumed");
        let all = list(&home, None, true, 20);
        assert_eq!(all.len(), 1);
        assert!(all[0].expected && all[0].slack_sent.is_none());
        assert!(list(&home, None, false, 20).is_empty());
        // the next exit is not expected any more
        assert!(record(&d, Some(1), &rec(Some(1), None)).is_some());
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn stale_marker_or_crash_still_alerts() {
        let home = tmp_home("stale");
        let d = instance_dir(&home, "s1");
        let now = unix_secs();
        let at = |secs: i64| std::fs::write(d.join(STOP_MARKER), super::super::supervise::rfc3339_of(secs as u64)).unwrap();
        at(now - 11 * 60);
        assert!(!expected_stop(&d, Some(15), now), "stale marker");
        assert!(!d.join(STOP_MARKER).exists());
        at(now - 60);
        assert!(expected_stop(&d, Some(15), now));
        for crash in [libc::SIGSEGV, libc::SIGABRT, libc::SIGBUS, libc::SIGILL] {
            at(now);
            assert!(!expected_stop(&d, Some(crash), now), "signal {crash}");
        }
        std::fs::write(d.join(STOP_MARKER), "").unwrap();
        assert!(!expected_stop(&d, Some(15), now), "marker without a time");
        assert!(!expected_stop(&d, Some(15), now), "no marker");
        at(now - 11 * 60);
        assert!(record(&d, Some(1), &rec(Some(0), None)).is_some());
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn unknown_dir_is_ignored() {
        let home = tmp_home("unk");
        let d = home.root.join("elsewhere").join("x");
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(record(&d, None, &rec(Some(1), None)), None);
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
        let p = record(&d, Some(5), &rec(None, Some(11))).unwrap();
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
        let p = record(&d, None, &rec(Some(1), None)).unwrap();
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
        let p = record(&d, None, &rec(Some(1), None)).unwrap();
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
        assert_eq!(ids(list(&home, parse_rfc3339("2026-01-02T09:00:00+09:00"), false, 20)), ["300-server-n"]);
        let a = ack(&home, "100-server-n").unwrap();
        assert!(a.acknowledged && a.acknowledged_at.is_some());
        assert!(read_alert(&home.alerts_dir().join("100-server-n.json")).unwrap().acknowledged);
        assert_eq!(ack(&home, "nope").unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(ack(&home, "../x").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let _ = std::fs::remove_dir_all(&home.root);
    }
}
