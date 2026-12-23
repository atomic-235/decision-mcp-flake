//! Requirement tests for decision-mcp: modern MCP protocol, provider routing
//! (Venice decisions, Databricks System One) with the model selected per call,
//! and Playwright-driven browsing driven by a decision model.
#![allow(
    clippy::expect_used,
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    clippy::panic,
    clippy::unwrap_used
)]

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Fake Playwright MCP child (legacy stdio protocol).
// ---------------------------------------------------------------------------

const FAKE_BROWSER: &str = r#"#!/bin/sh
set -eu
log="${FAKE_BROWSER_LOG:?}"
state_file="${FAKE_BROWSER_STATE_FILE:?}"
printf '%s\n' "${FAKE_BROWSER_INITIAL_STATE:-home}" > "$state_file"

if [ -n "${FAKE_BROWSER_PID:-}" ]; then
  echo $$ > "$FAKE_BROWSER_PID"
fi

extract_dom() {
  state="$(cat "$state_file")"
  case "$state" in
    huge)
      padding=$(head -c 12000 /dev/zero | tr '\0' 'a')
      jq -n --arg text "Header ${padding} Hotel results for Dubai: Palm Oasis at \$189 per night is the cheapest." \
        '{url:"http://example.test/hotels", title:"Hotels", text:$text, candidates:[]}'
      ;;
    welcome)
      jq -n '{url:"http://example.test/welcome", title:"Welcome", text:"Welcome\nYou are signed in.", candidates:[]}'
      ;;
    *)
      jq -n '{url:"http://example.test/", title:"Home", text:"Sign in to continue.", candidates:[{ref:"d1", role:"button", label:"Sign in"},{ref:"d2", role:"textbox", label:"Email"}]}'
      ;;
  esac
}

while IFS= read -r line; do
  [ -n "$line" ] || continue
  printf '%s\n' "$line" >> "$log"
  method=$(printf '%s' "$line" | jq -r '.method // empty')
  id=$(printf '%s' "$line" | jq -c 'if has("id") then .id else null end')

  case "$method" in
    initialize)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fake-playwright","version":"0.0.1"}}}\n' "$id"
      ;;
    notifications/initialized)
      ;;
    notifications/cancelled)
      ;;
    tools/list)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"browser_evaluate","description":"evaluate","inputSchema":{"type":"object"}},{"name":"browser_navigate","description":"navigate","inputSchema":{"type":"object"}},{"name":"browser_click","description":"click","inputSchema":{"type":"object"}},{"name":"browser_type","description":"type","inputSchema":{"type":"object"}},{"name":"browser_navigate_back","description":"back","inputSchema":{"type":"object"}}]}}\n' "$id"
      ;;
    tools/call)
      name=$(printf '%s' "$line" | jq -r '.params.name // empty')
      target=$(printf '%s' "$line" | jq -r '.params.arguments.target // empty')
      case "$name" in
        browser_navigate)
          url=$(printf '%s' "$line" | jq -r '.params.arguments.url // empty')
          if [ "$url" = "http://example.test/" ]; then printf 'home\n' > "$state_file"; fi
          text="$(printf 'ok' | jq -Rs .)"
          ;;
        browser_click)
          case "$target" in
            *d1*) printf 'welcome\n' > "$state_file" ;;
          esac
          text="$(printf 'ok' | jq -Rs .)"
          ;;
        browser_navigate_back)
          text="$(printf 'ok' | jq -Rs .)"
          ;;
        browser_type)
          typed=$(printf '%s' "$line" | jq -r '.params.arguments.text // empty')
          if [ "$typed" = "boom" ]; then
            printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"boom failed"}],"isError":true}}\n' "$id"
            continue
          fi
          text="$(printf 'ok' | jq -Rs .)"
          ;;
        browser_evaluate)
          function=$(printf '%s' "$line" | jq -r '.params.arguments.function // empty')
          case "$function" in
            *scrollBy*)
              text="$(printf 'true' | jq -Rs .)"
              ;;
            *)
              text="$(extract_dom | jq -Rs .)"
              ;;
          esac
          ;;
        *)
          printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"unknown tool %s"}}\n' "$id" "$name"
          continue
          ;;
      esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":%s}],"isError":false}}\n' "$id" "$text"
      ;;
    *)
      if [ "$id" != "null" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"unknown"}}\n' "$id"
      fi
      ;;
  esac
