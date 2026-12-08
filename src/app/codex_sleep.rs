//! Read-only native checks before releasing a client of Codex's shared daemon.
//! All pipe I/O runs off the application thread. Dropping a probe stops only its proxy.
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::{Message, WebSocket};

use crate::terminal::TerminalId;

pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_THREADS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Backend {
    pub process: (u32, u64),
    pub executable: PathBuf,
    pub socket: PathBuf,
    pub socket_identity: Vec<u8>,
    pub registration: String,
}

#[derive(Debug, Clone)]
pub(super) struct Clearance {
    pub terminal: TerminalId,
    pub root: (u32, u64),
    pub backend: Backend,
    pub session: String,
    pub owner_input: Option<u64>,
    pub quiet_before_ms: u64,
    pub started: Instant,
}

pub(super) struct PendingProbe {
    pub context: Clearance,
    result: Receiver<Result<(), String>>,
    child: Option<Child>,
}

impl PendingProbe {
    #[cfg(test)]
    pub(super) fn completed_for_test(context: Clearance, answer: Result<(), String>) -> Self {
        let (sender, result) = mpsc::channel();
        sender.send(answer).unwrap();
        Self {
            context,
            result,
            child: None,
        }
    }
    pub fn start(context: Clearance) -> std::io::Result<Self> {
        if super::agent_sleep_helpers::registered_codex_backend().as_ref() != Some(&context.backend)
        {
            return Err(std::io::Error::other(
                "native daemon changed before idle check",
            ));
        }
        let mut child = Command::new(&context.backend.executable)
            .args(["app-server", "proxy", "--sock"])
            .arg(&context.backend.socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other("native idle-check pipes unavailable"));
        };
        let session = context.session.clone();
        let quiet_before_ms = context.quiet_before_ms;
        let (sender, result) = mpsc::channel();
        std::thread::spawn(move || {
            let answer = inspect(ProxyPipe { input, output }, &session, quiet_before_ms);
            let _ = sender.send(answer);
        });
        Ok(Self {
            context,
            result,
            child: Some(child),
        })
    }

    pub fn poll(&self) -> Option<Result<(), String>> {
        if self.context.started.elapsed() >= PROBE_TIMEOUT {
            return Some(Err("native idle check timed out".into()));
        }
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("native idle check disconnected".into())),
        }
    }
}

impl Drop for PendingProbe {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if !matches!(child.try_wait(), Ok(Some(_))) {
                // This handle is our read-only proxy, never the native daemon.
                let _ = child.kill();
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
        }
    }
}

struct ProxyPipe {
    input: ChildStdin,
    output: ChildStdout,
}
impl Read for ProxyPipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.output.read(buf)
    }
}
impl Write for ProxyPipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.input.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.input.flush()
    }
}

fn request<S: Read + Write>(
    socket: &mut WebSocket<S>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    socket
        .send(Message::Text(
            json!({"id":id,"method":method,"params":params})
                .to_string()
                .into(),
        ))
        .map_err(|_| "native idle-check write failed")?;
    // Bound unsolicited messages as well as message size and total wall time.
    for _ in 0..64 {
        match socket.read().map_err(|_| "native idle-check read failed")? {
            Message::Text(text) => {
                let value: Value =
                    serde_json::from_str(&text).map_err(|_| "invalid native reply")?;
                if value.get("id").and_then(Value::as_u64) == Some(id) {
                    return value
                        .get("result")
                        .cloned()
                        .ok_or_else(|| "native idle check rejected".into());
                }
            }
            Message::Ping(_) => {
                socket.flush().map_err(|_| "native ping failed")?;
            }
            Message::Close(_) => return Err("native idle-check connection closed".into()),
            _ => {}
        }
    }
    Err("too many native notifications".into())
}

