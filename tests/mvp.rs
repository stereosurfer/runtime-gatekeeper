use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    net::TcpListener,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
struct Harness {
    child: Child,
    dir: tempfile::TempDir,
    port: u16,
    token: String,
    service_port: u16,
}
impl Harness {
    fn new() -> Self {
        Self::with_timeout(100)
    }
    fn with_timeout(timeout_ms: u64) -> Self {
        Self::with_extra_services(timeout_ms, "")
    }
    fn with_extra_services(timeout_ms: u64, extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let service_port = free_port();
        let external_port = free_port();
        let slow_port = free_port();
        // The short-lived test commands have explicit startup reservations so
        // their rollback paths are not masked by the unknown-memory gate.
        fs::write(dir.path().join("runtime.yaml"),format!("port: {port}\nstate_dir: state\nsafety_margin_bytes: 0\nblock_on_memory_pressure: false\nservices:\n  demo:\n    mode: managed\n    command: ['@self', fixture, '{service_port}']\n    port: {service_port}\n    memory_bytes: 1048576\n    disposable: true\n    allowed_actions: [start, stop, restart]\n  external:\n    mode: discovered\n    port: {external_port}\n  slow:\n    mode: managed\n    command: [/bin/sleep, '30']\n    port: {slow_port}\n    memory_bytes: 16777216\n    startup_timeout_ms: {timeout_ms}\n    allowed_actions: [start, stop]\n  fail:\n    mode: managed\n    command: [/usr/bin/false]\n    memory_bytes: 16777216\n    allowed_actions: [start, stop]\n")).unwrap();
        let config_path = dir.path().join("runtime.yaml");
        let config = fs::read_to_string(&config_path).unwrap().replace(
            "    disposable: true",
            &format!(
                "    match_executable: '{}'\n    match_args: [fixture, '{}']\n    disposable: true",
                env!("CARGO_BIN_EXE_runtime-gatekeeper"),
                service_port
            ),
        );
        fs::write(&config_path, config + extra).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_runtime-gatekeeper"))
            .arg("serve")
            .arg(dir.path().join("runtime.yaml"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let token = loop {
            if let Ok(t) = fs::read_to_string(dir.path().join("state/token"))
                && !t.is_empty()
            {
                break t;
            }
            assert!(Instant::now() < deadline, "daemon start timed out");
            thread::sleep(Duration::from_millis(50));
        };
        Self {
            child,
            dir,
            port,
            token,
            service_port,
        }
    }
    fn rpc(&self, name: &str, args: Value) -> Value {
        self.rpc_as(&self.token, name, args)
    }
    fn rpc_as(&self, token: &str, name: &str, args: Value) -> Value {
        ureq::post(&format!("http://127.0.0.1:{}/rpc", self.port))
            .set("Authorization", &format!("Bearer {token}"))
            .send_json(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}))
            .unwrap()
            .into_json()
            .unwrap()
    }
    fn call(&self, name: &str, args: Value) -> Value {
        let v = self.rpc(name, args);
        assert_eq!(v["result"]["isError"], false, "{v}");
        v["result"]["structuredContent"].clone()
    }
    fn request(&self, id: &str) -> Value {
        self.call(
            "runtime.request",
            json!({"job_id":id,"agent":"test","requires":["demo"]}),
        )
    }
    fn try_call(&self, name: &str, args: Value) -> Option<Value> {
        let response: Value = ureq::post(&format!("http://127.0.0.1:{}/rpc", self.port))
            .timeout(Duration::from_secs(3))
            .set("Authorization", &format!("Bearer {}", self.token))
            .send_json(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}))
            .ok()?
            .into_json()
            .ok()?;
        (response["result"]["isError"] == false)
            .then(|| response["result"]["structuredContent"].clone())
    }
    fn stop_test_owned_services(&self) {
        // Do not infer ownership from a reachable port or the display class.
        // All mutations go through the isolated daemon's lease and owned-child
        // checks while that daemon still holds its process handles.
        let Some(status) = self.try_call("runtime.status", json!({})) else {
            return;
        };
        if let Some(jobs) = status["jobs"].as_array() {
            for job in jobs {
                if ["READY", "INTERRUPTED"].contains(&job["status"].as_str().unwrap_or("")) {
                    let _ =
                        self.try_call("runtime.release", json!({"runtime_id":job["runtime_id"]}));
                }
            }
        }
        let _ = self.try_call("runtime.cleanup", json!({}));
        if let Some(status) = self.try_call("runtime.status", json!({}))
            && let Some(services) = status["services"].as_array()
        {
            for service in services {
                if service["actions"]
                    .as_array()
                    .is_some_and(|actions| actions.contains(&json!("stop")))
                {
                    let _ = self.try_call("services.stop", json!({"service_id":service["id"]}));
                }
            }
        }
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.stop_test_owned_services();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn lifecycle_shared_leases_and_blocked_resources() {
    let h = Harness::new();
    let blocked = h.call(
        "runtime.request",
        json!({"job_id":"huge","agent":"test","requires":["demo"],"memory_bytes":u64::MAX-1048576}),
    );
    assert_eq!(blocked["status"], "BLOCKED_RESOURCE");
    assert!(blocked["shortfall"].as_u64().unwrap() > 0);
    assert!(TcpListener::bind(("127.0.0.1", h.service_port)).is_ok());
    let one = h.request("one");
    assert_eq!(one["status"], "READY");
    assert_eq!(h.request("one")["runtime_id"], one["runtime_id"]);
    let two = h.request("two");
    assert_eq!(two["status"], "READY");
    let service = h.call("services.get", json!({"service_id":"demo"}));
    assert_eq!(service["class"], "managed");
    assert_eq!(service["leases"].as_array().unwrap().len(), 2);
    assert!(!service["processes"].as_array().unwrap().is_empty());
    for action in ["services.stop", "services.restart"] {
        assert_eq!(
            h.rpc(action, json!({"service_id":"demo"}))["result"]["isError"],
            true
        );
    }
    h.call("runtime.release", json!({"runtime_id":one["runtime_id"]}));
    assert!(
        h.call("runtime.cleanup", json!({}))["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    h.call("runtime.release", json!({"runtime_id":two["runtime_id"]}));
    h.call("services.restart", json!({"service_id":"demo"}));
    let result = h.call("runtime.cleanup", json!({}));
    assert_eq!(result["results"][0]["result"], "stopped");
    assert!(TcpListener::bind(("127.0.0.1", h.service_port)).is_ok());
    assert_eq!(
        h.rpc("services.restart", json!({"service_id":"external"}))["result"]["isError"],
        true
    );
    assert!(
        fs::read_to_string(h.dir.path().join("state/events.jsonl"))
            .unwrap()
            .lines()
            .all(|l| serde_json::from_str::<Value>(l).is_ok())
    );
}

#[cfg(target_os = "macos")]
#[test]
fn memory_status_identifies_the_admission_source() {
    let h = Harness::new();
    let status = h.call("runtime.status", json!({}));
    let memory = &status["memory"];
    let sysinfo = memory["sysinfo_available"].as_u64().unwrap();
    let free = memory["free_memory"].as_u64().unwrap();
    println!(
        "admission memory: sysinfo_available={sysinfo}, free_memory={free}, available={}, basis={}",
        memory["available"], memory["available_basis"]
    );
    if sysinfo == 0 && free > 0 {
        assert_eq!(memory["available"], free);
        assert_eq!(memory["available_basis"], "macos_free_pages_fallback");
    } else {
        assert_eq!(memory["available"], sysinfo);
        assert_eq!(memory["available_basis"], "sysinfo_available");
    }
}
#[test]
fn external_listener_is_never_adopted_or_stopped() {
    let h = Harness::new();
    let listener = TcpListener::bind(("127.0.0.1", h.service_port)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let v = loop {
        let v = h.call("services.get", json!({"service_id":"demo"}));
        if v["state"] == "unhealthy" {
            break v;
        }
        assert!(
            Instant::now() < deadline,
            "external listener missing from snapshot"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(v["identity_verified"], false);
    assert_eq!(v["leases"], json!([]));
    assert_eq!(v["actions"], json!([]));
    let blocked = h.request("external-port");
    assert_eq!(blocked["status"], "BLOCKED_SERVICE");
    assert_eq!(
        h.call("jobs.get", json!({"job_id":"external-port"}))["status"],
        "BLOCKED_SERVICE"
    );
    assert_eq!(
        h.call("services.get", json!({"service_id":"demo"}))["leases"],
        json!([])
    );
    assert_eq!(
        h.rpc("services.start", json!({"service_id":"demo"}))["result"]["isError"],
        true
    );
    assert_eq!(
        h.rpc("services.stop", json!({"service_id":"demo"}))["result"]["isError"],
        true
    );
    h.call("runtime.cleanup", json!({}));
    drop(h);
    assert!(listener.local_addr().is_ok());
}

#[test]
fn harness_drop_releases_owned_fixture_before_stopping_daemon() {
    let service_port;
    {
        let h = Harness::new();
        service_port = h.service_port;
        assert_eq!(h.request("drop-cleanup")["status"], "READY");
        // Deliberately leave the READY lease for the test harness to release.
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", service_port)) {
            drop(listener);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "test fixture survived Harness::drop"
        );
        thread::sleep(Duration::from_millis(25));
    }
}
#[test]
fn failure_rolls_back_new_services_and_does_not_lease() {
    let h = Harness::new();
    let v = h.call(
        "runtime.request",
        json!({"job_id":"failure","agent":"test","requires":["demo","fail"]}),
    );
    assert_eq!(v["status"], "BLOCKED_SERVICE");
    assert_eq!(v["rollback"][0]["result"], "stopped");
    assert!(TcpListener::bind(("127.0.0.1", h.service_port)).is_ok());
    assert_eq!(
        h.call("services.get", json!({"service_id":"demo"}))["leases"],
        json!([])
    );
}
#[test]
fn stdio_protocol_and_http_security() {
    let h = Harness::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_runtime-gatekeeper"))
        .arg("mcp")
        .arg(h.dir.path().join("runtime.yaml"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    let mut input = child.stdin.take().unwrap();
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})).unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
    )
    .unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-06-18");
    let tools = lines[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 12);
    let req_tool = tools
        .iter()
        .find(|t| t["name"] == "runtime.request")
        .unwrap();
    assert!(
        req_tool["outputSchema"]["properties"]
            .get("transient")
            .is_some()
    );
    assert!(
        req_tool["outputSchema"]["properties"]
            .get("retry_after_secs")
            .is_some()
    );
    let url = format!("http://127.0.0.1:{}/api/status", h.port);
    assert!(matches!(
        ureq::get(&url).call(),
        Err(ureq::Error::Status(401, _))
    ));
    assert!(matches!(
        ureq::get(&url)
            .set("Authorization", &format!("Bearer {}", h.token))
            .set("Origin", "https://evil.example")
            .call(),
        Err(ureq::Error::Status(403, _))
    ));
    assert!(matches!(
        ureq::get(&url).set("Host", "evil.example").call(),
        Err(ureq::Error::Status(403, _))
    ));
    assert_eq!(
        h.rpc(
            "runtime.request",
            json!({"job_id":"bad","agent":"t","requires":["missing"]})
        )["result"]["isError"],
        true
    );
    assert_eq!(
        h.rpc("runtime.cleanup", json!({"force":true}))["error"]["code"],
        -32602
    );
}

#[test]
fn restart_preserves_leases_without_adopting_processes() {
    let mut h = Harness::new();
    let lease = h.request("existing");
    assert_eq!(lease["status"], "READY");
    let service = h.call("services.get", json!({"service_id":"demo"}));
    let pid = service["processes"][0]["pid"].as_u64().unwrap() as i32;
    // End this test-owned fixture before replacing it with an unrelated
    // listener. The restarted daemon must not adopt the replacement.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    let listener = loop {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", h.service_port)) {
            break listener;
        }
        assert!(Instant::now() < deadline, "test fixture did not exit");
        thread::sleep(Duration::from_millis(50));
    };
    h.child.kill().unwrap();
    h.child.wait().unwrap();
    h.child = Command::new(env!("CARGO_BIN_EXE_runtime-gatekeeper"))
        .arg("serve")
        .arg(h.dir.path().join("runtime.yaml"))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let token = fs::read_to_string(h.dir.path().join("state/token")).unwrap();
        if !token.is_empty() && token != h.token {
            h.token = token;
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        h.call("jobs.get", json!({"job_id":"existing"}))["status"],
        "INTERRUPTED"
    );
    assert_eq!(h.request("existing")["status"], "BLOCKED_SERVICE");
    assert_eq!(
        h.call("services.get", json!({"service_id":"demo"}))["state"],
        "unhealthy"
    );
    assert_eq!(
        h.rpc("services.stop", json!({"service_id":"demo"}))["result"]["isError"],
        true
    );
    h.call("runtime.release", json!({"runtime_id":lease["runtime_id"]}));
    assert!(
        h.call("runtime.cleanup", json!({}))["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(listener.local_addr().is_ok());
}

#[test]
fn unhealthy_start_rolls_back_and_job_id_cannot_change() {
    let h = Harness::new();
    assert_eq!(h.request("same")["status"], "READY");
    assert_eq!(
        h.rpc(
            "runtime.request",
            json!({"job_id":"same","agent":"other","requires":["demo"]})
        )["result"]["isError"],
        true
    );
    let lease = h.call("jobs.get", json!({"job_id":"same"}));
    h.call("runtime.release", json!({"runtime_id":lease["runtime_id"]}));
    h.call("runtime.cleanup", json!({}));
    let failed = h.call(
        "runtime.request",
        json!({"job_id":"timeout","agent":"test","requires":["slow"]}),
    );
    assert_eq!(failed["status"], "BLOCKED_SERVICE");
    assert!(
        failed["reason"]
            .as_str()
            .unwrap()
            .contains("HEALTH_TIMEOUT")
    );
    assert_eq!(
        h.call("services.get", json!({"service_id":"slow"}))["state"],
        "stopped"
    );
}

#[test]
fn storage_failure_disables_mutations() {
    let h = Harness::new();
    let _external = TcpListener::bind(("127.0.0.1", h.service_port)).unwrap();
    let events = h.dir.path().join("state/events.jsonl");
    fs::rename(&events, h.dir.path().join("state/events.backup")).unwrap();
    fs::create_dir(&events).unwrap();
    assert_eq!(
        h.rpc(
            "runtime.request",
            json!({"job_id":"storage","agent":"test","requires":["demo"]})
        )["result"]["isError"],
        true
    );
    assert_eq!(h.call("runtime.status", json!({}))["storage_failed"], true);
    let denied = h.rpc("runtime.cleanup", json!({}));
    assert_eq!(denied["result"]["isError"], true);
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("STORAGE_FAILED")
    );
}

#[test]
fn concurrent_requests_start_once_and_failed_batch_preserves_shared_service() {
    let h = Harness::new();
    let results = thread::scope(|scope| {
        let a = scope.spawn(|| h.request("parallel-a"));
        let b = scope.spawn(|| h.request("parallel-b"));
        vec![a.join().unwrap(), b.join().unwrap()]
    });
    assert!(results.iter().all(|v| v["status"] == "READY"));
    let events = fs::read_to_string(h.dir.path().join("state/events.jsonl")).unwrap();
    assert_eq!(
        events
            .lines()
            .filter(|l| serde_json::from_str::<Value>(l).unwrap()["event"] == "service_started")
            .count(),
        1
    );
    let failed = h.call(
        "runtime.request",
        json!({"job_id":"batch","agent":"test","requires":["demo","fail"]}),
    );
    assert_eq!(failed["status"], "BLOCKED_SERVICE");
    assert_eq!(
        h.call("services.get", json!({"service_id":"demo"}))["state"],
        "running"
    );
    for r in results {
        h.call("runtime.release", json!({"runtime_id":r["runtime_id"]}));
        h.call("runtime.release", json!({"runtime_id":r["runtime_id"]}));
    }
    h.call("runtime.cleanup", json!({}));
}

#[test]
fn process_exit_is_not_reported_ready_on_retry() {
    let h = Harness::new();
    let lease = h.request("exit");
    let service = h.call("services.get", json!({"service_id":"demo"}));
    let pid = service["processes"][0]["pid"].as_u64().unwrap() as i32;
    // This isolated daemon created this fixture; simulate its external crash.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(h.request("exit")["status"], "BLOCKED_SERVICE");
    assert_eq!(
        h.call("services.get", json!({"service_id":"demo"}))["leases"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    h.call("runtime.release", json!({"runtime_id":lease["runtime_id"]}));
}

#[test]
fn duplicate_daemon_and_corrupt_state_fail_closed() {
    let mut h = Harness::new();
    let token = h.token.clone();
    let duplicate = Command::new(env!("CARGO_BIN_EXE_runtime-gatekeeper"))
        .arg("serve")
        .arg(h.dir.path().join("runtime.yaml"))
        .output()
        .unwrap();
    assert!(!duplicate.status.success());
    assert_eq!(
        fs::read_to_string(h.dir.path().join("state/token")).unwrap(),
        token
    );
    h.child.kill().unwrap();
    h.child.wait().unwrap();
    fs::write(h.dir.path().join("state/state.json"), "not JSON").unwrap();
    let corrupt = Command::new(env!("CARGO_BIN_EXE_runtime-gatekeeper"))
        .arg("serve")
        .arg(h.dir.path().join("runtime.yaml"))
        .output()
        .unwrap();
    assert!(!corrupt.status.success());
    assert!(
        String::from_utf8(corrupt.stderr)
            .unwrap()
            .contains("refusing to discard leases")
    );
    assert_eq!(
        fs::read_to_string(h.dir.path().join("state/state.json")).unwrap(),
        "not JSON"
    );
}

#[test]
fn rollback_write_failure_keeps_survivor_visible_and_disables_control() {
    let h = Harness::new();
    let reply = thread::scope(|scope| {
        let request = scope.spawn(|| {
            h.rpc(
                "runtime.request",
                json!({"job_id":"rollback-fault","agent":"test","requires":["demo","slow"]}),
            )
        });
        let events = h.dir.path().join("state/events.jsonl");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let text = fs::read_to_string(&events).unwrap_or_default();
            if text.contains("service_started") {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        fs::rename(&events, h.dir.path().join("state/events.saved")).unwrap();
        fs::create_dir(&events).unwrap();
        request.join().unwrap()
    });
    assert_eq!(reply["result"]["isError"], true);
    let status = h.call("runtime.status", json!({}));
    assert_eq!(status["storage_failed"], true);
    let job = h.call("jobs.get", json!({"job_id":"rollback-fault"}));
    assert_eq!(job["status"], "BLOCKED_SERVICE");
    assert!(
        job["result"]["rollback"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["result"] != "stopped")
    );
    assert_eq!(
        h.rpc("runtime.cleanup", json!({}))["result"]["isError"],
        true
    );
    // Fault injection intentionally prevents supervisor shutdown; stop only fixtures
    // whose ownership was returned by this isolated daemon, after observing evidence.
    for service in status["services"].as_array().unwrap() {
        if service["class"] == "managed" {
            for p in service["processes"].as_array().unwrap() {
                unsafe {
                    libc::kill(p["pid"].as_u64().unwrap() as i32, libc::SIGKILL);
                }
            }
        }
    }
    thread::sleep(Duration::from_millis(100));
}

struct McpClient {
    child: Child,
    input: std::process::ChildStdin,
    output: std::io::BufReader<std::process::ChildStdout>,
}
impl McpClient {
    fn new(h: &Harness, name: &str) -> Self {
        Self::with_mode(h, name, "mcp")
    }
    fn with_mode(h: &Harness, name: &str, mode: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_runtime-gatekeeper"))
            .arg(mode)
            .arg(h.dir.path().join("runtime.yaml"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut c = Self {
            child,
            input,
            output,
        };
        assert!(c.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":name,"version":"test"}}}))["result"].is_object());
        c
    }
    fn send(&mut self, v: Value) -> Value {
        use std::io::{BufRead, Write};
        writeln!(self.input, "{v}").unwrap();
        self.input.flush().unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
    fn call(&mut self, name: &str, args: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}}))
    }
}
impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn snapshot_and_mcp_remain_responsive_during_slow_start() {
    let h = Harness::with_timeout(2500);
    let mut mcp = McpClient::new(&h, "slow-start-observer");
    thread::scope(|scope| {
        let control = scope.spawn(|| h.rpc("services.start", json!({"service_id":"slow"})));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let status = h.call("runtime.status", json!({}));
            if status["snapshot"]["control_operation"] == "services.start" {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        let start = Instant::now();
        let status: Value = ureq::get(&format!("http://127.0.0.1:{}/api/status", h.port))
            .set("Authorization", &format!("Bearer {}", h.token))
            .call()
            .unwrap()
            .into_json()
            .unwrap();
        assert_eq!(status["snapshot"]["control_operation"], "services.start");
        assert_eq!(
            mcp.call("runtime.status", json!({}))["result"]["isError"],
            false
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "read paths blocked behind startup"
        );
        assert_eq!(control.join().unwrap()["result"]["isError"], true);
    });
    assert!(h.call("runtime.status", json!({}))["snapshot"]["control_operation"].is_null());
}
#[test]
fn two_clients_share_leases_and_one_disconnect_does_not_stop_other() {
    let h = Harness::new();
    let mut a = McpClient::new(&h, "client-a");
    let mut b = McpClient::new(&h, "client-b");
    let list = a.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}));
    for t in list["result"]["tools"].as_array().unwrap() {
        assert_eq!(t["outputSchema"]["type"], "object");
        assert!(t["outputSchema"]["required"].is_array());
    }
    let one = a.call(
        "runtime.request",
        json!({"job_id":"a","agent":"a","requires":["demo"]}),
    )["result"]["structuredContent"]
        .clone();
    let two = b.call(
        "runtime.request",
        json!({"job_id":"b","agent":"b","requires":["demo"]}),
    )["result"]["structuredContent"]
        .clone();
    assert_eq!(one["status"], "READY");
    assert_eq!(two["status"], "READY");
    drop(a);
    assert_eq!(b.call("services.get",json!({"service_id":"demo"}))["result"]["structuredContent"]["leases"].as_array().unwrap().len(),2);
    let s = b.call("runtime.status", json!({}))["result"]["structuredContent"].clone();
    assert_eq!(s["mcp"]["clients"].as_array().unwrap().len(), 2);
    assert_eq!(
        s["mcp"]["tool_exposure"],
        "unknown_requires_client_verification"
    );
    for c in s["mcp"]["clients"].as_array().unwrap() {
        assert!(c["initialized_at"].is_number());
        assert!(c["last_successful_call_at"].is_number());
    }
    for service in s["services"].as_array().unwrap() {
        for p in service["processes"].as_array().unwrap() {
            assert!(
                ["phys_footprint", "rss_fallback", "rss"]
                    .contains(&p["memory_basis"].as_str().unwrap())
            );
        }
    }
    for lease in [one, two] {
        assert_eq!(
            b.call("runtime.release", json!({"runtime_id":lease["runtime_id"]}))["result"]["structuredContent"]
                ["status"],
            "RELEASED"
        );
    }
    b.call("runtime.cleanup", json!({}));
    assert_eq!(
        b.call("services.get", json!({"service_id":3}))["error"]["code"],
        -32602
    );
}

#[test]
fn bridge_survives_transport_error_and_token_rotation() {
    let mut h = Harness::new();
    let mut client = McpClient::new(&h, "restart-observer");
    h.child.kill().unwrap();
    h.child.wait().unwrap();
    assert_eq!(
        client.call("runtime.status", json!({}))["error"]["code"],
        -32000
    );
    h.child = Command::new(env!("CARGO_BIN_EXE_runtime-gatekeeper"))
        .arg("serve")
        .arg(h.dir.path().join("runtime.yaml"))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let new_token = fs::read_to_string(h.dir.path().join("state/token")).unwrap_or_default();
        if !new_token.is_empty() && new_token != h.token {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        client.call("runtime.status", json!({}))["result"]["isError"],
        false
    );
}

#[test]
fn observation_read_does_not_grant_a_lease_or_mutate_runtime_state() {
    let h = Harness::new();
    let state = h.dir.path().join("state");
    let before = fs::read(state.join("state.json")).unwrap();
    let events = fs::read(state.join("events.jsonl")).unwrap();
    let v = h.call("runtime.observe", json!({"service_id":"demo"}));
    assert_eq!(v["observation_only"], true);
    assert!(v["snapshot"]["sampled_at"].is_u64());
    assert_eq!(
        v["services"][0]["native_queue"]["reason"],
        "no_configured_source"
    );
    assert_eq!(
        v["system"]["pressure"]["source"],
        "sysctl:kern.memorystatus_vm_pressure_level"
    );
    assert_eq!(
        h.rpc("runtime.observe", json!({"service_id":"nope"}))["result"]["isError"],
        true
    );
    assert!(
        h.rpc("runtime.observe", json!({"action":"cleanup"}))
            .get("error")
            .is_some()
    );
    assert_eq!(before, fs::read(state.join("state.json")).unwrap());
    assert_eq!(events, fs::read(state.join("events.jsonl")).unwrap());
    assert!(TcpListener::bind(("127.0.0.1", h.service_port)).is_ok());
}

#[test]
fn observer_filters_catalog_and_refuses_direct_control_including_cleanup() {
    let h = Harness::new();
    let mut observer = McpClient::with_mode(&h, "local-admin", "mcp-observe");
    let list = observer.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
    let names: Vec<_> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "runtime.status",
            "runtime.observe",
            "services.list",
            "services.get",
            "jobs.list",
            "jobs.get"
        ]
    );
    let registry = observer.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"jobs.list","arguments":{}}}));
    let data = &registry["result"]["structuredContent"];
    assert_eq!(data["jobs"], json!([]));
    assert_eq!(
        data["evidence_scope"]["native_queue"],
        "unavailable_in_this_view"
    );
    let state_file = h.dir.path().join("state/state.json");
    let events = h.dir.path().join("state/events.jsonl");
    let before = (fs::read(&state_file).unwrap(), fs::read(&events).unwrap());
    for (name, args) in [
        ("runtime.cleanup", json!({})),
        (
            "runtime.request",
            json!({"job_id":"x","agent":"observer","requires":["demo"]}),
        ),
        ("runtime.release", json!({"runtime_id":"x"})),
        ("services.start", json!({"service_id":"demo"})),
        ("services.stop", json!({"service_id":"demo"})),
        ("services.restart", json!({"service_id":"demo"})),
    ] {
        let out = observer.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}}));
        assert_eq!(out["error"]["code"], -32602, "{out}");
    }
    assert_eq!(
        before,
        (fs::read(state_file).unwrap(), fs::read(events).unwrap())
    );
}

