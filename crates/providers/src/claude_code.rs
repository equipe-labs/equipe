//! "Bring your own Claude Code": run the user's installed, unmodified `claude`
//! binary as a `cli` engine.
//!
//! Anthropic's terms forbid third-party tools from offering Claude.ai login or
//! collecting, storing or forwarding Claude credentials, but allow an end user to
//! sign in to the unmodified Claude Code binary with their own subscription. So
//! equipe never touches Claude credentials: the user signs in through Anthropic's
//! own flow (`claude auth login`), equipe asks Claude Code for its status, and
//! every request authenticates inside Claude Code itself.
//!
//! The environment is passed through unchanged. Stripping auth variables would
//! restrict the user's own choice of sign-in method, which the terms also forbid;
//! instead `status` reports which credential Claude Code will use.

use std::path::Path;
use std::process::Stdio;

use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::error::{Error, Result};
use crate::turn::{TurnResult, TurnUsage};

/// The executable equipe runs unless told otherwise.
pub const DEFAULT_BINARY: &str = "claude";

/// What `claude auth status --json` reports. Only non-secret fields are read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatus {
    pub logged_in: bool,
    /// e.g. `claude.ai` for a subscription login.
    #[serde(default)]
    pub auth_method: Option<String>,
    /// e.g. `firstParty`, or a cloud provider.
    #[serde(default)]
    pub api_provider: Option<String>,
    /// e.g. `pro` or `max`.
    #[serde(default)]
    pub subscription_type: Option<String>,
    /// The account's email, as Claude Code prints it about itself.
    #[serde(default)]
    pub email: Option<String>,
}

impl AuthStatus {
    /// Whether requests will draw on a Claude subscription rather than per-token billing.
    pub fn uses_subscription(&self) -> bool {
        self.logged_in && self.auth_method.as_deref() == Some("claude.ai")
    }
}

pub fn parse_auth_status(json: &str) -> Result<AuthStatus> {
    serde_json::from_str(json)
        .map_err(|_| Error::Protocol("`claude auth status --json` returned something unexpected".into()))
}

/// How long `claude auth status` may take.
const AUTH_STATUS_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Ask the installed Claude Code whether it is signed in.
/// `Ok(None)` means the binary isn't installed (or not on PATH).
pub async fn auth_status(binary: &str) -> Result<Option<AuthStatus>> {
    let asked = crate::tools_path::command(binary).args(["auth", "status", "--json"]).stdin(Stdio::null()).kill_on_drop(true).output();
    // A sign-in check that never answers must not hold up whoever asked (the daemon's loop).
    let Ok(output) = tokio::time::timeout(AUTH_STATUS_WAIT, asked).await else {
        let secs = AUTH_STATUS_WAIT.as_secs();
        return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("`{binary} auth status` didn't answer in {secs}s")).into());
    };
    let output = match output {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    // A signed-out Claude Code may exit non-zero yet still print its status.
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        return Ok(Some(AuthStatus {
            logged_in: false,
            auth_method: None,
            api_provider: None,
            subscription_type: None,
            email: None,
        }));
    }
    parse_auth_status(&stdout).map(Some)
}

/// What a turn may do to the files in its working directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Access {
    /// Read and answer; anything that would need approval is denied (`dontAsk`).
    #[default]
    ReadOnly,
    /// Also write files inside the working directory without asking
    /// (`acceptEdits`). Anything else needs approval: from the prompt tool when
    /// there is one, otherwise it is denied.
    EditFiles,
    /// Ask before every change and command (`manual`).
    Ask,
    /// Ask nothing (`bypassPermissions`); only disallowed tools stay out.
    Full,
}

impl Access {
    fn permission_mode(self) -> &'static str {
        match self {
            Access::ReadOnly => "dontAsk",
            Access::EditFiles => "acceptEdits",
            Access::Ask => "manual",
            Access::Full => "bypassPermissions",
        }
    }
}

/// Claude Code's own sandbox: shell commands run fenced in by the operating
/// system — writing only inside the working directory, reaching only the
/// network hosts named — and need no approval while they stay inside. A command
/// that must run outside the fence asks first (through the prompt tool), and runs
/// outside only when allowed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sandbox<'a> {
    pub allowed_domains: &'a [String],
    /// Commands that ask anyway, sandboxed or not — whatever reaches outside
    /// (`Bash(git push:*)`).
    pub ask: &'a [String],
    /// Paths no fenced command may read: the person's sign-ins and logins.
    pub deny_read: &'a [String],
    /// Paths no fenced command may write: directories added for reading only.
    pub deny_write: &'a [String],
    /// Paths outside the working directory fenced commands may write: a build cache.
    pub allow_write: &'a [String],
}

/// The host user's personal instructions to Claude Code: `CLAUDE.md` and
/// `rules/` in its config folder (`$CLAUDE_CONFIG_DIR`, else `~/.claude`).
/// A project's own `CLAUDE.md` still loads.
fn personal_instructions() -> Vec<String> {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| ["HOME", "USERPROFILE"].iter().find_map(|k| std::env::var_os(k).filter(|h| !h.is_empty())).map(|h| std::path::PathBuf::from(h).join(".claude")));
    config.map(|c| vec![c.join("CLAUDE.md").to_string_lossy().into_owned(), c.join("rules").join("**").to_string_lossy().into_owned()]).unwrap_or_default()
}

/// Turns off, in `settings`, what of the host user's own Claude Code setup
/// would reach equipe's work: their response language, output style and
/// personal CLAUDE.md. Nothing of the login.
fn without_host_setup(settings: &mut serde_json::Map<String, Value>) {
    settings.insert("language".into(), "".into());
    settings.insert("outputStyle".into(), "default".into());
    settings.insert("claudeMdExcludes".into(), serde_json::json!(personal_instructions()));
}

/// `--settings` and its value for a one-off `claude -p` of equipe's own (a
/// review, a brief, a title): the host user's language, style and personal
/// CLAUDE.md left out, as for a member's turn.
pub fn without_host_setup_args() -> [String; 2] {
    let mut settings = serde_json::Map::new();
    without_host_setup(&mut settings);
    ["--settings".to_owned(), Value::Object(settings).to_string()]
}

/// Arguments for one headless turn.
///
/// `--bare` is deliberately absent: bare mode never reads the subscription login,
/// which is the whole point of bringing your own Claude Code.
pub fn turn_args(request: &TurnRequest<'_>) -> Vec<String> {
    // The prompt goes in on stdin, as the first of the turn's messages: more
    // can follow while it runs — the person steering it — and Claude Code reads
    // each at its next step, echoing it back as it does.
    let mut args: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--replay-user-messages",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--permission-mode",
        request.access.permission_mode(),
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    if let Some(model) = request.model {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    if let Some(effort) = request.effort {
        args.extend(["--effort".to_owned(), effort.to_owned()]);
    }
    if let Some(tokens) = request.compact_at {
        args.extend(["--autocompact".to_owned(), tokens.clamp(AUTOCOMPACT_RANGE.0, AUTOCOMPACT_RANGE.1).to_string()]);
    }
    // Continue the conversation Claude Code already holds, rather than resending it.
    if let Some(id) = request.resume {
        args.extend(["--resume".to_owned(), id.to_owned()]);
        // A copy of it, under a new session id: the original stays as it was.
        if request.fork {
            args.push("--fork-session".to_owned());
        }
    }
    // Only these of Claude Code's built-in tools exist for the turn.
    if !request.tools.is_empty() {
        args.extend(["--tools".to_owned(), request.tools.join(",")]);
    }
    // Added to Claude Code's own system prompt, never replacing it.
    if let Some(charter) = request.charter {
        args.extend(["--append-system-prompt".to_owned(), charter.to_owned()]);
    }
    // The member's skills: Claude Code lists each by its name and when to use
    // it, and reads one only when the work calls for it.
    for dir in request.plugin_dirs {
        args.extend(["--plugin-dir".to_owned(), dir.to_string_lossy().into_owned()]);
    }
    // Settings of the unmodified binary, not changes to it: Claude Code's auto
    // memory moved to a directory of the caller's choosing, and its sandbox.
    let mut settings = serde_json::Map::new();
    // The host's own Claude Code setup is the person at that computer's, not the
    // squad's: their response language (which Claude Code puts in the prompt as
    // "Always respond in …"), output style and personal CLAUDE.md would otherwise
    // reach every member. equipe's charter says which language members speak. Only
    // these are turned off; the login, and every other setting, is left as it is.
    // A plain conversation (no charter) is the person's own Claude Code and keeps them.
    if request.charter.is_some() {
        without_host_setup(&mut settings);
    }
    if let Some(dir) = request.memory {
        settings.insert("autoMemoryDirectory".into(), dir.to_string_lossy().into());
    }
    if let Some(sandbox) = &request.sandbox {
        settings.insert(
            "sandbox".into(),
            serde_json::json!({
                "enabled": true,
                "autoAllowBashIfSandboxed": true,
                "allowUnsandboxedCommands": true,
                // Serving a build and pointing a browser or a test at it is
                // everyday work; on macOS that needs local ports, else every
                // preview leaves the sandbox and asks the person.
                "network": { "allowedDomains": sandbox.allowed_domains, "allowLocalBinding": true },
                "filesystem": { "denyRead": sandbox.deny_read, "denyWrite": sandbox.deny_write, "allowWrite": sandbox.allow_write },
            }),
        );
    }
    // What asks each time: whatever reaches outward from the sandbox, and tools
    // asked about by name. An ask rule outranks an allow rule.
    let ask: Vec<&String> = request.sandbox.iter().flat_map(|s| s.ask.iter()).chain(request.ask_tools).collect();
    let mut permissions = serde_json::Map::new();
    if !ask.is_empty() {
        permissions.insert("ask".into(), serde_json::json!(ask));
    }
    // What is refused in every mode, bypass included: a deny rule outranks all.
    if !request.deny.is_empty() {
        permissions.insert("deny".into(), serde_json::json!(request.deny));
    }
    if !permissions.is_empty() {
        settings.insert("permissions".into(), Value::Object(permissions));
    }
    // What runs before each of the turn's tool calls: equipe's guard.
    if let Some(hooks) = request.hooks {
        settings.insert("hooks".into(), hooks.clone());
    }
    if !settings.is_empty() {
        args.extend(["--settings".to_owned(), Value::Object(settings).to_string()]);
    }
    // Questions a headless run can't put to anyone go to this tool instead.
    if let Some(tool) = request.prompt_tool {
        args.extend(["--permission-prompts".to_owned(), "host".to_owned(), "--permission-prompt-tool".to_owned(), tool.to_owned()]);
    }
    if !request.disallowed_tools.is_empty() {
        args.push("--disallowedTools".to_owned());
        args.extend(request.disallowed_tools.iter().cloned());
    }
    for dir in request.add_dirs {
        args.extend(["--add-dir".to_owned(), dir.to_string_lossy().into_owned()]);
    }
    // Only the MCP servers given here — never the person's own (their mail, their
    // calendar) — and the tools named, which a headless run could not otherwise use.
    if let Some(config) = request.mcp_config {
        args.extend(["--mcp-config".to_owned(), config.to_owned(), "--strict-mcp-config".to_owned()]);
    }
    if !request.allowed_tools.is_empty() {
        args.push("--allowedTools".to_owned());
        args.extend(request.allowed_tools.iter().cloned());
    }
    args
}

/// One turn's input.
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnRequest<'a> {
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub access: Access,
    /// Claude Code's session id from an earlier turn, to continue that conversation.
    pub resume: Option<&'a str>,
    /// Continue a copy of `resume`'s conversation under a new session id
    /// (`--fork-session`), leaving the original as it was.
    pub fork: bool,
    /// The only built-in tools the turn has (`--tools`); empty, Claude Code's own set.
    pub tools: &'a [String],
    /// Who the agent is on the team, appended to Claude Code's system prompt.
    pub charter: Option<&'a str>,
    /// Claude Code plugins to load for the turn (`--plugin-dir`): the member's skills.
    pub plugin_dirs: &'a [std::path::PathBuf],
    /// Where Claude Code keeps what it learns (its auto memory). `None` leaves it
    /// where Claude Code would put it — which is per directory and shared with the
    /// person's own sessions there.
    pub memory: Option<&'a Path>,
    /// More directories the turn may read (and, with edit access, write).
    pub add_dirs: &'a [std::path::PathBuf],
    /// MCP servers for this turn, as Claude Code's `--mcp-config` JSON. Replaces
    /// the person's own servers for the turn.
    pub mcp_config: Option<&'a str>,
    /// Tools allowed without asking, e.g. `mcp__equipe` for a whole server.
    pub allowed_tools: &'a [String],
    /// Tools never allowed, whatever the mode: `Bash(sudo:*)`.
    pub disallowed_tools: &'a [String],
    /// Tools that ask each time even where a wider rule allows them.
    pub ask_tools: &'a [String],
    /// Rules refused in every mode: `Edit(//code/app/**)` for a directory added
    /// for reading only.
    pub deny: &'a [String],
    pub sandbox: Option<Sandbox<'a>>,
    /// Hooks for the turn, as Claude Code's settings take them: equipe's
    /// guard, asked before each tool call (`equipe_core::guard`).
    pub hooks: Option<&'a Value>,
    /// The MCP tool that answers permission prompts (`mcp__equipe__approve`).
    pub prompt_tool: Option<&'a str>,
    /// More environment for the turn's process, and so for its commands.
    pub env: &'a [(String, String)],
    /// How hard the model thinks: `--effort low|medium|high|xhigh|max`; `None`, its default.
    pub effort: Option<&'a str>,
    /// Claude Code's own auto-compaction window in tokens (`--autocompact`,
    /// which takes `auto` or 100k–1M): it compacts a conversation that runs
    /// on, mid-turn, near this size. `None`: its own (`auto`).
    pub compact_at: Option<u64>,
}

/// The least `--autocompact` takes, and the most (Claude Code's `--help`: 100k–1M tokens).
const AUTOCOMPACT_RANGE: (u64, u64) = (100_000, 1_000_000);

/// One turn's outcome, with the id that continues the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub result: TurnResult,
    pub session_id: Option<String>,
}

pub use crate::turn::{Activity, PlanStep, StepState, ToolDone};

/// A tool use waiting for its answer.
struct Pending {
    name: String,
    target: Option<String>,
    since: std::time::Instant,
    /// Runs on in the background: done when its task says so, not when the call answers.
    background: bool,
    /// The change the call asks for, worked out from its input.
    diff: Option<String>,
}

/// Past this many lines a diff carried with a tool's outcome is cut.
const DIFF_LINES: usize = 400;
/// What a subagent was asked, and what it handed back, kept up to this many characters.
const SUBAGENT_WORDS: usize = 4000;