fn loaded_ids(value: &Value) -> Result<HashSet<String>, String> {
    if value.get("nextCursor").is_some_and(|v| !v.is_null()) {
        return Err("native loaded-thread list is incomplete".into());
    }
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or("missing native thread list")?;
    if data.len() > MAX_THREADS {
        return Err("native thread list exceeds check limit".into());
    }
    data.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| "invalid native thread id".into())
        })
        .collect()
}

fn family(target: &str, threads: &HashMap<String, Value>) -> Result<HashSet<String>, String> {
    let root = threads.get(target).ok_or("native thread is not loaded")?;
    let session = root
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|session| !session.is_empty())
        .ok_or("missing native session identity")?;
    let mut family = HashSet::from([target.to_owned()]);
    for (id, thread) in threads {
        let member_session = thread
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty())
            .ok_or("unknown native session relation")?;
        for key in ["parentThreadId", "attachedToThreadId"] {
            if !matches!(thread.get(key), Some(Value::Null))
                && thread
                    .get(key)
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                return Err("unknown native parent relation".into());
            }
        }
        if member_session == session {
            family.insert(id.clone());
        }
    }
    loop {
        let before = family.len();
        for (id, thread) in threads {
            if ["parentThreadId", "attachedToThreadId"]
                .into_iter()
                .any(|key| {
                    thread
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|parent| family.contains(parent))
                })
            {
                family.insert(id.clone());
            }
        }
        if family.len() == before {
            break;
        }
    }
    Ok(family)
}

