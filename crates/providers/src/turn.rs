//! The outcome of one model turn, whichever engine ran it, and what it shows
//! while it runs.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Input read from the prompt cache or written to it: most of what a
    /// long conversation sends.
    pub cache_tokens: Option<u64>,
    /// Of `cache_tokens`, what was read from the cache (cheap) …
    pub cache_read_tokens: Option<u64>,
    /// … and what was written to it (dearer than plain input).
    pub cache_write_tokens: Option<u64>,
    /// Of `cache_write_tokens`, what was written to be kept an hour (dearer still).
    pub cache_write_long_tokens: Option<u64>,
    /// How many requests the turn made of the model, subagents' included.
    pub calls: Option<u64>,
    /// How full the conversation's context was at the turn's last request.
    pub context_tokens: Option<u64>,
    /// The model's context window.
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    /// The assistant's text for this turn.
    pub text: String,
    /// Terminal status reported by the engine, e.g. `completed` or `incomplete`.
    pub status: String,
    pub usage: Option<TurnUsage>,
}

/// Where one step of an agent's plan stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Pending,
    Active,
    Done,
}

/// One step of an agent's plan (Claude Code's to-do list, Codex's plan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    pub text: String,
    pub state: StepState,
}

/// Something worth showing while a turn runs.
#[derive(Debug, Clone, PartialEq)]
pub enum Activity {
    /// A fragment of the answer.
    Text(String),
    /// The engine is using a tool, e.g. `Edit` on a file. Codex's are named
    /// as Claude Code's are — `Bash`, `Edit`, `Write`, `mcp__equipe__board` —
    /// so every screen shows both alike.
    Tool {
        name: String,
        target: Option<String>,
        /// What it does in the agent's own words: a command's description.
        label: Option<String>,
        /// Started to run on in the background: its `ToolDone` comes when it
        /// finishes (or never, when the turn ends first).
        background: bool,
    },
    /// A tool use came back (the `Tool` with this `name` and `target`).
    ToolDone(ToolDone),
    /// The agent's plan as it stands now, every step: it replaces the one
    /// before. Comes beside the plan's one-line `Tool` (`TodoWrite`), which
    /// stays for the screens that show only lines.
    PlanSteps(Vec<PlanStep>),
    /// A fragment of the model's reasoning, as the engine shows it — not
    /// part of the answer.
    Thinking(String),
    /// The model the engine is running, reported at startup.
    Model(String),
    /// The account refused `model` for the turn (Codex's `model_not_found`:
    /// not offered on this account, or not right now), so the turn was asked
    /// again, once, on `instead`.
    ModelRefused { model: String, instead: String },
    /// The engine's process started, with this id: what runs under it is the
    /// turn's — its commands among them.
    Engine { pid: u32 },
    /// The Claude plan's usage windows: five-hour and seven-day, each as the
    /// share used (0–1) and when it resets (Unix seconds).
    Plan { five_hour: Option<(f64, i64)>, seven_day: Option<(f64, i64)> },
    /// The Codex plan's usage limits, as Codex last reported them.
    Limits(Limits),
    /// Output the turn has produced so far, in tokens.
    Output(u64),
    /// Every token the turn's requests processed so far, summed — input not
    /// cached, cached input and output: what a budget on the turn counts.
    /// Codex says it with each request's usage.
    Spent(u64),
    /// The member handed `what` to a subagent (Claude Code's Agent tool);
    /// `brief`, the whole of what it was asked.
    SubagentStarted { id: String, what: String, brief: String },
    /// A subagent's latest step: a tool and what it acts on.
    SubagentStep { id: String, step: String },
    /// A subagent's tool use came back.
    SubagentTool { id: String, done: ToolDone },
    /// What a subagent said between its steps.
    SubagentText { id: String, text: String },
    /// A subagent finished and handed back what it found (`result`), or failed.
    SubagentEnded { id: String, result: Option<String>, failed: bool },
    /// A subagent of the engine's own was heard from on its own thread —
    /// anything it did or said — so it isn't stalled. Said at most every few
    /// seconds a subagent, never its words: those are its own.
    SubagentHeard { id: String },
    /// A message sent while the turn ran was read, at this point of it.
    Steered(String),
    /// The engine began compacting the conversation — summarizing it to make
    /// room — before its next request. Said once, however often it repeats.
    Compacting,
    /// The compaction finished.
    Compacted,
    /// The compaction failed: why, as the engine said it.
    CompactFailed(String),
    /// The turn's answer was in, but the engine's process didn't end the
    /// turn — it waited on, quiet, on something nobody needed (a dev server
    /// left running in the background, say) — so the turn was ended here, as
    /// completed and resumable: why, in a line for the log.
    Settled(String),
    /// OpenAI's safety check refused the turn as possibly unintended activity
    /// (Codex's `misalignmentPolicyViolation`) before it acted, so it was
    /// asked again, once, in a fresh thread: the refused one stays as it was
    /// before the turn.
    RefusedRetried,
}

