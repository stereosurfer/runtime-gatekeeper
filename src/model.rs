use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

fn default_true() -> bool {
    true
}
fn valid_group_name(group: &str) -> bool {
    !group.is_empty()
        && group
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub port: u16,
    pub state_dir: PathBuf,
    pub safety_margin_bytes: u64,
    #[serde(default = "default_true")]
    pub block_on_memory_pressure: bool,
    #[serde(default)]
    pub group_isolation_rules: Vec<GroupIsolationRule>,
    pub services: BTreeMap<String, Service>,
}
/// Threshold-based symmetric isolation between distinct exclusive groups.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GroupIsolationRule {
    pub when_group: String,
    pub min_memory_bytes: u64,
    pub blocks_groups: Vec<String>,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub mode: Mode,
    #[serde(default)]
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub match_executable: Option<PathBuf>,
    #[serde(default)]
    pub match_args: Vec<String>,
    pub port: Option<u16>,
    #[serde(default)]
    pub memory_bytes: Option<u64>,
    #[serde(default)]
    pub http_health_path: Option<String>,
    pub queue_source: Option<QueueSource>,
    #[serde(default)]
    pub exclusive_group: Option<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub disposable: bool,
    #[serde(default)]
    pub allowed_actions: BTreeSet<String>,
    #[serde(default = "timeout")]
    pub startup_timeout_ms: u64,
}
/// A trusted operator declares a read-only HTTP resource on the registered port.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueSource {
    pub path: String,
    pub format: QueueFormat,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueFormat {
    Counts,
    ComfyQueue,
}

impl QueueSource {
    fn valid_path(&self) -> bool {
        let Some(path) = self.path.strip_prefix('/') else {
            return false;
        };
        if path.is_empty() {
            return true;
        }
        self.path.len() <= 256
            && path
                .strip_suffix('/')
                .unwrap_or(path)
                .split('/')
                .all(|part| {
                    !part.is_empty()
                        && part != "."
                        && part != ".."
                        && part.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')
                        })
                })
    }
}
fn timeout() -> u64 {
    5000
}
#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Managed,
    Discovered,
}
impl Config {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.port != 0, "port cannot be zero");
        let mut ports = BTreeSet::from([self.port]);
        for (id, s) in &self.services {
            ensure!(
                !id.is_empty()
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)),
                "invalid service id"
            );
            if let Some(p) = s.port {
                ensure!(p != 0 && ports.insert(p), "duplicate/invalid port: {p}");
            }
            ensure!(
                (100..=60000).contains(&s.startup_timeout_ms),
                "startup timeout out of range"
            );
            ensure!(
                s.allowed_actions
                    .iter()
                    .all(|a| ["start", "stop", "restart"].contains(&a.as_str())),
                "unknown action"
            );
            if s.mode == Mode::Managed {
                ensure!(
                    !s.command.is_empty(),
                    "managed service {id} requires command"
                );
                ensure!(
                    s.command[0] == "@self" || PathBuf::from(&s.command[0]).is_absolute(),
                    "command must be absolute or @self"
                );
            } else if !s.command.is_empty() || !s.allowed_actions.is_empty() || s.disposable {
                bail!("discovered service {id} is read-only");
            }
            if let Some(p) = &s.cwd {
                ensure!(
                    p.is_absolute() && p.is_dir(),
                    "cwd must be an existing absolute directory"
                );
            }
            if let Some(p) = &s.match_executable {
                ensure!(p.is_absolute(), "match_executable must be absolute");
            }
            if let Some(path) = &s.http_health_path {
                ensure!(
                    s.port.is_some()
                        && path.starts_with('/')
                        && !path.chars().any(char::is_whitespace),
                    "http_health_path requires a port and a single HTTP path"
                );
            }
            if let Some(source) = &s.queue_source {
                ensure!(
                    s.port.is_some() && source.valid_path(),
                    "queue_source for {id} requires a registered port and an absolute local path"
                );
            }
            if let Some(group) = &s.exclusive_group {
                ensure!(valid_group_name(group), "invalid exclusive_group for {id}");
            }
            for dependency in &s.requires {
                ensure!(
                    dependency != id && self.services.contains_key(dependency),
                    "invalid dependency {dependency} for {id}"
                );
            }
        }
        let defined_groups: BTreeSet<&str> = self
            .services
            .values()
            .filter_map(|s| s.exclusive_group.as_deref())
            .collect();
        let mut seen_pairs: BTreeSet<(&str, &str)> = BTreeSet::new();
        for rule in &self.group_isolation_rules {
            ensure!(
                valid_group_name(&rule.when_group)
                    && defined_groups.contains(rule.when_group.as_str()),
                "invalid or undefined when_group in group_isolation_rules: {}",
                rule.when_group
            );
            ensure!(
                rule.min_memory_bytes > 0,
                "min_memory_bytes must be greater than zero for group {}",
                rule.when_group
            );
            ensure!(
                !rule.blocks_groups.is_empty(),
                "blocks_groups cannot be empty for group {}",
                rule.when_group
            );
            for target in &rule.blocks_groups {
                ensure!(
                    valid_group_name(target)
                        && target != &rule.when_group
                        && defined_groups.contains(target.as_str()),
                    "invalid, self-referential, or undefined target group {target} in group_isolation_rules for {}",
                    rule.when_group
                );
                ensure!(
                    seen_pairs.insert((rule.when_group.as_str(), target.as_str())),
                    "duplicate group_isolation_rules pair ({}, {target})",
                    rule.when_group
                );
            }
        }
        for id in self.services.keys() {
            self.expand_requires(std::slice::from_ref(id))?;
        }
        Ok(())
    }

    pub fn expand_requires(&self, requested: &[String]) -> Result<Vec<String>> {
        fn visit(
            id: &str,
            config: &Config,
            visiting: &mut BTreeSet<String>,
            complete: &mut BTreeSet<String>,
        ) -> Result<()> {
            ensure!(
                config.services.contains_key(id),
                "unknown required service: {id}"
            );
            if complete.contains(id) {
                return Ok(());
            }
            ensure!(
                visiting.insert(id.to_owned()),
                "service dependency cycle at {id}"
            );
            for next in &config.services[id].requires {
                visit(next, config, visiting, complete)?;
            }
            visiting.remove(id);
            complete.insert(id.to_owned());
            Ok(())
        }
        let mut visiting = BTreeSet::new();
        let mut complete = BTreeSet::new();
        for id in requested {
            visit(id, self, &mut visiting, &mut complete)?;
        }
        Ok(complete.into_iter().collect())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub job_id: String,
    pub agent: String,
    pub requires: Vec<String>,
    /// Additional job memory, beyond the incremental service startup estimates.
    #[serde(default)]
    pub memory_bytes: Option<u64>,
    /// Whether stopped managed services may be auto-started (default true for backward compatibility).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_start: Option<bool>,
}
pub fn holds_lease_status(status: &str) -> bool {
    matches!(status, "READY" | "INTERRUPTED")
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub runtime_id: String,
    pub request: Request,
    pub status: String,
    pub result: serde_json::Value,
}