done
"#;

// ---------------------------------------------------------------------------
// Mock decision HTTP endpoint.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

type Responder = Arc<dyn Fn(&RecordedRequest) -> Value + Send + Sync>;

#[derive(Debug)]
struct MockHttp {
    url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl MockHttp {
    fn start(responder: Responder) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http");
        let address = listener.local_addr().expect("mock addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stored = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                handle_http(stream, &stored, &responder);
            }
        });
        Self {
            url: format!("http://{address}"),
            requests,
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

fn handle_http(
    mut stream: TcpStream,
    requests: &Mutex<Vec<RecordedRequest>>,
    responder: &Responder,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    let body_bytes = &buffer[body_start..buffer.len().min(body_start + content_length)];
    let body: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);

    let recorded = RecordedRequest {
        method,
        path,
        headers,
        body,
    };
    requests
        .lock()
        .expect("requests lock")
        .push(recorded.clone());
    let response = responder(&recorded);
    let encoded = serde_json::to_vec(&response).expect("encode response");
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        encoded.len()
    );
    let _ = stream.write_all(reply.as_bytes());
    let _ = stream.write_all(&encoded);
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// Modern MCP stdio client for the server under test.
// ---------------------------------------------------------------------------

fn temp_dir(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "decision-mcp-{name}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[derive(Debug)]
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    reader: Option<JoinHandle<()>>,
    next_id: u64,
}

impl Server {
    fn start(args: &[String], env: &[(&str, String)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_decision-mcp"));
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .env_remove("VENICE_API_KEY")
            .env_remove("DATABRICKS_TOKEN")
            .env_remove("MISSING_TEST_KEY");
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn decision-mcp");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("server stdout");
        let (sender, lines) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            reader: Some(reader),
            next_id: 100,
        }
    }

    fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("server stdin");
        writeln!(stdin, "{line}").expect("write request");
        stdin.flush().expect("flush request");
    }

    fn read_message(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for server response");
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("invalid JSON from server ({error}): {line:?}"))
    }

    fn request_value(id: &Value, method: &str, params: Option<Value>) -> Value {
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        let mut merged = json!({"_meta": meta});
        if let Some(Value::Object(extra)) = params {
            for (key, value) in extra {
                if key != "_meta" {
                    merged
                        .as_object_mut()
                        .expect("merged object")
                        .insert(key, value);
                }
            }
        }
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": merged})
    }

    fn send(&mut self, method: &str, params: Option<Value>) -> Value {
        self.next_id += 1;
        let id = Value::from(self.next_id);
        let request = Self::request_value(&id, method, params);
        self.send_raw(&request.to_string());
        let response = self.read_message();
        assert_eq!(response.get("id"), Some(&id));
        response
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.send(
            "tools/call",
            Some(json!({"name": name, "arguments": arguments})),
        );
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("tools/call returned no result: {response}"))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = self.child.kill();
                    break;
                }
            }
        }
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn tool_payload(result: &Value) -> Value {
    if let Some(value) = result.get("structuredContent") {
        return value.clone();
    }
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing tool text content: {result}"));
    serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("tool text was not JSON ({error}): {text:?}"))
}

fn assert_tool_error(result: &Value) {
    assert_eq!(
        result.get("isError"),
        Some(&json!(true)),
        "expected tool error, got: {result}"
    );
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(!text.is_empty(), "tool error should carry a message");
}

// ---------------------------------------------------------------------------
// Tests.
// ---------------------------------------------------------------------------

