//! Host-side agent loop: minion calls the model itself (OpenRouter) and runs
//! each `bash` tool call in the configured sandbox. The model API key stays on
//! the host and never enters the sandbox.

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use openrouter_rs::OpenRouterClient;
use openrouter_rs::api::chat::{ChatCompletionRequest, Message};
use openrouter_rs::error::{HttpRequestErrorKind, OpenRouterError};
use openrouter_rs::types::{
    CompletionsResponse, FinishReason, ResponseUsage, Role, Tool, ToolCall,
};
use serde_json::{Value, json};

use crate::config::Config;
use crate::sandbox::{CommandOutput, Sandbox};

/// Longest tool output (in characters) sent back to the model; longer output
/// is truncated in the middle so the start and the end both stay visible.
pub const MAX_TOOL_OUTPUT_CHARS: usize = 40_000;

const MAX_BASH_TIMEOUT_SECS: i64 = 86_400;
const MAX_API_ATTEMPTS: u32 = 3;
const CONNECT_TIMEOUT_SECS: u64 = 10;
const COMMAND_PREVIEW_CHARS: usize = 80;

/// Runtime description sent as the system message, modelled on FreeHand's
/// prompt: a minimal loop, one `bash` tool, a status line after every turn.
pub const SYSTEM_PROMPT: &str = "\
You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, executes the tools you call, and appends their results. Nothing else is decided for you.\n\
\n\
Tool: bash. Every command runs as `bash -lc` in the repository root, which is the working directory. You can use it for reading, editing, building, testing, and git commands. A command that runs longer than its configured timeout (see the tool description, or pass timeout_s in the call) is killed. Each result shows the command, its combined stdout and stderr (truncated in the middle when very long), and its exit status.\n\
\n\
After each turn the framework appends one line with the turn number, token counts for that turn, and cost when known. Make the smallest change that fixes the problem. When done, commit your work on the current branch and leave the working tree clean. Do not push; the host pushes after you finish. Reply without calling a tool to end the attempt, and briefly say what you produced and where.";

/// Runs the host agent loop for one attempt until the model replies without
/// calling a tool. Returns the model's final reply text.
///
/// The attempt is bounded by `timeout`; model requests and every `bash` call
/// are clamped to the remaining time. Any `Err` is retried by the caller's
/// attempt loop with the error text as feedback.
pub async fn run_attempt(
    workdir: &Path,
    cfg: &Config,
    sandbox: &Sandbox,
    api_key: &str,
    task_prompt: &str,
    timeout: Duration,
) -> Result<String> {
    let model = cfg
        .agent
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .context("agent.model is not configured")?;
    let client = build_client(&cfg.agent.api_url, api_key)?;
    let tool = bash_tool(cfg.agent.bash_timeout_secs);
    let deadline = Instant::now() + timeout;
    let mut messages = vec![
        Message::new(Role::System, SYSTEM_PROMPT),
        Message::new(Role::User, task_prompt),
    ];

    for turn in 1..=cfg.agent.max_turns {
        let request = ChatCompletionRequest::builder()
            .model(model)
            .messages(messages.clone())
            .tools(vec![tool.clone()])
            .tool_choice_auto()
            .parallel_tool_calls(false)
            .build()
            .context("failed to build model request")?;
        let response = send_request(&client, &request, deadline, timeout).await?;

        let Some(choice) = response.choices.first() else {
            bail!("model returned no choices");
        };
        if let Some(error) = choice.error() {
            bail!("model returned an error choice: {}", error.message);
        }
        let Some(message) = choice.message() else {
            bail!("model returned a non-chat choice");
        };
        match choice.finish_reason() {
            Some(FinishReason::Length) => {
                bail!("model response was truncated (finish_reason=length)");
            }
            Some(FinishReason::ContentFilter) => {
                bail!("model response was blocked (finish_reason=content_filter)");
            }
            Some(FinishReason::Error) => {
                bail!("model returned an error (finish_reason=error)");
            }
            _ => {}
        }

        let assistant = Message::try_from(message).context("failed to read assistant message")?;
        let Some(tool_calls) = choice.tool_calls().filter(|calls| !calls.is_empty()) else {
            let reply = choice.content().unwrap_or_default().trim().to_string();
            messages.push(assistant);
            return Ok(reply);
        };

        messages.push(assistant);
        for call in tool_calls {
            let remaining = remaining_time(deadline, timeout)?;
            let result = execute_tool_call(workdir, sandbox, cfg, call, remaining, turn).await;
            messages.push(Message::tool_response_named(call.id(), call.name(), result));
        }
        messages.push(Message::new(
            Role::User,
            status_line(turn, response.usage.as_ref()),
        ));
    }

    bail!(
        "model reached max_turns ({}) without finishing",
        cfg.agent.max_turns
    )
}