#[derive(Debug, PartialEq, serde::Deserialize)]
struct FixtureProcess {
    pid: u32,
    start_time: u64,
}

// Only the stable service fields participate in the before/after comparison.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct FixtureService {
    id: String,
    state: String,
    class: String,
    leases: Vec<Value>,
    processes: Vec<FixtureProcess>,
}

fn observer_inventory(h: &Harness, token: &str) -> BTreeMap<String, FixtureService> {
    let list = h.rpc_as(token, "services.list", json!({}));
    assert_eq!(list["result"]["isError"], false);
    let rows: Vec<FixtureService> =
        serde_json::from_value(list["result"]["structuredContent"]["services"].clone()).unwrap();
    rows.into_iter().map(|s| (s.id.clone(), s)).collect()
}

#[test]
fn direct_rpc_observer_cannot_mutate_and_admin_cleanup_only_stops_eligible_services() {
    // Each reader exits on EOF when the test drops its only writer, including
    // the service whose policy deliberately forbids Gatekeeper from stopping it.
    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join("fixture.pipe");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe)
        .unwrap();
    let cat = fs::canonicalize("/bin/cat").unwrap();
    // The external child waits on its own stdin. Its unique file argument
    // identifies it to discovery, even with other test suites running.
    let marker = dir.path().join("external-marker");
    fs::write(&marker, []).unwrap();
    let mut foreign = Command::new(&cat)
        .arg("-")
        .arg(&marker)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut extra = String::new();
    for (id, disposable, actions) in [
        ("idle", true, vec!["start", "stop", "restart"]),
        ("held", true, vec!["start", "stop"]),
        ("persistent", false, vec!["start", "stop"]),
        ("no-stop", true, vec!["start"]),
        ("foreign", true, vec!["start", "stop"]),
    ] {
        let mut config = json!({"mode":"managed", "command":[cat, pipe], "memory_bytes":0,
                                "disposable":disposable, "allowed_actions":actions});
        if id == "foreign" {
            config["match_executable"] = json!(cat);
            config["match_args"] = json!([marker]);
        }
        extra.push_str(&format!("  {id}: {config}\n"));
    }
    let h = Harness::with_extra_services(100, &extra);
    for id in ["idle", "persistent", "no-stop"] {
        h.call("services.start", json!({"service_id":id}));
    }
    let lease = h.call(
        "runtime.request",
        json!({"job_id":"held-job","agent":"test","requires":["held"],"memory_bytes":0}),
    );
    assert_eq!(lease["status"], "READY");

    let state = h.dir.path().join("state");
    let observer = fs::read_to_string(state.join("observer-token")).unwrap();
    assert!(!observer.is_empty() && observer != h.token);
    let ledger = || {
        (
            fs::read(state.join("state.json")).unwrap(),
            fs::read(state.join("events.jsonl")).unwrap(),
        )
    };
    let mut before = observer_inventory(&h, &observer);
    let running = ["idle", "held", "persistent", "no-stop", "foreign"];
    for id in running {
        assert_eq!(before[id].state, "running", "{id}");
        assert_eq!(before[id].processes.len(), 1, "{id}");
        if id != "held" {
            assert!(before[id].leases.is_empty(), "{id}");
        }
    }
    assert_eq!(before["foreign"].class, "discovered");
    assert_eq!(before["foreign"].processes[0].pid, foreign.id());
    assert_eq!(before["demo"].state, "stopped");
    assert_eq!(before["held"].leases[0]["runtime_id"], lease["runtime_id"]);
    assert_eq!(before["held"].leases[0]["status"], "READY");
    let jobs = || h.call("jobs.list", json!({}))["jobs"].clone();
    let original_jobs = jobs();
    let original_ledger = ledger();
    for (name, args) in [
        ("services.start", json!({"service_id":"demo"})),
        ("services.stop", json!({"service_id":"idle"})),
        ("services.restart", json!({"service_id":"idle"})),
        (
            "runtime.request",
            json!({"job_id":"observer-job","agent":"test","requires":["demo"],"memory_bytes":0}),
        ),
        ("runtime.release", json!({"runtime_id":lease["runtime_id"]})),
        ("runtime.cleanup", json!({})),
    ] {
        let reply = h.rpc_as(&observer, name, args);
        assert_eq!(
            reply["error"],
            json!({"code":-32602,"message":"Unknown tool"}),
            "{name}"
        );
        assert!(reply.get("result").is_none(), "{name}");
    }
    assert_eq!(observer_inventory(&h, &observer), before);
    assert_eq!(ledger(), original_ledger);
    assert_eq!(jobs(), original_jobs);
    assert!(TcpListener::bind(("127.0.0.1", h.service_port)).is_ok());

    let cleaned = h.call("runtime.cleanup", json!({}));
    assert_eq!(
        cleaned["results"],
        json!([{"service":"idle","result":"stopped"}])
    );
    // Check the OS process identities too: removing an entry from the
    // supervisor's inventory alone would not prove that cleanup stopped it.
    let pids = running.map(|id| sysinfo::Pid::from_u32(before[id].processes[0].pid));
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&pids), true);
    for (id, pid) in running.into_iter().zip(pids) {
        let same_process = system
            .process(pid)
            .is_some_and(|p| p.start_time() == before[id].processes[0].start_time);
        assert_eq!(same_process, id != "idle", "{id}");
    }
    let mut after = observer_inventory(&h, &observer);
    let stopped = after.remove("idle").unwrap();
    assert_eq!(stopped.state, "stopped");
    assert!(stopped.processes.is_empty());
    before.remove("idle").unwrap();
    assert_eq!(after, before);
    assert_eq!(jobs(), original_jobs);
    assert!(foreign.try_wait().unwrap().is_none());

    drop(writer);
    assert!(foreign.wait().unwrap().success());
}

