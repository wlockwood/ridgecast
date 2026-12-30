//! Starts `ridgecast-mcp` from a source checkout.
//!
//! A first release build takes far longer than an MCP client waits for a
//! server. This builds it and, when that is not quick, answers the client in the
//! meantime with a `build_status` tool. Once the build succeeds it hands the
//! connection to the real server and tells the client its tool list changed.
//! When the server is already built the client only ever talks to the real one.
//!
//! Arguments are passed to `ridgecast-mcp`. `RIDGECAST_LAUNCHER_PROFILE`
//! (default `release`) and `RIDGECAST_LAUNCHER_GRACE_MS` (default 8000) exist
//! for developing the launcher itself.

mod protocol;

use protocol::{Build, Phase, Reply, STATUS_TOOL, response};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

const REPLAY_ID: &str = "launcher-initialize";

enum Event {
    Client(String),
    ClientClosed,
    CargoLine(String),
    Built(Option<PathBuf>),
    ServerLine(String),
    ServerClosed,
}

struct Held {
    id: Value,
    progress_token: Option<Value>,
    deadline: Instant,
    next_progress: Instant,
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

/// Sends each line of `stream` as an event.
fn forward(
    stream: impl std::io::Read + Send + 'static,
    events: Sender<Event>,
    event: fn(String) -> Event,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut bytes = Vec::new();
        while reader.read_until(b'\n', &mut bytes).is_ok_and(|n| n > 0) {
            let line = String::from_utf8_lossy(&bytes).trim_end().to_string();
            bytes.clear();
            if events.send(event(line)).is_err() {
                break;
            }
        }
    })
}

/// The path of the server binary, from cargo's JSON messages.
fn executable(line: &str) -> Option<PathBuf> {
    let message: Value = serde_json::from_str(line).ok()?;
    (message["reason"] == "compiler-artifact" && message["target"]["name"] == "ridgecast-mcp")
        .then(|| message["executable"].as_str().map(PathBuf::from))
        .flatten()
}

fn start_build(events: Sender<Event>) {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let profile = std::env::var("RIDGECAST_LAUNCHER_PROFILE").unwrap_or_else(|_| "release".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(workspace())
        .args(["build", "--locked", "--package", "ridgecast-mcp"])
        .args(["--profile", &profile])
        .arg("--message-format=json-render-diagnostics")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // `cargo run` adds its own directories to PATH and describes this package in
    // the environment. Passing either on makes build scripts rerun.
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("CARGO_PKG_") || text.starts_with("CARGO_MANIFEST_") {
            command.env_remove(&name);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        let own = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent()?.parent().map(Path::to_path_buf));
        let kept = std::env::split_paths(&path)
            .filter(|entry| own.as_ref().is_none_or(|own| !entry.starts_with(own)));
        if let Ok(path) = std::env::join_paths(kept) {
            command.env("PATH", path);
        }
    }
    std::thread::spawn(move || {
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let _ = events.send(Event::CargoLine(format!("could not run cargo: {error}")));
                let _ = events.send(Event::Built(None));
                return;
            }
        };
        let errors = child
            .stderr
            .take()
            .map(|stderr| forward(stderr, events.clone(), Event::CargoLine));
        let mut built = None;
        if let Some(stdout) = child.stdout.take() {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                built = executable(&line).or(built);
            }
        }
        let succeeded = child.wait().is_ok_and(|status| status.success());
        if let Some(errors) = errors {
            let _ = errors.join();
        }
        let _ = events.send(Event::Built(built.filter(|_| succeeded)));
    });
}

struct Server {
    child: Child,
    input: ChildStdin,
}

impl Server {
    fn start(executable: &Path, events: Sender<Event>) -> std::io::Result<Self> {
        let mut child = Command::new(executable)
            .args(std::env::args_os().skip(1))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(std::io::Error::other("the server has no pipes"));
        };
        std::thread::spawn(move || {
            let reader = forward(output, events.clone(), Event::ServerLine);
            let _ = reader.join();
            let _ = events.send(Event::ServerClosed);
        });
        Ok(Self { child, input })
    }

    fn send(&mut self, line: &str) {
        let _ = writeln!(self.input, "{line}").and_then(|()| self.input.flush());
    }
}

fn send(message: &Value) {
    write_line(&message.to_string());
}