fn build_client(api_url: &str, api_key: &str) -> Result<OpenRouterClient> {
    // reqwest is built with `rustls-no-provider`, so a process-wide crypto
    // provider must exist before any client is constructed; installing again
    // is a no-op (same pattern as `github::Github::new`).
    install_rustls_provider();

    let http_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .build()
        .context("failed to build model HTTP client")?;
    OpenRouterClient::builder()
        .api_key(api_key)
        .base_url(api_url.trim().trim_end_matches('/'))
        .x_title("minion-maintainer")
        .http_client(http_client)
        .build()
        .map_err(|error| anyhow!("failed to build model client: {error}"))
}

#[allow(deprecated)]
fn install_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn bash_tool(default_timeout_secs: u64) -> Tool {
    Tool::new(
        "bash",
        &format!(
            "Run a bash command (bash -lc) in the repository root. Returns the command's output (stdout and stderr) and exit code. The process is killed after timeout_s seconds (default {default_timeout_secs}). Use it for reading, editing, building, testing, and git commands."
        ),
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The bash command line to run."
                },
                "timeout_s": {
                    "type": "integer",
                    "description": format!("Seconds before the command is killed (default {default_timeout_secs}).")
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
    )
}

/// Sends one chat request, retrying transient API/network failures a small
/// bounded number of times (1s then 2s backoff) within the attempt deadline.
async fn send_request(
    client: &OpenRouterClient,
    request: &ChatCompletionRequest,
    deadline: Instant,
    timeout: Duration,
) -> Result<CompletionsResponse> {
    let mut attempt = 1;
    loop {
        let remaining = remaining_time(deadline, timeout)?;
        let result = tokio::time::timeout(remaining, client.chat().create(request)).await;
        let error = match result {
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(error)) => error,
            Err(_) => bail!("{}", timeout_message(timeout)),
        };
        if attempt >= MAX_API_ATTEMPTS || !is_retryable(&error) {
            return Err(anyhow!("model request failed: {error}"));
        }
        // A server-provided Retry-After wins, capped so a hostile header
        // cannot stall the attempt; otherwise 1s, then 2s.
        let backoff = match &error {
            OpenRouterError::Api(api) => api
                .retry_after
                .map(|delay| delay.min(Duration::from_secs(10)))
                .unwrap_or_else(|| Duration::from_secs(1 << (attempt - 1))),
            _ => Duration::from_secs(1 << (attempt - 1)),
        };
        let remaining = remaining_time(deadline, timeout)?;
        let wait = backoff.min(remaining);
        eprintln!(
            "host-agent: transient model request failure; retrying in {}s",
            wait.as_secs()
        );
        tokio::time::sleep(wait).await;
        attempt += 1;
    }
}

/// Transient failures worth retrying: HTTP 408/429/5xx and connect/timeout
/// errors. Everything else fails the attempt immediately.
fn is_retryable(error: &OpenRouterError) -> bool {
    match error {
        OpenRouterError::Api(error) => error.is_retryable(),
        OpenRouterError::HttpRequest(error) => matches!(
            error.kind(),
            HttpRequestErrorKind::Timeout | HttpRequestErrorKind::Connect
        ),
        _ => false,
    }
}

