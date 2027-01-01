//! Host-side agent loop: minion calls the model itself (OpenRouter) and runs
//! each `bash` tool call in the configured sandbox. The model API key stays on
//! the host and never enters the sandbox. The conversation (without the system
//! message) is stored as an editable transcript at
//! `<workdir>/.git/minion/transcript.json`; edits the model makes to that file
//! are adopted before the next model call.

use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use openrouter_rs::OpenRouterClient;
use openrouter_rs::api::chat::{ChatCompletionRequest, Message};
use openrouter_rs::error::{HttpRequestErrorKind, OpenRouterError};
use openrouter_rs::types::{
    CompletionsResponse, FinishReason, ResponseUsage, Role, Tool, ToolCall,
};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, mkdirat, openat, renameat, unlinkat};
use serde_json::{Value, json};

use crate::config::Config;
use crate::sandbox::{CommandOutput, SandboxSession};

/// Longest tool output (in characters) sent back to the model; longer output
/// is truncated in the middle so the start and the end both stay visible.
pub const MAX_TOOL_OUTPUT_CHARS: usize = 40_000;

/// Model-editable transcript path, relative to the repository root (the
/// sandbox working directory). It lives inside `.git` so it never shows up as
/// a working-tree change, and the same relative path works in every sandbox
/// backend (the container backend mounts the workspace at `/work`).
pub const TRANSCRIPT_RELATIVE_PATH: &str = ".git/minion/transcript.json";

const TRANSCRIPT_TMP_FILE: &str = "transcript.json.tmp";
/// Largest transcript file loaded from disk; a larger edit is refused instead
/// of being read into memory.
const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024 * 1024;
const MAX_BASH_TIMEOUT_SECS: i64 = 86_400;
const MAX_API_ATTEMPTS: u32 = 3;
const CONNECT_TIMEOUT_SECS: u64 = 10;
const COMMAND_PREVIEW_CHARS: usize = 80;
const REJECTION_MESSAGE_CHARS: usize = 300;

/// Runtime description sent as the system message, modelled on FreeHand's
/// prompt: a minimal loop, one `bash` tool, a model-editable transcript, and a
/// status line after every turn.
pub const SYSTEM_PROMPT: &str = "\
You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, executes the tools you call, and appends their results. Nothing else is decided for you.\n\
\n\
Tool: bash. Every command runs as `bash -lc` in the repository root, which is the working directory. You can use it for reading, editing, building, testing, and git commands. A command that runs longer than its configured timeout (see the tool description, or pass timeout_s in the call) is killed. Each result shows the command, its combined stdout and stderr (truncated in the middle when very long), and its exit status.\n\
\n\
Your editable context is stored in .git/minion/transcript.json, relative to the repository root. The framework writes it after every turn. You can edit it to remove, shorten or reorganize anything; if the file changes, your version is what gets sent next. It is a JSON array of chat messages (each with a \"role\" and \"content\"), the conversation without the system message. Keep tool calls paired with their tool results. If your edit cannot be loaded or is rejected by the API, the previous transcript is restored and you are told why.\n\
\n\
After each turn the framework appends one line with the turn number, the current context size, total token counts, cost when known, and elapsed time. Make the smallest change that fixes the problem. When done, commit your work on the current branch and leave the working tree clean. Do not push; the host pushes after you finish. Reply without calling a tool to end the attempt, and briefly say what you produced and where.";

