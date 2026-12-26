use anyhow::Result;
use serde_json::{Value, json};

fn tools(observer: bool) -> Value {
    let names = [
        "runtime.status",
        "runtime.observe",
        "runtime.request",
        "runtime.release",
        "services.list",
        "services.get",
        "services.start",
        "services.stop",
        "services.restart",
        "jobs.list",
        "jobs.get",
        "runtime.cleanup",
    ];
    json!(names.iter().filter(|name| !observer || read_only(name)).map(|name|{
        let (properties,required,description)=match *name {
            "runtime.observe"=>(json!({"service_id":{"type":"string","minLength":1,"maxLength":128}}),json!([]),"Read resource evidence. For service activity, idle, unload or concurrency questions, pass the registered service_id to get native_queue running/pending, attributed memory, reservations and availability. This read never grants admission."),
            "runtime.request"=>(json!({"job_id":{"type":"string","minLength":1,"maxLength":128},"agent":{"type":"string","minLength":1,"maxLength":128},"requires":{"type":"array","items":{"type":"string"},"minItems":1},"memory_bytes":{"type":"integer","minimum":0,"description":"Measured additional job memory in bytes. Omit if unknown; READY then has memory_assurance=unknown."},"allow_start":{"type":"boolean","description":"Allow Gatekeeper to auto-start stopped managed services (default true). Set false to fail closed with BLOCKED_SERVICE if any required service is stopped."}}),json!(["job_id","agent","requires"]),"Acquire a runtime lease. Service dependencies expand automatically; exclusive groups block concurrent work. Returns READY, BLOCKED_RESOURCE or BLOCKED_SERVICE; never evicts work."),
            "runtime.release"=>(json!({"runtime_id":{"type":"string"}}),json!(["runtime_id"]),"Release a runtime lease. Does not stop shared services."),
            "services.get"=>(json!({"service_id":{"type":"string"}}),json!(["service_id"]),"Read registered service ownership, leases and process usage. For native activity use runtime.observe with service_id."),
            "services.start"|"services.stop"|"services.restart"=>(json!({"service_id":{"type":"string"}}),json!(["service_id"]),"Control a registered managed service with an allowed action and no protecting leases."),
            "jobs.get"=>(json!({"job_id":{"type":"string"}}),json!(["job_id"]),"Read one job and its runtime lease."),
            "runtime.cleanup"=>(json!({}),json!([]),"Stop only daemon-owned disposable services with no leases and allowed stop action."),
            "runtime.status"=>(json!({}),json!([]),"Read host and Gatekeeper registry status. The jobs array contains non-RELEASED work orders only, while jobs_summary reports total, non_released, holding_lease (READY/INTERRUPTED), blocked, and released counts. Native queue and graphics memory are unavailable here. For an individual service use runtime.observe with service_id if listed."),
            "jobs.list"=>(json!({
                "include_released":{"type":"boolean","description":"Include historical RELEASED work orders. Defaults to false (non-RELEASED only)."},
                "status":{"type":"string","minLength":1,"maxLength":64,"description":"Filter work orders to an exact status (e.g. READY, BLOCKED_RESOURCE, RELEASED)."},
                "limit":{"type":"integer","minimum":1,"maximum":5000,"description":"Maximum number of matching work orders to return in jobs."}
            }),json!([]),"List work orders registered with Gatekeeper. Defaults to non-RELEASED work orders plus jobs_summary; pass include_released=true, status, or limit for historical or filtered rows. An empty jobs array says nothing about the native engine queue. Read runtime.observe with service_id for native activity."),
            "services.list"=>(json!({}),json!([]),"List registered services, leases and process ownership. Read runtime.observe with service_id for a native queue sample."),
            _=>unreachable!("tool catalog is exhaustive")
        };
        json!({"name":name,"description":description,"outputSchema":output_schema(name),"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},"annotations":{"readOnlyHint":read_only(name),"openWorldHint":false}})
    }).collect::<Vec<_>>())
}
pub fn rpc(
    observer: bool,
    mut call: impl FnMut(&str, Value) -> Result<Value>,
    v: Value,
) -> Option<Value> {
    let id = v.get("id").cloned();
    if v["jsonrpc"] != "2.0" || !v["method"].is_string() {
        return Some(error(id.unwrap_or(Value::Null), -32600, "Invalid Request"));
    }
    let method = v["method"].as_str().unwrap();
    let id = id?;
    let result = match method {
        "initialize" => {
            json!({"protocolVersion":match v["params"]["protocolVersion"].as_str(){Some("2024-11-05")=>"2024-11-05",Some("2025-11-25")=>"2025-11-25",_=>"2025-06-18"},"capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"runtime-gatekeeper","version":env!("CARGO_PKG_VERSION")},"instructions":if observer {"Read-only resource observation. Inspect evidence; refer service controls to a separately authorized work order."} else {"Use runtime.request with a stable job_id and runtime.release on completion. If BLOCKED_RESOURCE has transient:true, retry the exact same job_id and arguments after retry_after_secs (at least 30s; agents should use scheduled waits, not tight loops, up to 30m) instead of interrupting the human. Report BLOCKED_SERVICE or transient:false to the human. Never evict other work."}})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":tools(observer)}),
        "tools/call" => {
            let name = v["params"]["name"].as_str().unwrap_or("");
            let args = v["params"].get("arguments").cloned().unwrap_or(json!({}));
            let catalog = tools(observer);
            let Some(tool) = catalog
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
            else {
                return Some(error(id, -32602, "Unknown tool"));
            };
            let schema = &tool["inputSchema"];
            let valid = args.as_object().is_some_and(|a| {
                a.iter().all(|(k, v)| {
                    schema["properties"]
                        .get(k)
                        .is_some_and(|rule| valid_value(v, rule))
                }) && schema["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|k| a.contains_key(k.as_str().unwrap()))
            });
            if !valid {
                return Some(error(id, -32602, "Invalid tool arguments"));
            }
            match call(name, args) {
                Ok(result) => {
                    json!({"content":[{"type":"text","text":result.to_string()}],"structuredContent":result,"isError":false})
                }
                Err(e) => json!({"content":[{"type":"text","text":e.to_string()}],"isError":true}),
            }
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}
pub fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub fn read_only(name: &str) -> bool {
    matches!(
        name,
        "runtime.observe"
            | "runtime.status"
            | "services.list"
            | "services.get"
            | "jobs.list"
            | "jobs.get"
    )
}
fn jobs_summary_schema() -> Value {
    json!({
        "type":"object",
        "required":["total","active","non_released","holding_lease","blocked","released","by_status"],
        "properties":{
            "total":{"type":"integer"},
            "active":{"type":"integer"},
            "non_released":{"type":"integer"},
            "holding_lease":{"type":"integer"},
            "blocked":{"type":"integer"},
            "released":{"type":"integer"},
            "by_status":{"type":"object"}
        },
        "additionalProperties":true
    })
}
fn output_schema(name: &str) -> Value {
    let properties = match name {
        "runtime.observe" => {
            json!({"version":{"const":1},"observation_only":{"const":true},"snapshot":{"type":"object"},"system":{"type":"object"},"process_accounting":{"type":"object"},"reservations":{"type":"object"},"services":{"type":"array"}})
        }
        "runtime.status" => {
            json!({
                "resources":{"type":"object","required":["system","process_accounting"]},
                "snapshot":{"type":"object","required":["id","sampled_at","age_ms","stale"]},
                "memory":{"type":"object"},
                "services":{"type":"array"},
                "jobs":{"type":"array"},
                "jobs_summary":jobs_summary_schema(),
                "unknown":{"type":"array"}
            })
        }
        "services.list" => json!({"services":{"type":"array"}}),
        "jobs.list" => json!({
            "jobs":{"type":"array"},
            "jobs_summary":jobs_summary_schema(),
            "returned":{"type":"integer"},
            "truncated":{"type":"boolean"}
        }),
        "services.get" => json!({"id":{"type":"string"},"state":{"type":"string"}}),
        "jobs.get" => json!({"runtime_id":{"type":"string"},"status":{"type":"string"}}),
        "runtime.cleanup" => json!({"results":{"type":"array"}}),
        "runtime.request" => {
            return json!({"type":"object","required":["status"],"properties":{
            "status":{"type":"string"}, "runtime_id":{"type":"string"}, "resource":{"type":"string"},
            "transient":{"type":"boolean"}, "retry_after_secs":{"type":"integer"},
            "required":{"type":["integer","null"]}, "available":{"type":["integer","null"]}, "shortfall":{"type":["integer","null"]},
            "reclaimable":{"type":"array"}, "protected":{"type":"array"}, "memory_assurance":{"type":"string"}
        },"additionalProperties":true});
        }
        _ => json!({"status":{"type":"string"}}),
    };
    let required: Vec<_> = properties.as_object().unwrap().keys().cloned().collect();
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":true})
}

fn valid_value(value: &Value, schema: &Value) -> bool {
    match schema["type"].as_str() {
        Some("string") => value.as_str().is_some_and(|s| {
            let len = s.chars().count() as u64;
            schema["minLength"].as_u64().is_none_or(|min| len >= min)
                && schema["maxLength"].as_u64().is_none_or(|max| len <= max)
        }),
        Some("boolean") => value.is_boolean(),
        Some("integer") => value.as_u64().is_some_and(|n| {
            schema["minimum"].as_u64().is_none_or(|min| n >= min)
                && schema["maximum"].as_u64().is_none_or(|max| n <= max)
        }),
        Some("array") => value.as_array().is_some_and(|a| {
            schema["minItems"]
                .as_u64()
                .is_none_or(|min| a.len() as u64 >= min)
                && a.iter().all(|v| valid_value(v, &schema["items"]))
        }),
        _ => false,
    }
}