fn timeout_message(timeout: Duration) -> String {
    if timeout.subsec_nanos() == 0 {
        format!("host agent timed out after {}s", timeout.as_secs())
    } else {
        format!("host agent timed out after {:.1}s", timeout.as_secs_f64())
    }
}

fn remaining_time(deadline: Instant, timeout: Duration) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        bail!("{}", timeout_message(timeout));
    }
    Ok(remaining)
}

#[derive(Debug, PartialEq, Eq)]
struct BashArguments {
    command: String,
    timeout_secs: u64,
}

/// Parses `bash` tool arguments. Errors are returned as tool-result text so
/// the model sees what was wrong and nothing runs.
fn parse_bash_arguments(raw: &str, default_timeout_secs: u64) -> Result<BashArguments, String> {
    let value: Value = serde_json::from_str(raw).map_err(|error| {
        format!("bash: arguments are not valid JSON ({error}); nothing was run")
    })?;
    let Some(object) = value.as_object() else {
        return Err("bash: arguments must be a JSON object; nothing was run".to_string());
    };
    let Some(command) = object.get("command").and_then(Value::as_str) else {
        return Err(
            "bash: missing or invalid argument \"command\" (must be a string); nothing was run"
                .to_string(),
        );
    };
    let timeout_secs = match object.get("timeout_s") {
        None | Some(Value::Null) => default_timeout_secs,
        Some(value) => match value.as_i64() {
            Some(seconds) => seconds.clamp(1, MAX_BASH_TIMEOUT_SECS) as u64,
            None => {
                return Err(
                    "bash: timeout_s must be an integer number of seconds; nothing was run"
                        .to_string(),
                );
            }
        },
    };
    Ok(BashArguments {
        command: command.to_string(),
        timeout_secs,
    })
}

async fn execute_tool_call(
    workdir: &Path,
    sandbox: &Sandbox,
    cfg: &Config,
    call: &ToolCall,
    remaining: Duration,
    turn: u32,
) -> String {
    let name = call.name();
    if name != "bash" {
        return format!("unknown tool {name}");
    }
    let arguments = match parse_bash_arguments(call.arguments_json(), cfg.agent.bash_timeout_secs) {
        Ok(arguments) => arguments,
        Err(message) => return message,
    };

    let budget = Duration::from_secs(arguments.timeout_secs);
    let timeout = budget.min(remaining);
    let timeout_label = if timeout == budget {
        format!("{}s", arguments.timeout_secs)
    } else {
        format!("{:.1}s", timeout.as_secs_f64())
    };
    eprintln!(
        "host-agent: turn {turn}: bash {}",
        preview_command(&arguments.command)
    );

    let argv = vec![
        "bash".to_string(),
        "-lc".to_string(),
        arguments.command.clone(),
    ];
    let started = Instant::now();
    match sandbox.run(workdir, &argv, None, timeout).await {
        Ok(out) => {
            let elapsed = started.elapsed();
            eprintln!(
                "host-agent: turn {turn}: {}",
                bash_tail(&out, elapsed, &timeout_label)
            );
            format_bash_result(&arguments.command, &out, elapsed, &timeout_label)
        }
        Err(error) => {
            eprintln!("host-agent: turn {turn}: bash failed to run");
            format!("bash: {error:#}")
        }
    }
}

fn preview_command(command: &str) -> String {
    let single: String = command
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let single = single.trim();
    if single.chars().count() <= COMMAND_PREVIEW_CHARS {
        return single.to_string();
    }
    let mut preview: String = single.chars().take(COMMAND_PREVIEW_CHARS).collect();
    preview.push_str("...");
    preview
}

fn format_bash_result(
    command: &str,
    out: &CommandOutput,
    elapsed: Duration,
    timeout_label: &str,
) -> String {
    let combined = combine_output(&out.stdout, &out.stderr);
    let shown = truncate_middle(&combined, MAX_TOOL_OUTPUT_CHARS);
    let mut text = format!("$ {command}\n");
    if !shown.is_empty() {
        text.push_str(&shown);
        text.push('\n');
    }
    text.push_str(&bash_tail(out, elapsed, timeout_label));
    text
}

