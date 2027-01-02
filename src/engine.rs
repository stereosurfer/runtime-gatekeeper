use crate::model::*;
use crate::platform::{
    admission_available_memory, listening_pids, measured_memory, process_memory_basis,
};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use sysinfo::{Pid, System};

fn executable_matches(
    configured: &Path,
    configured_canon: Option<&Path>,
    actual: Option<&Path>,
) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    actual == configured || configured_canon == Some(actual)
}

/// An unreaped child keeps its PID, so waitpid alone decides when it is gone.
/// Dropping a `Child` does not reap it; drop only after `try_wait` collects it.
struct Owned {
    child: Child,
}
pub struct Engine {
    pub config: Config,
    pub state: State,
    system: System,
    owned: BTreeMap<String, Owned>,
    _lock: File,
    storage_failed: Cell<bool>,
    #[cfg(test)]
    pressure_override: Option<Option<&'static str>>,
}
pub fn port_open(port: u16) -> bool {
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(100),
    )
    .is_ok()
}
fn http_ready(port: u16, path: &str) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(250)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    if write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .is_err()
    {
        return false;
    }
    let mut response = [0u8; 64];
    let Ok(n) = stream.read(&mut response) else {
        return false;
    };
    response[..n].starts_with(b"HTTP/1.1 2") || response[..n].starts_with(b"HTTP/1.0 2")
}