#[test]
fn modern_discover_and_tool_catalog_expose_model_param() {
    let mut server = Server::start(&[], &[]);

    let discover = server.send("server/discover", None);
    let result = discover.get("result").expect("discover result");
    assert_eq!(
        result.get("supportedVersions"),
        Some(&json!(["2026-07-28"]))
    );
    assert!(
        result.get("resultType").is_some(),
        "modern resultType required"
    );
    let caps = result
        .get("capabilities")
        .and_then(Value::as_object)
        .expect("capabilities");
    assert!(caps.contains_key("tools"), "tools capability required");

    let listed = server.send("tools/list", None);
    let result = listed.get("result").expect("tools/list result");
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .expect("tools array");
    let by_name: BTreeMap<&str, &Value> = tools
        .iter()
        .map(|tool| (tool["name"].as_str().expect("tool name"), tool))
        .collect();
    for name in ["ask", "check", "choose", "score", "browse"] {
        let tool = by_name
            .get(name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        let properties = tool
            .pointer("/inputSchema/properties")
            .and_then(Value::as_object)
            .expect("input schema properties");
        assert!(
            properties.contains_key("model"),
            "tool {name} must accept a model parameter"
        );
        assert!(
            tool.get("outputSchema").is_some(),
            "tool {name} must declare an output schema"
        );
    }
    let ask_questions = by_name["ask"]
        .pointer("/inputSchema/properties/questions")
        .expect("questions property");
    assert_eq!(
        ask_questions["additionalProperties"]["$ref"],
        json!("#/$defs/Question")
    );
    let ask_input = by_name["ask"]
        .get("inputSchema")
        .expect("ask input schema")
        .to_string();
    for kind in ["noul", "choice", "score"] {
        assert!(
            ask_input.contains(kind),
            "questions schema must define the {kind} question shape: {ask_input}"
        );
    }
    let ask_output = by_name["ask"]
        .get("outputSchema")
        .expect("ask output schema");
    assert!(ask_output.to_string().contains("answers"));
    assert!(ask_output.to_string().contains("provider"));
}

#[test]
fn ask_routes_venice_model_and_clamps_provider_body() {
    let mock = MockHttp::start(Arc::new(|request| {
        assert_eq!(request.body["model"], json!("jev-latest"));
        json!({
            "model": "jev-latest",
            "answers": {
                "refund": {"type": "noul", "noul": 0.91},
                "intent": {
                    "type": "choice",
                    "choice": "refund",
                    "probabilities": {"refund": 0.93, "other": 0.07},
                    "confidence": 0.9
                }
            },
            "usage": {"input_tokens": 42, "output_tokens": 0}
        })
    }));
    let args = vec![
        "--provider".to_owned(),
        format!("venice={}/api/v1/decisions", mock.url),
        "--key-env".to_owned(),
        "venice=VENICE_API_KEY".to_owned(),
    ];
    let mut server = Server::start(&args, &[("VENICE_API_KEY", "venice-secret".to_owned())]);

    let result = server.call_tool(
        "ask",
        json!({
            "model": "venice/jev-latest",
            "state": {"message": "My card was charged twice."},
            "questions": {
                "refund": {"type": "noul", "instructions": "Asks for a refund?"}
            }
        }),
    );
    let payload = tool_payload(&result);
    assert_eq!(payload["provider"], json!("venice"));
    assert_eq!(payload["model"], json!("jev-latest"));
    assert_eq!(payload["answers"]["refund"]["noul"], json!(0.91));

    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v1/decisions");
    assert_eq!(
        request.header("authorization"),
        Some("Bearer venice-secret")
    );
    assert_eq!(request.body["model"], json!("jev-latest"));
    assert_eq!(
        request.body["state"]["message"],
        json!("My card was charged twice.")
    );
    assert_eq!(request.body["questions"]["refund"]["type"], json!("noul"));
}

#[test]
fn ask_routes_databricks_systemone_model() {
    let mock = MockHttp::start(Arc::new(|request| {
        assert_eq!(request.body["model"], json!("system.ai.openjev-qwen35-4b"));
        json!({
            "model": "databricks-openjev-qwen35-4b",
            "answers": {"answer": {"type": "noul", "noul": 0.12}},
            "usage": {"input_tokens": 40, "output_tokens": 0}
        })
    }));
    let args = vec![
        "--provider".to_owned(),
        format!("databricks={}/ai-gateway/typesafe/v1/systemone", mock.url),
        "--key-env".to_owned(),
        "databricks=DATABRICKS_TOKEN".to_owned(),
    ];
    let mut server = Server::start(&args, &[("DATABRICKS_TOKEN", "db-secret".to_owned())]);

    let result = server.call_tool(
        "check",
        json!({
            "model": "databricks/system.ai.openjev-qwen35-4b",
            "state": "Payouts failed for three days.",
            "question": "Is this urgent?"
        }),
    );
    let payload = tool_payload(&result);
    assert_eq!(payload["provider"], json!("databricks"));
    assert_eq!(payload["noul"], json!(0.12));
    assert_eq!(payload["answers"], Value::Null);

    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/ai-gateway/typesafe/v1/systemone");
    assert_eq!(request.header("authorization"), Some("Bearer db-secret"));
    assert_eq!(request.body["model"], json!("system.ai.openjev-qwen35-4b"));
    assert_eq!(
        request.body["state"],
        json!("Payouts failed for three days.")
    );
    assert_eq!(
        request.body["questions"]["answer"]["instructions"],
        json!("Is this urgent?")
    );
}

#[test]
fn choose_and_score_build_typed_questions() {
    let mock = MockHttp::start(Arc::new(|request| {
        let questions = request
            .body
            .get("questions")
            .and_then(Value::as_object)
            .expect("questions");
        let mut answers = serde_json::Map::new();
        for (id, question) in questions {
            if question["type"] == json!("choice") {
                let mut keys = question["criteria"]
                    .as_object()
                    .expect("choice criteria")
                    .keys();
                let chosen = if question["criteria"].get("refund").is_some() {
                    "refund".to_owned()
                } else {
                    keys.next().expect("choice option").clone()
                };
                let mut probabilities = serde_json::Map::new();
                probabilities.insert(chosen.clone(), json!(1.0));
                answers.insert(
                    id.clone(),
                    json!({
                        "type": "choice",
                        "choice": chosen,
                        "probabilities": probabilities,
                        "confidence": 1.0
                    }),
                );
            } else {
                answers.insert(
                    id.clone(),
                    json!({
                        "type": "score",
                        "score": 1.0,
                        "legend": {"0": "low", "1": "mid", "2": "high"},
                        "probabilities": {"0": 0.0, "1": 1.0, "2": 0.0},
                        "confidence": 1.0
                    }),
                );
            }
        }
        json!({
            "model": "clef-api",
            "answers": answers,
            "usage": {"input_tokens": 10, "output_tokens": 0}
        })
    }));
    let args = vec![
        "--provider".to_owned(),
        format!("venice={}/api/v1/decisions", mock.url),
        "--key-env".to_owned(),
        "venice=VENICE_API_KEY".to_owned(),
    ];
    let mut server = Server::start(&args, &[("VENICE_API_KEY", "venice-secret".to_owned())]);

    let chosen = server.call_tool(
        "choose",
        json!({
            "model": "venice/clef-api",
            "state": "Refund my duplicate charge",
            "instructions": "What is the intent?",
            "options": ["refund", "other"]
        }),
    );
    let payload = tool_payload(&chosen);
    assert_eq!(payload["choice"], json!("refund"));
    assert_eq!(payload["probabilities"]["refund"], json!(1.0));

    let scored = server.call_tool(
        "score",
        json!({
            "model": "venice/clef-api",
            "state": "Urgent outage",
            "instructions": "How urgent?",
            "levels": ["low", "mid", "high"]
        }),
    );
    let payload = tool_payload(&scored);
    assert_eq!(payload["score"], json!(1.0));

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["model"], json!("clef-api"));
    assert_eq!(
        requests[0].body["questions"]["answer"]["type"],
        json!("choice")
    );
    assert_eq!(
        requests[0].body["questions"]["answer"]["criteria"],
        json!({"refund": null, "other": null})
    );
    assert_eq!(
        requests[1].body["questions"]["answer"]["type"],
        json!("score")
    );
    assert_eq!(
        requests[1].body["questions"]["answer"]["criteria"],
        json!(["low", "mid", "high"])
    );
}