fn bash_tail(out: &CommandOutput, elapsed: Duration, timeout_label: &str) -> String {
    if out.timed_out {
        format!("[killed after {timeout_label} timeout]")
    } else {
        let status = match out.exit_code {
            Some(code) => format!("exit {code}"),
            None => "exit unknown".to_string(),
        };
        format!("[{status}, {:.1}s]", elapsed.as_secs_f64())
    }
}

/// stdout followed by stderr, each trimmed at the end; empty when both are
/// blank.
fn combine_output(stdout: &str, stderr: &str) -> String {
    let stdout = stdout.trim_end();
    let stderr = stderr.trim_end();
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

/// Truncates `text` to `max_chars` characters by keeping the first and last
/// halves and inserting a marker with the number of removed characters.
fn truncate_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let head = max_chars / 2;
    let tail = max_chars - head;
    let removed = count - max_chars;
    let head_text: String = text.chars().take(head).collect();
    let tail_text: String = text.chars().skip(count - tail).collect();
    format!("{head_text}\n…[{removed} chars truncated]…\n{tail_text}")
}

/// One-line status note appended after every tool turn, so the model sees a
/// minimal meter of tokens and cost.
fn status_line(turn: u32, usage: Option<&ResponseUsage>) -> String {
    let Some(usage) = usage else {
        return format!("[harness] turn {turn} | usage unavailable");
    };
    let cached = usage
        .prompt_tokens_details
        .as_ref()
        .and_then(|details| details.cached_tokens)
        .unwrap_or(0);
    let mut line = format!(
        "[harness] turn {turn} | input {} (cached {cached}) output {} tokens",
        usage.prompt_tokens, usage.completion_tokens
    );
    if let Some(cost) = usage.cost {
        let _ = write!(line, " | ${cost:.2}");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, AgentMode};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::net::tcp::OwnedReadHalf;

    // -----------------------------------------------------------------------
    // Mock OpenRouter server: replays scripted replies in order.
    // -----------------------------------------------------------------------

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        headers: BTreeMap<String, String>,
        path: String,
        body: Value,
    }

    #[derive(Clone)]
    struct MockReply {
        status: u16,
        reason: &'static str,
        body: Value,
    }

    impl MockReply {
        fn ok(body: Value) -> Self {
            Self {
                status: 200,
                reason: "OK",
                body,
            }
        }

        fn error(status: u16, reason: &'static str, body: Value) -> Self {
            Self {
                status,
                reason,
                body,
            }
        }
    }

    struct MockModel {
        url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
    }

    impl MockModel {
        async fn start(script: Vec<MockReply>) -> Self {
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

        fn requests(&self) -> Vec<RecordedRequest> {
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

        let mut headers = BTreeMap::new();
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

    fn tool_call_reply(id: &str, name: &str, arguments: &str) -> Value {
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

    fn text_reply(content: &str) -> Value {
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

    fn host_config(api_url: &str) -> Config {
        Config {
            agent: AgentConfig {
                enabled: true,
                mode: AgentMode::Host,
                model: Some("test/model".to_string()),
                api_url: api_url.to_string(),
                timeout_secs: 30,
                ..AgentConfig::default()
            },
            ..Config::default()
        }
    }

    fn host_sandbox() -> Sandbox {
        Sandbox::new(&crate::config::SandboxConfig::default(), &[]).unwrap()
    }

    fn error_text(err: anyhow::Error) -> String {
        format!("{err:#}")
    }

    // -----------------------------------------------------------------------
    // Pure helpers.
    // -----------------------------------------------------------------------

    #[test]
    fn bash_tool_schema_names_bash_and_requires_command() {
        let tool = bash_tool(120);
        assert_eq!(tool.tool_type, "function");
        assert_eq!(tool.function.name, "bash");
        assert!(
            tool.function.description.contains("default 120"),
            "{tool:?}"
        );
        assert!(
            bash_tool(45).function.description.contains("default 45"),
            "tool description should use the configured default timeout"
        );
        assert_eq!(tool.function.parameters["required"], json!(["command"]));
        assert_eq!(
            tool.function.parameters["properties"]["command"]["type"],
            "string"
        );
        assert_eq!(
            tool.function.parameters["properties"]["timeout_s"]["type"],
            "integer"
        );
        assert_eq!(tool.function.parameters["additionalProperties"], false);
    }

    #[test]
    fn parse_bash_arguments_defaults_and_clamps_timeout() {
        let default = parse_bash_arguments(r#"{"command":"ls"}"#, 120).unwrap();
        assert_eq!(default.command, "ls");
        assert_eq!(default.timeout_secs, 120);

        let null = parse_bash_arguments(r#"{"command":"ls","timeout_s":null}"#, 45).unwrap();
        assert_eq!(null.timeout_secs, 45);

        let given = parse_bash_arguments(r#"{"command":"ls","timeout_s":30}"#, 120).unwrap();
        assert_eq!(given.timeout_secs, 30);

        let zero = parse_bash_arguments(r#"{"command":"ls","timeout_s":0}"#, 120).unwrap();
        assert_eq!(zero.timeout_secs, 1);

        let negative = parse_bash_arguments(r#"{"command":"ls","timeout_s":-5}"#, 120).unwrap();
        assert_eq!(negative.timeout_secs, 1);

        let huge = parse_bash_arguments(r#"{"command":"ls","timeout_s":999999}"#, 120).unwrap();
        assert_eq!(huge.timeout_secs, 86_400);

        let empty =
            parse_bash_arguments(r#"{"command":""}"#, 120).expect("empty command is allowed");
        assert_eq!(empty.command, "");
    }

    #[test]
    fn parse_bash_arguments_rejects_bad_input_with_tool_text() {
        let invalid = parse_bash_arguments("{not json", 120).unwrap_err();
        assert!(
            invalid.contains("arguments are not valid JSON"),
            "{invalid}"
        );
        assert!(invalid.contains("nothing was run"), "{invalid}");

        let array = parse_bash_arguments("[]", 120).unwrap_err();
        assert!(array.contains("must be a JSON object"), "{array}");

        let missing = parse_bash_arguments(r#"{"timeout_s":5}"#, 120).unwrap_err();
        assert!(missing.contains("command"), "{missing}");
        assert!(missing.contains("nothing was run"), "{missing}");

        let wrong_type = parse_bash_arguments(r#"{"command":42}"#, 120).unwrap_err();
        assert!(wrong_type.contains("command"), "{wrong_type}");

        for bad in [
            r#"{"command":"ls","timeout_s":"5"}"#,
            r#"{"command":"ls","timeout_s":1.5}"#,
        ] {
            let err = parse_bash_arguments(bad, 120).unwrap_err();
            assert!(err.contains("timeout_s must be an integer"), "{bad}: {err}");
        }
    }

    #[test]
    fn truncate_middle_keeps_head_tail_and_reports_removed_chars() {
        assert_eq!(truncate_middle("short", 10), "short");
        assert_eq!(truncate_middle("ten chars!", 10), "ten chars!");
        assert_eq!(
            truncate_middle("0123456789", 4),
            "01\n…[6 chars truncated]…\n89"
        );
        assert_eq!(
            truncate_middle("0123456789", 5),
            "01\n…[5 chars truncated]…\n789"
        );

        // Multi-byte characters are counted and sliced by character.
        let unicode = "é".repeat(10);
        let truncated = truncate_middle(&unicode, 4);
        assert_eq!(truncated, "éé\n…[6 chars truncated]…\néé");
    }

    #[test]
    fn combine_output_prefers_stdout_then_stderr() {
        assert_eq!(combine_output("", ""), "");
        assert_eq!(combine_output("out\n", ""), "out");
        assert_eq!(combine_output("", "err\n"), "err");
        assert_eq!(combine_output("out\n", "err\n"), "out\nerr");
        // Whitespace-only output counts as blank.
        assert_eq!(combine_output(" \n", "\n"), "");
    }

    #[test]
    fn format_bash_result_shows_command_output_and_exit_or_timeout() {
        let out = CommandOutput {
            exit_code: Some(1),
            success: false,
            timed_out: false,
            stdout: "out\n".to_string(),
            stderr: "err\n".to_string(),
        };
        assert_eq!(
            format_bash_result("false", &out, Duration::from_millis(500), "5s"),
            "$ false\nout\nerr\n[exit 1, 0.5s]"
        );

        let quiet = CommandOutput {
            exit_code: Some(0),
            success: true,
            timed_out: false,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert_eq!(
            format_bash_result("true", &quiet, Duration::from_secs(0), "120s"),
            "$ true\n[exit 0, 0.0s]"
        );

        let timed_out = CommandOutput {
            exit_code: None,
            success: false,
            timed_out: true,
            stdout: "partial\n".to_string(),
            stderr: String::new(),
        };
        assert_eq!(
            format_bash_result("sleep 10", &timed_out, Duration::from_secs(5), "5s"),
            "$ sleep 10\npartial\n[killed after 5s timeout]"
        );

        let signalled = CommandOutput {
            exit_code: None,
            success: false,
            timed_out: false,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert_eq!(
            format_bash_result("kill -9 $$", &signalled, Duration::from_millis(100), "5s"),
            "$ kill -9 $$\n[exit unknown, 0.1s]"
        );
    }

    #[test]
    fn preview_command_truncates_and_flattens_control_chars() {
        assert_eq!(preview_command("echo hi"), "echo hi");
        assert_eq!(preview_command("echo hi\nthere"), "echo hi there");
        assert_eq!(preview_command("  echo\thi  "), "echo hi");

        let long = "x".repeat(100);
        let preview = preview_command(&long);
        assert_eq!(preview.chars().count(), 83);
        assert!(preview.ends_with("..."), "{preview}");

        let exact = "y".repeat(80);
        assert_eq!(preview_command(&exact), exact);
    }

    #[test]
    fn status_line_formats_usage_and_cost() {
        let usage: ResponseUsage = serde_json::from_value(json!({
            "prompt_tokens": 1200,
            "completion_tokens": 34,
            "total_tokens": 1234,
            "prompt_tokens_details": {"cached_tokens": 900}
        }))
        .unwrap();
        assert_eq!(
            status_line(1, Some(&usage)),
            "[harness] turn 1 | input 1200 (cached 900) output 34 tokens"
        );

        let with_cost: ResponseUsage = serde_json::from_value(json!({
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "total_tokens": 12,
            "cost": 0.0125
        }))
        .unwrap();
        assert_eq!(
            status_line(3, Some(&with_cost)),
            "[harness] turn 3 | input 10 (cached 0) output 2 tokens | $0.01"
        );

        assert_eq!(status_line(2, None), "[harness] turn 2 | usage unavailable");
    }

    // -----------------------------------------------------------------------
    // Loop behaviour against a mock OpenRouter server and host sandbox.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn runs_bash_tool_call_and_returns_final_reply() {
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply(
                "call-1",
                "bash",
                r#"{"command":"echo hello > out.txt"}"#,
            )),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("out.txt")).unwrap(),
            "hello\n"
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/chat/completions");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer test-key")
        );
        let first = &requests[0].body;
        assert_eq!(first["model"], "test/model");
        assert_eq!(first["tool_choice"], "auto");
        assert_eq!(first["parallel_tool_calls"], false);
        assert_eq!(first["tools"][0]["type"], "function");
        assert_eq!(first["tools"][0]["function"]["name"], "bash");
        let messages = first["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .contains("minimal framework"),
            "{messages:?}"
        );
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "fix the thing");

        let second_messages = requests[1].body["messages"].as_array().unwrap();
        let assistant = &second_messages[2];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["tool_calls"][0]["id"], "call-1");
        let tool_message = &second_messages[3];
        assert_eq!(tool_message["role"], "tool");
        assert_eq!(tool_message["tool_call_id"], "call-1");
        assert_eq!(tool_message["name"], "bash");
        let tool_content = tool_message["content"].as_str().unwrap();
        assert!(
            tool_content.starts_with("$ echo hello > out.txt\n"),
            "{tool_content}"
        );
        assert!(tool_content.contains("[exit 0,"), "{tool_content}");
        let status = &second_messages[4];
        assert_eq!(status["role"], "user");
        assert_eq!(
            status["content"],
            "[harness] turn 1 | input 10 (cached 0) output 5 tokens"
        );
    }

    #[tokio::test]
    async fn reasoning_fields_are_preserved_across_tool_turns() {
        let mut reply = tool_call_reply("call-1", "bash", r#"{"command":"true"}"#);
        reply["choices"][0]["message"]["reasoning_details"] = json!([{
            "type": "reasoning.encrypted",
            "data": "opaque",
            "signature": "sig-1"
        }]);
        let mock = MockModel::start(vec![
            MockReply::ok(reply),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        let requests = mock.requests();
        let assistant = &requests[1].body["messages"][2];
        assert_eq!(
            assistant["reasoning_details"][0]["signature"], "sig-1",
            "{assistant}"
        );
    }

    #[tokio::test]
    async fn long_tool_output_is_truncated_in_the_middle() {
        let command = "yes 0123456789 | head -n 10000";
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply(
                "call-1",
                "bash",
                &json!({"command": command}).to_string(),
            )),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        let content = requests[1].body["messages"][3]["content"].as_str().unwrap();
        assert!(
            content.starts_with(&format!("$ {command}\n0123456789")),
            "{content}"
        );
        assert!(content.contains("chars truncated]…\n"), "{content}");
        let tail = content.rsplit('\n').next().unwrap_or_default();
        assert!(tail.starts_with("[exit 0, "), "{content}");
        assert!(tail.ends_with("s]"), "{content}");
    }

    #[tokio::test]
    async fn sandbox_run_error_is_returned_to_the_model() {
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply("call-1", "bash", r#"{"command":"true"}"#)),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        // A wrapper that cannot start: the sandbox run fails before bash runs.
        let sandbox = Sandbox::new(
            &crate::config::SandboxConfig {
                backend: crate::config::SandboxBackend::Custom,
                command: vec!["minion-maintainer-no-such-wrapper".to_string()],
                ..crate::config::SandboxConfig::default()
            },
            &[],
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        let content = requests[1].body["messages"][3]["content"].as_str().unwrap();
        assert!(content.starts_with("bash: "), "{content}");
        assert!(
            content.contains("minion-maintainer-no-such-wrapper"),
            "{content}"
        );
    }

    #[tokio::test]
    async fn api_error_is_returned_as_attempt_error() {
        let mock = MockModel::start(vec![MockReply::error(
            401,
            "Unauthorized",
            json!({"error": {"code": 401, "message": "invalid api key"}}),
        )])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "bad-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();

        let text = error_text(err);
        assert!(text.contains("model request failed"), "{text}");
        assert!(
            text.contains("401") || text.contains("invalid api key"),
            "{text}"
        );
        // Authentication errors are not retried.
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn transient_api_error_is_retried_then_succeeds() {
        let mock = MockModel::start(vec![
            MockReply::error(
                503,
                "Service Unavailable",
                json!({"error": {"code": 503, "message": "busy"}}),
            ),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        assert_eq!(mock.requests().len(), 2);
    }

    #[tokio::test]
    async fn invalid_tool_arguments_are_fed_back_to_the_model() {
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply("call-1", "bash", "{not json")),
            MockReply::ok(text_reply("sorry")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "sorry");
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let tool_message = &requests[1].body["messages"][3];
        assert_eq!(tool_message["role"], "tool");
        let content = tool_message["content"].as_str().unwrap();
        assert!(
            content.contains("bash: arguments are not valid JSON"),
            "{content}"
        );
        assert!(content.contains("nothing was run"), "{content}");
    }

    #[tokio::test]
    async fn parallel_tool_calls_run_in_order() {
        let mut reply = tool_call_reply("call-1", "bash", r#"{"command":"echo one"}"#);
        reply["choices"][0]["message"]["tool_calls"] = json!([
            {
                "id": "call-1",
                "type": "function",
                "function": {"name": "bash", "arguments": r#"{"command":"echo one"}"#}
            },
            {
                "id": "call-2",
                "type": "function",
                "function": {"name": "bash", "arguments": r#"{"command":"echo two"}"#}
            }
        ]);
        let mock = MockModel::start(vec![
            MockReply::ok(reply),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        let requests = mock.requests();
        let messages = requests[1].body["messages"].as_array().unwrap();
        assert_eq!(messages[3]["tool_call_id"], "call-1");
        assert_eq!(messages[4]["tool_call_id"], "call-2");
        let first = messages[3]["content"].as_str().unwrap();
        assert!(first.contains("$ echo one\none\n[exit 0,"), "{first}");
        let second = messages[4]["content"].as_str().unwrap();
        assert!(second.contains("$ echo two\ntwo\n[exit 0,"), "{second}");
        assert_eq!(messages[5]["role"], "user");
    }

    #[tokio::test]
    async fn unknown_tool_is_reported_to_the_model() {
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply("call-1", "read_file", "{}")),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        let requests = mock.requests();
        assert_eq!(
            requests[1].body["messages"][3]["content"],
            "unknown tool read_file"
        );
    }

    #[tokio::test]
    async fn command_timeout_is_reported_to_the_model() {
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply(
                "call-1",
                "bash",
                r#"{"command":"sleep 2"}"#,
            )),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let mut cfg = host_config(&mock.url);
        cfg.agent.bash_timeout_secs = 1;
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        let content = requests[1].body["messages"][3]["content"].as_str().unwrap();
        assert!(content.contains("[killed after 1s timeout]"), "{content}");
    }

    #[tokio::test]
    async fn attempt_deadline_ends_the_run() {
        let mock = MockModel::start(vec![MockReply::ok(tool_call_reply(
            "call-1",
            "bash",
            r#"{"command":"sleep 5"}"#,
        ))])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let started = Instant::now();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();

        let text = error_text(err);
        assert!(text.contains("host agent timed out after 1s"), "{text}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "deadline run took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn subsecond_deadline_is_formatted_with_one_decimal() {
        let err = remaining_time(
            Instant::now() - Duration::from_millis(1),
            Duration::from_millis(500),
        )
        .unwrap_err();
        let text = error_text(err);
        assert!(text.contains("host agent timed out after 0.5s"), "{text}");
    }

    #[tokio::test]
    async fn max_turns_is_enforced() {
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply("call-1", "bash", r#"{"command":"true"}"#)),
            MockReply::ok(tool_call_reply("call-2", "bash", r#"{"command":"true"}"#)),
        ])
        .await;
        let mut cfg = host_config(&mock.url);
        cfg.agent.max_turns = 2;
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();

        let text = error_text(err);
        assert!(text.contains("max_turns (2)"), "{text}");
        assert_eq!(mock.requests().len(), 2);
    }

    #[tokio::test]
    async fn truncated_response_fails_the_attempt() {
        let mock = MockModel::start(vec![MockReply::ok(json!({
            "id": "mock",
            "object": "chat.completion",
            "created": 1,
            "model": "mock",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "partial"},
                "finish_reason": "length"
            }]
        }))])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();

        let text = error_text(err);
        assert!(text.contains("truncated (finish_reason=length)"), "{text}");
    }

    #[tokio::test]
    async fn missing_model_fails_before_any_request() {
        let mut cfg = host_config("http://127.0.0.1:1");
        cfg.agent.model = None;
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &sandbox,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();

        let text = error_text(err);
        assert!(text.contains("agent.model"), "{text}");
    }
}
