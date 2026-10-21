//! Failure alerts: `arcus_alerts_config`, `arcus_alerts`, `arcus_alert_ack`.
//! The Slack webhook URL is set only by `arcus-cli --alerts-setup` in a terminal; no tool takes or shows it.
use super::{arg_bool, arg_opt_str, arg_str, arg_u64, Ctx, Tool, ToolResult, ToolSpec};
use crate::remote::forward::{ssh_config_path, ssh_error_result, unknown_host_key, Remote};
use crate::remote::machines::resolve;
use crate::remote::ssh::{HostKeyPolicy, Runner, Ssh, SshError, SystemRunner};
use crate::server::alert::{self, on_off, AlertsConfig};
use serde_json::{json, Value};
use std::path::Path;

pub fn registry() -> Vec<Box<dyn Tool>> {
    vec![Box::new(AlertsConfigTool), Box::new(Remote(Alerts)), Box::new(Remote(AlertAck))]
}

const REMOTE_FILE: &str = ".arcus-cli/alerts.toml";

fn describe(c: Option<&AlertsConfig>) -> (String, Value) {
    let c = c.cloned().unwrap_or_default();
    let webhook = if c.slack_webhook.is_some() { "set" } else { "not set" };
    (format!("Slack webhook: {webhook}; slack delivery: {}; claude delivery: {}", on_off(c.slack), on_off(c.claude)),
     json!({"webhook": webhook, "slack": c.slack, "claude": c.claude}))
}

fn ssh_failure(machine: &str, e: SshError) -> String {
    match e {
        SshError::HostKeyUnknown { fingerprint } => unknown_host_key(machine, &fingerprint).text,
        e => ssh_error_result(e).text,
    }
}

/// Copies the local alerts.toml to `machine:~/.arcus-cli/alerts.toml` (temporary name, chmod 600, then mv).
fn copy_to(ctx: &Ctx, machine: &str, runner: &dyn Runner, config: &Path) -> Result<(), String> {
    let m = resolve(&ctx.home, machine, config)?;
    let ssh = Ssh { home: &ctx.home, runner, machine: &m, policy: HostKeyPolicy::Strict };
    let run = |cmd: &str, what: &str| match ssh.exec(cmd, b"") {
        Ok(o) if o.status == 0 => Ok(()),
        Ok(o) => Err(format!("{what} failed ({}): {}", o.status, o.stderr.trim())),
        Err(e) => Err(ssh_failure(machine, e)),
    };
    run("mkdir -p ~/.arcus-cli", "creating ~/.arcus-cli")?;
    let part = format!("{REMOTE_FILE}.part.{}", std::process::id());
    if let Err(e) = ssh.copy(&ctx.home.alerts_file(), &part) {
        let _ = ssh.exec(&format!("rm -f ~/{part}"), b"");
        return Err(match e {
            SshError::Remote { status, stderr } => format!("copying alerts.toml failed ({status}): {}", stderr.trim()),
            e => ssh_failure(machine, e),
        });
    }
    run(&format!("chmod 600 ~/{part} && mv -f ~/{part} ~/{REMOTE_FILE} || {{ rm -f ~/{part}; exit 1; }}"), "moving alerts.toml into place")
}