impl Engine {
    pub fn new(config: Config) -> Result<Self> {
        config.validate()?;
        fs::create_dir_all(&config.state_dir)?;
        fs::set_permissions(&config.state_dir, fs::Permissions::from_mode(0o700))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(config.state_dir.join("daemon.lock"))?;
        lock.try_lock_exclusive()
            .context("another daemon owns this state directory")?;
        let path = config.state_dir.join("state.json");
        let state: State = if path.exists() {
            serde_json::from_slice(&fs::read(path)?)
                .context("invalid state; refusing to discard leases")?
        } else {
            State::default()
        };
        let mut e = Self {
            config,
            state,
            system: System::new_all(),
            owned: BTreeMap::new(),
            _lock: lock,
            storage_failed: Cell::new(false),
            #[cfg(test)]
            pressure_override: None,
        };
        // No persisted PID is adopted as controllable. Retain leases for explicit release.
        for job in e.state.jobs.values_mut() {
            if job.status == "READY" {
                job.status = "INTERRUPTED".into();
                job.result = json!({"status":"INTERRUPTED","reason":"daemon restarted; verify external services and release old lease"});
            }
        }
        e.persist("daemon_started", json!({}))?;
        Ok(e)
    }
    fn persist(&self, event: &str, detail: Value) -> Result<()> {
        let result = self.persist_inner(event, detail);
        if result.is_err() {
            self.storage_failed.set(true);
        }
        result
    }
    fn persist_inner(&self, event: &str, detail: Value) -> Result<()> {
        let tmp = self.config.state_dir.join("state.json.tmp");
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(&self.state)?)?;
        f.sync_all()?;
        fs::rename(tmp, self.config.state_dir.join("state.json"))?;
        let mut events = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.config.state_dir.join("events.jsonl"))?;
        writeln!(
            events,
            "{}",
            json!({"at":SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),"event":event,"detail":detail})
        )?;
        events.sync_all()?;
        Ok(())
    }
    fn refresh(&mut self) {
        self.system.refresh_all();
        // The process table loses an exiting child before waitpid can collect
        // it; letting go of the handle there would leave a zombie.
        self.owned
            .retain(|_, o| matches!(o.child.try_wait(), Ok(None)));
    }
    /// True once the owned root is reaped (or no longer ours to reap).
    fn root_reaped(&mut self, id: &str) -> bool {
        self.owned
            .get_mut(id)
            .is_none_or(|o| !matches!(o.child.try_wait(), Ok(None)))
    }
    fn leases(&self, id: &str) -> Vec<Value> {
        self.state.jobs.values().filter(|j| j.holds_lease() && j.request.requires.iter().any(|s| s==id))
            .map(|j| json!({"runtime_id":j.runtime_id,"job_id":j.request.job_id,"agent":j.request.agent,"status":j.status})).collect()
    }
    fn processes(&self) -> Vec<Process> {
        let mut rows: Vec<Process> = self
            .system
            .processes()
            .iter()
            .map(|(pid, p)| {
                let (ram_bytes, memory_basis) = measured_memory(pid.as_u32(), p.memory());
                Process {
                    pid: pid.as_u32(),
                    parent: p.parent().map(|p| p.as_u32()),
                    start_time: p.start_time(),
                    name: p.name().to_string_lossy().into(),
                    executable: p.exe().map(|p| p.to_path_buf()),
                    args: p.cmd().iter().map(|s| s.to_string_lossy().into()).collect(),
                    ram_bytes,
                    memory_basis: memory_basis.into(),
                    cpu_percent: p.cpu_usage(),
                    service: None,
                    class: "unknown".into(),
                }
            })
            .collect();
        // Canonicalize operator-configured match_executable paths once per refresh
        // (never canonicalize arbitrary host process executables).
        let matchers: Vec<(&str, &Service, Option<PathBuf>)> = self
            .config
            .services
            .iter()
            .filter_map(|(id, s)| {
                let p = s.match_executable.as_ref()?;
                let canon = fs::canonicalize(p).ok();
                Some((id.as_str(), s, canon))
            })
            .collect();
        for row in &mut rows {
            let managed = self
                .owned
                .iter()
                .find(|(_, o)| {
                    // Dedicated process group includes foreground workers and helpers.
                    unsafe { libc::getpgid(row.pid as i32) == o.child.id() as i32 }
                })
                .map(|(id, _)| id.clone());
            if let Some(id) = managed {
                row.service = Some(id);
                row.class = "managed".into();
                continue;
            }
            let matches: Vec<_> = matchers
                .iter()
                .filter(|(_, s, canon)| {
                    s.match_args.iter().all(|arg| row.args.contains(arg))
                        && s.match_executable.as_ref().is_some_and(|p| {
                            executable_matches(p, canon.as_deref(), row.executable.as_deref())
                        })
                })
                .collect();
            if matches.len() == 1 {
                row.service = Some(matches[0].0.to_owned());
                row.class = "discovered".into();
            }
        }
        // Inherit only unambiguous parent associations; never double count a process.
        for _ in 0..rows.len() {
            let map: BTreeMap<_, _> = rows
                .iter()
                .filter_map(|r| {
                    r.service
                        .as_ref()
                        .map(|s| (r.pid, (s.clone(), r.class.clone())))
                })
                .collect();
            let mut changed = false;
            for r in &mut rows {
                if r.service.is_none()
                    && let Some((s, c)) = r.parent.and_then(|p| map.get(&p))
                {
                    r.service = Some(s.clone());
                    r.class = c.clone();
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.ram_bytes));
        rows
    }
    fn views(&self, processes: &[Process]) -> Vec<Value> {
        let listeners = listening_pids();
        self.config.services.iter().map(|(id,s)| {
            let ps:Vec<_>=processes.iter().filter(|p|p.service.as_ref()==Some(id)).collect();
            let port_reachable=s.port.is_some_and(port_open);
            let identity_verified=s.port.map(|port| listeners.as_ref()
                .and_then(|map|map.get(&port))
                .is_some_and(|owners|ps.iter().any(|p|owners.contains(&p.pid))));
            let service_instance = s.port.and_then(|port| {
                let owners = listeners.as_ref()?.get(&port)?;
                if owners.len() != 1 { return None; }
                let pid = *owners.first()?;
                let p = ps.iter().find(|p| p.pid == pid)?;
                crate::platform::process_instance(pid).filter(|birth| birth.start_time == p.start_time)
            });
            let healthy=s.port.map(|port| port_reachable && identity_verified==Some(true)
                && s.http_health_path.as_ref().is_none_or(|path|http_ready(port,path)));
            let class=if self.owned.contains_key(id) || (s.mode==Mode::Managed && ps.is_empty()) {"managed"} else {"discovered"};
            let leases=self.leases(id);
            let running=if s.port.is_some() {healthy==Some(true)} else {!ps.is_empty()};
            let state=if running {"running"} else if port_reachable || !ps.is_empty() {"unhealthy"} else {"stopped"};
            let mut actions=Vec::new();
            if s.mode==Mode::Managed && class=="managed" && leases.is_empty() {
                for a in &s.allowed_actions { if (a=="start" && !running && !port_reachable) || (a!="start" && self.owned.contains_key(id)) { actions.push(a); } }
            }
            json!({"id":id,"class":class,"configured_mode":s.mode,"state":state,"healthy":healthy,"identity_verified":identity_verified,"ownership_probe_available":listeners.is_some(),"queue_source":s.queue_source,"queue_instance":s.queue_source.as_ref().and(service_instance.as_ref()),"service_instance":service_instance,"http_health_path":s.http_health_path,"exclusive_group":s.exclusive_group,"requires":s.requires,"port":s.port,"ram_bytes":ps.iter().map(|p|p.ram_bytes).sum::<u64>(),"cpu_percent":ps.iter().map(|p|p.cpu_percent).sum::<f32>(),"memory_estimate_bytes":s.memory_bytes,"disposable":s.disposable,"leases":leases,"processes":ps,"actions":actions})
        }).collect()
    }
    pub fn status(&mut self) -> Value {
        self.refresh();
        let ps = self.processes();
        let process_total = ps.iter().map(|p| p.ram_bytes).sum::<u64>();
        let unknown_processes: Vec<_> = ps.iter().filter(|p| p.service.is_none()).collect();
        let unknown_process_ram = unknown_processes.iter().map(|p| p.ram_bytes).sum::<u64>();
        let system_unaccounted = self.system.used_memory().saturating_sub(process_total);
        let (admission_available, available_basis) =
            admission_available_memory(self.system.available_memory(), self.system.free_memory());
        json!({"name":"Runtime Gatekeeper","storage_failed":self.storage_failed.get(),"platform":std::env::consts::OS,"arch":std::env::consts::ARCH,"memory":{"pressure":crate::platform::system_pressure(),"host_available":self.system.available_memory(),"total":self.system.total_memory(),"used":self.system.used_memory(),"available":admission_available,"sysinfo_available":self.system.available_memory(),"free_memory":self.system.free_memory(),"available_basis":available_basis,"swap_used":self.system.used_swap(),"swap_total":self.system.total_swap(),"safety_margin":self.config.safety_margin_bytes,"process_total":process_total,"unknown_process_ram":unknown_process_ram,"system_unaccounted":system_unaccounted,"process_basis":process_memory_basis()},"cpu_percent":self.system.global_cpu_usage(),"services":self.views(&ps),"jobs":self.state.jobs.values().collect::<Vec<_>>(),"unknown":unknown_processes})
    }
    fn action_allowed(&self, id: &str, action: &str) -> Result<Service> {
        let s = self.config.services.get(id).context("unknown service")?;
        ensure!(
            s.mode == Mode::Managed && s.allowed_actions.contains(action),
            "CONTROL_DENIED: action not allowed for managed service"
        );
        ensure!(
            self.leases(id).is_empty(),
            "PROTECTED: service has active or interrupted leases"
        );
        Ok(s.clone())
    }
    fn start(&mut self, id: &str) -> Result<()> {
        let s = self.action_allowed(id, "start")?;
        self.refresh();
        if self.owned.contains_key(id) {
            return Ok(());
        }
        let ps = self.processes();
        ensure!(
            !ps.iter().any(|p| p.service.as_deref() == Some(id)),
            "EXTERNAL_SERVICE: refusing to adopt or duplicate discovered process"
        );
        ensure!(
            !s.port.is_some_and(port_open),
            "PORT_CONFLICT: listener already exists"
        );
        let exe = if s.command[0] == "@self" {
            std::env::current_exe()?
        } else {
            s.command[0].clone().into()
        };
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.config.state_dir.join(format!("{id}.log")))?;
        let mut command = Command::new(exe);
        command
            .args(&s.command[1..])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0);
        if let Some(cwd) = s.cwd {
            command.current_dir(cwd);
        }
        self.persist("service_start_intent", json!({"service":id}))?;
        let mut child = command.spawn().context("service spawn failed")?;
        if !matches!(child.try_wait(), Ok(None)) {
            let _ = child.wait();
            bail!("service exited before ownership registration");
        }
        self.owned.insert(id.into(), Owned { child });
        let deadline = Instant::now() + Duration::from_millis(s.startup_timeout_ms);
        loop {
            std::thread::sleep(Duration::from_millis(100));
            self.refresh();
            if !self.owned.contains_key(id) {
                bail!("START_FAILED: service exited (see service log)");
            }
            let ready = self
                .views(&self.processes())
                .iter()
                .any(|v| v["id"] == id && v["state"] == "running");
            if ready {
                self.persist("service_started", json!({"service":id}))?;
                return Ok(());
            }
            if Instant::now() >= deadline {
                // Ownership remains registered if rollback is incomplete.
                let cleanup = self.stop_owned(id);
                bail!("HEALTH_TIMEOUT: rollback result {cleanup:?}");
            }
        }
    }
    fn stop_owned(&mut self, id: &str) -> Result<()> {
        self.refresh();
        let o = self
            .owned
            .get(id)
            .context("NOT_OWNED: no live child handle; discovered processes are read-only")?;
        let pid = o.child.id();
        ensure!(
            unsafe { libc::getpgid(pid as i32) } == pid as i32,
            "ownership group mismatch"
        );
        let members: Vec<_> = self
            .system
            .processes()
            .iter()
            .filter(|(p, _)| unsafe { libc::getpgid(p.as_u32() as i32) } == pid as i32)
            .map(|(p, s)| (p.as_u32(), s.start_time()))
            .collect();
        self.persist(
            "service_stop_intent",
            json!({"service":id,"members":members}),
        )?;
        // Root is live and unreaped here. Never signal a persisted or discovered PID.
        ensure!(
            unsafe { libc::kill(-(pid as i32), libc::SIGTERM) } == 0,
            "SIGTERM failed"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            self.system.refresh_all();
            // waitpid, not the process table, decides whether the root is gone.
            if self.root_reaped(id) && self.group_survivors(&members, pid).is_empty() {
                self.owned.remove(id);
                self.persist("service_stopped", json!({"service":id}))?;
                return Ok(());
            }
            if Instant::now() >= deadline {
                if let Some(o) = self.owned.get_mut(id) {
                    // Unreaped, so the PID is still this child: safe to signal.
                    let _ = o.child.kill();
                }
                for (p, t) in self.group_survivors(&members, pid) {
                    // Revalidate identity and process group immediately before each signal.
                    self.system.refresh_all();
                    if self
                        .system
                        .process(Pid::from_u32(p))
                        .is_some_and(|s| s.start_time() == t)
                        && unsafe { libc::getpgid(p as i32) } == pid as i32
                    {
                        unsafe {
                            libc::kill(p as i32, libc::SIGKILL);
                        };
                    }
                }
                // A killed root still needs its kernel teardown (longer with more
                // resident memory) before waitpid can collect it.
                let reap_deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    std::thread::sleep(Duration::from_millis(100));
                    self.system.refresh_all();
                    let reaped = self.root_reaped(id);
                    let survivors = self.group_survivors(&members, pid);
                    if reaped && survivors.is_empty() {
                        break;
                    }
                    // Ownership stays registered so a later refresh still reaps the root.
                    ensure!(
                        Instant::now() < reap_deadline,
                        "STOP_INCOMPLETE: inspect remaining processes"
                    );
                }
                self.owned.remove(id);
                self.persist("service_stopped", json!({"service":id,"escalated":true}))?;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    /// Recorded group members other than the root that the last refresh still saw.
    fn group_survivors(&self, members: &[(u32, u64)], root: u32) -> Vec<(u32, u64)> {
        members
            .iter()
            .filter(|(p, t)| {
                *p != root
                    && self
                        .system
                        .process(Pid::from_u32(*p))
                        .is_some_and(|s| s.start_time() == *t)
            })
            .copied()
            .collect()
    }
    fn current_pressure(&self) -> Option<&'static str> {
        #[cfg(test)]
        if let Some(p) = self.pressure_override {
            return p;
        }
        crate::platform::system_pressure()
    }
    fn gate(&self, required: u64, views: &[Value]) -> Value {
        self.gate_with_pressure_policy(required, views, true)
    }
    fn gate_with_pressure_policy(
        &self,
        required: u64,
        views: &[Value],
        check_pressure: bool,
    ) -> Value {
        // Outstanding estimates conservatively cover not-yet-materialized job memory.
        let outstanding = self
            .state
            .jobs
            .values()
            .filter(|j| j.holds_lease())
            .fold(0u64, |n, j| {
                n.saturating_add(j.request.memory_bytes.unwrap_or(0))
            });
        // Only READY leases can release deterministically on their own; INTERRUPTED
        // leases and unmanaged reclaimable services are not counted as transient.
        let ready_outstanding = self
            .state
            .jobs
            .values()
            .filter(|j| j.status == "READY")
            .fold(0u64, |n, j| {
                n.saturating_add(j.request.memory_bytes.unwrap_or(0))
            });
        let service_pending =
            views
                .iter()
                .filter(|v| v["state"] != "stopped")
                .fold(0u64, |n, v| {
                    n.saturating_add(
                        v["memory_estimate_bytes"]
                            .as_u64()
                            .unwrap_or(0)
                            .saturating_sub(v["ram_bytes"].as_u64().unwrap_or(0)),
                    )
                });
        let (admission_available, available_basis) =
            admission_available_memory(self.system.available_memory(), self.system.free_memory());
        let pressure = self.current_pressure();
        let g = memory_gate(
            required,
            admission_available,
            self.config.safety_margin_bytes,
            outstanding.saturating_add(service_pending),
        );
        let reclaimable: Vec<_> = views
            .iter()
            .filter(|v| {
                v["class"] == "managed"
                    && v["state"] != "stopped"
                    && v["leases"].as_array().is_some_and(|a| a.is_empty())
                    && v["actions"]
                        .as_array()
                        .is_some_and(|a| a.contains(&json!("stop")))
            })
            .collect();
        let protected: Vec<_> = views
            .iter()
            .filter(|v| v["state"] != "stopped" && !reclaimable.iter().any(|r| r["id"] == v["id"]))
            .collect();
        let mut out = json!({"status":g.status,"resource":"memory","units":"bytes","required":g.required,"available":g.available,"shortfall":g.shortfall,"observed_available":admission_available,"sysinfo_available":self.system.available_memory(),"free_memory":self.system.free_memory(),"available_basis":available_basis,"pressure":pressure,"safety_margin":self.config.safety_margin_bytes,"outstanding_estimates":outstanding.saturating_add(service_pending),"reclaimable":reclaimable,"protected":protected});
        if g.status == "BLOCKED_RESOURCE" {
            let transient = g.shortfall > 0 && g.shortfall <= ready_outstanding;
            out["transient"] = json!(transient);
            if transient {
                out["retry_after_secs"] = json!(30);
            }
        } else if check_pressure
            && self.config.block_on_memory_pressure
            && matches!(pressure, Some("warning" | "critical"))
        {
            out["status"] = json!("BLOCKED_RESOURCE");
            out["resource"] = json!("memory_pressure");
            out["transient"] = json!(true);
            out["retry_after_secs"] = json!(30);
        }
        out
    }
    fn group_memory_bytes(
        &self,
        service_ids: &[String],
        group: &str,
        declared_bytes: u64,
        views: &[Value],
    ) -> u64 {
        let (est_sum, obs_sum) = service_ids
            .iter()
            .filter(|id| {
                self.config
                    .services
                    .get(*id)
                    .and_then(|s| s.exclusive_group.as_deref())
                    == Some(group)
            })
            .fold((0u64, 0u64), |(est_acc, obs_acc), id| {
                let est = self
                    .config
                    .services
                    .get(id)
                    .and_then(|s| s.memory_bytes)
                    .unwrap_or(0);
                let obs = views
                    .iter()
                    .find(|v| v["id"] == *id)
                    .and_then(|v| v["ram_bytes"].as_u64())
                    .unwrap_or(0);
                (est_acc.saturating_add(est), obs_acc.saturating_add(obs))
            });
        obs_sum.max(est_sum.saturating_add(declared_bytes))
    }
    fn group_isolation_conflicts(
        &self,
        requested: &[String],
        req_memory_bytes: u64,
        views: &[Value],
    ) -> Vec<Value> {
        if self.config.group_isolation_rules.is_empty() {
            return Vec::new();
        }
        let req_groups: BTreeSet<&str> = requested
            .iter()
            .filter_map(|id| {
                self.config
                    .services
                    .get(id)
                    .and_then(|s| s.exclusive_group.as_deref())
            })
            .collect();
        if req_groups.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for j in self.state.jobs.values().filter(|j| j.holds_lease()) {
            let job_groups: BTreeSet<&str> = j
                .request
                .requires
                .iter()
                .filter_map(|id| {
                    self.config
                        .services
                        .get(id)
                        .and_then(|s| s.exclusive_group.as_deref())
                })
                .collect();
            for rule in &self.config.group_isolation_rules {
                // Forward: active heavy lease blocks incoming jobs in blocked groups.
                if job_groups.contains(rule.when_group.as_str()) {
                    let blocked: Vec<&str> = rule
                        .blocks_groups
                        .iter()
                        .map(String::as_str)
                        .filter(|g| req_groups.contains(*g))
                        .collect();
                    if !blocked.is_empty() {
                        let active_bytes = self.group_memory_bytes(
                            &j.request.requires,
                            &rule.when_group,
                            j.request.memory_bytes.unwrap_or(0),
                            views,
                        );
                        if active_bytes >= rule.min_memory_bytes {
                            out.push(json!({
                                "runtime_id": j.runtime_id,
                                "job_id": j.request.job_id,
                                "agent": j.request.agent,
                                "status": j.status,
                                "groups": [&rule.when_group],
                                "blocked_groups": blocked,
                                "direction": "active_heavy_blocks_request",
                                "effective_memory_bytes": active_bytes,
                                "min_memory_bytes": rule.min_memory_bytes,
                            }));
                        }
                    }
                }
                // Reverse: incoming heavy job is blocked while a target group holds a lease.
                if req_groups.contains(rule.when_group.as_str()) {
                    let active_blocked: Vec<&str> = rule
                        .blocks_groups
                        .iter()
                        .map(String::as_str)
                        .filter(|g| job_groups.contains(*g))
                        .collect();
                    if !active_blocked.is_empty() {
                        let incoming_bytes = self.group_memory_bytes(
                            requested,
                            &rule.when_group,
                            req_memory_bytes,
                            views,
                        );
                        if incoming_bytes >= rule.min_memory_bytes {
                            out.push(json!({
                                "runtime_id": j.runtime_id,
                                "job_id": j.request.job_id,
                                "agent": j.request.agent,
                                "status": j.status,
                                "groups": active_blocked,
                                "blocked_groups": [&rule.when_group],
                                "direction": "request_heavy_blocked_by_active",
                                "effective_memory_bytes": incoming_bytes,
                                "min_memory_bytes": rule.min_memory_bytes,
                            }));
                        }
                    }
                }
            }
        }
        out
    }
    fn exclusive_conflicts(&self, requested: &[String]) -> Vec<Value> {
        let groups: BTreeSet<_> = requested
            .iter()
            .filter_map(|id| self.config.services[id].exclusive_group.as_deref())
            .collect();
        self.state.jobs.values()
            .filter(|j| j.holds_lease())
            .filter_map(|j| {
                let shared: Vec<_> = j.request.requires.iter()
                    .filter_map(|id| self.config.services.get(id).and_then(|s| s.exclusive_group.as_deref()))
                    .filter(|group| groups.contains(group))
                    .collect();
                (!shared.is_empty()).then(|| json!({"runtime_id":j.runtime_id,"job_id":j.request.job_id,"agent":j.request.agent,"status":j.status,"groups":shared}))
            }).collect()
    }
    pub fn request(&mut self, mut r: Request) -> Result<Value> {
        ensure!(
            !r.job_id.trim().is_empty()
                && r.job_id.len() <= 128
                && !r.agent.trim().is_empty()
                && r.agent.len() <= 128,
            "job_id and agent must be 1..128 characters"
        );
        ensure!(!r.requires.is_empty(), "requires cannot be empty");
        r.requires = self.config.expand_requires(&r.requires)?;
        if let Some(j) = self.state.jobs.get(&r.job_id) {
            ensure!(
                j.request == r,
                "JOB_CONFLICT: job_id already used with different request"
            );
            if j.holds_lease() {
                let runtime_id = j.runtime_id.clone();
                let status = self.status();
                let ready = r.requires.iter().all(|id| {
                    status["services"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|s| s["id"] == *id && s["state"] == "running")
                });
                return Ok(
                    json!({"status":if ready && self.state.jobs[&r.job_id].status=="READY" {"READY"} else {"BLOCKED_SERVICE"},"runtime_id":runtime_id,"job_id":r.job_id,"idempotent":true,"services":status["services"]}),
                );
            }
            ensure!(j.status != "RELEASED", "JOB_CLOSED: use a new job_id");
        }
        self.refresh();
        let views = self.views(&self.processes());
        let allow_start = r.allow_start.unwrap_or(true);
        let mut required = r.memory_bytes.unwrap_or(0);
        let mut unavailable = Vec::new();
        let mut unknown_startup = Vec::new();
        for id in &r.requires {
            let s = &self.config.services[id];
            let v = views.iter().find(|v| v["id"] == *id).unwrap();
            if v["state"] != "running" {
                if allow_start
                    && v["state"] == "stopped"
                    && s.mode == Mode::Managed
                    && s.allowed_actions.contains("start")
                    && self.leases(id).is_empty()
                {
                    if let Some(estimate) = s.memory_bytes {
                        required = required
                            .checked_add(estimate)
                            .context("memory requirement overflow")?;
                    } else {
                        unknown_startup.push(id.clone());
                    }
                } else {
                    unavailable.push(id.clone());
                }
            }
        }
        let runtime_id = self
            .state
            .jobs
            .get(&r.job_id)
            .map(|j| j.runtime_id.clone())
            .unwrap_or_else(|| format!("rt-{}", uuid::Uuid::new_v4()));
        let conflicts = self.exclusive_conflicts(&r.requires);
        let isolation_conflicts =
            self.group_isolation_conflicts(&r.requires, r.memory_bytes.unwrap_or(0), &views);
        let mut result = self.gate(required, &views);
        let hard_memory_block = result["status"] == "BLOCKED_RESOURCE"
            && result["resource"] == "memory"
            && result["transient"] == false;
        result["memory_assurance"] = json!(if r.memory_bytes.unwrap_or(0) > 0 {
            "estimated"
        } else {
            "unknown"
        });
        result["unmeasured_job_memory"] = json!(r.memory_bytes.unwrap_or(0) == 0);
        result["expanded_requires"] = json!(r.requires);
        if !conflicts.is_empty() {
            let transient = conflicts.iter().all(|c| c["status"] == "READY");
            result = json!({"status":"BLOCKED_RESOURCE","resource":"exclusive_group","transient":transient,"protected":conflicts,"expanded_requires":r.requires});
            if transient {
                result["retry_after_secs"] = json!(30);
            }
        } else if !isolation_conflicts.is_empty() && !hard_memory_block {
            let transient = isolation_conflicts.iter().all(|c| c["status"] == "READY");
            result = json!({
                "status": "BLOCKED_RESOURCE",
                "resource": "group_isolation",
                "transient": transient,
                "protected": isolation_conflicts,
                "expanded_requires": r.requires
            });
            if transient {
                result["retry_after_secs"] = json!(30);
            }
        } else if !unknown_startup.is_empty() {
            result = json!({"status":"BLOCKED_RESOURCE","resource":"unknown_service_startup_memory","transient":false,"services":unknown_startup,"expanded_requires":r.requires});
        }
        if !unavailable.is_empty() {
            result = json!({"status":"BLOCKED_SERVICE","unavailable":unavailable,"expanded_requires":r.requires});
        }
        if result["status"] == "READY" {
            let mut started: Vec<&str> = Vec::new();
            for id in &r.requires {
                let v = views.iter().find(|v| v["id"] == *id).unwrap();
                if v["state"] == "stopped" {
                    if let Err(err) = self.start(id) {
                        let mut rollback = Vec::new();
                        for old in started.iter().rev() {
                            rollback.push(json!({"service":old,"result":self.stop_owned(old).map(|_|"stopped".to_string()).unwrap_or_else(|e|e.to_string())}));
                        }
                        result = json!({"status":"BLOCKED_SERVICE","service":id,"reason":err.to_string(),"rollback":rollback});
                        break;
                    }
                    started.push(id.as_str());
                }
            }
        }
        result["runtime_id"] = json!(runtime_id);
        result["job_id"] = json!(r.job_id);
        self.state.jobs.insert(
            r.job_id.clone(),
            Job {
                runtime_id,
                request: r,
                status: result["status"].as_str().unwrap().into(),
                result: result.clone(),
            },
        );
        self.persist("runtime_request", result.clone())?;
        Ok(result)
    }
    pub fn call(&mut self, name: &str, args: Value) -> Result<Value> {
        ensure!(
            !self.storage_failed.get()
                || matches!(
                    name,
                    "runtime.status" | "services.list" | "services.get" | "jobs.list" | "jobs.get"
                ),
            "STORAGE_FAILED: mutations disabled; repair storage and restart daemon"
        );
        let id = |key: &str| {
            args[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .context(format!("missing {key}"))
        };
        match name {
            "runtime.status" => Ok(self.status()),
            "services.list" => Ok(json!({"services":self.status()["services"]})),
            "services.get" => {
                let id = id("service_id")?;
                self.status()["services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|v| v["id"] == id)
                    .cloned()
                    .context("unknown service")
            }
            "jobs.list" => Ok(json!({"jobs":self.state.jobs.values().collect::<Vec<_>>()})),
            "jobs.get" => Ok(serde_json::to_value(
                self.state.jobs.get(&id("job_id")?).context("unknown job")?,
            )?),
            "runtime.request" => self.request(serde_json::from_value(args)?),
            "runtime.release" => {
                let runtime_id = id("runtime_id")?;
                let j = self
                    .state
                    .jobs
                    .values_mut()
                    .find(|j| j.runtime_id == runtime_id)
                    .context("unknown runtime_id")?;
                j.status = "RELEASED".into();
                j.result = json!({"status":"RELEASED","runtime_id":runtime_id});
                self.persist("runtime_released", json!({"runtime_id":runtime_id}))?;
                Ok(
                    json!({"status":"RELEASED","runtime_id":runtime_id,"note":"services retained; runtime.cleanup stops idle disposable services"}),
                )
            }
            "runtime.cleanup" => {
                self.refresh();
                let ids: Vec<_> = self
                    .owned
                    .keys()
                    .filter(|id| {
                        self.config.services[*id].disposable
                            && self.config.services[*id].allowed_actions.contains("stop")
                            && self.leases(id).is_empty()
                    })
                    .cloned()
                    .collect();
                let results:Vec<_>=ids.iter().map(|id|json!({"service":id,"result":self.stop_owned(id).map(|_|"stopped".into()).unwrap_or_else(|e|e.to_string())})).collect();
                Ok(json!({"results":results}))
            }
            "services.start" | "services.stop" | "services.restart" => {
                let id = id("service_id")?;
                let action = name.split('.').nth(1).unwrap();
                self.action_allowed(&id, action)?;
                if action == "restart" {
                    self.action_allowed(&id, "start")?;
                    self.action_allowed(&id, "stop")?;
                }
                if action != "stop" {
                    self.refresh();
                    let views = self.views(&self.processes());
                    let Some(estimate) = self.config.services[&id].memory_bytes else {
                        return Ok(
                            json!({"status":"BLOCKED_RESOURCE","resource":"unknown_service_startup_memory","service":id}),
                        );
                    };
                    let required = if action == "restart" {
                        estimate.saturating_sub(
                            views
                                .iter()
                                .find(|v| v["id"] == id)
                                .and_then(|v| v["ram_bytes"].as_u64())
                                .unwrap_or(0),
                        )
                    } else {
                        estimate
                    };
                    let gate = self.gate_with_pressure_policy(required, &views, action != "restart");
                    if gate["status"] != "READY" {
                        return Ok(gate);
                    }
                }
                if action != "start" {
                    self.stop_owned(&id)?;
                }
                if action != "stop" {
                    self.start(&id)?;
                }
                Ok(json!({"status":"OK","service_id":id,"action":action}))
            }
            _ => bail!("unknown tool: {name}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLDER: &str = "engine::tests::memory_holder_fixture";

    /// Child fixture: hold touched memory so its kernel exit teardown is long
    /// enough to observe, the way a model server's is.
    #[test]
    #[ignore = "spawned by stop_reaps_a_root_whose_exit_teardown_hides_it_from_sysinfo"]
    fn memory_holder_fixture() {
        let Ok(mb) = std::env::var("RG_TEST_HOLD_MB") else {
            return;
        };
        let mut held = vec![0u8; mb.parse::<usize>().unwrap() << 20];
        for page in held.chunks_mut(16384) {
            page[0] = 1;
        }
        std::hint::black_box(&held);
        std::thread::sleep(Duration::from_secs(600));
    }

    fn engine(dir: &std::path::Path, services: &str) -> Engine {
        let yaml = format!(
            "port: 1\nstate_dir: {}\nsafety_margin_bytes: 0\nservices:\n{services}",
            dir.join("state").display()
        );
        let mut e = Engine::new(serde_saphyr::from_str(&yaml).unwrap()).unwrap();
        e.pressure_override = Some(Some("normal"));
        e
    }

    /// What `ps` reports as STAT Z: our child exited but the engine never
    /// reaped it. A dropped child may still be tearing down, so wait for it to
    /// become collectable. Reaping it here keeps a failed run from leaking.
    fn leaked_zombie(pid: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut status = 0;
            match unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) } {
                0 => {
                    assert!(Instant::now() < deadline, "PID {pid} is still running");
                    std::thread::sleep(Duration::from_millis(5));
                }
                reaped => return reaped == pid as i32,
            }
        }
    }

    fn start_holder(e: &mut Engine) -> u32 {
        e.start("holder").unwrap();
        let pid = e.owned["holder"].child.id();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            e.system.refresh_all();
            let rss = e
                .system
                .process(Pid::from_u32(pid))
                .map_or(0, |p| p.memory());
            if rss >= 1900 << 20 {
                return pid;
            }
            assert!(Instant::now() < deadline, "fixture never reached its size");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn holder_engine(dir: &std::path::Path) -> Engine {
        let exe = std::env::current_exe().unwrap();
        engine(
            dir,
            &format!(
                "  holder:\n    mode: managed\n    command: [/usr/bin/env, RG_TEST_HOLD_MB=2048, '{}', --ignored, --exact, {HOLDER}, --test-threads=1]\n    allowed_actions: [start, stop]\n",
                exe.display()
            ),
        )
    }

    #[test]
    fn stop_reaps_a_root_whose_exit_teardown_hides_it_from_sysinfo() {
        // Between SIGTERM and the moment waitpid can collect it, an exiting
        // process is already invisible to proc_pidinfo (and so to sysinfo).
        // That window grows with resident memory. A stop that trusts the
        // process table there drops the Child handle unreaped: a zombie.
        let dir = tempfile::tempdir().unwrap();
        let mut e = holder_engine(dir.path());
        for round in 0..24 {
            let pid = start_holder(&mut e);
            e.stop_owned("holder").unwrap();
            assert!(!e.owned.contains_key("holder"));
            assert!(
                !leaked_zombie(pid),
                "round {round}: stop left PID {pid} as a zombie"
            );
        }
    }

    #[test]
    fn escalated_stop_kills_the_group_and_reaps_the_root() {
        // Root and its worker ignore SIGTERM, so stop must escalate to SIGKILL
        // and still collect the root before letting go of it.
        let dir = tempfile::tempdir().unwrap();
        let mut e = engine(
            dir.path(),
            "  stubborn:\n    mode: managed\n    command: [/bin/sh, -c, 'trap \"\" TERM; /bin/sleep 60 & wait']\n    allowed_actions: [start, stop]\n",
        );
        e.start("stubborn").unwrap();
        let pid = e.owned["stubborn"].child.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let worker = loop {
            e.system.refresh_all();
            let worker = e.system.processes().iter().find_map(|(p, s)| {
                (s.parent() == Some(Pid::from_u32(pid))).then(|| (p.as_u32(), s.start_time()))
            });
            if let Some(worker) = worker {
                break worker;
            }
            assert!(Instant::now() < deadline, "worker never started");
            std::thread::sleep(Duration::from_millis(20));
        };
        e.stop_owned("stubborn").unwrap();
        assert!(!e.owned.contains_key("stubborn"));
        assert!(
            !leaked_zombie(pid),
            "escalated stop left PID {pid} as a zombie"
        );
        e.system.refresh_all();
        assert!(
            !e.system
                .process(Pid::from_u32(worker.0))
                .is_some_and(|s| s.start_time() == worker.1),
            "worker survived the escalated stop"
        );
    }

    #[test]
    fn refresh_lets_go_of_an_exited_root_only_after_reaping_it() {
        // Same window when the service dies on its own (crash, external kill):
        // a status refresh must not forget the child before waitpid has it.
        let dir = tempfile::tempdir().unwrap();
        let mut e = holder_engine(dir.path());
        for round in 0..24 {
            let pid = start_holder(&mut e);
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(10);
            while e.owned.contains_key("holder") {
                assert!(
                    Instant::now() < deadline,
                    "round {round}: exited root never released"
                );
                e.refresh();
            }
            assert!(
                !leaked_zombie(pid),
                "round {round}: refresh left PID {pid} as a zombie"
            );
        }
    }

    #[test]
    fn request_allow_start_false_blocks_stopped_service_but_allows_running_service() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = engine(
            dir.path(),
            "  svc:\n    mode: managed\n    command: [/bin/sleep, '60']\n    memory_bytes: 1048576\n    allowed_actions: [start, stop, restart]\n",
        );

        let blocked = e
            .call(
                "runtime.request",
                json!({"job_id":"no-cold-1","agent":"studio","requires":["svc"],"allow_start":false}),
            )
            .unwrap();
        assert_eq!(blocked["status"], "BLOCKED_SERVICE");
        assert_eq!(blocked["unavailable"], json!(["svc"]));
        assert!(!e.owned.contains_key("svc"));

        // Default (omitted allow_start) still auto-starts the managed service
        let started = e
            .call(
                "runtime.request",
                json!({"job_id":"cold-ok","agent":"founder","requires":["svc"]}),
            )
            .unwrap();
        assert_eq!(started["status"], "READY");
        assert!(e.owned.contains_key("svc"));

        // With service already running, allow_start: false succeeds
        let warm = e
            .call(
                "runtime.request",
                json!({"job_id":"warm-ok","agent":"studio","requires":["svc"],"allow_start":false}),
            )
            .unwrap();
        assert_eq!(warm["status"], "READY");

        e.call("runtime.release", json!({"runtime_id": started["runtime_id"]}))
            .unwrap();
        e.call("runtime.release", json!({"runtime_id": warm["runtime_id"]}))
            .unwrap();
        e.stop_owned("svc").unwrap();
    }

    #[test]
    fn executable_matches_resolves_configured_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let exe_canon = fs::canonicalize(&exe).unwrap();
        let link = dir.path().join("exe-link");
        std::os::unix::fs::symlink(&exe, &link).unwrap();
        let sub = dir.path().join("nested");
        fs::create_dir(&sub).unwrap();
        let rel_link = sub.join("rel-link");
        std::os::unix::fs::symlink(Path::new("../exe-link"), &rel_link).unwrap();
        let dangling = dir.path().join("dangling-link");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &dangling).unwrap();
        let other = dir.path().join("other-exe");
        fs::write(&other, b"").unwrap();

        let link_canon = fs::canonicalize(&link).ok();
        let rel_canon = fs::canonicalize(&rel_link).ok();
        let dangling_canon = fs::canonicalize(&dangling).ok();

        assert!(executable_matches(&exe, Some(&exe_canon), Some(&exe)));
        assert!(executable_matches(&link, link_canon.as_deref(), Some(&exe_canon)));
        assert!(executable_matches(&rel_link, rel_canon.as_deref(), Some(&exe_canon)));
        assert!(!executable_matches(&dangling, dangling_canon.as_deref(), Some(&exe_canon)));
        assert!(!executable_matches(&other, None, Some(&exe_canon)));
        assert!(!executable_matches(&link, link_canon.as_deref(), None));
    }

    #[test]
    fn discovered_service_matches_process_via_symlink_match_executable() {
        struct KillGuard(Child);
        impl Drop for KillGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("sleep-link");
        std::os::unix::fs::symlink("/bin/sleep", &link).unwrap();
        let marker = format!("29.{:04}", std::process::id() % 10000);
        let _child = KillGuard(Command::new("/bin/sleep").arg(&marker).spawn().unwrap());

        let yaml = format!(
            "  sym-svc:\n    mode: discovered\n    match_executable: '{}'\n    match_args: ['{}']\n",
            link.display(),
            marker
        );
        let mut e = engine(dir.path(), &yaml);
        let status = e.status();
        let svc = status["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "sym-svc")
            .unwrap();
        assert_eq!(svc["state"], "running");
        assert_eq!(svc["class"], "discovered");
    }

    #[test]
    fn memory_pressure_blocks_admission_as_transient_and_recovers_on_normal() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = engine(
            dir.path(),
            "  svc:\n    mode: managed\n    command: [/bin/sleep, '60']\n    memory_bytes: 1048576\n    allowed_actions: [start, stop, restart]\n",
        );

        for level in ["warning", "critical"] {
            e.pressure_override = Some(Some(level));
            let blocked = e
                .call(
                    "runtime.request",
                    json!({"job_id":"p1","agent":"test","requires":["svc"]}),
                )
                .unwrap();
            assert_eq!(blocked["status"], "BLOCKED_RESOURCE", "{level}");
            assert_eq!(blocked["resource"], "memory_pressure", "{level}");
            assert_eq!(blocked["pressure"], level);
            assert_eq!(blocked["transient"], true);
            assert_eq!(blocked["retry_after_secs"], 30);
            assert!(!e.owned.contains_key("svc"));

            let start_blocked = e
                .call("services.start", json!({"service_id":"svc"}))
                .unwrap();
            assert_eq!(start_blocked["status"], "BLOCKED_RESOURCE", "{level}");
            assert_eq!(start_blocked["resource"], "memory_pressure", "{level}");
            assert_eq!(start_blocked["transient"], true);
            assert_eq!(start_blocked["retry_after_secs"], 30);
            assert!(!e.owned.contains_key("svc"));
        }

        // Non-transient memory shortfall must keep resource="memory" and transient=false.
        e.pressure_override = Some(Some("critical"));
        let shortfall = e
            .call(
                "runtime.request",
                json!({"job_id":"p-huge","agent":"test","requires":["svc"],"memory_bytes":u64::MAX - 1048576}),
            )
            .unwrap();
        assert_eq!(shortfall["status"], "BLOCKED_RESOURCE");
        assert_eq!(shortfall["resource"], "memory");
        assert_eq!(shortfall["transient"], false);
        assert!(shortfall.get("retry_after_secs").is_none());

        // Recovery on normal lets the exact same blocked job_id acquire READY.
        e.pressure_override = Some(Some("normal"));
        let ready = e
            .call(
                "runtime.request",
                json!({"job_id":"p1","agent":"test","requires":["svc"]}),
            )
            .unwrap();
        assert_eq!(ready["status"], "READY");
        e.call("runtime.release", json!({"runtime_id": ready["runtime_id"]}))
            .unwrap();

        // services.restart skips memory_pressure so operators can recycle leaking services.
        e.pressure_override = Some(Some("warning"));
        let restarted = e
            .call("services.restart", json!({"service_id":"svc"}))
            .unwrap();
        assert_eq!(restarted["status"], "OK");
        e.stop_owned("svc").unwrap();

        // Unavailable pressure (None) does not block admission.
        e.pressure_override = Some(None);
        let unknown_ok = e
            .call(
                "runtime.request",
                json!({"job_id":"p-none","agent":"test","requires":["svc"]}),
            )
            .unwrap();
        assert_eq!(unknown_ok["status"], "READY");
        e.call(
            "runtime.release",
            json!({"runtime_id": unknown_ok["runtime_id"]}),
        )
        .unwrap();
        e.stop_owned("svc").unwrap();

        // Opting out via block_on_memory_pressure: false permits admission under warning.
        let yaml = format!(
            "port: 1\nstate_dir: {}\nsafety_margin_bytes: 0\nblock_on_memory_pressure: false\nservices:\n  svc:\n    mode: managed\n    command: [/bin/sleep, '60']\n    memory_bytes: 1048576\n    allowed_actions: [start, stop]\n",
            dir.path().join("state-optout").display()
        );
        let mut e2 = Engine::new(serde_saphyr::from_str(&yaml).unwrap()).unwrap();
        e2.pressure_override = Some(Some("warning"));
        let optout_ok = e2
            .call(
                "runtime.request",
                json!({"job_id":"p-optout","agent":"test","requires":["svc"]}),
            )
            .unwrap();
        assert_eq!(optout_ok["status"], "READY");
        e2.call(
            "runtime.release",
            json!({"runtime_id": optout_ok["runtime_id"]}),
        )
        .unwrap();
        e2.stop_owned("svc").unwrap();
    }

    #[test]
    fn group_isolation_enforces_symmetric_threshold_and_interrupted_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = format!(
            "port: 1\nstate_dir: {}\nsafety_margin_bytes: 0\ngroup_isolation_rules:\n  - when_group: heavy-grp\n    min_memory_bytes: 134217728\n    blocks_groups: [light-grp]\nservices:\n  heavy:\n    mode: managed\n    command: [/bin/sleep, '60']\n    memory_bytes: 16777216\n    exclusive_group: heavy-grp\n    allowed_actions: [start, stop]\n  light:\n    mode: managed\n    command: [/bin/sleep, '60']\n    memory_bytes: 16777216\n    exclusive_group: light-grp\n    allowed_actions: [start, stop]\n",
            dir.path().join("state").display()
        );
        let mut e = Engine::new(serde_saphyr::from_str(&yaml).unwrap()).unwrap();
        e.pressure_override = Some(Some("normal"));

        // Below threshold (16 MiB + (112 MiB - 1) < 128 MiB): both coexist.
        // 16 MiB exceeds /bin/sleep's own footprint so est.max(obs) stays deterministic.
        let h_small = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-h-small","agent":"test","requires":["heavy"],"memory_bytes":117440511}),
            )
            .unwrap();
        assert_eq!(h_small["status"], "READY");
        let l_coexist = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-l-coexist","agent":"test","requires":["light"],"memory_bytes":1048576}),
            )
            .unwrap();
        assert_eq!(l_coexist["status"], "READY");
        e.call(
            "runtime.release",
            json!({"runtime_id": h_small["runtime_id"]}),
        )
        .unwrap();
        e.call(
            "runtime.release",
            json!({"runtime_id": l_coexist["runtime_id"]}),
        )
        .unwrap();
        e.stop_owned("light").unwrap();

        // Forward block at exact threshold (16 MiB + 112 MiB == 128 MiB).
        let h_big = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-h-big","agent":"test","requires":["heavy"],"memory_bytes":117440512}),
            )
            .unwrap();
        assert_eq!(h_big["status"], "READY");
        let l_blocked = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-l-wait","agent":"test","requires":["light"],"memory_bytes":1048576}),
            )
            .unwrap();
        assert_eq!(l_blocked["status"], "BLOCKED_RESOURCE");
        assert_eq!(l_blocked["resource"], "group_isolation");
        assert_eq!(l_blocked["transient"], true);
        assert_eq!(l_blocked["retry_after_secs"], 30);
        assert_eq!(
            l_blocked["protected"][0]["direction"],
            "active_heavy_blocks_request"
        );
        assert_eq!(
            l_blocked["protected"][0]["effective_memory_bytes"],
            134217728
        );
        assert!(!e.owned.contains_key("light"));

        // Hard non-transient memory shortfall must not be masked by group_isolation.
        let l_huge = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-l-huge","agent":"test","requires":["light"],"memory_bytes":u64::MAX - 16777216}),
            )
            .unwrap();
        assert_eq!(l_huge["status"], "BLOCKED_RESOURCE");
        assert_eq!(l_huge["resource"], "memory");
        assert_eq!(l_huge["transient"], false);
        assert!(l_huge.get("retry_after_secs").is_none());

        // Release heavy holder -> retrying exact same job_id acquires READY.
        e.call("runtime.release", json!({"runtime_id": h_big["runtime_id"]}))
            .unwrap();
        let l_ok = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-l-wait","agent":"test","requires":["light"],"memory_bytes":1048576}),
            )
            .unwrap();
        assert_eq!(l_ok["status"], "READY");

        // Reverse block at exact threshold (16 MiB + 112 MiB == 128 MiB).
        let h_rev_blocked = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-h-rev","agent":"test","requires":["heavy"],"memory_bytes":117440512}),
            )
            .unwrap();
        assert_eq!(h_rev_blocked["status"], "BLOCKED_RESOURCE");
        assert_eq!(h_rev_blocked["resource"], "group_isolation");
        assert_eq!(h_rev_blocked["transient"], true);
        assert_eq!(h_rev_blocked["retry_after_secs"], 30);
        assert_eq!(
            h_rev_blocked["protected"][0]["direction"],
            "request_heavy_blocked_by_active"
        );
        assert_eq!(
            h_rev_blocked["protected"][0]["effective_memory_bytes"],
            134217728
        );

        // INTERRUPTED holder makes isolation non-transient with no retry_after_secs.
        e.state.jobs.get_mut("iso-l-wait").unwrap().status = "INTERRUPTED".into();
        let h_interrupted = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-h-int","agent":"test","requires":["heavy"],"memory_bytes":117440512}),
            )
            .unwrap();
        assert_eq!(h_interrupted["status"], "BLOCKED_RESOURCE");
        assert_eq!(h_interrupted["resource"], "group_isolation");
        assert_eq!(h_interrupted["transient"], false);
        assert!(h_interrupted.get("retry_after_secs").is_none());

        e.call("runtime.release", json!({"runtime_id": l_ok["runtime_id"]}))
            .unwrap();

        // Observed service ram_bytes exceeding threshold triggers isolation even with memory_bytes=None.
        let h_unmeasured = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-h-obs","agent":"test","requires":["heavy"]}),
            )
            .unwrap();
        assert_eq!(h_unmeasured["status"], "READY");
        let obs_views = vec![json!({"id": "heavy", "ram_bytes": 201326592u64})];
        let obs_conflicts =
            e.group_isolation_conflicts(&["light".to_string()], 0, &obs_views);
        assert_eq!(obs_conflicts.len(), 1);
        assert_eq!(obs_conflicts[0]["direction"], "active_heavy_blocks_request");
        assert_eq!(obs_conflicts[0]["effective_memory_bytes"], 201326592);

        e.call(
            "runtime.release",
            json!({"runtime_id": h_unmeasured["runtime_id"]}),
        )
        .unwrap();

        // No double-counting: declared 64 MiB + est 16 MiB = 80 MiB, observed 80 MiB < 128 MiB threshold.
        let h_nodbl = e
            .call(
                "runtime.request",
                json!({"job_id":"iso-h-nodbl","agent":"test","requires":["heavy"],"memory_bytes":67108864}),
            )
            .unwrap();
        assert_eq!(h_nodbl["status"], "READY");
        let obs_80 = vec![json!({"id": "heavy", "ram_bytes": 83886080u64})];
        assert!(
            e.group_isolation_conflicts(&["light".to_string()], 0, &obs_80)
                .is_empty()
        );
        e.call(
            "runtime.release",
            json!({"runtime_id": h_nodbl["runtime_id"]}),
        )
        .unwrap();
        e.stop_owned("heavy").unwrap();
        e.stop_owned("light").unwrap();
    }
}