#[test]
fn missing_key_and_unknown_provider_are_tool_errors() {
    let args = vec![
        "--provider".to_owned(),
        "venice=http://127.0.0.1:1/decisions".to_owned(),
        "--key-env".to_owned(),
        "venice=MISSING_TEST_KEY".to_owned(),
    ];
    let mut server = Server::start(&args, &[]);
    let result = server.call_tool(
        "ask",
        json!({
            "model": "venice/jev-latest",
            "state": "x",
            "questions": {"q": {"type": "noul", "instructions": "ok?"}}
        }),
    );
    assert_tool_error(&result);

    let result = server.call_tool(
        "ask",
        json!({
            "model": "other/model",
            "state": "x",
            "questions": {"q": {"type": "noul", "instructions": "ok?"}}
        }),
    );
    assert_tool_error(&result);
}

#[test]
fn browse_drives_playwright_child_with_decision_model() {
    let root = temp_dir("browse");
    let script = root.join("fake-browser.sh");
    let log = root.join("browser.log");
    let state = root.join("browser.state");
    fs::write(&script, FAKE_BROWSER).expect("write fake browser");

    let mock = MockHttp::start(Arc::new(|request| {
        let rendered = request.body["state"].to_string();
        if rendered.contains("Welcome") {
            json!({
                "model": "jev-latest",
                "answers": {
                    "action": {
                        "type": "choice",
                        "choice": "done",
                        "probabilities": {"done": 0.97, "click_d1": 0.03},
                        "confidence": 0.94
                    },
                    "goal": {"type": "noul", "noul": 0.96},
                    "stuck": {"type": "noul", "noul": 0.01}
                },
                "usage": {"input_tokens": 80, "output_tokens": 0}
            })
        } else {
            json!({
                "model": "jev-latest",
                "answers": {
                    "action": {
                        "type": "choice",
                        "choice": "click_d1",
                        "probabilities": {"click_d1": 0.95, "done": 0.05},
                        "confidence": 0.9
                    },
                    "goal": {"type": "noul", "noul": 0.1},
                    "stuck": {"type": "noul", "noul": 0.05}
                },
                "usage": {"input_tokens": 70, "output_tokens": 0}
            })
        }
    }));

    let args = vec![
        "--provider".to_owned(),
        format!("venice={}/api/v1/decisions", mock.url),
        "--key-env".to_owned(),
        "venice=VENICE_API_KEY".to_owned(),
        "--playwright".to_owned(),
        format!("sh {}", script.display()),
    ];
    let mut server = Server::start(
        &args,
        &[
            ("VENICE_API_KEY", "venice-secret".to_owned()),
            ("FAKE_BROWSER_LOG", log.display().to_string()),
            ("FAKE_BROWSER_STATE_FILE", state.display().to_string()),
        ],
    );

    let result = server.call_tool(
        "browse",
        json!({
            "model": "venice/jev-latest",
            "task": "Sign in and confirm the welcome page",
            "start_url": "http://example.test/",
            "texts": ["alice@example.test"],
            "max_steps": 5
        }),
    );
    let payload = tool_payload(&result);
    assert_eq!(payload["status"], json!("done"), "payload: {payload}");
    assert_eq!(payload["ok"], json!(true));
    let steps = payload["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), 2, "expected click then done: {steps:?}");
    assert_eq!(steps[0]["action"], json!("click_d1"));
    assert_eq!(steps[1]["action"], json!("done"));
    assert_eq!(payload["usage"]["decision_calls"], json!(2));
    assert!(
        payload["page"]
            .as_str()
            .unwrap_or_default()
            .contains("Welcome"),
        "final page should be the inline snapshot: {}",
        payload["page"]
    );

    let browser_log = fs::read_to_string(&log).expect("browser log");
    assert!(
        browser_log.contains("browser_navigate"),
        "log: {browser_log}"
    );
    assert!(browser_log.contains("browser_click"), "log: {browser_log}");

    let decision_requests = mock.requests();
    assert_eq!(decision_requests.len(), 2);
    assert_eq!(decision_requests[0].body["model"], json!("jev-latest"));
    let action_criteria = decision_requests[0].body["questions"]["action"]["criteria"]
        .as_object()
        .expect("action criteria");
    assert!(
        action_criteria.contains_key("click_d1"),
        "criteria: {action_criteria:?}"
    );
    assert!(
        action_criteria.contains_key("done"),
        "criteria: {action_criteria:?}"
    );
    assert!(
        action_criteria
            .keys()
            .any(|key| key.starts_with("type_d2_")),
        "typing options should be offered for the textbox: {action_criteria:?}"
    );
    assert!(
        action_criteria
            .keys()
            .any(|key| key.starts_with("submit_d2_")),
        "type-and-submit options should be offered for the textbox: {action_criteria:?}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn default_model_and_argument_validation() {
    let mock = MockHttp::start(Arc::new(|request| {
        assert_eq!(request.body["model"], json!("jev-demo"));
        json!({
            "model": "jev-demo",
            "answers": {"answer": {"type": "noul", "noul": 0.5}},
            "usage": {"input_tokens": 1, "output_tokens": 0}
        })
    }));
    let args = vec![
        "--provider".to_owned(),
        format!("venice={}/api/v1/decisions", mock.url),
        "--key-env".to_owned(),
        "venice=VENICE_API_KEY".to_owned(),
        "--default-model".to_owned(),
        "venice/jev-demo".to_owned(),
    ];
    let mut server = Server::start(&args, &[("VENICE_API_KEY", "venice-secret".to_owned())]);

    let result = server.call_tool("check", json!({"state": "hello", "question": "ok?"}));
    let payload = tool_payload(&result);
    assert_eq!(payload["noul"], json!(0.5));
    assert_eq!(mock.requests().len(), 1);

    let result = server.call_tool(
        "choose",
        json!({
            "state": "x",
            "instructions": "pick",
            "options": ["a", "a"],
            "model": "venice/jev-demo"
        }),
    );
    assert_tool_error(&result);

    let result = server.call_tool(
        "ask",
        json!({
            "state": "x",
            "questions": {"q": {"type": "noul", "instructions": "ok?"}},
            "modle": "venice/jev-demo"
        }),
    );
    assert_tool_error(&result);
}

#[test]
fn browse_records_failed_action_and_continues() {
    let root = temp_dir("browse-fail");
    let script = root.join("fake-browser.sh");
    let log = root.join("browser.log");
    let state = root.join("browser.state");
    fs::write(&script, FAKE_BROWSER).expect("write fake browser");

    let calls = Arc::new(AtomicUsize::new(0));
    let mock = MockHttp::start(Arc::new(move |_request| {
        let index = calls.fetch_add(1, Ordering::SeqCst);
        if index == 0 {
            json!({
                "model": "jev-latest",
                "answers": {
                    "action": {
                        "type": "choice",
                        "choice": "type_d2_0",
                        "probabilities": {"type_d2_0": 1.0},
                        "confidence": 0.9
                    },
                    "goal": {"type": "noul", "noul": 0.1},
                    "stuck": {"type": "noul", "noul": 0.05}
                },
                "usage": {"input_tokens": 10, "output_tokens": 0}
            })
        } else {
            json!({
                "model": "jev-latest",
                "answers": {
                    "action": {
                        "type": "choice",
                        "choice": "done",
                        "probabilities": {"done": 1.0},
                        "confidence": 0.95
                    },
                    "goal": {"type": "noul", "noul": 0.96},
                    "stuck": {"type": "noul", "noul": 0.01}
                },
                "usage": {"input_tokens": 10, "output_tokens": 0}
            })
        }
    }));

    let args = vec![
        "--provider".to_owned(),
        format!("venice={}/api/v1/decisions", mock.url),
        "--key-env".to_owned(),
        "venice=VENICE_API_KEY".to_owned(),
        "--playwright".to_owned(),
        format!("sh {}", script.display()),
    ];
    let mut server = Server::start(
        &args,
        &[
            ("VENICE_API_KEY", "venice-secret".to_owned()),
            ("FAKE_BROWSER_LOG", log.display().to_string()),
            ("FAKE_BROWSER_STATE_FILE", state.display().to_string()),
        ],
    );

    let result = server.call_tool(
        "browse",
        json!({
            "model": "venice/jev-latest",
            "task": "Type into the email field",
            "start_url": "http://example.test/",
            "texts": ["boom"],
            "max_steps": 3
        }),
    );
    let payload = tool_payload(&result);
    assert_eq!(payload["status"], json!("done"), "payload: {payload}");
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["goal_confirmed"], json!(true));
    let steps = payload["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), 2, "failed action should continue: {steps:?}");
    assert_eq!(steps[0]["action"], json!("type_d2_0"));
    assert!(
        steps[0]["outcome"]
            .as_str()
            .unwrap_or_default()
            .contains("boom failed"),
        "outcome should record the action error: {}",
        steps[0]["outcome"]
    );
    assert_eq!(steps[1]["action"], json!("done"));

    let browser_log = fs::read_to_string(&log).expect("browser log");
    assert!(browser_log.contains("browser_type"), "log: {browser_log}");
    assert_eq!(mock.requests().len(), 2);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn browse_state_compacts_and_keeps_deep_page_content() {
    let root = temp_dir("browse-huge");
    let script = root.join("fake-browser.sh");
    let log = root.join("browser.log");
    let state = root.join("browser.state");
    fs::write(&script, FAKE_BROWSER).expect("write fake browser");

    let mock = MockHttp::start(Arc::new(|request| {
        let rendered = request.body["state"].to_string();
        assert!(
            rendered.contains("Palm Oasis"),
            "state must include content beyond the old 8k prefix ({} chars)",
            rendered.len()
        );
        json!({
            "model": "jev-latest",
            "answers": {
                "action": {
                    "type": "choice",
                    "choice": "done",
                    "probabilities": {"done": 1.0},
                    "confidence": 0.95
                },
                "goal": {"type": "noul", "noul": 0.96},
                "stuck": {"type": "noul", "noul": 0.01}
            },
            "usage": {"input_tokens": 10, "output_tokens": 0}
        })
    }));

    let args = vec![
        "--provider".to_owned(),
        format!("venice={}/api/v1/decisions", mock.url),
        "--key-env".to_owned(),
        "venice=VENICE_API_KEY".to_owned(),
        "--playwright".to_owned(),
        format!("sh {}", script.display()),
    ];
    let mut server = Server::start(
        &args,
        &[
            ("VENICE_API_KEY", "venice-secret".to_owned()),
            ("FAKE_BROWSER_LOG", log.display().to_string()),
            ("FAKE_BROWSER_STATE_FILE", state.display().to_string()),
            ("FAKE_BROWSER_INITIAL_STATE", "huge".to_owned()),
        ],
    );

    let result = server.call_tool(
        "browse",
        json!({
            "model": "venice/jev-latest",
            "task": "Find the cheapest hotel in Dubai and stop on the results page",
            "max_steps": 2
        }),
    );
    let payload = tool_payload(&result);
    assert_eq!(payload["status"], json!("done"), "payload: {payload}");
    assert_eq!(payload["ok"], json!(true));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn done_with_moderate_goal_is_ok_but_not_goal_confirmed() {
    let root = temp_dir("browse-moderate-goal");
    let script = root.join("fake-browser.sh");
    let log = root.join("browser.log");
    let state = root.join("browser.state");
    fs::write(&script, FAKE_BROWSER).expect("write fake browser");

    let mock = MockHttp::start(Arc::new(|request| {
        let goal_instructions = request.body["questions"]["goal"]["instructions"]
            .as_str()
            .unwrap_or_default();
        assert!(
            goal_instructions.contains("visible in page_text"),
            "goal question must require the answer to be visible: {goal_instructions}"
        );
        json!({
            "model": "jev-latest",
            "answers": {
                "action": {
                    "type": "choice",
                    "choice": "done",
                    "probabilities": {"done": 1.0},
                    "confidence": 0.8
                },
                "goal": {"type": "noul", "noul": 0.78},
                "stuck": {"type": "noul", "noul": 0.1}
            },
            "usage": {"input_tokens": 10, "output_tokens": 0}
        })
    }));

    let args = vec![
        "--provider".to_owned(),
        format!("venice={}/api/v1/decisions", mock.url),
        "--key-env".to_owned(),
        "venice=VENICE_API_KEY".to_owned(),
        "--playwright".to_owned(),
        format!("sh {}", script.display()),
    ];
    let mut server = Server::start(
        &args,
        &[
            ("VENICE_API_KEY", "venice-secret".to_owned()),
            ("FAKE_BROWSER_LOG", log.display().to_string()),
            ("FAKE_BROWSER_STATE_FILE", state.display().to_string()),
        ],
    );

    let result = server.call_tool(
        "browse",
        json!({
            "model": "venice/jev-latest",
            "task": "Report the cheapest hotel shown in the results",
            "max_steps": 2
        }),
    );
    let payload = tool_payload(&result);
    assert_eq!(payload["status"], json!("done"), "payload: {payload}");
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["goal_confirmed"], json!(false));
    let _ = fs::remove_dir_all(&root);
}