/// Runs the host agent loop for one attempt until the model replies without
/// calling a tool. Returns the model's final reply text.
///
/// The attempt is bounded by `timeout`; model requests and every `bash` call
/// are clamped to the remaining time. Any `Err` is retried by the caller's
/// attempt loop with the error text as feedback.
pub async fn run_attempt(
    workdir: &Path,
    cfg: &Config,
    session: &mut SandboxSession,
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
    let started = Instant::now();
    let deadline = started + timeout;
    let system = Message::new(Role::System, SYSTEM_PROMPT);
    let mut transcript = Transcript::new(workdir, vec![Message::new(Role::User, task_prompt)]);
    transcript.initialize()?;
    let mut totals = RunTotals::default();

    for turn in 1..=cfg.agent.max_turns {
        transcript.begin_turn()?;
        let response = loop {
            let request = ChatCompletionRequest::builder()
                .model(model)
                .messages(transcript.request_messages(&system))
                .tools(vec![tool.clone()])
                .tool_choice_auto()
                .parallel_tool_calls(false)
                .build()
                .context("failed to build model request")?;
            match send_request(&client, &request, deadline, timeout).await {
                Ok(response) => break response,
                Err(error) if transcript.edited_pending && is_transcript_rejection(&error) => {
                    // The API rejected the transcript the model edited: restore
                    // the last accepted one with a note and retry the call once
                    // within this turn (restoring clears the pending flag, so a
                    // second rejection propagates).
                    let reason = transcript_rejection_reason(&error);
                    eprintln!(
                        "host-agent: turn {turn}: edited transcript rejected ({reason}); restoring the previous transcript"
                    );
                    transcript.restore_last_accepted(&reason)?;
                }
                Err(error) => return Err(error),
            }
        };
        transcript.mark_accepted();
        totals.account(response.usage.as_ref());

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
            transcript.append_assistant(assistant)?;
            return Ok(reply);
        };
        // Stop before running more tools once the attempt's reported cost is
        // over budget. A final reply above ends the attempt before this check.
        if let Some(limit) = cfg.agent.max_cost_usd
            && totals.cost_usd > limit
        {
            bail!(
                "cost limit exceeded (${:.4} > ${:.4})",
                totals.cost_usd,
                limit
            );
        }

        transcript.append_assistant(assistant)?;
        for call in tool_calls {
            let remaining = remaining_time(deadline, timeout)?;
            let result = execute_tool_call(session, cfg, call, remaining, turn).await;
            transcript.append_tool_result(Message::tool_response_named(
                call.id(),
                call.name(),
                result,
            ))?;
        }
        transcript.append_status(status_line(turn, &totals, started.elapsed()))?;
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
            return Err(
                anyhow::Error::new(RequestError { inner: error }).context("model request failed")
            );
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
    session: &mut SandboxSession,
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
    match session.run(&argv, None, timeout).await {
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

/// Token and cost totals accumulated across the turns of one attempt, and the
/// context size reported by the last model response.
#[derive(Debug, Default, Clone, PartialEq)]
struct RunTotals {
    context_tokens: u32,
    input_tokens: u64,
    cached_tokens: u64,
    output_tokens: u64,
    cost_usd: f64,
    cost_known: bool,
}

impl RunTotals {
    /// Accounts one response's usage. Totals with no cost-bearing response so
    /// far report `cost unknown`; a partial total (some responses reported a
    /// cost, others did not) reports the sum of the known costs.
    fn account(&mut self, usage: Option<&ResponseUsage>) {
        let Some(usage) = usage else {
            return;
        };
        self.context_tokens = usage.prompt_tokens;
        self.input_tokens += u64::from(usage.prompt_tokens);
        self.cached_tokens += u64::from(
            usage
                .prompt_tokens_details
                .as_ref()
                .and_then(|details| details.cached_tokens)
                .unwrap_or(0),
        );
        self.output_tokens += u64::from(usage.completion_tokens);
        if let Some(cost) = usage.cost {
            self.cost_usd += cost;
            self.cost_known = true;
        }
    }
}

/// One-line status note appended after every tool turn, so the model sees a
/// meter of the context size, totals, cost and elapsed time (like FreeHand's
/// status line).
fn status_line(turn: u32, totals: &RunTotals, elapsed: Duration) -> String {
    let cost = if totals.cost_known {
        format!("${:.2}", totals.cost_usd)
    } else {
        "cost unknown".to_string()
    };
    format!(
        "[harness] turn {turn} | context {} tokens | total in {} (cached {}) out {} tokens | {cost} | {:.1} min elapsed",
        totals.context_tokens,
        totals.input_tokens,
        totals.cached_tokens,
        totals.output_tokens,
        elapsed.as_secs_f64() / 60.0
    )
}

/// The model-editable transcript: the conversation without the system
/// message, persisted as a JSON array at `<workdir>/.git/minion/transcript.json`
/// after every change. Before each model call the file is re-read; if the
/// model edited it (for example through `bash`), the parsed transcript
/// replaces the in-memory items, and if the API then rejects the edited
/// transcript, the last accepted snapshot is restored.
///
/// The sandboxed model controls `.git/minion`, so every read and write
/// refuses symlinks and other non-regular files: the transcript must never
/// become a way to read or overwrite host files outside the workspace.
struct Transcript {
    workdir: PathBuf,
    items: Vec<Message>,
    /// Bytes of the file as last written or loaded, to detect external edits.
    last_written: Vec<u8>,
    /// Item count matching the file on disk, for reporting edit sizes.
    saved_len: usize,
    /// The last transcript the API accepted: the items of the last successful
    /// model request, refreshed at the end of each clean turn (and at
    /// initialization).
    last_accepted: Vec<Message>,
    /// Whether an adopted edit has not yet been accepted or rejected by the API.
    edited_pending: bool,
    /// Messages appended since the last accepted snapshot: the current turn's
    /// assistant messages and tool results (not harness notes). They follow an
    /// adopted edit and are re-appended after the restored snapshot when the
    /// API rejects an edited transcript.
    turn_items: Vec<Message>,
}

impl Transcript {
    fn new(workdir: &Path, items: Vec<Message>) -> Self {
        Self {
            workdir: workdir.to_path_buf(),
            saved_len: items.len(),
            items,
            last_written: Vec::new(),
            last_accepted: Vec::new(),
            edited_pending: false,
            turn_items: Vec::new(),
        }
    }

    /// Writes the initial transcript and records it as the last accepted
    /// snapshot. The directory is created before the first model call so the
    /// file is already there when the model looks for it.
    fn initialize(&mut self) -> Result<()> {
        self.last_accepted = self.items.clone();
        self.save()
    }

    /// Builds the request's message list: the system message followed by the
    /// transcript items.
    fn request_messages(&self, system: &Message) -> Vec<Message> {
        let mut messages = Vec::with_capacity(self.items.len() + 1);
        messages.push(system.clone());
        messages.extend(self.items.iter().cloned());
        messages
    }

    /// Starts a model turn: adopts an edit made since the last write (between
    /// turns) and writes the transcript the model call will send.
    fn begin_turn(&mut self) -> Result<()> {
        self.reload_if_edited()?;
        self.save()
    }

    /// Marks the transcript as accepted by the API: the request just succeeded
    /// with the current items, so they become the snapshot a rejected edit
    /// reverts to, and the current turn's items start empty.
    fn mark_accepted(&mut self) {
        self.last_accepted = self.items.clone();
        self.turn_items.clear();
        self.edited_pending = false;
    }

    /// Appends the assistant message of the current response and persists it.
    fn append_assistant(&mut self, message: Message) -> Result<()> {
        self.items.push(message.clone());
        self.turn_items.push(message);
        self.save()
    }

    /// Appends a tool result, adopts any transcript edit the tool made, and
    /// persists the result.
    fn append_tool_result(&mut self, message: Message) -> Result<()> {
        self.items.push(message.clone());
        self.turn_items.push(message);
        self.reload_if_edited()?;
        self.save()
    }

    /// Appends the end-of-turn status note and persists it. With no edit
    /// pending, this state becomes the last accepted snapshot.
    fn append_status(&mut self, text: String) -> Result<()> {
        self.items.push(Message::new(Role::User, text));
        self.save()?;
        if !self.edited_pending {
            self.last_accepted = self.items.clone();
            self.turn_items.clear();
        }
        Ok(())
    }

    /// Restores the last accepted transcript (plus the current turn's items),
    /// appends a note explaining the rejection, and persists it.
    fn restore_last_accepted(&mut self, reason: &str) -> Result<()> {
        let mut items = self.last_accepted.clone();
        items.extend(self.turn_items.iter().cloned());
        items.push(Message::new(
            Role::User,
            format!(
                "[harness] your edited transcript was rejected by the API ({reason}); the previous transcript was restored."
            ),
        ));
        self.items = items;
        self.edited_pending = false;
        self.turn_items.clear();
        self.save()
    }

    /// Re-reads the transcript file and adopts it when its bytes differ from
    /// what this process last wrote. An edit that cannot be read or parsed
    /// keeps the previous transcript and appends a note explaining why.
    fn reload_if_edited(&mut self) -> Result<()> {
        let raw = match read_transcript(&self.workdir) {
            TranscriptFile::Raw(raw) => raw,
            TranscriptFile::Missing => return Ok(()),
            TranscriptFile::Unreadable(reason) => {
                self.note_unreadable_edit(&reason);
                return Ok(());
            }
        };
        if raw == self.last_written {
            return Ok(());
        }
        match parse_transcript(&raw) {
            Ok(items) => {
                let before = self.saved_len;
                let count = items.len();
                // Keep the current turn's items after the edited ones unless the
                // edit already contains them, so the model's own turn is not lost.
                let mut kept = items.clone();
                kept.extend(
                    self.turn_items
                        .iter()
                        .filter(|item| !items.iter().any(|existing| messages_equal(existing, item)))
                        .cloned(),
                );
                kept.push(Message::new(
                    Role::User,
                    format!(
                        "[harness] loaded your edited transcript.json ({before} -> {count} items)."
                    ),
                ));
                self.items = kept;
                self.last_written = raw;
                self.saved_len = count;
                self.edited_pending = true;
                eprintln!("host-agent: loaded edited transcript.json ({before} -> {count} items)");
                Ok(())
            }
            Err(error) => {
                self.note_unreadable_edit(&error);
                Ok(())
            }
        }
    }

    /// Appends the "could not be loaded" note while keeping the previous
    /// transcript. The next `save` restores a regular transcript file.
    fn note_unreadable_edit(&mut self, reason: &str) {
        self.items.push(Message::new(
            Role::User,
            format!(
                "[harness] transcript.json was edited but could not be loaded ({reason}); the previous transcript is used."
            ),
        ));
        eprintln!("host-agent: transcript.json edit could not be loaded: {reason}");
    }

    /// Serializes the items as a pretty-printed JSON array and writes it
    /// atomically (temp file then rename) relative to opened directory
    /// descriptors, so a concurrent reader never sees a partial file and a
    /// symlink swapped into any path component is never followed.
    fn save(&mut self) -> Result<()> {
        let git = open_or_create_git_dir(&self.workdir)?;
        let dir = open_or_create_minion_dir(&git)?;
        let raw =
            serde_json::to_vec_pretty(&self.items).context("failed to serialize the transcript")?;
        // Remove any leftover temp entry (a symlink planted by the model is
        // unlinked itself, never its target; an empty directory planted there
        // is removed with REMOVEDIR).
        match unlinkat(&dir, TRANSCRIPT_TMP_FILE, AtFlags::empty()) {
            Ok(()) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) if error == rustix::io::Errno::ISDIR => {
                match unlinkat(&dir, TRANSCRIPT_TMP_FILE, AtFlags::REMOVEDIR) {
                    Ok(()) => {}
                    Err(error) if is_missing(&error) => {}
                    Err(error) => {
                        return Err(error).context("failed to clear transcript temp directory");
                    }
                }
            }
            Err(error) => return Err(error).context("failed to clear transcript temp file"),
        }
        let tmp = openat(
            &dir,
            TRANSCRIPT_TMP_FILE,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .context("failed to create transcript temp file")?;
        let mut tmp = std::fs::File::from(tmp);
        tmp.write_all(&raw)
            .context("failed to write transcript temp file")?;
        drop(tmp);
        // `renameat` replaces the destination entry (even a symlink) without
        // following it, inside the opened directory.
        if let Err(error) = renameat(&dir, TRANSCRIPT_TMP_FILE, &dir, TRANSCRIPT_FILE_NAME) {
            // A directory at the transcript path cannot be replaced by rename;
            // remove it when it is an empty directory the model created and
            // retry once. A non-empty directory still fails the save.
            let removed = unlinkat(&dir, TRANSCRIPT_FILE_NAME, AtFlags::REMOVEDIR).is_ok();
            if !removed {
                return Err(error).context("failed to replace transcript");
            }
            renameat(&dir, TRANSCRIPT_TMP_FILE, &dir, TRANSCRIPT_FILE_NAME)
                .context("failed to replace transcript")?;
        }
        self.last_written = raw;
        self.saved_len = self.items.len();
        Ok(())
    }
}

const DIRECTORY_NAME: &str = "minion";
const TRANSCRIPT_FILE_NAME: &str = "transcript.json";

enum TranscriptFile {
    Missing,
    /// The path exists but cannot be used as a transcript file (symlink, FIFO,
    /// directory, device, unreadable, or oversized file).
    Unreadable(String),
    Raw(Vec<u8>),
}

/// Flags for opening a directory descriptor without following symlinks.
fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Flags for reading the transcript: never follow a symlink and never block
/// opening a FIFO (the descriptor is checked with `fstat` before reading).
fn read_flags() -> OFlags {
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
}

fn is_missing(error: &rustix::io::Errno) -> bool {
    *error == rustix::io::Errno::NOENT
}

/// Errors meaning the path cannot be used as a transcript (symlink, non-file,
/// permission denied, not a directory): reported to the model instead of
/// failing the attempt.
fn is_refused(error: &rustix::io::Errno) -> bool {
    matches!(
        *error,
        rustix::io::Errno::LOOP
            | rustix::io::Errno::NOTDIR
            | rustix::io::Errno::ISDIR
            | rustix::io::Errno::ACCESS
            | rustix::io::Errno::PERM
    )
}

/// Opens an existing directory without following a symlink at `path`.
fn open_dir(path: &Path) -> rustix::io::Result<OwnedFd> {
    openat(
        rustix::fs::CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Opens or creates a directory below an opened parent descriptor, one
/// component at a time (`mkdirat` + `openat` with `O_NOFOLLOW`), refusing a
/// symlink or other non-directory at that component.
fn open_or_create_dir(parent: &OwnedFd, name: &str) -> Result<OwnedFd> {
    match openat(parent, name, dir_flags(), Mode::empty()) {
        Ok(dir) => return Ok(dir),
        Err(error) if is_missing(&error) => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!("directory {name} is not a real directory; refusing to follow symlinks")
            });
        }
    }
    match mkdirat(parent, name, Mode::from_raw_mode(0o755)) {
        Ok(()) => {}
        Err(error) if error == rustix::io::Errno::EXIST => {}
        Err(error) => {
            return Err(error).with_context(|| format!("failed to create directory {name}"));
        }
    }
    openat(parent, name, dir_flags(), Mode::empty()).with_context(|| {
        format!("directory {name} is not a real directory; refusing to follow symlinks")
    })
}

/// Opens `.git` relative to the workspace directory, creating it when missing.
fn open_or_create_git_dir(workdir: &Path) -> Result<OwnedFd> {
    let base = open_dir(workdir).with_context(|| {
        format!(
            "transcript directory {} is not a real directory; refusing to follow symlinks",
            workdir.display()
        )
    })?;
    open_or_create_dir(&base, ".git")
}

/// Opens `.git/minion` relative to the opened `.git` descriptor, creating it
/// (one component, relative to the descriptor) when missing, without following
/// symlinks in either step.
fn open_or_create_minion_dir(git: &OwnedFd) -> Result<OwnedFd> {
    open_or_create_dir(git, DIRECTORY_NAME)
}

/// Reads the transcript relative to the workspace directory, creating nothing.
/// Directories are opened with `O_NOFOLLOW | O_DIRECTORY` and the transcript
/// with `O_NOFOLLOW | O_NONBLOCK`, then checked with `fstat` on the opened
/// descriptor: only a regular file within the size cap is read.
fn read_transcript(workdir: &Path) -> TranscriptFile {
    let base = match open_dir(workdir) {
        Ok(base) => base,
        Err(error) if is_missing(&error) => return TranscriptFile::Missing,
        Err(error) if is_refused(&error) => {
            return TranscriptFile::Unreadable("not a regular file".to_string());
        }
        Err(error) => {
            return TranscriptFile::Unreadable(format!("failed to open workspace ({error})"));
        }
    };
    let git = match openat(&base, ".git", dir_flags(), Mode::empty()) {
        Ok(git) => git,
        Err(error) if is_missing(&error) => return TranscriptFile::Missing,
        Err(error) if is_refused(&error) => {
            return TranscriptFile::Unreadable("not a regular file".to_string());
        }
        Err(error) => {
            return TranscriptFile::Unreadable(format!("failed to open .git ({error})"));
        }
    };
    let dir = match openat(&git, DIRECTORY_NAME, dir_flags(), Mode::empty()) {
        Ok(dir) => dir,
        Err(error) if is_missing(&error) => return TranscriptFile::Missing,
        Err(error) if is_refused(&error) => {
            return TranscriptFile::Unreadable("not a regular file".to_string());
        }
        Err(error) => {
            return TranscriptFile::Unreadable(format!("failed to open .git/minion ({error})"));
        }
    };
    let file = match openat(&dir, TRANSCRIPT_FILE_NAME, read_flags(), Mode::empty()) {
        Ok(file) => file,
        Err(error) if is_missing(&error) => return TranscriptFile::Missing,
        Err(error) if is_refused(&error) => {
            return TranscriptFile::Unreadable("not a regular file".to_string());
        }
        Err(error) => return TranscriptFile::Unreadable(format!("failed to open file ({error})")),
    };
    // The descriptor was opened with O_NONBLOCK, so openat cannot have hung on
    // a FIFO; fstat on the same descriptor decides whether it is a regular file.
    let stat = match fstat(&file) {
        Ok(stat) => stat,
        Err(error) => return TranscriptFile::Unreadable(format!("failed to inspect ({error})")),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return TranscriptFile::Unreadable("not a regular file".to_string());
    }
    if stat.st_size < 0 || stat.st_size as u64 > MAX_TRANSCRIPT_BYTES as u64 {
        return TranscriptFile::Unreadable(format!("file is too large ({} bytes)", stat.st_size));
    }
    let mut file = std::fs::File::from(file);
    let mut raw = Vec::new();
    {
        let mut limited = std::io::Read::take(&mut file, (MAX_TRANSCRIPT_BYTES as u64) + 1);
        if let Err(error) = limited.read_to_end(&mut raw) {
            return TranscriptFile::Unreadable(format!("failed to read ({error})"));
        }
    }
    if raw.len() > MAX_TRANSCRIPT_BYTES {
        return TranscriptFile::Unreadable(format!(
            "file is too large (over {MAX_TRANSCRIPT_BYTES} bytes)"
        ));
    }
    TranscriptFile::Raw(raw)
}

/// Parses an edited transcript file: a JSON array of chat messages with no
/// system message (the system prompt stays harness-controlled). Errors are
/// reported as text for the "could not be loaded" note.
fn parse_transcript(raw: &[u8]) -> Result<Vec<Message>, String> {
    let items: Vec<Message> = serde_json::from_slice(raw)
        .map_err(|error| format!("expected a JSON array of chat messages ({error})"))?;
    if let Some(index) = items
        .iter()
        .position(|item| matches!(item.role, Role::System))
    {
        return Err(format!(
            "message {index} has role system; the system message is fixed"
        ));
    }
    Ok(items)
}

/// Whether a failed model request is an API rejection of the edited transcript:
/// a 4xx client error other than timeout/rate limiting (HTTP 408/429). Other
/// failures (transport errors, 5xx, timeouts) propagate unchanged.
fn is_transcript_rejection(error: &anyhow::Error) -> bool {
    let Some(context) = error.downcast_ref::<RequestError>() else {
        return false;
    };
    match &context.inner {
        OpenRouterError::Api(api) => api.is_client_error() && !api.is_retryable(),
        _ => false,
    }
}

/// Short description of why the API rejected the request, for the restore note.
fn transcript_rejection_reason(error: &anyhow::Error) -> String {
    let Some(context) = error.downcast_ref::<RequestError>() else {
        return "unknown error".to_string();
    };
    match &context.inner {
        OpenRouterError::Api(api) => {
            let message: String = api
                .message
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            let message = message.trim();
            if message.is_empty() {
                format!("HTTP {}", api.status.as_u16())
            } else {
                format!(
                    "HTTP {}: {}",
                    api.status.as_u16(),
                    truncate_end(message, REJECTION_MESSAGE_CHARS)
                )
            }
        }
        _ => "unknown error".to_string(),
    }
}

/// Compares two messages by their JSON form, since `Message` does not
/// implement `PartialEq`.
fn messages_equal(left: &Message, right: &Message) -> bool {
    match (serde_json::to_value(left), serde_json::to_value(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// The model API error carried by `send_request` errors as their cause, so
/// callers can tell a transcript-rejecting 4xx from a transport failure.
#[derive(Debug)]
struct RequestError {
    inner: OpenRouterError,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(formatter)
    }
}

impl std::error::Error for RequestError {}

fn truncate_end(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut shortened: String = text.chars().take(max_chars).collect();
    shortened.push_str("...");
    shortened
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, AgentMode};
    use crate::sandbox::Sandbox;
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
    fn status_line_formats_context_totals_cost_and_elapsed() {
        let usage: ResponseUsage = serde_json::from_value(json!({
            "prompt_tokens": 1200,
            "completion_tokens": 34,
            "total_tokens": 1234,
            "prompt_tokens_details": {"cached_tokens": 900}
        }))
        .unwrap();
        let mut totals = RunTotals::default();
        totals.account(Some(&usage));
        assert_eq!(
            status_line(1, &totals, Duration::from_secs(30)),
            "[harness] turn 1 | context 1200 tokens | total in 1200 (cached 900) out 34 tokens | cost unknown | 0.5 min elapsed"
        );
        assert_eq!(totals.cost_usd, 0.0);
        assert!(!totals.cost_known);

        let with_cost: ResponseUsage = serde_json::from_value(json!({
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "total_tokens": 12,
            "cost": 0.0125
        }))
        .unwrap();
        totals.account(Some(&with_cost));
        assert_eq!(
            status_line(2, &totals, Duration::from_secs(90)),
            "[harness] turn 2 | context 10 tokens | total in 1210 (cached 900) out 36 tokens | $0.01 | 1.5 min elapsed"
        );
        assert_eq!(totals.cost_usd, 0.0125);
        assert!(totals.cost_known);
    }

    #[test]
    fn account_accumulates_usage_and_ignores_missing_usage() {
        let mut totals = RunTotals::default();
        totals.account(None);
        assert_eq!(totals, RunTotals::default());

        let first: ResponseUsage = serde_json::from_value(json!({
            "prompt_tokens": 100,
            "completion_tokens": 10,
            "total_tokens": 110,
            "prompt_tokens_details": {"cached_tokens": 40},
            "cost": 0.004
        }))
        .unwrap();
        let second: ResponseUsage = serde_json::from_value(json!({
            "prompt_tokens": 250,
            "completion_tokens": 20,
            "total_tokens": 270,
            "cost": 0.006
        }))
        .unwrap();
        totals.account(Some(&first));
        totals.account(Some(&second));
        assert_eq!(
            totals,
            RunTotals {
                context_tokens: 250,
                input_tokens: 350,
                cached_tokens: 40,
                output_tokens: 30,
                cost_usd: 0.01,
                cost_known: true,
            }
        );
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let system_text = messages[0]["content"].as_str().unwrap();
        assert!(system_text.contains("minimal framework"), "{messages:?}");
        assert!(
            system_text.contains("Your editable context is stored in .git/minion/transcript.json"),
            "{system_text}"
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
        let status_content = status["content"].as_str().unwrap();
        assert!(
            status_content.starts_with(
                "[harness] turn 1 | context 10 tokens | total in 10 (cached 0) out 5 tokens | cost unknown | "
            ),
            "{status_content}"
        );
        assert!(status_content.ends_with(" min elapsed"), "{status_content}");

        // The transcript file lives inside .git so the working tree stays clean
        // and the model can see it at the path named in the system prompt.
        let transcript_path = tmp.path().join(TRANSCRIPT_RELATIVE_PATH);
        let transcript: Value =
            serde_json::from_str(&std::fs::read_to_string(&transcript_path).unwrap()).unwrap();
        let items = transcript.as_array().unwrap();
        assert_eq!(items.len(), 5, "{transcript}");
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[0]["content"], "fix the thing");
        assert_eq!(items[1]["role"], "assistant");
        assert_eq!(items[1]["tool_calls"][0]["id"], "call-1");
        assert_eq!(items[2]["role"], "tool");
        assert_eq!(items[2]["tool_call_id"], "call-1");
        assert_eq!(items[3]["role"], "user");
        assert!(
            items[3]["content"]
                .as_str()
                .unwrap()
                .starts_with("[harness] turn 1")
        );
        assert_eq!(items[4]["role"], "assistant");
        assert_eq!(items[4]["content"], "done");
        assert!(
            !transcript_path
                .with_file_name("transcript.json.tmp")
                .exists()
        );

        // A fresh repository sees the transcript only inside .git.
        let git = std::process::Command::new("git")
            .current_dir(tmp.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(git.success());
        let status = std::process::Command::new("git")
            .current_dir(tmp.path())
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        let status_text = String::from_utf8_lossy(&status.stdout);
        assert!(
            !status_text.contains("transcript.json"),
            "transcript must not appear in git status: {status_text}"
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();
        let started = Instant::now();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
    async fn rejected_transcript_retry_does_not_consume_a_turn() {
        let command = r#"printf '%s' '[{"role":"user","content":"short context"}]' > .git/minion/transcript.json"#;
        let mock = MockModel::start(vec![
            MockReply::ok(transcript_edit_command(command)),
            MockReply::error(
                400,
                "Bad Request",
                json!({"error": {"code": 400, "message": "tool call id call-1 has no tool response"}}),
            ),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let mut cfg = host_config(&mock.url);
        cfg.agent.max_turns = 2;
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        assert_eq!(mock.requests().len(), 3);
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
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
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();

        let text = error_text(err);
        assert!(text.contains("agent.model"), "{text}");
    }

    // -----------------------------------------------------------------------
    // Model-editable transcript.
    // -----------------------------------------------------------------------

    fn message_texts(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|message| match &message.content {
                openrouter_rs::api::chat::Content::Text(text) => text.clone(),
                _ => "<non-text>".to_string(),
            })
            .collect()
    }

    fn read_transcript(workdir: &Path) -> Vec<Message> {
        let raw = std::fs::read(workdir.join(TRANSCRIPT_RELATIVE_PATH)).unwrap();
        serde_json::from_slice(&raw).unwrap()
    }

    fn write_transcript(workdir: &Path, items: &[Message]) {
        let raw = serde_json::to_string_pretty(items).unwrap();
        std::fs::write(workdir.join(TRANSCRIPT_RELATIVE_PATH), raw).unwrap();
    }

    #[test]
    fn transcript_round_trip_keeps_message_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let assistant_with_reasoning: Message = serde_json::from_value(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call-1",
                "type": "function",
                "function": {"name": "bash", "arguments": "{\"command\":\"true\"}"}
            }],
            "reasoning_details": [{
                "type": "reasoning.encrypted",
                "data": "opaque",
                "signature": "sig-1"
            }]
        }))
        .unwrap();
        let items = vec![
            Message::new(Role::User, "do the thing"),
            assistant_with_reasoning,
            Message::tool_response_named("call-1", "bash", "$ true\n[exit 0, 0.0s]"),
        ];
        let mut transcript = Transcript::new(tmp.path(), items.clone());
        transcript.initialize().unwrap();

        let path = tmp.path().join(TRANSCRIPT_RELATIVE_PATH);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.starts_with("[\n"), "pretty JSON array: {raw}");
        let loaded: Vec<Message> = serde_json::from_str(&raw).unwrap();
        let original = serde_json::to_value(&items).unwrap();
        let round_tripped = serde_json::to_value(&loaded).unwrap();
        assert_eq!(round_tripped, original);
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].role, Role::User);
        assert!(matches!(
            &loaded[0].content,
            openrouter_rs::api::chat::Content::Text(text) if text == "do the thing"
        ));
        let tool_calls = loaded[1].tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls[0].id, "call-1");
        assert_eq!(tool_calls[0].function.name, "bash");
        assert_eq!(tool_calls[0].function.arguments, r#"{"command":"true"}"#);
        assert_eq!(
            loaded[1].reasoning_details.as_ref().unwrap()[0]
                .signature
                .as_deref(),
            Some("sig-1")
        );
        assert_eq!(loaded[2].role, Role::Tool);
        assert_eq!(loaded[2].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(loaded[2].name.as_deref(), Some("bash"));
        assert!(!path.with_file_name("transcript.json.tmp").exists());
    }

    #[test]
    fn transcript_adopts_external_edit_and_notes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut transcript = Transcript::new(
            tmp.path(),
            vec![
                Message::new(Role::User, "first"),
                Message::new(Role::Assistant, "second"),
                Message::new(Role::User, "third"),
            ],
        );
        transcript.initialize().unwrap();

        write_transcript(
            tmp.path(),
            &[
                Message::new(Role::User, "first"),
                Message::new(Role::User, "short"),
            ],
        );
        transcript.begin_turn().unwrap();

        assert!(transcript.edited_pending);
        assert_eq!(
            message_texts(&transcript.items),
            vec![
                "first",
                "short",
                "[harness] loaded your edited transcript.json (3 -> 2 items).",
            ]
        );
        // The file was rewritten with the adopted items and the note.
        assert_eq!(read_transcript(tmp.path()).len(), 3);
        let system = Message::new(Role::System, SYSTEM_PROMPT);
        let request = transcript.request_messages(&system);
        assert_eq!(request.len(), 4);
        assert_eq!(request[0].role, Role::System);
        assert_eq!(request[2].role, Role::User);

        // Nothing changed on disk: begin_turn is a no-op.
        transcript.begin_turn().unwrap();
        assert_eq!(transcript.items.len(), 3);
    }

    #[test]
    fn transcript_invalid_edit_keeps_previous_and_notes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut transcript = Transcript::new(
            tmp.path(),
            vec![
                Message::new(Role::User, "first"),
                Message::new(Role::Assistant, "second"),
            ],
        );
        transcript.initialize().unwrap();

        std::fs::write(tmp.path().join(TRANSCRIPT_RELATIVE_PATH), "{not json").unwrap();
        transcript.begin_turn().unwrap();

        assert!(!transcript.edited_pending);
        let texts = message_texts(&transcript.items);
        assert_eq!(texts.len(), 3);
        assert_eq!(texts[0], "first");
        assert_eq!(texts[1], "second");
        assert!(
            texts[2].starts_with("[harness] transcript.json was edited but could not be loaded"),
            "{texts:?}"
        );
        assert!(
            texts[2].ends_with("; the previous transcript is used."),
            "{texts:?}"
        );
        // The file on disk was restored to valid JSON holding the previous items.
        let disk = read_transcript(tmp.path());
        assert_eq!(message_texts(&disk), texts);

        // A second begin_turn does not repeat the note.
        transcript.begin_turn().unwrap();
        assert_eq!(transcript.items.len(), 3);
    }

    #[test]
    fn transcript_rejects_non_array_and_system_message_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut transcript = Transcript::new(tmp.path(), vec![Message::new(Role::User, "task")]);
        transcript.initialize().unwrap();

        // A wrapped object (like FreeHand's {"items": [...]}) is not adopted.
        std::fs::write(
            tmp.path().join(TRANSCRIPT_RELATIVE_PATH),
            r#"{"items":[{"role":"user","content":"x"}]}"#,
        )
        .unwrap();
        transcript.begin_turn().unwrap();
        assert!(!transcript.edited_pending);
        let texts = message_texts(&transcript.items);
        assert_eq!(texts[0], "task");
        assert!(
            texts[1].starts_with("[harness] transcript.json was edited but could not be loaded"),
            "{texts:?}"
        );

        // An edit that adds a system message is rejected: the system prompt is
        // fixed and cannot be replaced or reordered through the transcript.
        write_transcript(
            tmp.path(),
            &[
                Message::new(Role::System, "override"),
                Message::new(Role::User, "task"),
            ],
        );
        transcript.begin_turn().unwrap();
        assert!(!transcript.edited_pending);
        let texts = message_texts(&transcript.items);
        assert_eq!(texts[0], "task");
        let note = texts.last().unwrap();
        assert!(
            note.contains("message 0 has role system; the system message is fixed"),
            "{note}"
        );
        assert!(
            note.ends_with("; the previous transcript is used."),
            "{note}"
        );
    }

    #[test]
    fn transcript_adopts_mid_turn_edit_and_keeps_the_current_turn_items() {
        let tmp = tempfile::tempdir().unwrap();
        let mut transcript = Transcript::new(tmp.path(), vec![Message::new(Role::User, "task")]);
        transcript.initialize().unwrap();
        transcript.begin_turn().unwrap();

        transcript
            .append_assistant(Message::new(Role::Assistant, "running bash"))
            .unwrap();
        // The tool rewrites the transcript to a single short message.
        write_transcript(tmp.path(), &[Message::new(Role::User, "short")]);
        transcript
            .append_tool_result(Message::tool_response_named("call-1", "bash", "output"))
            .unwrap();

        assert!(transcript.edited_pending);
        let texts = message_texts(&transcript.items);
        assert_eq!(texts.len(), 4);
        assert_eq!(texts[0], "short");
        assert_eq!(texts[1], "running bash");
        assert_eq!(texts[2], "output");
        assert!(
            texts[3].starts_with("[harness] loaded your edited transcript.json (2 -> 1 items)."),
            "{texts:?}"
        );
        // The restored snapshot on rejection is the initial task plus this
        // turn's assistant and tool items, not the edited items.
        assert_eq!(transcript.last_accepted.len(), 1);
        assert_eq!(transcript.turn_items.len(), 2);
    }

    #[test]
    fn second_mid_turn_edit_keeps_current_turn_items_and_clears_after_accept() {
        let tmp = tempfile::tempdir().unwrap();
        let mut transcript = Transcript::new(tmp.path(), vec![Message::new(Role::User, "task")]);
        transcript.initialize().unwrap();
        transcript.begin_turn().unwrap();
        transcript
            .append_assistant(Message::new(Role::Assistant, "first call"))
            .unwrap();
        // First edit shrinks the transcript to one item.
        write_transcript(tmp.path(), &[Message::new(Role::User, "edit one")]);
        transcript
            .append_tool_result(Message::tool_response_named("call-1", "bash", "out one"))
            .unwrap();
        transcript
            .append_assistant(Message::new(Role::Assistant, "second call"))
            .unwrap();
        // Second edit in the same turn: the turn's items from both calls must
        // still follow the edited items.
        write_transcript(tmp.path(), &[Message::new(Role::User, "edit two")]);
        transcript
            .append_tool_result(Message::tool_response_named("call-2", "bash", "out two"))
            .unwrap();

        let texts = message_texts(&transcript.items);
        assert_eq!(
            texts,
            vec![
                "edit two",
                "first call",
                "out one",
                "second call",
                "out two",
                "[harness] loaded your edited transcript.json (5 -> 1 items).",
            ]
        );
        assert_eq!(transcript.turn_items.len(), 4);

        // Once the API accepts the edited transcript, those items become the
        // snapshot: a later rejected edit restores them, not the original task.
        transcript.mark_accepted();
        assert!(!transcript.edited_pending);
        assert!(transcript.turn_items.is_empty());
        assert_eq!(message_texts(&transcript.last_accepted), texts);
    }

    #[test]
    fn restore_last_accepted_appends_the_note_and_clears_the_pending_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut transcript = Transcript::new(tmp.path(), vec![Message::new(Role::User, "task")]);
        transcript.initialize().unwrap();
        transcript.begin_turn().unwrap();
        transcript
            .append_assistant(Message::new(Role::Assistant, "calling bash"))
            .unwrap();
        write_transcript(tmp.path(), &[Message::new(Role::User, "bad edit")]);
        transcript
            .append_tool_result(Message::tool_response_named("call-1", "bash", "output"))
            .unwrap();

        transcript
            .restore_last_accepted("HTTP 400: no tool response")
            .unwrap();

        assert!(!transcript.edited_pending);
        assert!(transcript.turn_items.is_empty());
        let texts = message_texts(&transcript.items);
        assert_eq!(texts.len(), 4);
        assert_eq!(texts[0], "task");
        assert_eq!(texts[1], "calling bash");
        assert_eq!(texts[2], "output");
        assert_eq!(
            texts[3],
            "[harness] your edited transcript was rejected by the API (HTTP 400: no tool response); the previous transcript was restored."
        );
        assert_eq!(message_texts(&read_transcript(tmp.path())), texts);
    }

    #[cfg(unix)]
    #[test]
    fn planted_symlinks_are_refused_instead_of_followed() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path();
        let outside = workdir.join("outside.json");
        std::fs::write(&outside, "host file that must not change").unwrap();

        // A symlinked transcript is not read: the previous transcript is kept.
        let mut transcript = Transcript::new(workdir, vec![Message::new(Role::User, "task")]);
        transcript.initialize().unwrap();
        std::fs::remove_file(workdir.join(TRANSCRIPT_RELATIVE_PATH)).unwrap();
        symlink(&outside, workdir.join(TRANSCRIPT_RELATIVE_PATH)).unwrap();
        transcript.begin_turn().unwrap();
        assert!(!transcript.edited_pending);
        let texts = message_texts(&transcript.items);
        assert_eq!(texts[0], "task");
        assert!(
            texts[1].contains("could not be loaded (not a regular file)"),
            "{texts:?}"
        );
        // Saving replaces the symlink with a regular file and never touches the
        // symlink's target.
        let metadata = std::fs::symlink_metadata(workdir.join(TRANSCRIPT_RELATIVE_PATH)).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "host file that must not change"
        );

        // A symlinked temp file is not written through either.
        symlink(&outside, workdir.join(".git/minion/transcript.json.tmp")).unwrap();
        transcript.save().unwrap();
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "host file that must not change"
        );
        assert!(
            !std::fs::symlink_metadata(workdir.join(".git/minion/transcript.json.tmp")).is_ok(),
            "the temp file was renamed over the transcript"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_oversized_and_unreadable_transcript_are_reported_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path();
        let mut transcript = Transcript::new(workdir, vec![Message::new(Role::User, "task")]);
        transcript.initialize().unwrap();
        let path = workdir.join(TRANSCRIPT_RELATIVE_PATH);

        // A FIFO must not hang the host: O_NONBLOCK opens it and fstat rejects it.
        std::fs::remove_file(&path).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo should create the FIFO");
        transcript.begin_turn().unwrap();
        assert!(!transcript.edited_pending);
        let texts = message_texts(&transcript.items);
        assert_eq!(texts[0], "task");
        assert!(
            texts
                .last()
                .unwrap()
                .contains("could not be loaded (not a regular file)"),
            "{texts:?}"
        );
        // The save replaced the FIFO with a regular transcript file.
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_file()
        );

        // An oversized transcript is refused without being read into memory.
        std::fs::write(
            &path,
            vec![b' '; crate::host_agent::MAX_TRANSCRIPT_BYTES + 1],
        )
        .unwrap();
        transcript.begin_turn().unwrap();
        let note = message_texts(&transcript.items).pop().unwrap();
        assert!(
            note.contains("could not be loaded (file is too large"),
            "{note}"
        );
    }

    #[test]
    fn planted_directory_at_transcript_path_is_replaced_on_save() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path();
        let mut transcript = Transcript::new(workdir, vec![Message::new(Role::User, "task")]);
        transcript.initialize().unwrap();
        let path = workdir.join(TRANSCRIPT_RELATIVE_PATH);

        // The model replaces the transcript file with a directory.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        transcript.begin_turn().unwrap();
        assert!(!transcript.edited_pending);
        let texts = message_texts(&transcript.items);
        assert_eq!(texts[0], "task");
        assert!(
            texts
                .last()
                .unwrap()
                .contains("could not be loaded (not a regular file)"),
            "{texts:?}"
        );
        // The save removed the empty directory and wrote a regular file.
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert!(matches!(
            super::read_transcript(workdir),
            TranscriptFile::Raw(_)
        ));

        // A directory planted at the temp file path is cleared too.
        std::fs::create_dir(workdir.join(".git/minion/transcript.json.tmp")).unwrap();
        transcript.save().unwrap();
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert!(
            std::fs::symlink_metadata(workdir.join(".git/minion/transcript.json.tmp")).is_err()
        );
    }

    #[test]
    fn refused_errors_are_reported_as_unreadable_not_fatal() {
        for error in [
            rustix::io::Errno::LOOP,
            rustix::io::Errno::NOTDIR,
            rustix::io::Errno::ISDIR,
            rustix::io::Errno::ACCESS,
            rustix::io::Errno::PERM,
        ] {
            assert!(is_refused(&error), "{error:?}");
        }
        assert!(!is_refused(&rustix::io::Errno::NOENT));
        assert!(is_missing(&rustix::io::Errno::NOENT));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_minion_directory_is_refused() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path();
        let elsewhere = workdir.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::create_dir_all(workdir.join(".git")).unwrap();
        symlink(&elsewhere, workdir.join(".git/minion")).unwrap();

        let mut transcript = Transcript::new(workdir, vec![Message::new(Role::User, "task")]);
        let error = transcript.initialize().unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("not a real directory"), "{text}");
        assert!(text.contains("refusing to follow symlinks"), "{text}");
        assert!(
            std::fs::read_dir(&elsewhere).unwrap().next().is_none(),
            "nothing may be written through the symlinked directory"
        );
    }

    fn transcript_edit_command(command: &str) -> Value {
        tool_call_reply("call-1", "bash", &json!({"command": command}).to_string())
    }

    #[tokio::test]
    async fn model_edit_of_transcript_is_sent_on_the_next_request() {
        let command = r#"printf '%s' '[{"role":"user","content":"short context"}]' > .git/minion/transcript.json"#;
        let mock = MockModel::start(vec![
            MockReply::ok(transcript_edit_command(command)),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let messages = requests[1].body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "short context");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call-1");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call-1");
        assert_eq!(
            messages[4]["content"],
            "[harness] loaded your edited transcript.json (2 -> 1 items)."
        );
        assert!(
            messages[5]["content"]
                .as_str()
                .unwrap()
                .starts_with("[harness] turn 1 | context 10 tokens"),
            "{messages:?}"
        );
        assert!(
            !requests[1].body.to_string().contains("fix the thing"),
            "the original task message was edited out: {}",
            requests[1].body
        );

        // The final transcript on disk starts with the model's edited message
        // and ends with the final assistant reply.
        let disk: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join(TRANSCRIPT_RELATIVE_PATH)).unwrap(),
        )
        .unwrap();
        let items = disk.as_array().unwrap();
        assert_eq!(items[0]["content"], "short context");
        assert_eq!(items.last().unwrap()["role"], "assistant");
        assert_eq!(items.last().unwrap()["content"], "done");
    }

    #[tokio::test]
    async fn invalid_transcript_edit_keeps_the_previous_transcript() {
        let command = "printf 'not json' > .git/minion/transcript.json";
        let mock = MockModel::start(vec![
            MockReply::ok(transcript_edit_command(command)),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let messages = requests[1].body["messages"].as_array().unwrap();
        assert_eq!(messages[1]["content"], "fix the thing");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[3]["role"], "tool");
        let note = messages[4]["content"].as_str().unwrap();
        assert!(
            note.starts_with("[harness] transcript.json was edited but could not be loaded"),
            "{note}"
        );
        assert!(
            note.ends_with("; the previous transcript is used."),
            "{note}"
        );
        assert_eq!(messages[5]["role"], "user");

        // The file is valid JSON again and holds the previous items plus notes.
        let disk: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join(TRANSCRIPT_RELATIVE_PATH)).unwrap(),
        )
        .unwrap();
        assert!(disk.as_array().unwrap().len() >= 6, "{disk}");
    }

    #[tokio::test]
    async fn rejected_transcript_edit_is_restored_and_retried_once() {
        let command = r#"printf '%s' '[{"role":"user","content":"short context"}]' > .git/minion/transcript.json"#;
        let mock = MockModel::start(vec![
            MockReply::ok(transcript_edit_command(command)),
            MockReply::error(
                400,
                "Bad Request",
                json!({"error": {"code": 400, "message": "messages: tool call id call-1 has no tool response"}}),
            ),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        assert_eq!(requests.len(), 3, "one rejected call and one retry");

        // Request 2 carried the edited transcript.
        let edited = requests[1].body["messages"].as_array().unwrap();
        assert_eq!(edited[1]["content"], "short context");

        // Request 3 carries the restored transcript and the rejection note.
        let retried = requests[2].body["messages"].as_array().unwrap();
        assert_eq!(retried[0]["role"], "system");
        assert_eq!(retried[1]["content"], "fix the thing");
        assert_eq!(retried[2]["role"], "assistant");
        assert_eq!(retried[2]["tool_calls"][0]["id"], "call-1");
        assert_eq!(retried[3]["role"], "tool");
        assert_eq!(retried[3]["tool_call_id"], "call-1");
        assert_eq!(
            retried[4]["content"],
            "[harness] your edited transcript was rejected by the API (HTTP 400: messages: tool call id call-1 has no tool response); the previous transcript was restored."
        );
        assert_eq!(retried.len(), 5);
        assert!(
            retried
                .iter()
                .all(|message| message["content"] != "short context"),
            "{retried:?}"
        );

        // The restored transcript was written back to disk.
        let disk = message_texts(&read_transcript(tmp.path()));
        assert_eq!(disk[0], "fix the thing");
        assert!(disk[3].contains("the previous transcript was restored."));
        assert_eq!(disk.last().unwrap(), "done");
    }

    #[tokio::test]
    async fn an_accepted_edit_becomes_the_snapshot_for_a_later_rejection() {
        let edit_one =
            r#"printf '%s' '[{"role":"user","content":"edit one"}]' > .git/minion/transcript.json"#;
        let edit_two =
            r#"printf '%s' '[{"role":"user","content":"edit two"}]' > .git/minion/transcript.json"#;
        let mock = MockModel::start(vec![
            MockReply::ok(transcript_edit_command(edit_one)),
            MockReply::ok(tool_call_reply(
                "call-2",
                "bash",
                &json!({"command": edit_two}).to_string(),
            )),
            MockReply::error(
                400,
                "Bad Request",
                json!({"error": {"code": 400, "message": "invalid tool history"}}),
            ),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        assert_eq!(requests.len(), 4);
        // Request 3 sent the second edit; request 4 restores the first edit
        // (which the API accepted in request 2) plus turn 2's items and a note.
        let edited = requests[2].body["messages"].as_array().unwrap();
        assert_eq!(edited[1]["content"], "edit two");
        let retried = requests[3].body["messages"].as_array().unwrap();
        assert_eq!(retried[0]["role"], "system");
        assert_eq!(retried[1]["content"], "edit one");
        assert_eq!(retried[2]["tool_calls"][0]["id"], "call-1");
        assert_eq!(retried[3]["tool_call_id"], "call-1");
        assert_eq!(
            retried[4]["content"],
            "[harness] loaded your edited transcript.json (2 -> 1 items)."
        );
        assert!(
            retried[5]["content"]
                .as_str()
                .unwrap()
                .starts_with("[harness] turn 1 | context"),
            "{retried:?}"
        );
        assert_eq!(retried[6]["tool_calls"][0]["id"], "call-2");
        assert_eq!(retried[7]["tool_call_id"], "call-2");
        assert_eq!(
            retried[8]["content"],
            "[harness] your edited transcript was rejected by the API (HTTP 400: invalid tool history); the previous transcript was restored."
        );
        assert_eq!(retried.len(), 9);
        assert!(
            retried
                .iter()
                .all(|message| message["content"] != "edit two")
        );
        assert!(
            retried
                .iter()
                .all(|message| message["content"] != "fix the thing")
        );
    }

    #[tokio::test]
    async fn rejected_transcript_edit_is_retried_only_once() {
        let command = r#"printf '%s' '[{"role":"user","content":"short context"}]' > .git/minion/transcript.json"#;
        let rejection = json!({"error": {"code": 400, "message": "invalid tool history"}});
        let mock = MockModel::start(vec![
            MockReply::ok(transcript_edit_command(command)),
            MockReply::error(400, "Bad Request", rejection.clone()),
            MockReply::error(400, "Bad Request", rejection),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();

        let text = error_text(err);
        assert!(text.contains("model request failed"), "{text}");
        assert!(text.contains("invalid tool history"), "{text}");
        assert_eq!(mock.requests().len(), 3, "no second revert-retry");
        let disk = message_texts(&read_transcript(tmp.path()));
        assert_eq!(disk[0], "fix the thing");
        assert!(disk[3].contains("the previous transcript was restored."));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn model_cannot_point_transcript_at_a_host_file() {
        let command = "ln -sf /etc/hostname .git/minion/transcript.json";
        let mock = MockModel::start(vec![
            MockReply::ok(transcript_edit_command(command)),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        let messages = requests[1].body["messages"].as_array().unwrap();
        // The original task is still there; the symlink edit was refused with a
        // note instead of reading /etc/hostname into the transcript.
        assert_eq!(messages[1]["content"], "fix the thing");
        let note = messages[4]["content"].as_str().unwrap();
        assert!(
            note.contains("could not be loaded (not a regular file)"),
            "{note}"
        );
        let path = tmp.path().join(TRANSCRIPT_RELATIVE_PATH);
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(
            metadata.file_type().is_file(),
            "the transcript must be a regular file after saving"
        );
    }

    #[tokio::test]
    async fn cost_limit_stops_before_running_tools() {
        let mut reply =
            tool_call_reply("call-1", "bash", r#"{"command":"touch should-not-exist"}"#);
        reply["usage"]["cost"] = json!(0.05);
        let mock = MockModel::start(vec![
            MockReply::ok(reply),
            MockReply::ok(text_reply("unused")),
        ])
        .await;
        let mut cfg = host_config(&mock.url);
        cfg.agent.max_cost_usd = Some(0.01);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let err = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();

        let text = error_text(err);
        assert!(text.contains("cost limit exceeded"), "{text}");
        assert!(text.contains("$0.0500 > $0.0100"), "{text}");
        assert_eq!(mock.requests().len(), 1, "no further model request");
        assert!(
            !tmp.path().join("should-not-exist").exists(),
            "tool must not run once the budget is exceeded"
        );
    }

    #[tokio::test]
    async fn cost_limit_accumulates_across_turns_and_allows_the_final_reply() {
        let mut first = tool_call_reply("call-1", "bash", r#"{"command":"true"}"#);
        first["usage"] = json!({
            "prompt_tokens": 100,
            "completion_tokens": 10,
            "total_tokens": 110,
            "prompt_tokens_details": {"cached_tokens": 40},
            "cost": 0.004
        });
        let mut second = tool_call_reply("call-2", "bash", r#"{"command":"true"}"#);
        second["usage"] = json!({
            "prompt_tokens": 250,
            "completion_tokens": 20,
            "total_tokens": 270,
            "prompt_tokens_details": {"cached_tokens": 100},
            "cost": 0.006
        });
        let mock = MockModel::start(vec![
            MockReply::ok(first),
            MockReply::ok(second),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let mut cfg = host_config(&mock.url);
        // 0.004 + 0.006 stays within the budget before turn 3's tools; the final
        // reply (0.0125 more) ends the attempt successfully.
        cfg.agent.max_cost_usd = Some(0.02);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        let reply = run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        assert_eq!(reply, "done");
        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        let messages = requests[2].body["messages"].as_array().unwrap();
        let statuses: Vec<&str> = messages
            .iter()
            .filter_map(|message| message["content"].as_str())
            .filter(|content| content.starts_with("[harness] turn "))
            .collect();
        assert_eq!(statuses.len(), 2, "{statuses:?}");
        assert!(
            statuses[0].starts_with(
                "[harness] turn 1 | context 100 tokens | total in 100 (cached 40) out 10 tokens | $0.00 | "
            ),
            "{}",
            statuses[0]
        );
        assert!(
            statuses[1].starts_with(
                "[harness] turn 2 | context 250 tokens | total in 350 (cached 140) out 30 tokens | $0.01 | "
            ),
            "{}",
            statuses[1]
        );
    }

    #[tokio::test]
    async fn missing_usage_reports_cost_unknown_in_the_status_line() {
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply("call-1", "bash", r#"{"command":"true"}"#)),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let sandbox = host_sandbox();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = sandbox.session(tmp.path()).await.unwrap();

        run_attempt(
            tmp.path(),
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        let requests = mock.requests();
        let messages = requests[1].body["messages"].as_array().unwrap();
        let status = messages[4]["content"].as_str().unwrap();
        assert!(
            status.contains("| cost unknown | ") && status.ends_with(" min elapsed"),
            "{status}"
        );
    }

    /// Writes an executable fake container runtime that logs each call (args
    /// joined with `|`, one line per call) to `log`: `run -d` prints a fake
    /// container id, `exec` skips `-i`/`-w /work`/name and runs the command.
    #[cfg(unix)]
    fn fake_runtime(dir: &Path, log: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-runtime");
        let text = format!(
            r#"#!/bin/sh
log='{}'
line=""
for arg in "$@"; do
  line="$line|$arg"
done
printf '%s\n' "$line" >> "$log"
cmd="$1"
shift
case "$cmd" in
  run)
    echo "fake-container-id"
    ;;
  exec)
    while [ $# -gt 0 ]; do
      case "$1" in
        -i) shift ;;
        -w) shift 2 ;;
        *) break ;;
      esac
    done
    shift
    exec "$@"
    ;;
  rm)
    exit 0
    ;;
esac
exit 0
"#,
            log.display()
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn runtime_calls(log: &Path) -> Vec<Vec<String>> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                line.trim_start_matches('|')
                    .split('|')
                    .map(str::to_string)
                    .collect()
            })
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_attempt_shares_one_container_across_bash_tool_calls() {
        let mock = MockModel::start(vec![
            MockReply::ok(tool_call_reply(
                "call-1",
                "bash",
                r#"{"command":"echo one"}"#,
            )),
            MockReply::ok(tool_call_reply(
                "call-2",
                "bash",
                r#"{"command":"echo two"}"#,
            )),
            MockReply::ok(text_reply("done")),
        ])
        .await;
        let cfg = host_config(&mock.url);
        let tmp = tempfile::tempdir().unwrap();
        let workdir = tmp.path().join("owner-repo-1");
        std::fs::create_dir_all(&workdir).unwrap();
        let log = tmp.path().join("runtime.log");
        let runtime = fake_runtime(tmp.path(), &log);
        let sandbox = Sandbox::new(
            &crate::config::SandboxConfig {
                backend: crate::config::SandboxBackend::Container,
                image: Some("example/agent:1".to_string()),
                runtime: Some(runtime.display().to_string()),
                ..crate::config::SandboxConfig::default()
            },
            &[],
        )
        .unwrap();
        let mut session = sandbox.session(&workdir).await.unwrap();

        let reply = run_attempt(
            &workdir,
            &cfg,
            &mut session,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert_eq!(reply, "done");
        session.finish().await;

        let calls = runtime_calls(&log);
        let runs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "run").collect();
        let execs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "exec").collect();
        let removes: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "rm").collect();
        assert_eq!(runs.len(), 1, "{calls:?}");
        assert_eq!(execs.len(), 2, "{calls:?}");
        assert_eq!(removes.len(), 1, "{calls:?}");

        let start = runs[0];
        let name = start[start.iter().position(|a| a == "--name").unwrap() + 1].clone();
        for exec in &execs {
            assert_eq!(
                exec[3], name,
                "both tool calls must exec in the same container"
            );
        }
        assert_eq!(removes[0], &vec!["rm".to_string(), "-f".to_string(), name]);

        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        let messages = requests[2].body["messages"].as_array().unwrap();
        let first = messages[3]["content"].as_str().unwrap();
        assert!(first.contains("one\n[exit 0,"), "{first}");
        let second = messages[6]["content"].as_str().unwrap();
        assert!(second.contains("two\n[exit 0,"), "{second}");

        // A second attempt with a new session uses a different container.
        let mock2 = MockModel::start(vec![MockReply::ok(text_reply("second"))]).await;
        let cfg2 = host_config(&mock2.url);
        let mut session2 = sandbox.session(&workdir).await.unwrap();
        let reply = run_attempt(
            &workdir,
            &cfg2,
            &mut session2,
            "test-key",
            "fix the thing",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert_eq!(reply, "second");
        session2.finish().await;
        let calls = runtime_calls(&log);
        let runs: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "run").collect();
        assert_eq!(
            runs.len(),
            1,
            "no tool call in the second attempt: no container started"
        );
    }
}
