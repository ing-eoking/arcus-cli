//! User-settable memcached startup options (`instance.toml` `options`), the generated `arcus.conf`,
//! and the CLI-flag fallback for servers without config-file support.
use super::features::{Edition, Feature};
use super::instance::InstanceConfig;
use std::collections::BTreeMap;
use std::path::Path;

/// Options arcus-cli sets itself; users cannot override them.
pub const MANAGED: [(&str, &str); 6] = [
    ("engine_path", "-E"), ("extension", "-X"), ("zookeeper", "-z"),
    ("require_sasl", "-S"), ("daemonize", "-d"), ("pid_file", "-P"),
];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind { Int, Float, Bool, Char, Size, Str, Protocol, Octal, Verbosity, ZkTimeout }

pub struct Spec {
    pub key: &'static str,
    /// CLI flag; empty if the option has no CLI form.
    pub flag: &'static str,
    pub kind: Kind,
    /// Default as documented (Bool: decides when the CLI flag is emitted).
    pub default: &'static str,
    pub help: &'static str,
}

pub const SPECS: &[Spec] = &[
    Spec { key: "use_cas", flag: "-C", kind: Kind::Bool, default: "true", help: "CAS operations (false: cas_unique fixed to 0)" },
    Spec { key: "prefix_delimiter", flag: "-D", kind: Kind::Char, default: ":", help: "key prefix delimiter, one character" },
    Spec { key: "maxcore", flag: "-r", kind: Kind::Bool, default: "false", help: "lift the core dump size limit" },
    Spec { key: "threads", flag: "-t", kind: Kind::Int, default: "4", help: "worker threads (match the CPU cores)" },
    Spec { key: "verbosity", flag: "-v", kind: Kind::Verbosity, default: "0", help: "log level 0 warning, 1 info, 2 debug, 3 detail" },
    Spec { key: "allow_detailed", flag: "-q", kind: Kind::Bool, default: "true", help: "allow `stats detail`" },
    Spec { key: "detail_enabled", flag: "", kind: Kind::Bool, default: "false", help: "collect per-prefix detail stats (config file only)" },
    Spec { key: "udpport", flag: "-U", kind: Kind::Int, default: "0", help: "UDP port, 0 disables" },
    Spec { key: "listen", flag: "-l", kind: Kind::Str, default: "0.0.0.0", help: "bind address" },
    Spec { key: "maxconns", flag: "-c", kind: Kind::Int, default: "1024", help: "max simultaneous connections" },
    Spec { key: "backlog", flag: "-b", kind: Kind::Int, default: "1024", help: "listen backlog" },
    Spec { key: "reqs_per_event", flag: "-R", kind: Kind::Int, default: "20", help: "max requests per connection per event" },
    Spec { key: "protocol", flag: "-B", kind: Kind::Protocol, default: "auto", help: "auto, ascii or binary" },
    Spec { key: "socketpath", flag: "-s", kind: Kind::Str, default: "", help: "UNIX socket path" },
    Spec { key: "access", flag: "-a", kind: Kind::Octal, default: "0700", help: "UNIX socket permissions, octal" },
    Spec { key: "item_size_max", flag: "-I", kind: Kind::Size, default: "1M", help: "max item size, 20K..128M (K/M units)" },
    Spec { key: "eviction", flag: "-M", kind: Kind::Bool, default: "true", help: "evict items when memory is full" },
    Spec { key: "factor", flag: "-f", kind: Kind::Float, default: "1.25", help: "slab chunk growth factor (> 1)" },
    Spec { key: "chunk_size", flag: "-n", kind: Kind::Int, default: "48", help: "minimum chunk size in bytes" },
    Spec { key: "preallocate", flag: "-L", kind: Kind::Bool, default: "false", help: "use large memory pages" },
    Spec { key: "lock_memory", flag: "-k", kind: Kind::Bool, default: "false", help: "lock all memory pages (no swap)" },
    Spec { key: "engine_config", flag: "-e", kind: Kind::Str, default: "", help: "engine settings `name=value;name=value`" },
    Spec { key: "zk_timeout", flag: "-o", kind: Kind::ZkTimeout, default: "30", help: "ZooKeeper session timeout in seconds, 10..2000" },
    Spec { key: "username", flag: "-u", kind: Kind::Str, default: "", help: "run as this user (required for root)" },
    Spec { key: "sticky_limit", flag: "-g", kind: Kind::Int, default: "0", help: "sticky item memory limit in MB (sticky builds only)" },
];