fn write_line(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

struct Launcher {
    events: Sender<Event>,
    build: Build,
    server: Option<Server>,
    executable: Option<PathBuf>,
    held: Vec<Held>,
    /// The client's `initialize` parameters, when this process answered it.
    initialize: Option<Value>,
    /// Client messages kept until the build finishes or the grace period ends.
    waiting: Option<Vec<String>>,
}

impl Launcher {
    fn client(&mut self, line: String) {
        if let Some(waiting) = &mut self.waiting {
            waiting.push(line);
            return;
        }
        let message: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        if let Some(server) = &mut self.server {
            // A client that has not refreshed its tool list may still ask.
            if message["method"] == "tools/call" && message["params"]["name"] == STATUS_TOOL {
                send(&response(&message["id"], self.build.status()));
            } else {
                server.send(&line);
            }
            return;
        }
        if message["method"] == "initialize" {
            self.initialize = Some(message["params"].clone());
        }
        match protocol::reply(&message, &self.build) {
            Reply::Now(value) => send(&value),
            Reply::Hold {
                id,
                progress_token,
                seconds,
            } => self.held.push(Held {
                id,
                progress_token,
                deadline: Instant::now() + Duration::from_secs(seconds),
                next_progress: Instant::now(),
            }),
            Reply::Retry(id) => {
                self.build = Build::new();
                start_build(self.events.clone());
                send(&response(&id, self.build.status()));
            }
            Reply::Nothing => {}
        }
    }

    /// Starts the built server and gives it the connection.
    fn hand_over(&mut self) {
        let Some(executable) = self.executable.clone() else {
            return;
        };
        match Server::start(&executable, self.events.clone()) {
            Ok(mut server) => {
                // The client already initialised against this process, so do the
                // same with the server and drop its answer.
                if let Some(params) = &self.initialize {
                    server.send(
                        &json!({"jsonrpc": "2.0", "id": REPLAY_ID, "method": "initialize",
                                "params": params})
                        .to_string(),
                    );
                    server.send(
                        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                            .to_string(),
                    );
                    send(&json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
                }
                self.server = Some(server);
            }
            Err(error) => {
                self.build.line(&format!(
                    "could not start {}: {error}",
                    executable.display()
                ));
                self.build.finish(false);
            }
        }
    }

    /// Ends the grace period and deals with what arrived during it.
    fn stop_waiting(&mut self) {
        let Some(waiting) = self.waiting.take() else {
            return;
        };
        if self.build.phase == Phase::Ready {
            self.hand_over();
        }
        for line in waiting {
            self.client(line);
        }
    }

    fn answer_held(&mut self) {
        let now = Instant::now();
        let build = &self.build;
        self.held.retain_mut(|held| {
            if build.phase != Phase::Building || now >= held.deadline {
                send(&response(&held.id, build.status()));
                return false;
            }
            if let Some(token) = &held.progress_token
                && now >= held.next_progress
            {
                held.next_progress = now + Duration::from_secs(2);
                send(
                    &json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {
                        "progressToken": token,
                        "progress": build.elapsed_seconds(),
                        "message": build.current,
                    }}),
                );
            }
            true
        });
    }

    fn run(mut self, events: &Receiver<Event>, grace: Duration) {
        let grace_ends = Instant::now() + grace;
        loop {
            if self.waiting.is_some() && Instant::now() >= grace_ends {
                self.stop_waiting();
            }
            match events.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::Client(line)) => self.client(line),
                Ok(Event::ClientClosed) => {
                    self.stop_waiting();
                    match self.server.take() {
                        // Closing its input asks the server to finish.
                        Some(Server { mut child, input }) => {
                            drop(input);
                            while let Ok(event) = events.recv() {
                                match event {
                                    Event::ServerLine(line) => write_line(&line),
                                    Event::ServerClosed => break,
                                    _ => {}
                                }
                            }
                            let _ = child.wait();
                            return;
                        }
                        None => return,
                    }
                }
                Ok(Event::CargoLine(line)) => {
                    eprintln!("{line}");
                    self.build.line(&line);
                }
                Ok(Event::Built(executable)) => {
                    self.build.finish(executable.is_some());
                    self.executable = executable;
                    if self.waiting.is_some() {
                        self.stop_waiting();
                    } else {
                        self.hand_over();
                    }
                }
                Ok(Event::ServerLine(line)) => {
                    let replayed = serde_json::from_str::<Value>(&line)
                        .is_ok_and(|message| message["id"] == REPLAY_ID);
                    if !replayed {
                        write_line(&line);
                    }
                }
                Ok(Event::ServerClosed) => return,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.answer_held();
        }
    }
}

fn main() {
    let (sender, events) = channel();
    let client = sender.clone();
    std::thread::spawn(move || {
        let reader = forward(std::io::stdin(), client.clone(), Event::Client);
        let _ = reader.join();
        let _ = client.send(Event::ClientClosed);
    });
    start_build(sender.clone());
    let grace = std::env::var("RIDGECAST_LAUNCHER_GRACE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8_000);
    Launcher {
        events: sender,
        build: Build::new(),
        server: None,
        executable: None,
        held: Vec::new(),
        initialize: None,
        waiting: Some(Vec::new()),
    }
    .run(&events, Duration::from_millis(grace));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_server_artifact_names_the_executable() {
        let artifact = |name: &str| {
            json!({"reason": "compiler-artifact", "target": {"name": name},
                   "executable": "x/ridgecast-mcp"})
            .to_string()
        };
        assert_eq!(
            executable(&artifact("ridgecast-mcp")),
            Some(PathBuf::from("x/ridgecast-mcp"))
        );
        assert_eq!(executable(&artifact("serde")), None);
        assert_eq!(executable("not json"), None);
    }
}