/// Folds Claude Code's `stream-json` lines into one turn.
#[derive(Default)]
pub struct TurnCollector {
    /// The member's own tool uses not answered yet, by id.
    pending: std::collections::HashMap<String, Pending>,
    streamed: String,
    last_message: String,
    model: Option<String>,
    session_id: Option<String>,
    /// How full the context was at the latest request: its input, cached or not, and output.
    context: Option<u64>,
    /// Output tokens of the turn's finished requests.
    output: u64,
    result: Option<Result<TurnResult>>,
    /// Subagents handed work this turn and not yet back.
    subagents: std::collections::HashSet<String>,
    /// Subagents' tool uses not answered yet, by call: whose, and the call.
    sub_pending: std::collections::HashMap<String, (String, Pending)>,
    /// Commands running on in the background, by their call: done when their task says.
    background: std::collections::HashMap<String, Pending>,
    /// The person's messages Claude Code has read so far — the prompt first.
    replayed: usize,
    /// Compacting the conversation now: said once, though its status repeats.
    compacting: bool,
    /// The model requests heard (the member's and its subagents'), by message
    /// id: Claude Code writes a message once per content block.
    calls: std::collections::HashSet<String>,
    /// What the subagents' requests used, by message id (the latest word on
    /// each): input, output, cache read, cache write, of it kept an hour.
    /// The result's own `usage` is the member's alone.
    subagent_use: std::collections::HashMap<String, [u64; 5]>,
    /// What the member's own requests used, by message id (the latest word
    /// on each), in the same order: for the turn's running total
    /// ([`Activity::Spent`]) and for a turn ended before its `result`.
    own_use: std::collections::HashMap<String, [u64; 5]>,
    /// The running total last said ([`Activity::Spent`]).
    spent_said: u64,
    /// The member's latest request ended its turn — stop reason `end_turn`,
    /// no tool called — as far as the stream told.
    answered: bool,
    /// The `result` came, and the member hasn't spoken since (a background
    /// command's end can wake it for more).
    result_last: bool,
}

/// How a turn whose process runs on stands, by its stream ([`TurnCollector::settled`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// Its `result` came; Claude Code still runs, waiting on background commands, if any.
    Result,
    /// Its final message came — `end_turn`, no tool call left — but no `result`.
    Answered,
}

/// A subagent run in the background answers its tool call at once with this;
/// it hands back later, in a task notification.
const LAUNCHED_IN_BACKGROUND: &str = "Async agent launched";

impl TurnCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// The model Claude Code reported at startup, once it has.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// The id that continues this conversation with `--resume`, once reported.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Apply one event. Returns what it shows: answer text and tool use.
    pub fn on_event(&mut self, event: &Value) -> Vec<Activity> {
        if let Some(id) = event.get("session_id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
            self.session_id = Some(id.to_owned());
        }
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "system" if event.get("subtype").and_then(Value::as_str) == Some("init") => {
                self.model = event.get("model").and_then(Value::as_str).map(str::to_owned);
                self.model.clone().map(Activity::Model).into_iter().collect()
            }
            // A command run in the background finished: its step is done now.
            "system"
                if event.get("subtype").and_then(Value::as_str) == Some("task_notification")
                    && event.get("tool_use_id").and_then(Value::as_str).is_some_and(|id| self.background.contains_key(id)) =>
            {
                let id = event.get("tool_use_id").and_then(Value::as_str).unwrap_or_default();
                let Some(pending) = self.background.remove(id) else { return Vec::new() };
                let ok = event.get("status").and_then(Value::as_str).is_none_or(|s| s == "completed");
                let summary = event.get("summary").and_then(Value::as_str).unwrap_or_default().to_owned();
                vec![Activity::ToolDone(ToolDone {
                    ok,
                    exit: None,
                    ms: u64::try_from(pending.since.elapsed().as_millis()).unwrap_or(u64::MAX),
                    output: summary,
                    diff: None,
                    name: pending.name,
                    target: pending.target,
                })]
            }
            // Compacting the conversation: `status` `compacting` (repeated, on
            // an automatic one, as its summary streams), then `status` null
            // with `compact_result` `success` or `failed` (and
            // `compact_error`); a `compact_boundary` follows a success.
            "system" if event.get("subtype").and_then(Value::as_str) == Some("status") => {
                match (event.get("status").and_then(Value::as_str), event.get("compact_result").and_then(Value::as_str)) {
                    (Some("compacting"), _) if !self.compacting => {
                        self.compacting = true;
                        vec![Activity::Compacting]
                    }
                    (_, Some(result)) if self.compacting => {
                        self.compacting = false;
                        if result == "success" {
                            vec![Activity::Compacted]
                        } else {
                            let why = event.get("compact_error").and_then(Value::as_str).filter(|e| !e.is_empty()).unwrap_or("Compaction failed");
                            vec![Activity::CompactFailed(why.to_owned())]
                        }
                    }
                    _ => Vec::new(),
                }
            }
            // A subagent at work in the background: where it is, and when it is done.
            "system" => {
                let id = event.get("tool_use_id").and_then(Value::as_str).filter(|id| self.subagents.contains(*id));
                match (event.get("subtype").and_then(Value::as_str), id) {
                    (Some("task_progress"), Some(id)) => event
                        .get("description")
                        .and_then(Value::as_str)
                        .map(|step| Activity::SubagentStep { id: id.to_owned(), step: step.chars().take(80).collect() })
                        .into_iter()
                        .collect(),
                    (Some("task_notification"), Some(id)) => {
                        let id = id.to_owned();
                        self.subagents.remove(&id);
                        let failed = event.get("status").and_then(Value::as_str).is_some_and(|s| s != "completed");
                        let result = event.get("summary").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| s.chars().take(SUBAGENT_WORDS).collect());
                        vec![Activity::SubagentEnded { id, result, failed }]
                    }
                    _ => Vec::new(),
                }
            }
            "rate_limit_event" => {
                let info = event.get("rate_limit_info");
                // Both windows at once — but `unifiedWindows` is Claude Code's
                // own, outside its public types, so it may go away.
                let windows = info.and_then(|i| i.get("unifiedWindows"));
                let reading = |w: &Value| Some((w.get("utilization")?.as_f64()?, w.get("resetsAt")?.as_i64()?));
                // The public fields: the one window Claude Code reports on now.
                let public = |name: &str| info.filter(|i| i.get("rateLimitType").and_then(Value::as_str) == Some(name)).and_then(reading);
                let window = |name: &str| windows.and_then(|w| w.get(name)).and_then(reading).or_else(|| public(name));
                let (five_hour, seven_day) = (window("five_hour"), window("seven_day"));
                if five_hour.is_none() && seven_day.is_none() {
                    return Vec::new();
                }
                vec![Activity::Plan { five_hour, seven_day }]
            }
            // A request finished: its output counts toward the turn's.
            "stream_event"
                if event.get("event").and_then(|e| e.get("type")).and_then(Value::as_str) == Some("message_delta") =>
            {
                // The member's own request ended: its turn, unless it calls a tool.
                if parent(event).is_none() {
                    let stop = event.get("event").and_then(|e| e.get("delta")).and_then(|d| d.get("stop_reason")).and_then(Value::as_str);
                    self.answered = stop == Some("end_turn") && self.pending.is_empty();
                }
                let tokens = event.get("event").and_then(|e| e.get("usage")).and_then(|u| u.get("output_tokens")).and_then(Value::as_u64);
                match tokens {
                    Some(n) => {
                        self.output += n;
                        vec![Activity::Output(self.output)]
                    }
                    None => Vec::new(),
                }
            }
            // A subagent's words are its own: the member's answer is the member's.
            "stream_event" if parent(event).is_some() => Vec::new(),
            // The member speaks again (woken by a background command's end, say): not settled.
            "stream_event" if event.get("event").and_then(|e| e.get("type")).and_then(Value::as_str) == Some("message_start") => {
                self.answered = false;
                self.result_last = false;
                Vec::new()
            }
            "stream_event" => match (text_delta(event), thinking_delta(event)) {
                (Some(text), _) => {
                    self.streamed.push_str(text);
                    vec![Activity::Text(text.to_owned())]
                }
                (None, Some(thought)) => vec![Activity::Thinking(thought.to_owned())],
                (None, None) => Vec::new(),
            },
            "assistant" => {
                if let Some(id) = event.get("message").and_then(|m| m.get("id")).and_then(Value::as_str) {
                    self.calls.insert(id.to_owned());
                }
                if let Some(u) = event.get("message").and_then(|m| m.get("usage")) {
                    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                    self.context = Some(
                        n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens") + n("output_tokens"),
                    );
                }
                // Each request's use, the member's and its subagents': what a budget on the turn counts.
                let mut spent = None;
                if let (Some(id), Some(u)) = (event.get("message").and_then(|m| m.get("id")).and_then(Value::as_str), event.get("message").and_then(|m| m.get("usage"))) {
                    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                    let write = n("cache_creation_input_tokens");
                    let long = u.get("cache_creation").and_then(|c| c.get("ephemeral_1h_input_tokens")).and_then(Value::as_u64).unwrap_or(0).min(write);
                    let used = [n("input_tokens"), n("output_tokens"), n("cache_read_input_tokens"), write, long];
                    if parent(event).is_some() {
                        self.subagent_use.insert(id.to_owned(), used);
                    } else {
                        self.own_use.insert(id.to_owned(), used);
                    }
                    let total = self.spent_total();
                    if total > self.spent_said {
                        self.spent_said = total;
                        spent = Some(Activity::Spent(total));
                    }
                }
                // Inside a subagent: its words and steps, as the subagent's —
                // each call waiting for its answer, timed from now.
                if let Some(id) = parent(event) {
                    let id = id.to_owned();
                    let now = std::time::Instant::now();
                    for block in content_blocks(event).filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")) {
                        if let (Some(call), Some(name)) = (block.get("id").and_then(Value::as_str), block.get("name").and_then(Value::as_str)) {
                            let input = block.get("input");
                            let pending = Pending { name: name.to_owned(), target: tool_target(name, input), since: now, background: false, diff: input.and_then(|i| input_diff(name, i)) };
                            self.sub_pending.insert(call.to_owned(), (id.clone(), pending));
                        }
                    }
                    let text = message_text(event);
                    let said = (!text.trim().is_empty()).then(|| Activity::SubagentText { id: id.clone(), text });
                    let steps = tool_uses(event).into_iter().filter_map(|a| match a {
                        Activity::Tool { name, target, .. } => Some(Activity::SubagentStep { id: id.clone(), step: format!("{name} {}", target.unwrap_or_default()).trim().to_owned() }),
                        _ => None,
                    });
                    return said.into_iter().chain(steps).chain(spent).collect();
                }
                let text = message_text(event);
                if !text.is_empty() {
                    self.last_message = text;
                }
                // The member's own message: a tool call keeps its turn going;
                // one that says it ended the turn, with none, settles it.
                let calls_tool = content_blocks(event).any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"));
                let stop = event.get("message").and_then(|m| m.get("stop_reason")).and_then(Value::as_str);
                self.result_last = false;
                if calls_tool {
                    self.answered = false;
                } else if stop == Some("end_turn") {
                    self.answered = self.pending.is_empty();
                }
                let mut out = tool_uses(event);
                // A to-do list written: its every step, beside the line above.
                for block in content_blocks(event).filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use") && b.get("name").and_then(Value::as_str) == Some("TodoWrite")) {
                    if let Some(steps) = todo_steps(block.get("input")) {
                        out.push(Activity::PlanSteps(steps));
                    }
                }
                // Each call waits for its answer, timed from now.
                let now = std::time::Instant::now();
                for block in content_blocks(event).filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")) {
                    if let (Some(id), Some(name)) = (block.get("id").and_then(Value::as_str), block.get("name").and_then(Value::as_str)) {
                        let input = block.get("input");
                        let pending = Pending { name: name.to_owned(), target: tool_target(name, input), since: now, background: runs_in_background(name, input), diff: input.and_then(|i| input_diff(name, i)) };
                        self.pending.insert(id.to_owned(), pending);
                    }
                }
                // Handing work to a subagent: followed until it hands back.
                for block in content_blocks(event) {
                    if let (Some("tool_use"), Some(name), Some(id)) = (
                        block.get("type").and_then(Value::as_str),
                        block.get("name").and_then(Value::as_str),
                        block.get("id").and_then(Value::as_str),
                    ) && matches!(name, "Agent" | "Task")
                    {
                        let input = block.get("input");
                        let what = input.and_then(|i| i.get("description")).and_then(Value::as_str).unwrap_or("a subagent");
                        let brief = input.and_then(|i| i.get("prompt")).and_then(Value::as_str).unwrap_or_default().chars().take(SUBAGENT_WORDS).collect();
                        self.subagents.insert(id.to_owned());
                        out.push(Activity::SubagentStarted { id: id.to_owned(), what: what.chars().take(80).collect(), brief });
                    }
                }
                out.extend(spent);
                out
            }
            // The person's own message, read: the prompt first, then whatever
            // they sent while the turn ran.
            "user" if event.get("isReplay").and_then(Value::as_bool) == Some(true) => {
                self.replayed += 1;
                let text = match event.get("message").and_then(|m| m.get("content")) {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Array(parts)) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""),
                    _ => String::new(),
                };
                if self.replayed > 1 && !text.is_empty() { vec![Activity::Steered(text)] } else { Vec::new() }
            }
            // Tools answering: each call's outcome; and a subagent handing back —
            // unless the answer is that it went off to work in the background.
            "user" => {
                let mut out = Vec::new();
                let structured = event.get("tool_use_result");
                for block in content_blocks(event).filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                    let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else { continue };
                    let text = result_text(block);
                    // A subagent's call answered: its step, done.
                    if let Some((sub, pending)) = self.sub_pending.remove(id) {
                        out.push(Activity::SubagentTool { id: sub, done: tool_done(pending, block, &text, None) });
                        continue;
                    }
                    match self.pending.remove(id) {
                        // Started in the background: it answers at once, and runs on.
                        Some(pending) if pending.background && block.get("is_error").and_then(Value::as_bool) != Some(true) => {
                            self.background.insert(id.to_owned(), pending);
                        }
                        Some(pending) => out.push(Activity::ToolDone(tool_done(pending, block, &text, structured))),
                        None => {}
                    }
                    if !text.starts_with(LAUNCHED_IN_BACKGROUND) && self.subagents.remove(id) {
                        let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
                        let result = (!text.trim().is_empty()).then(|| text.chars().take(SUBAGENT_WORDS).collect());
                        out.push(Activity::SubagentEnded { id: id.to_owned(), result, failed });
                    }
                }
                out
            }
            "result" => {
                let mut result = result_from(event, &self.streamed, &self.last_message, self.subagent_use.values().fold([0; 5], |a, u| std::array::from_fn(|i| a[i] + u[i])));
                if let Ok(TurnResult { usage: Some(usage), .. }) = &mut result {
                    usage.context_tokens = self.context;
                    usage.calls = (!self.calls.is_empty()).then_some(self.calls.len() as u64);
                }
                self.result = Some(result);
                self.result_last = true;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Whether the turn is over by its stream — its `result` came, or its
    /// final message did — with no tool call of the member's or subagent
    /// still out. `None` while it works.
    pub fn settled(&self) -> Option<Settled> {
        if !self.pending.is_empty() || !self.subagents.is_empty() {
            return None;
        }
        if self.result_last {
            Some(Settled::Result)
        } else if self.answered {
            Some(Settled::Answered)
        } else {
            None
        }
    }

    /// Commands the member started in the background still running, as far as the stream told.
    pub fn background_running(&self) -> bool {
        !self.background.is_empty()
    }

    /// Every token the turn's requests processed so far, the member's and its
    /// subagents': input, output, cache reads and writes.
    fn spent_total(&self) -> u64 {
        self.own_use.values().chain(self.subagent_use.values()).map(|u| u[0] + u[1] + u[2] + u[3]).sum()
    }

    /// What the turn's requests used as heard so far, for a turn ended before
    /// its `result` came (wound down, settled without one): the ledger still
    /// bills those calls, so the ticket's spend must count them.
    fn heard_usage(&self) -> Option<TurnUsage> {
        let sum: [u64; 5] = self.own_use.values().chain(self.subagent_use.values()).fold([0; 5], |a, u| std::array::from_fn(|i| a[i] + u[i]));
        if sum[..4].iter().all(|n| *n == 0) {
            return None;
        }
        let some = |n: u64| (n > 0).then_some(n);
        Some(TurnUsage {
            input_tokens: Some(sum[0]),
            output_tokens: Some(sum[1]),
            cache_tokens: some(sum[2] + sum[3]),
            cache_read_tokens: some(sum[2]),
            cache_write_tokens: some(sum[3]),
            cache_write_long_tokens: some(sum[4]),
            calls: (!self.calls.is_empty()).then_some(self.calls.len() as u64),
            context_tokens: self.context,
            context_window: None,
        })
    }

    /// The turn ended here: without a `result` since the member last spoke,
    /// its last message is its answer, with `status` — `completed` for one
    /// settled ([`Self::settled`]).
    fn end_here(&mut self, status: &str) {
        if self.result_last {
            return;
        }
        let usage = match &self.result {
            Some(Ok(earlier)) => earlier.usage.clone(),
            _ => self.heard_usage(),
        };
        let text = if self.last_message.is_empty() { self.streamed.clone() } else { self.last_message.clone() };
        self.result = Some(Ok(TurnResult { text, status: status.into(), usage }));
        self.result_last = true;
    }

    /// The turn, once the stream has ended. `diagnostics` is what to show when
    /// Claude Code exited without ever reporting a result.
    pub fn finish(self, diagnostics: &str) -> Result<Turn> {
        let session_id = self.session_id;
        let result = match self.result {
            // An error result that says nothing but its kind: what the process
            // printed besides says why, if anything does.
            Some(Err(Error::Backend { message, code })) if !diagnostics.is_empty() && message.starts_with("Claude Code reported ") && !message.contains(':') => {
                Err(Error::Backend { message: format!("{message}: {diagnostics}"), code })
            }
            Some(result) => result,
            None if !self.streamed.is_empty() => Ok(TurnResult {
                text: self.streamed,
                status: "incomplete".into(),
                usage: None,
            }),
            None => Err(Error::Protocol(format!(
                "Claude Code ended without a result{}",
                if diagnostics.is_empty() { String::new() } else { format!(": {diagnostics}") }
            ))),
        };
        result.map(|result| Turn { result, session_id })
    }
}