#[test]
fn exclusive_group_baseline_and_transient_semantics() {
    let port_a = free_port();
    let port_b = free_port();
    let bin = env!("CARGO_BIN_EXE_runtime-gatekeeper");
    let extra = format!(
        "  grp_a:\n    mode: managed\n    command: ['{bin}', fixture, '{port_a}']\n    match_executable: '{bin}'\n    match_args: [fixture, '{port_a}']\n    port: {port_a}\n    memory_bytes: 1048576\n    exclusive_group: shared-grp\n    disposable: true\n    allowed_actions: [start, stop]\n  grp_b:\n    mode: managed\n    command: ['{bin}', fixture, '{port_b}']\n    match_executable: '{bin}'\n    match_args: [fixture, '{port_b}']\n    port: {port_b}\n    memory_bytes: 1048576\n    exclusive_group: shared-grp\n    disposable: true\n    allowed_actions: [start, stop]\n"
    );
    let mut h = Harness::with_extra_services(500, &extra);

    let first = h.call(
        "runtime.request",
        json!({"job_id":"grp-1","agent":"test","requires":["grp_a"]}),
    );
    assert_eq!(first["status"], "READY");

    let blocked = h.call(
        "runtime.request",
        json!({"job_id":"grp-2","agent":"test","requires":["grp_b"]}),
    );
    assert_eq!(blocked["status"], "BLOCKED_RESOURCE");
    assert_eq!(blocked["resource"], "exclusive_group");
    assert_eq!(blocked["transient"], true);
    assert_eq!(blocked["retry_after_secs"], 30);

    h.call(
        "runtime.release",
        json!({"runtime_id": first["runtime_id"]}),
    );

    // Verify a single job requiring two services in the same group succeeds, then
    // hold only grp_a across restart so grp_b hits INTERRUPTED exclusive conflict.
    let combined = h.call(
        "runtime.request",
        json!({"job_id":"grp-both","agent":"test","requires":["grp_a","grp_b"]}),
    );
    assert_eq!(combined["status"], "READY");
    h.call(
        "runtime.release",
        json!({"runtime_id": combined["runtime_id"]}),
    );
    let hold_a = h.call(
        "runtime.request",
        json!({"job_id":"grp-hold-a","agent":"test","requires":["grp_a"]}),
    );
    assert_eq!(hold_a["status"], "READY");

    // Restart daemon so grp-hold-a becomes INTERRUPTED; grp_b has no lease of its own,
    // so requesting grp_b hits the exclusive_group block with transient: false.
    h.child.kill().unwrap();
    h.child.wait().unwrap();
    h.child = Command::new(bin)
        .arg("serve")
        .arg(h.dir.path().join("runtime.yaml"))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let token = fs::read_to_string(h.dir.path().join("state/token")).unwrap();
        if !token.is_empty() && token != h.token {
            h.token = token;
            break;
        }
        assert!(Instant::now() < deadline, "daemon restart timed out");
        thread::sleep(Duration::from_millis(50));
    }

    let after_restart = h.call(
        "runtime.request",
        json!({"job_id":"grp-after-restart","agent":"test","requires":["grp_b"]}),
    );
    assert_eq!(after_restart["status"], "BLOCKED_RESOURCE");
    assert_eq!(after_restart["resource"], "exclusive_group");
    assert_eq!(after_restart["transient"], false);
    assert!(after_restart.get("retry_after_secs").is_none());

    h.call(
        "runtime.release",
        json!({"runtime_id": hold_a["runtime_id"]}),
    );
}

