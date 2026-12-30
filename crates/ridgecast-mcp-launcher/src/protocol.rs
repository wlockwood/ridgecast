//! The stand-in MCP server that answers while the real one is compiling.

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::time::Instant;

const KEPT_LINES: usize = 40;
pub const STATUS_TOOL: &str = "build_status";
/// Longest a status call is held open waiting for the build.
pub const MAX_WAIT_SECONDS: u64 = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Building,
    Ready,
    Failed,
}

/// What is known about the running build.
pub struct Build {
    pub phase: Phase,
    pub started: Instant,
    pub finished: Option<Instant>,
    pub crates_compiled: u32,
    pub current: String,
    recent: VecDeque<String>,
}

impl Build {
    pub fn new() -> Self {
        Self {
            phase: Phase::Building,
            started: Instant::now(),
            finished: None,
            crates_compiled: 0,
            current: "starting cargo".into(),
            recent: VecDeque::new(),
        }
    }

    /// Records one line of cargo's human-readable output.
    pub fn line(&mut self, line: &str) {
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_prefix("Compiling ") {
            self.crates_compiled += 1;
            self.current = format!("compiling {name}");
        } else if trimmed.starts_with("Blocking waiting") {
            self.current = "waiting for another cargo process to finish".into();
        } else if trimmed.starts_with("Updating ") || trimmed.starts_with("Downloading ") {
            self.current = "fetching dependencies".into();
        }
        if !trimmed.is_empty() {
            if self.recent.len() == KEPT_LINES {
                self.recent.pop_front();
            }
            self.recent.push_back(line.trim_end().to_string());
        }
    }

    pub fn finish(&mut self, succeeded: bool) {
        self.phase = if succeeded {
            Phase::Ready
        } else {
            Phase::Failed
        };
        self.finished = Some(Instant::now());
    }

    pub fn elapsed_seconds(&self) -> u64 {
        self.finished
            .unwrap_or_else(Instant::now)
            .duration_since(self.started)
            .as_secs()
    }

    pub fn summary(&self) -> String {
        match self.phase {
            Phase::Building => format!(
                "Building ridgecast-mcp: {}s elapsed, {} crate(s) compiled so far, {}. A first \
                 build takes several minutes. Call {STATUS_TOOL} with wait_seconds to follow it.",
                self.elapsed_seconds(),
                self.crates_compiled,
                self.current
            ),
            Phase::Ready => format!(
                "Build finished in {}s and the RidgeCast tools are available. If your client does \
                 not list them, reconnect the ridgecast server; it will now start at once.",
                self.elapsed_seconds()
            ),
            Phase::Failed => format!(
                "The build failed after {}s. Fix the cause, then call {STATUS_TOOL} with \
                 retry: true.",
                self.elapsed_seconds()
            ),
        }
    }

    pub fn status(&self) -> Value {
        let mut text = self.summary();
        if self.phase != Phase::Ready && !self.recent.is_empty() {
            text.push_str("\n\nRecent cargo output:\n");
            let tail: Vec<&str> = self.recent.iter().map(String::as_str).collect();
            let shown = if self.phase == Phase::Failed { 40 } else { 8 };
            text.push_str(&tail[tail.len().saturating_sub(shown)..].join("\n"));
        }
        json!({
            "content": [{"type": "text", "text": text}],
            "isError": self.phase == Phase::Failed,
        })
    }
}

pub fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// What to do with a client message while the real server is not running.
#[derive(Debug, PartialEq)]
pub enum Reply {
    Now(Value),
    /// A status call to answer once the build finishes or `seconds` pass.
    Hold {
        id: Value,
        progress_token: Option<Value>,
        seconds: u64,
    },
    Retry(Value),
    Nothing,
}

pub fn reply(message: &Value, build: &Build) -> Reply {
    let method = message["method"].as_str().unwrap_or_default();
    let Some(id) = message.get("id") else {
        return Reply::Nothing;
    };
    let params = &message["params"];
    match method {
        "initialize" => Reply::Now(response(
            id,
            json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": "ridgecast", "version": env!("CARGO_PKG_VERSION")},
                "instructions": format!(
                    "RidgeCast is still compiling. Its planning tools appear when the build \
                     finishes; call {STATUS_TOOL} to follow progress."
                ),
            }),
        )),
        "ping" => Reply::Now(response(id, json!({}))),
        "tools/list" => Reply::Now(response(
            id,
            json!({"tools": [{
                "name": STATUS_TOOL,
                "description": "Progress of the RidgeCast server build. The planning tools \
                                appear once it succeeds.",
                "inputSchema": {"type": "object", "properties": {
                    "wait_seconds": {"type": "integer", "minimum": 0, "maximum": MAX_WAIT_SECONDS,
                        "description": "Wait up to this long for the build to finish."},
                    "retry": {"type": "boolean", "description": "Start a failed build again."},
                }},
            }]}),
        )),
        "tools/call" if params["name"] == STATUS_TOOL => {
            if params["arguments"]["retry"] == true && build.phase == Phase::Failed {
                return Reply::Retry(id.clone());
            }
            let seconds = params["arguments"]["wait_seconds"]
                .as_u64()
                .unwrap_or(0)
                .min(MAX_WAIT_SECONDS);
            if seconds == 0 || build.phase != Phase::Building {
                Reply::Now(response(id, build.status()))
            } else {
                Reply::Hold {
                    id: id.clone(),
                    progress_token: params["_meta"].get("progressToken").cloned(),
                    seconds,
                }
            }
        }
        "tools/call" => Reply::Now(response(
            id,
            json!({"content": [{"type": "text", "text": build.summary()}], "isError": true}),
        )),
        _ => Reply::Now(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": build.summary()},
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(arguments: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
               "params": {"name": STATUS_TOOL, "arguments": arguments}})
    }

    fn text(reply: Reply) -> String {
        let Reply::Now(value) = reply else {
            panic!("expected an immediate reply, got {reply:?}");
        };
        value["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn initialize_echoes_the_protocol_and_offers_the_status_tool() {
        let build = Build::new();
        let message = json!({"id": 1, "method": "initialize",
                             "params": {"protocolVersion": "2025-03-26"}});
        let Reply::Now(value) = reply(&message, &build) else {
            panic!("no reply");
        };
        assert_eq!(value["result"]["protocolVersion"], "2025-03-26");
        let Reply::Now(tools) = reply(&json!({"id": 2, "method": "tools/list"}), &build) else {
            panic!("no reply");
        };
        assert_eq!(tools["result"]["tools"][0]["name"], STATUS_TOOL);
    }

    #[test]
    fn status_reports_progress_and_failures_and_can_be_retried() {
        let mut build = Build::new();
        build.line("   Compiling serde v1.0.0");
        assert!(text(reply(&call(json!({})), &build)).contains("1 crate(s) compiled"));
        assert!(matches!(
            reply(&call(json!({"wait_seconds": 900})), &build),
            Reply::Hold {
                seconds: MAX_WAIT_SECONDS,
                ..
            }
        ));
        build.line("error: linker not found");
        build.finish(false);
        assert!(text(reply(&call(json!({})), &build)).contains("linker not found"));
        assert_eq!(
            reply(&call(json!({"retry": true})), &build),
            Reply::Retry(json!(7))
        );
    }

    #[test]
    fn notifications_get_no_answer() {
        let message = json!({"method": "notifications/initialized"});
        assert_eq!(reply(&message, &Build::new()), Reply::Nothing);
    }
}