/// The subagent an event comes from, when it comes from one.
/// A tool result's text, whether it came as a string or as blocks.
fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""),
        _ => String::new(),
    }
}

fn parent(event: &Value) -> Option<&str> {
    event.get("parent_tool_use_id").and_then(Value::as_str).filter(|p| !p.is_empty())
}

fn content_blocks(event: &Value) -> impl Iterator<Item = &Value> {
    event.get("message").and_then(|m| m.get("content")).and_then(Value::as_array).into_iter().flatten()
}

/// The text of a `text_delta`; thinking and signature deltas are not output.
fn text_delta(event: &Value) -> Option<&str> {
    let delta = event.get("event")?.get("delta")?;
    if delta.get("type").and_then(Value::as_str) != Some("text_delta") {
        return None;
    }
    delta.get("text").and_then(Value::as_str).filter(|t| !t.is_empty())
}

/// The text of a `thinking_delta`: the model's reasoning as the engine shows it.
fn thinking_delta(event: &Value) -> Option<&str> {
    let delta = event.get("event")?.get("delta")?;
    if delta.get("type").and_then(Value::as_str) != Some("thinking_delta") {
        return None;
    }
    delta.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty())
}

/// `tool_use` blocks of an assistant message, with the thing each one acts on.
fn tool_uses(event: &Value) -> Vec<Activity> {
    event
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|block| {
            let name = block.get("name").and_then(Value::as_str)?.to_owned();
            let input = block.get("input");
            let target = tool_target(&name, input);
            let (label, background) = (tool_label(&name, input), runs_in_background(&name, input));
            Some(Activity::Tool { name, target, label, background })
        })
        .collect()
}

/// The steps of a `TodoWrite` call's `todos`: each one's words (`activeForm`,
/// the present-tense form, for the step in progress) and where it stands.
/// `None` for an empty list or one with no readable step.
pub(crate) fn todo_steps(input: Option<&Value>) -> Option<Vec<PlanStep>> {
    let steps: Vec<PlanStep> = input?
        .get("todos")?
        .as_array()?
        .iter()
        .filter_map(|todo| {
            let state = match todo.get("status").and_then(Value::as_str) {
                Some("completed") => StepState::Done,
                Some("in_progress") => StepState::Active,
                _ => StepState::Pending,
            };
            let said = |key: &str| todo.get(key).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
            let text = match state {
                StepState::Active => said("activeForm").or_else(|| said("content")),
                _ => said("content").or_else(|| said("activeForm")),
            }?;
            Some(PlanStep { text: text.to_owned(), state })
        })
        .collect();
    (!steps.is_empty()).then_some(steps)
}

/// What a command does, in the agent's own words (Bash's `description`):
/// what a screen shows over the command itself, as Claude Code's does.
pub(crate) fn tool_label(name: &str, input: Option<&Value>) -> Option<String> {
    (name == "Bash")
        .then(|| input?.get("description")?.as_str())
        .flatten()
        .map(|d| d.lines().next().unwrap_or("").trim().chars().take(100).collect::<String>())
        .filter(|d| !d.is_empty())
}

/// A command started to run on in the background (`run_in_background`).
fn runs_in_background(name: &str, input: Option<&Value>) -> bool {
    name == "Bash" && input.and_then(|i| i.get("run_in_background")).and_then(Value::as_bool) == Some(true)
}

/// The thing a tool use acts on, in one line.
pub(crate) fn tool_target(name: &str, input: Option<&Value>) -> Option<String> {
    // A web search: the words it looked for.
    if name == "WebSearch"
        && let Some(query) = input.and_then(|i| i.get("query")).and_then(Value::as_str)
    {
        return Some(query.lines().next().unwrap_or("").chars().take(120).collect());
    }
    board_target(name, input).or_else(|| {
        // `element` and `text`: what a browser step clicks or types into, in words;
        // `app`, `keys`, `window`: a desktop step's; `skill`: the skill a Skill step opens.
        ["file_path", "path", "notebook_path", "pattern", "command", "url", "action", "element", "text", "description", "app", "keys", "window", "skill"]
            .iter()
            .find_map(|key| input?.get(*key).and_then(Value::as_str))
            .map(|t| t.lines().next().unwrap_or("").chars().take(120).collect())
    })
}

/// A call's answer: whether it worked, a command's exit code, what it printed,
/// and an edit's change — Claude Code's own patch when it sent one.
fn tool_done(pending: Pending, block: &Value, text: &str, structured: Option<&Value>) -> ToolDone {
    let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
    let (exit, output) = exit_code(text);
    let path = pending.target.clone().unwrap_or_default();
    let patch = structured.and_then(|s| s.get("structuredPatch")).and_then(|p| structured_diff(&path, p));
    let ok = !failed && exit.is_none_or(|code| code == 0);
    ToolDone {
        ok,
        exit,
        ms: u64::try_from(pending.since.elapsed().as_millis()).unwrap_or(u64::MAX),
        // What a command printed, and why anything failed. A file read or an
        // edit answers with the file, which the person doesn't need again.
        // A web search answers with the pages it found: those, as links.
        output: if !ok || pending.name == "Bash" || crate::turn::keeps_answer(&pending.name) {
            output.to_owned()
        } else if pending.name == "WebSearch" {
            web_sources(text, structured)
        } else {
            String::new()
        },
        diff: if failed { None } else { patch.or(pending.diff) },
        name: pending.name,
        target: pending.target,
    }
}

/// The most pages a web search's answer lists.
const WEB_SOURCES: usize = 12;

/// The pages a web search found, one Markdown link a line (`- [title](url)`):
/// from Claude Code's structured answer (`results`' `content`), else from the
/// `Links: [...]` line of its words.
fn web_sources(text: &str, structured: Option<&Value>) -> String {
    let from_structured: Vec<Value> = structured
        .and_then(|s| s.get("results"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("content").and_then(Value::as_array))
        .flatten()
        .cloned()
        .collect();
    let links = if from_structured.is_empty() {
        text.lines()
            .find_map(|l| l.trim().strip_prefix("Links:"))
            .and_then(|l| serde_json::from_str::<Vec<Value>>(l.trim()).ok())
            .unwrap_or_default()
    } else {
        from_structured
    };
    let mut seen = std::collections::HashSet::new();
    links
        .iter()
        .filter_map(|l| {
            let url = l.get("url").and_then(Value::as_str).filter(|u| u.starts_with("http"))?;
            let title = l.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).unwrap_or(url);
            let title: String = title.chars().filter(|c| !matches!(c, '[' | ']' | '\n')).take(120).collect();
            seen.insert(url.to_owned()).then(|| format!("- [{title}]({url})"))
        })
        .take(WEB_SOURCES)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `Exit code 2` heading a command's answer: the code, and the rest.
fn exit_code(text: &str) -> (Option<i32>, &str) {
    let first = text.lines().next().unwrap_or_default();
    let line = first.trim().trim_start_matches("Error: ");
    match line.strip_prefix("Exit code ").and_then(|n| n.trim().parse().ok()) {
        Some(code) => (Some(code), text[first.len()..].trim_start_matches(['\r', '\n'])),
        None => (None, text),
    }
}

/// Claude Code's `structuredPatch` (hunks with their lines) as a unified diff.
fn structured_diff(path: &str, patch: &Value) -> Option<String> {
    let hunks = patch.as_array().filter(|h| !h.is_empty())?;
    let mut out = format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n");
    for hunk in hunks {
        let n = |k: &str| hunk.get(k).and_then(Value::as_u64).unwrap_or(0);
        out.push_str(&format!("@@ -{},{} +{},{} @@\n", n("oldStart"), n("oldLines"), n("newStart"), n("newLines")));
        for line in hunk.get("lines").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            out.push_str(line);
            out.push('\n');
        }
    }
    Some(cap_diff(out))
}

/// The change an edit or a write asks for, from its input: what is replaced
/// and with what (line numbers count from the snippet, not the file).
fn input_diff(name: &str, input: &Value) -> Option<String> {
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let path = text(input, "file_path")?;
    let pairs: Vec<(String, String)> = match name {
        "Edit" => vec![(text(input, "old_string")?, text(input, "new_string")?)],
        "MultiEdit" => input.get("edits")?.as_array()?.iter().filter_map(|e| Some((text(e, "old_string")?, text(e, "new_string")?))).collect(),
        "Write" => vec![(String::new(), text(input, "content")?)],
        _ => return None,
    };
    let mut out = format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n");
    for (old, new) in &pairs {
        let (old, new) = (with_newline(old), with_newline(new));
        let diff = similar::TextDiff::from_lines(old.as_str(), new.as_str());
        for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
            out.push_str(&hunk.to_string());
        }
    }
    Some(cap_diff(out))
}

fn with_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') { text.to_owned() } else { format!("{text}\n") }
}

/// A diff no longer than [`DIFF_LINES`].
pub(crate) fn cap_diff(diff: String) -> String {
    match diff.match_indices('\n').nth(DIFF_LINES - 1) {
        Some((at, _)) => diff[..=at].to_owned(),
        None => diff,
    }
}

/// What one of equipe's board tools acts on, as the person reads it: the
/// ticket's number and title, an owner, a new status.
fn board_target(name: &str, input: Option<&Value>) -> Option<String> {
    let tool = name.strip_prefix("mcp__equipe__")?;
    let input = input?;
    let text = |key: &str| input.get(key).and_then(Value::as_str).map(|t| t.lines().next().unwrap_or("").chars().take(100).collect::<String>());
    let id = input.get("id").and_then(Value::as_u64).map(|id| format!("T-{id}"));
    let parts: Vec<String> = match tool {
        "create_ticket" => [text("title"), text("owner").map(|o| format!("→ {o}"))].into_iter().flatten().collect(),
        "update_ticket" => [id, text("status"), text("owner").map(|o| format!("→ {o}")), text("title")].into_iter().flatten().collect(),
        "comment" | "submit_for_review" => [id, text("text").or_else(|| text("summary"))].into_iter().flatten().collect(),
        "block_on_person" => {
            let needs = input.get("needs").and_then(Value::as_array).map(|items| {
                items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ").chars().take(100).collect::<String>()
            });
            needs.into_iter().collect()
        }
        "hand_back" => {
            let tickets = input.get("tickets").and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_u64).map(|n| format!("T-{n}")).collect::<Vec<_>>().join(", "));
            [text("reason"), tickets.filter(|t| !t.is_empty()), text("note")].into_iter().flatten().collect()
        }
        "propose_team_change" => [text("change"), text("name").or_else(|| text("role"))].into_iter().flatten().collect(),
        "propose_routine" => [text("title"), text("every")].into_iter().flatten().collect(),
        "propose_signal" | "signals" => [text("name"), text("project")].into_iter().flatten().collect(),
        "metrics" => [text("metric"), text("project")].into_iter().flatten().collect(),
        "propose_accept" => {
            let tickets = input.get("tickets").and_then(Value::as_array).map(|items| {
                items.iter().filter_map(|v| v.as_u64().map(|n| format!("T-{n}")).or_else(|| v.as_str().map(str::to_owned))).collect::<Vec<_>>().join(", ")
            });
            let all = input.get("all").and_then(Value::as_bool).unwrap_or(false).then(|| "all".to_owned());
            [text("verdict"), tickets.filter(|t| !t.is_empty()).or(all)].into_iter().flatten().collect()
        }
        _ => Vec::new(),
    };
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn message_text(event: &Value) -> String {
    event
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect()
}