/// How a tool use ended, as the engine answered it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDone {
    pub name: String,
    pub target: Option<String>,
    pub ok: bool,
    /// A command's exit code, when it said one.
    pub exit: Option<i32>,
    pub ms: u64,
    /// What it printed (or answered), whole.
    pub output: String,
    /// An edit's or a write's change, as a unified diff headed `diff --git`.
    pub diff: Option<String>,
}

/// The platform tools whose answers equipe reads as evidence of the work
/// (`flow::evidences_of`, the review gate): a deploy's address and checklist
/// verdict, `qa_check`'s result, a version put live.
pub const EVIDENCE_TOOLS: [&str; 4] = ["deploy_site", "qa_check", "promote_version", "deploy_main"];

/// Whether a tool's answer is kept whole even when it succeeded: only the
/// platform's [`EVIDENCE_TOOLS`], bare or as `mcp__equipe-platform__…`.
/// Every other tool that succeeded answers with nothing — the platform's
/// others too, whose answers (a database's rows, contacts, payments, sign-in
/// or download links) nothing reads and the screens shouldn't carry.
pub fn keeps_answer(tool: &str) -> bool {
    let name = tool.strip_prefix("mcp__equipe-platform__").unwrap_or(tool);
    EVIDENCE_TOOLS.contains(&name)
}


/// A plan's usage limits, as Codex reports them: its windows, of whatever
/// length, and the plan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    pub windows: Vec<LimitWindow>,
    /// `plus`, `pro`, `free`…
    pub plan_type: Option<String>,
    /// Why the plan stopped answering, when it did: `rate_limit_reached`…
    pub reached: Option<String>,
    /// Credits beyond the plan: whether there are any, and the balance.
    pub credits: Option<(bool, Option<String>)>,
}

/// One usage window: how much is used (0–100), how long it is, and when it
/// starts over (Unix seconds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimitWindow {
    pub used_percent: f64,
    pub minutes: Option<i64>,
    pub resets_at: Option<i64>,
}

impl Limits {
    /// The window this many minutes long — by length, never by place.
    pub fn window(&self, minutes: i64) -> Option<&LimitWindow> {
        self.windows.iter().find(|w| w.minutes == Some(minutes))
    }

    /// Fold a sparse update in: what it says replaces, what it leaves out stays.
    pub fn merge(&mut self, update: Limits) {
        // A window is known by its length: an update about one leaves the others.
        for window in update.windows {
            match self.windows.iter_mut().find(|w| w.minutes == window.minutes) {
                Some(kept) => *kept = window,
                None => self.windows.push(window),
            }
        }
        if update.plan_type.is_some() {
            self.plan_type = update.plan_type;
        }
        if update.credits.is_some() {
            self.credits = update.credits;
        }
        self.reached = update.reached;
    }
}

/// Five hours and seven days, as windows are measured.
pub const FIVE_HOURS: i64 = 300;
pub const SEVEN_DAYS: i64 = 10_080;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_platforms_evidence_tools_keep_their_answers() {
        for tool in EVIDENCE_TOOLS {
            assert!(keeps_answer(tool), "{tool}");
            assert!(keeps_answer(&format!("mcp__equipe-platform__{tool}")), "{tool}");
        }
        for tool in [
            "mcp__equipe-platform__query_database",
            "mcp__equipe-platform__admin_sign_in",
            "mcp__equipe-platform__list_email_contacts",
            "mcp__equipe-platform__list_payments",
            "mcp__equipe-platform__export_database",
            "mcp__equipe-platform__rollback_site",
            "mcp__other__deploy_site",
            "mcp__equipe__board",
            "query_database",
            "Read",
            "deploy_site_extra",
        ] {
            assert!(!keeps_answer(tool), "{tool}");
        }
    }
}