struct AlertsConfigTool;
impl AlertsConfigTool {
    fn run(&self, ctx: &Ctx, args: &Value, runner: &dyn Runner, config: &Path) -> ToolResult {
        let mut cfg = match alert::load_config(&ctx.home) { Ok(c) => c, Err(e) => return ToolResult::err(format!("cannot read alerts.toml: {e}")) };
        let (slack, claude) = (args.get("slack").and_then(Value::as_bool), args.get("claude").and_then(Value::as_bool));
        if slack.is_some() || claude.is_some() {
            let mut c = cfg.clone().unwrap_or_default();
            if let Some(s) = slack {
                if s && c.slack_webhook.is_none() {
                    return ToolResult::err("no Slack webhook is set; ask the user to run `arcus-cli --alerts-setup` in a terminal (the URL is never passed through tools)");
                }
                c.slack = s;
            }
            if let Some(cl) = claude { c.claude = cl; }
            if let Err(e) = alert::save_config(&ctx.home, &c) { return ToolResult::err(format!("cannot write alerts.toml: {e}")); }
            cfg = Some(c);
        }
        let (summary, mut st) = describe(cfg.as_ref());
        let mut text = format!("Local alert settings: {summary}");
        if cfg.is_none() { text.push_str("\n(no alerts.toml yet: ask the user to run `arcus-cli --alerts-setup` in a terminal)"); }
        let machines: Vec<String> = args.get("machines").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        if machines.is_empty() { return ToolResult::ok(text, Some(st)); }
        if cfg.is_none() {
            return ToolResult::err("there is no local alerts.toml to copy; ask the user to run `arcus-cli --alerts-setup` in a terminal first");
        }
        let mut failed = false;
        let mut results = Vec::new();
        for m in &machines {
            let r = copy_to(ctx, m, runner, config);
            failed |= r.is_err();
            match &r {
                Ok(()) => text.push_str(&format!("\n`{m}`: copied to ~/{REMOTE_FILE} (mode 600)")),
                Err(e) => text.push_str(&format!("\n`{m}`: FAILED: {e}")),
            }
            results.push(json!({"machine": m, "ok": r.is_ok(), "error": r.err()}));
        }
        st["copies"] = json!(results);
        ToolResult { text, structured: Some(st), is_error: failed }
    }
}
impl Tool for AlertsConfigTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "arcus_alerts_config",
            description: "Show or change failure alert delivery. Without arguments shows this computer's setting (the Slack webhook only as \
                set/not set). slack/claude turn those delivery channels on or off. machines copies this computer's alerts.toml to each \
                machine (mode 600). The webhook URL is a secret: it is set only by the user running `arcus-cli --alerts-setup` in a terminal, \
                never through this tool.",
            input_schema: json!({"type": "object", "properties": {
                "machines": {"type": "array", "items": {"type": "string"}, "description": "Machines (see arcus_host_list) to copy the settings to"},
                "slack": {"type": "boolean", "description": "Post alerts to Slack"},
                "claude": {"type": "boolean", "description": "Deliver alerts to Claude"}
            }}),
        }
    }
    fn call(&self, ctx: &Ctx, args: &Value) -> ToolResult { self.run(ctx, args, &SystemRunner, &ssh_config_path()) }
}

struct Alerts;
impl Tool for Alerts {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "arcus_alerts",
            description: "List failure alerts (a cache server or ZooKeeper node exited) newest first, with cause hints and the log tail. \
                Nothing is restarted automatically: show the alert to the user and let them decide. Mark handled alerts with arcus_alert_ack.",
            input_schema: json!({"type": "object", "properties": {
                "since": {"type": "string", "description": "Only alerts at or after this RFC 3339 time, e.g. 2026-10-21T00:00:00Z or 2026-10-21T09:00:00+09:00"},
                "include_expected": {"type": "boolean", "description": "Include exits that followed arcus_stop / arcus_zk_stop (default false)"},
                "after_id": {"type": "string", "description": "Only alerts whose id sorts after this alert id"},
                "limit": {"type": "integer", "description": "Maximum number of alerts (recommended 20)"}
            }}),
        }
    }
    fn call(&self, ctx: &Ctx, args: &Value) -> ToolResult {
        let since = match arg_opt_str(args, "since") {
            None => None,
            Some(s) => match alert::parse_rfc3339(&s) {
                Some(t) => Some(t),
                None => return ToolResult::err(format!(
                    "invalid `since` `{s}`: use an RFC 3339 time such as 2026-10-21T00:00:00Z or 2026-10-21T09:00:00+09:00")),
            },
        };
        let limit = arg_u64(args, "limit").unwrap_or(20).min(1000) as usize;
        let mut list = alert::list(&ctx.home, since, arg_bool(args, "include_expected", false), usize::MAX);
        if let Some(after) = arg_opt_str(args, "after_id") { list.retain(|a| a.id > after); }
        list.truncate(limit);
        if list.is_empty() { return ToolResult::ok("No alerts.", Some(json!({"alerts": []}))); }
        let text = list.iter().map(|a| {
            let flags = [a.expected.then_some("expected"), a.acknowledged.then_some("acknowledged")].into_iter().flatten().collect::<Vec<_>>();
            let tail = &a.log_tail[a.log_tail.len().saturating_sub(10)..];
            format!("{} {} {} `{}` on {} exited ({}){}\n  cause: {}\n  slack: {}\n  log: {}\n    {}",
                a.id, a.time, a.kind, a.name, a.host, a.how(),
                if flags.is_empty() { String::new() } else { format!(" [{}]", flags.join(", ")) },
                if a.cause.is_empty() { "no hint; see the log".into() } else { a.cause.join("; ") },
                match (a.slack_sent, &a.slack_error) { (Some(true), _) => "sent".to_string(), (_, Some(e)) => format!("not sent ({e})"), _ => "not sent".into() },
                a.log_path, tail.join("\n    "))
        }).collect::<Vec<_>>().join("\n");
        ToolResult::ok(text, Some(json!({"alerts": list})))
    }
}

