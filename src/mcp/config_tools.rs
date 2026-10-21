//! `arcus_config_get` / `arcus_config_set`: view and change an instance's startup options.
use super::{arg_bool, arg_str, Ctx, Tool, ToolResult, ToolSpec};
use crate::server::home::{Home, InstanceName};
use crate::server::instance::InstanceConfig;
use crate::server::options;
use crate::server::supervise::StopOutcome;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io;

pub fn registry() -> Vec<Box<dyn Tool>> {
    vec![Box::new(crate::remote::forward::Remote(ConfigGet)), Box::new(crate::remote::forward::Remote(ConfigSet))]
}

macro_rules! try_arg {
    ($e:expr) => { match $e { Ok(v) => v, Err(r) => return r } };
}

fn parse_name(args: &Value) -> Result<InstanceName, ToolResult> {
    InstanceName::parse(&arg_str(args, "name")?).map_err(ToolResult::err)
}

fn load(home: &Home, name: &InstanceName) -> Result<InstanceConfig, ToolResult> {
    let path = home.instance(name).join("instance.toml");
    InstanceConfig::load(&path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => ToolResult::err(format!("instance `{}` not found ({}); run arcus_setup first", name.as_str(), path.display())),
        _ => ToolResult::err(format!("cannot read {}: {e}", path.display())),
    })
}

struct ConfigGet;
impl Tool for ConfigGet {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "arcus_config_get",
            description: "Show an instance's memcached startup options: the user options (including port and memory_limit), the options \
                arcus-cli manages itself, the arcus.conf path and whether the config-file form is used (public >= 1.16.0 and EE) or CLI flags.",
            input_schema: json!({"type": "object", "properties": {"name": {"type": "string", "description": "Instance name"}}, "required": ["name"]}),
        }
    }
    fn call(&self, ctx: &Ctx, args: &Value) -> ToolResult {
        let name = try_arg!(parse_name(args));
        let cfg = try_arg!(load(&ctx.home, &name));
        let (opts, managed) = (options::effective(&cfg), options::managed(&cfg));
        let uses = options::uses_config_file(&cfg);
        let conf = options::conf_path(&ctx.home.instance(&name));
        let text = format!("Instance `{}` ({}): {}\nOptions: {}\nManaged by arcus-cli: {}",
            name.as_str(), if uses { format!("config file {}", conf.display()) } else { "CLI flags (server has no config-file support)".into() },
            cfg.version,
            opts.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", "),
            managed.keys().cloned().collect::<Vec<_>>().join(", "));
        ToolResult::ok(text, Some(json!({
            "options": opts, "managed": managed, "available": available(), "conf_path": conf.display().to_string(), "uses_config_file": uses,
        })))
    }
}

/// Every settable option with its documented default and meaning, for proposing values.
fn available() -> Value {
    let mut m = serde_json::Map::new();
    m.insert("port".into(), json!({"default": "11211", "help": "TCP port"}));
    m.insert("memory_limit".into(), json!({"default": "64", "help": "cache memory in MB"}));
    for s in options::SPECS { m.insert(s.key.into(), json!({"default": s.default, "help": s.help})); }
    Value::Object(m)
}

fn value_string(v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        other => Err(format!("option values must be strings, numbers or booleans, got {other}")),
    }
}

struct ConfigSet;
impl Tool for ConfigSet {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "arcus_config_set",
            description: "Change memcached startup options of an instance (stored in instance.toml, written to arcus.conf, or passed as CLI flags on \
                servers without config-file support). Options: use_cas, prefix_delimiter, maxcore, threads (default 4, match the CPU cores), verbosity (0-3), \
                allow_detailed, detail_enabled, udpport, listen, maxconns (1024), backlog (1024), reqs_per_event (20), protocol (auto|ascii|binary), socketpath, \
                access (octal), item_size_max (1M, 20K..128M), eviction, factor (1.25), chunk_size (48), preallocate, lock_memory, engine_config, zk_timeout (30, 10..2000), \
                username, sticky_limit (MB, sticky builds), plus port and memory_limit (MB). engine_path, extension, zookeeper, require_sasl, daemonize and pid_file are \
                managed by arcus-cli and rejected. Propose recommended values from this table to the user and confirm before calling. Changes apply on the next start: when the \
                server is running and restart is false nothing is restarted; tell the user and, only after they agree, call again with restart=true (SIGTERM stop, then start; never forced).",
            input_schema: json!({"type": "object", "properties": {
                "name": {"type": "string", "description": "Instance name"},
                "set": {"type": "object", "description": "Options to set, key -> value (string, number or boolean)", "additionalProperties": true},
                "unset": {"type": "array", "items": {"type": "string"}, "description": "Options to remove (the server falls back to its built-in value)"},
                "restart": {"type": "boolean", "description": "Restart the running instance to apply now (default false); only after the user agrees"}
            }, "required": ["name"]}),
        }
    }
    fn call(&self, ctx: &Ctx, args: &Value) -> ToolResult {
        config_set_with(&ctx.home, args, &|n| {
            crate::server::agent::status(&ctx.home, Some(n)).map(|v| v.first().is_some_and(|s| s.running))
        }, &|n| restart(&ctx.home, n))
    }
}