/// `subagents` is what the turn's subagents used (see `TurnCollector::subagent_use`).
fn result_from(event: &Value, streamed: &str, last_message: &str, subagents: [u64; 5]) -> Result<TurnResult> {
    let text = event.get("result").and_then(Value::as_str).unwrap_or("");
    let subtype = event.get("subtype").and_then(Value::as_str).unwrap_or("success");
    // Failures inside the run, such as a missing login, arrive as an error result.
    if event.get("is_error").and_then(Value::as_bool).unwrap_or(false) || subtype.starts_with("error") {
        // An error result without words may still list what went wrong.
        let listed: Vec<&str> = event.get("errors").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|e| !e.trim().is_empty()).collect();
        let message = match (text.is_empty(), listed.is_empty()) {
            (false, _) => text.to_owned(),
            (true, false) => format!("Claude Code reported {subtype}: {}", listed.join(" · ")),
            (true, true) => format!("Claude Code reported {subtype}"),
        };
        return Err(Error::Backend { message, code: Some(subtype.to_owned()) });
    }
    let text = [text, last_message, streamed]
        .into_iter()
        .find(|t| !t.is_empty())
        .unwrap_or("")
        .to_owned();
    let usage = event.get("usage").and_then(|u| {
        let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64);
        let models = event.get("modelUsage").and_then(Value::as_object);
        // The turn's own `usage` is the member's alone, and the turn's: what
        // the plan counts adds the subagents' requests, heard as they came.
        // `modelUsage` is no help: on a resumed session it is the whole
        // session's so far, every turn before this one in it.
        let add = |own: Option<u64>, extra: u64| (own.is_some() || extra > 0).then_some(own.unwrap_or(0) + extra);
        let input_tokens = add(n(u, "input_tokens"), subagents[0]);
        let output_tokens = add(n(u, "output_tokens"), subagents[1]);
        let read = add(n(u, "cache_read_input_tokens"), subagents[2]);
        let write = add(n(u, "cache_creation_input_tokens"), subagents[3]);
        let long = u.get("cache_creation").and_then(|c| n(c, "ephemeral_1h_input_tokens")).map(|t| t + subagents[4]).filter(|t| *t > 0).map(|t| t.min(write.unwrap_or(0)));
        let cache = read.unwrap_or(0) + write.unwrap_or(0);
        // The window of the model that did the work (the first listed).
        let context_window = models.and_then(|models| models.values().find_map(|m| m.get("contextWindow").and_then(Value::as_u64)));
        (input_tokens.is_some() || output_tokens.is_some()).then_some(TurnUsage {
            input_tokens,
            output_tokens,
            cache_tokens: (cache > 0).then_some(cache),
            cache_read_tokens: read.filter(|t| *t > 0),
            cache_write_tokens: write.filter(|t| *t > 0),
            cache_write_long_tokens: long,
            calls: None,
            context_tokens: None,
            context_window,
        })
    });
    Ok(TurnResult {
        text,
        status: "completed".into(),
        usage,
    })
}

/// How long a turn that is over by its stream ([`TurnCollector::settled`])
/// may stay quiet before it is ended here: Claude Code ends a turn by itself
/// in moments once its answer is in.
pub const SETTLE_AFTER: std::time::Duration = std::time::Duration::from_secs(90);
/// A settled turn kept for its background commands is looked at again this often.
const SETTLE_RECHECK: std::time::Duration = std::time::Duration::from_secs(30);
/// How long Claude Code has to exit once its input ended, before it is stopped.
const EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// What the caller has a say in while a turn runs ([`run_turn_with`]).
#[derive(Default)]
pub struct Controls {
    /// What the person says meanwhile, read at the turn's next step.
    pub steering: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    /// Set by the caller once the turn's work is over by its own account (a
    /// ticket handed in, say): a turn whose `result` came then isn't kept
    /// for the commands it left running in the background.
    pub work_over: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// A word here ends the turn now, as far as it went — its conversation
    /// kept to resume, as when it settles: for a turn that went silent.
    pub wind_down: Option<tokio::sync::oneshot::Receiver<()>>,
    /// [`SETTLE_AFTER`], unless set (tests).
    pub settle_after: Option<std::time::Duration>,
}

/// Whether a turn quiet past its settle time ends now: one with its final
/// message but no `result` does, and one with its `result` whose process
/// runs on for no background command of its own; one kept for its
/// background commands ends once the caller says its work is over.
fn ends_settled(settled: Option<Settled>, background: bool, work_over: bool) -> bool {
    match settled {
        Some(Settled::Answered) => true,
        Some(Settled::Result) => !background || work_over,
        None => false,
    }
}

/// Run one headless turn through the user's Claude Code, reporting activity as it happens.
pub async fn run_turn(
    binary: &str,
    cwd: &Path,
    request: TurnRequest<'_>,
    steering: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    on_activity: impl FnMut(Activity),
) -> Result<Turn> {
    run_turn_with(binary, cwd, request, Controls { steering, ..Controls::default() }, on_activity).await
}

/// The other spelling of each folder the turn works in, when a link sits on its
/// path: Claude Code keeps its working directory as the real path, but the
/// prompt names files as equipe spells them — on a hosted team's machine
/// `~/.equipe` links onto the volume — and a read-only turn (`dontAsk`) refuses
/// any file outside its folders as spelled. So the working directory goes in as
/// given too, and each added directory as its real path too.
fn link_spellings(cwd: &Path, add_dirs: &[std::path::PathBuf]) -> Vec<String> {
    let mut extra = Vec::new();
    let mut push = |dir: &Path| extra.extend(["--add-dir".to_owned(), dir.to_string_lossy().into_owned()]);
    if cwd.canonicalize().is_ok_and(|real| real != cwd) {
        push(cwd);
    }
    for dir in add_dirs {
        if let Some(real) = dir.canonicalize().ok().filter(|real| real != dir) {
            push(&real);
        }
    }
    extra
}

/// [`run_turn`], with [`Controls`] beyond it.
///
/// A turn that is over by its stream but whose process doesn't end it —
/// Claude Code keeps running while a command it started in the background
/// does, and a dev server never ends — is ended here once it has been quiet
/// for [`SETTLE_AFTER`] ([`ends_settled`]): its input closed, the process
/// stopped if it doesn't exit, and the turn kept as completed, its
/// conversation resumable as ever.
pub async fn run_turn_with(binary: &str, cwd: &Path, request: TurnRequest<'_>, controls: Controls, mut on_activity: impl FnMut(Activity)) -> Result<Turn> {
    let Controls { mut steering, work_over, mut wind_down, settle_after } = controls;
    let settle_after = settle_after.unwrap_or(SETTLE_AFTER);
    let mut command = crate::tools_path::command(binary);
    // A directory added for reading brings its own CLAUDE.md, so the project's
    // conventions are known from wherever the turn runs.
    if !request.add_dirs.is_empty() {
        command.env("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", "1");
    }
    command.envs(request.env.iter().map(|(k, v)| (k, v)));
    let mut child = command
        .args(turn_args(&request))
        .args(link_spellings(cwd, request.add_dirs))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => Error::Login(format!(
                "Claude Code (`{binary}`) is not installed or not on PATH. Install it, then run `claude auth login`."
            )),
            _ => err.into(),
        })?;

    if let Some(pid) = child.id() {
        on_activity(Activity::Engine { pid });
    }
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let stderr_task = tokio::spawn(async move {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text).await;
        text
    });

    // The turn's first message; Claude Code reads more until its input ends,
    // which is once the turn has its result and no subagent or background
    // command is still out.
    let mut stdin = child.stdin.take();
    if let Some(input) = &mut stdin {
        let _ = input.write_all(user_message(request.prompt).as_bytes()).await;
    }
    let mut collector = TurnCollector::new();
    let mut stray = Vec::new();
    let mut lines = BufReader::new(stdout).lines();
    // When Claude Code last said anything (or was told something), and when a
    // settled turn kept for its background commands is looked at next.
    let mut heard = tokio::time::Instant::now();
    let mut look_again: Option<tokio::time::Instant> = None;
    let mut settled_why: Option<String> = None;
    loop {
        let steer = async {
            match (&mut steering, stdin.is_some()) {
                (Some(rx), true) => rx.recv().await,
                _ => std::future::pending().await,
            }
        };
        let look_at = collector.settled().map(|_| (heard + settle_after).max(look_again.unwrap_or(heard)));
        let quiet = async {
            match look_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let told_to_end = async {
            match &mut wind_down {
                Some(rx) => rx.await.is_ok(),
                None => std::future::pending().await,
            }
        };
        let line = tokio::select! {
            line = lines.next_line() => line?,
            text = steer => {
                match (text, &mut stdin) {
                    (Some(text), Some(input)) => {
                        let _ = input.write_all(user_message(&text).as_bytes()).await;
                        heard = tokio::time::Instant::now();
                        look_again = None;
                    }
                    // Nobody will steer any more.
                    _ => steering = None,
                }
                continue;
            }
            () = quiet => {
                let settled = collector.settled();
                let over = work_over.as_ref().is_some_and(|w| w.load(std::sync::atomic::Ordering::Relaxed));
                if !ends_settled(settled, collector.background_running(), over) {
                    look_again = Some(tokio::time::Instant::now() + SETTLE_RECHECK);
                    continue;
                }
                let secs = settle_after.as_secs();
                let why = match settled {
                    Some(Settled::Answered) => format!("its final message came, but no result in {secs}s"),
                    _ if collector.background_running() => format!("its work was over and it stayed {secs}s on commands it left running in the background"),
                    _ => format!("its result came, but Claude Code didn't exit in {secs}s"),
                };
                collector.end_here("completed");
                // Its input ends; what doesn't exit then is stopped. Nothing more is
                // read: a command left running may hold the output open.
                drop(stdin.take());
                if tokio::time::timeout(EXIT_WAIT, child.wait()).await.is_err() {
                    let _ = child.kill().await;
                }
                settled_why = Some(why);
                break;
            }
            told = told_to_end => {
                // The sender gone is no word: nobody will tell any more.
                if !told {
                    wind_down = None;
                    continue;
                }
                collector.end_here(if collector.settled().is_some() { "completed" } else { "incomplete" });
                drop(stdin.take());
                if tokio::time::timeout(EXIT_WAIT, child.wait()).await.is_err() {
                    let _ = child.kill().await;
                }
                stderr_task.abort();
                return collector.finish("");
            }
        };
        let Some(line) = line else { break };
        heard = tokio::time::Instant::now();
        look_again = None;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(event) => {
                collector.on_event(&event).into_iter().for_each(&mut on_activity);
                // Done: its input ends, and so does Claude Code — unless a subagent
                // or a command runs on in the background. Claude Code is still there
                // then, waiting for it, and reads what the person says meanwhile.
                if event.get("type").and_then(Value::as_str) == Some("result") && collector.subagents.is_empty() && collector.background.is_empty() {
                    stdin = None;
                }
            }
            // Keep the first few non-JSON lines for the error message.
            Err(_) if stray.len() < 5 => stray.push(line.to_owned()),
            Err(_) => {}
        }
    }

    // Ended here, settled: completed, its conversation kept to resume.
    if let Some(why) = settled_why {
        stderr_task.abort();
        on_activity(Activity::Settled(why));
        return collector.finish("");
    }
    let status = child.wait().await?;
    let stderr = stderr_task.await.unwrap_or_default();
    let mut diagnostics: Vec<String> = stray;
    if !stderr.trim().is_empty() {
        diagnostics.push(stderr.trim().chars().take(400).collect());
    }
    if !status.success() {
        diagnostics.push(format!("exit status {status}"));
    }
    collector.finish(&diagnostics.join(" · "))
}

/// One of the turn's messages, as Claude Code's `stream-json` input takes it.
fn user_message(text: &str) -> String {
    format!("{}\n", serde_json::json!({ "type": "user", "message": { "role": "user", "content": text } }))
}

/// How the person's next message is guessed: from the conversation's last
/// exchanges alone, by the small model, with no tools, no MCP servers and
/// nothing kept — a few hundred tokens, never the member's own conversation.
const SUGGEST_SYSTEM: &str = "You guess what a person will type next to a member of their software \
team, from the end of their conversation. Reply with only that message, as the person would type it: one short \
line, in the language the person writes in, without quotes. Prefer what moves the work forward — a yes to an \
offer, the obvious next step, a check of what was just done. If nothing is likely, reply with nothing.";

/// Arguments for guessing the person's next message.
pub fn suggest_args(conversation: &str) -> Vec<String> {
    let prompt = format!("{conversation}\n\nThe person's next message:");
    [
        "-p",
        &prompt,
        "--model",
        "haiku",
        "--output-format",
        "json",
        "--tools",
        "",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--system-prompt",
        SUGGEST_SYSTEM,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .chain(without_host_setup_args())
    .collect()
}

/// The guess in Claude Code's JSON result, cleaned to one line; `None` when
/// there is no guess worth showing.
pub fn parse_suggestion(json: &str) -> Option<String> {
    let value: Value = serde_json::from_str(json.trim()).ok()?;
    if value.get("is_error").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let text = value.get("result")?.as_str()?;
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line.trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '`')).trim();
    (!line.is_empty() && line.chars().count() <= 200).then(|| line.to_owned())
}

/// Guess the person's next message from `conversation` with their own Claude
/// Code, in `cwd`. Any failure is no guess.
pub async fn suggest(binary: &str, cwd: &Path, conversation: &str) -> Option<String> {
    let output = crate::tools_path::command(binary)
        .args(suggest_args(conversation))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), output).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    parse_suggestion(&String::from_utf8_lossy(&output.stdout))
}

/// What the plan read asks of Claude Code: as little as a turn can be.
const PLAN_READ_PROMPT: &str = "Reply with the single word: ok";

/// Arguments for reading the Claude plan's usage: one tiny turn of the small
/// model, with no tools, no MCP servers and nothing kept. Claude Code tells
/// the plan's windows (`rate_limit_event`) as its request comes back.
pub fn plan_read_args() -> Vec<String> {
    [
        "-p",
        PLAN_READ_PROMPT,
        "--model",
        "haiku",
        "--output-format",
        "stream-json",
        "--verbose",
        "--tools",
        "",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--system-prompt",
        PLAN_READ_PROMPT,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

/// The plan's windows in a turn's stream-json output, the last told.
pub fn parse_plan(output: &str) -> Option<Activity> {
    let mut collector = TurnCollector::new();
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .flat_map(|event| collector.on_event(&event))
        .filter(|a| matches!(a, Activity::Plan { .. }))
        .last()
}

/// Read the Claude plan's usage with the person's own Claude Code, in `cwd`:
/// for when no member's turn has told it lately. A few tokens of the small
/// model; any failure is no reading.
pub async fn read_plan(binary: &str, cwd: &Path) -> Option<Activity> {
    let output = crate::tools_path::command(binary)
        .args(plan_read_args())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), output).await.ok()?.ok()?;
    parse_plan(&String::from_utf8_lossy(&output.stdout))
}