#[test]
fn memory_block_transient_boundary() {
    let h = Harness::new();
    let total = h.call("runtime.status", json!({}))["memory"]["total"]
        .as_u64()
        .unwrap();
    let impossible = h.call(
        "runtime.request",
        json!({"job_id":"mem-impossible","agent":"test","requires":["demo"],"memory_bytes":total}),
    );
    assert_eq!(impossible["status"], "BLOCKED_RESOURCE");
    assert_eq!(impossible["resource"], "memory");
    assert_eq!(impossible["transient"], false);
    assert!(impossible.get("retry_after_secs").is_none());

    let avail = h.call("runtime.status", json!({}))["memory"]["available"]
        .as_u64()
        .unwrap();
    let hold_bytes = (avail / 2).max(64 * 1024 * 1024);
    let holder = h.call(
        "runtime.request",
        json!({"job_id":"mem-holder","agent":"test","requires":["demo"],"memory_bytes":hold_bytes}),
    );
    assert_eq!(holder["status"], "READY");

    let wait_bytes = (avail * 4 / 5).max(128 * 1024 * 1024);
    let waiter = h.call(
        "runtime.request",
        json!({"job_id":"mem-waiter","agent":"test","requires":["demo"],"memory_bytes":wait_bytes}),
    );
    assert_eq!(waiter["status"], "BLOCKED_RESOURCE");
    assert_eq!(waiter["resource"], "memory");
    assert_eq!(waiter["transient"], true);
    assert_eq!(waiter["retry_after_secs"], 30);

    h.call(
        "runtime.release",
        json!({"runtime_id": holder["runtime_id"]}),
    );
}