/// SIGTERM stop (never forced) and start, through the agent when it runs.
fn restart(home: &Home, name: &InstanceName) -> Result<String, String> {
    match crate::server::agent::stop(home, name, false).map_err(|e| format!("stop failed: {e}"))? {
        StopOutcome::StillRunning => Err("the server did not stop within 10 s of SIGTERM, so it was not restarted; the new options apply on the next start. \
            Ask the user whether to force it (arcus_stop with force=true), then arcus_start.".into()),
        _ => crate::server::agent::start(home, name).map(|pid| format!("restarted (pid {pid})"))
            .map_err(|e| format!("the server stopped but did not start again: {e}")),
    }
}

pub fn config_set_with(home: &Home, args: &Value, running: &dyn Fn(&InstanceName) -> io::Result<bool>,
    restart: &dyn Fn(&InstanceName) -> Result<String, String>) -> ToolResult {
    let name = try_arg!(parse_name(args));
    let mut cfg = try_arg!(load(home, &name));
    let mut set = BTreeMap::new();
    if let Some(obj) = args.get("set").filter(|v| !v.is_null()) {
        let Some(obj) = obj.as_object() else { return ToolResult::err("`set` must be an object of key -> value") };
        for (k, v) in obj { set.insert(k.clone(), try_arg!(value_string(v).map_err(ToolResult::err))); }
    }
    let mut unset = Vec::new();
    if let Some(arr) = args.get("unset").filter(|v| !v.is_null()) {
        let Some(arr) = arr.as_array() else { return ToolResult::err("`unset` must be an array of option names") };
        for v in arr {
            match v.as_str() { Some(s) => unset.push(s.to_string()), None => return ToolResult::err("`unset` must be an array of option names") }
        }
    }
    if set.is_empty() && unset.is_empty() { return ToolResult::err("nothing to change: pass `set` and/or `unset`; see arcus_config_get for the current options"); }
    if let Some(k) = unset.iter().find(|k| set.contains_key(*k)) { return ToolResult::err(format!("`{k}` is in both set and unset")); }
    if let Err(e) = options::apply(&mut cfg, &set, &unset) { return ToolResult::err(format!("arcus_config_set: {e}")); }

    let dir = home.instance(&name);
    if let Err(e) = cfg.save(&dir.join("instance.toml")) { return ToolResult::err(format!("cannot save instance.toml: {e}")); }
    let uses_file = match options::write_conf(&cfg, &dir) {
        Ok(u) => u,
        Err(e) => return ToolResult::err(format!("saved instance.toml but cannot write arcus.conf: {e}")),
    };
    let is_running = match running(&name) {
        Ok(r) => r,
        Err(e) => return ToolResult::err(format!("saved the options but cannot tell whether `{}` is running: {e}", name.as_str())),
    };
    let base = |applied: bool, restarted: bool| json!({
        "name": name.as_str(), "options": options::effective(&cfg), "uses_config_file": uses_file,
        "running": is_running, "restarted": restarted, "applied": applied,
    });
    if !is_running {
        return ToolResult::ok(format!("Saved. Instance `{}` is not running; the options apply on the next arcus_start.", name.as_str()), Some(base(false, false)));
    }
    if !arg_bool(args, "restart", false) {
        return ToolResult::ok(format!("Saved. Instance `{0}` is running and keeps its old options until it restarts. Ask the user whether to restart it now; \
            only if they agree, call arcus_config_set again with restart=true (this briefly stops the server).", name.as_str()), Some(base(false, false)));
    }
    match restart(&name) {
        Ok(msg) => ToolResult::ok(format!("Saved and applied: instance `{}` {msg}.", name.as_str()), Some(base(true, true))),
        Err(e) => {
            let mut st = base(false, false);
            st["saved"] = json!(true);
            ToolResult { text: format!("Saved, but not applied: {e}"), structured: Some(st), is_error: true }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::features::Edition;
    use std::cell::Cell;
    use std::collections::BTreeSet;

    fn home(tag: &str) -> Home {
        let h = Home::new(Some(std::env::temp_dir().join(format!("arcus-cfgtool-{tag}-{}", std::process::id())))).unwrap();
        let _ = std::fs::remove_dir_all(h.root.join("instances"));
        let c = InstanceConfig {
            name: "dev".into(), edition: Edition::Ee, version: "0.12.1".into(), features: BTreeSet::new(), build_key: "k".into(),
            port: 11211, memory_mb: 64, zk: None, service_code: None, sasl: None, repl: None, options: Default::default(),
        };
        c.save(&h.instance(&InstanceName::parse("dev").unwrap()).join("instance.toml")).unwrap();
        h
    }
    fn call(h: &Home, a: Value, running: bool, restarts: &Cell<u32>) -> ToolResult {
        config_set_with(h, &a, &|_| Ok(running), &|_| { restarts.set(restarts.get() + 1); Ok("restarted (pid 1)".into()) })
    }

    #[test]
    fn set_unset_roundtrip_writes_toml_and_conf() {
        let h = home("rt");
        let n = Cell::new(0);
        let r = call(&h, json!({"name": "dev", "set": {"threads": 8, "use_cas": false}}), false, &n);
        assert!(!r.is_error, "{}", r.text);
        let dir = h.instance(&InstanceName::parse("dev").unwrap());
        let conf = std::fs::read_to_string(dir.join("arcus.conf")).unwrap();
        assert!(conf.contains("threads=8") && conf.contains("use_cas=false"));
        assert_eq!(InstanceConfig::load(&dir.join("instance.toml")).unwrap().options["threads"], "8");
        let r = call(&h, json!({"name": "dev", "unset": ["threads"]}), false, &n);
        assert!(!r.is_error);
        assert!(!std::fs::read_to_string(dir.join("arcus.conf")).unwrap().contains("threads"));
        let g = ConfigGet.call(&Ctx::new(h.clone()), &json!({"name": "dev"}));
        let s = g.structured.unwrap();
        assert_eq!(s["options"]["use_cas"], "false");
        assert_eq!(s["options"]["port"], "11211");
        assert_eq!(s["uses_config_file"], true);
        assert!(s["conf_path"].as_str().unwrap().ends_with("arcus.conf"));
        assert_eq!(n.get(), 0);
    }

    #[test]
    fn running_without_restart_does_not_restart() {
        let h = home("norestart");
        let n = Cell::new(0);
        let r = call(&h, json!({"name": "dev", "set": {"threads": 2}}), true, &n);
        assert!(!r.is_error);
        assert!(r.text.contains("restart=true") && r.text.contains("Ask the user"));
        assert_eq!(n.get(), 0);
        assert_eq!(r.structured.unwrap()["applied"], false);
        let r = call(&h, json!({"name": "dev", "set": {"threads": 3}, "restart": true}), true, &n);
        assert!(!r.is_error);
        assert_eq!(n.get(), 1);
        assert_eq!(r.structured.unwrap()["restarted"], true);
    }

    #[test]
    fn restart_failure_reports_saved() {
        let h = home("rfail");
        let r = config_set_with(&h, &json!({"name": "dev", "set": {"threads": 2}, "restart": true}), &|_| Ok(true), &|_| Err("boom".into()));
        assert!(r.is_error);
        assert_eq!(r.structured.unwrap()["saved"], true);
    }

    #[test]
    fn stopped_instance_is_never_started() {
        let h = home("stopped");
        let n = Cell::new(0);
        let r = call(&h, json!({"name": "dev", "set": {"threads": 2}, "restart": true}), false, &n);
        assert!(!r.is_error && r.text.contains("next arcus_start"));
        assert_eq!(n.get(), 0);
    }

    #[test]
    fn invalid_input_saves_nothing() {
        let h = home("invalid");
        let n = Cell::new(0);
        for a in [json!({"name": "dev", "set": {"nope": 1}}), json!({"name": "dev", "set": {"zookeeper": "x"}}),
            json!({"name": "dev", "set": {"threads": "x"}}), json!({"name": "dev"}), json!({"name": "dev", "set": {"threads": 1}, "unset": ["threads"]}),
            json!({"name": "dev", "set": {"threads": [1]}}), json!({"name": "ghost", "set": {"threads": 1}})] {
            assert!(call(&h, a.clone(), false, &n).is_error, "{a}");
        }
        let dir = h.instance(&InstanceName::parse("dev").unwrap());
        assert!(InstanceConfig::load(&dir.join("instance.toml")).unwrap().options.is_empty());
        assert!(!dir.join("arcus.conf").exists());
    }

    #[test]
    fn port_and_memory_update_first_class_fields() {
        let h = home("pm");
        let n = Cell::new(0);
        assert!(!call(&h, json!({"name": "dev", "set": {"port": 11300, "memory_limit": "256"}}), false, &n).is_error);
        let c = InstanceConfig::load(&h.instance(&InstanceName::parse("dev").unwrap()).join("instance.toml")).unwrap();
        assert_eq!((c.port, c.memory_mb), (11300, 256));
        assert!(c.options.is_empty());
    }

    #[test]
    fn registered_with_machine_forwarding() {
        let specs: Vec<_> = registry().iter().map(|t| t.spec()).collect();
        for s in &specs { assert!(s.input_schema["properties"].get("machine").is_some(), "{}", s.name); }
        assert_eq!(specs.iter().map(|s| s.name).collect::<Vec<_>>(), ["arcus_config_get", "arcus_config_set"]);
    }
}