fn connect<S: Read + Write>(pipe: S) -> Result<WebSocket<S>, String> {
    let mut config = tungstenite::protocol::WebSocketConfig::default();
    config.max_message_size = Some(1024 * 1024);
    config.max_frame_size = Some(1024 * 1024);
    let (mut socket, _) =
        tungstenite::client::client_with_config("ws://localhost/", pipe, Some(config))
            .map_err(|_| "native idle-check handshake failed")?;
    request(
        &mut socket,
        1,
        "initialize",
        json!({"clientInfo":{"name":"kelpie_idle_check","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}),
    )?;
    socket
        .send(Message::Text(
            json!({"method":"initialized"}).to_string().into(),
        ))
        .map_err(|_| "native initialization failed")?;
    Ok(socket)
}

fn inspect<S: Read + Write>(pipe: S, target: &str, quiet_before_ms: u64) -> Result<(), String> {
    let mut socket = connect(pipe)?;
    let ids = loaded_ids(&request(
        &mut socket,
        2,
        "thread/loaded/list",
        json!({"limit":MAX_THREADS}),
    )?)?;
    let mut next_id = 3;
    let mut threads = HashMap::new();
    for id in &ids {
        let value = request(
            &mut socket,
            next_id,
            "thread/read",
            json!({"threadId":id,"includeTurns":false}),
        )?;
        next_id += 1;
        let thread = value
            .get("thread")
            .filter(|t| t.get("id").and_then(Value::as_str) == Some(id.as_str()))
            .ok_or("native thread identity mismatch")?;
        threads.insert(id.clone(), thread.clone());
    }
    let members = family(target, &threads)?;
    for id in &members {
        if threads[id].pointer("/status/type").and_then(Value::as_str) != Some("idle") {
            return Err("native conversation or descendant is active".into());
        }
        // Codex metadata is in whole Unix seconds. Equal seconds are ambiguous;
        // a turn completing during the frontend check cannot inherit old idle time.
        if threads[id]
            .get("updatedAt")
            .and_then(Value::as_u64)
            .is_none_or(|seconds| seconds >= quiet_before_ms / 1000)
        {
            return Err("native conversation changed during the frontend check".into());
        }
        let jobs = request(
            &mut socket,
            next_id,
            "thread/backgroundTerminals/list",
            json!({"threadId":id,"limit":1}),
        )?;
        next_id += 1;
        if jobs
            .get("data")
            .and_then(Value::as_array)
            .is_none_or(|jobs| !jobs.is_empty())
            || jobs.get("nextCursor").is_some_and(|v| !v.is_null())
        {
            return Err("native background work is present or unknown".into());
        }
    }
    // A stable list does not prove an existing descendant stayed idle during the probe.
    for id in members {
        let fresh = request(
            &mut socket,
            next_id,
            "thread/read",
            json!({"threadId":id,"includeTurns":false}),
        )?;
        next_id += 1;
        let fresh = fresh.get("thread").ok_or("missing native thread refresh")?;
        if fresh.get("id").and_then(Value::as_str) != Some(id.as_str())
            || fresh.pointer("/status/type").and_then(Value::as_str) != Some("idle")
            || [
                "sessionId",
                "parentThreadId",
                "attachedToThreadId",
                "updatedAt",
            ]
            .into_iter()
            .any(|key| fresh.get(key) != threads[&id].get(key))
        {
            return Err("native conversation changed during idle check".into());
        }
    }
    if loaded_ids(&request(
        &mut socket,
        next_id,
        "thread/loaded/list",
        json!({"limit":MAX_THREADS}),
    )?)? != ids
    {
        return Err("native loaded conversations changed during check".into());
    }
    let _ = socket.close(None);
    Ok(())
}

/// Disposable native qualification only: this observer never subscribes or loads
/// a thread and is bounded independently of the app's asynchronous idle checks.
#[cfg(all(test, unix))]
pub(super) fn observe_loaded_for_test(
    backend: &Backend,
    target: &str,
) -> Result<(HashSet<String>, String), String> {
    let mut child = Command::new(&backend.executable)
        .args(["app-server", "proxy", "--sock"])
        .arg(&backend.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("native observer pipes unavailable".into());
    };
    let target = target.to_owned();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let answer = (|| {
            let mut socket = connect(ProxyPipe { input, output })?;
            let ids = loaded_ids(&request(
                &mut socket,
                2,
                "thread/loaded/list",
                json!({"limit":MAX_THREADS}),
            )?)?;
            let thread = request(
                &mut socket,
                3,
                "thread/read",
                json!({"threadId":target,"includeTurns":false}),
            )?;
            if thread.pointer("/thread/id").and_then(Value::as_str) != Some(target.as_str()) {
                return Err("native observer returned a different conversation".into());
            }
            let status = thread
                .pointer("/thread/status/type")
                .and_then(Value::as_str)
                .ok_or("native observer omitted status")?
                .to_owned();
            let _ = socket.close(None);
            Ok((ids, status))
        })();
        let _ = send.send(answer);
    });
    let result = receive
        .recv_timeout(PROBE_TIMEOUT)
        .map_err(|_| "native observer timed out".to_owned());
    let _ = child.kill();
    let _ = child.wait();
    result?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exercise(
        child_status: &str,
        background_job: bool,
        list_changes: bool,
        missing_relation: bool,
    ) -> Result<(), String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let child_status = child_status.to_owned();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let mut lists = 0;
            let mut child_reads = 0;
            while let Ok(Message::Text(text)) = socket.read() {
                let value: Value = serde_json::from_str(&text).unwrap();
                let method = value["method"].as_str().unwrap();
                let result = match method {
                    "initialize" => json!({}),
                    "initialized" => continue,
                    "thread/loaded/list" => {
                        lists += 1;
                        if list_changes && lists > 1 {
                            json!({"data":["target","child","unrelated","new-thread"]})
                        } else {
                            json!({"data":["target","child","unrelated"],"nextCursor":null})
                        }
                    }
                    "thread/read" => {
                        let id = value["params"]["threadId"].as_str().unwrap();
                        if id == "child" {
                            child_reads += 1;
                        }
                        let attached = child_status.starts_with("attached-");
                        let state = match child_status.as_str() {
                            "recently-idle" | "changes-time" => "idle",
                            "attached-active" => "active",
                            "attached-idle" => "idle",
                            "becomes-active" if child_reads == 1 => "idle",
                            "becomes-active" => "active",
                            other => other,
                        };
                        let mut thread = json!({"id":id,"updatedAt":1,"parentThreadId":if id == "child" && !attached {Some("target")} else {None},
                            "attachedToThreadId":if id == "child" && attached {Some("target")} else {None},
                            "sessionId":if id == "unrelated" {"other"} else if attached && id == "child" {"attached-session"} else {"family"},
                            "status":{"type":if id == "child" {state} else if id == "unrelated" {"active"} else {"idle"}}});
                        if id == "child"
                            && (child_status == "recently-idle"
                                || (child_status == "changes-time" && child_reads > 1))
                        {
                            thread["updatedAt"] = json!(2);
                        }
                        if missing_relation && id == "child" {
                            thread.as_object_mut().unwrap().remove("sessionId");
                        }
                        json!({"thread":thread})
                    }
                    "thread/backgroundTerminals/list" => {
                        assert_ne!(value["params"]["threadId"], "unrelated");
                        if background_job && value["params"]["threadId"] == "child" {
                            json!({"data":[{"processId":"build"}]})
                        } else {
                            json!({"data":[],"nextCursor":null})
                        }
                    }
                    _ => panic!("idle probe must never mutate or subscribe: {method}"),
                };
                if socket
                    .send(Message::Text(
                        json!({"id":value["id"],"result":result}).to_string().into(),
                    ))
                    .is_err()
                {
                    break;
                }
            }
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let result = inspect(stream, "target", 2_000);
        server.join().unwrap();
        result
    }

    #[test]
    fn native_sleep_check_allows_quiet_family_while_unrelated_thread_works() {
        assert!(exercise("idle", false, false, false).is_ok());
    }

    #[test]
    fn native_sleep_check_rejects_busy_children_background_jobs_and_ambiguous_snapshot() {
        assert!(exercise("active", false, false, false).is_err());
        assert!(exercise("idle", true, false, false).is_err());
        assert!(exercise("idle", false, true, false).is_err());
        assert!(exercise("idle", false, false, true).is_err());
        assert!(exercise("attached-active", false, false, false).is_err());
        assert!(exercise("attached-idle", true, false, false).is_err());
        assert!(exercise("becomes-active", false, false, false).is_err());
        assert!(loaded_ids(&json!({"data":["target"],"nextCursor":"more"})).is_err());
    }

    #[test]
    fn native_sleep_rejects_work_completed_during_frontend_or_native_check() {
        assert!(exercise("recently-idle", false, false, false)
            .unwrap_err()
            .contains("frontend check"));
        assert!(exercise("changes-time", false, false, false)
            .unwrap_err()
            .contains("changed during idle check"));
    }

    #[test]
    fn native_family_rejects_empty_or_malformed_relations() {
        let root = json!({"id":"target","sessionId":"family","parentThreadId":null,"attachedToThreadId":null});
        for (key, value) in [
            ("sessionId", json!("")),
            ("parentThreadId", json!(17)),
            ("attachedToThreadId", json!({})),
            ("parentThreadId", json!("")),
        ] {
            let mut invalid = root.clone();
            invalid[key] = value;
            assert!(family("target", &HashMap::from([("target".into(), invalid)])).is_err());
        }
    }

    #[test]
    #[ignore = "read-only check of an explicitly selected live Codex test conversation"]
    fn inspect_live_native_sleep_guard() {
        let backend = super::super::agent_sleep_helpers::registered_codex_backend().unwrap();
        let context = Clearance {
            terminal: TerminalId::alloc(),
            root: (0, 0),
            backend: backend.clone(),
            session: std::env::var("KELPIE_SLEEP_INSPECT_SESSION").unwrap(),
            owner_input: None,
            quiet_before_ms: crate::supervisor::now_ms(),
            started: Instant::now(),
        };
        let probe = PendingProbe::start(context).unwrap();
        loop {
            if let Some(result) = probe.poll() {
                result.unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            crate::platform::process_start_token(backend.process.0),
            Some(backend.process.1)
        );
    }
}