fn spec(key: &str) -> Option<&'static Spec> { SPECS.iter().find(|s| s.key == key) }

/// Keys settable through `options`, plus the first-class `port` and `memory_limit`.
pub fn valid_keys() -> Vec<&'static str> {
    let mut k = vec!["port", "memory_limit"];
    k.extend(SPECS.iter().map(|s| s.key));
    k
}

/// Leniently reads `major.minor[.patch]` with optional suffixes (`1.16`, `1.16.0-rc1`, `1.16.1-E`).
fn version_triple(v: &str) -> Option<(u64, u64, u64)> {
    let lead = |p: &str| -> Option<u64> {
        let d: String = p.chars().take_while(char::is_ascii_digit).collect();
        d.parse().ok()
    };
    let mut it = v.split('.');
    let major = lead(it.next()?)?;
    let minor = lead(it.next()?)?;
    let patch = it.next().and_then(lead).unwrap_or(0);
    Some((major, minor, patch))
}

/// Config files are supported by public >= 1.16.0 and every EE release.
pub fn uses_config_file(cfg: &InstanceConfig) -> bool {
    match cfg.edition {
        Edition::Ee => true,
        Edition::Public => version_triple(&cfg.version).is_some_and(|v| v >= (1, 16, 0)),
    }
}

fn parse_size(s: &str) -> Option<u64> {
    let (digits, mult) = match s.chars().last()? {
        'k' | 'K' => (&s[..s.len() - 1], 1u64 << 10),
        'm' | 'M' => (&s[..s.len() - 1], 1u64 << 20),
        _ => (s, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    digits.parse::<u64>().ok()?.checked_mul(mult)
}

/// Checks `value` against the option's type and returns it normalized.
fn check_value(s: &Spec, value: &str) -> Result<String, String> {
    let v = value.trim();
    let bad = |what: &str| Err(format!("`{}`: `{value}` is not valid, expected {what}", s.key));
    match s.kind {
        Kind::Int => match v.parse::<u32>() {
            Ok(n) if s.key == "udpport" && n > 65535 => bad("a port 0..65535"),
            Ok(n) if s.key == "threads" && n == 0 => bad("an integer >= 1"),
            Ok(n) => Ok(n.to_string()),
            Err(_) => bad("a non-negative integer"),
        },
        Kind::Float => match v.parse::<f64>() {
            Ok(f) if f.is_finite() && f > 1.0 => Ok(v.to_string()),
            _ => bad("a number greater than 1"),
        },
        Kind::Bool => match v { "true" | "false" => Ok(v.to_string()), _ => bad("true or false") },
        Kind::Char => if v.chars().count() == 1 && !v.contains(['=', '#']) { Ok(v.to_string()) }
            else { bad("a single character (not = or #)") },
        Kind::Size => match parse_size(v) {
            Some(b) if (20 << 10..=128 << 20).contains(&b) => Ok(v.to_string()),
            Some(_) => bad("a size between 20K and 128M"),
            None => bad("a size such as 1M, 20K or a byte count"),
        },
        Kind::Str => {
            let sep = s.key != "engine_config" && v.contains(['#', ';']);
            if v.is_empty() || v.len() > 1000 || sep || v.chars().any(char::is_control) {
                bad("a non-empty single-line string of at most 1000 characters (no # or ;)")
            } else { Ok(v.to_string()) }
        }
        Kind::Protocol => match v { "auto" | "ascii" | "binary" => Ok(v.to_string()), _ => bad("auto, ascii or binary") },
        Kind::Octal => if (1..=4).contains(&v.len()) && v.bytes().all(|b| (b'0'..=b'7').contains(&b)) { Ok(v.to_string()) }
            else { bad("an octal mask such as 0700") },
        Kind::Verbosity => match v.parse::<u8>() { Ok(n) if n <= 3 => Ok(n.to_string()), _ => bad("0, 1, 2 or 3") },
        Kind::ZkTimeout => match v.parse::<u32>() { Ok(n) if (10..=2000).contains(&n) => Ok(n.to_string()), _ => bad("seconds 10..2000") },
    }
}

fn unknown_key(key: &str) -> String {
    if let Some((_, flag)) = MANAGED.iter().find(|(k, _)| *k == key) {
        return format!("`{key}` ({flag}) is managed by arcus-cli and cannot be set; valid keys: {}", valid_keys().join(", "));
    }
    format!("unknown option `{key}`; valid keys: {}", valid_keys().join(", "))
}

/// Validates one option for this instance and returns the normalized value.
pub fn validate(cfg: &InstanceConfig, key: &str, value: &str) -> Result<String, String> {
    match key {
        "port" => value.trim().parse::<u16>().ok().filter(|p| *p > 0).map(|p| p.to_string())
            .ok_or_else(|| format!("`port`: `{value}` is not valid, expected 1..65535")),
        "memory_limit" => value.trim().parse::<u32>().ok().filter(|m| *m > 0).map(|m| m.to_string())
            .ok_or_else(|| format!("`memory_limit`: `{value}` is not valid, expected megabytes >= 1")),
        _ => {
            let s = spec(key).ok_or_else(|| unknown_key(key))?;
            if s.kind == Kind::Str && value.len() > 1000 { return Err(format!("`{key}` is longer than 1000 characters")); }
            if key == "sticky_limit" && !cfg.features.contains(&Feature::Sticky) {
                return Err("`sticky_limit` needs a build with the sticky feature".into());
            }
            if s.flag.is_empty() && !uses_config_file(cfg) {
                return Err(format!("`{key}` can only be set through a config file, which version {} does not support (public >= 1.16.0)", cfg.version));
            }
            check_value(s, value)
        }
    }
}

/// Applies `set`/`unset` to `cfg` after validating everything; `cfg` is untouched on error.
pub fn apply(cfg: &mut InstanceConfig, set: &BTreeMap<String, String>, unset: &[String]) -> Result<(), String> {
    let mut next = cfg.clone();
    for k in unset {
        if k == "port" || k == "memory_limit" { return Err(format!("`{k}` cannot be unset; set a new value instead")); }
        if spec(k).is_none() { return Err(unknown_key(k)); }
        next.options.remove(k);
    }
    for (k, v) in set {
        let v = validate(&next, k, v)?;
        match k.as_str() {
            "port" => next.port = v.parse().map_err(|_| "bad port".to_string())?,
            "memory_limit" => next.memory_mb = v.parse().map_err(|_| "bad memory_limit".to_string())?,
            _ => { next.options.insert(k.clone(), v); }
        }
    }
    if let Some(st) = next.options.get("sticky_limit").and_then(|v| v.parse::<u32>().ok())
        && st > next.memory_mb {
        return Err(format!("`sticky_limit` ({st} MB) cannot exceed memory_limit ({} MB)", next.memory_mb));
    }
    *cfg = next;
    Ok(())
}

/// User options as seen by the server (stored options plus port and memory_limit).
pub fn effective(cfg: &InstanceConfig) -> BTreeMap<String, String> {
    let mut m = cfg.options.clone();
    m.insert("port".into(), cfg.port.to_string());
    m.insert("memory_limit".into(), cfg.memory_mb.to_string());
    m
}

/// Options arcus-cli passes itself, as `key -> flag/description`.
pub fn managed(cfg: &InstanceConfig) -> BTreeMap<String, String> {
    let mut m: BTreeMap<String, String> = BTreeMap::new();
    m.insert("engine_path".into(), "<build>/lib/default_engine.so (-E)".into());
    m.insert("extension".into(), "<build>/lib/userlog_logger.so (-X)".into());
    if let Some(z) = &cfg.zk { m.insert("zookeeper".into(), format!("{} (-z)", z.ensemble)); }
    if cfg.sasl.is_some() { m.insert("require_sasl".into(), "true (-S)".into()); }
    m
}

pub fn conf_path(instance_dir: &Path) -> std::path::PathBuf { instance_dir.join("arcus.conf") }

/// `arcus.conf` content: header plus `key=value` per stored option in key order.
pub fn render_conf(cfg: &InstanceConfig) -> String {
    let mut out = String::from("# Generated by arcus-cli; do not edit by hand.\n# Change options with arcus_config_set (edits here are overwritten).\n");
    for (k, v) in &cfg.options {
        // engine_config holds `;` (a separator in the file parser), so it is passed as -e instead.
        if k == "engine_config" { continue; }
        let v = match (k.as_str(), v.as_str()) {
            ("maxcore", "true") => "1".to_string(), ("maxcore", _) => "0".to_string(),
            ("sticky_limit", v) => format!("{v}m"), /* a bare size in the file means bytes */
            (_, v) => v.to_string(),
        };
        out.push_str(&format!("{k}={v}\n"));
    }
    out
}

/// Writes `arcus.conf` when the server supports it; returns whether the file form is used.
pub fn write_conf(cfg: &InstanceConfig, instance_dir: &Path) -> std::io::Result<bool> {
    if !uses_config_file(cfg) { return Ok(false); }
    std::fs::create_dir_all(instance_dir)?;
    std::fs::write(conf_path(instance_dir), render_conf(cfg))?;
    Ok(true)
}

/// `-e <engine_config>` when set; used with the file form too.
pub fn engine_config_args(cfg: &InstanceConfig) -> Vec<String> {
    cfg.options.get("engine_config").map(|v| vec!["-e".to_string(), v.clone()]).unwrap_or_default()
}

/// CLI flags for the stored options (fallback for servers without config files).
pub fn cli_args(cfg: &InstanceConfig) -> Vec<String> {
    let mut a = Vec::new();
    for s in SPECS {
        let Some(v) = cfg.options.get(s.key) else { continue };
        if s.flag.is_empty() { continue; }
        match s.kind {
            Kind::Bool => if v != s.default { a.push(s.flag.to_string()); },
            Kind::Verbosity => { let n: usize = v.parse().unwrap_or(0); if n > 0 { a.push(format!("-{}", "v".repeat(n))); } }
            _ => { a.push(s.flag.to_string()); a.push(v.clone()); }
        }
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::instance::{SaslConfig, ZkTarget};
    use std::collections::BTreeSet;

    fn cfg(edition: Edition, version: &str) -> InstanceConfig {
        InstanceConfig {
            name: "dev".into(), edition, version: version.into(), features: BTreeSet::new(),
            build_key: "k".into(), port: 11211, memory_mb: 64, zk: None, service_code: None, sasl: None, repl: None,
            options: BTreeMap::new(),
        }
    }
    fn set(c: &mut InstanceConfig, kv: &[(&str, &str)]) -> Result<(), String> {
        apply(c, &kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), &[])
    }

    #[test]
    fn version_gating() {
        assert!(!uses_config_file(&cfg(Edition::Public, "1.15.0")));
        assert!(uses_config_file(&cfg(Edition::Public, "1.16.0")));
        assert!(uses_config_file(&cfg(Edition::Public, "1.20.1")));
        assert!(!uses_config_file(&cfg(Edition::Public, "0.9.9")));
        assert!(uses_config_file(&cfg(Edition::Ee, "0.12.1")));
    }

    #[test]
    fn conf_has_header_and_stable_order() {
        let mut c = cfg(Edition::Ee, "0.12.1");
        set(&mut c, &[("threads", "8"), ("use_cas", "false"), ("maxcore", "true"), ("verbosity", "2")]).unwrap();
        let text = render_conf(&c);
        assert!(text.starts_with("# Generated by arcus-cli"));
        assert!(text.contains("arcus_config_set"));
        let body: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(body, ["maxcore=1", "threads=8", "use_cas=false", "verbosity=2"]);
        assert_eq!(render_conf(&c), text);
    }

    #[test]
    fn cli_mapping() {
        let mut c = cfg(Edition::Public, "1.15.0");
        set(&mut c, &[("use_cas", "false"), ("allow_detailed", "true"), ("eviction", "false"), ("maxcore", "true"),
            ("preallocate", "false"), ("verbosity", "3"), ("threads", "8"), ("engine_config", "max_list_size=100")]).unwrap();
        assert_eq!(cli_args(&c), ["-C", "-r", "-t", "8", "-vvv", "-M", "-e", "max_list_size=100"].map(String::from));
        set(&mut c, &[("verbosity", "0")]).unwrap();
        assert!(!cli_args(&c).iter().any(|a| a.starts_with("-v")));
    }

    #[test]
    fn conf_sticky_in_megabytes_and_engine_config_not_in_file() {
        let mut c = cfg(Edition::Ee, "0.12.1");
        c.features.insert(Feature::Sticky);
        set(&mut c, &[("sticky_limit", "5"), ("engine_config", "max_list_size=100;max_set_size=10")]).unwrap();
        let t = render_conf(&c);
        assert!(t.contains("sticky_limit=5m") && !t.contains("engine_config"), "{t}");
        assert_eq!(engine_config_args(&c), ["-e", "max_list_size=100;max_set_size=10"].map(String::from));
    }

    #[test]
    fn string_values_reject_separators_and_long() {
        let mut c = cfg(Edition::Ee, "0.12.1");
        for k in ["listen", "username", "socketpath"] {
            assert!(set(&mut c, &[(k, "a;b")]).is_err() && set(&mut c, &[(k, "a#b")]).is_err(), "{k}");
        }
        assert!(set(&mut c, &[("socketpath", &"x".repeat(1001))]).is_err());
        assert!(set(&mut c, &[("engine_config", &"x".repeat(1001))]).is_err());
    }

    #[test]
    fn sticky_cannot_exceed_memory() {
        let mut c = cfg(Edition::Ee, "0.12.1");
        c.features.insert(Feature::Sticky);
        assert!(set(&mut c, &[("sticky_limit", "65")]).is_err());
        set(&mut c, &[("sticky_limit", "60")]).unwrap();
        assert!(set(&mut c, &[("memory_limit", "32")]).is_err());
        assert_eq!(c.memory_mb, 64);
        set(&mut c, &[("memory_limit", "32"), ("sticky_limit", "10")]).unwrap();
    }

    #[test]
    fn lenient_versions() {
        assert!(uses_config_file(&cfg(Edition::Public, "1.16")));
        assert!(uses_config_file(&cfg(Edition::Public, "1.16.0-rc1")));
        assert!(uses_config_file(&cfg(Edition::Public, "1.16.1-E")));
        assert!(!uses_config_file(&cfg(Edition::Public, "1.15.9-rc1")));
    }

    #[test]
    fn detail_enabled_needs_config_file() {
        let mut old = cfg(Edition::Public, "1.15.0");
        assert!(set(&mut old, &[("detail_enabled", "true")]).unwrap_err().contains("config file"));
        let mut new = cfg(Edition::Public, "1.16.0");
        set(&mut new, &[("detail_enabled", "true")]).unwrap();
    }

    #[test]
    fn validation_errors() {
        let mut c = cfg(Edition::Ee, "0.12.1");
        let e = set(&mut c, &[("bogus", "1")]).unwrap_err();
        assert!(e.contains("unknown option") && e.contains("threads") && e.contains("port"), "{e}");
        for k in ["engine_path", "extension", "zookeeper", "require_sasl", "daemonize", "pid_file"] {
            assert!(set(&mut c, &[(k, "x")]).unwrap_err().contains("managed by arcus-cli"), "{k}");
        }
        for (k, v) in [("threads", "x"), ("threads", "0"), ("factor", "1"), ("factor", "a"), ("use_cas", "yes"),
            ("prefix_delimiter", "ab"), ("item_size_max", "1G"), ("item_size_max", "10K"), ("item_size_max", "129M"),
            ("protocol", "udp"), ("access", "0800"), ("verbosity", "4"), ("zk_timeout", "9"), ("zk_timeout", "2001"),
            ("udpport", "70000"), ("listen", "a\nb"), ("sticky_limit", "5"), ("port", "0"), ("memory_limit", "0")] {
            assert!(set(&mut c, &[(k, v)]).is_err(), "{k}={v}");
        }
        assert!(c.options.is_empty());
        set(&mut c, &[("item_size_max", "20K"), ("item_size_max", "128M"), ("access", "0700"), ("zk_timeout", "2000"), ("factor", "1.5"), ("protocol", "ascii")]).unwrap();
    }

    #[test]
    fn sticky_needs_feature() {
        let mut c = cfg(Edition::Ee, "0.12.1");
        c.features.insert(Feature::Sticky);
        set(&mut c, &[("sticky_limit", "5")]).unwrap();
        assert_eq!(cli_args(&c), ["-g", "5"].map(String::from));
    }

    #[test]
    fn set_is_all_or_nothing_and_port_memory_are_first_class() {
        let mut c = cfg(Edition::Ee, "0.12.1");
        assert!(set(&mut c, &[("threads", "8"), ("backlog", "x")]).is_err());
        assert!(c.options.is_empty());
        set(&mut c, &[("port", "11300"), ("memory_limit", "128"), ("threads", "8")]).unwrap();
        assert_eq!((c.port, c.memory_mb), (11300, 128));
        assert_eq!(c.options.keys().collect::<Vec<_>>(), ["threads"]);
        let eff = effective(&c);
        assert_eq!(eff["port"], "11300");
        assert!(apply(&mut c, &BTreeMap::new(), &["port".into()]).is_err());
        assert!(apply(&mut c, &BTreeMap::new(), &["nope".into()]).is_err());
        apply(&mut c, &BTreeMap::new(), &["threads".into()]).unwrap();
        assert!(c.options.is_empty());
    }

    #[test]
    fn managed_lists_zk_and_sasl() {
        let mut c = cfg(Edition::Ee, "0.12.1");
        assert!(!managed(&c).contains_key("zookeeper"));
        c.zk = Some(ZkTarget { ensemble: "h:2181".into(), local: false });
        c.sasl = Some(SaslConfig { acl_group: "g".into(), user: None });
        let m = managed(&c);
        assert!(m["zookeeper"].contains("h:2181") && m.contains_key("require_sasl"));
    }

    #[test]
    fn write_conf_only_when_supported() {
        let dir = std::env::temp_dir().join(format!("arcus-opt-{}", std::process::id()));
        let mut c = cfg(Edition::Public, "1.15.0");
        assert!(!write_conf(&c, &dir).unwrap());
        assert!(!conf_path(&dir).exists());
        c.version = "1.16.0".into();
        set(&mut c, &[("threads", "2")]).unwrap();
        assert!(write_conf(&c, &dir).unwrap());
        assert!(std::fs::read_to_string(conf_path(&dir)).unwrap().contains("threads=2"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