#[test]
fn fixture_exits_when_parent_dies() {
    let port = free_port();
    let bin = env!("CARGO_BIN_EXE_runtime-gatekeeper");
    let mut sh = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("'{bin}' fixture {port} & read _"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = sh.stdin.take().unwrap();
    // Wait until the fixture has actually bound the loopback port while shell is alive.
    let bind_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        assert!(
            Instant::now() < bind_deadline,
            "fixture failed to bind port"
        );
        thread::sleep(Duration::from_millis(20));
    }
    drop(stdin);
    let _ = sh.wait().unwrap();

    let release_deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            drop(listener);
            break;
        }
        assert!(
            Instant::now() < release_deadline,
            "orphaned fixture kept port bound after parent exited"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn runtime_status_projects_non_released_jobs_and_preserves_jobs_list() {
    let h = Harness::new();
    let req = h.call(
        "runtime.request",
        json!({"job_id":"proj-rel-1","agent":"test","requires":["demo"]}),
    );
    assert_eq!(req["status"], "READY");
    let rid = req["runtime_id"].as_str().unwrap().to_string();
    let rel = h.call("runtime.release", json!({"runtime_id": rid}));
    assert_eq!(rel["status"], "RELEASED");

    let active = h.call(
        "runtime.request",
        json!({"job_id":"proj-act-1","agent":"test","requires":["demo"]}),
    );
    assert_eq!(active["status"], "READY");

    let blocked = h.call(
        "runtime.request",
        json!({"job_id":"proj-blk-1","agent":"test","requires":["demo"],"memory_bytes":u64::MAX - 1048576}),
    );
    assert_eq!(blocked["status"], "BLOCKED_RESOURCE");

    let st = h.call("runtime.status", json!({}));
    let st_jobs = st["jobs"].as_array().unwrap();
    assert!(
        st_jobs
            .iter()
            .all(|j| j["status"].as_str() != Some("RELEASED")),
        "runtime.status.jobs must omit RELEASED jobs"
    );
    assert!(
        st_jobs
            .iter()
            .any(|j| j["request"]["job_id"] == "proj-act-1"),
        "runtime.status.jobs must keep active READY jobs"
    );
    assert!(
        st_jobs
            .iter()
            .any(|j| j["request"]["job_id"] == "proj-blk-1" && j["status"] == "BLOCKED_RESOURCE"),
        "runtime.status.jobs must keep BLOCKED_RESOURCE jobs"
    );
    assert!(st["jobs_summary"]["released"].as_u64().unwrap() >= 1);
    assert!(st["jobs_summary"]["active"].as_u64().unwrap() >= 2);
    assert!(st["jobs_summary"]["non_released"].as_u64().unwrap() >= 2);
    assert_eq!(
        st_jobs.len() as u64,
        st["jobs_summary"]["non_released"].as_u64().unwrap()
    );
    assert!(st["jobs_summary"]["holding_lease"].as_u64().unwrap() >= 1);
    assert!(st["jobs_summary"]["blocked"].as_u64().unwrap() >= 1);
    assert!(
        st["jobs_summary"]["holding_lease"].as_u64().unwrap()
            + st["jobs_summary"]["blocked"].as_u64().unwrap()
            <= st["jobs_summary"]["non_released"].as_u64().unwrap()
    );
    assert_eq!(
        st["jobs_summary"]["total"].as_u64().unwrap(),
        st["jobs_summary"]["non_released"].as_u64().unwrap()
            + st["jobs_summary"]["released"].as_u64().unwrap()
    );
    let by_status = st["jobs_summary"]["by_status"].as_object().unwrap();
    assert!(
        by_status
            .get("BLOCKED_RESOURCE")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            >= 1
    );
    assert!(by_status.get("READY").and_then(|v| v.as_u64()).unwrap_or(0) >= 1);
    assert!(
        by_status
            .get("RELEASED")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            >= 1
    );
    let by_status_sum: u64 = by_status.values().map(|v| v.as_u64().unwrap()).sum();
    assert_eq!(by_status_sum, st["jobs_summary"]["total"].as_u64().unwrap());

    // Default jobs.list({}) omits RELEASED and matches runtime.status jobs_summary.
    let jl_default = h.call("jobs.list", json!({}));
    let jl_default_jobs = jl_default["jobs"].as_array().unwrap();
    assert!(
        jl_default_jobs
            .iter()
            .all(|j| j["status"].as_str() != Some("RELEASED")),
        "jobs.list default must omit RELEASED jobs"
    );
    assert_eq!(jl_default["jobs_summary"], st["jobs_summary"]);
    assert_eq!(jl_default["returned"].as_u64().unwrap(), jl_default_jobs.len() as u64);
    assert_eq!(jl_default["truncated"], false);

    // include_released=true restores historical RELEASED rows.
    let jl_all = h.call("jobs.list", json!({"include_released": true}));
    let jl_all_jobs = jl_all["jobs"].as_array().unwrap();
    assert!(
        jl_all_jobs
            .iter()
            .any(|j| j["request"]["job_id"] == "proj-rel-1" && j["status"] == "RELEASED"),
        "jobs.list include_released=true must retain RELEASED jobs"
    );
    assert_eq!(
        jl_all_jobs.len() as u64,
        st["jobs_summary"]["total"].as_u64().unwrap()
    );

    // status filters work for active and RELEASED statuses (auto-including released for RELEASED).
    let jl_ready = h.call("jobs.list", json!({"status": "READY"}));
    assert!(
        jl_ready["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|j| j["status"] == "READY")
    );
    assert!(
        jl_ready["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["request"]["job_id"] == "proj-act-1")
    );
    let jl_rel = h.call("jobs.list", json!({"status": "RELEASED"}));
    assert!(
        jl_rel["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|j| j["status"] == "RELEASED")
    );
    assert!(
        jl_rel["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["request"]["job_id"] == "proj-rel-1")
    );

    // limit truncates returned rows while preserving full jobs_summary counts.
    let jl_lim = h.call("jobs.list", json!({"include_released": true, "limit": 1}));
    assert_eq!(jl_lim["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(jl_lim["returned"], 1);
    assert_eq!(jl_lim["truncated"], true);
    assert_eq!(jl_lim["jobs_summary"], st["jobs_summary"]);

    // Invalid arguments are rejected cleanly with -32602.
    for bad in [
        json!({"limit": 0}),
        json!({"include_released": "true"}),
        json!({"unknown_key": 1}),
    ] {
        let reply = h.rpc_as(&h.token, "jobs.list", bad.clone());
        assert_eq!(reply["error"]["code"], -32602, "{bad}");
    }

    h.call(
        "runtime.release",
        json!({"runtime_id": active["runtime_id"]}),
    );
}

#[test]
fn group_isolation_threshold_across_groups_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let port_heavy = free_port();
    let port_light = free_port();
    let bin = env!("CARGO_BIN_EXE_runtime-gatekeeper");
    let yaml = format!(
        "port: {port}\nstate_dir: state\nsafety_margin_bytes: 0\nblock_on_memory_pressure: false\ngroup_isolation_rules:\n  - when_group: heavy-grp\n    min_memory_bytes: 134217728\n    blocks_groups: [light-grp]\nservices:\n  heavy:\n    mode: managed\n    command: ['{bin}', fixture, '{port_heavy}']\n    match_executable: '{bin}'\n    match_args: [fixture, '{port_heavy}']\n    port: {port_heavy}\n    memory_bytes: 16777216\n    exclusive_group: heavy-grp\n    disposable: true\n    allowed_actions: [start, stop]\n  light:\n    mode: managed\n    command: ['{bin}', fixture, '{port_light}']\n    match_executable: '{bin}'\n    match_args: [fixture, '{port_light}']\n    port: {port_light}\n    memory_bytes: 16777216\n    exclusive_group: light-grp\n    disposable: true\n    allowed_actions: [start, stop]\n"
    );
    fs::write(dir.path().join("runtime.yaml"), yaml).unwrap();
    let child = Command::new(bin)
        .arg("serve")
        .arg(dir.path().join("runtime.yaml"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let token = loop {
        if let Ok(t) = fs::read_to_string(dir.path().join("state/token"))
            && !t.is_empty()
        {
            break t;
        }
        assert!(Instant::now() < deadline, "daemon start timed out");
        thread::sleep(Duration::from_millis(50));
    };
    let mut h = Harness {
        child,
        dir,
        port,
        token,
        service_port: port_heavy,
    };

    // Below threshold (16 MiB + 64 MiB = 80 MiB < 128 MiB): coexist.
    let h_small = h.call(
        "runtime.request",
        json!({"job_id":"iso-h-small","agent":"test","requires":["heavy"],"memory_bytes":67108864}),
    );
    assert_eq!(h_small["status"], "READY");
    let l_small = h.call(
        "runtime.request",
        json!({"job_id":"iso-l-small","agent":"test","requires":["light"],"memory_bytes":1048576}),
    );
    assert_eq!(l_small["status"], "READY");
    h.call(
        "runtime.release",
        json!({"runtime_id": h_small["runtime_id"]}),
    );
    h.call(
        "runtime.release",
        json!({"runtime_id": l_small["runtime_id"]}),
    );
    h.call("runtime.cleanup", json!({}));

    // Forward block at exact threshold (16 MiB + 112 MiB == 128 MiB); light stays stopped.
    let h_big = h.call(
        "runtime.request",
        json!({"job_id":"iso-h-big","agent":"test","requires":["heavy"],"memory_bytes":117440512}),
    );
    assert_eq!(h_big["status"], "READY");
    let l_blocked = h.call(
        "runtime.request",
        json!({"job_id":"iso-l-wait","agent":"test","requires":["light"],"memory_bytes":1048576}),
    );
    assert_eq!(l_blocked["status"], "BLOCKED_RESOURCE");
    assert_eq!(l_blocked["resource"], "group_isolation");
    assert_eq!(l_blocked["transient"], true);
    assert_eq!(l_blocked["retry_after_secs"], 30);
    assert_eq!(
        l_blocked["protected"][0]["direction"],
        "active_heavy_blocks_request"
    );
    assert!(TcpListener::bind(("127.0.0.1", port_light)).is_ok());

    // Release heavy -> stop idle heavy so restart only leaves light INTERRUPTED -> retry exact same job_id -> READY.
    h.call("runtime.release", json!({"runtime_id": h_big["runtime_id"]}));
    h.call("runtime.cleanup", json!({}));
    let l_ready = h.call(
        "runtime.request",
        json!({"job_id":"iso-l-wait","agent":"test","requires":["light"],"memory_bytes":1048576}),
    );
    assert_eq!(l_ready["status"], "READY");

    // Reverse block: incoming heavy blocked by active light.
    let h_rev = h.call(
        "runtime.request",
        json!({"job_id":"iso-h-rev","agent":"test","requires":["heavy"],"memory_bytes":117440512}),
    );
    assert_eq!(h_rev["status"], "BLOCKED_RESOURCE");
    assert_eq!(h_rev["resource"], "group_isolation");
    assert_eq!(h_rev["transient"], true);
    assert_eq!(h_rev["retry_after_secs"], 30);
    assert_eq!(
        h_rev["protected"][0]["direction"],
        "request_heavy_blocked_by_active"
    );

    // Restart daemon so active light becomes INTERRUPTED -> transient: false, no retry_after_secs.
    // The `fixture` subcommand runs a 500ms parent-death watchdog, so orphaned children exit after kill.
    h.child.kill().unwrap();
    h.child.wait().unwrap();
    h.child = Command::new(bin)
        .arg("serve")
        .arg(h.dir.path().join("runtime.yaml"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let restart_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let next_token = fs::read_to_string(h.dir.path().join("state/token")).unwrap_or_default();
        if !next_token.is_empty() && next_token != h.token {
            h.token = next_token;
            break;
        }
        assert!(
            Instant::now() < restart_deadline,
            "daemon restart timed out"
        );
        thread::sleep(Duration::from_millis(50));
    }

    let after_restart = h.call(
        "runtime.request",
        json!({"job_id":"iso-h-after-restart","agent":"test","requires":["heavy"],"memory_bytes":117440512}),
    );
    assert_eq!(after_restart["status"], "BLOCKED_RESOURCE");
    assert_eq!(after_restart["resource"], "group_isolation");
    assert_eq!(after_restart["transient"], false);
    assert!(after_restart.get("retry_after_secs").is_none());

    h.call(
        "runtime.release",
        json!({"runtime_id": l_ready["runtime_id"]}),
    );
}
