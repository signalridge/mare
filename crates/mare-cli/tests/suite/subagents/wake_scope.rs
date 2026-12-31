//! Regression tests ensuring agent turns and background subagent watchers never inherit
//! the calling tool's execution context (`exec_ctx`, frozen sandbox policy, cwd, or cancel tokens).

use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const WAIT_TIMEOUT_MS: u64 = 60_000;

struct StubServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_body(stream: &mut std::net::TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let first_line = head.lines().next().unwrap_or("").to_string();
    let content_len = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
        })
        .unwrap_or(0);
    while buf.len() - header_end < content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..(header_end + content_len).min(buf.len())]).to_string();
    Some((first_line, body))
}

fn responses_sse(text: Option<&str>, calls: &[(&str, Value)], id: &str, in_tok: u64, out_tok: u64) -> Vec<u8> {
    let mut items = Vec::new();
    if calls.is_empty() {
        items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text.unwrap_or("") }],
        }));
    } else {
        for (i, (name, args)) in calls.iter().enumerate() {
            items.push(json!({
                "type": "function_call",
                "id": format!("fc_{id}_{i}"),
                "call_id": format!("c_{id}_{i}"),
                "name": name,
                "arguments": serde_json::to_string(args).unwrap(),
            }));
        }
    }
    let mut events = Vec::new();
    if calls.is_empty() {
        events.push(json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "content_index": 0,
            "item_id": format!("m_{id}"),
            "delta": text.unwrap_or(""),
        }));
    }
    for (i, item) in items.iter().enumerate() {
        events.push(json!({
            "type": "response.output_item.done",
            "output_index": i,
            "item": item,
        }));
    }
    events.push(json!({
        "type": "response.completed",
        "response": {
            "id": id,
            "usage": { "input_tokens": in_tok, "output_tokens": out_tok },
        }
    }));
    let mut sse = String::new();
    for ev in events {
        sse.push_str("data: ");
        sse.push_str(&serde_json::to_string(&ev).unwrap());
        sse.push_str("\n\n");
    }
    sse.into_bytes()
}

fn start_stub<F>(handler: F) -> StubServer
where
    F: Fn(&Value) -> (Option<String>, Vec<(String, Value)>, u64, u64) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let handler = Arc::new(handler);
    let handle = std::thread::spawn(move || {
        let mut seq = 0usize;
        for stream in listener.incoming() {
            if stop_bg.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let handler_conn = handler.clone();
            seq += 1;
            let id = seq;
            std::thread::spawn(move || {
                let Some((first_line, body)) = read_http_body(&mut stream) else { return };
                if !first_line.starts_with("POST ") {
                    let _ =
                        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                }
                let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let (text, calls, in_tok, out_tok) = handler_conn(&parsed);
                let owned_calls: Vec<(&str, Value)> = calls.iter().map(|(n, a)| (n.as_str(), a.clone())).collect();
                let sse = responses_sse(text.as_deref(), &owned_calls, &format!("r{id}"), in_tok, out_tok);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&sse);
                let _ = stream.flush();
            });
        }
    });
    StubServer { port, stop, handle: Some(handle) }
}

fn extract_value_text(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            arr.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

fn item_text(item: &Value) -> String {
    let from_content = extract_value_text(item.get("content"));
    if !from_content.is_empty() { from_content } else { extract_value_text(item.get("output")) }
}

fn input_text(req: &Value) -> String {
    req.get("input")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(item_text).collect::<Vec<_>>().join("\n"))
        .unwrap_or_default()
}

