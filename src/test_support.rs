//! Helpers shared by unit tests: a mock OpenRouter server and a host-run
//! scripted executor for the agent loop. Integration tests under `tests/` keep
//! their own copies because they compile the crate without `cfg(test)`.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::net::tcp::OwnedReadHalf;

use crate::sandbox::{CommandOutput, ScriptedExecutor};

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub headers: std::collections::BTreeMap<String, String>,
    pub path: String,
    pub body: Value,
}

#[derive(Clone)]
pub struct MockReply {
    pub status: u16,
    pub reason: &'static str,
    pub body: Value,
}

impl MockReply {
    pub fn ok(body: Value) -> Self {
        Self {
            status: 200,
            reason: "OK",
            body,
        }
    }

    pub fn error(status: u16, reason: &'static str, body: Value) -> Self {
        Self {
            status,
            reason,
            body,
        }
    }
}

/// Mock OpenRouter server: replays scripted replies in order, then answers
/// every further request with HTTP 500.
pub struct MockModel {
    pub url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl MockModel {
    pub async fn start(script: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let loop_requests = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut script = script.into_iter();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = Arc::clone(&loop_requests);
                let reply = script.next().unwrap_or_else(|| {
                    MockReply::error(
                        500,
                        "Internal Server Error",
                        json!({"error": {"message": "unexpected request"}}),
                    )
                });
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let Some(request) = read_request(&mut reader).await else {
                        return;
                    };
                    requests.lock().unwrap().push(request);
                    let body = reply.body.to_string();
                    let head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        reply.status,
                        reply.reason,
                        body.len()
                    );
                    let _ = write_half.write_all(head.as_bytes()).await;
                    let _ = write_half.write_all(body.as_bytes()).await;
                    let _ = write_half.shutdown().await;
                });
            }
        });
        Self {
            url: format!("http://{addr}"),
            requests,
        }
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

async fn read_request(reader: &mut BufReader<OwnedReadHalf>) -> Option<RecordedRequest> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let _method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = std::collections::BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.ok()? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await.ok()?;
    }
    Some(RecordedRequest {
        headers,
        path,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    })
}

pub fn tool_call_reply(id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "id": "mock",
        "object": "chat.completion",
        "created": 1,
        "model": "mock",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    })
}

pub fn text_reply(content: &str) -> Value {
    json!({
        "id": "mock",
        "object": "chat.completion",
        "created": 1,
        "model": "mock",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 20,
            "completion_tokens": 3,
            "total_tokens": 23,
            "prompt_tokens_details": {"cached_tokens": 4},
            "cost": 0.0125
        }
    })
}

/// A scripted executor that runs each command on the host in `workdir`, the
/// way the old host sandbox backend did. It keeps the agent-loop tests fast
/// and runnable without KVM while the real microVM path is covered by the
/// ignored VM tests and the engine tests.
pub fn host_executor(workdir: &Path) -> ScriptedExecutor {
    let dir = workdir.to_path_buf();
    ScriptedExecutor::new(move |argv, stdin, timeout| run_host_command(&dir, argv, stdin, timeout))
}

/// How long to wait for output pipes to reach EOF after the child is gone; a
/// grandchild that inherited the pipes is left behind instead of hanging the
/// test.
const READER_GRACE: Duration = Duration::from_secs(1);

fn run_host_command(
    dir: &Path,
    argv: &[String],
    stdin: Option<&str>,
    timeout: Duration,
) -> Result<CommandOutput, String> {
    let Some((program, args)) = argv.split_first() else {
        return Err("sandbox command must not be empty".to_string());
    };
    let mut child = std::process::Command::new(program)
        .args(args)
        .current_dir(dir)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn {program:?}: {err}"))?;
    if let (Some(text), Some(mut handle)) = (stdin, child.stdin.take()) {
        use std::io::Write as _;
        let data = text.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = handle.write_all(&data);
        });
    }
    let stdout_pipe = child.stdout.take().unwrap();
    let stderr_pipe = child.stderr.take().unwrap();
    let stdout_thread = std::thread::spawn(move || read_pipe(stdout_pipe));
    let stderr_thread = std::thread::spawn(move || read_pipe(stderr_pipe));

    let deadline = Instant::now() + timeout;
    let waited = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break Ok(None);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("failed to wait for {program:?}: {err}"));
            }
        }
    };
    let stdout = join_with_grace(stdout_thread, READER_GRACE);
    let stderr = join_with_grace(stderr_thread, READER_GRACE);
    match waited? {
        Some(status) => Ok(CommandOutput {
            exit_code: status.code(),
            success: status.success(),
            timed_out: false,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }),
        None => Ok(CommandOutput::timed_out()),
    }
}

/// Joins a pipe reader thread, giving up after `grace` (the thread is
/// detached, not waited for, if a descendant still holds the pipe open).
fn join_with_grace(handle: std::thread::JoinHandle<Vec<u8>>, grace: Duration) -> Vec<u8> {
    let deadline = Instant::now() + grace;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return Vec::new();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.join().unwrap_or_default()
}

fn read_pipe(mut pipe: impl std::io::Read) -> Vec<u8> {
    let mut buffer = Vec::new();
    let _ = pipe.read_to_end(&mut buffer);
    buffer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn host_command_captures_output_and_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let out = run_host_command(
            tmp.path(),
            &strings(&["sh", "-c", "pwd; echo err >&2; exit 3"]),
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(out.exit_code, Some(3));
        assert!(!out.success);
        assert!(!out.timed_out);
        assert_eq!(
            out.stdout.trim(),
            std::fs::canonicalize(tmp.path()).unwrap().to_string_lossy()
        );
        assert_eq!(out.stderr, "err\n");
    }

    #[test]
    fn host_command_delivers_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let out = run_host_command(
            tmp.path(),
            &strings(&["sh", "-c", "cat"]),
            Some("abc"),
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(out.success, "{out:?}");
        assert_eq!(out.stdout, "abc");
    }

    #[test]
    fn host_command_timeout_returns_promptly_even_with_a_grandchild_holding_pipes() {
        let tmp = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let out = run_host_command(
            tmp.path(),
            &strings(&["sh", "-c", "sleep 5 & wait"]),
            None,
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(out.timed_out, "{out:?}");
        assert!(!out.success, "{out:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timed out command took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn host_command_spawn_failure_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let err = run_host_command(
            tmp.path(),
            &strings(&["minion-maintainer-no-such-program"]),
            None,
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(err.contains("minion-maintainer-no-such-program"), "{err}");
    }
}