/// Name one conversation without touching its real thread or tools. The core
/// validates and bounds the returned text before it becomes permanent.
pub async fn conversation_title(binary: &str, cwd: &Path, prompt: &str) -> Option<String> {
    let args: Vec<String> = ["-p", prompt, "--model", "haiku", "--output-format", "json", "--tools", "", "--strict-mcp-config", "--no-session-persistence"]
        .iter()
        .map(|s| (*s).to_owned())
        .chain(without_host_setup_args())
        .collect();
    let output = tokio::process::Command::new(binary)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), output).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    let value: Value = serde_json::from_slice(&output.stdout).ok()?;
    (value.get("is_error").and_then(Value::as_bool) != Some(true)).then(|| value.get("result").and_then(Value::as_str).map(str::to_owned)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn collect(events: &[Value]) -> (Vec<String>, Result<TurnResult>) {
        let mut collector = TurnCollector::new();
        let deltas = events
            .iter()
            .flat_map(|e| collector.on_event(e))
            .filter_map(|a| match a {
                Activity::Text(t) => Some(t),
                _ => None,
            })
            .collect();
        (deltas, collector.finish("").map(|turn| turn.result))
    }

    fn done_of(activities: Vec<Activity>) -> Vec<ToolDone> {
        activities
            .into_iter()
            .filter_map(|a| match a {
                Activity::ToolDone(d) => Some(d),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_tool_answer_says_how_it_ended_and_a_command_its_exit_code() {
        let mut collector = TurnCollector::new();
        collector.on_event(&json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "cargo test" } },
            { "type": "tool_use", "id": "t2", "name": "Read", "input": { "file_path": "/r/a.rs" } },
        ] } }));
        let done = done_of(collector.on_event(&json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "t2", "content": "1→fn main() {}" },
            { "type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "Exit code 101\nerror: test failed\nfailures: 1" },
        ] } })));
        assert_eq!(done.len(), 2);
        assert_eq!((done[0].name.as_str(), done[0].ok, done[0].output.as_str()), ("Read", true, ""), "a read's file isn't carried");
        assert_eq!((done[1].name.as_str(), done[1].target.as_deref()), ("Bash", Some("cargo test")));
        assert_eq!((done[1].ok, done[1].exit), (false, Some(101)));
        assert_eq!(done[1].output, "error: test failed\nfailures: 1");
        assert!(done_of(collector.on_event(&json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "t1", "content": "again" }] } }))).is_empty(), "once");
    }

    #[test]
    fn an_edit_comes_back_with_its_change() {
        let mut collector = TurnCollector::new();
        collector.on_event(&json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "id": "e1", "name": "Edit", "input": { "file_path": "/r/a.rs", "old_string": "let a = 1;\nlet b = 2;", "new_string": "let a = 1;\nlet b = 3;\nlet c = 4;" } },
            { "type": "tool_use", "id": "e2", "name": "Edit", "input": { "file_path": "/r/b.rs", "old_string": "x", "new_string": "y" } },
        ] } }));
        let done = done_of(collector.on_event(&json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "e1", "content": "The file /r/a.rs has been updated." }] } })));
        let diff = done[0].diff.as_deref().unwrap();
        assert!(diff.starts_with("diff --git a//r/a.rs b//r/a.rs\n"), "{diff}");
        assert!(diff.contains("-let b = 2;\n+let b = 3;\n+let c = 4;\n") && diff.contains(" let a = 1;\n"), "{diff}");
        assert_eq!(done[0].output, "");
        // Claude Code's own patch wins: it knows the file's line numbers.
        let done = done_of(collector.on_event(&json!({ "type": "user",
            "tool_use_result": { "structuredPatch": [{ "oldStart": 40, "oldLines": 1, "newStart": 40, "newLines": 1, "lines": ["-x", "+y"] }] },
            "message": { "content": [{ "type": "tool_result", "tool_use_id": "e2", "content": "ok" }] } })));
        assert_eq!(done[0].diff.as_deref(), Some("diff --git a//r/b.rs b//r/b.rs\n--- a//r/b.rs\n+++ b//r/b.rs\n@@ -40,1 +40,1 @@\n-x\n+y\n"));
    }

    #[test]
    fn the_platforms_evidence_answers_are_kept_whole_and_other_tools_answers_are_not() {
        let mut collector = TurnCollector::new();
        let answer = r#"{"url":"https://x.equipe.page","live_check":{"ok":true},"qa":{"ok":true,"live":true,"checks":[]}}"#;
        let kept = ["deploy_site", "qa_check", "promote_version", "deploy_main"];
        let dropped = ["mcp__equipe-platform__query_database", "mcp__equipe-platform__admin_sign_in", "mcp__equipe__board"];
        let names: Vec<String> = kept.iter().map(|t| format!("mcp__equipe-platform__{t}")).chain(dropped.iter().map(|t| (*t).to_owned())).collect();
        let uses: Vec<Value> = names.iter().enumerate().map(|(n, name)| json!({ "type": "tool_use", "id": format!("t{n}"), "name": name, "input": {} })).collect();
        collector.on_event(&json!({ "type": "assistant", "message": { "content": uses } }));
        let results: Vec<Value> = (0..names.len())
            .map(|n| json!({ "type": "tool_result", "tool_use_id": format!("t{n}"), "content": [{ "type": "text", "text": answer }] }))
            .collect();
        let done = done_of(collector.on_event(&json!({ "type": "user", "message": { "content": results } })));
        assert_eq!(done.len(), names.len());
        for d in &done[..kept.len()] {
            assert_eq!((d.ok, d.output.as_str()), (true, answer), "{}: equipe reads it as evidence", d.name);
        }
        for d in &done[kept.len()..] {
            assert_eq!((d.ok, d.output.as_str()), (true, ""), "{}: nothing reads it, the screens don't carry it", d.name);
        }
    }

    #[test]
    fn reasoning_streams_apart_from_the_answer() {
        let mut collector = TurnCollector::new();
        let thought = json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "hm" } } });
        assert_eq!(collector.on_event(&thought), vec![Activity::Thinking("hm".into())]);
        assert_eq!(collector.on_event(&text_delta("ok")), vec![Activity::Text("ok".into())]);
    }

    fn text_delta(text: &str) -> Value {
        json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": text } } })
    }

    fn success(result: &str) -> Value {
        json!({ "type": "result", "subtype": "success", "is_error": false, "result": result,
                "usage": { "input_tokens": 10, "output_tokens": 2 } })
    }

    // ── auth status ──

    #[test]
    fn parses_a_subscription_login_with_its_email_and_ignores_the_rest() {
        let status = parse_auth_status(
            r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty",
                "email":"someone@example.com","orgId":"o","subscriptionType":"max"}"#,
        )
        .unwrap();
        assert!(status.uses_subscription());
        assert_eq!(status.subscription_type.as_deref(), Some("max"));
        // The account's email shows on its card, as Codex's does; the organisation isn't kept.
        assert_eq!(status.email.as_deref(), Some("someone@example.com"));
    }

    #[test]
    fn an_api_key_login_is_not_a_subscription() {
        let status = parse_auth_status(r#"{"loggedIn":true,"authMethod":"api_key"}"#).unwrap();
        assert!(!status.uses_subscription());
    }

    #[test]
    fn a_signed_out_status_is_not_a_subscription() {
        let status = parse_auth_status(r#"{"loggedIn":false}"#).unwrap();
        assert!(!status.logged_in);
        assert!(!status.uses_subscription());
    }

    #[test]
    fn unexpected_status_output_is_an_error() {
        assert!(parse_auth_status("Logged in as …").is_err());
    }

    // ── arguments ──

    #[test]
    fn runs_headless_with_streaming_json_and_no_edits() {
        let args = turn_args(&TurnRequest { prompt: "hello", ..Default::default() });
        let has = |pair: [&str; 2]| args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]);
        assert!(args.iter().any(|a| a == "-p"));
        assert!(!args.iter().any(|a| a == "hello"), "the prompt goes in on stdin, where steering follows it");
        assert!(has(["--input-format", "stream-json"]));
        assert!(args.iter().any(|a| a == "--replay-user-messages"), "each message echoed as it is read");
        assert!(has(["--output-format", "stream-json"]));
        assert!(has(["--permission-mode", "dontAsk"]));
        assert!(args.iter().any(|a| a == "--verbose"));
        assert!(args.iter().any(|a| a == "--include-partial-messages"));
        assert!(!args.iter().any(|a| a == "--model"));
    }

    #[test]
    fn a_members_skills_load_as_a_plugin_from_each_folder_given() {
        let dirs = [std::path::PathBuf::from("/h/skills/1.0/pm-1"), std::path::PathBuf::from("/h/more")];
        let args = turn_args(&TurnRequest { prompt: "x", plugin_dirs: &dirs, ..Default::default() });
        let given: Vec<&str> = args.windows(2).filter(|w| w[0] == "--plugin-dir").map(|w| w[1].as_str()).collect();
        assert_eq!(given, ["/h/skills/1.0/pm-1", "/h/more"]);
        assert!(!turn_args(&TurnRequest { prompt: "x", ..Default::default() }).iter().any(|a| a == "--plugin-dir"));
    }

    #[test]
    fn never_uses_bare_mode_which_skips_the_subscription_login() {
        for access in [Access::ReadOnly, Access::EditFiles] {
            assert!(!turn_args(&TurnRequest { prompt: "x", model: Some("opus"), access, ..Default::default() }).iter().any(|a| a == "--bare"));
        }
    }

    #[test]
    fn edit_access_lets_claude_write_files_without_asking() {
        let args = turn_args(&TurnRequest { prompt: "x", access: Access::EditFiles, ..Default::default() });
        assert!(args.windows(2).any(|w| w[0] == "--permission-mode" && w[1] == "acceptEdits"));
        assert!(!args.iter().any(|a| a == "bypassPermissions" || a == "--dangerously-skip-permissions"));
    }

    #[test]
    fn a_sandbox_fences_commands_in_and_questions_go_to_the_prompt_tool() {
        let domains = ["registry.npmjs.org".to_owned()];
        let ask = ["Bash(git push:*)".to_owned()];
        let blocked = ["Bash(sudo:*)".to_owned()];
        let args = turn_args(&TurnRequest {
            prompt: "x",
            access: Access::EditFiles,
            memory: Some(Path::new("/m")),
            sandbox: Some(Sandbox { allowed_domains: &domains, ask: &ask, deny_read: &["/h/browser".to_owned()], deny_write: &["/code/api".to_owned()], allow_write: &["/h/cache".to_owned()] }),
            prompt_tool: Some("mcp__equipe__approve"),
            disallowed_tools: &blocked,
            ..Default::default()
        });
        let at = args.iter().position(|a| a == "--settings").unwrap();
        let settings: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(settings["autoMemoryDirectory"], "/m", "one settings object carries both");
        assert_eq!(settings["sandbox"]["enabled"], true);
        assert_eq!(settings["sandbox"]["allowUnsandboxedCommands"], true, "leaving the fence asks, never happens silently");
        assert_eq!(settings["sandbox"]["network"]["allowedDomains"], json!(["registry.npmjs.org"]));
        assert_eq!(settings["sandbox"]["network"]["allowLocalBinding"], true, "a local preview server stays in the sandbox");
        assert_eq!(settings["sandbox"]["filesystem"]["denyRead"], json!(["/h/browser"]), "the person's sign-ins stay unread");
        assert_eq!(settings["sandbox"]["filesystem"]["denyWrite"], json!(["/code/api"]), "what is only read stays unwritten");
        assert_eq!(settings["permissions"]["ask"], json!(["Bash(git push:*)"]));
        assert!(args.windows(2).any(|w| w[0] == "--permission-prompts" && w[1] == "host"));
        assert!(args.windows(2).any(|w| w[0] == "--permission-prompt-tool" && w[1] == "mcp__equipe__approve"));
        assert!(args.windows(2).any(|w| w[0] == "--disallowedTools" && w[1] == "Bash(sudo:*)"));
    }

    #[test]
    fn each_access_maps_to_a_permission_mode() {
        for (access, mode) in [(Access::ReadOnly, "dontAsk"), (Access::Ask, "manual"), (Access::Full, "bypassPermissions")] {
            let args = turn_args(&TurnRequest { prompt: "x", access, ..Default::default() });
            assert!(args.windows(2).any(|w| w[0] == "--permission-mode" && w[1] == mode), "{mode}");
        }
    }

    #[test]
    fn board_tools_name_the_ticket() {
        let target = |name: &str, input: Value| board_target(name, Some(&input));
        assert_eq!(
            target("mcp__equipe__create_ticket", json!({ "title": "다국어 구조", "owner": "frontend", "body": "…" })).as_deref(),
            Some("다국어 구조 · → frontend")
        );
        assert_eq!(target("mcp__equipe__update_ticket", json!({ "id": 4, "status": "cancelled" })).as_deref(), Some("T-4 · cancelled"));
        assert_eq!(target("mcp__equipe__comment", json!({ "id": 2, "text": "done\nmore" })).as_deref(), Some("T-2 · done"));
        assert_eq!(
            target("mcp__equipe__block_on_person", json!({ "needs": ["GitHub token", "PostHog secrets"] })).as_deref(),
            Some("GitHub token, PostHog secrets")
        );
        assert_eq!(target("mcp__equipe__board", json!({})), None);
        assert_eq!(target("Read", json!({ "file_path": "/a" })), None);
    }

    #[test]
    fn reports_tool_use_with_its_target() {
        let mut collector = TurnCollector::new();
        let activity = collector.on_event(&json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "name": "Read", "input": { "file_path": "/repo/README.md" } },
            { "type": "tool_use", "name": "Bash", "input": { "command": "ls -la\necho hi" } },
            { "type": "tool_use", "name": "TodoWrite", "input": { "todos": [] } },
        ]}}));
        assert_eq!(activity, vec![
            Activity::Tool { name: "Read".into(), target: Some("/repo/README.md".into()), label: None, background: false },
            Activity::Tool { name: "Bash".into(), target: Some("ls -la".into()), label: None, background: false },
            Activity::Tool { name: "TodoWrite".into(), target: None, label: None, background: false },
        ]);
    }

    #[test]
    fn a_todo_list_carries_every_step_beside_its_line() {
        let mut collector = TurnCollector::new();
        let activity = collector.on_event(&json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "id": "t1", "name": "TodoWrite", "input": { "todos": [
                { "content": "Read the code", "status": "completed", "activeForm": "Reading the code" },
                { "content": "Write the test", "status": "in_progress", "activeForm": "Writing the test" },
                { "content": "Fix it", "status": "pending" },
                { "content": "  ", "status": "pending", "activeForm": "" },
            ] } },
        ]}}));
        assert_eq!(activity, vec![
            Activity::Tool { name: "TodoWrite".into(), target: None, label: None, background: false },
            Activity::PlanSteps(vec![
                PlanStep { text: "Read the code".into(), state: StepState::Done },
                PlanStep { text: "Writing the test".into(), state: StepState::Active },
                PlanStep { text: "Fix it".into(), state: StepState::Pending },
            ]),
        ]);
        assert_eq!(todo_steps(Some(&json!({ "todos": [] }))), None, "an empty list shows no plan");
        assert_eq!(todo_steps(None), None);
    }

    #[test]
    fn a_command_reads_as_its_description_and_one_in_the_background_runs_until_its_task_ends() {
        let mut collector = TurnCollector::new();
        let started = collector.on_event(&json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": { "command": "cargo test -p equipe-desktop", "description": "Run the desktop tests" } },
            { "type": "tool_use", "id": "toolu_2", "name": "Bash", "input": { "command": "until git log -1 | grep -q x; do sleep 30; done", "description": "Watch for a new commit or deployment", "run_in_background": true } },
            { "type": "tool_use", "id": "toolu_3", "name": "Read", "input": { "file_path": "/w/a.rs", "description": "not a command's" } },
        ]}}));
        assert_eq!(started, vec![
            Activity::Tool { name: "Bash".into(), target: Some("cargo test -p equipe-desktop".into()), label: Some("Run the desktop tests".into()), background: false },
            Activity::Tool { name: "Bash".into(), target: Some("until git log -1 | grep -q x; do sleep 30; done".into()), label: Some("Watch for a new commit or deployment".into()), background: true },
            Activity::Tool { name: "Read".into(), target: Some("/w/a.rs".into()), label: None, background: false },
        ]);
        // The one in the background answers at once: not done yet.
        let answered = collector.on_event(&json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "toolu_1", "content": "ok" },
            { "type": "tool_result", "tool_use_id": "toolu_2", "content": "Command running in background with ID: b1" },
        ]}}));
        let done: Vec<&str> = answered.iter().filter_map(|a| if let Activity::ToolDone(d) = a { d.target.as_deref() } else { None }).collect();
        assert_eq!(done, ["cargo test -p equipe-desktop"]);
        // Its task ends: now it is.
        let other = collector.on_event(&json!({ "type": "system", "subtype": "task_notification", "tool_use_id": "toolu_9", "status": "completed" }));
        assert!(other.is_empty(), "not one of ours");
        let ended = collector.on_event(&json!({ "type": "system", "subtype": "task_notification", "task_id": "b1", "tool_use_id": "toolu_2", "status": "completed", "summary": "New commit 6ad5f11" }));
        let [Activity::ToolDone(done)] = ended.as_slice() else { panic!("{ended:?}") };
        assert!(done.ok && done.name == "Bash" && done.output == "New commit 6ad5f11", "{done:?}");
        assert_eq!(done.target.as_deref(), Some("until git log -1 | grep -q x; do sleep 30; done"));
        let failed = {
            let mut c = TurnCollector::new();
            c.on_event(&json!({ "type": "assistant", "message": { "content": [{ "type": "tool_use", "id": "t", "name": "Bash", "input": { "command": "x", "run_in_background": true } }] }}));
            c.on_event(&json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": "t", "content": "started" }] }}));
            c.on_event(&json!({ "type": "system", "subtype": "task_notification", "tool_use_id": "t", "status": "failed" }))
        };
        assert!(matches!(failed.as_slice(), [Activity::ToolDone(d)] if !d.ok));
    }

    #[test]
    fn subagents_are_followed_from_start_to_end_apart_from_the_members_own_steps() {
        let mut collector = TurnCollector::new();
        let started = collector.on_event(&json!({ "type": "assistant", "parent_tool_use_id": null, "message": { "content": [
            { "type": "tool_use", "id": "toolu_1", "name": "Agent", "input": { "description": "Run the iOS tests", "prompt": "…", "subagent_type": "general-purpose" } },
            { "type": "tool_use", "id": "toolu_2", "name": "Task", "input": { "description": "Read the logs", "prompt": "…" } },
        ]}}));
        // The member's own step (shown in its conversation), and the subagent followed.
        assert_eq!(started, vec![
            Activity::Tool { name: "Agent".into(), target: Some("Run the iOS tests".into()), label: None, background: false },
            Activity::Tool { name: "Task".into(), target: Some("Read the logs".into()), label: None, background: false },
            Activity::SubagentStarted { id: "toolu_1".into(), what: "Run the iOS tests".into(), brief: "…".into() },
            Activity::SubagentStarted { id: "toolu_2".into(), what: "Read the logs".into(), brief: "…".into() },
        ]);
        // A subagent's own steps are its, not the member's.
        let step = collector.on_event(&json!({ "type": "assistant", "parent_tool_use_id": "toolu_1", "message": { "content": [
            { "type": "tool_use", "id": "toolu_9", "name": "Bash", "input": { "command": "xcodebuild test" } },
        ]}}));
        assert_eq!(step, vec![Activity::SubagentStep { id: "toolu_1".into(), step: "Bash xcodebuild test".into() }]);
        let text = collector.on_event(&json!({ "type": "stream_event", "parent_tool_use_id": "toolu_1",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "inside" } } }));
        assert!(text.is_empty(), "a subagent's words aren't the member's answer");
        let ended = collector.on_event(&json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "toolu_1", "content": "12 passed" },
        ]}}));
        let ended: Vec<Activity> = ended.into_iter().filter(|a| !matches!(a, Activity::ToolDone(_))).collect();
        assert_eq!(ended, vec![Activity::SubagentEnded { id: "toolu_1".into(), result: Some("12 passed".into()), failed: false }]);

        // One run in the background answers at once, and hands back later.
        let launched = collector.on_event(&json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "toolu_2", "content": [{ "type": "text", "text": "Async agent launched successfully. agentId: a1" }] },
        ]}}));
        let launched: Vec<Activity> = launched.into_iter().filter(|a| !matches!(a, Activity::ToolDone(_))).collect();
        assert!(launched.is_empty(), "still at work: {launched:?}");
        let progress = collector.on_event(&json!({ "type": "system", "subtype": "task_progress", "tool_use_id": "toolu_2", "description": "Reading build.log" }));
        assert_eq!(progress, vec![Activity::SubagentStep { id: "toolu_2".into(), step: "Reading build.log".into() }]);
        let done = collector.on_event(&json!({ "type": "system", "subtype": "task_notification", "tool_use_id": "toolu_2", "status": "completed" }));
        assert_eq!(done, vec![Activity::SubagentEnded { id: "toolu_2".into(), result: None, failed: false }]);
        assert!(collector.on_event(&json!({ "type": "system", "subtype": "task_notification", "tool_use_id": "toolu_2" })).is_empty(), "once");
    }

    #[test]
    fn a_subagents_brief_words_steps_and_result_are_kept_for_a_look_inside() {
        let mut collector = TurnCollector::new();
        let started = collector.on_event(&json!({ "type": "assistant", "parent_tool_use_id": null, "message": { "content": [
            { "type": "tool_use", "id": "toolu_1", "name": "Agent", "input": { "description": "Capture 3 landings", "prompt": "Open linear.app, vercel.com and arc.net; capture each hero." } },
        ]}}));
        assert!(started.contains(&Activity::SubagentStarted { id: "toolu_1".into(), what: "Capture 3 landings".into(), brief: "Open linear.app, vercel.com and arc.net; capture each hero.".into() }));
        // Its words and a step, as its own.
        let said = collector.on_event(&json!({ "type": "assistant", "parent_tool_use_id": "toolu_1", "message": { "content": [
            { "type": "text", "text": "Starting with linear.app." },
            { "type": "tool_use", "id": "toolu_9", "name": "Bash", "input": { "command": "ls shots" } },
        ]}}));
        assert_eq!(said, vec![
            Activity::SubagentText { id: "toolu_1".into(), text: "Starting with linear.app.".into() },
            Activity::SubagentStep { id: "toolu_1".into(), step: "Bash ls shots".into() },
        ]);
        // Its call answered: the subagent's, never the member's.
        let answered = collector.on_event(&json!({ "type": "user", "parent_tool_use_id": "toolu_1", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "toolu_9", "content": "linear.png" },
        ]}}));
        match answered.as_slice() {
            [Activity::SubagentTool { id, done }] => {
                assert_eq!((id.as_str(), done.name.as_str(), done.target.as_deref(), done.ok, done.output.as_str()), ("toolu_1", "Bash", Some("ls shots"), true, "linear.png"));
            }
            other => panic!("{other:?}"),
        }
        // It hands back: what it found, or that it failed.
        let back = collector.on_event(&json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "toolu_1", "is_error": true, "content": "couldn't reach arc.net" },
        ]}}));
        assert!(back.contains(&Activity::SubagentEnded { id: "toolu_1".into(), result: Some("couldn't reach arc.net".into()), failed: true }), "{back:?}");
    }

    #[test]
    fn a_message_sent_while_the_turn_runs_is_seen_where_it_was_read() {
        let mut collector = TurnCollector::new();
        let replay = |text: &str| json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": text } });
        assert!(collector.on_event(&replay("fix the button")).is_empty(), "the prompt itself");
        assert_eq!(collector.on_event(&replay("skip the footer")), vec![Activity::Steered("skip the footer".into())]);
        let line = user_message("a \"b\"\nc");
        assert!(line.ends_with('\n') && line.matches('\n').count() == 1, "one line: {line}");
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), json!({ "type": "user", "message": { "role": "user", "content": "a \"b\"\nc" } }));
    }

    #[test]
    fn a_guess_at_the_next_message_is_small_and_touches_nothing() {
        let args = suggest_args("[person] fix the button\n[frontend] Done. Shall I tidy the other pages too?");
        let has = |pair: [&str; 2]| args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]);
        assert!(has(["--model", "haiku"]));
        assert!(has(["--tools", ""]), "no tools at all");
        assert!(has(["--output-format", "json"]));
        assert!(args.iter().any(|a| a == "--strict-mcp-config"), "none of the person's MCP servers");
        assert!(args.iter().any(|a| a == "--no-session-persistence"), "nothing kept");
        assert!(!args.iter().any(|a| a == "--bare" || a == "--resume"), "{args:?}");
        assert!(args[1].contains("Shall I tidy"));
    }

    #[test]
    fn the_guess_is_one_clean_line_or_none() {
        let result = |text: &str| json!({"type": "result", "is_error": false, "result": text}).to_string();
        assert_eq!(parse_suggestion(&result("\"응, 다른 페이지도 정리해줘\"\n")).as_deref(), Some("응, 다른 페이지도 정리해줘"));
        assert_eq!(parse_suggestion(&result("\n  yes, go ahead\nand more")).as_deref(), Some("yes, go ahead"));
        assert_eq!(parse_suggestion(&result("   ")), None);
        assert_eq!(parse_suggestion(&result(&"x".repeat(300))), None, "a speech isn't a suggestion");
        assert_eq!(parse_suggestion(&json!({"is_error": true, "result": "Not logged in"}).to_string()), None);
        assert_eq!(parse_suggestion("not json"), None);
    }

    #[test]
    fn a_fork_continues_a_copy_of_the_conversation_with_only_the_tools_named() {
        let tools = ["Read".to_owned(), "WebSearch".to_owned()];
        let args = turn_args(&TurnRequest { prompt: "x", resume: Some("sess-1"), fork: true, tools: &tools, ..Default::default() });
        assert!(args.windows(2).any(|w| w[0] == "--resume" && w[1] == "sess-1"));
        assert!(args.iter().any(|a| a == "--fork-session"), "a new session; the original's stays as it was: {args:?}");
        assert!(args.windows(2).any(|w| w[0] == "--tools" && w[1] == "Read,WebSearch"), "no other tool exists for it: {args:?}");
        // Nothing to fork from: a fresh conversation, still with only those tools.
        let fresh = turn_args(&TurnRequest { prompt: "x", fork: true, tools: &tools, ..Default::default() });
        assert!(!fresh.iter().any(|a| a == "--fork-session" || a == "--resume"), "{fresh:?}");
        // A member's turn: its own conversation, Claude Code's whole tool set.
        let member = turn_args(&TurnRequest { prompt: "x", resume: Some("sess-1"), ..Default::default() });
        assert!(!member.iter().any(|a| a == "--fork-session" || a == "--tools"), "{member:?}");
    }

    #[test]
    fn a_skill_step_names_the_skill_it_opens() {
        assert_eq!(tool_target("Skill", Some(&json!({ "skill": "equipe:design-process" }))).as_deref(), Some("equipe:design-process"));
    }

    #[test]
    fn a_web_search_says_what_it_looked_for_and_the_pages_it_found() {
        let mut collector = TurnCollector::new();
        let started = collector.on_event(&json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "id": "w1", "name": "WebSearch", "input": { "query": "rust 2027 edition" } },
            { "type": "tool_use", "id": "w2", "name": "WebSearch", "input": { "query": "gpui text selection" } },
        ] } }));
        assert_eq!(started[0], Activity::Tool { name: "WebSearch".into(), target: Some("rust 2027 edition".into()), label: None, background: false });
        // The pages, from Claude Code's structured answer…
        let done = done_of(collector.on_event(&json!({ "type": "user",
            "tool_use_result": { "query": "rust 2027 edition", "results": [
                { "tool_use_id": "srv1", "content": [{ "title": "Rust Blog", "url": "https://blog.rust-lang.org/x" }, { "title": "The [edition] guide", "url": "https://doc.rust-lang.org/edition-guide/" }] },
                "A summary the model reads." ] },
            "message": { "content": [{ "type": "tool_result", "tool_use_id": "w1", "content": "Web search results for query: \"rust 2027 edition\"\n\nLinks: [...]" }] } })));
        assert_eq!(done[0].output, "- [Rust Blog](https://blog.rust-lang.org/x)\n- [The edition guide](https://doc.rust-lang.org/edition-guide/)");
        // …or from its words, when that is all there is.
        let done = done_of(collector.on_event(&json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": "w2",
            "content": "Web search results for query: \"gpui text selection\"\n\nLinks: [{\"title\":\"gpui docs\",\"url\":\"https://gpui.rs\"}]\n\nMore words." }] } })));
        assert_eq!(done[0].output, "- [gpui docs](https://gpui.rs)");
    }

    #[test]
    fn resumes_an_earlier_conversation() {
        let args = turn_args(&TurnRequest { prompt: "x", resume: Some("sess-1"), ..Default::default() });
        assert!(args.windows(2).any(|w| w[0] == "--resume" && w[1] == "sess-1"));
        assert!(!turn_args(&TurnRequest { prompt: "x", ..Default::default() }).iter().any(|a| a == "--resume"));
    }

    #[test]
    fn remembers_the_session_id_and_reports_the_model() {
        let mut collector = TurnCollector::new();
        let activity = collector.on_event(&json!({
            "type": "system", "subtype": "init", "model": "claude-haiku-4-5", "session_id": "sess-9"
        }));
        assert_eq!(activity, vec![Activity::Model("claude-haiku-4-5".into())]);
        let _ = collector.on_event(&success("ok"));
        assert_eq!(collector.finish("").unwrap().session_id.as_deref(), Some("sess-9"));
    }

    #[test]
    fn passes_the_model_through() {
        let args = turn_args(&TurnRequest { prompt: "x", model: Some("opus"), ..Default::default() });
        assert!(args.windows(2).any(|w| w[0] == "--model" && w[1] == "opus"));
    }

    #[test]
    fn passes_the_effort_through_only_when_set() {
        let args = turn_args(&TurnRequest { prompt: "x", effort: Some("xhigh"), ..Default::default() });
        assert!(args.windows(2).any(|w| w[0] == "--effort" && w[1] == "xhigh"));
        assert!(!turn_args(&TurnRequest { prompt: "x", ..Default::default() }).iter().any(|a| a == "--effort"));
        // Claude Code's own compaction window, only when asked for, within what it takes (100k to 1M).
        let at = |tokens| turn_args(&TurnRequest { prompt: "x", compact_at: tokens, ..Default::default() });
        assert!(!at(None).iter().any(|a| a == "--autocompact"));
        assert!(at(Some(300_000)).windows(2).any(|w| w[0] == "--autocompact" && w[1] == "300000"));
        assert!(at(Some(5)).windows(2).any(|w| w[0] == "--autocompact" && w[1] == "100000"));
        assert!(at(Some(9_000_000)).windows(2).any(|w| w[0] == "--autocompact" && w[1] == "1000000"));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_reached_through_a_link_is_readable_as_either_spelling() {
        let root = std::env::temp_dir().join(format!("equipe-link-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let real = root.canonicalize().unwrap();
        std::fs::create_dir_all(real.join("data/qa")).unwrap();
        std::fs::create_dir_all(real.join("data/api")).unwrap();
        std::os::unix::fs::symlink(real.join("data"), real.join("home")).unwrap();
        // The working directory as equipe spells it: Claude Code sees the real path, so the spelled one is added.
        let linked = real.join("home/qa");
        let api = real.join("home/api");
        let args = link_spellings(&linked, std::slice::from_ref(&api));
        assert_eq!(args, ["--add-dir", &linked.to_string_lossy(), "--add-dir", &real.join("data/api").to_string_lossy()]);
        // No link on the path: nothing more.
        assert!(link_spellings(&real.join("data/qa"), &[real.join("data/api")]).is_empty());
        let _ = std::fs::remove_dir_all(&real);
    }

    #[test]
    fn a_charter_is_appended_never_replacing_claude_codes_prompt() {
        let args = turn_args(&TurnRequest { prompt: "x", charter: Some("You are the PM."), ..Default::default() });
        assert!(args.windows(2).any(|w| w[0] == "--append-system-prompt" && w[1] == "You are the PM."));
        assert!(!args.iter().any(|a| a == "--system-prompt"));
    }

    #[test]
    fn a_member_keeps_its_own_memory() {
        let dir = Path::new("/home/.equipe/projects/app/members/frontend/memory");
        let args = turn_args(&TurnRequest { prompt: "x", memory: Some(dir), ..Default::default() });
        let at = args.iter().position(|a| a == "--settings").expect("settings passed");
        let settings: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(settings, json!({ "autoMemoryDirectory": dir.to_string_lossy() }));
        assert!(!turn_args(&TurnRequest { prompt: "x", ..Default::default() }).iter().any(|a| a == "--settings"));
    }

    #[test]
    fn a_member_reads_other_projects_and_uses_only_equipes_tools() {
        let dirs = [std::path::PathBuf::from("/code/api")];
        let allowed = ["mcp__equipe".to_owned()];
        let deny = ["Edit(//code/api/**)".to_owned()];
        let args = turn_args(&TurnRequest {
            prompt: "x",
            add_dirs: &dirs,
            mcp_config: Some(r#"{"mcpServers":{}}"#),
            allowed_tools: &allowed,
            deny: &deny,
            ..Default::default()
        });
        let at = args.iter().position(|a| a == "--settings").expect("settings passed");
        let settings: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(settings["permissions"]["deny"], json!(["Edit(//code/api/**)"]), "read, never written");
        assert!(args.windows(2).any(|w| w[0] == "--add-dir" && w[1] == "/code/api"));
        assert!(args.windows(2).any(|w| w[0] == "--mcp-config" && w[1] == r#"{"mcpServers":{}}"#));
        assert!(args.iter().any(|a| a == "--strict-mcp-config"), "the person's own servers stay out");
        assert!(args.windows(2).any(|w| w[0] == "--allowedTools" && w[1] == "mcp__equipe"));
        // The prompt isn't among them: it goes in on stdin.
        assert!(!args.iter().any(|a| a == "x"));
    }

    #[test]
    fn equipes_guard_is_asked_before_each_call_in_the_members_settings() {
        let hooks = json!({ "PreToolUse": [{ "matcher": "Bash|Edit", "hooks": [{ "type": "command", "command": "/opt/equipe hook --work /w" }] }] });
        let args = turn_args(&TurnRequest { prompt: "x", hooks: Some(&hooks), ..Default::default() });
        let at = args.iter().position(|a| a == "--settings").expect("settings passed");
        let settings: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(settings["hooks"], hooks);
        let none = turn_args(&TurnRequest { prompt: "x", ..Default::default() });
        assert!(!none.iter().any(|a| a == "--settings"), "no guard, no settings");
    }

    #[test]
    fn a_member_never_takes_the_host_users_own_language_style_or_claude_md() {
        // The person at the computer may have Claude Code answer them in Korean, in a style
        // of their own, with personal rules; a squad working in English must not inherit that.
        let args = turn_args(&TurnRequest { prompt: "x", charter: Some("You are the PM. Write in English."), ..Default::default() });
        let at = args.iter().position(|a| a == "--settings").expect("settings passed");
        let settings: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(settings["language"], json!(""), "an empty language drops Claude Code's \"Always respond in …\"");
        assert_eq!(settings["outputStyle"], json!("default"));
        let excluded: Vec<String> = serde_json::from_value(settings["claudeMdExcludes"].clone()).unwrap();
        let config = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|d| !d.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| ["HOME", "USERPROFILE"].iter().find_map(|k| std::env::var_os(k).filter(|h| !h.is_empty())).map(|h| std::path::PathBuf::from(h).join(".claude")));
        if let Some(config) = config {
            assert!(excluded.contains(&config.join("CLAUDE.md").to_string_lossy().into_owned()), "{excluded:?}");
            assert!(excluded.iter().all(|e| e.starts_with(&*config.to_string_lossy())), "only the personal ones, never a project's: {excluded:?}");
        }
        assert!(!args.iter().any(|a| a == "--bare" || a == "--setting-sources"), "the login and the person's other settings stay");
        // The person's own plain conversation keeps their setup.
        assert!(!turn_args(&TurnRequest { prompt: "x", ..Default::default() }).iter().any(|a| a == "--settings"));
    }

    // ── stream ──

    #[test]
    fn streams_text_deltas_and_returns_the_result() {
        let (deltas, result) = collect(&[
            json!({ "type": "system", "subtype": "init", "model": "claude-haiku-4-5" }),
            json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "hm" } } }),
            text_delta("po"),
            text_delta("ng"),
            json!({ "type": "assistant", "message": { "content": [{ "type": "text", "text": "pong" }] } }),
            success("pong"),
        ]);
        assert_eq!(deltas, ["po", "ng"]);
        let result = result.unwrap();
        assert_eq!(result.text, "pong");
        assert_eq!(result.status, "completed");
        assert_eq!(result.usage, Some(TurnUsage { input_tokens: Some(10), output_tokens: Some(2), ..Default::default() }));
    }

    #[test]
    fn a_turn_counts_its_requests_once_each_and_its_subagents_too() {
        let message = |id: &str, parent: Option<&str>, usage: Value| json!({ "type": "assistant", "parent_tool_use_id": parent, "message": { "id": id, "content": [{ "type": "text", "text": "x" }], "usage": usage } });
        let small = || json!({ "input_tokens": 1, "output_tokens": 1 });
        let result = json!({ "type": "result", "subtype": "success", "is_error": false, "result": "ok",
            "usage": { "input_tokens": 10, "output_tokens": 20, "cache_read_input_tokens": 900, "cache_creation_input_tokens": 300, "cache_creation": { "ephemeral_1h_input_tokens": 300, "ephemeral_5m_input_tokens": 0 } },
            "modelUsage": {
                "claude-opus-5-5": { "inputTokens": 10, "outputTokens": 20, "cacheReadInputTokens": 900, "cacheCreationInputTokens": 300, "contextWindow": 1000000 },
                "claude-haiku-5-5": { "inputTokens": 5, "outputTokens": 7, "cacheReadInputTokens": 100, "cacheCreationInputTokens": 0 }
            } });
        let sub = json!({ "input_tokens": 5, "output_tokens": 7, "cache_read_input_tokens": 100 });
        // A message comes once per content block; a subagent's requests count too.
        let (_, turn) = collect(&[message("m1", None, small()), message("m1", None, small()), message("m2", None, small()), message("s1", Some("toolu_1"), json!({ "input_tokens": 1 })), message("s1", Some("toolu_1"), sub), result]);
        let usage = turn.unwrap().usage.unwrap();
        assert_eq!(usage.calls, Some(3));
        assert_eq!((usage.input_tokens, usage.output_tokens), (Some(15), Some(27)), "the member's and the subagent's Haiku");
        assert_eq!((usage.cache_read_tokens, usage.cache_write_tokens, usage.cache_write_long_tokens), (Some(1000), Some(300), Some(300)));
        assert_eq!(usage.cache_tokens, Some(1300), "the sum, as before");
        assert_eq!(usage.context_window, Some(1_000_000));
    }

    #[test]
    fn a_turn_says_its_running_total_as_its_requests_come_and_a_wound_down_turn_keeps_it() {
        let message = |id: &str, parent: Option<&str>, usage: Value| json!({ "type": "assistant", "parent_tool_use_id": parent, "message": { "id": id, "content": [{ "type": "tool_use", "id": format!("t-{id}"), "name": "Bash", "input": { "command": "ls" } }], "usage": usage } });
        let mut collector = TurnCollector::new();
        let spent = |acts: Vec<Activity>| acts.into_iter().filter_map(|a| if let Activity::Spent(n) = a { Some(n) } else { None }).collect::<Vec<_>>();
        let first = json!({ "input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 200 });
        assert_eq!(spent(collector.on_event(&message("m1", None, first.clone()))), [1215]);
        assert!(spent(collector.on_event(&message("m1", None, first))).is_empty(), "the same request again: nothing new");
        let sub = json!({ "input_tokens": 3, "output_tokens": 2, "cache_read_input_tokens": 100 });
        assert_eq!(spent(collector.on_event(&message("s1", Some("toolu_1"), sub))), [1320], "a subagent's request counts");
        let second = json!({ "input_tokens": 1, "output_tokens": 9, "cache_read_input_tokens": 1300 });
        assert_eq!(spent(collector.on_event(&message("m2", None, second))), [2630]);
        // Ended before any `result` (wound down): what was heard is its usage, so the ticket's spend counts it.
        collector.end_here("incomplete");
        let usage = collector.finish("").unwrap().result.usage.expect("the requests heard");
        assert_eq!((usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.cache_write_tokens), (Some(14), Some(16), Some(2400), Some(200)));
        assert_eq!(usage.calls, Some(3));
    }

    #[test]
    fn a_resumed_session_reports_each_turns_own_usage_not_the_sessions() {
        // Claude Code restores a resumed session's `modelUsage` totals; `usage` stays the turn's.
        let turn = |own_read: u64, own_out: u64, session_read: u64, session_out: u64| {
            let result = json!({ "type": "result", "subtype": "success", "is_error": false, "result": "ok",
                "usage": { "input_tokens": 2, "output_tokens": own_out, "cache_read_input_tokens": own_read, "cache_creation_input_tokens": 100 },
                "modelUsage": { "claude-opus-5-5": { "inputTokens": 2, "outputTokens": session_out, "cacheReadInputTokens": session_read, "cacheCreationInputTokens": 300, "contextWindow": 1000000 } } });
            collect(&[result]).1.unwrap().usage.unwrap()
        };
        let turns = [turn(700_000, 4_000, 700_000, 4_000), turn(300_000, 3_000, 1_000_000, 7_000), turn(1_600_000, 6_000, 2_600_000, 13_000)];
        let read: Vec<_> = turns.iter().map(|u| u.cache_read_tokens.unwrap()).collect();
        let out: Vec<_> = turns.iter().map(|u| u.output_tokens.unwrap()).collect();
        assert_eq!(read, [700_000, 300_000, 1_600_000]);
        assert_eq!(out, [4_000, 3_000, 6_000]);
        assert_eq!(read.iter().sum::<u64>(), 2_600_000, "summed over the session: its total once");
    }

    #[test]
    fn remembers_the_model_from_init() {
        let mut collector = TurnCollector::new();
        let _ = collector.on_event(&json!({ "type": "system", "subtype": "init", "model": "claude-opus-5-5" }));
        assert_eq!(collector.model(), Some("claude-opus-5-5"));
    }

    #[test]
    fn falls_back_to_the_assistant_message_when_the_result_is_empty() {
        let (_, result) = collect(&[
            json!({ "type": "assistant", "message": { "content": [{ "type": "text", "text": "from message" }] } }),
            json!({ "type": "result", "subtype": "success", "is_error": false, "result": "" }),
        ]);
        assert_eq!(result.unwrap().text, "from message");
    }

    #[test]
    fn an_error_result_is_a_failure_with_its_reason() {
        let (_, result) = collect(&[json!({
            "type": "result", "subtype": "success", "is_error": true, "result": "Not logged in · Please run /login"
        })]);
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Not logged in"));
    }

    #[test]
    fn compacting_the_conversation_is_said_once_and_its_end_too() {
        // As Claude Code 2.1.308 printed them on an automatic compaction (2026-10-27),
        // ids cut: its status repeats while the summary streams.
        let lines = [
            r#"{"type":"system","subtype":"status","status":"compacting","compact_output_chars":0,"session_id":"s"}"#,
            r#"{"type":"system","subtype":"status","status":"compacting","compact_output_chars":812,"session_id":"s"}"#,
            r#"{"type":"system","subtype":"status","status":null,"compact_result":"success","session_id":"s"}"#,
            r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto","pre_tokens":40409,"post_tokens":7753,"duration_ms":12361},"session_id":"s"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"This session is being continued from a previous conversation"}]},"isSynthetic":true,"session_id":"s"}"#,
        ];
        let mut collector = TurnCollector::new();
        let seen: Vec<Activity> = lines.iter().flat_map(|l| collector.on_event(&serde_json::from_str(l).unwrap())).collect();
        assert_eq!(seen, vec![Activity::Compacting, Activity::Compacted]);
        // The summary it goes on from is not a message of the person's: a steer read next is still one.
        let replay = |text: &str| json!({ "type": "user", "isReplay": true, "message": { "role": "user", "content": text } });
        assert!(collector.on_event(&replay("the prompt")).is_empty());
        assert_eq!(collector.on_event(&replay("and the nav")), vec![Activity::Steered("and the nav".into())]);

        let mut collector = TurnCollector::new();
        let _ = collector.on_event(&json!({ "type": "system", "subtype": "status", "status": "compacting" }));
        let failed = collector.on_event(&json!({ "type": "system", "subtype": "status", "status": null, "compact_result": "failed", "compact_error": "Not enough messages to compact." }));
        assert_eq!(failed, vec![Activity::CompactFailed("Not enough messages to compact.".into())]);
        // Any other status says nothing.
        assert!(collector.on_event(&json!({ "type": "system", "subtype": "status", "status": "requesting" })).is_empty());
        assert!(collector.on_event(&json!({ "type": "system", "subtype": "status", "status": null })).is_empty());
    }

    #[test]
    fn an_error_subtype_is_a_failure_even_without_text() {
        let (_, result) = collect(&[json!({ "type": "result", "subtype": "error_max_turns", "is_error": false })]);
        assert!(result.unwrap_err().to_string().contains("error_max_turns"));
    }

    #[test]
    fn keeps_streamed_text_when_no_result_arrives() {
        let (_, result) = collect(&[text_delta("partial")]);
        let result = result.unwrap();
        assert_eq!(result.text, "partial");
        assert_eq!(result.status, "incomplete");
    }

    #[test]
    fn nothing_at_all_is_an_error_carrying_diagnostics() {
        let err = TurnCollector::new().finish("exit status 1").unwrap_err();
        assert!(err.to_string().contains("exit status 1"));
    }

    // ── process plumbing, against a stand-in `claude` ──

    #[cfg(unix)]
    fn fake_claude(script_body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("equipe-fake-claude-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("claude");
        // Written beside it and copied in by `cp`: this process never holds the
        // script open for writing, so a test thread forking meanwhile can't
        // leave it "busy" when it runs.
        let draft = dir.join("claude.draft");
        std::fs::write(&draft, format!("#!/bin/sh\n{script_body}\n")).unwrap();
        assert!(std::process::Command::new("cp").arg(&draft).arg(&bin).status().unwrap().success());
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        (bin, dir)
    }

    #[test]
    fn a_plan_read_is_one_tiny_turn_and_takes_the_last_windows_told() {
        let args = plan_read_args();
        for wanted in ["haiku", "stream-json", "--no-session-persistence", "--strict-mcp-config"] {
            assert!(args.iter().any(|a| a == wanted), "{wanted} in {args:?}");
        }
        assert_eq!(args.iter().position(|a| a == "--tools").map(|i| args[i + 1].as_str()), Some(""), "no tools");
        let output = [
            r#"{"type":"system","subtype":"init","session_id":"s"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"seven_day","utilization":0.33,"resetsAt":1794873600,"unifiedWindows":{"seven_day":{"utilization":0.33,"resetsAt":1794873600}}}}"#,
            "not json",
            r#"{"type":"result","subtype":"success","is_error":false,"result":"ok"}"#,
        ]
        .join("\n");
        assert_eq!(parse_plan(&output), Some(Activity::Plan { five_hour: None, seven_day: Some((0.33, 1794873600)) }));
        assert_eq!(parse_plan(r#"{"type":"result","subtype":"success","is_error":false,"result":"ok"}"#), None, "nothing told: no reading");
    }

    #[test]
    fn the_plans_windows_and_the_turns_output_are_reported() {
        let mut collector = TurnCollector::new();
        let plan = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{
            "five_hour":{"utilization":0.06,"resetsAt":1791871800},"seven_day":{"utilization":0.03,"resetsAt":1792454400}}}});
        assert_eq!(
            collector.on_event(&plan),
            vec![Activity::Plan { five_hour: Some((0.06, 1791871800)), seven_day: Some((0.03, 1792454400)) }]
        );
        // Without the internal `unifiedWindows`, the public fields: the one window it reports on.
        let public = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"seven_day","utilization":0.86,"resetsAt":1792454400}});
        assert_eq!(collector.on_event(&public), vec![Activity::Plan { five_hour: None, seven_day: Some((0.86, 1792454400)) }]);
        let model_window = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"seven_day_opus","utilization":0.5,"resetsAt":1}});
        assert!(collector.on_event(&model_window).is_empty(), "a window the plan's usage has no place for");
        let delta = |n: u64| json!({"type":"stream_event","event":{"type":"message_delta","usage":{"output_tokens":n}}});
        assert_eq!(collector.on_event(&delta(120)), vec![Activity::Output(120)]);
        assert_eq!(collector.on_event(&delta(30)), vec![Activity::Output(150)], "summed over the turn's requests");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_a_turn_through_the_binary() {
        let (bin, dir) = fake_claude(
            r#"cat <<'EOF'
{"type":"system","subtype":"init","model":"claude-haiku-4-5"}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"po"}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ng"}}}
{"type":"result","subtype":"success","is_error":false,"result":"pong","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#,
        );
        let mut seen = String::new();
        let request = TurnRequest { prompt: "ping", ..Default::default() };
        let turn = run_turn(bin.to_str().unwrap(), &dir, request, None, |a| {
            if let Activity::Text(t) = a {
                seen.push_str(&t)
            }
        })
        .await
        .unwrap();
        assert_eq!(seen, "pong");
        assert_eq!(turn.result.text, "pong");
    }

    /// The member's final message, `end_turn` with no tool call, as Claude Code streams it.
    const ANSWERED: &str = r#"{"type":"system","subtype":"init","model":"claude-sonnet-5-5","session_id":"s-1"}
{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}}}
{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Handed in T-7."}],"stop_reason":null}}
{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}}"#;

    #[test]
    fn a_turn_is_settled_by_its_final_message_or_its_result_not_while_a_tool_is_out() {
        let mut c = TurnCollector::new();
        assert_eq!(c.settled(), None);
        c.on_event(&json!({ "type": "assistant", "message": { "id": "m1", "content": [{ "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "/a" } }], "stop_reason": "tool_use" } }));
        assert_eq!(c.settled(), None, "a tool call out");
        c.on_event(&json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "x" }] } }));
        c.on_event(&json!({ "type": "stream_event", "event": { "type": "message_start", "message": { "id": "m2" } } }));
        c.on_event(&json!({ "type": "assistant", "message": { "id": "m2", "content": [{ "type": "text", "text": "done" }], "stop_reason": null } }));
        assert_eq!(c.settled(), None, "its request hasn't ended");
        c.on_event(&json!({ "type": "stream_event", "event": { "type": "message_delta", "delta": { "stop_reason": "end_turn" } } }));
        assert_eq!(c.settled(), Some(Settled::Answered));
        c.on_event(&success("done"));
        assert_eq!(c.settled(), Some(Settled::Result));
        // Woken again (a background command ended): working, until it settles again.
        c.on_event(&json!({ "type": "stream_event", "event": { "type": "message_start", "message": { "id": "m3" } } }));
        assert_eq!(c.settled(), None);
        assert!(ends_settled(Some(Settled::Answered), true, false), "a final message with no result ends");
        assert!(ends_settled(Some(Settled::Result), false, false), "a result with nothing in the background ends");
        assert!(!ends_settled(Some(Settled::Result), true, false), "kept for its background command while its work goes on");
        assert!(ends_settled(Some(Settled::Result), true, true), "not once its work is over");
        assert!(!ends_settled(None, false, true));
    }

    /// Evidence from a member's night: Claude Code wrote its final message
    /// after the hand-in and never ended the turn. After a quiet spell it is
    /// ended here: completed, its words and conversation kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_that_answered_but_never_ended_is_ended_as_completed() {
        let (bin, dir) = fake_claude(&format!("cat <<'EOF'\n{ANSWERED}\nEOF\ncat >/dev/null"));
        let mut settled = Vec::new();
        let controls = Controls { settle_after: Some(std::time::Duration::from_millis(300)), ..Controls::default() };
        let run = run_turn_with(bin.to_str().unwrap(), &dir, TurnRequest { prompt: "go", ..Default::default() }, controls, |a| {
            if let Activity::Settled(why) = a {
                settled.push(why);
            }
        });
        let turn = tokio::time::timeout(std::time::Duration::from_secs(20), run).await.expect("ended, not hung").unwrap();
        assert_eq!((turn.result.text.as_str(), turn.result.status.as_str()), ("Handed in T-7.", "completed"));
        assert_eq!(turn.session_id.as_deref(), Some("s-1"), "resumable");
        assert!(settled.len() == 1 && settled[0].contains("no result"), "{settled:?}");
    }

    /// Its result came, but a dev server it started in the background runs on,
    /// so Claude Code does too: kept while the work goes on (a background
    /// command's end may wake it), ended once the caller says the work is over.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_kept_for_a_background_command_ends_once_its_work_is_over() {
        let lines = format!(
            "{}\n{}\n{ANSWERED}\n{}",
            r#"{"type":"assistant","message":{"id":"m0","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"npm run dev","run_in_background":true}}],"stop_reason":"tool_use"}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Command running in background with ID: b1"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Handed in T-7.","session_id":"s-1"}"#,
        );
        let (bin, dir) = fake_claude(&format!("cat <<'EOF'\n{lines}\nEOF\ncat >/dev/null"));
        let quick = Some(std::time::Duration::from_millis(200));
        let kept = run_turn_with(bin.to_str().unwrap(), &dir, TurnRequest { prompt: "go", ..Default::default() }, Controls { settle_after: quick, ..Controls::default() }, |_| {});
        assert!(tokio::time::timeout(std::time::Duration::from_secs(2), kept).await.is_err(), "its work goes on: kept for the background command");
        let over = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut settled = Vec::new();
        let controls = Controls { settle_after: quick, work_over: Some(over), ..Controls::default() };
        let run = run_turn_with(bin.to_str().unwrap(), &dir, TurnRequest { prompt: "go", ..Default::default() }, controls, |a| {
            if let Activity::Settled(why) = a {
                settled.push(why);
            }
        });
        let turn = tokio::time::timeout(std::time::Duration::from_secs(20), run).await.expect("ended once its work was over").unwrap();
        assert_eq!((turn.result.text.as_str(), turn.result.status.as_str()), ("Handed in T-7.", "completed"));
        assert!(settled.len() == 1 && settled[0].contains("background"), "{settled:?}");
    }

    /// A turn told to wind down (it went silent) ends at once, as far as it went.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_told_to_wind_down_ends_as_far_as_it_went() {
        let line = r#"{"type":"assistant","message":{"id":"m0","content":[{"type":"text","text":"Looking."},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/a"}}],"stop_reason":"tool_use"},"session_id":"s-2"}"#;
        let (bin, dir) = fake_claude(&format!("cat <<'EOF'\n{line}\nEOF\ncat >/dev/null"));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let controls = Controls { wind_down: Some(rx), ..Controls::default() };
        // Told once its tool call was heard: it is mid-step, its words in.
        let (heard_tx, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let run = run_turn_with(bin.to_str().unwrap(), &dir, TurnRequest { prompt: "go", ..Default::default() }, controls, |a| {
            if matches!(a, Activity::Tool { .. }) {
                let _ = heard_tx.send(());
            }
        });
        let told = async {
            heard.recv().await;
            let _ = tx.send(());
        };
        let (turn, ()) = tokio::join!(tokio::time::timeout(std::time::Duration::from_secs(20), run), told);
        let turn = turn.expect("ended when told").unwrap();
        assert_eq!((turn.result.text.as_str(), turn.result.status.as_str()), ("Looking.", "incomplete"));
        assert_eq!(turn.session_id.as_deref(), Some("s-2"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_stderr_when_the_binary_fails_without_a_result() {
        let (bin, dir) = fake_claude("echo 'boom: config is broken' >&2\nexit 3");
        let request = TurnRequest { prompt: "ping", ..Default::default() };
        let err = run_turn(bin.to_str().unwrap(), &dir, request, None, |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("boom: config is broken"), "{err}");
        assert!(err.contains("exit status"), "{err}");
    }

    /// An error result that names only its kind says why: what it lists, or
    /// what the process printed besides.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_error_result_without_words_says_why() {
        let listed = r#"echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found with session ID: abc"]}'"#;
        let (bin, dir) = fake_claude(listed);
        let err = run_turn(bin.to_str().unwrap(), &dir, TurnRequest { prompt: "ping", ..Default::default() }, None, |_| {}).await.unwrap_err().to_string();
        assert_eq!(err, "Claude Code reported error_during_execution: No conversation found with session ID: abc");
        let printed = "echo 'ENOSPC: no space left on device' >&2\necho '{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true}'\nexit 1";
        let (bin, dir) = fake_claude(printed);
        let err = run_turn(bin.to_str().unwrap(), &dir, TurnRequest { prompt: "ping", ..Default::default() }, None, |_| {}).await.unwrap_err().to_string();
        assert!(err.starts_with("Claude Code reported error_during_execution: ") && err.contains("no space left on device"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_reads_the_binarys_own_report() {
        let (bin, _) = fake_claude(r#"echo '{"loggedIn":true,"authMethod":"claude.ai","subscriptionType":"pro"}'"#);
        let status = auth_status(bin.to_str().unwrap()).await.unwrap().unwrap();
        assert!(status.uses_subscription());
    }

    #[tokio::test]
    async fn a_missing_binary_is_not_installed_rather_than_an_error() {
        assert_eq!(auth_status("equipe-no-such-claude-binary").await.unwrap(), None);
        let request = TurnRequest { prompt: "x", ..Default::default() };
        let err = run_turn("equipe-no-such-claude-binary", Path::new("."), request, None, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not installed"));
    }
}