fn started_job_id(req: &Value) -> Option<String> {
    let items = req.get("input").and_then(Value::as_array)?;
    for item in items {
        if item.get("type").and_then(Value::as_str) == Some("function_call_output") {
            let out = item_text(item);
            if let Some(rest) = out.split("Started background job ").nth(1) {
                let id = rest.split(['.', ' ', '\n']).next().unwrap_or("");
                if !id.is_empty() {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn is_job_completion_notice(req: &Value) -> bool {
    let Some(last) = req.get("input").and_then(Value::as_array).and_then(|items| items.last()) else {
        return false;
    };
    if last.get("type").and_then(Value::as_str) == Some("function_call_output") {
        return false;
    }
    let text = item_text(last);
    match started_job_id(req) {
        Some(id) => text.contains(&format!("[background job {id} finished:")),
        None => text.contains("[background job ") && text.contains(" finished:"),
    }
}

fn last_is_tool_output(req: &Value) -> bool {
    req.get("input")
        .and_then(Value::as_array)
        .and_then(|items| items.last())
        .and_then(|last| last.get("type"))
        .and_then(Value::as_str)
        == Some("function_call_output")
}

fn write_stub_provider_init(env: &TestEnv, port: u16, preset: &str) {
    let cfg_dir = env.home.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("init.lua"),
        format!(
            r#"mare.setup({{
    model = "deepseek/deepseek-flash",
    plugins = {{
        llm = {{ models_dev = false }},
        permissions = {{ enabled = true, preset = "{preset}" }},
    }},
}})
mare.provider("deepseek", {{
    base_url = "http://127.0.0.1:{port}",
    api_key = "stub-key",
}})"#
        ),
    )
    .unwrap();
}

/// Regression: under READ (`read-only`) with a provider on `http://127.0.0.1`, a background
/// subagent finishes and wakes the parent via `agent:notify(..., { wake = true })`.
/// The woken turn must reach the provider over HTTP without inheriting the `subagent` tool call's
/// frozen read-only sandbox, and the watcher must save the child's `end` record with its usage.
#[tokio::test]
async fn read_only_subagent_wake_reaches_local_http_provider_and_saves_end_record() {
    local(async {
        let server = start_stub(|req| {
            let txt = input_text(req);
            if txt.contains("CHILDTASK") && !txt.contains("spawn child") {
                return (Some("CHILD_DONE_TOKEN".into()), vec![], 120, 15);
            }
            if txt.contains("CHILD_DONE_TOKEN") {
                return (Some("PARENT_ANSWERED_CHILD".into()), vec![], 80, 10);
            }
            if last_is_tool_output(req) {
                return (Some("Waiting for child.".into()), vec![], 50, 5);
            }
            if txt.contains("spawn child") {
                return (
                    None,
                    vec![(
                        "subagent".into(),
                        json!({
                            "prompt": "CHILDTASK report back",
                            "description": "helper child",
                            "wait": false,
                        }),
                    )],
                    40,
                    8,
                );
            }
            (Some("unexpected".into()), vec![], 10, 1)
        });

        let env = TestEnv::new().await;
        write_stub_provider_init(&env, server.port, "read-only");
        let h = env.host().builtins(&["subagent", "agents"]).user_config(true).build().await;
        expose(&h);

        let report_raw: String = eval(
            &h,
            &format!(
                r#"
                local A = C.cordis:get("agent")
                local S = C.cordis:get("session")
                local wake_turns = {{}}
                local unsub_start = C.cordis:on("turn/started", function(ev)
                    if ev and ev.trigger == "notification" then
                        wake_turns[#wake_turns + 1] = {{ turn_id = ev.turn_id }}
                    end
                end)
                local wake_done = nil
                local unsub_end = C.cordis:on("turn/completed", function(ev)
                    for _, wt in ipairs(wake_turns) do
                        if wt.turn_id == ev.turn_id then
                            wake_done = ev
                        end
                    end
                end)
                local first = A:wait(A:prompt("spawn child").turn_id)
                local deadline = mare.task.clock() + {WAIT_TIMEOUT_MS}
                local end_rec = nil
                while mare.task.clock() < deadline do
                    for _, r in ipairs(require("mare_lib").all_records(S, "subagent") or {{}}) do
                        if r.event == "end" then
                            end_rec = r
                        end
                    end
                    if wake_done and end_rec then
                        break
                    end
                    mare.task.sleep(20)
                end
                unsub_start()
                unsub_end()
                return mare.json.encode({{
                    first_status = first.status,
                    first_error = first.error,
                    wake_count = #wake_turns,
                    wake_status = wake_done and wake_done.status or "missing",
                    wake_text = wake_done and wake_done.text or "",
                    wake_error = wake_done and wake_done.error and wake_done.error.message or "",
                    end_status = end_rec and end_rec.status or "missing",
                    end_tokens = end_rec and end_rec.tokens or 0,
                }})
                "#
            ),
        )
        .await;
        h.shutdown().await;

        let report: Value = serde_json::from_str(&report_raw).unwrap();
        assert_eq!(report["first_status"], "completed", "{report}");
        assert_eq!(report["wake_error"], "", "woken turn must not fail with sandbox denial: {report}");
        assert_eq!(report["wake_count"], 1, "{report}");
        assert_eq!(report["wake_status"], "completed", "{report}");
        assert_eq!(report["wake_text"], "PARENT_ANSWERED_CHILD", "{report}");
        assert_eq!(report["end_status"], "completed", "subagent end record must be saved: {report}");
        assert!(
            report["end_tokens"].as_u64().unwrap_or(0) >= 135,
            "subagent end record must save child usage tokens: {report}"
        );
    })
    .await;
}

/// Regression: under READ (`read-only`) with a provider on `http://127.0.0.1`, a background bash
/// job finishing wakes the parent via `agent:notify(..., { wake = true })`; the woken turn reaches
/// the provider over HTTP without inheriting any tool execution context.
#[tokio::test]
async fn read_only_background_job_wake_reaches_local_http_provider() {
    local(async {
        let env = TestEnv::new().await;
        // Use a relative flag filename (matching background_jobs.rs) so POSIX paths work under
        // Git Bash on Windows as well as on Linux and macOS.
        let flag_name = "job_go.flag";
        let flag_file = env.cwd.join(flag_name);
        let server = start_stub(move |req| {
            if is_job_completion_notice(req) {
                return (Some("PARENT_ANSWERED_JOB".into()), vec![], 60, 8);
            }
            let txt = input_text(req);
            if last_is_tool_output(req) {
                return (Some("Job started.".into()), vec![], 40, 4);
            }
            if txt.contains("run bg job") {
                return (
                    None,
                    vec![(
                        "bash".into(),
                        json!({
                            "command": format!("while [ ! -f {flag_name} ]; do sleep 0.05; done; echo JOB_DONE_MARKER"),
                            "run_in_background": true,
                            "description": "marker job",
                        }),
                    )],
                    30,
                    6,
                );
            }
            (Some("unexpected".into()), vec![], 10, 1)
        });

        write_stub_provider_init(&env, server.port, "read-only");
        let h = env.host().builtins(&["jobs"]).user_config(true).build().await;
        expose(&h);
        global(&h, "FLAG_FILE", flag_file.to_string_lossy().to_string());

        let report_raw: String = eval(
            &h,
            &format!(
                r#"
                local A = C.cordis:get("agent")
                local J = C.cordis:get("jobs")
                local approvals = 0
                -- Under backends that cannot block the network (default Windows tier), read-only
                -- asks before every shell command. Approve once as the user would; on Linux/macOS
                -- no prompt is raised and this voter simply never runs.
                local unsub_approve = C.cordis:get("policy"):voter("tool/approval", function(call)
                    if call and call.name == "bash" and approvals == 0 then
                        approvals = approvals + 1
                        return {{ decision = "allow", source = "user" }}
                    end
                end)
                local wake_turns = {{}}
                local unsub_start = C.cordis:on("turn/started", function(ev)
                    if ev and ev.trigger == "notification" then
                        wake_turns[#wake_turns + 1] = {{ turn_id = ev.turn_id }}
                    end
                end)
                local wake_done = nil
                local unsub_end = C.cordis:on("turn/completed", function(ev)
                    for _, wt in ipairs(wake_turns) do
                        if wt.turn_id == ev.turn_id then
                            wake_done = ev
                        end
                    end
                end)
                local first = A:wait(A:prompt("run bg job").turn_id)
                local bash_result = nil
                for _, m in ipairs(first.messages or {{}}) do
                    if m.role == "tool_result" and m.tool_name == "bash" then
                        bash_result = {{
                            is_error = m.is_error == true,
                            content = m.content,
                        }}
                    end
                end
                local job_list = J:list().data or {{}}
                local job_id = job_list[1] and job_list[1].job_id or nil
                local function find_job_notice(msgs)
                    for _, m in ipairs(msgs or {{}}) do
                        if m.notification then
                            local text = ""
                            if type(m.content) == "string" then
                                text = m.content
                            elseif type(m.content) == "table" then
                                local parts = {{}}
                                for _, b in ipairs(m.content) do
                                    if type(b) == "table" and type(b.text) == "string" then
                                        parts[#parts + 1] = b.text
                                    end
                                end
                                text = table.concat(parts, "\n")
                            end
                            if
                                (job_id and text:find("[background job " .. job_id .. " finished:", 1, true))
                                or (not job_id and text:find("[background job ", 1, true) and text:find(" finished:", 1, true))
                            then
                                return text
                            end
                        end
                    end
                    return nil
                end
                local first_notice = find_job_notice(first.messages)
                if not bash_result or bash_result.is_error or #job_list == 0 then
                    unsub_approve()
                    unsub_start()
                    unsub_end()
                    return mare.json.encode({{
                        first_status = first.status,
                        approvals = approvals,
                        bash_result = bash_result,
                        job_count = #job_list,
                        job_id = job_id or "",
                        first_turn_saw_notice = first_notice ~= nil,
                        job_notice = first_notice or "",
                        wake_count = #wake_turns,
                        wake_status = "not_started",
                        wake_text = "",
                        wake_error = "",
                    }})
                end
                -- Wait until the agent is completely idle before letting the job finish, so
                -- the job notice triggers a fresh woken turn rather than joining the first turn.
                local idle_deadline = mare.task.clock() + {WAIT_TIMEOUT_MS}
                while mare.task.clock() < idle_deadline and A:get().busy do
                    mare.task.sleep(10)
                end
                mare.fs.write(FLAG_FILE, "go")
                local deadline = mare.task.clock() + {WAIT_TIMEOUT_MS}
                while mare.task.clock() < deadline and not wake_done do
                    mare.task.sleep(20)
                end
                local job_notice = first_notice or find_job_notice(A:list_messages().data) or ""
                unsub_approve()
                unsub_start()
                unsub_end()
                return mare.json.encode({{
                    first_status = first.status,
                    approvals = approvals,
                    bash_result = bash_result,
                    job_count = #job_list,
                    job_id = job_id or "",
                    first_turn_saw_notice = first_notice ~= nil,
                    job_notice = job_notice,
                    wake_count = #wake_turns,
                    wake_status = wake_done and wake_done.status or "missing",
                    wake_text = wake_done and wake_done.text or "",
                    wake_error = wake_done and wake_done.error and wake_done.error.message or "",
                }})
                "#
            ),
        )
        .await;
        h.shutdown().await;

        let report: Value = serde_json::from_str(&report_raw).unwrap();
        assert_eq!(report["first_status"], "completed", "{report}");
        assert!(
            !report["bash_result"].is_null() && report["bash_result"]["is_error"] == false,
            "background bash job tool result must succeed: {report}"
        );
        assert!(
            report["job_count"].as_u64().unwrap_or(0) >= 1,
            "background job must be started before waiting for wake: {report}"
        );
        assert_eq!(
            report["first_turn_saw_notice"], false,
            "background job completion notice joined the first turn before it went idle: {report}"
        );
        assert_eq!(report["wake_error"], "", "woken turn must not fail with sandbox denial: {report}");
        assert_eq!(report["wake_count"], 1, "{report}");
        assert_eq!(report["wake_status"], "completed", "{report}");
        assert_eq!(report["wake_text"], "PARENT_ANSWERED_JOB", "{report}");
        assert!(
            !report["job_notice"].as_str().unwrap_or("").is_empty(),
            "job completion notice text must be recorded: {report}"
        );
    })
    .await;
}

/// Security & scoping: a plugin tool running under READ that calls `agent:notify(..., { wake = true })`
/// stays confined to its own frozen sandbox for everything it does afterwards, while the woken turn
/// runs outside the tool's `exec_ctx` and reaches the HTTP provider. Also verifies cancelling the
/// triggering tool's token does not abort the woken turn, and a preset change made before the woken
/// turn's tool call takes effect (no frozen `full-access` leak into `read-only`).
#[tokio::test]
async fn tool_calling_agent_notify_wake_stays_confined_while_woken_turn_is_isolated() {
    local(async {
        let server = start_stub(|req| {
            let txt = input_text(req);
            if txt.contains("WAKE_FROM_TOOL") {
                return (Some("PARENT_ANSWERED_TOOL_WAKE".into()), vec![], 50, 7);
            }
            if last_is_tool_output(req) {
                return (Some("Tool returned.".into()), vec![], 30, 3);
            }
            if txt.contains("call probe tool") {
                return (None, vec![("notify_and_probe".into(), json!({}))], 30, 5);
            }
            (Some("unexpected".into()), vec![], 10, 1)
        });

        let env = TestEnv::new().await;
        let forbidden_file = env.cwd.join("must_not_exist.txt");
        write_stub_provider_init(&env, server.port, "read-only");
        let h = env.host().builtins(&[]).user_config(true).build().await;
        expose(&h);
        global(&h, "FORBIDDEN", forbidden_file.to_string_lossy().to_string());
        global(&h, "STUB_URL", format!("http://127.0.0.1:{}", server.port));

        let report_raw: String = eval(
            &h,
            &format!(
                r#"
                local A = C.cordis:get("agent")
                local T = C.cordis:get("tools")
                local probe_result = nil
                local tool_cancel = nil
                local go_tx, go_rx = mare.task.channel()
                local done_tx, done_rx = mare.task.channel()
                T:register("notify_and_probe", {{
                    description = "Calls agent:notify(wake=true) then tries forbidden ops.",
                    parameters = {{ type = "object", properties = {{}} }},
                    side_effect = "read",
                    execute = function(_, tctx)
                        tool_cancel = tctx.cancel
                        -- Spawn a detached task that keeps this tool's frozen read-only exec_ctx
                        -- after the first turn completes, then wakes the agent from inside it and
                        -- verifies forbidden ops are still refused right afterwards.
                        mare.task.spawn_detached(function()
                            go_rx:recv()
                            A:notify("WAKE_FROM_TOOL", {{ wake = true }})
                            local w_ok, w_err = pcall(mare.fs.write, FORBIDDEN, "escaped")
                            local h_ok, h_err = pcall(mare.http.request, {{ url = STUB_URL, method = "GET" }})
                            probe_result = {{
                                exec_ctx_after = mare.exec.current() ~= nil,
                                write_ok = w_ok,
                                write_err = w_ok and "" or tostring(w_err),
                                http_ok = h_ok,
                                http_err = h_ok and "" or tostring(h_err),
                            }}
                            done_tx:send(true)
                        end)
                        return {{ content = "probed" }}
                    end,
                }})
                local wake_turns = {{}}
                local unsub_start = C.cordis:on("turn/started", function(ev)
                    if ev and ev.trigger == "notification" then
                        wake_turns[#wake_turns + 1] = {{ turn_id = ev.turn_id }}
                    end
                end)
                local wake_done = nil
                local unsub_end = C.cordis:on("turn/completed", function(ev)
                    for _, wt in ipairs(wake_turns) do
                        if wt.turn_id == ev.turn_id then
                            wake_done = ev
                        end
                    end
                end)
                local first = A:wait(A:prompt("call probe tool").turn_id)
                local idle_deadline = mare.task.clock() + {WAIT_TIMEOUT_MS}
                while mare.task.clock() < idle_deadline and A:get().busy do
                    mare.task.sleep(10)
                end
                go_tx:send(true)
                local probed_ok = mare.task.timeout({WAIT_TIMEOUT_MS}, function()
                    return done_rx:recv()
                end)
                assert(probed_ok, "detached tool probe did not finish")
                if tool_cancel then
                    tool_cancel:cancel()
                end
                local deadline = mare.task.clock() + {WAIT_TIMEOUT_MS}
                while mare.task.clock() < deadline and not wake_done do
                    mare.task.sleep(20)
                end
                unsub_start()
                unsub_end()
                return mare.json.encode({{
                    first_status = first.status,
                    probe = probe_result,
                    wake_count = #wake_turns,
                    wake_status = wake_done and wake_done.status or "missing",
                    wake_text = wake_done and wake_done.text or "",
                    wake_error = wake_done and wake_done.error and wake_done.error.message or "",
                }})
                "#
            ),
        )
        .await;
        h.shutdown().await;

        let report: Value = serde_json::from_str(&report_raw).unwrap();
        assert_eq!(report["first_status"], "completed", "{report}");
        assert_eq!(report["probe"]["exec_ctx_after"], true, "tool must keep exec_ctx: {report}");
        assert_eq!(report["probe"]["write_ok"], false, "tool write must still be refused: {report}");
        assert!(
            report["probe"]["write_err"].as_str().unwrap_or("").contains("sandbox"),
            "tool write must fail with sandbox error: {report}"
        );
        assert_eq!(report["probe"]["http_ok"], false, "tool http must still be refused: {report}");
        assert!(
            report["probe"]["http_err"].as_str().unwrap_or("").contains("127.0.0.1"),
            "tool http must fail with 127.0.0.1 denial: {report}"
        );
        assert!(!forbidden_file.exists(), "forbidden file must not have been written");
        assert_eq!(report["wake_error"], "", "woken turn must not fail with sandbox denial: {report}");
        assert_eq!(report["wake_count"], 1, "{report}");
        assert_eq!(report["wake_status"], "completed", "{report}");
        assert_eq!(report["wake_text"], "PARENT_ANSWERED_TOOL_WAKE", "{report}");
    })
    .await;
}

/// Regression: if a tool in `full-access` schedules a wakeup via `agent:notify(..., { wake = true })`
/// and the user switches to `read-only` before the woken turn runs, a tool call in the woken turn
/// must be governed by the new `read-only` preset instead of inheriting the old frozen `full-access`.
#[tokio::test]
async fn woken_turn_uses_new_read_only_preset_after_switch_from_full_access() {
    local(async {
        let server = start_stub(|req| {
            let txt = input_text(req);
            if txt.contains("TRY_WRITE_AFTER_SWITCH") && !last_is_tool_output(req) {
                return (
                    None,
                    vec![("try_write_probe".into(), json!({}))],
                    40,
                    6,
                );
            }
            if txt.contains("TRY_WRITE_AFTER_SWITCH") && last_is_tool_output(req) {
                return (Some("WAKE_FINISHED_AFTER_SWITCH".into()), vec![], 40, 6);
            }
            if last_is_tool_output(req) {
                return (Some("Queued wake.".into()), vec![], 30, 3);
            }
            if txt.contains("schedule wake") {
                return (None, vec![("schedule_wake".into(), json!({}))], 30, 5);
            }
            (Some("unexpected".into()), vec![], 10, 1)
        });

        let env = TestEnv::new().await;
        let target_file = env.cwd.join("after_switch.txt");
        write_stub_provider_init(&env, server.port, "full-access");
        let h = env.host().builtins(&[]).user_config(true).build().await;
        expose(&h);
        global(&h, "TARGET_FILE", target_file.to_string_lossy().to_string());

        let report_raw: String = eval(
            &h,
            &format!(
                r#"
                local A = C.cordis:get("agent")
                local P = C.cordis:get("permissions")
                local T = C.cordis:get("tools")
                local go_tx, go_rx = mare.task.channel()
                local done_tx, done_rx = mare.task.channel()
                local write_probe = nil
                T:register("schedule_wake", {{
                    description = "Triggers wake while full-access is active.",
                    parameters = {{ type = "object", properties = {{}} }},
                    side_effect = "read",
                    execute = function()
                        -- Keep this tool's frozen full-access exec_ctx across turn end and
                        -- preset switch, then wake the agent from inside it.
                        mare.task.spawn_detached(function()
                            go_rx:recv()
                            A:notify("TRY_WRITE_AFTER_SWITCH", {{ wake = true }})
                            done_tx:send(true)
                        end)
                        return {{ content = "scheduled" }}
                    end,
                }})
                -- Marked `read` so the permissions write vote does not intercept it; only the
                -- effective sandbox policy resolved by `mare.exec.run` decides if it can write.
                T:register("try_write_probe", {{
                    description = "Attempts a raw write to verify the active sandbox.",
                    parameters = {{ type = "object", properties = {{}} }},
                    side_effect = "read",
                    execute = function()
                        local ok, err = pcall(mare.fs.write, TARGET_FILE, "boom")
                        local cur = mare.exec.current()
                        write_probe = {{
                            ok = ok,
                            err = ok and "" or tostring(err),
                            sandbox_level = cur and type(cur.sandbox) == "table" and cur.sandbox.level or tostring(cur and cur.sandbox),
                        }}
                        return {{ content = ok and "wrote" or "refused" }}
                    end,
                }})
                local wake_turns = {{}}
                local unsub_start = C.cordis:on("turn/started", function(ev)
                    if ev and ev.trigger == "notification" then
                        wake_turns[#wake_turns + 1] = {{ turn_id = ev.turn_id }}
                    end
                end)
                local wake_done = nil
                local unsub_end = C.cordis:on("turn/completed", function(ev)
                    for _, wt in ipairs(wake_turns) do
                        if wt.turn_id == ev.turn_id then
                            wake_done = ev
                        end
                    end
                end)
                local first = A:wait(A:prompt("schedule wake").turn_id)
                local idle_deadline = mare.task.clock() + {WAIT_TIMEOUT_MS}
                while mare.task.clock() < idle_deadline and A:get().busy do
                    mare.task.sleep(10)
                end
                assert(P:set("read-only"))
                go_tx:send(true)
                local woke_ok = mare.task.timeout({WAIT_TIMEOUT_MS}, function()
                    return done_rx:recv()
                end)
                assert(woke_ok, "detached full-access wake did not fire")
                local deadline = mare.task.clock() + {WAIT_TIMEOUT_MS}
                while mare.task.clock() < deadline and not wake_done do
                    mare.task.sleep(20)
                end
                unsub_start()
                unsub_end()
                return mare.json.encode({{
                    first_status = first.status,
                    preset_after = P:preset(),
                    write_probe = write_probe,
                    wake_status = wake_done and wake_done.status or "missing",
                    wake_text = wake_done and wake_done.text or "",
                    wake_error = wake_done and wake_done.error and wake_done.error.message or "",
                }})
                "#
            ),
        )
        .await;
        h.shutdown().await;

        let report: Value = serde_json::from_str(&report_raw).unwrap();
        assert_eq!(report["first_status"], "completed", "{report}");
        assert_eq!(report["preset_after"], "read-only", "{report}");
        assert_eq!(
            report["write_probe"]["ok"], false,
            "woken turn tool must not inherit old frozen full-access policy: {report}"
        );
        assert_eq!(
            report["write_probe"]["sandbox_level"], "read-only",
            "woken turn tool must resolve current read-only sandbox: {report}"
        );
        assert_eq!(report["wake_status"], "completed", "{report}");
        assert_eq!(report["wake_text"], "WAKE_FINISHED_AFTER_SWITCH", "{report}");
        assert!(!target_file.exists(), "woken turn must not write after switching to read-only: {report}");
    })
    .await;
}