struct AlertAck;
impl Tool for AlertAck {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "arcus_alert_ack",
            description: "Mark a failure alert (id from arcus_alerts) as acknowledged.",
            input_schema: json!({"type": "object", "properties": {"id": {"type": "string", "description": "Alert id"}}, "required": ["id"]}),
        }
    }
    fn call(&self, ctx: &Ctx, args: &Value) -> ToolResult {
        let id = match arg_str(args, "id") { Ok(v) => v, Err(r) => return r };
        match alert::ack(&ctx.home, &id) {
            Ok(a) => ToolResult::ok(format!("Alert {} acknowledged.", a.id), Some(json!({"id": a.id, "acknowledged": true}))),
            Err(e) => ToolResult::err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::ssh::SshOutput;
    use crate::server::home::Home;
    use std::cell::RefCell;
    use std::io;
    use std::path::PathBuf;

    const URL: &str = "https://hooks.slack.com/services/T0/B0/SECRETTOKEN";

    type Call = (String, Vec<String>);
    struct Fake { calls: RefCell<Vec<Call>>, fail_scp: bool }
    impl Runner for Fake {
        fn run(&self, p: &str, a: &[String], _i: &[u8], _e: &[(String, String)]) -> io::Result<SshOutput> {
            self.calls.borrow_mut().push((p.into(), a.to_vec()));
            let status = if self.fail_scp && p == "scp" { 1 } else { 0 };
            Ok(SshOutput { status, stdout: vec![], stderr: if status == 0 { String::new() } else { "scp: denied".into() } })
        }
    }

    fn setup(tag: &str) -> (Ctx, PathBuf) {
        let d = std::env::temp_dir().join(format!("arcus-alt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let cfg = d.join("config");
        std::fs::write(&cfg, "Host dev-1\n  HostName 10.0.0.1\nHost dev-2\n  HostName 10.0.0.2\n").unwrap();
        (Ctx::new(Home::new(Some(d.join("home"))).unwrap()), cfg)
    }

    fn no_url(r: &ToolResult) {
        assert!(!r.text.contains("SECRETTOKEN") && !r.text.contains("hooks.slack.com"), "{}", r.text);
        assert!(!r.structured.as_ref().map(Value::to_string).unwrap_or_default().contains("SECRETTOKEN"));
    }

    #[test]
    fn config_view_never_shows_url_and_toggles() {
        let (ctx, cfg) = setup("view");
        let fake = Fake { calls: RefCell::new(vec![]), fail_scp: false };
        let r = AlertsConfigTool.run(&ctx, &json!({}), &fake, &cfg);
        assert!(!r.is_error && r.text.contains("not set") && r.text.contains("--alerts-setup"), "{}", r.text);
        let r = AlertsConfigTool.run(&ctx, &json!({"slack": true}), &fake, &cfg);
        assert!(r.is_error && r.text.contains("--alerts-setup"), "{}", r.text);
        alert::save_config(&ctx.home, &AlertsConfig { slack_webhook: Some(URL.into()), slack: false, claude: false }).unwrap();
        let r = AlertsConfigTool.run(&ctx, &json!({"slack": true, "claude": true}), &fake, &cfg);
        assert!(!r.is_error, "{}", r.text);
        no_url(&r);
        assert_eq!(r.structured.as_ref().unwrap()["webhook"], "set");
        let c = alert::load_config(&ctx.home).unwrap().unwrap();
        assert!(c.slack && c.claude && c.slack_webhook.as_deref() == Some(URL));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(ctx.home.alerts_file()).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(fake.calls.borrow().is_empty());
        let _ = std::fs::remove_dir_all(ctx.home.root.parent().unwrap());
    }

    #[test]
    fn copy_to_machines_via_temp_name() {
        let (ctx, cfg) = setup("copy");
        let fake = Fake { calls: RefCell::new(vec![]), fail_scp: false };
        let r = AlertsConfigTool.run(&ctx, &json!({"machines": ["dev-1"]}), &fake, &cfg);
        assert!(r.is_error && r.text.contains("--alerts-setup"), "{}", r.text);
        assert!(fake.calls.borrow().is_empty());
        alert::save_config(&ctx.home, &AlertsConfig { slack_webhook: Some(URL.into()), slack: true, claude: false }).unwrap();
        let r = AlertsConfigTool.run(&ctx, &json!({"machines": ["dev-1", "dev-2"], "claude": true}), &fake, &cfg);
        assert!(!r.is_error, "{}", r.text);
        no_url(&r);
        let calls = fake.calls.borrow();
        assert_eq!(calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["ssh", "scp", "ssh", "ssh", "scp", "ssh"]);
        let part = format!(".arcus-cli/alerts.toml.part.{}", std::process::id());
        let scp = &calls[1].1;
        assert_eq!(scp[scp.len() - 2], ctx.home.alerts_file().display().to_string());
        assert_eq!(scp[scp.len() - 1], format!("dev-1:{part}"));
        let mv = calls[2].1.last().unwrap();
        assert!(mv.contains(&format!("chmod 600 ~/{part}")) && mv.contains(&format!("mv -f ~/{part} ~/.arcus-cli/alerts.toml")), "{mv}");
        assert!(alert::load_config(&ctx.home).unwrap().unwrap().claude, "toggle saved before copying");
        drop(calls);
        let failing = Fake { calls: RefCell::new(vec![]), fail_scp: true };
        let r = AlertsConfigTool.run(&ctx, &json!({"machines": ["dev-1"]}), &failing, &cfg);
        assert!(r.is_error && r.text.contains("scp: denied"), "{}", r.text);
        assert!(failing.calls.borrow().last().unwrap().1.last().unwrap().starts_with("rm -f ~/"));
        let _ = std::fs::remove_dir_all(ctx.home.root.parent().unwrap());
    }

    #[test]
    fn list_and_ack_tools() {
        let (ctx, _) = setup("list");
        let d = ctx.home.root.join("instances").join("c1");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("run.log"), "Address already in use\n").unwrap();
        let p = alert::record(&d, Some(3), &crate::server::supervise::ExitRecord { time: "t".into(), code: Some(71), signal: None, note: None }).unwrap();
        let r = Alerts.call(&ctx, &json!({}));
        assert!(!r.is_error && r.text.contains("port in use") && r.text.contains("exit code 71"), "{}", r.text);
        let id = p.file_stem().unwrap().to_str().unwrap().to_string();
        assert_eq!(r.structured.unwrap()["alerts"][0]["id"], json!(id));
        let r = AlertAck.call(&ctx, &json!({"id": id}));
        assert!(!r.is_error, "{}", r.text);
        assert!(Alerts.call(&ctx, &json!({})).text.contains("acknowledged"));
        assert!(AlertAck.call(&ctx, &json!({"id": "../../x"})).is_error);
        assert_eq!(Alerts.call(&ctx, &json!({"since": "2000-01-01T09:00:00+09:00"})).structured.unwrap()["alerts"].as_array().unwrap().len(), 1);
        assert_eq!(Alerts.call(&ctx, &json!({"since": "2999-01-01T00:00:00Z"})).text, "No alerts.");
        assert_eq!(Alerts.call(&ctx, &json!({"after_id": id})).text, "No alerts.");
        assert_eq!(Alerts.call(&ctx, &json!({"after_id": "1"})).structured.unwrap()["alerts"][0]["id"], json!(id));
        let r = Alerts.call(&ctx, &json!({"since": "yesterday"}));
        assert!(r.is_error && r.text.contains("RFC 3339"), "{}", r.text);
        let _ = std::fs::remove_dir_all(ctx.home.root.parent().unwrap());
    }
}