impl Job {
    pub fn holds_lease(&self) -> bool {
        holds_lease_status(&self.status)
    }
}
#[derive(Default, Serialize, Deserialize)]
pub struct State {
    pub jobs: BTreeMap<String, Job>,
}
#[derive(Clone, Serialize)]
pub struct Process {
    pub pid: u32,
    pub parent: Option<u32>,
    pub start_time: u64,
    pub name: String,
    pub executable: Option<PathBuf>,
    #[serde(skip)]
    pub args: Vec<String>,
    pub ram_bytes: u64,
    pub memory_basis: String,
    pub cpu_percent: f32,
    pub service: Option<String>,
    pub class: String,
}
#[derive(Serialize)]
pub struct MemoryGate {
    pub status: &'static str,
    pub required: u64,
    pub available: u64,
    pub shortfall: u64,
}
pub fn memory_gate(
    required: u64,
    observed_available: u64,
    margin: u64,
    outstanding: u64,
) -> MemoryGate {
    let available = observed_available
        .saturating_sub(margin)
        .saturating_sub(outstanding);
    MemoryGate {
        status: if required <= available {
            "READY"
        } else {
            "BLOCKED_RESOURCE"
        },
        required,
        available,
        shortfall: required.saturating_sub(available),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deterministic_gate_boundaries() {
        assert_eq!(memory_gate(60, 100, 20, 20).status, "READY");
        let g = memory_gate(61, 100, 20, 20);
        assert_eq!(
            (g.status, g.available, g.shortfall),
            ("BLOCKED_RESOURCE", 60, 1)
        );
        assert_eq!(memory_gate(1, 1, 20, u64::MAX).shortfall, 1);
    }
    #[test]
    fn reject_discovered_control() {
        let c: Config = serde_saphyr::from_str("port: 47831\nstate_dir: .runtime\nsafety_margin_bytes: 0\nservices:\n  external:\n    mode: discovered\n    command: [/bin/sleep, '10']\n").unwrap();
        assert!(c.validate().is_err());
    }
    #[test]
    fn holds_lease_status_matches_active_states() {
        assert!(holds_lease_status("READY"));
        assert!(holds_lease_status("INTERRUPTED"));
        for other in ["RELEASED", "BLOCKED_RESOURCE", "BLOCKED_SERVICE", ""] {
            assert!(!holds_lease_status(other), "{other}");
        }
    }
    #[test]
    fn memory_pressure_flag_and_group_isolation_rules_validation() {
        let base = "port: 47831\nstate_dir: .runtime\nsafety_margin_bytes: 0\nservices:\n  heavy:\n    mode: managed\n    command: ['@self', fixture, '47991']\n    exclusive_group: grp-heavy\n  light:\n    mode: managed\n    command: ['@self', fixture, '47992']\n    exclusive_group: grp-light\n";
        let defaulted: Config = serde_saphyr::from_str(base).unwrap();
        defaulted.validate().unwrap();
        assert!(defaulted.block_on_memory_pressure);
        assert!(defaulted.group_isolation_rules.is_empty());

        let valid_yaml = format!(
            "{base}block_on_memory_pressure: false\ngroup_isolation_rules:\n  - when_group: grp-heavy\n    min_memory_bytes: 1024\n    blocks_groups: [grp-light]\n"
        );
        let valid: Config = serde_saphyr::from_str(&valid_yaml).unwrap();
        valid.validate().unwrap();
        assert!(!valid.block_on_memory_pressure);
        assert_eq!(valid.group_isolation_rules.len(), 1);

        let invalid_cases = [
            // min_memory_bytes == 0
            "group_isolation_rules:\n  - when_group: grp-heavy\n    min_memory_bytes: 0\n    blocks_groups: [grp-light]\n",
            // empty blocks_groups
            "group_isolation_rules:\n  - when_group: grp-heavy\n    min_memory_bytes: 1024\n    blocks_groups: []\n",
            // self-blocking
            "group_isolation_rules:\n  - when_group: grp-heavy\n    min_memory_bytes: 1024\n    blocks_groups: [grp-heavy]\n",
            // undefined when_group
            "group_isolation_rules:\n  - when_group: missing\n    min_memory_bytes: 1024\n    blocks_groups: [grp-light]\n",
            // undefined target group
            "group_isolation_rules:\n  - when_group: grp-heavy\n    min_memory_bytes: 1024\n    blocks_groups: [missing]\n",
            // valid-syntax but undefined when_group
            "group_isolation_rules:\n  - when_group: other-group\n    min_memory_bytes: 1024\n    blocks_groups: [grp-light]\n",
            // duplicate target group within one rule
            "group_isolation_rules:\n  - when_group: grp-heavy\n    min_memory_bytes: 1024\n    blocks_groups: [grp-light, grp-light]\n",
            // duplicate (when_group, target) pair across multiple rules
            "group_isolation_rules:\n  - when_group: grp-heavy\n    min_memory_bytes: 1024\n    blocks_groups: [grp-light]\n  - when_group: grp-heavy\n    min_memory_bytes: 2048\n    blocks_groups: [grp-light]\n",
            // invalid group name chars
            "group_isolation_rules:\n  - when_group: 'bad/group'\n    min_memory_bytes: 1024\n    blocks_groups: [grp-light]\n",
        ];
        for case in invalid_cases {
            let cfg: Config = serde_saphyr::from_str(&format!("{base}{case}")).unwrap();
            assert!(cfg.validate().is_err(), "expected invalid: {case}");
        }
        let unknown_field = format!(
            "{base}group_isolation_rules:\n  - when_group: grp-heavy\n    min_memory_bytes: 1024\n    blocks_groups: [grp-light]\n    extra: true\n"
        );
        assert!(serde_saphyr::from_str::<Config>(&unknown_field).is_err());
    }
}

#[cfg(test)]
#[test]
fn queue_sources_are_static_local_gets_on_the_registered_port() {
    let validate = |port: Option<u16>, source: serde_json::Value| -> Result<()> {
        let input = serde_json::json!({"port":4200,"state_dir":"test","safety_margin_bytes":0,
            "services":{"demo":{"mode":"discovered","port":port,"queue_source":source}}});
        serde_json::from_value::<Config>(input)?.validate()
    };
    let src = |p: &str| serde_json::json!({"path":p,"format":"counts"});
    for valid in ["/", "/queue", "/v1/metrics.json", "/v2/queue/"] {
        validate(Some(4201), src(valid)).unwrap();
    }
    for path in [
        "",
        "queue",
        "https://remote/queue",
        "//remote/queue",
        "/one/../two",
        "/%2e%2e/test",
        "/v1?token=x",
        "/a#b",
        "/v1\\queue",
        "/bad\r\nHeader",
        "/v1//queue",
        "//",
    ] {
        assert!(validate(Some(4201), src(path)).is_err(), "{path:?}");
    }
    assert!(validate(None, src("/queue")).is_err());
    for extra in [
        serde_json::json!({"path":"/queue","format":"raw"}),
        serde_json::json!({"path":"/queue","format":"counts","method":"POST"}),
        serde_json::json!({"path":"/queue","format":"counts","url":"http://localhost:9000"}),
    ] {
        assert!(validate(Some(4201), extra).is_err());
    }
}
