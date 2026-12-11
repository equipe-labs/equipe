//! The contract between equipe's brain (`equipe-core`) and its screens.
//!
//! Screens — the command line, the terminal UI, the desktop app — send
//! [`Command`]s and render [`Event`]s. They never call an engine and hold no
//! state beyond what they show; every decision happens in the core.
//!
//! Inside one process these travel as Rust values over a channel. Every message
//! also serializes to JSON, so the same contract can cross a socket later
//! (`equipe serve`) as JSON-RPC — the shape ACP, MCP and LSP already use.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub mod accept;
pub mod asks;
pub mod autonomy;
pub mod briefs;
pub mod by_words;
pub mod call;
pub mod decide;
pub mod deeplink;
pub mod deploys;
pub mod disk;
pub mod growth;
pub mod metrics;
pub mod plan_use;
pub mod engines;
pub mod lanes;
pub mod links;
pub mod tiers;
pub mod harness;
pub mod design;
pub mod design_session;
pub mod look;
pub mod routines;
pub mod sprint;
pub mod cli_signin;
pub mod mcp_servers;
pub mod references;
pub mod requests;
pub mod secrets;
pub mod side_chat;
pub mod signals;
pub mod status;
pub mod title;
pub mod importance;

/// How many subagents Claude Code runs at once on its own
/// (`CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` unset): what a Claude Code member
/// runs until the person sets it ([`Command::SetSubagentsAtOnce`]).
pub const CLAUDE_SUBAGENTS_AT_ONCE: u32 = 20;
/// …and Codex on its own (`agents.max_concurrent_threads_per_session` unset).
pub const CODEX_SUBAGENTS_AT_ONCE: u32 = 6;

/// How many subagents `engine` runs at once on its own.
pub fn engine_subagents_at_once(engine: Engine) -> u32 {
    match engine {
        Engine::Claude => CLAUDE_SUBAGENTS_AT_ONCE,
        Engine::Codex => CODEX_SUBAGENTS_AT_ONCE,
    }
}
/// The most the person can set: past it, a plan's limits run out long before
/// the work is done.
pub const MOST_SUBAGENTS_AT_ONCE: u32 = 50;

/// `n` subagents at once, as an engine takes it: at least one (neither
/// engine takes 0), at most [`MOST_SUBAGENTS_AT_ONCE`].
pub fn subagents_at_once(n: u32) -> u32 {
    n.clamp(1, MOST_SUBAGENTS_AT_ONCE)
}

/// How a ticket that couldn't start says why, in its note.
pub const COULD_NOT_START: &str = "Couldn't start: ";
/// How an idea the PM put to the person says why its time has come, in its note.
pub const WHY_NOW: &str = "Why now: ";
/// How a started idea waits while the PM runs office hours with the person,
/// in its note: equipe hands it to nobody until the PM releases it
/// (`update_ticket`, status todo).
pub const OFFICE_HOURS_FIRST: &str = "Office hours first: the PM releases it.";
/// How a ticket its member handed back says so, in its note: back among the
/// proposals, for the PM (or the person) to cancel, reassign or reshape —
/// the reason and the member's words after it.
pub const HANDED_BACK: &str = "Handed back: ";
pub mod rpc;
pub mod runs;
pub mod stream;
pub mod studio;
pub mod tags;
pub mod telemetry;
pub mod team;
pub mod transcript;
pub mod vault;
pub mod verify;
pub mod review;
pub mod watch;
pub mod words;

pub use briefs::ProjectDoc;
pub use side_chat::SideChatId;
pub use transcript::Transcript;

/// One conversation with one agent. Chosen by the screen that opens it — at
/// random, so screens attached to one daemon never collide — and kept below
/// 2^53 so it survives JSON in any language.
pub type SessionId = u64;

/// A fresh session id: random, below 2^53.
pub fn new_session_id() -> SessionId {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    (hasher.finish() & ((1 << 53) - 1)).max(1)
}

/// The engines equipe can run a turn on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    /// The user's ChatGPT plan, signed in by equipe.
    Codex,
    /// The user's installed Claude Code, signed in by itself.
    Claude,
}

impl Engine {
    pub fn label(self) -> &'static str {
        match self {
            Engine::Codex => "codex",
            Engine::Claude => "claude code",
        }
    }
}

/// What a session may do to files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Answer and read; never write.
    ReadOnly,
    /// Edit files — on a new branch, in a worktree of its own.
    EditFiles,
}

/// Who a session is on the team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// A built-in role id (`pm`, `frontend`, …) or a name the person chose.
    pub role: String,
    /// Unique in its project, so the person can address it: `frontend`, `frontend-2`.
    pub name: String,
}

/// When a member expects what it is doing to be done, and — when it is
/// shipping something — to be live, as it said (unix seconds).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Estimate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<u64>,
    /// What is being done, in a few words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub what: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_at: Option<u64>,
    /// What goes live: "v0.28.1 on Homebrew", "equipe.im".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_what: Option<String>,
    /// `done_at` is equipe's guess from how long such work took before, not
    /// the member's word.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guessed: bool,
}

impl Estimate {
    pub fn is_empty(&self) -> bool {
        self.done_at.is_none() && self.live_at.is_none()
    }
}

/// The longest a conversation's title may be, in characters (what equipe
/// makes up keeps under it too).
pub const CONVERSATION_TITLE_MAX: usize = 40;

/// A title as it is kept: its line breaks, tabs and runs of spaces made one
/// space, trimmed. `None` when nothing is left or it is longer than
/// [`CONVERSATION_TITLE_MAX`].
pub fn conversation_title(raw: &str) -> Option<String> {
    let title = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty() && title.chars().count() <= CONVERSATION_TITLE_MAX).then_some(title)
}

/// A conversation with the PM the person put away ([`Command::CloseConversation`]):
/// off the list, its lines kept, to be opened again ([`Command::ReopenConversation`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutAway {
    pub session: SessionId,
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// When it was put away (unix seconds).
    pub at: i64,
    /// equipe put it away itself, for lack of use ([`Command::SetAutoPutAway`]),
    /// not the person.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
}

/// A member's conversation about one project (`None`: the whole squad's),
/// with turns of its own beside the member's other conversations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lane {
    /// The member's own session.
    pub of: SessionId,
    pub project: Option<String>,
    /// A conversation the person opened with the PM ([`Command::NewConversation`]):
    /// listed, kept through restarts, put away only by the person. Else one
    /// the PM runs beside its work, folded back when idle.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept: bool,
    /// When something last happened in a conversation the person opened
    /// (unix seconds; 0 where not known): what the list groups by day.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub active: u64,
    /// The person pinned it: equipe never puts it away by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// When the person pinned it (unix seconds; 0 where not known): the pinned
    /// ones are listed in the order they were pinned, the latest first.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub pinned_at: u64,
}

/// A session that runs one ticket for a member: the member's own session
/// stays its one identity (role, memory, settings, its conversation with the
/// person), and each ticket it works runs in a session of its own beside it —
/// its own worktree, engine conversation, turn, steering and stop. A member
/// may run several at once; the team lists it once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunOf {
    /// The member's own session.
    pub of: SessionId,
    pub ticket: TicketId,
    /// The ticket's run generation this session holds ([`TicketExecution::generation`]).
    pub generation: u64,
}

/// A squad's name: lowercase letters, digits and dashes.
pub type SquadName = String;

/// A ticket's number on its squad's board: `T-3` is 3.
pub type TicketId = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus {
    /// Suggested by a member; the PM or the person makes it real.
    Proposed,
    /// The person's idea, kept for later: nothing starts it and nothing asks
    /// about it, until the PM finds its time and puts it to them as a proposal.
    Idea,
    /// Ready to be picked up once its dependencies are done.
    Todo,
    InProgress,
    /// Its member can't go on without something only the person can do (a
    /// token, an account); the note lists what. The member is free for other
    /// work meanwhile, and gets this back, in the same worktree, once resumed.
    Waiting,
    /// Handed in; waiting for the person to accept it.
    Review,
    Done,
    Cancelled,
}

impl TicketStatus {
    pub fn label(self) -> &'static str {
        match self {
            TicketStatus::Proposed => "proposed",
            TicketStatus::Idea => "idea",
            TicketStatus::Todo => "todo",
            TicketStatus::InProgress => "in progress",
            TicketStatus::Waiting => "waiting",
            TicketStatus::Review => "review",
            TicketStatus::Done => "done",
            TicketStatus::Cancelled => "cancelled",
        }
    }

    /// Finished one way or the other: nothing more happens to it.
    pub fn is_closed(self) -> bool {
        matches!(self, TicketStatus::Done | TicketStatus::Cancelled)
    }
}

/// What kind of work a ticket is: where it happens and what the person's
/// approval does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketKind {
    /// Changing a repository: a worktree of the ticket's project, a branch, and
    /// the person's merge question once accepted.
    #[default]
    Code,
    /// Finding out, writing, deciding: a worktree of the squad home; accepted,
    /// it goes into the squad's folder at once.
    Task,
    /// Doing something in the world — in an app or the browser — from a worktree
    /// of the squad home, each outward step approved before it happens.
    Action,
}

impl TicketKind {
    pub fn label(self) -> &'static str {
        match self {
            TicketKind::Code => "code",
            TicketKind::Task => "task",
            TicketKind::Action => "action",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "code" => Some(TicketKind::Code),
            "task" => Some(TicketKind::Task),
            "action" => Some(TicketKind::Action),
            _ => None,
        }
    }

    /// Worked in the squad home rather than a project.
    pub fn in_home(self) -> bool {
        self != TicketKind::Code
    }
}

/// How soon a ticket should be done — the person's call. Ready work is picked
/// up urgent first, then by its place on the board.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Urgent,
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    pub const ALL: [Priority; 4] = [Priority::Urgent, Priority::High, Priority::Normal, Priority::Low];

    pub fn label(self) -> &'static str {
        match self {
            Priority::Urgent => "urgent",
            Priority::High => "high",
            Priority::Normal => "normal",
            Priority::Low => "low",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Priority::ALL.into_iter().find(|p| p.label() == text.trim().to_ascii_lowercase())
    }

    pub fn is_normal(&self) -> bool {
        *self == Priority::Normal
    }
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// A unit of work on the squad's board — the board is where the team agrees
/// on what is being done, by whom, in which project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: TicketId,
    pub title: String,
    /// What to do and how to know it's done.
    pub body: String,
    pub status: TicketStatus,
    /// Where its work happens and what accepting it does.
    #[serde(default)]
    pub kind: TicketKind,
    /// What sort of work it is, in a word, for the chip a list shows
    /// (`None`: not said, as for a ticket written before labels).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<title::TicketLabel>,
    /// Who it is for: a role (`frontend`) or a member (`frontend-2`).
    pub owner: Option<String>,
    /// The member working on it, once it has been picked up.
    pub assignee: Option<String>,
    /// The project (repository) it belongs to — for a `task` or `action`, what
    /// it is about, if anything; it never writes there.
    pub project: Option<PathBuf>,
    /// Tickets that must be done first.
    pub depends_on: Vec<TicketId>,
    /// Where an editing member's work lives.
    pub branch: Option<String>,
    /// Its checkout, while there is one — the person can look at the work there.
    #[serde(default)]
    pub worktree: Option<PathBuf>,
    /// The ticket's runtime lifecycle, independent of its workflow column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<Box<TicketExecution>>,
    /// Whether its branch is in the project's main branch, as of its acceptance
    /// or merge — `Some(false)`: accepted, but not on main yet. `None`: unknown.
    #[serde(default)]
    pub merged: Option<bool>,
    /// Why its accepted work isn't on main, when equipe knows: the person left
    /// it on its branch, or merging it failed. `None` otherwise (and once merged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_main: Option<OffMain>,
    /// Accepted and on its way to main right now: in line behind the
    /// repository's other landings, or being merged. Only ever on what the
    /// daemon sends — never kept: a daemon that restarts has nothing landing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub landing: bool,
    /// `you`, or the member who wrote it.
    pub created_by: String,
    /// The latest word on it: a hand-in summary, why it was reopened.
    pub note: Option<String>,
    /// While it waits for the person: what it asks of them, one item each
    /// ([`Ticket::asks`] reads an older daemon's note when this is empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<String>,
    /// What the person left open when they last answered its asks — not yet
    /// answered, or put off till later ([`asks::still_open`]): the member goes
    /// on without it, and it is asked again with its next wait.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining: Vec<String>,
    /// The pictures its hand-in shows — renders, mockups, screenshots: the
    /// ones its member named, then the images its branch changed — by their
    /// paths on the daemon's machine, which screens ask for (`read_image`).
    /// Left out when none, and absent from an older daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// How soon it should be done; normal unless the person said.
    #[serde(default, skip_serializing_if = "Priority::is_normal")]
    pub priority: Priority,
    /// Its place among the tickets of its status, lower first, as the person
    /// put it; 0: by its number ([`Ticket::order_key`]).
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub rank: i64,
    /// When it last changed, in unix seconds, as the squad's journal says —
    /// so a screen that just attached knows what finished today. `None` from
    /// an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    /// When work on it first began — it first went in progress — in unix
    /// seconds, so a screen tells how long it has been going without guessing
    /// from its log. `None` before it starts, and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// The product it is for on a team that runs several, by its app name
    /// (`fern-studio`): from the person's request when they wrote it with a
    /// project picked (`[equipe: project <app>. …]`), from the
    /// member who made it, or from the ticket it came of — so a screen shows
    /// one project's work. `None` when not known, and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// While in review: the design QA ticket on which a designer checks its
    /// screens first — the person is told it's ready once that passes. Left
    /// out otherwise, and absent from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_qa: Option<TicketId>,
    /// The plan it was cut from, or reviews: its absolute path in the squad's
    /// folder (`…/home/docs/web/plans/2026-11-04-sign-in.md`) — or, on a
    /// ticket from before plans left the repositories, its path in the
    /// ticket's project (`docs/plans/…`). Left out otherwise, and absent from
    /// an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The model and effort its lanes run on, and why ([`tiers::TicketModel`]).
    /// Left out — and absent from an older daemon — when it runs on its
    /// member's own model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<tiers::TicketModel>,
    /// How the ticket carries a request through to production
    /// ([`TicketFlow`]): who drives it, its checklist, who the baton goes
    /// back to. Left out — and absent from an older daemon — on a ticket
    /// with none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<Box<TicketFlow>>,
    /// What the work did for the person, in one to three plain sentences in
    /// their language — no paths, code, measurements or the team's process —
    /// written by its member as it hands in; the builders' record stays in
    /// `note`. Screens show it first. Left out when none was written, and
    /// from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Work the product can go live and be used without — polish, a
    /// nice-to-have, an idea the team suggested itself — as its PM marked it.
    /// While credits run low and the person has not said to keep everything
    /// going, extra work waits and what is needed goes first. `false` (left
    /// out, and from an older daemon): needed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub extra: bool,
}

/// One item of a ticket's checklist: a spec, the build, a check — done on
/// the same ticket and branch rather than as tickets of their own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketStep {
    pub text: String,
    /// The role or member that does it; `None`: whoever holds the ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub who: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    /// Who ticked it off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// When it was ticked off (unix seconds), for "what is new" on screens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<u64>,
    /// One plain line for the person when this step gave them something to
    /// see or try, with where ("The booking page is ready — try it at
    /// /book"): shown once, as the step is ticked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Ticked when its holder handed the work in, on its word alone: no
    /// check passed, no preview or live deploy in that run. Screens show it
    /// as done but not confirmed, never as plainly done.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unconfirmed: bool,
}

/// A ticket that drives a person's request to production: one member drives
/// it (`driver`), whoever holds it now is its assignee (or, between hands,
/// its owner), and the work moves between hands on the same ticket and
/// branch — the baton — instead of through new tickets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketFlow {
    /// The member that took the request on and sees it through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TicketStep>,
    /// Who the baton goes back to when the holder is done: a helper pulled
    /// in for a step returns it here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back_to: Option<String>,
    /// A UI change built as one slice: the designer's prototype and the
    /// build on one branch, checked against the prototype by equipe's
    /// precheck rather than a design QA ticket.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slice: bool,
    /// The member holding the baton before the one now, as it was passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

impl TicketFlow {
    /// Its steps ticked off, of all.
    pub fn progress(&self) -> (usize, usize) {
        (self.steps.iter().filter(|s| s.done).count(), self.steps.len())
    }
}

/// A durable run of a ticket. A newer generation supersedes late messages
/// from every older runtime session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketExecution {
    pub state: ExecutionState,
    pub session: SessionId,
    pub operation: String,
    pub generation: u64,
    pub heartbeat_at: u64,
    pub lease_expires_at: u64,
    /// Why it is in its state, as a code screens put in words
    /// ([`stall_reason`] for a stalled run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Why its run is paused, while it is: the engine's limit, a retry after
    /// the engine failed, the whole squad held. Equipe resumes it on its own;
    /// left out when it isn't paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause: Option<RunPause>,
    /// The checkout's commit when the run stalled, abbreviated: what every
    /// recovery keeps. Left out when unknown or not stalled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// How many files in its checkout were changed or untracked when the run
    /// stalled, kept as they are by every recovery. Left out when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<u32>,
    /// What the run waited on the person for when it stalled
    /// ([`stall_reason::WAITED_ON_PERSON`]): the hand-off's why and site, in
    /// the member's words. Left out otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waited_for: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
    /// A runtime session holds the ticket's lease.
    Active,
    /// The person approved a recovery; its owner starts it when free.
    Queued,
    /// The run put the ticket down for the person.
    Waiting,
    /// The run ended without a hand-in or a wait: only the person recovers it.
    Stalled,
    /// The run ended as the workflow said: handed in, accepted, cancelled, ….
    Stopped,
}

impl ExecutionState {
    pub fn code(self) -> &'static str {
        match self {
            ExecutionState::Active => "active",
            ExecutionState::Queued => "queued",
            ExecutionState::Waiting => "waiting",
            ExecutionState::Stalled => "stalled",
            ExecutionState::Stopped => "stopped",
        }
    }

    pub fn parse(code: &str) -> Self {
        match code {
            "active" => ExecutionState::Active,
            "queued" => ExecutionState::Queued,
            "waiting" => ExecutionState::Waiting,
            "stalled" => ExecutionState::Stalled,
            _ => ExecutionState::Stopped,
        }
    }
}

/// Why an active run sits without a turn, and when it goes on — equipe's own
/// pause, never a stall: it resumes the same run itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPause {
    pub why: PauseWhy,
    /// The engine it is about: the one out of its limit, or that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    /// When it goes on by itself, if known (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumes_at: Option<u64>,
    /// The other engine its member is moving to, where it carries on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moves_to: Option<Engine>,
    /// What the engine said, in a line, with anything like a key blanked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// How many times in a row the engine failed (a retry).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempt: u32,
}

/// Why a run is paused ([`RunPause`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseWhy {
    /// Its engine reached its plan's usage limit during the turn.
    EngineLimit,
    /// Its engine failed the turn; equipe tries again after a wait.
    Retrying,
    /// Several members' engines failed at once — likely one cause (a full
    /// disk, a lost sign-in, a missing tool): the squad starts nothing until
    /// a test turn works or the person acts.
    SquadPaused,
    /// Its engine's sign-in stopped working here; it goes on once signed in.
    SignIn,
    /// The team's own improvements money for the week is used up (equipe's
    /// gateway refused it): it sleeps until the week starts over, then goes on.
    Allowance,
}

/// Why a run stalled, as [`TicketExecution::reason`] says it.
pub mod stall_reason {
    /// Its turn ended without a hand-in or a wait, and nothing ran it again
    /// before its lease ran out.
    pub const LEASE_EXPIRED: &str = "lease_expired";
    /// equipe restarted and the run couldn't carry on: its member is gone, or
    /// its engine can't resume here.
    pub const NOT_RESUMED: &str = "not_resumed";
    /// From before equipe kept runs, and nothing could carry it on.
    pub const MIGRATED: &str = "migrated";
    /// Its turn ended with something in the person's hands — its browser for
    /// a sign-in — and they didn't come back to it in time
    /// ([`super::TicketExecution::waited_for`] says what it was).
    pub const WAITED_ON_PERSON: &str = "waited_on_person";
}

/// How the person recovers a stalled ticket ([`Command::Requeue`]). Each keeps
/// the same ticket, branch, worktree, commit and uncommitted files.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "how", content = "member")]
pub enum Recovery {
    /// The same member goes on, in a fresh runtime session.
    #[default]
    Resume,
    /// Whoever of its role is free next starts a fresh run.
    Requeue,
    /// The named member takes it over.
    Reassign(String),
}

/// What a ticket's run looks like on every screen — board, sidebar, terminal
/// — worked out one way from the daemon's record ([`Ticket::run_view`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunView {
    /// Its member is at work on it.
    Active,
    /// In progress, but nothing runs it right now: its member is idle, or its
    /// lease ran out. equipe marks it stalled if that lasts.
    Paused,
    /// Its run ended without a hand-in: the person resumes, requeues or
    /// reassigns it.
    Stalled,
    /// A recovery the person approved, waiting for its member to be free.
    Queued,
}

impl Ticket {
    /// Its [`RunView`] at unix time `now`. `assignee_working`: whether its
    /// assignee has a turn running, when the screen knows. `None` when it
    /// isn't in progress or requeued, or its daemon keeps no runs.
    pub fn run_view(&self, now: u64, assignee_working: Option<bool>) -> Option<RunView> {
        let execution = self.execution.as_deref()?;
        match (self.status, execution.state) {
            (TicketStatus::Todo, ExecutionState::Queued) => Some(RunView::Queued),
            (TicketStatus::InProgress, ExecutionState::Stalled) => Some(RunView::Stalled),
            (TicketStatus::InProgress, ExecutionState::Active) if execution.lease_expires_at > now && assignee_working != Some(false) => {
                Some(RunView::Active)
            }
            (TicketStatus::InProgress, _) => Some(RunView::Paused),
            _ => None,
        }
    }
}

/// The gap between two tickets' ranks when they are spread out again.
pub const RANK_STEP: i64 = 1024;

impl Ticket {
    /// Where it sorts among the tickets of its status: its rank, else its
    /// number spread out, so tickets never placed keep the order they were made in.
    pub fn order_key(&self) -> i64 {
        if self.rank != 0 { self.rank } else { i64::from(self.id) * RANK_STEP }
    }

    /// Handed in and waiting on a designer's design QA before the person's review.
    pub fn in_design_qa(&self) -> bool {
        self.status == TicketStatus::Review && self.design_qa.is_some()
    }

    /// Handed in and ready for the person's review: past design QA, if it had one.
    /// A started idea held for office hours: ready, but handed to nobody
    /// until the PM releases it.
    pub fn office_hours_first(&self) -> bool {
        self.status == TicketStatus::Todo && self.note.as_deref() == Some(OFFICE_HOURS_FIRST)
    }

    /// An idea the PM put to the person as a proposal: why its time has come.
    pub fn why_now(&self) -> Option<&str> {
        self.note.as_deref().filter(|_| self.status == TicketStatus::Proposed)?.strip_prefix(WHY_NOW).map(str::trim)
    }

    /// A ticket its member handed back (`hand_back`), or equipe did for it
    /// when its turns kept ending without a hand-in: back among the
    /// proposals, the reason in its note.
    pub fn handed_back(&self) -> bool {
        self.status == TicketStatus::Proposed && self.note.as_deref().is_some_and(|n| n.starts_with(HANDED_BACK))
    }

    /// A ticket that was taken on but couldn't start (its workplace couldn't
    /// be made): back among the proposals, its reason in its note.
    pub fn could_not_start(&self) -> bool {
        self.status == TicketStatus::Proposed && self.note.as_deref().is_some_and(|n| n.starts_with(COULD_NOT_START))
    }

    pub fn ready_for_review(&self) -> bool {
        self.status == TicketStatus::Review && self.design_qa.is_none()
    }

    /// Accepted, but its work isn't on the main branch yet.
    pub fn not_on_main(&self) -> bool {
        self.kind == TicketKind::Code && self.status == TicketStatus::Done && self.branch.is_some() && self.merged == Some(false)
    }

    /// Accepted and on its way to main now ([`Ticket::landing`]): nothing
    /// for the person to do about it.
    pub fn landing_now(&self) -> bool {
        self.landing && self.not_on_main()
    }

    /// Accepted, not on main, and still the person's call — not left on its
    /// branch by their choice. What the inbox lists.
    pub fn waits_to_merge(&self) -> bool {
        self.not_on_main() && self.off_main != Some(OffMain::Kept) && !self.landing
    }
}

/// Why a done ticket's work isn't on the main branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum OffMain {
    /// The person chose to leave it on its branch: no longer asked about.
    Kept,
    /// Merging it met a conflict with main; nothing was merged.
    Conflict { detail: String },
    /// Merging it failed otherwise (main checked out with changes, the merge
    /// refused); nothing was merged.
    Failed { detail: String },
}

/// A ticket the person writes ([`Command::CreateTicket`]). It goes on the
/// board ready (`todo`): equipe's rules hand it to its owner when it can start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketDraft {
    pub title: String,
    /// What to do and how to know it's done (Markdown).
    #[serde(default)]
    pub body: String,
    /// One of the squad's projects; `None`: the squad's only one for code, or
    /// the squad's folder for a task or action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    /// Who it is for: a role or a member. `None`: the PM decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(default, skip_serializing_if = "Priority::is_normal")]
    pub priority: Priority,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<TicketId>,
    /// `None`: code with a project, a task without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<TicketKind>,
}

/// What the person changes in a ticket ([`Command::EditTicket`]): each field
/// given is set, the rest stay. For project and assignee, `Some(None)` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketEdit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "some_of")]
    pub project: Option<Option<PathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "some_of")]
    pub assignee: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<TicketId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<TicketKind>,
}

impl TicketEdit {
    /// Nothing to change.
    pub fn is_empty(&self) -> bool {
        *self == TicketEdit::default()
    }
}

/// A field present on the wire, even as `null`, is a change: `Some(None)` clears.
fn some_of<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

/// A line of a ticket's record ([`Event::TicketHistory`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketEntry {
    /// Unix seconds.
    pub at: u64,
    /// `you`, `equipe`, or a member.
    pub by: String,
    /// `created`, `assigned`, `handed in`, `edited`, `moved`, `comment`, `merged`…
    pub kind: String,
    #[serde(default)]
    pub text: String,
}

/// How much a member may do on its own while it works a ticket — and, at its
/// desk, in the squad's home; repositories it only reads there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Read only: look around and plan; change nothing.
    ReadOnly,
    /// Ask the person before every change and every command.
    Ask,
    /// Edit and run commands inside its own worktree, fenced in by the operating
    /// system; ask the person for anything beyond that.
    #[default]
    Auto,
    /// Anything the person's account can do, except what equipe always blocks.
    Full,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::ReadOnly, Mode::Ask, Mode::Auto, Mode::Full];

    pub fn label(self) -> &'static str {
        match self {
            Mode::ReadOnly => "read-only",
            Mode::Ask => "ask me",
            Mode::Auto => "auto",
            Mode::Full => "full access",
        }
    }

    /// What it means, short enough for a menu line.
    pub fn short(self) -> &'static str {
        match self {
            Mode::ReadOnly => "reads and plans; changes nothing",
            Mode::Ask => "asks before every edit and command",
            Mode::Auto => "works alone, sandboxed; asks for anything beyond",
            Mode::Full => "asks nothing, except to act in your name",
        }
    }

    /// What it means, in full.
    pub fn summary(self) -> &'static str {
        match self {
            Mode::ReadOnly => "reads and plans; changes nothing, runs nothing but looking around",
            Mode::Ask => "asks you before every edit and every command",
            Mode::Auto => "edits, installs, builds and tests on its own, sandboxed in its worktree; asks before anything beyond (network, pushes, your accounts)",
            Mode::Full => "does anything your account can without asking, except what equipe always blocks; still asks before acting in your name. In full access a member runs anything your account can, so equipe can't fully stop a determined one from acting as you through a process it doesn't see (auto is the safer default).",
        }
    }

    /// `read-only`, `ask`, `auto`, `full` — as typed in a command.
    pub fn parse(text: &str) -> Option<Mode> {
        match text.trim().to_lowercase().as_str() {
            "read-only" | "readonly" | "read" => Some(Mode::ReadOnly),
            "ask" | "ask-me" | "askme" | "manual" => Some(Mode::Ask),
            "auto" => Some(Mode::Auto),
            "full" | "full-access" | "bypass" => Some(Mode::Full),
            _ => None,
        }
    }

    /// As written in a squad's journal — `plan` from before read-only was
    /// called that.
    pub fn stored(text: &str) -> Option<Mode> {
        if text == "plan" { Some(Mode::ReadOnly) } else { Mode::parse(text) }
    }
}

/// A member asking the person for permission — something its mode doesn't
/// allow on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub id: u64,
    pub session: SessionId,
    pub member: String,
    pub ticket: Option<TicketId>,
    /// The engine's tool: `Bash`, `Write`, `WebFetch`…
    pub tool: String,
    /// What exactly: the command, the file, the address.
    pub action: String,
    /// Why, in the member's words, when it gave one.
    pub reason: Option<String>,
    /// A picture of what's being allowed — the screen before a send from a
    /// desktop app: a file on this Mac, deleted once answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// What the squad's autonomy policy makes of it: its kind, its plain
    /// words, what "Allow for this kind" would grant. Left out by a daemon
    /// that predates the policy, and for requests it doesn't read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<autonomy::Ask>,
}

/// The person's answer to an [`Approval`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// This once.
    Allow,
    /// This, and the same kind of thing from now on, for the whole squad.
    Always,
    Deny,
}

/// How to open a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSpec {
    /// `None`: the first engine that is ready.
    pub engine: Option<Engine>,
    /// `None`: the engine's own default.
    pub model: Option<String>,
    pub access: Access,
    /// Where the agent works. With [`Access::EditFiles`], the repository the
    /// session's branch is cut from.
    pub cwd: PathBuf,
    /// The role the session plays on the team. `None`: a plain agent, no role.
    #[serde(default)]
    pub role: Option<String>,
    /// The squad a member joins. A member works on its squad's projects.
    #[serde(default)]
    pub squad: Option<SquadName>,
}

/// What a message is about, as a screen says it: left out, not said
/// (`None`); `null`, the whole squad (`Some(None)`); a name, that project.
mod about {
    use serde::{Deserialize, Deserializer};

    pub fn read<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
        Option::<String>::deserialize(d).map(Some)
    }
}

/// A file sent inline with [`Command::Say`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// The file's name where it came from; only its extension and a tidied
    /// stem are kept, never a folder.
    pub name: String,
    /// Its media type (`image/png`, `application/pdf`, …): what kind of
    /// attachment it is to the member.
    #[serde(default)]
    pub mime: String,
    /// The bytes, base64 (standard alphabet, padded).
    pub data_base64: String,
}

/// The most files one [`Command::Say`] carries.
pub const ATTACHMENTS_MAX: usize = 5;
/// The most one inline attachment holds, in bytes once decoded.
pub const ATTACHMENT_MAX_BYTES: usize = 10 << 20;

/// Screen → core: "do this".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Open a session. Answered by [`Event::SessionStarted`] or [`Event::Error`].
    Start { session: SessionId, spec: SessionSpec },
    /// Send the person's message. One turn runs at a time per session: a
    /// message sent while a turn runs waits as a memo ([`Event::MessageQueued`])
    /// and is delivered when the turn ends — or at once, if the turn is stopped.
    ///
    /// `about`: the project shown on the screen that sent it (`null`: the
    /// whole squad) — what the message is about, whatever another screen
    /// looks at. Left out (an older screen), the project in focus
    /// ([`Command::Focus`]).
    Submit {
        session: SessionId,
        text: String,
        #[serde(default, deserialize_with = "about::read", skip_serializing_if = "Option::is_none")]
        about: Option<Option<String>>,
    },
    /// `command`, sent from the person's phone: what they say there is read
    /// there, so the member hears so with it. The daemon wraps what a phone
    /// sends (a screen that said hello with `phone`) — `Submit`,
    /// `SubmitLater`, `SendNow` and `AnswerQuestions`; anything else inside
    /// runs as it would on its own.
    OnPhone { command: Box<Command> },
    /// A message for after the turn running now (a memo): it doesn't steer
    /// the work under way. With no turn running, the same as `Submit`.
    SubmitLater {
        session: SessionId,
        text: String,
        #[serde(default, deserialize_with = "about::read", skip_serializing_if = "Option::is_none")]
        about: Option<Option<String>>,
    },
    /// Stop the turn in progress (Esc). Answered by a `TurnEnded` with
    /// [`TurnOutcome::Interrupted`].
    Interrupt { session: SessionId },
    /// End the session. With [`Access::EditFiles`] this lands the branch first.
    /// For a member: it leaves the squad, and a ticket it was on goes back to the board.
    /// Every unfinished ticket still naming it goes to its role while the squad
    /// has a member of that role: work it held in progress is requeued on the
    /// same branch and worktree, work in review stays in review.
    /// Answered by [`Event::SessionClosed`].
    Close { session: SessionId },
    /// The person accepts a ticket's work: it is done, its branch stays to merge.
    /// Only the person can do this — never a member, the PM included.
    Accept { squad: SquadName, ticket: TicketId },
    /// The person merges a done ticket's branch into the project's main branch,
    /// and pushes main to `origin` when `push`. Never without their word: a
    /// merge is the person's gate. A conflict merges nothing.
    Merge { squad: SquadName, ticket: TicketId, push: bool },
    /// The person leaves a done ticket's work on its branch, unmerged: it stops
    /// asking to be merged. A later `Merge` still lands it.
    KeepOnBranch { squad: SquadName, ticket: TicketId },
    /// The person sends a ticket back with what to change.
    Reopen { squad: SquadName, ticket: TicketId, note: String },
    /// The person did what a `waiting` ticket needed: it goes back to its
    /// member, in the same worktree, with `note` (what was done) to go on from.
    Resume { squad: SquadName, ticket: TicketId, note: String },
    /// The person recovers a stalled ticket: a fresh runtime session on the
    /// same ticket, branch and worktree — for its member, its role or another
    /// member (`how`). `operation` makes retries idempotent: the same key twice
    /// is one recovery.
    Requeue {
        squad: SquadName,
        ticket: TicketId,
        operation: String,
        #[serde(default)]
        how: Recovery,
    },
    /// The person drops a ticket. `by`: who dropped it when it was not the
    /// person (a host's operator, its own checks: "equipe"); every line about
    /// it then names them instead of saying "You cancelled".
    Cancel {
        squad: SquadName,
        ticket: TicketId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        /// Why, as a short plain token ([`TicketCancel::why`]): `equipe`
        /// (equipe's own check closed it), `stuck` (the team could not get it
        /// done). Kept on the ticket's record; the platform reads it to give
        /// back what failed work cost.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
    },
    /// The person puts a ticket of their own on the board, ready (`todo`).
    /// Answered by [`Event::TicketChanged`]; the PM and its owner are told.
    CreateTicket { squad: SquadName, draft: TicketDraft },
    /// The person stops a kind of work ([`requests::Stop`]): the open tickets
    /// of request `request` — or of ticket `ticket`'s chain — are cancelled,
    /// and new tickets of it are turned away until they lift it. `words`:
    /// what it is, in their words (empty: the request's or ticket's title).
    /// Answered by [`Event::StopsChanged`].
    StopWork {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<requests::RequestId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<TicketId>,
        #[serde(default)]
        words: String,
        /// Who stops it: `None` the person; `Some("equipe")` equipe itself,
        /// setting work aside while the team's credits ran out (the cloud's
        /// credit return). equipe's own stop is never shown as the person's
        /// ("You cancelled …"), and the PM is not told to answer for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// The person lifts a stop: that work may be put on the board again.
    /// `by`: as in [`Command::StopWork`].
    LiftStop {
        squad: SquadName,
        stop: requests::StopId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// The person takes back a stop they just made ("Undo"): it is lifted,
    /// and the tickets it cancelled go back on the board, to go on from the
    /// work their branches kept. Answered by [`Event::StopsChanged`].
    /// `by`: as in [`Command::StopWork`].
    UndoStop {
        squad: SquadName,
        stop: requests::StopId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// The person changes a ticket's fields. Refused (an [`Event::Error`]) when
    /// a change doesn't make sense: a dependency loop, a member nobody is,
    /// a project the squad hasn't, work under way moved to another project.
    /// The PM and the members it concerns are told what changed.
    EditTicket { squad: SquadName, ticket: TicketId, changes: TicketEdit },
    /// The same change to several tickets at once (the person chose them):
    /// each checked as [`Command::EditTicket`] is, those that can't take it
    /// left as they are, and the PM told once for all of them.
    EditTickets { squad: SquadName, tickets: Vec<TicketId>, changes: TicketEdit },
    /// The person moves a ticket on the board: to `status` (each move means
    /// what its button would — to done accepts, to cancelled cancels, a
    /// proposal to todo takes it on; see `equipe_core::board::move_rule`), and
    /// within its column before `before` (`None`: last).
    MoveTicket {
        squad: SquadName,
        ticket: TicketId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<TicketStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<TicketId>,
    },
    /// The person writes on a ticket: kept in its record, and passed to the
    /// member on it (or its owner) and the PM with their next message.
    CommentTicket { squad: SquadName, ticket: TicketId, text: String },
    /// A ticket's record, oldest first: answered by [`Event::TicketHistory`].
    TicketHistory { squad: SquadName, ticket: TicketId },
    /// Set how much members may do on their own: the squad's default, or one
    /// member's (`member`); `mode: None` puts a member back on the squad's default.
    SetMode { squad: SquadName, member: Option<String>, mode: Option<Mode> },
    /// The person answers a member's request for permission.
    Decide {
        squad: SquadName,
        approval: u64,
        decision: Decision,
        /// What the person wrote with their answer: why not, what instead, or
        /// what to mind — the member reads it with the answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        words: Option<String>,
        /// Decided in words on a device that made sure of them itself (a
        /// phone's call mode): how, and the confirming words — kept in the
        /// log, never what lets it through. Left out: a card's click.
        #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
        said: Option<by_words::Said>,
    },
    /// The person's answers to a member's questions ([`Event::QuestionsAsked`]),
    /// one per question in order — an empty one skips it. They go to the member
    /// as its next message. Answered by [`Event::QuestionsClosed`].
    /// `about` as [`Command::Submit`]'s.
    AnswerQuestions {
        squad: SquadName,
        id: u64,
        answers: Vec<decide::Answer>,
        #[serde(default, deserialize_with = "about::read", skip_serializing_if = "Option::is_none")]
        about: Option<Option<String>>,
    },
    /// The person closes a member's questions without answering: the member is
    /// told to go on without them.
    DismissQuestions { squad: SquadName, id: u64 },
    /// The person approves a change to the team the PM proposed
    /// ([`Event::TeamChangeProposed`]): the members join as `/add` brings
    /// them in, or the member leaves as `/close` lets it go. Only ever the
    /// person's: no agent sends it. Answered by [`Event::TeamChangeClosed`].
    ApproveTeamChange { squad: SquadName, id: u64 },
    /// The person says no to it: nothing changes, and the PM is told.
    DeclineTeamChange { squad: SquadName, id: u64 },
    /// A screen read the person's own words ("accept them all", "accept T-1 and
    /// T-3") as plainly accepting, merging or sending back handed-in work:
    /// the card to confirm it goes up in the conversation `session` at once,
    /// as [`Event::AcceptProposed`] — before the member there even answers,
    /// and the PM then proposes nothing twice. Only a card: nothing is accepted.
    ProposeAccept {
        squad: SquadName,
        session: SessionId,
        verdict: accept::Verdict,
        tickets: Vec<TicketId>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        note: String,
    },
    /// The person confirms a proposal to accept ([`Event::AcceptProposed`]),
    /// for the tickets they kept on its card: the daemon runs, for each, what
    /// the board's buttons send — [`Command::Accept`], then [`Command::Merge`]
    /// when `merge` says so, or [`Command::Reopen`] with its note. Only ever
    /// the person's: no agent sends it. Answered by [`Event::AcceptClosed`].
    /// `said` as [`Command::Decide`]'s.
    ConfirmAccept {
        squad: SquadName,
        id: u64,
        tickets: Vec<accept::Confirmed>,
        #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
        said: Option<by_words::Said>,
    },
    /// The person says no to it: nothing changes, and the PM is told.
    DeclineAccept { squad: SquadName, id: u64 },
    /// The person's own message, from a composer of equipe's — typed,
    /// dictated or said: read by equipe for a decision in words
    /// ([`by_words`]) before it goes on, as [`Command::Submit`] (or, `later`,
    /// [`Command::SubmitLater`]), to the member. An answer to a words request
    /// waiting ([`Event::WordsLive`]) is equipe's and goes no further.
    /// `all`: ignored — whether high risk goes by words is the daemon's own
    /// setting ([`Command::SetWordsAll`]); kept on the wire for screens that
    /// send it. `pasted`: some of the text was pasted, so none of it decides.
    /// `device`: the paired phone it came from — set by the daemon's phone
    /// link, never by the phone. `nonce`: the screen's own key for this
    /// message, the same each time it is sent again (after a reconnect, or
    /// the person's retry): one the daemon has taken already goes no further,
    /// so a message is acted on once however often it is sent. An older
    /// screen sends none.
    Say {
        squad: SquadName,
        session: SessionId,
        text: String,
        #[serde(default)]
        via: by_words::Via,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        all: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        later: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pasted: bool,
        #[serde(default, deserialize_with = "about::read", skip_serializing_if = "Option::is_none")]
        about: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nonce: Option<u64>,
        /// Files sent with the message, inline: the daemon keeps each in its
        /// uploads and tells the member where it is (`[image: path]`, …).
        /// At most [`ATTACHMENTS_MAX`], each at most [`ATTACHMENT_MAX_BYTES`];
        /// a message over either is refused with an [`Event::Error`].
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Attachment>,
        /// Not the person's words but the platform's (a monitor's nudge, a
        /// system notice): the member gets it as it would any message, but
        /// it is recorded as [`Event::SystemMessage`] — [`Entry::System`] —
        /// which a screen for the person leaves out. Never read for a
        /// decision in words, never counted as the person being active.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        system: bool,
    },
    /// The undo (or, counting down, the cancel) on a words request: nothing
    /// of it happens. Answered by [`Event::WordsClosed`].
    UndoWords { squad: SquadName, id: u64 },
    /// The log of decisions made in words, newest first: answered by
    /// [`Event::WordsLog`].
    WordsLog { squad: SquadName },
    /// The log of decisions made in words, emptied: answered by an empty
    /// [`Event::WordsLog`]. The Mac's screens only.
    ClearWordsLog { squad: SquadName },
    /// "All by words" for the squad: the person's words decide high-risk
    /// requests too, read back and confirmed. Kept by the daemon; the Mac's
    /// screens only — never a phone, never a message. Answered by
    /// [`Event::WordsAllChanged`].
    SetWordsAll { squad: SquadName, on: bool },
    /// How many extra members of a role equipe may bring in when several of
    /// its tickets are ready at once; 0 brings in none.
    Scale { squad: SquadName, extra: usize },
    /// Start a member's next conversation at its desk afresh: carrying a short
    /// summary of the last one (`summary`), or clean. Its memory and the board
    /// carry over either way.
    Refresh { session: SessionId, summary: bool },
    /// The project the person is looking at, by name — new work goes there
    /// unless they say otherwise; `None`: all of the squad's projects.
    Focus { squad: SquadName, project: Option<String> },
    /// The squad's projects, by app name, that the person archived or
    /// deleted: set aside until they are restored. Nothing of theirs reaches
    /// a member's context (the PM's overview of the projects, what waits on
    /// the person, the person's requests) and nothing of theirs is told to
    /// the person as waiting. Replaces the list sent before (empty: none).
    /// Kept in memory: the host sends it again after a restart.
    SetAside { squad: SquadName, apps: Vec<String> },
    /// The person opens a new conversation with the squad's PM — its own,
    /// beside the PM's others — about `project` (`None`: the whole squad).
    /// `session` names it, as for [`Command::Start`]. Answered with
    /// [`Event::LaneOpened`], `kept`. Sent again for one made already (a
    /// screen that lost the line before it heard back): nothing more.
    NewConversation { squad: SquadName, session: SessionId, project: Option<String> },
    /// A conversation with the PM moves to another project (`None`: the
    /// whole squad): what is said there from now on is about it.
    MoveConversation { session: SessionId, project: Option<String> },
    /// The person names a conversation with the PM in `squad` themselves:
    /// `title`, at most [`CONVERSATION_TITLE_MAX`] characters once its spaces
    /// are made one. Answered with [`Event::ConversationTitle`], or
    /// [`Event::ConversationRenameRefused`] (no such conversation there, an
    /// empty or too long name, a write that failed). A name given this way is
    /// never replaced by one equipe makes up.
    RenameConversation { squad: SquadName, session: SessionId, title: String },
    /// A conversation with the PM is put away: it leaves the list.
    CloseConversation { session: SessionId },
    /// A conversation with the PM is pinned, or let go: a pinned one is never
    /// put away by [`Command::SetAutoPutAway`]'s tidying. Answered with
    /// [`Event::ConversationPinned`].
    PinConversation { session: SessionId, pinned: bool },
    /// Turn the squad's automatic tidying of conversations on or off (on
    /// unless the person turned it off): one with no activity for days, nothing
    /// running, asked or waiting, and not pinned is put away — kept, listed,
    /// to be taken up again. Answered with [`Event::AutoPutAwayChanged`].
    SetAutoPutAway { squad: SquadName, on: bool },
    /// A conversation put away is taken up again, as it was left: answered
    /// with [`Event::LaneOpened`] and [`Event::ConversationBack`].
    ReopenConversation { squad: SquadName, session: SessionId },
    /// The person adds a project to the squad: a folder on the daemon's
    /// machine (a git repository; one with no history yet is started as one).
    /// Answered with [`Event::ProjectsChanged`], or an error saying why not.
    AddProject { squad: SquadName, path: PathBuf },
    /// The person takes a project off the squad: its folder, tickets and
    /// branches stay where they are. Answered with [`Event::ProjectsChanged`].
    RemoveProject { squad: SquadName, path: PathBuf },
    /// The person makes one of the squad's projects its HQ — where the
    /// operations across its products live — or none (`None`). Answered with
    /// [`Event::ProjectsChanged`].
    SetHq { squad: SquadName, path: Option<PathBuf> },
    /// The person deletes the squad: its members stop, its journal closes,
    /// and what can be made again goes at once — the worktrees its tickets
    /// used and no other squad's ticket does (their branches stay), its build
    /// cache, and build output in its folder. The rest of its folder — board,
    /// history, memory, home — moves to
    /// `<equipe home>/deleted/<squad>-<YYYYMMDD-HHMMSS>`, from where moving it
    /// back restores it, for a week; `purge` deletes that too, now. The
    /// projects' checkouts are never touched. Answered, to every screen, with
    /// [`Event::SquadDeleted`] or [`Event::SquadNotDeleted`].
    DeleteSquad {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        purge: bool,
    },
    /// The person makes a routine (`id` 0) or changes one: regular work the
    /// PM is handed on its schedule. Answered with [`Event::RoutinesChanged`].
    SaveRoutine { squad: SquadName, routine: routines::Routine },
    DeleteRoutine { squad: SquadName, id: u32 },
    /// The person runs a routine now, off its schedule.
    RunRoutine { squad: SquadName, id: u32 },
    /// The person turns on a routine the PM proposed
    /// ([`Event::RoutineProposed`]): saved as their own [`Command::SaveRoutine`]
    /// would save it. Only ever the person's: no agent sends it. Answered by
    /// [`Event::RoutineProposalClosed`].
    ApproveRoutine { squad: SquadName, id: u64 },
    /// The person says no to it: nothing is saved, and the PM is told.
    DeclineRoutine { squad: SquadName, id: u64 },
    /// The person pauses one of the squad's signals (`on` false) or starts it
    /// again. Only ever the person's. Answered by [`Event::SignalsChanged`].
    SetSignalOn { squad: SquadName, project: String, name: String, on: bool },
    /// How long the board may lie empty — nothing to do, under way or
    /// waiting — before the PM is woken to propose what's next, in hours;
    /// 0 turns it off. Answered by [`Event::IdleWakeChanged`].
    SetIdleWake { squad: SquadName, hours: u32 },
    /// How the squad escalates what stays a bottleneck, and its quiet hours.
    /// Answered by [`Event::NotifyChanged`].
    SetNotify { squad: SquadName, settings: importance::NotifySettings },
    /// The person rests a member (`resting`) or wakes it again. A resting
    /// member takes no new work: the board hands it nothing and no run of
    /// its opens. What it works on now finishes, unless `stop`: then its runs
    /// are stopped too. Kept in the squad's journal; only ever the person's.
    /// `why`: what put it on hold or lifted that, in a few plain English
    /// words, when a platform did (its team ran out of credits; credits are
    /// back) — the PM is told it with the change, so it never goes on from
    /// an older reason. Answered by [`Event::RestingChanged`].
    SetResting {
        squad: SquadName,
        member: String,
        resting: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stop: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<String>,
    },
    /// The person pins a ticket to watch on the Status screen, or lets it go.
    /// Kept in the squad's journal; only ever the person's. The Status
    /// screen's next answer ([`rpc::SQUAD_STATUS`]) lists it.
    WatchTicket { squad: SquadName, ticket: TicketId, watch: bool },
    /// The person saves a login for members to sign in with (new, or a
    /// change): its password to the Keychain, the rest to every screen
    /// ([`Event::Logins`]).
    SaveLogin { draft: vault::LoginDraft },
    DeleteLogin { id: u32 },
    /// The person takes back an "always" for a login: a squad's name, or
    /// [`vault::EVERY_SQUAD`] (an old `squad/member` is taken as its squad).
    ForgetLoginAllowance { id: u32, who: String },
    /// The person lets members use a login without asking: in squad `who`,
    /// or in every squad ([`vault::EVERY_SQUAD`]).
    AllowLogin { id: u32, who: String },
    /// The person lets equipe sign in with a login by itself when a member's
    /// browser is logged out of its site ([`vault::Login::auto`]), or stops it.
    SetLoginAuto { id: u32, auto: bool },
    /// The person answers equipe's offer to keep a login ([`Event::LoginOffered`])
    /// with "not now", or `never` for that site. Saving it is a [`Command::SaveLogin`],
    /// which closes the offer too.
    DismissLoginOffer { id: u64, never: bool },
    /// Every screen's list of logins, again.
    Logins,
    /// The person sets what equipe may do by itself around a login's sign-in
    /// ([`vault::Autopilot`]): its switches only — whether a seed or passkey
    /// is kept is equipe's to say.
    SetLoginAutopilot { id: u32, autopilot: vault::Autopilot },
    /// The person keeps a login's authenticator seed (an `otpauth://` address
    /// or the bare base32 secret), or takes it away (`None`). To the secret
    /// store only; never shown again.
    SetLoginTotp { id: u32, secret: Option<secrets::SecretValue> },
    /// The person asks equipe to read the authenticator QR code the site shows
    /// in equipe's browser (its own tab on the login's site), and keep its seed.
    ScanLoginTotp { id: u32 },
    /// The person registers equipe's own passkey for a login's site: equipe's
    /// browser answers the site's "add a passkey" as a separate device, and the
    /// key is kept in the secret store.
    RegisterLoginPasskey { id: u32 },
    /// The person drops equipe's passkey for a login (revoke it on the site too).
    ForgetLoginPasskey { id: u32 },
    /// The person connects the mailbox sites' codes come to (`None`: forgets it).
    SaveMailbox { mailbox: Option<vault::MailboxDraft> },
    /// The person lets equipe read sites' codes from Messages on this Mac, or stops it.
    SetSmsCodes { on: bool },
    /// Hours between keep-alive looks at sites that have it on; 0 stops them.
    SetKeepAlive { hours: u32 },
    /// The person keeps a command-line credential ([`vault::CliLogin`]), or changes one.
    SaveCliLogin { draft: vault::CliLoginDraft },
    DeleteCliLogin { id: u32 },
    /// Login autopilot's state again ([`Event::Autopilot`]).
    Autopilot,
    /// The person sets where a login may be used without asking, in one
    /// change: exactly `squads` (names, or [`vault::EVERY_SQUAD`]); empty,
    /// it asks every time. Answered by [`Event::Logins`].
    SetLoginScope { id: u32, squads: Vec<String> },
    /// The person takes back a "Never for this site": equipe may offer to keep
    /// a login there again. Answered by [`Event::LoginInsights`].
    ForgetNeverOffer { site: String },
    /// Why members sent the person to sign in over the last `days` days (7 or
    /// 30), from every squad's record, and the sites never offered: answered
    /// by [`Event::LoginInsights`]. Read-only — counts, hosts and causes.
    LoginInsights { days: u32 },
    /// The person adds a browser profile — another person's accounts in a
    /// Chrome of their own — or names one again ([`Event::BrowserProfiles`]).
    SaveBrowserProfile { profile: BrowserProfile },
    /// The person drops a browser profile: members stop getting its browser.
    DeleteBrowserProfile { name: String },
    /// Every screen's list of browser profiles, again.
    BrowserProfiles,
    /// The person typed what a member asked for with `ask_secret`: saved to
    /// its file on the daemon's machine, never shown to the member.
    SaveSecret { squad: SquadName, id: u64, values: Vec<secrets::SecretValue> },
    /// The person won't give it (now): the member is told.
    DismissSecret { squad: SquadName, id: u64 },
    /// The person pasted the code a CLI sign-in card waits for
    /// (`cli_sign_in`): written to the waiting process, never kept.
    SubmitCliSignInCode { squad: SquadName, id: u64, code: cli_signin::PastedCode },
    /// "Get a new link": the sign-in runs again, from the start.
    RestartCliSignIn { squad: SquadName, id: u64 },
    /// The person won't sign in (now): the process stops and the member is told.
    CancelCliSignIn { squad: SquadName, id: u64 },
    /// "Fill code from email" on a verification card ([`Event::VerificationChanged`]):
    /// the daemon reads the matching mail from the connected mailbox and types
    /// the code into the member's page. Only ever the person's click; the code
    /// goes nowhere but that page.
    FillVerificationCode { squad: SquadName, id: u64 },
    /// "I'll type it": the card closes and the page's code field takes the
    /// person's typing in the hand-off view.
    TypeVerificationCode { squad: SquadName, id: u64 },
    /// The person connects Gmail as the mailbox verification codes are read
    /// from (read-only access, `gmail.readonly`): the daemon opens Google's
    /// consent page in the person's own browser ([`Event::MailboxConnect`]).
    /// `client`: an OAuth client of their own, where this build has none.
    ConnectGmail {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<vault::GmailClient>,
    },
    /// The person disconnects Gmail: the kept grant is dropped from the
    /// secret store (revoke it in their Google Account too).
    DisconnectGmail,
    /// The person starts a key card themselves, from Logins › Connections: the
    /// daemon puts the catalog service `service`'s card (`SecretAsk::store`)
    /// on every screen — answered by [`Event::SecretAsked`]. No member waits
    /// on it. Saving goes through [`Command::SaveSecret`].
    RequestServiceKey { squad: SquadName, service: String },
    /// The person connects an outside MCP server to the squad (or changes one
    /// of the same name), from Logins › Connections, `equipe mcp add`, or the
    /// PM's approval card: kept in the squad's settings and given to the
    /// members of its roles from their next turn. `sign_in`: once its status
    /// is known, the engines where it needs a sign-in get the sign-in card.
    /// Answered by [`Event::McpServers`].
    AddMcpServer { squad: SquadName, server: mcp_servers::McpServer, #[serde(default)] sign_in: bool },
    /// The person takes an outside MCP server off the squad: members stop
    /// getting it, and the engines' own sign-in for it is cleared where no
    /// other squad uses the same server.
    RemoveMcpServer { squad: SquadName, name: String },
    /// The person turns an outside MCP server off (kept, given to no one) or on again.
    SetMcpServerEnabled { squad: SquadName, name: String, on: bool },
    /// The person signs in to an outside MCP server: the engines' own sign-in
    /// runs on the daemon's machine, on a sign-in card ([`Event::CliSignInChanged`]).
    SignInMcpServer { squad: SquadName, name: String },
    /// Look again at where the squad's outside MCP servers stand, through each
    /// engine's own tool: answered by [`Event::McpServers`].
    CheckMcpServers { squad: SquadName },
    /// Every squad's keys, tokens and passwords members kept (`secret_save`):
    /// answered by [`Event::SquadSecrets`]. Names and facts only, never a value.
    SquadSecrets,
    /// The person changes where a kept key may be used: exactly `projects`
    /// (names; empty for work on no project), or on any project (`any_project`),
    /// which skips the first-use question. Answered by [`Event::SquadSecrets`].
    SetSquadSecretProjects { squad: SquadName, name: String, projects: Vec<String>, any_project: bool },
    /// The person deletes a kept key, from the secret store too.
    DeleteSquadSecret { squad: SquadName, name: String },
    /// The person asks to see a kept key once: answered by [`Event::SquadSecretRevealed`],
    /// carrying `ask` back. Never to a phone.
    RevealSquadSecret { squad: SquadName, name: String, ask: u64 },
    /// The screen watches `session`'s browser (`None`: none): equipe sends it
    /// a picture of the page every moment or so ([`Event::BrowserFrame`]).
    WatchBrowser { squad: SquadName, session: Option<SessionId> },
    /// The model a member's turns run on from now — any its engine offers.
    /// Its conversation carries on.
    SetModel { session: SessionId, model: String },
    /// The models `engine` offers on the daemon's machine, as its own tool
    /// lists them: answered, to every screen, by [`Event::Models`]. A daemon
    /// that predates it says nothing, and the screen offers what it knows.
    Models { engine: Engine },
    /// The model and effort a new member of a role starts with on an engine
    /// (both `None`: equipe's recommendation again). Kept for the squad;
    /// answered by [`Event::RoleModelsChanged`].
    SetRoleModel { squad: SquadName, default: RoleModel },
    /// Members' browsers open on screen (`show`) or run hidden: one member's,
    /// or (`member: None`) everyone's. Kept for the squad.
    ShowBrowser { squad: SquadName, member: Option<String>, show: bool },
    /// The person takes the Mac's screen back from the members (`open: false`,
    /// `/desktop stop`): whoever had it loses it at once and nobody gets it
    /// until they open it again (`open: true`, `/desktop resume`). For every squad.
    Desktop { open: bool },
    /// Whether members can work the desktop apps of the daemon's machine:
    /// answered by [`Event::DesktopReady`]. `guide`: also ask macOS for the
    /// desktop helper's permissions there (its prompts, and System Settings
    /// open at the pane to switch) — what the person does once, at that machine.
    DesktopCheck {
        #[serde(default)]
        guide: bool,
    },
    /// The person answers the desktop setup equipe runs by itself
    /// ([`DesktopSetup`]): try again after a failure, or put its card away.
    DesktopAuto { action: DesktopAutoAction },
    /// Whether members may act in desktop apps through the accessibility
    /// tree while the Mac's screen is locked (an unattended Mac). Physical
    /// input still waits for an unlocked screen. The person's; answered by
    /// [`Event::DesktopReady`].
    DesktopLocked { on: bool },
    /// Whether the squad's empty composer offers a guess at the person's next
    /// message after a member answers them ([`Event::Suggestion`]). On unless
    /// turned off; kept for the squad.
    Suggestions { squad: SquadName, on: bool },
    /// Take back a memo left while the member works ([`Event::MessageQueued`])
    /// before it is delivered — or a steer ([`Event::SteerQueued`]) it hasn't
    /// read yet: the first one with this text. Answered by
    /// [`Event::MemoWithdrawn`]; nothing when it was delivered (or read) already.
    Unqueue { session: SessionId, text: String },
    /// Have what waits for a member read now — never by stopping its turn.
    /// At work: its memos go in as steers (each [`Event::MemoWithdrawn`],
    /// then [`Event::SteerQueued`]) — `texts` first, in that order, then any
    /// others — read at its next step with the steers already sent, and a
    /// command it runs now is stopped (as [`Command::StopCommand`]) so that
    /// step comes at once; the member weighs what it reads and decides what
    /// to do. An engine that can't read mid-turn keeps them for the turn's
    /// end. With no turn under way, they go to it at once, together, as one
    /// message: [`Event::QueueSent`], then the message.
    SendNow {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        texts: Vec<String>,
    },
    /// Stop the command the member's engine runs now, as the daemon last
    /// looked at it ([`Event::CommandWatch`]): its processes end, and only
    /// those — never the engine, never anything not under it. The engine
    /// hears the command failed and goes on with its turn, reading at its
    /// next step what the person said meanwhile. Nothing when no command runs.
    StopCommand { session: SessionId },
    /// Stop one of the member's subagents — one the daemon watches: an
    /// equipe helper, or a subagent of Codex's own — and only it. The member
    /// hears it stopped (a helper hands in what it had) and goes on with its
    /// turn. Nothing when it isn't at work, or its engine can't stop it alone.
    StopSubagent { session: SessionId, id: String },
    /// A side chat about `passage`, a stretch of `session`'s conversation the
    /// person selected ([`side_chat`]): it knows the conversation so far and
    /// the passage, reads the member's files and (where its engine can) the
    /// web, changes nothing, and nothing said in it reaches the conversation.
    /// `side` is the screen's own id for it. Answered by
    /// [`Event::SideChatOpened`]; nothing runs until its first message.
    StartSideChat { session: SessionId, side: SideChatId, passage: String },
    /// The person's message in side chat `side`: its next turn. The
    /// conversation and passage come again, so a side chat the daemon let go
    /// (idle, or the daemon restarted) starts over from them.
    SideChatSubmit { session: SessionId, side: SideChatId, passage: String, text: String },
    /// The side chat is closed: its turn under way stops, and it is let go.
    CloseSideChat { side: SideChatId },
    /// How hard a member thinks from its next turn: Claude Code's `--effort`
    /// (`low` · `medium` · `high` · `xhigh` · `max`), Codex's reasoning effort
    /// (`minimal` · `low` · `medium` · `high`). `None`: the engine's default.
    SetEffort { session: SessionId, effort: Option<String> },
    /// The browser panel moves a tab of the shared Chrome: back, forward,
    /// reload, stop — or to `url`, an address or words to search.
    BrowserNav { page: u64, action: BrowserNavAction, url: Option<String> },
    /// A tab of the person's own in the shared Chrome, at `url` (blank without
    /// one). Answered by [`Event::BrowserTabs`] for the person's lane (`""`).
    BrowserNewTab {
        url: Option<String>,
        /// In another browser profile's Chrome (its lane `#name`); `None`: the main one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    BrowserCloseTab { page: u64 },
    /// The person takes a member's browser (`lane`, as [`Event::BrowserTabs`]
    /// names it) into their own hands, or gives it back. While they have it the
    /// member's browser tools wait; given back, the member is told.
    BrowserControl { lane: String, take: bool },
    /// The person signed in in a sign-in view of their screen
    /// ([`Event::BrowserWindow`] with a `view`): the cookies of the sites they
    /// visited there, for `lane`'s browser, sent just before Done. `failed`: the
    /// view couldn't open on that screen. Only a hand-off in progress takes them.
    BrowserCookies {
        lane: String,
        /// The hosts the view visited, sign-in redirects included.
        #[serde(default)]
        hosts: Vec<String>,
        #[serde(default)]
        cookies: Vec<HandoffCookie>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        failed: bool,
    },
    /// The person answers a page's `alert`, `confirm` or `prompt` (`text`).
    BrowserDialog { page: u64, accept: bool, text: Option<String> },
    /// The real Chrome window, with `page` in front — beside the app when
    /// `bounds` says where (screen points) — for what a picture can't do.
    BrowserPopOut { page: u64, bounds: Option<ScreenBounds> },
    /// The person signs in to a site in equipe's own browser — what `equipe
    /// browser <url>` does: `url` is a site or an address (`github.com`,
    /// `https://github.com/login`), blank for
    /// the page of common sites. The daemon opens it where the person is: in
    /// the browser panel of an attached screen (`window` false) or as the
    /// separate Chrome window on the daemon's Mac (`window` true, or no screen
    /// attached) — and follows the page until the sign-in is done, then offers
    /// to keep the login. Answered by [`Event::BrowserSignIn`].
    BrowserSignIn {
        url: String,
        /// Ask for the separate Chrome window even where a panel is attached.
        #[serde(default)]
        window: bool,
    },
    /// Who the shared Chrome is signed in to `site` as (a hosted team's
    /// Accounts page). Answered by [`Event::BrowserAccount`].
    BrowserAccount { site: String },
    /// The person signs the shared Chrome out of `site`: its cookies leave the
    /// browser, the sign-ins file and every squad's kept sign-ins. Answered by
    /// [`Event::BrowserAccount`] (`signed_in` false).
    BrowserSignOut { site: String },
    /// The person switched their screen to `lang` (`ko`, `zh-Hant`): what equipe
    /// says to them from now on is in it, as when a screen says hello.
    Language { lang: String },
    /// The person takes back one of the squad's "always allow" rules (an
    /// answer of [`Decision::Always`]): that kind of thing asks again. Answered
    /// by [`Event::Allowed`].
    Disallow { squad: SquadName, rule: String },
    /// Pair a phone (the equipe app) with the daemon's machine: a code opens
    /// at the relay. Answered, to this screen only, by [`Event::PairOffer`]
    /// (then [`Event::PairAsked`], [`Event::Paired`]) or [`Event::PairEnded`].
    /// Asked again while a code is open, the old code closes and a new one opens.
    PairStart,
    /// The person's answer to [`Event::PairAsked`]: pair that phone, or not.
    PairAnswer { approve: bool },
    /// The person closed the pairing: the code stops working.
    PairCancel,
    /// The phones paired with the daemon's machine: answered by [`Event::Devices`].
    Devices,
    /// Forget a paired phone (its `id` in [`Event::Devices`]): it can't reach
    /// the daemon again. Answered by [`Event::Devices`].
    Unpair { device: String },
    /// Look at what uses the disk ([`disk`]): answered by [`Event::DiskReport`].
    DiskScan,
    /// Where an engine's plan went over `span` ([`plan_use`]): answered, to
    /// every screen, by [`Event::PlanUse`]. Only reads.
    PlanUse { engine: Engine, span: plan_use::Span },
    /// Give back the space of these items of the daemon's last look (their
    /// `id`s): only the ones it may remove, looked at again first. Answered by
    /// [`Event::DiskCleaned`], then a fresh [`Event::DiskReport`].
    DiskClean { ids: Vec<String> },
    /// Clear one item of the daemon's last look that isn't equipe's (a cache
    /// of the Mac's, a project's build output) with the command that look
    /// lists for it — never a command the screen sends — as the person said
    /// yes to. Answered by [`Event::DiskCleaned`], then a fresh report.
    DiskRun { id: String },
    /// Where each engine stands on the daemon's machine: answered, to every
    /// screen, by [`Event::Engines`].
    Engines,
    /// Sign `engine` in on the daemon's machine, with its own command-line
    /// tool (`codex login`, `claude auth login`), whose login it keeps and
    /// equipe never reads. `device`: with a one-time code the screen shows,
    /// for a browser on another machine (`codex login --device-auth`); else
    /// the browser opens on the daemon's machine. Claude Code's sign-in opens
    /// the browser there too and also gives a page to open anywhere, whose
    /// code the person pastes back ([`SignInStep::Paste`]). Answered, to
    /// every screen, by [`Event::SignIn`].
    SignIn {
        engine: Engine,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        device: bool,
    },
    /// Stop the sign-in under way: answered by [`SignInStep::Cancelled`].
    SignInCancel { engine: Engine },
    /// The code the sign-in page showed, as the person pasted it on a screen
    /// ([`SignInStep::Paste`]): written once to the tool's own prompt, never
    /// kept or logged.
    SignInCode { engine: Engine, code: String },
    /// Look again at why `engine` can't serve its members on the daemon's
    /// machine: answered, to every screen, by [`Event::EngineAuth`].
    CheckEngine { engine: Engine },
    /// The daemon runs outside the Mac's login session
    /// ([`AuthState::OutsideLogin`]): it stops, and its login service starts
    /// it again inside, where the Keychain is. Only ever the person's.
    MoveIntoLogin,
    /// Install `engine`'s command-line tool on the daemon's machine with its
    /// maker's own installer (no Node needed), as the person asked from a
    /// screen. Answered, to every screen, by [`Event::EngineInstall`], then
    /// [`Event::Engines`].
    InstallEngine { engine: Engine },
    /// Save the person's Nebius Token Factory key on the daemon's machine
    /// (`None`: forget it), for members and reviews to use from now on.
    /// Answered, to every screen, by [`Event::Nebius`] — never with the key.
    SetNebiusKey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// The model providers connected on the daemon's machine, each with the
    /// models it lists: answered, to every screen, by [`Event::Providers`].
    /// Each provider not looked at yet is asked for its models then.
    Providers,
    /// Connect a model provider on the daemon's machine: one of equipe's
    /// presets (`openrouter`, `groq`, `ollama`…) or `other`, an
    /// OpenAI-compatible server at `base_url`. Its key, when it needs one, is
    /// kept in a file there only the person can read — never sent back,
    /// never logged. Answered by [`Event::Providers`], then by
    /// [`Event::ProviderTested`] once its models are listed.
    AddProvider {
        preset: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<secrets::SecretValue>,
    },
    /// List a connected provider's models again (`GET /models`): answered
    /// by [`Event::ProviderTested`].
    TestProvider { id: String },
    /// Forget a provider and its saved key. Members set to one of its
    /// models say so at their next turn.
    RemoveProvider { id: String },
    /// Sign `engine` out with its own tool's own command (`codex logout`,
    /// `claude auth logout`), at once — turns running meanwhile fail for want
    /// of a sign-in and carry on once it is back. equipe never reads the
    /// login itself. Answered by [`Event::Engines`].
    SignOut { engine: Engine },
    /// Sign `engine` out once the members mid-turn on it have finished that
    /// turn (their turn is never cut off by the login going): until then
    /// [`EngineStatus::sign_out_after_turns`] says it is waiting. With no one
    /// mid-turn it signs out at once, as [`Command::SignOut`]. Answered by
    /// [`Event::Engines`].
    SignOutAfterTurns { engine: Engine },
    /// Drop a [`Command::SignOutAfterTurns`] still waiting for turns to end.
    SignOutCancel { engine: Engine },
    /// How the squad moves members between engines as their plans run low
    /// ([`engines::Switching`]). Answered by [`Event::EngineSwitchingChanged`].
    SetEngineSwitching { squad: SquadName, mode: engines::Switching },
    /// The person lets the PM accept and merge the team's handed-in work
    /// itself (`on`, the default), putting to them only what needs them — or
    /// keeps every acceptance for themselves.
    SetPmAccepts { squad: SquadName, on: bool },
    /// The squad's autonomy policy: how far members go on their own with one
    /// kind of thing ([`autonomy::Policy::set`]; the floor always asks).
    /// Answered by [`Event::AutonomyChanged`].
    SetAutonomy { squad: SquadName, kind: autonomy::Kind, level: autonomy::Level },
    /// How long a decide-and-tell choice waits for the person, in minutes
    /// (0: at once). Answered by [`Event::AutonomyChanged`].
    SetAutonomyWindow { squad: SquadName, minutes: u32 },
    /// The squad's autonomy mode ([`autonomy::Autonomy`]): `Full` is for
    /// non-developers — internal matters proceed without asking, outward and
    /// irreversible ones still ask. The person's own setting; a member never
    /// sends it. Answered by [`Event::AutonomyChanged`].
    SetAutonomyMode { squad: SquadName, mode: autonomy::Autonomy },
    /// "Allow for this kind": allow request `approval` and grant the
    /// standing allowance its card offered, for `days`. The person's own tap.
    AllowKind { squad: SquadName, approval: u64, days: u32 },
    /// Take a standing allowance back: requests in its scope ask again.
    RevokeAllowance { squad: SquadName, id: u64 },
    /// Open a choice a member took on its recommendation (decide-and-tell)
    /// again, for the person to choose themselves.
    ReopenAutoPick { squad: SquadName, set: u64 },
    /// Whether the squad's members land their own work once its gates pass
    /// and nothing in it needs a person (on, the default, where the PM
    /// accepts the team's work), the PM looking after the fact.
    SetSelfLand { squad: SquadName, on: bool },
    /// Undo work a member landed itself, from the digest: its revert goes to
    /// the front of its member's queue as a ticket.
    RevertLanded { squad: SquadName, ticket: TicketId },
    /// How many subagents each member of the squad runs at once, where its
    /// engine has them: given to the engine and said in its charter. `None`:
    /// each engine's own ([`engine_subagents_at_once`]), nothing given to it.
    /// Answered by [`Event::SubagentsAtOnceChanged`].
    SetSubagentsAtOnce { squad: SquadName, at_once: Option<u32> },
    /// How many tickets the squad works at once ([`lanes::Parallel`]): by
    /// the plans' usage, or max at the person's caps. Answered by
    /// [`Event::ParallelChanged`].
    SetParallel { squad: SquadName, parallel: lanes::Parallel },
    /// Whether equipe picks each ticket's model and effort
    /// ([`tiers::ModelChoice`]). Answered by [`Event::ModelChoiceChanged`].
    SetModelChoice { squad: SquadName, choice: tiers::ModelChoice },
    /// The person sets a ticket's tier: `tier` for its next lanes (raised
    /// or lowered — their call), `pinned` to keep escalation off it. `None`
    /// with `pinned` false gives it back to equipe. Answered by
    /// [`Event::TicketChanged`].
    SetTicketTier { squad: SquadName, ticket: TicketId, tier: Option<tiers::ModelTier>, pinned: bool },
    /// The person picks the model of one ticket alone — any Claude family,
    /// the premium one included (`fable`: several times Opus's cost): every
    /// lane and run of that ticket uses it, no other ticket and not its
    /// member. `None` lets the pick go. Cleared when the ticket closes.
    /// Answered by [`Event::TicketChanged`].
    SetTicketModel { squad: SquadName, ticket: TicketId, model: Option<String> },
    /// Which engine reviews the designer's work ([`engines::Reviewer`]).
    /// Answered by [`Event::DesignReviewerChanged`].
    SetDesignReviewer { squad: SquadName, reviewer: engines::Reviewer },
    /// The person makes the moves a card proposes ([`Event::EngineProposed`]):
    /// each at its member's next ticket boundary — or, `now`, at the end of
    /// each one's current turn, a ticket in progress handed over. On a card
    /// whose moves are made already (`auto`, or the person's own), `now`
    /// hurries those still waiting for their member's next ticket. Only ever
    /// the person's.
    ApplyEngineProposal {
        squad: SquadName,
        id: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        now: bool,
    },
    /// The person leaves things as they are — or, for moves already made,
    /// closes the card that told of them.
    DismissEngineProposal { squad: SquadName, id: u64 },
    /// The person takes back moves equipe made on its own: each member goes
    /// back to the engine and model it ran on, at its next ticket boundary.
    UndoEngineProposal { squad: SquadName, id: u64 },
    /// The person takes back `change` to the squad's folder or memory — the
    /// one an [`Event::Notice`]'s `undo` named — as `/home undo` does: as a
    /// change of their own, so it can be taken back too. Told in `session`'s
    /// conversation: a notice of what was taken back (its `undo` the new
    /// change), or an error when later changes built on it.
    UndoHomeChange { squad: SquadName, session: SessionId, change: String },
    /// Propose the squad's recommended setup for both engines again.
    ShowEngineSetup { squad: SquadName },
    /// The person moves `members` (none named: every member) to `engine`,
    /// each at its next ticket boundary, its work handed over — or, `now`,
    /// at the end of its current turn even mid-ticket, the ticket handed over
    /// and carried on there. Only ever the
    /// person's; where they belong from then on. `model`: the one they run
    /// there, as the person picked it (`None`: what the engine recommends for
    /// each one's role); a daemon that predates it moves them all the same.
    /// `effort`: the one they think at there (`None`: the engine's default).
    MoveEngine {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        members: Vec<String>,
        engine: Engine,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        now: bool,
    },
    /// What member session `session` was handed when it took over from the
    /// one before it on the other engine ([`engines::HandOver`]): the packet it
    /// opened with and the conversation before it, as the journal keeps them —
    /// answered by [`Event::HandOver`]. A read.
    HandOver { squad: SquadName, session: SessionId },
    /// Show the squad's design systems (`design::DesignSystem`): answered by
    /// [`Event::Design`], and again whenever one of them changes while a
    /// screen follows the squad.
    Design { squad: SquadName },
    /// Show the squad's briefs and plans ([`briefs::ProjectDoc`]), each
    /// project's and its own folder's: answered by [`Event::ProjectDocs`],
    /// and sent again whenever the PM writes one.
    ProjectDocs { squad: SquadName },
    /// Find the squad's briefs and plans whose title or words hold `query`
    /// (any case), read from the squad's folder as [`Command::ProjectDocs`]
    /// lists them: answered by [`Event::DocsFound`]. Only reads.
    SearchDocs { squad: SquadName, query: String },
    /// A call begins ([`call`]): answered by [`Event::CallStarted`].
    CallStart { squad: SquadName },
    /// One finished utterance of call `call`. Never read for a decision in
    /// words: what it says reaches members only as a submit.
    CallUtterance {
        squad: SquadName,
        call: String,
        text: String,
        #[serde(default)]
        via: call::CallVia,
    },
    /// The person hung up: answered by [`Event::CallSummary`] (`hangup`).
    CallEnd { squad: SquadName, call: String },
    /// The person keeps the copy at `keep` of a brief or plan saved under more
    /// than one project ([`briefs::DocCopies`]): the other copies are removed
    /// from the squad's folder — never from a repository — as one change of
    /// theirs, which [`Command::UndoHomeChange`] takes back. Told in
    /// `session`'s conversation (a notice whose `undo` is that change) and by
    /// [`Event::DocCopyKept`]; the docs are sent again.
    KeepDocCopy { squad: SquadName, session: SessionId, keep: String },
    /// The accepted versions of a design system's folder — the squad's own
    /// (`project: None`) or a project's — newest first, the last 30: answered
    /// by [`Event::DesignVersions`]. Read from git when asked, not with
    /// [`Event::Design`], which goes out on every save.
    DesignVersions {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },
    /// The references a design system's designers keep
    /// (`design/references/<pattern>/`, `design/references/sources.md`): the
    /// project's (`project` none: the squad's own), with the squad's own for
    /// the patterns the project has none of. `query` keeps the patterns whose
    /// name or notes hold it (any case); `offset` pages the patterns, in name
    /// order. Answered by [`Event::DesignRefs`]. Only reads; the pictures
    /// come through `read_image`. `ticket` picks the place read: none, the
    /// one with the latest references work; `0`, the project's own folder;
    /// a ticket's id, that ticket's worktree.
    DesignRefs {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<u64>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        query: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        offset: u32,
    },
    /// What the squad's design tickets made — renders, change notes, preview
    /// links, the decision record — one card each, newest first: answered by
    /// [`Event::DesignResults`]. Only reads (`design/` of the project and of
    /// each ticket's worktree); the pictures come through `read_image`.
    DesignResults { squad: SquadName },
    /// The person asks for a design system's folder back as it was at one of
    /// its versions (`commit`, one [`Event::DesignVersions`] listed): a
    /// ticket for the designer, which restores it in its worktree and hands
    /// it in for review like any other change. Nothing is rewritten. Only
    /// ever the person's.
    RestoreDesign {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        commit: String,
    },
    /// The person adds, rewrites or removes a note of their design taste:
    /// the squad's (`project` none) or a project's. Answered by
    /// [`Event::Design`] with the notes as they are now, or an error.
    Taste {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        change: design::TasteChange,
    },
    /// What the person did that tells their design taste (taste tuner
    /// picks, quick reactions in a design session) for the squad
    /// (`project` none) or a project: kept with its taste, its style profile
    /// worked out again. Answered by [`Event::Design`].
    TasteSignals {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        signals: Vec<design::TasteSignal>,
    },
    /// The person keeps a reference card a member showed (`show_references`)
    /// among `project`'s references (`None`: the squad's own): an entry in
    /// `design/references/<pattern>/notes.md` — its link and lines, never its
    /// picture, which is another product's. Said back in `session` as a note.
    KeepReference {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        card: references::RefCard,
    },
    /// The person tries a reference card live (`show_references`): a
    /// registry component's sandboxed playground the daemon serves on its
    /// machine, opened as a tab of theirs in the shared browser — or, for one
    /// it can't run (a study screen), its source page, to look at. The
    /// project's design tokens theme it when `project` has some.
    TryReference {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        card: references::RefCard,
    },
    /// The person starts a design session with the squad's designer on
    /// `page` (a page or screen of `project`, `None`: the squad's own): its
    /// kickoff goes to the designer as the person's message, and every screen
    /// is told with [`Event::DesignSessionStarted`] — or an error when the
    /// squad has no designer or the page has no name.
    StartDesignSession {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        page: String,
        from: design_session::SessionFrom,
    },
    /// The person ended the design session with `designer` (its screen's
    /// End): its turns stop opening with the prototype round's rules.
    EndDesignSession { squad: SquadName, designer: SessionId },
    /// "Use this" on a design session's prototype: the variant the person
    /// picked (`A`…, `None`: the one page shown) at `url` becomes the spec of
    /// the implementation ticket equipe opens for it — or updates, when this
    /// session opened one that hasn't started — and the designer is told the
    /// session's rounds on the page are over. The full checks run on that
    /// ticket. Told with [`Event::DesignVariantUsed`].
    UseDesignVariant {
        squad: SquadName,
        designer: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        page: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        variant: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// The person opened (`open`) or closed a live preview of `url` — a
    /// loopback page of the daemon's machine, shown in a web view of their
    /// own screen — that `session`'s member serves: while it is open, that
    /// member is told to keep the page's server running.
    LivePreview {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        url: String,
        open: bool,
    },
}

/// Where the daemon's Nebius Token Factory key comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NebiusKey {
    /// None: members can't run on Nebius, nor reviews.
    #[default]
    None,
    /// `NEBIUS_API_KEY` in the daemon's environment.
    Environment,
    /// Saved on the daemon's machine from a screen or `equipe login nebius`.
    Saved,
}

/// Nebius Token Factory on the daemon's machine ([`Event::Nebius`]): never the key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NebiusStatus {
    pub key: NebiusKey,
    /// The Codex CLI is installed: the agent members on Nebius run on.
    pub codex: bool,
    /// The model members start on, when set (`EQUIPE_NEBIUS_MODEL`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The provider's name: `Nebius Token Factory`, or another server's host.
    #[serde(default)]
    pub provider: String,
}

/// Where a model provider's key comes from ([`ProviderStatus`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKey {
    /// None: it can't be used yet.
    #[default]
    None,
    /// Its variable in the daemon's environment, which wins over a saved key.
    Environment,
    /// Saved on the daemon's machine from a screen (or `equipe login nebius`).
    Saved,
    /// A server on the daemon's machine (Ollama, LM Studio): it needs none.
    NotNeeded,
}

/// What listing a provider's models found ([`Command::TestProvider`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProviderTest {
    /// Not looked at yet.
    #[default]
    Untested,
    /// Being listed now.
    Testing,
    /// It answered with `count` models members can be set to.
    Ok { count: usize },
    /// It couldn't be listed (or added): why, as a screen words it in its
    /// own language (`problem`), and in the daemon's (`why`) for a screen
    /// that doesn't know the problem.
    Failed {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        problem: Option<ProviderProblem>,
    },
}

/// Why a provider couldn't be listed or added, for a screen to say in its
/// own language ([`ProviderTest::Failed`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderProblem {
    /// No key for it.
    MissingKey,
    /// It refused the key (401, 403).
    Unauthorized,
    /// Its rate limit, still there after trying again.
    RateLimited,
    /// No answer in time.
    Timeout,
    /// It lists no model a member can work with.
    NoModels,
    /// No model list at its address (404).
    NotFound,
    /// Another error, by its status.
    Http { status: u16 },
    /// Something answered, but not with a list of models.
    BadOutput,
    /// It couldn't be reached.
    Network,
    /// Not a provider equipe knows.
    Unknown,
    /// Not an address: `https://…/v1`.
    BadUrl,
    /// `http://` to another machine: the key would go unencrypted.
    Insecure,
    /// It needs a key and none was given.
    NoKey,
    /// What was pasted isn't a key.
    BadKey,
    /// Its key couldn't be saved: the system's words.
    NotSaved { why: String },
    /// One a newer daemon knows: the screen says `why`.
    #[serde(other)]
    Other,
}

/// A model provider connected on the daemon's machine ([`Event::Providers`]):
/// never its key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    /// Its id on that machine: a preset's (`openrouter`), or `other-<host>`.
    /// A member's model on it reads `@<id>/<model>`.
    pub id: String,
    /// The preset it comes from (`openrouter`, `other`; `custom` for the
    /// environment's `EQUIPE_MODEL_BASE_URL`).
    pub preset: String,
    pub name: String,
    pub base_url: String,
    pub key: ProviderKey,
    /// Whether a screen can remove it: not one the environment sets.
    #[serde(default)]
    pub removable: bool,
    /// The models members can be set to, by their `@<id>/<model>` ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelChoice>,
    #[serde(default)]
    pub test: ProviderTest,
    /// The engine its members run on: Codex's agent for an OpenAI-compatible
    /// provider, Claude Code for an Anthropic-compatible one. `None` from a
    /// daemon that only knew the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    /// The model a member starts on there when none is chosen, by its
    /// `@<id>/<model>` id; `None` until its models are listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

/// A provider a screen can offer to connect ([`Event::Providers`]): what its
/// form asks for. Connect it with [`Command::AddProvider`] by `id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderPreset {
    /// The id `AddProvider`'s `preset` takes.
    pub id: String,
    /// Its own name, the same in every language.
    pub name: String,
    /// Its API's root; empty when the person gives it (`other`).
    #[serde(default)]
    pub base_url: String,
    /// Whether the form asks for a key (a server on the person's machine needs none).
    #[serde(default)]
    pub needs_key: bool,
    /// Where the person makes a key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_page: Option<String>,
    /// Whether it runs on the daemon's machine.
    #[serde(default)]
    pub local: bool,
    /// The engine its members run on; `None` from a daemon that only knew Codex's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
}

/// A model an engine offers ([`Event::Models`]): its id, the name its tool
/// gives it, and the efforts it takes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The efforts it takes, lowest first; empty: not said.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// What its tool says it is for, in the tool's own words; `None`: not said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Its tool's default for the account.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
}

/// What a new member of `role` starts with on `engine`, as the person set it
/// for the squad; `None`: equipe's recommendation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleModel {
    pub role: String,
    pub engine: Engine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Where an engine stands on the daemon's machine ([`Event::Engines`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatus {
    pub engine: Engine,
    /// Its own login — the one its command-line tool keeps.
    pub state: EngineState,
    /// The plan it draws on, when its tool says: `max`, `pro` (Claude), `plus` (ChatGPT).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Signed in, but billed per token rather than against a plan (an API key).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub per_token: bool,
    /// Why the state is [`EngineState::Unknown`], in the tool's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The members on it now, across squads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberRef>,
    /// A sign-in is under way on the daemon's machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub signing_in: bool,
    /// equipe's own older login to it is kept too (`equipe login codex`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
    /// Who it is signed in as (the ChatGPT account's email), when its tool says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Members mid-turn on it right now, across squads (a subset of `members`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub working: Vec<MemberRef>,
    /// A [`Command::SignOutAfterTurns`] waits for `working` to finish.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sign_out_after_turns: bool,
    /// What kind of failure made the state [`EngineState::Unknown`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckProblem>,
}

impl EngineStatus {
    pub fn new(engine: Engine, state: EngineState) -> Self {
        Self { engine, state, plan: None, per_token: false, detail: None, members: Vec::new(), signing_in: false, legacy: false, account: None, working: Vec::new(), sign_out_after_turns: false, check: None }
    }
}

/// Why asking an engine's own tool where it stands failed
/// ([`EngineStatus::check`]), so a screen can say something specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckProblem {
    /// The tool didn't answer in time (starting up, or waiting on a prompt
    /// nobody sees on the daemon's machine).
    TimedOut,
    /// The tool couldn't be run, or ran and reported an error (`detail`).
    Failed,
    /// It answered, but not in a form this build reads (a newer or older tool).
    Unrecognized,
    /// A reason this build doesn't know.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineState {
    SignedIn,
    SignedOut,
    /// Its command-line tool (`claude`, `codex`) isn't on the daemon's machine.
    NotInstalled,
    /// The check failed (`detail` says why) — or a state this build doesn't know.
    #[serde(other)]
    Unknown,
}

/// How a sign-in goes ([`Event::SignIn`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SignInStep {
    /// The browser opened on the daemon's machine; `url`, when the tool
    /// printed it, is the address to open by hand if it didn't.
    Browser {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// Open `url` in any browser and enter `code` there. A code signs the
    /// daemon's machine in to whoever enters it: shown to the person's screens
    /// only, never to a phone, never logged.
    DeviceCode { url: String, code: String },
    /// Open `url` in any browser, approve, and paste the code the page then
    /// shows ([`Command::SignInCode`]) — or approve in the browser that
    /// opened on the daemon's machine, which needs no code. Like a device
    /// code, a link that signs the daemon's machine in to whoever finishes
    /// it: shown to the person's screens only, never logged.
    Paste { url: String },
    /// Signed in; the tool keeps the login on the daemon's machine.
    Done,
    Failed {
        why: SignInFailure,
        /// More, in the tool's words, when there is any.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
    /// Stopped before it finished.
    Cancelled,
}

/// Why an engine can't serve its members on the daemon's machine, as equipe
/// found it after a turn failed for want of a sign-in ([`Event::EngineAuth`]).
/// Looked at by equipe itself — the tool's own status, the session the
/// daemon runs in, whether the login Keychain is locked — never by reading
/// a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthState {
    /// Being looked at.
    Checking,
    /// The daemon runs outside the Mac's login session — started over SSH —
    /// so the tools it runs can't reach the login Keychain, where Claude
    /// Code keeps its sign-in. Signing in again wouldn't help.
    /// `movable`: its login service is there to start it inside
    /// ([`Command::MoveIntoLogin`]); else `equipe daemon install`, at the
    /// Mac's own screen.
    OutsideLogin {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        movable: bool,
    },
    /// Stopping, to start again inside the login session.
    Moving,
    /// The Mac's login Keychain is locked: unlocked, the sign-in in it works again.
    KeychainLocked,
    /// No working sign-in: the person signs in again ([`Command::SignIn`]).
    SignedOut,
    /// Its tool isn't on the daemon's machine.
    NotInstalled,
    /// Signed in: `resumed` conversations its sign-in had stopped carry on.
    SignedIn {
        #[serde(default, skip_serializing_if = "is_zero")]
        resumed: u32,
    },
    /// Couldn't tell (the event's `detail` says why) — or a state this build doesn't know.
    #[serde(other)]
    Unknown,
}

/// How installing an engine's tool goes ([`Event::EngineInstall`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstallStep {
    /// The installer runs.
    Running,
    /// Installed: the engine is there to sign in.
    Done,
    Failed {
        /// The installer's last words, when it said any.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
}

/// Why a sign-in didn't finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInFailure {
    /// The tool isn't on the daemon's machine.
    NotInstalled,
    /// Sign-in with a code is turned off for the account (ChatGPT → Settings →
    /// Security, or the workspace's admin).
    DeviceCodeOff,
    /// Nobody finished it in the browser in time.
    Expired,
    /// The engine signs in on its own (Claude Code), not through equipe.
    Unsupported,
    /// Something else — or a reason this build doesn't know.
    #[serde(other)]
    Failed,
}

/// The engines a newer daemon lists that this build doesn't know are left out.
fn known_engines<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<EngineStatus>, D::Error> {
    let listed: Vec<serde_json::Value> = Vec::deserialize(d)?;
    Ok(listed.into_iter().filter_map(|e| serde_json::from_value(e).ok()).collect())
}

/// A phone paired with the daemon's machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    /// `ios`, `android`.
    #[serde(default)]
    pub platform: String,
    /// When it was paired, Unix seconds.
    #[serde(default)]
    pub added: u64,
    /// Connected through the relay right now.
    #[serde(default)]
    pub online: bool,
    /// When it was last connected, Unix seconds, when the daemon knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<u64>,
}

/// Why a pairing ended without a phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairEnd {
    /// The person said no to the phone that asked.
    Refused,
    /// The code ran out of time before a phone brought it.
    Expired,
    /// Another screen (or `equipe pair`) has a code open.
    Busy,
    /// The relay couldn't be reached.
    Relay,
    /// The daemon doesn't pair phones (its phone link isn't running).
    Unavailable,
    /// Something else; the words say what.
    Failed,
}

/// Where a window goes on the screen, in points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// How the browser panel moves a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserNavAction {
    Back,
    Forward,
    Reload,
    Stop,
    /// To the `url` given.
    Go,
}

/// Where a sign-in the person asked for stands ([`Event::BrowserSignIn`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserSignInState {
    /// The page is open, in the panel or in the Chrome window on the daemon's Mac.
    Opened,
    /// No browser could be opened (no Node, or members use a Chrome each).
    Failed,
    /// The page went from a sign-in to the site: done. `offered`: a card asks
    /// whether to keep the login.
    SignedIn { offered: bool },
    /// The page was closed before a sign-in was seen.
    Closed,
}

/// A browser profile besides the person's main one: a Chrome of its own with
/// its own sign-ins — another person's accounts, to work or test as them.
/// Members get its browser beside their own (`browser_<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserProfile {
    /// Its name: lowercase letters, digits and `-`.
    pub name: String,
    /// Whose accounts it holds, in the person's words: `jhjung@atinuminvest.co.kr`.
    #[serde(default)]
    pub label: String,
}

/// One cookie of a sign-in, from a view the person signed in in. Its value is a
/// credential: never printed — `Debug` leaves it out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffCookie {
    pub name: String,
    pub value: String,
    /// As the cookie states it: `.example.com` covers subdomains.
    pub domain: String,
    #[serde(default = "root_path")]
    pub path: String,
    /// Seconds since the epoch; `None`: lasts the session.
    #[serde(default)]
    pub expires: Option<i64>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    /// `Strict`, `Lax` or `None`.
    #[serde(default)]
    pub same_site: Option<String>,
}

fn root_path() -> String {
    "/".to_owned()
}

impl std::fmt::Debug for HandoffCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HandoffCookie {{ name: {:?}, domain: {:?}, value: <{} bytes> }}", self.name, self.domain, self.value.len())
    }
}

/// A sign-in view a screen opens for a member's hand-off: where, and which
/// site it is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInView {
    pub url: String,
    /// The site the member's page is on: the cookies that count.
    pub site: String,
}

/// One tab of the shared Chrome. `id` is the browser's own, stable while the
/// tab is open and never given to another tab — not even by a browser started
/// again: what [`crate::stream`] frames and commands name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserPage {
    pub id: u64,
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub loading: bool,
    /// The page's icon, where the page says it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon: Option<String>,
    /// Something on the page only a person can do now: a "verify you are
    /// human" check, a sign-in, a code from their phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<HumanCheck>,
    /// The tab's page crashed ("Aw, Snap!"): it shows nothing until reloaded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub crashed: bool,
}

/// What a page waits for a person to do — no member can, and no member
/// decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanCheck {
    /// A whole-page "checking your browser" wall (Cloudflare's "Just a moment…").
    Challenge,
    /// A CAPTCHA on the page: Turnstile, reCAPTCHA, hCaptcha.
    Captcha,
    /// A sign-in wall: a password to type.
    SignIn,
    /// A code from the person's phone or authenticator.
    TwoFactor,
}

/// A member, wherever it is: its squad and its name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MemberRef {
    pub squad: SquadName,
    pub member: String,
}

impl std::fmt::Display for MemberRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.squad, self.member)
    }
}

/// The Mac's screen: one mouse, one keyboard, so one member at a time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopState {
    /// The member using the screen.
    #[serde(default)]
    pub holder: Option<MemberRef>,
    /// Members waiting for it, next first.
    #[serde(default)]
    pub queue: Vec<MemberRef>,
    /// The person took it back (`/desktop stop`): no member uses it until they reopen it.
    #[serde(default)]
    pub stopped: bool,
    /// Members whose clicks or typing were refused because the Mac's screen
    /// is locked, and who haven't had the screen since: they wait for the
    /// person to unlock it. Empty once it is unlocked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locked_waiting: Vec<MemberRef>,
}

impl DesktopState {
    /// Nothing to show: nobody on it, nobody waiting, not stopped, nobody held by a lock.
    pub fn is_quiet(&self) -> bool {
        self.holder.is_none() && self.queue.is_empty() && !self.stopped && self.locked_waiting.is_empty()
    }

    /// One line for a screen following squad `here` (members of other squads
    /// show as `squad/member`); `None` when there is nothing to say.
    pub fn summary(&self, here: Option<&str>) -> Option<String> {
        if self.stopped {
            return Some("screen taken back · /desktop resume".into());
        }
        let name = |m: &MemberRef| if here == Some(m.squad.as_str()) { m.member.clone() } else { m.to_string() };
        let waiting = (!self.queue.is_empty()).then(|| format!("{} waiting", self.queue.len()));
        let parts: Vec<String> = self.holder.as_ref().map(|m| format!("{} on the screen", name(m))).into_iter().chain(waiting).collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// What the person does with the desktop setup's card ([`Command::DesktopAuto`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopAutoAction {
    /// Set up again now, after a failure.
    Retry,
    /// Put the card away. It stays away until a member needs the desktop.
    Dismiss,
}

/// Why equipe's own desktop setup stopped, in a word a screen can say in the
/// person's language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopFailure {
    /// The engine couldn't be downloaded (offline, a proxy, GitHub down).
    Download,
    /// What came down isn't the pinned release: nothing was installed.
    Checksum,
    /// The desktop helper couldn't be installed or started.
    Helper,
    /// Nobody is logged in at the Mac's screen.
    Session,
    Other,
}

/// Where equipe's own desktop setup stands — the part that needs no one — and
/// the one thing it may ask of the person. The daemon installs the engine and
/// the helper itself and watches for the one switch macOS keeps for the
/// person; a screen shows what is here and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DesktopSetup {
    /// Nothing to say: set up, not wanted yet, or the person put the card away.
    #[default]
    Idle,
    /// Downloading and checking the engine, or installing the helper.
    Installing,
    /// It could not be set up. Told once; `Retry` tries again.
    Failed {
        reason: DesktopFailure,
        /// What went wrong, as the machine said it (English, for the curious).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
    /// The one switch: Accessibility for equipe ([`DesktopReadiness::helper_name`]),
    /// in System Settings. macOS keeps it for the person.
    Grant,
    /// It just became ready: told once.
    JustReady,
}

/// What members working the desktop need on the daemon's machine, and what
/// it has: the desktop helper and its permissions, the accessibility engine
/// (agent-desktop) and the session. Nothing in it is private.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopReadiness {
    /// The daemon's machine can run the desktop helper at all (macOS, Windows).
    #[serde(default)]
    pub supported: bool,
    /// The helper is installed and answers.
    #[serde(default)]
    pub helper: bool,
    /// Accessibility, for the helper: reading apps and acting in them.
    #[serde(default)]
    pub accessibility: Option<bool>,
    /// Screen Recording, for the helper: only for screenshots.
    #[serde(default)]
    pub screen: Option<bool>,
    /// The accessibility engine's pinned version.
    #[serde(default)]
    pub engine_version: String,
    /// The engine is installed and its checksum verified.
    #[serde(default)]
    pub engine: bool,
    /// The engine, run by the helper, works under the helper's permission.
    #[serde(default)]
    pub engine_grant: Option<bool>,
    /// The screen is locked: nothing acts until the person unlocks it
    /// (unless they let members work while it is, [`Self::work_locked`]).
    #[serde(default)]
    pub locked: bool,
    /// Where the daemon's own setup stands, and the card it asks for.
    #[serde(default)]
    pub setup: DesktopSetup,
    /// What holds the permission, as System Settings lists it: "equipe" (the
    /// app itself, or the helper bundle named after it) — or the name of an
    /// older helper bundle. Empty from a daemon that predates it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub helper_name: String,
    /// Retired: always false. The old helper's stale Accessibility row is
    /// harmless, so nobody is asked to clean it up. Kept so older apps and
    /// daemons still read each other.
    #[serde(default)]
    pub old_helper: bool,
    /// The person lets members act through the accessibility tree while the
    /// screen is locked ([`Command::DesktopLocked`]). Off unless turned on.
    #[serde(default)]
    pub work_locked: bool,
    /// The one card about a locked screen is up: the screen is locked **and**
    /// a member is waiting on clicks or typing because of it, and the person
    /// hasn't put the card away. The daemon decides, so every screen agrees
    /// and a "Not now" on one clears all; it goes by itself the moment the
    /// screen is seen unlocked. A screen says whose Mac it is and what the
    /// person can do about it (`views/desktop_setup.rs`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lock_card: bool,
}

impl DesktopReadiness {
    /// Members can read apps and act in them.
    pub fn ready(&self) -> bool {
        self.supported && self.helper && self.accessibility == Some(true) && self.engine && self.engine_grant != Some(false)
    }
}

/// Token counts for one turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Input read from or written to the prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_tokens: Option<u64>,
    /// Of `cache_tokens`, what was read from the cache …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// … and what was written to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Of `cache_write_tokens`, what was written to be kept an hour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_long_tokens: Option<u64>,
    /// How many requests the turn made of the model, subagents' included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<u64>,
    /// How full the conversation's context was at the end of the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// The model's context window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

impl Usage {
    /// Everything the turn processed: input, cached input, and output.
    pub fn total(&self) -> u64 {
        self.input_tokens.unwrap_or(0) + self.cache_tokens.unwrap_or(0) + self.output_tokens.unwrap_or(0)
    }
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    /// The engine stopped early but left usable output.
    Incomplete,
    /// The user stopped it.
    Interrupted,
    /// It failed; an [`Event::Error`] says why.
    Failed,
}

/// What started a conversation's compaction ([`Event::Compacting`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactTrigger {
    /// The engine, its context nearly full (Claude Code's or Codex's own), or
    /// equipe, a desk conversation grown full or gone cold.
    Auto,
    /// The person asked for it (`/compact`).
    Manual,
}

/// A conversation being compacted, for a screen that attaches meanwhile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactingInfo {
    pub trigger: CompactTrigger,
    /// When it began, unix milliseconds.
    pub started_at: u64,
    /// How long it may take: how long the last ones of the same engine and
    /// model took — a guess, not progress.
    pub estimate_ms: u64,
}

/// The isolated place an editing session works in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub branch: String,
    /// The commit the branch was cut from.
    pub base: String,
    pub path: PathBuf,
}

/// One of a plan's usage windows: how much of it is used, in percent, and
/// when it starts over (Unix seconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanWindow {
    pub used_percent: u8,
    pub resets_at: i64,
}

/// A plan's usage, as its engine last reported it. Windows are told apart by
/// their length — five hours, seven days — never by the order an engine lists
/// them in; one of another length is left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanUsage {
    pub five_hour: Option<PlanWindow>,
    pub seven_day: Option<PlanWindow>,
}

/// One engine's plan usage, as last read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnginePlan {
    pub engine: Engine,
    pub usage: PlanUsage,
    /// The plan as the engine names it: `max`, `pro`, `plus`, `free`…
    #[serde(default)]
    pub plan_type: Option<String>,
    /// When it was read (Unix seconds).
    #[serde(default)]
    pub at: i64,
}

/// What an engine-less [`Event::PlanUsage`] is about: from before Codex's was read.
fn claude() -> Engine {
    Engine::Claude
}

/// Core → screen: "this happened".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
// Events are an in-process/wire sum type; boxing its common TicketChanged
// payload would add allocations across every board update, and Windows lays
// it out above Clippy's size-ratio threshold too. Unboxed keeps the public API
// and the serialized shape.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    SessionStarted {
        session: SessionId,
        /// The project the session belongs to (its repository root, or the
        /// directory it was opened in), so every screen on that project shows it.
        project: PathBuf,
        engine: Engine,
        /// The model, once known. Codex resolves it at start; Claude Code
        /// reports it with the first turn.
        model: Option<String>,
        /// Set for [`Access::EditFiles`] sessions.
        workspace: Option<Workspace>,
        /// Set for a session that plays a role on the team.
        #[serde(default)]
        member: Option<Member>,
        #[serde(default)]
        squad: Option<SquadName>,
    },
    /// The session just started is a lane of member `of`: its conversation
    /// about `project` (`None`: the whole squad's), running beside the member's
    /// others — one turn at a time in each, any number of them at once.
    LaneOpened {
        session: SessionId,
        of: SessionId,
        project: Option<String>,
        /// A conversation the person opened ([`Lane::kept`]).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        kept: bool,
    },
    /// The session just started runs one ticket for member `of` ([`RunOf`]):
    /// a screen lists it under the member. Sent right after its
    /// [`Event::SessionStarted`], before its [`Event::WorkStarted`]; it ends
    /// with [`Event::SessionClosed`].
    RunOpened {
        session: SessionId,
        of: SessionId,
        ticket: TicketId,
        generation: u64,
    },
    /// A conversation with the PM moved to another project ([`Command::MoveConversation`]).
    LaneMoved { session: SessionId, project: Option<String> },
    /// A conversation's title is now `title`: `named` by the person
    /// ([`Command::RenameConversation`]) — it replaces whatever was shown — or
    /// the topic equipe gave a conversation still without a name after its
    /// first answered exchange (once; a screen shows it only where no title is).
    ConversationTitle {
        session: SessionId,
        title: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        named: bool,
    },
    /// A [`Command::RenameConversation`] was not done; the title is as it was.
    ConversationRenameRefused { session: SessionId },
    /// A conversation is pinned or no longer ([`Command::PinConversation`]).
    ConversationPinned { session: SessionId, pinned: bool },
    /// Automatic tidying of conversations turned on or off for the squad
    /// ([`Command::SetAutoPutAway`]).
    AutoPutAwayChanged { squad: SquadName, on: bool },
    /// A conversation taken up again ([`Command::ReopenConversation`]): what
    /// was said in it, after its [`Event::LaneOpened`].
    ConversationBack {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default)]
        lines: Vec<Entry>,
        /// When each of `lines` was said, as [`SessionInfo::recent_at`].
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lines_at: Vec<Option<u64>>,
    },
    /// The conversations put away, the latest first ([`Snapshot::put_away`]).
    PutAwayChanged { squad: SquadName, list: Vec<PutAway> },
    /// A member picked up a ticket. Its turns now run in the ticket's project —
    /// in `workspace` when it edits.
    WorkStarted {
        session: SessionId,
        ticket: TicketId,
        title: String,
        project: PathBuf,
        workspace: Option<Workspace>,
        /// Set when `session` is a run of a member ([`RunOf`]): that member.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<SessionId>,
    },
    /// The member put the ticket down (handed in, accepted, cancelled, or left);
    /// its turns are back at its desk — or, for a run, the run is over.
    WorkEnded {
        session: SessionId,
        ticket: TicketId,
        /// Set when `session` is a run of a member ([`RunOf`]): that member.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<SessionId>,
    },
    /// A ticket was created or changed. Carries the whole ticket.
    TicketChanged { squad: SquadName, ticket: Ticket },
    /// A request of the person's (`requests`) was made, or where it stands
    /// changed: a ticket joined it, or one of its tickets moved.
    RequestChanged { squad: SquadName, request: requests::Request },
    /// A request reached a milestone ([`requests::Milestone`]) and its
    /// conversation was told, once, in `line` — where it all stands now, in
    /// the person's language. For a notification; the line itself is in the
    /// conversation already, as an [`Event::Notice`].
    /// The kinds of work the person stopped ([`requests::Stop`]), all of
    /// those still in force: one was made, or lifted, or turned a ticket away.
    StopsChanged { squad: SquadName, stops: Vec<requests::Stop> },
    /// What the PM decided for the person in the last day without a card
    /// ([`requests::Decided`]), the latest first: their daily digest.
    DecidedChanged { squad: SquadName, decided: Vec<requests::Decided> },
    RequestNews {
        squad: SquadName,
        request: requests::RequestId,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member: Option<String>,
        milestone: requests::Milestone,
        line: String,
    },
    /// An NVIDIA Nemotron model on Nebius Token Factory read a handed-in
    /// ticket's diff ([`review::CodeReview`]): what to look at before accepting.
    CodeReviewed { squad: SquadName, review: review::CodeReview },
    /// A ticket's record, oldest first ([`Command::TicketHistory`]).
    TicketHistory { squad: SquadName, ticket: TicketId, entries: Vec<TicketEntry> },
    /// The squad's default mode, or one member's, changed. `mode: None`: the
    /// member follows the squad again.
    ModeChanged { squad: SquadName, member: Option<String>, mode: Option<Mode> },
    /// A member waits for the person's permission.
    ApprovalRequested { squad: SquadName, approval: Approval },
    /// It was answered — by the person, or by nobody in time (`Deny`).
    ApprovalResolved { squad: SquadName, approval: u64, decision: Decision },
    /// A member puts a decision to the person (`ask_decision`): questions with
    /// options, waiting until they answer — it doesn't hold the member up.
    QuestionsAsked { squad: SquadName, questions: decide::QuestionSet },
    /// No longer waiting: answered (`answers`, on any screen), or closed
    /// unanswered by the person or because its member left (`None`).
    QuestionsClosed {
        squad: SquadName,
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Vec<decide::Answer>>,
    },
    /// The PM proposes a change to the team (`propose_team_change`): it waits
    /// for the person's [`Command::ApproveTeamChange`] or
    /// [`Command::DeclineTeamChange`].
    TeamChangeProposed { squad: SquadName, change: team::TeamChange },
    /// No longer waiting: approved (`members`: who joined, or left), declined,
    /// or moot (its member left anyway; `approved: false`).
    TeamChangeClosed {
        squad: SquadName,
        id: u64,
        approved: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        members: Vec<String>,
    },
    /// Handed-in work the person said in words to accept, merge or send back,
    /// put to them on a card (the PM's `propose_accept`, or a screen reading
    /// their words): it waits for [`Command::ConfirmAccept`] or
    /// [`Command::DeclineAccept`].
    AcceptProposed { squad: SquadName, proposal: accept::AcceptProposal },
    /// No longer waiting: confirmed (`tickets`: the ones acted on), declined,
    /// or moot (its tickets were decided otherwise; `confirmed: false`).
    AcceptClosed {
        squad: SquadName,
        id: u64,
        confirmed: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tickets: Vec<TicketId>,
    },
    /// A decision in the person's words waits on them — new, or a step on
    /// (read back, chosen, counting down): above every composer of the squad.
    WordsLive { squad: SquadName, live: by_words::Live },
    /// It no longer waits: how it ended, and equipe's line on it.
    WordsClosed {
        squad: SquadName,
        id: u64,
        outcome: by_words::Outcome,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
    },
    /// The decisions made in words ([`Command::WordsLog`]), newest first,
    /// each flagged where it may have gone wrong.
    WordsLog { squad: SquadName, entries: Vec<by_words::Entry> },
    /// "All by words" turned on or off for the squad ([`Command::SetWordsAll`]).
    WordsAllChanged { squad: SquadName, on: bool },
    /// The squad's "always allow" rules changed (one added by an answer of
    /// [`Decision::Always`], one taken back): all of them, oldest first.
    Allowed { squad: SquadName, rules: Vec<String> },
    /// An engine's plan usage windows — for every screen, whichever squad it
    /// follows. Older screens ignore `engine`, and older daemons leave it out:
    /// theirs is Claude's.
    PlanUsage {
        usage: PlanUsage,
        #[serde(default = "claude")]
        engine: Engine,
    },
    /// Who has the Mac's screen and who waits for it changed — for every screen.
    Desktop { desktop: DesktopState },
    /// What working the desktop needs and has, as [`Command::DesktopCheck`]
    /// asked — for every screen.
    DesktopReady { ready: DesktopReadiness },
    /// Output a member's turn has produced so far, in tokens.
    Output { session: SessionId, tokens: u64 },
    /// What the person asked — sent to every screen, not only the one it was typed in.
    UserMessage {
        session: SessionId,
        text: String,
        /// The words of the text files it attached, kept with it
        /// ([`tags::Kept`]); an older daemon's has none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kept: Vec<tags::Kept>,
    },
    /// What the platform told the session — a monitor's nudge, a system
    /// notice ([`Command::Say`]'s `system`) — in the conversation of the one
    /// it went to. The member got it as a message; it is not the person's, so
    /// a screen for the person doesn't show it (wire: `{"type":
    /// "system_message", "session": n, "text": "…"}`; stored as
    /// [`Entry::System`], `{"kind": "system", "text": "…"}`).
    SystemMessage { session: SessionId, text: String },
    /// A message left while the agent works. It becomes a [`Event::UserMessage`]
    /// when the turn ends; memos left in the meantime arrive together.
    MessageQueued {
        session: SessionId,
        text: String,
        /// The project it was left about: it goes into that project's
        /// conversation, whichever the person looks at when the turn ends.
        #[serde(default)]
        project: Option<String>,
    },
    /// A memo left while it works — or a steer it hadn't read — was taken
    /// back before it was delivered.
    MemoWithdrawn { session: SessionId, text: String },
    /// What waited for the member ([`Command::SendNow`]) goes to it now, as
    /// one message, in this order: none of it waits any more.
    QueueSent { session: SessionId, texts: Vec<String> },
    /// A line from equipe for this session's conversation — e.g. the PM being
    /// told that the person spoke to a member directly.
    ///
    /// `undo`: the change to the squad's folder (or memory) this line tells
    /// of, which [`Command::UndoHomeChange`] takes back — a screen may put a
    /// button on the line. Absent for every other line.
    Notice {
        session: SessionId,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo: Option<String>,
    },
    /// A member's word to the person, mirrored into the PM's conversation
    /// (`session` is the PM's) so the person talks to the whole team in one
    /// place. `source` is the member's own session: an answer to `choices`
    /// goes there ([`Command::Say`] with that session), free text to the PM.
    MemberNote {
        session: SessionId,
        from: Member,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        choices: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<TicketId>,
        /// Unix seconds.
        at: u64,
        source: SessionId,
    },
    /// A fragment of the agent's answer.
    TextDelta { session: SessionId, text: String },
    /// The agent is using a tool, e.g. `Edit` on a file.
    ToolUse {
        session: SessionId,
        tool: String,
        target: Option<String>,
        /// What it does, in the agent's own words — a command's description
        /// ("Watch for a new commit or deployment") — shown over `target`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// It runs on in the background: its [`Event::ToolResult`] comes when
        /// it finishes, which may be long after the call answered.
        #[serde(default, skip_serializing_if = "is_false")]
        background: bool,
    },
    /// The agent's plan as it stands now — every step, with where it is. It
    /// replaces the plan before it: a screen keeps one live plan card per
    /// turn. Comes beside the plan's one-line [`Event::ToolUse`] (`TodoWrite`).
    Plan { session: SessionId, steps: Vec<PlanStep> },
    /// A tool use came back: the latest [`Event::ToolUse`] with the same
    /// `tool` and `target` still open ended so. A screen that doesn't know
    /// this event shows the step as before.
    ToolResult {
        session: SessionId,
        tool: String,
        target: Option<String>,
        outcome: ToolOutcome,
    },
    /// A fragment of the model's reasoning, as the engine shows it. Not part
    /// of the conversation: a screen may show it while it comes.
    Thinking { session: SessionId, text: String },
    /// The engine named its model (Claude Code does on its first turn), or the
    /// person changed it. `model` is the one that runs; `asked`, what the
    /// member is set to — an alias such as `opus` the engine resolved by its
    /// own version, or the same id. `None` from a daemon that predates it.
    ModelKnown {
        session: SessionId,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asked: Option<String>,
    },
    /// What a watched member's browser shows now: a picture (JPEG, or PNG from
    /// a browser of its own), base64, and the page.
    BrowserFrame { session: SessionId, image: String, url: Option<String> },
    /// The tabs of one lane of the shared Chrome changed: a member
    /// conversation's browser (`lane` = `squad/key`; `session` its
    /// conversation), or the person's own (`lane` = `""`, `squad` none).
    /// `agent_page`: the tab its member's tools last worked in.
    BrowserTabs {
        squad: Option<SquadName>,
        lane: String,
        #[serde(default)]
        session: Option<SessionId>,
        #[serde(default)]
        member: Option<String>,
        /// The member's colour, `r, g, b`.
        #[serde(default)]
        color: Option<String>,
        pages: Vec<BrowserPage>,
        #[serde(default)]
        agent_page: Option<u64>,
    },
    /// Who has a member's browser in hand: the person (`by: "person"`) or the
    /// member again (`None`). `why`: the member asked the person to do
    /// something there (sign in) — the screen shows that browser.
    BrowserControl {
        squad: Option<SquadName>,
        lane: String,
        by: Option<String>,
        #[serde(default)]
        why: Option<String>,
        /// The daemon put the browser in the person's hands itself: a page
        /// waits for a person ([`HumanCheck`]). Its member waits meanwhile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check: Option<HumanCheck>,
    },
    /// A member's browser is in the person's own window — a normal Chrome on
    /// the daemon's Mac, which nothing can stream (`open`) — or isn't any more.
    /// A screen shows a placeholder instead of the live picture, and says where
    /// the window is: on its own Mac, or another.
    ///
    /// `view`: not a window of the daemon's Mac but a view of the screen the
    /// person looks at, which takes their sign-in and sends back its cookies
    /// ([`Command::BrowserCookies`]). `challenged`, once it is closed: the
    /// member's browser met a human check again after the cookies went in.
    BrowserWindow {
        squad: Option<SquadName>,
        lane: String,
        open: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        view: Option<SignInView>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        challenged: bool,
    },
    /// A page asks: `kind` is `alert`, `confirm`, `prompt` or `beforeunload`.
    BrowserDialog {
        squad: Option<SquadName>,
        lane: String,
        page: u64,
        kind: String,
        message: String,
        #[serde(default)]
        default: Option<String>,
    },
    /// The page's question was answered (here or elsewhere), or it went away.
    BrowserDialogClosed { page: u64 },
    /// A member asked to do something to a tab the person is on, and was
    /// refused for it — `action` `close`: the screen offers to let it, at
    /// one click (closing the tab), or keep using it.
    BrowserWants { squad: Option<SquadName>, lane: String, page: u64, action: String },
    /// The member handed `what` to a subagent, which works alongside it;
    /// `brief`, the whole of what it was asked (an older daemon: empty).
    SubagentStarted {
        session: SessionId,
        id: String,
        what: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        brief: String,
    },
    /// A subagent's latest step.
    SubagentStep { session: SessionId, id: String, step: String },
    /// A step of a subagent's, done — a tool use with its outcome — or what
    /// it said between them: for a screen to look inside it. Never part of the
    /// member's conversation.
    SubagentEntry { session: SessionId, id: String, entry: Entry },
    /// A subagent handed back what it found (`result`), or `failed`.
    SubagentEnded {
        session: SessionId,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        failed: bool,
    },
    /// A side chat ([`Command::StartSideChat`]) is open, on `session`'s
    /// engine and model; `search`: it searches the web (not on another
    /// provider through Codex, which has no search of its own).
    SideChatOpened {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        squad: Option<SquadName>,
        session: SessionId,
        side: SideChatId,
        search: bool,
    },
    /// What happened in side chat `side`, as a conversation's own events say
    /// it — the person's message, the answer's words, a tool's use and
    /// result, the turn's end with its usage, an error — each with
    /// `session` = `side`. Never part of `session`'s conversation.
    SideChat {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        squad: Option<SquadName>,
        /// The conversation it is about.
        session: SessionId,
        side: SideChatId,
        event: Box<Event>,
    },
    /// Side chat `side` was let go: closed, its conversation closed, or idle
    /// too long ([`side_chat::IDLE_SECS`]).
    SideChatClosed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        squad: Option<SquadName>,
        side: SideChatId,
    },
    /// A subagent the daemon watches hasn't been heard from for `quiet_secs`
    /// and looks stuck; `None`: it has been heard from since. Only the
    /// person stops it ([`Command::StopSubagent`]). See [`SubagentInfo::stuck_secs`].
    SubagentStuck {
        session: SessionId,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quiet_secs: Option<u64>,
    },
    /// What follows in the conversation is about `project` (`None`: the whole
    /// squad) — a message of the person's sent looking at it, news of its
    /// ticket, or a ticket's work. See [`transcript::scope`].
    Thread { session: SessionId, project: Option<String> },
    /// A guess at what the person will say next to the member who just
    /// answered them, for their empty composer. Not part of the conversation.
    Suggestion { session: SessionId, text: String },
    /// A message the person sent while the member works: it reads it at its
    /// next step, without stopping (steering).
    SteerQueued {
        session: SessionId,
        text: String,
        /// The project the person was looking at when they said it (`None`:
        /// the whole squad): it shows in that project's conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },
    /// The member read a steering message, at this point of its turn.
    Steered {
        session: SessionId,
        text: String,
        /// As [`Event::UserMessage`]'s.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kept: Vec<tags::Kept>,
    },
    /// What runs under the member's engine for its command under way, as the
    /// daemon looked at it a moment ago — every few seconds while it runs —
    /// or `None` once it no longer does. A screen that doesn't know this
    /// event shows the step as before. See [`watch`].
    CommandWatch {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        watch: Option<watch::CommandWatch>,
    },
    /// The member's conversation is being compacted — summarized to make room
    /// — by its engine (mid-turn) or by equipe (a desk conversation starting
    /// afresh). It works on once [`Event::Compacted`] or
    /// [`Event::CompactFailed`] comes. `estimate_ms` is a guess from the
    /// last compactions of the same engine and model, never progress.
    Compacting {
        session: SessionId,
        /// The member's name; `None` for a plain session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member: Option<String>,
        /// The project the conversation is about (`None`: the whole squad).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        trigger: CompactTrigger,
        /// Unix milliseconds.
        started_at: u64,
        estimate_ms: u64,
    },
    /// The compaction finished, `took_ms` after it began.
    Compacted {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        trigger: CompactTrigger,
        took_ms: u64,
    },
    /// The compaction failed, or its turn ended before it finished.
    CompactFailed {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        trigger: CompactTrigger,
        message: String,
    },
    /// When the member expects its work done, and what it ships live — as it
    /// said, or nothing any more (`None`).
    Estimated { session: SessionId, estimate: Option<Estimate> },
    /// What holds a conversation's turn from starting — its workspace still
    /// being made, behind others, on a machine that may be overloaded — in
    /// the person's words; `None` once nothing does. Older screens skip it.
    SessionWaiting {
        session: SessionId,
        #[serde(default)]
        why: Option<String>,
    },
    TurnEnded {
        session: SessionId,
        outcome: TurnOutcome,
        usage: Option<Usage>,
    },
    /// Diagrams of a reply that just ended, drawn by the daemon as PNGs for a
    /// screen that can't draw them (docs/VISUALS.md). Not a line: a screen
    /// puts each in place of the block whose source has its `key`. A block
    /// that didn't draw is not here; its source shows.
    VisualsRendered { session: SessionId, visuals: Vec<Rendered> },
    /// An editing session closed with changes, committed to its branch.
    BranchLanded {
        session: SessionId,
        branch: String,
        base: String,
        /// `git diff --stat` of the branch.
        stat: String,
    },
    /// An editing session closed without changing anything; no branch was kept.
    NothingChanged { session: SessionId },
    SessionClosed { session: SessionId },
    /// Something went wrong. `next` is the command that fixes it, when there is one.
    Error {
        session: Option<SessionId>,
        message: String,
        next: Option<String>,
    },
    /// A code to pair a phone with ([`Command::PairStart`]), for a QR code:
    /// `seconds` it still works. A secret: shown only while the person looks,
    /// never logged or kept.
    PairOffer { url: String, seconds: u64 },
    /// A phone brought the code and asks to pair: the person says yes or no
    /// ([`Command::PairAnswer`]).
    PairAsked { name: String, platform: String },
    /// The phone `name` is paired.
    Paired { name: String },
    /// The pairing ended without a phone; `message` in the person's words.
    PairEnded {
        why: PairEnd,
        #[serde(default)]
        message: String,
    },
    /// The phones paired with the daemon's machine; `relay` is where they
    /// reach it, `connected` whether the daemon is connected there now.
    Devices {
        devices: Vec<PairedDevice>,
        #[serde(default)]
        relay: String,
        #[serde(default)]
        connected: bool,
    },
    /// The disk's room changed level ([`disk::DiskLevel`]), told to every
    /// screen, only when it changes (and in each snapshot).
    DiskLevel { status: disk::DiskStatus },
    /// What uses the disk, as [`Command::DiskScan`] asked.
    DiskReport { report: disk::DiskReport },
    /// Where an engine's plan went, as [`Command::PlanUse`] asked.
    PlanUse { report: Box<plan_use::Report> },
    /// One ticket, or the use outside equipe, burned a large share of an
    /// engine's week in a short time: told once each, and again to a screen
    /// that attaches while it is recent.
    PlanBurn { burn: plan_use::Burn },
    /// What a [`Command::DiskClean`] gave back.
    DiskCleaned { cleaned: disk::DiskCleaned },
    /// Where each engine stands on the daemon's machine ([`Command::Engines`]),
    /// told again whenever a sign-in or sign-out changes it.
    Engines {
        #[serde(deserialize_with = "known_engines")]
        engines: Vec<EngineStatus>,
    },
    /// A sign-in to `engine` moved on ([`Command::SignIn`]).
    SignIn { engine: Engine, step: SignInStep },
    /// Why `engine` can't serve its members on the daemon's machine, and how
    /// its fix goes ([`AuthState`]): told when a turn fails for want of a
    /// sign-in, as it is looked at again ([`Command::CheckEngine`]), and to
    /// each screen as it attaches. `stopped`: the conversations whose turns
    /// it stopped, carried on by equipe once it is signed in again.
    EngineAuth {
        engine: Engine,
        state: AuthState,
        /// More, in the tool's words, when there is any.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stopped: Vec<SessionId>,
    },
    /// Installing `engine`'s tool moved on ([`Command::InstallEngine`]).
    EngineInstall { engine: Engine, step: InstallStep },
    /// The models `engine` offers on the daemon's machine ([`Command::Models`]),
    /// its default first.
    Models { engine: Engine, models: Vec<ModelChoice> },
    /// Nebius Token Factory on the daemon's machine: sent with
    /// [`Event::Engines`], and when its key is saved or forgotten.
    Nebius { status: NebiusStatus },
    /// The model providers connected on the daemon's machine
    /// ([`Command::Providers`]), whether the Codex CLI the OpenAI-compatible
    /// ones' members run on is there (`codex`), and Claude Code, which the
    /// Anthropic-compatible ones' run on (`claude`), and the providers a
    /// screen can offer to connect (`presets`).
    Providers {
        providers: Vec<ProviderStatus>,
        #[serde(default)]
        codex: bool,
        #[serde(default)]
        claude: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        presets: Vec<ProviderPreset>,
    },
    /// A provider's models were listed — or couldn't be ([`Command::TestProvider`]).
    ProviderTested { id: String, test: ProviderTest },
    /// Moves between engines equipe proposes — or made on its own and tells
    /// of (`applied`), for the person to keep or undo.
    EngineProposed { squad: SquadName, proposal: engines::Proposal },
    /// The card is done with: made (`applied`: the moves happen at each
    /// member's next ticket boundary), left as it was, undone, or moot.
    EngineProposalClosed {
        squad: SquadName,
        id: u64,
        #[serde(default)]
        applied: bool,
    },
    /// A member moved to the other engine: its old session closed, a new one
    /// opened under the same name, carrying on from the hand-over packet.
    MemberMoved { squad: SquadName, hand_over: engines::HandOver },
    /// What session `session` was handed ([`Command::HandOver`]): the packet
    /// it opened with (empty when not kept) and the conversation before it,
    /// its latest [`engines::EARLIER_LINES`] lines at most, each with when it
    /// was said.
    HandOver {
        squad: SquadName,
        session: SessionId,
        #[serde(default)]
        packet: String,
        #[serde(default)]
        lines: Vec<Entry>,
        #[serde(default)]
        lines_at: Vec<Option<u64>>,
    },
    /// How the squad moves members between engines changed.
    EngineSwitchingChanged { squad: SquadName, mode: engines::Switching },
    /// Whether the PM accepts the team's work now ([`Command::SetPmAccepts`]).
    PmAcceptsChanged { squad: SquadName, on: bool },
    /// The squad's autonomy now: its policy, standing allowances, their
    /// latest uses and the choices members took on their own.
    AutonomyChanged { squad: SquadName, state: autonomy::State },
    /// What new members of each role start with now ([`Command::SetRoleModel`]).
    RoleModelsChanged { squad: SquadName, defaults: Vec<RoleModel> },
    /// The squad's projects now ([`Command::AddProject`]): their folders.
    /// The logins kept, without their passwords: every screen's.
    Logins { logins: Vec<vault::Login> },
    /// Login autopilot as a whole: the mailbox, Messages, keep-alive, the
    /// command-line credentials (no secrets) and this week's measures.
    Autopilot { status: vault::AutopilotStatus },
    /// The person just finished signing in to a site by hand in a member's
    /// browser, and no login is kept for it: equipe offers, once, to keep one.
    LoginOffered { offer: vault::LoginOffer },
    /// What the Logins page shows about why the person was asked to sign in,
    /// and the sites never offered ([`Command::LoginInsights`]).
    LoginInsights { insights: vault::LoginInsights },
    /// The offer was answered, or the login saved: the card closes everywhere.
    LoginOfferClosed { id: u64 },
    /// Where a sign-in the person asked for stands ([`Command::BrowserSignIn`],
    /// or `equipe browser`): every screen's.
    BrowserSignIn { site: String, state: BrowserSignInState, window: bool },
    /// Whether the shared Chrome is signed in to `site`, and as whom where the
    /// site says it — masked (`a***@gmail.com`), never the whole address:
    /// every screen's ([`Command::BrowserAccount`], [`Command::BrowserSignOut`]).
    BrowserAccount {
        site: String,
        #[serde(default)]
        signed_in: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    /// The browser profiles besides the main one: every screen's.
    BrowserProfiles { profiles: Vec<BrowserProfile> },
    /// A member asks the person for a secret on a card ([`Command::SaveSecret`]).
    SecretAsked { squad: SquadName, ask: secrets::SecretAsk },
    /// It was saved (`saved`) or turned down: the card closes everywhere.
    SecretClosed { squad: SquadName, id: u64, saved: bool },
    /// A member asks the person to finish a command-line sign-in on a card,
    /// or one stands differently now (its page, its phase): the whole card.
    CliSignInChanged { squad: SquadName, card: cli_signin::CliSignIn },
    /// The sign-in's card closes everywhere.
    CliSignInClosed { squad: SquadName, id: u64 },
    /// The squad's outside MCP servers and where each stands, whole, whenever either changes.
    McpServers { squad: SquadName, servers: Vec<mcp_servers::McpServer>, status: Vec<mcp_servers::McpServerStatus> },
    /// A verification card is up, or stands differently now: the whole card
    /// ([`verify::Verification`]); it never carries the code.
    VerificationChanged { squad: SquadName, card: verify::Verification },
    /// The card closes everywhere.
    VerificationClosed { squad: SquadName, id: u64 },
    /// Connecting Gmail ([`Command::ConnectGmail`]): Google's consent page to
    /// open in the person's own browser, or why it couldn't go on. Once
    /// connected, [`Event::Autopilot`] says as whom.
    MailboxConnect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Every squad's kept keys, as facts ([`Command::SquadSecrets`]): for every screen.
    SquadSecrets { secrets: Vec<secrets::SquadSecret> },
    /// A kept key the person asked to see ([`Command::RevealSquadSecret`]): to be shown
    /// once, by the screen whose `ask` it is, and dropped.
    SquadSecretRevealed { squad: SquadName, name: String, ask: u64, value: secrets::SecretValue },
    /// The squad's routines now, each with its next run.
    RoutinesChanged { squad: SquadName, routines: Vec<routines::Routine> },
    /// The squad's sprint loop changed (docs/SPRINTS.md): a sprint proposed,
    /// started or reviewed, an item started, a hypothesis judged. Screens
    /// read it again with `sprint.get`.
    SprintChanged { squad: SquadName },
    /// The PM proposes a routine (`propose_routine`): it waits for the
    /// person's [`Command::ApproveRoutine`] or [`Command::DeclineRoutine`].
    RoutineProposed { squad: SquadName, proposal: routines::RoutineProposal },
    /// No longer waiting: turned on (`approved`) or declined.
    RoutineProposalClosed { squad: SquadName, id: u64, approved: bool },
    /// How long an empty board waits before the PM is woken now
    /// ([`Command::SetIdleWake`]); 0: never.
    IdleWakeChanged { squad: SquadName, hours: u32 },
    /// How the squad escalates now ([`Command::SetNotify`]).
    NotifyChanged { squad: SquadName, settings: importance::NotifySettings },
    /// Something stays a bottleneck, or was missed: for every screen and
    /// paired phone to tell the person once ([`importance::Notice`]).
    Escalated { squad: SquadName, notice: importance::Notice },
    /// The members resting now, by name ([`Command::SetResting`]).
    RestingChanged { squad: SquadName, resting: Vec<String> },
    /// Something that changes how the squad's work goes happened — its
    /// breaker opened or closed, a run was paused or went on, a ticket was
    /// pinned to watch: a screen showing the Status asks again
    /// ([`rpc::SQUAD_STATUS`]) rather than wait for its next poll. Carries no
    /// figures; at most one every couple of seconds.
    StatusChanged { squad: SquadName },
    /// How many subagents a member runs at once now ([`Command::SetSubagentsAtOnce`]);
    /// `None`: each engine's own.
    SubagentsAtOnceChanged { squad: SquadName, at_once: Option<u32> },
    /// How many tickets the squad works at once now ([`Command::SetParallel`]).
    ParallelChanged { squad: SquadName, parallel: lanes::Parallel },
    /// The engines paced to their plans' budgets now, none when full speed
    /// (`lanes::Pacing`): told when it changes, never every turn.
    PacingChanged { squad: SquadName, pacing: Vec<lanes::Pacing> },
    /// Whether equipe picks each ticket's model now ([`Command::SetModelChoice`]).
    ModelChoiceChanged { squad: SquadName, choice: tiers::ModelChoice },
    /// Which engine reviews the designer's work now ([`Command::SetDesignReviewer`]).
    DesignReviewerChanged { squad: SquadName, reviewer: engines::Reviewer },
    /// The squad's signals now, each with its latest readings: on a new
    /// reading, one turned on or off, or paused.
    SignalsChanged { squad: SquadName, signals: Vec<signals::SignalView> },
    /// What went live lately in the squad's projects, the newest first
    /// ([`deploys::Deploy`]): a deploy found, or folded into one close before.
    DeploysChanged { squad: SquadName, deploys: Vec<deploys::Deploy> },
    /// A deploy's news, once: `line` says what is live now, in the person's
    /// language. For a notification; the line itself is in the PM's
    /// conversation and in those the work was asked in, as [`Event::Notice`]s.
    Deployed { squad: SquadName, deploy: deploys::Deploy, line: String },
    /// A squad was deleted ([`Command::DeleteSquad`]): told every screen. A
    /// screen on it moves to `next` — the squad to open now, as the daemon's
    /// machine remembers it — or, with none left, to starting a new one.
    SquadDeleted {
        squad: SquadName,
        /// Where its folder went, on the daemon's machine — gone too when `purged`.
        moved_to: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<SquadName>,
        /// The bytes given back on the disk.
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        freed: u64,
        /// Deleted for good: nothing was kept to restore.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        purged: bool,
    },
    /// A squad couldn't be deleted, and why: told every screen; the one that
    /// asked says it.
    SquadNotDeleted { squad: SquadName, why: String },
    ProjectsChanged {
        squad: SquadName,
        projects: Vec<PathBuf>,
        /// Which of them is the squad's HQ ([`Command::SetHq`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hq: Option<PathBuf>,
    },
    /// The squad's design systems, as they are now ([`Command::Design`]):
    /// its own first, then each project's that has one, then the drafts
    /// tickets in review hand in. None: there is none yet, and `folder` is
    /// where the squad's would be.
    Design {
        squad: SquadName,
        #[serde(default)]
        systems: Vec<design::DesignSystem>,
        #[serde(default)]
        folder: String,
        /// The person's taste and the decisions made: the squad's first,
        /// then each project's with a design system of its own.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        taste: Vec<design::Taste>,
    },
    /// A design session started ([`Command::StartDesignSession`], or the
    /// person took the PM's proposal): the designer's conversation `designer`
    /// is now about `page`, live beside it on a screen.
    DesignSessionStarted {
        squad: SquadName,
        designer: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        page: String,
        from: design_session::SessionFrom,
    },
    /// The implementation ticket for a design session's picked prototype
    /// ([`Command::UseDesignVariant`]): `ticket`, opened or (`updated`)
    /// changed, and the variant it builds.
    DesignVariantUsed {
        squad: SquadName,
        designer: SessionId,
        ticket: TicketId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        variant: Option<String>,
        #[serde(default)]
        updated: bool,
    },
    /// The person chose to tune their taste first (on the PM's proposal of
    /// a design session): screens open the taste tuner for `project`.
    OpenTasteTuner {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },
    /// The squad's briefs and plans as they are now ([`Command::ProjectDocs`]):
    /// every project's, then its own folder's, newest first in each. Its own
    /// event rather than a field of [`Event::ProjectsChanged`]: they are read
    /// from files, off the daemon's loop, only for a screen that asks, and
    /// change whenever one is written — the list of projects doesn't.
    ProjectDocs {
        squad: SquadName,
        #[serde(default)]
        docs: Vec<briefs::ProjectDoc>,
        /// The ones saved under more than one project, each set once.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        copies: Vec<briefs::DocCopies>,
        /// Older copies equipe once committed into the projects' repositories,
        /// still there — for the person to know of; nothing is done to them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        in_repos: Vec<briefs::InRepo>,
    },
    /// The briefs and plans [`Command::SearchDocs`] found for `query`: their
    /// paths ([`briefs::ProjectDoc::path`]), in the order the docs are listed.
    DocsFound {
        squad: SquadName,
        query: String,
        #[serde(default)]
        paths: Vec<String>,
    },
    /// A call began: `call` is its id.
    CallStarted { squad: SquadName, call: String },
    /// What the phone says aloud.
    CallSay { squad: SquadName, call: String, text: String, kind: call::SayKind },
    /// Where an utterance went.
    CallRoute { squad: SquadName, call: String, routes: Vec<call::CallRoute>, by: call::RouteBy },
    /// The call ended: everything sent in it.
    CallSummary { squad: SquadName, call: String, dispatched: Vec<call::Dispatched>, ended: call::CallEnded },
    /// One copy kept ([`Command::KeepDocCopy`]): `removed` went from the
    /// squad's folder as the change `undo`, which [`Command::UndoHomeChange`]
    /// takes back; `None` when nothing needed saving.
    DocCopyKept {
        squad: SquadName,
        kept: String,
        #[serde(default)]
        removed: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo: Option<String>,
    },
    /// A design system's accepted versions ([`Command::DesignVersions`]),
    /// newest first; none when its folder has no history yet.
    DesignVersions {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default)]
        versions: Vec<design::DesignVersion>,
    },
    /// What the squad's design tickets made ([`Command::DesignResults`]), newest first.
    DesignResults {
        squad: SquadName,
        #[serde(default)]
        designs: Vec<design::DesignWork>,
    },
    /// The references [`Command::DesignRefs`] asked for. `query` and `offset`
    /// are the ask's, so a screen can tell an old answer from the latest.
    DesignRefs {
        squad: SquadName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// The ask's `ticket`, as asked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<u64>,
        /// The place read: `0` the project's own folder, else a ticket's id.
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        at: u64,
        /// Every place that has references, the one read among them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        places: Vec<design::RefPlace>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        query: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        offset: u32,
        /// How many patterns match, of which `patterns` are the page at `offset`.
        #[serde(default)]
        total: u32,
        #[serde(default)]
        patterns: Vec<design::RefPattern>,
        /// The squad's sources (`sources.md`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<design::RefSource>,
        /// Where the references are kept, for the person to put some in.
        #[serde(default)]
        folder: String,
    },
}

impl Event {
    /// The squad a squad-wide event (the board, modes, approvals) belongs to.
    pub fn squad(&self) -> Option<&str> {
        match self {
            Event::TicketChanged { squad, .. }
            | Event::RequestChanged { squad, .. }
            | Event::StopsChanged { squad, .. }
            | Event::DecidedChanged { squad, .. }
            | Event::RequestNews { squad, .. }
            | Event::CodeReviewed { squad, .. }
            | Event::TicketHistory { squad, .. }
            | Event::ModeChanged { squad, .. }
            | Event::ApprovalRequested { squad, .. }
            | Event::ApprovalResolved { squad, .. }
            | Event::QuestionsAsked { squad, .. }
            | Event::QuestionsClosed { squad, .. }
            | Event::TeamChangeProposed { squad, .. }
            | Event::TeamChangeClosed { squad, .. }
            | Event::AcceptProposed { squad, .. }
            | Event::AcceptClosed { squad, .. }
            | Event::WordsLive { squad, .. }
            | Event::WordsClosed { squad, .. }
            | Event::WordsLog { squad, .. }
            | Event::WordsAllChanged { squad, .. }
            | Event::AutoPutAwayChanged { squad, .. }
            | Event::Allowed { squad, .. }
            | Event::EngineProposed { squad, .. }
            | Event::EngineProposalClosed { squad, .. }
            | Event::EngineSwitchingChanged { squad, .. }
            | Event::MemberMoved { squad, .. }
            | Event::HandOver { squad, .. }
            | Event::PmAcceptsChanged { squad, .. }
            | Event::AutonomyChanged { squad, .. }
            | Event::RoleModelsChanged { squad, .. }
            | Event::SecretAsked { squad, .. }
            | Event::SecretClosed { squad, .. }
            | Event::CliSignInChanged { squad, .. }
            | Event::CliSignInClosed { squad, .. }
            | Event::McpServers { squad, .. }
            | Event::VerificationChanged { squad, .. }
            | Event::VerificationClosed { squad, .. }
            | Event::ProjectsChanged { squad, .. }
            | Event::RoutinesChanged { squad, .. }
            | Event::SprintChanged { squad }
            | Event::RoutineProposed { squad, .. }
            | Event::RoutineProposalClosed { squad, .. }
            | Event::IdleWakeChanged { squad, .. }
            | Event::NotifyChanged { squad, .. }
            | Event::Escalated { squad, .. }
            | Event::RestingChanged { squad, .. }
            | Event::StatusChanged { squad }
            | Event::SubagentsAtOnceChanged { squad, .. }
            | Event::ParallelChanged { squad, .. }
            | Event::PacingChanged { squad, .. }
            | Event::ModelChoiceChanged { squad, .. }
            | Event::DesignReviewerChanged { squad, .. }
            | Event::SignalsChanged { squad, .. }
            | Event::DeploysChanged { squad, .. }
            | Event::Deployed { squad, .. }
            | Event::PutAwayChanged { squad, .. }
            | Event::Design { squad, .. }
            | Event::DesignSessionStarted { squad, .. }
            | Event::DesignVariantUsed { squad, .. }
            | Event::OpenTasteTuner { squad, .. }
            | Event::ProjectDocs { squad, .. }
            | Event::DocsFound { squad, .. }
            | Event::CallStarted { squad, .. }
            | Event::CallSay { squad, .. }
            | Event::CallRoute { squad, .. }
            | Event::CallSummary { squad, .. }
            | Event::DocCopyKept { squad, .. }
            | Event::DesignVersions { squad, .. }
            | Event::DesignResults { squad, .. }
            | Event::DesignRefs { squad, .. } => Some(squad),
            Event::BrowserTabs { squad, .. } | Event::BrowserControl { squad, .. } | Event::BrowserWindow { squad, .. } | Event::BrowserDialog { squad, .. } | Event::BrowserWants { squad, .. } => squad.as_deref(),
            Event::SideChatOpened { squad, .. } | Event::SideChat { squad, .. } | Event::SideChatClosed { squad, .. } => squad.as_deref(),
            _ => None,
        }
    }

    /// The session this event belongs to, if any.
    pub fn session(&self) -> Option<SessionId> {
        match self {
            Event::SessionStarted { session, .. }
            | Event::UserMessage { session, .. }
            | Event::SystemMessage { session, .. }
            | Event::MessageQueued { session, .. }
            | Event::MemoWithdrawn { session, .. }
            | Event::QueueSent { session, .. }
            | Event::Notice { session, .. }
            | Event::MemberNote { session, .. }
            | Event::TextDelta { session, .. }
            | Event::ToolUse { session, .. }
            | Event::ToolResult { session, .. }
            | Event::Plan { session, .. }
            | Event::Thinking { session, .. }
            | Event::ModelKnown { session, .. }
            | Event::Thread { session, .. }
            | Event::Suggestion { session, .. }
            | Event::SteerQueued { session, .. }
            | Event::LaneOpened { session, .. }
            | Event::RunOpened { session, .. }
            | Event::LaneMoved { session, .. }
            | Event::ConversationBack { session, .. }
            | Event::ConversationTitle { session, .. }
            | Event::ConversationRenameRefused { session, .. }
            | Event::ConversationPinned { session, .. }
            | Event::Steered { session, .. }
            | Event::CommandWatch { session, .. }
            | Event::Estimated { session, .. }
            | Event::SessionWaiting { session, .. }
            | Event::SubagentStarted { session, .. }
            | Event::Compacting { session, .. }
            | Event::Compacted { session, .. }
            | Event::CompactFailed { session, .. }
            | Event::BrowserFrame { session, .. }
            | Event::SubagentStep { session, .. }
            | Event::SubagentEntry { session, .. }
            | Event::SubagentEnded { session, .. }
            | Event::SubagentStuck { session, .. }
            | Event::TurnEnded { session, .. }
            | Event::VisualsRendered { session, .. }
            | Event::BranchLanded { session, .. }
            | Event::NothingChanged { session }
            | Event::SessionClosed { session }
            | Event::WorkStarted { session, .. }
            | Event::WorkEnded { session, .. }
            | Event::Output { session, .. } => Some(*session),
            Event::Error { session, .. } => *session,
            Event::TicketChanged { .. }
            | Event::RequestChanged { .. }
            | Event::StopsChanged { .. }
            | Event::DecidedChanged { .. }
            | Event::RequestNews { .. }
            | Event::CodeReviewed { .. }
            | Event::TicketHistory { .. }
            | Event::ModeChanged { .. }
            | Event::ApprovalRequested { .. }
            | Event::ApprovalResolved { .. }
            | Event::QuestionsAsked { .. }
            | Event::QuestionsClosed { .. }
            | Event::TeamChangeProposed { .. }
            | Event::TeamChangeClosed { .. }
            | Event::AcceptProposed { .. }
            | Event::AcceptClosed { .. }
            | Event::WordsLive { .. }
            | Event::WordsClosed { .. }
            | Event::WordsLog { .. }
            | Event::WordsAllChanged { .. }
            | Event::AutoPutAwayChanged { .. }
            | Event::Allowed { .. }
            | Event::EngineProposed { .. }
            | Event::EngineProposalClosed { .. }
            | Event::EngineSwitchingChanged { .. }
            | Event::MemberMoved { .. }
            | Event::HandOver { .. }
            | Event::PmAcceptsChanged { .. }
            | Event::AutonomyChanged { .. }
            | Event::RoleModelsChanged { .. }
            | Event::SecretAsked { .. }
            | Event::SecretClosed { .. }
            | Event::CliSignInChanged { .. }
            | Event::CliSignInClosed { .. }
            | Event::McpServers { .. }
            | Event::VerificationChanged { .. }
            | Event::VerificationClosed { .. }
            | Event::SquadSecrets { .. }
            | Event::SquadSecretRevealed { .. }
            | Event::ProjectsChanged { .. }
            | Event::SquadDeleted { .. }
            | Event::SquadNotDeleted { .. }
            | Event::PutAwayChanged { .. }
            | Event::RoutinesChanged { .. }
            | Event::SprintChanged { .. }
            | Event::RoutineProposed { .. }
            | Event::RoutineProposalClosed { .. }
            | Event::IdleWakeChanged { .. }
            | Event::NotifyChanged { .. }
            | Event::Escalated { .. }
            | Event::RestingChanged { .. }
            | Event::StatusChanged { .. }
            | Event::SubagentsAtOnceChanged { .. }
            | Event::ParallelChanged { .. }
            | Event::PacingChanged { .. }
            | Event::ModelChoiceChanged { .. }
            | Event::DesignReviewerChanged { .. }
            | Event::SignalsChanged { .. }
            | Event::DeploysChanged { .. }
            | Event::Deployed { .. }
            | Event::Logins { .. }
            | Event::Autopilot { .. }
            | Event::MailboxConnect { .. }
            | Event::LoginInsights { .. }
            | Event::LoginOffered { .. }
            | Event::LoginOfferClosed { .. }
            | Event::BrowserSignIn { .. }
            | Event::BrowserAccount { .. }
            | Event::BrowserProfiles { .. }
            | Event::Design { .. }
            | Event::DesignSessionStarted { .. }
            | Event::DesignVariantUsed { .. }
            | Event::OpenTasteTuner { .. }
            | Event::ProjectDocs { .. }
            | Event::DocsFound { .. }
            | Event::CallStarted { .. }
            | Event::CallSay { .. }
            | Event::CallRoute { .. }
            | Event::CallSummary { .. }
            | Event::DocCopyKept { .. }
            | Event::DesignRefs { .. }
            | Event::DesignResults { .. }
            | Event::DesignVersions { .. }
            | Event::PlanUsage { .. }
            | Event::Desktop { .. }
            | Event::DesktopReady { .. }
            // A browser's own: never part of a conversation.
            | Event::BrowserTabs { .. }
            | Event::BrowserControl { .. }
            | Event::BrowserWindow { .. }
            | Event::BrowserDialog { .. }
            | Event::BrowserDialogClosed { .. }
            | Event::BrowserWants { .. }
            // Pairing a phone: the daemon machine's, told only the screen that asked.
            | Event::PairOffer { .. }
            | Event::PairAsked { .. }
            | Event::Paired { .. }
            | Event::PairEnded { .. }
            | Event::Devices { .. }
            | Event::DiskLevel { .. }
            | Event::DiskReport { .. }
            | Event::DiskCleaned { .. }
            | Event::PlanUse { .. }
            | Event::PlanBurn { .. } => None,
            // A side chat's own: never part of the conversation it is about.
            Event::SideChatOpened { .. }
            | Event::SideChat { .. }
            | Event::SideChatClosed { .. } => None,
            // The engines: the daemon machine's, for every screen.
            | Event::Engines { .. }
            | Event::Nebius { .. }
            | Event::Providers { .. }
            | Event::ProviderTested { .. }
            | Event::SignIn { .. }
            | Event::EngineAuth { .. }
            | Event::EngineInstall { .. }
            | Event::Models { .. } => None,
        }
    }

    /// Whether every screen gets it, whatever squad it follows.
    pub fn for_everyone(&self) -> bool {
        matches!(
            self,
            Event::PlanUsage { .. }
                | Event::Desktop { .. }
                | Event::DesktopReady { .. }
                | Event::DiskLevel { .. }
                | Event::DiskReport { .. }
                | Event::DiskCleaned { .. }
                | Event::PlanUse { .. }
                | Event::PlanBurn { .. }
                | Event::Engines { .. }
                | Event::Nebius { .. }
                | Event::Providers { .. }
                | Event::ProviderTested { .. }
                | Event::SignIn { .. }
                | Event::EngineAuth { .. }
                | Event::EngineInstall { .. }
                | Event::Models { .. }
                | Event::Logins { .. }
                | Event::SquadSecrets { .. }
                | Event::SquadSecretRevealed { .. }
                | Event::Autopilot { .. }
                | Event::MailboxConnect { .. }
                | Event::LoginInsights { .. }
                | Event::LoginOffered { .. }
                | Event::LoginOfferClosed { .. }
                | Event::BrowserSignIn { .. }
                | Event::BrowserAccount { .. }
                | Event::BrowserProfiles { .. }
                | Event::BrowserDialogClosed { .. }
                | Event::SquadDeleted { .. }
                | Event::SquadNotDeleted { .. }
                | Event::BrowserTabs { squad: None, .. }
                | Event::BrowserControl { squad: None, .. }
                | Event::BrowserWindow { squad: None, .. }
                | Event::BrowserDialog { squad: None, .. }
        )
    }
}

/// Where one step of an agent's plan stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanState {
    Pending,
    /// The step being worked on now.
    Active,
    Done,
}

/// One step of an agent's plan, in the agent's words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub state: PlanState,
}

/// How a tool use ended: whether it worked, a command's exit code, how long it
/// took, the end of what it printed, and — for an edit — the change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// Milliseconds from the call to its answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// The last lines it printed (see [`ToolOutcome::tail`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
    /// Lines of output left out before `output`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub skipped: u32,
    /// An edit's or a write's change, as a unified diff headed `diff --git`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl ToolOutcome {
    /// How many lines of output travel with an outcome: the end, where errors are.
    pub const OUTPUT_LINES: usize = 200;
    /// And at most this many bytes of them.
    pub const OUTPUT_BYTES: usize = 16 * 1024;

    /// `text`'s last lines within the limits, and how many lines came before them.
    pub fn tail(text: &str) -> (String, u32) {
        let text = text.trim_end_matches(['\n', '\r']);
        if text.is_empty() {
            return (String::new(), 0);
        }
        let lines: Vec<&str> = text.split('\n').collect();
        let (mut kept, mut bytes) = (0, 0);
        for line in lines.iter().rev() {
            if kept == Self::OUTPUT_LINES || (kept > 0 && bytes + line.len() + 1 > Self::OUTPUT_BYTES) {
                break;
            }
            bytes += line.len() + 1;
            kept += 1;
        }
        let from = lines.len() - kept;
        let mut tail = lines[from..].join("\n");
        // One enormous line: its end.
        if tail.len() > Self::OUTPUT_BYTES {
            let mut at = tail.len() - Self::OUTPUT_BYTES;
            while !tail.is_char_boundary(at) {
                at += 1;
            }
            tail = format!("…{}", &tail[at..]);
        }
        (tail, from as u32)
    }
}

/// One line of a session's conversation, as kept and as replayed to a screen
/// that attaches later. Streaming fragments are joined into one `Reply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    User {
        text: String,
        /// The words of the text files the message attached, kept with it:
        /// they outlast the files ([`tags::Kept`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kept: Vec<tags::Kept>,
    },
    Reply { text: String },
    /// What the platform told the member ([`Event::SystemMessage`]): in the
    /// conversation as the member had it, never the person's — a screen for
    /// the person doesn't show it.
    System { text: String },
    Tool {
        tool: String,
        target: Option<String>,
        /// How it ended, once it has (and the screen was told).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<Box<ToolOutcome>>,
        /// What it does, in the agent's words ([`Event::ToolUse`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Started to run on in the background ([`Event::ToolUse`]).
        #[serde(default, skip_serializing_if = "is_false")]
        background: bool,
    },
    /// A quiet line from equipe itself; `undo` as its [`Event::Notice`] had it.
    Note {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo: Option<String>,
    },
    Error { message: String, next: Option<String> },
    /// A member's word to the person, shown in the PM's conversation
    /// ([`Event::MemberNote`]); never sent to the PM's engine.
    MemberNote {
        from: Member,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        choices: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<TicketId>,
        at: u64,
        /// The member's own session: where an answer to `choices` goes.
        session: SessionId,
    },
    Landed { branch: String, stat: String },
    /// The agent's plan, as a checklist ([`Event::Plan`]). A turn keeps one:
    /// a newer plan takes the place of the one before in the same turn.
    Plan { steps: Vec<PlanStep> },
    /// What follows is about `project` — or, with `None`, about the whole
    /// squad (see [`transcript::scope`]). Never shown itself; a screen shows
    /// one project's slice of the conversation.
    Thread { project: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Ready,
    Working,
}

/// Where an open session stands, for a screen that attaches mid-flight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session: SessionId,
    pub project: PathBuf,
    #[serde(default)]
    pub member: Option<Member>,
    pub engine: Engine,
    /// The model it runs — what its engine named, else what it is set to.
    pub model: Option<String>,
    /// What it is set to, when that differs from `model`: an alias the engine
    /// resolved (`opus` running as `claude-opus-4-8`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_model: Option<String>,
    pub access: Access,
    pub workspace: Option<Workspace>,
    pub state: SessionState,
    /// The first line of the first message.
    pub title: Option<String>,
    pub tokens: u64,
    /// How full its conversation's context was after its latest turn, and the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<(u64, u64)>,
    /// The latest part of the conversation, oldest first. A reply still
    /// streaming is its last `Reply`.
    pub recent: Vec<Entry>,
    /// When each line of `recent` was said, in unix seconds, one per line in
    /// the same order: a message when it came, a reply when it was done.
    /// `None` where not known (kept before times were, or still streaming);
    /// empty from a daemon that predates it — then no line has a time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_at: Vec<Option<u64>>,
    /// Memos waiting for the turn in progress to end.
    #[serde(default)]
    pub queued: Vec<String>,
    /// The project the first memo was left about (for older screens).
    #[serde(default)]
    pub queued_project: Option<String>,
    /// The project each memo was left about (`None`: the whole squad).
    #[serde(default)]
    pub queued_in: Vec<Option<String>>,
    /// Messages sent while it works that it hasn't read yet (steering).
    #[serde(default)]
    pub steering: Vec<String>,
    /// The project each of those was said about (`None`: the whole squad).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steering_in: Vec<Option<String>>,
    /// Set when this is a lane of another member's session: its conversation
    /// about one project, running beside the others.
    #[serde(default)]
    pub lane: Option<Lane>,
    /// Set when this session runs one ticket for a member ([`RunOf`]). A
    /// screen lists it under that member, never as a member of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunOf>,
    /// When it expects its work done, and what it ships live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<Estimate>,
    /// The ticket it is working on, and where.
    #[serde(default)]
    pub work: Option<WorkInfo>,
    /// Its own mode, when it doesn't follow the squad's.
    #[serde(default)]
    pub mode: Option<Mode>,
    /// How hard it thinks ([`Command::SetEffort`]); `None`: its engine's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The subagents it handed work to this turn that haven't handed back,
    /// in the order they started ([`Event::SubagentStarted`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<SubagentInfo>,
    /// Its conversation being compacted now ([`Event::Compacting`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacting: Option<CompactingInfo>,
    /// The diagrams of `recent`'s replies drawn so far ([`Event::VisualsRendered`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visuals: Vec<Rendered>,
}

/// A block of a reply drawn by the daemon ([`Event::VisualsRendered`]): in
/// light and dark, each a PNG a screen reads with `read_image`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rendered {
    /// What the block was: `mermaid`, or `card` (an HTML card).
    pub kind: String,
    /// The first 8 bytes of the SHA-256 of its source, trimmed, in lowercase hex.
    pub key: String,
    pub light: RenderedImage,
    pub dark: RenderedImage,
    /// An HTML card's page, as drawn (`<key>.html` beside its PNGs): for a
    /// screen that opens the card itself. Absent for a diagram.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedImage {
    /// On the daemon's machine.
    pub path: String,
    /// In pixels, drawn at twice the size it is meant to be shown at.
    pub width: u32,
    pub height: u32,
}

/// A subagent at work for a member, for a screen that attaches mid-turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentInfo {
    /// As its events name it.
    pub id: String,
    /// What it was handed.
    pub what: String,
    /// Its latest step, once it has taken one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// How long it had been at it when the snapshot was taken, in seconds.
    #[serde(default)]
    pub secs: u64,
    /// The whole of what it was asked.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub brief: String,
    /// Its latest steps and words ([`Event::SubagentEntry`]), oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<Entry>,
    /// It looks stuck: unheard from for this many seconds when the snapshot
    /// was taken ([`Event::SubagentStuck`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stuck_secs: Option<u64>,
}

/// A member's current ticket, for a screen that attaches mid-work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkInfo {
    pub ticket: TicketId,
    pub project: PathBuf,
    pub workspace: Option<Workspace>,
}

/// How often a ticket's work came back, counted from its record, by what
/// sent it back: `design QA: changes`, `review: changes`, `review failed`,
/// `sent back by <role>`, `reopened by <you|pm|role>`, `handed back`,
/// `precheck`, `not merged`, `model raised`, `guard` (a member's number
/// dropped: `frontend-2` counts as `frontend`). For measuring rework; no text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketReturns {
    pub ticket: TicketId,
    pub returns: std::collections::BTreeMap<String, u32>,
}

/// Who cancelled a ticket, as its record says: `you` (the person), `equipe`
/// (equipe itself, its own cancel or a dropped review), `credits` (set aside
/// when the team's credits ran out), or the member role that cancelled it
/// (`pm`, `engineer`). For measuring avoidable cancels; no text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketCancel {
    pub ticket: TicketId,
    pub by: String,
    /// Why, when the record says (a short plain token): `you` (the person's
    /// own cancel or stop), `pm_on_your_words` (a member's stop on the
    /// person's words), `superseded` (a member dropped its own ticket after
    /// the person's word), `credits` (set aside while credits ran out),
    /// `obsolete` (held as obsolete, then dropped), `stuck` (dropped after
    /// equipe stopped it for cost or its turns kept ending with no hand-in),
    /// `equipe` (equipe's own cancel). None: not known. The platform gives
    /// back what work cancelled for equipe's reasons cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// One independent review of a listed ticket's change: who reviewed it, in
/// which round, and its verdict (`pass`, `changes`, `cancelled`; none while it
/// runs). For measuring send-backs and what reviews cost against what they
/// find; no findings text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketReview {
    /// The change reviewed.
    pub ticket: TicketId,
    /// The review's own ticket.
    pub review: TicketId,
    /// `security` or `qa`.
    pub reviewer: String,
    pub round: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
}

/// Which of equipe's cost rules a hosted squad's daemon runs with, as the
/// snapshot was taken: to tell recorded work before and after a rule changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostPolicy {
    /// It builds directly: one builder, lean reviews, the PM on the standard model.
    pub direct: bool,
    /// Every builder starts on the standard tier, risk or not, raised only on evidence.
    pub cheap_builder: bool,
    /// The quick-edit lane takes small visible edits: `on`, `off` or a share (`30%`).
    pub quick_edit: String,
}

/// Everything a squad has going, sent to a screen when it attaches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub squad: SquadName,
    /// The squad's projects (repositories), in the order they joined.
    #[serde(default)]
    pub projects: Vec<PathBuf>,
    /// Which project is the squad's HQ, if one is ([`Command::SetHq`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hq: Option<PathBuf>,
    /// The members, the PM first.
    pub sessions: Vec<SessionInfo>,
    /// Open tickets and the latest closed ones.
    #[serde(default)]
    pub tickets: Vec<Ticket>,
    /// The person's requests still under way, and those finished lately
    /// ([`requests`]), the latest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<requests::Request>,
    /// The kinds of work the person stopped, in force ([`requests::Stop`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stops: Vec<requests::Stop>,
    /// What the PM decided for the person in the last day without a card.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decided: Vec<requests::Decided>,
    /// How often each listed ticket's work came back, and what sent it back
    /// ([`TicketReturns`]); left out when none did, and from a daemon that
    /// predates it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub returns: Vec<TicketReturns>,
    /// Who cancelled each listed cancelled ticket ([`TicketCancel`]); left out
    /// when none was, and from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancels: Vec<TicketCancel>,
    /// The independent reviews of the listed tickets' changes
    /// ([`TicketReview`]); left out when there are none, and from a daemon
    /// that predates it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews_run: Vec<TicketReview>,
    /// The cost rules of a hosted squad's daemon ([`CostPolicy`]); left out
    /// off the hosted profile, and from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_policy: Option<CostPolicy>,
    /// How much members may do on their own, unless one has its own mode.
    #[serde(default)]
    pub mode: Mode,
    /// Requests for permission waiting for the person, oldest first.
    #[serde(default)]
    pub approvals: Vec<Approval>,
    /// Members' questions waiting for the person, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<decide::QuestionSet>,
    /// Changes to the team the PM proposed, waiting for the person, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub team_changes: Vec<team::TeamChange>,
    /// Handed-in work put to the person to confirm accepting, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepts: Vec<accept::AcceptProposal>,
    /// The squad's routines ([`Command::SaveRoutine`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routines: Vec<routines::Routine>,
    /// Routines the PM proposed, waiting for the person, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routine_proposals: Vec<routines::RoutineProposal>,
    /// Hours an empty board waits before the PM is woken ([`Command::SetIdleWake`]);
    /// 0: never. `None` from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_wake_hours: Option<u32>,
    /// How the squad escalates what stays a bottleneck ([`Command::SetNotify`]).
    /// `None` from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<importance::NotifySettings>,
    /// The members the person rested ([`Command::SetResting`]), by name:
    /// they take no new work. None from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resting: Vec<String>,
    /// How many subagents a member runs at once ([`Command::SetSubagentsAtOnce`]).
    /// `None`: each engine's own — as on a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents_at_once: Option<u32>,
    /// How many tickets the squad works at once ([`Command::SetParallel`]);
    /// left out when auto at max's defaults, and auto from a daemon that
    /// predates it.
    #[serde(default, skip_serializing_if = "lanes::Parallel::is_default")]
    pub parallel: lanes::Parallel,
    /// The engines paced to their plans' budgets now ([`Event::PacingChanged`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pacing: Vec<lanes::Pacing>,
    /// Whether equipe picks each ticket's model ([`Command::SetModelChoice`]);
    /// left out on quality first, the default — as from a daemon that predates it.
    #[serde(default, skip_serializing_if = "tiers::ModelChoice::is_default")]
    pub model_choice: tiers::ModelChoice,
    /// Which engine reviews the designer's work ([`Command::SetDesignReviewer`]);
    /// auto from a daemon that predates it.
    #[serde(default, skip_serializing_if = "engines::Reviewer::is_default")]
    pub design_reviewer: engines::Reviewer,
    /// The squad's signals, each with its latest readings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<signals::SignalView>,
    /// What went live lately in its projects, the newest first ([`deploys`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deploys: Vec<deploys::Deploy>,
    /// How many extra members of a role equipe may bring in when its work waits.
    #[serde(default)]
    pub scale: Option<usize>,
    /// The person turned off guesses at their next message.
    #[serde(default)]
    pub suggestions_off: bool,
    /// The Claude plan's usage, as last reported.
    #[serde(default)]
    pub plan: Option<PlanUsage>,
    /// Every engine's plan usage, as last read: Claude's (as `plan`) and Codex's.
    #[serde(default)]
    pub plans: Vec<EnginePlan>,
    /// How the squad moves members between engines. Left out when `suggest`,
    /// as daemons did when that was the default; an older screen reads it so.
    #[serde(default = "engines::Switching::unsaid", skip_serializing_if = "engines::Switching::is_unsaid")]
    pub engine_switching: engines::Switching,
    /// The squad's latest moves to the other engine, oldest first: which
    /// closed session each open member carries on from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hand_overs: Vec<engines::HandOver>,
    /// Whether the PM accepts the team's work itself ([`Command::SetPmAccepts`]);
    /// `false` from a daemon that predates it, where the person accepts all.
    #[serde(default)]
    pub pm_accepts: bool,
    /// What new members of a role start with, where the person set it
    /// ([`Command::SetRoleModel`]); every other role, equipe's recommendation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub role_models: Vec<RoleModel>,
    /// Secrets members asked for that wait for the person.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_asks: Vec<secrets::SecretAsk>,
    /// Command-line sign-ins members asked the person to finish on a card.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cli_sign_ins: Vec<cli_signin::CliSignIn>,
    /// The outside MCP servers the squad connected for its members.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<mcp_servers::McpServer>,
    /// Where each of them stands, as the engines' own tools last said.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_status: Vec<mcp_servers::McpServerStatus>,
    /// Verification cards waiting on the person: a code a site emailed while
    /// a member's browser waits on it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verifications: Vec<verify::Verification>,
    /// equipe's offers to keep a login the person just signed in with by
    /// hand, waiting for an answer (every squad's: logins are the machine's).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_offers: Vec<vault::LoginOffer>,
    /// Moves between engines waiting for the person, or made and not yet
    /// seen, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub engine_proposals: Vec<engines::Proposal>,
    /// Who has the Mac's screen, across squads.
    #[serde(default)]
    pub desktop: DesktopState,
    /// The squad's "always allow" rules, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed: Vec<String>,
    /// The squad's autonomy policy, standing allowances and automatic picks.
    /// `None` from a daemon that predates them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomy: Option<autonomy::State>,
    /// Every member's browser opens on screen ([`Command::ShowBrowser`] for
    /// everyone), rather than hidden.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub browsers_shown: bool,
    /// The disk's room, when it is short ([`disk::DiskLevel::Low`] or worse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<disk::DiskStatus>,
    /// Nemotron's reviews of the tickets in review ([`Event::CodeReviewed`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<review::CodeReview>,
    /// Conversations with the PM put away, the latest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub put_away: Vec<PutAway>,
    /// Decisions in words waiting on the person ([`Event::WordsLive`]).
    /// `None` from a daemon that predates them: a screen sends it
    /// [`Command::Submit`], not [`Command::Say`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<Vec<by_words::Live>>,
    /// "All by words" is on for the squad ([`Command::SetWordsAll`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub words_all: bool,
    /// The person turned automatic tidying of conversations off
    /// ([`Command::SetAutoPutAway`]); on otherwise, so a daemon that predates
    /// it reads as on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_put_away_off: bool,
    /// When this machine next needs the daemon running (unix seconds) for
    /// work it starts on its own on a clock — a routine's run, a sprint's
    /// review or its items starting, a paused run going on — already a few
    /// minutes early, for whatever wakes the machine and for the daemon's
    /// start; across every squad on the machine. Left out when nothing is
    /// scheduled, and by a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_wake_at: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_desktop_setups_state_travels_and_an_older_daemons_readiness_still_reads() {
        for setup in [
            DesktopSetup::Idle,
            DesktopSetup::Installing,
            DesktopSetup::Failed { reason: DesktopFailure::Download, detail: "offline".into() },
            DesktopSetup::Grant,
            DesktopSetup::JustReady,
        ] {
            let ready = DesktopReadiness { supported: true, setup: setup.clone(), ..Default::default() };
            let back: DesktopReadiness = serde_json::from_str(&serde_json::to_string(&ready).unwrap()).unwrap();
            assert_eq!(back.setup, setup);
        }
        // A daemon from before the setup was automatic sends none of it.
        let old: DesktopReadiness = serde_json::from_value(json!({ "supported": true, "helper": true, "accessibility": false })).unwrap();
        assert_eq!(old.setup, DesktopSetup::Idle);
        assert!(!old.lock_card, "an older daemon never asks for the lock card");
        let held = DesktopReadiness { supported: true, locked: true, lock_card: true, ..Default::default() };
        let back: DesktopReadiness = serde_json::from_str(&serde_json::to_string(&held).unwrap()).unwrap();
        assert!(back.lock_card && back.locked);
        assert!(serde_json::to_value(DesktopReadiness::default()).unwrap().get("lock_card").is_none(), "left out when not asked: an older screen reads it as before");
        let waiting = DesktopState { locked_waiting: vec![MemberRef { squad: "acme".into(), member: "qa".into() }], ..Default::default() };
        let back: DesktopState = serde_json::from_str(&serde_json::to_string(&waiting).unwrap()).unwrap();
        assert_eq!(back, waiting);
        assert!(!waiting.is_quiet() && DesktopState::default().is_quiet());
        let old: DesktopState = serde_json::from_value(json!({ "holder": null, "queue": [], "stopped": false })).unwrap();
        assert!(old.locked_waiting.is_empty());
        let command: Command = serde_json::from_value(json!({ "type": "desktop_auto", "action": "dismiss" })).unwrap();
        assert!(matches!(command, Command::DesktopAuto { action: DesktopAutoAction::Dismiss }));
    }

    #[test]
    fn the_screens_line_names_other_squads_members_in_full() {
        let m = |squad: &str, member: &str| MemberRef { squad: squad.into(), member: member.into() };
        assert_eq!(DesktopState::default().summary(Some("acme")), None);
        let desktop = DesktopState { holder: Some(m("acme", "frontend")), queue: vec![m("tax", "pm"), m("acme", "qa")], stopped: false, ..Default::default() };
        assert_eq!(desktop.summary(Some("acme")).as_deref(), Some("frontend on the screen · 2 waiting"));
        assert_eq!(desktop.summary(Some("tax")).as_deref(), Some("acme/frontend on the screen · 2 waiting"));
        let stopped = DesktopState { stopped: true, ..Default::default() };
        assert_eq!(stopped.summary(None).as_deref(), Some("screen taken back · /desktop resume"));
    }

    fn ticket(id: TicketId) -> Ticket {
        Ticket { extra: false, summary: None,
            id,
            title: "Landing hero".into(),
            body: "Headline, subline, one button.".into(),
            status: TicketStatus::Todo,
            owner: Some("frontend".into()),
            assignee: None,
            project: Some("/site".into()),
            depends_on: vec![1],
            branch: None,
            worktree: None,
            execution: None,
            merged: None,
            off_main: None,
            design_qa: None, landing: false, plan: None, model: None,
            flow: None,
            kind: TicketKind::Code,
            created_by: "pm".into(),
            note: None,
            asks: vec![],
            label: None, remaining: Vec::new(),
            images: Vec::new(),
            updated_at: None,
            started_at: None,
            app: None,
            priority: Default::default(), rank: 0,
        }
    }

    #[test]
    fn a_hand_ins_pictures_travel_as_paths_and_are_left_out_when_none() {
        let mut t = ticket(144);
        assert!(serde_json::to_value(&t).unwrap().get("images").is_none(), "no pictures: the wire as before");
        t.status = TicketStatus::Review;
        t.images = vec!["/h/worktrees/acme.home/144/brand/logo-a.png".into(), "/h/worktrees/acme.home/144/brand/logo-b.svg".into()];
        let wire = serde_json::to_value(&t).unwrap();
        assert_eq!(wire["images"][1], json!("/h/worktrees/acme.home/144/brand/logo-b.svg"));
        assert_eq!(serde_json::from_value::<Ticket>(wire.clone()).unwrap(), t);
        let mut old = wire;
        old.as_object_mut().unwrap().remove("images");
        assert!(serde_json::from_value::<Ticket>(old).unwrap().images.is_empty(), "an older daemon's ticket: none");
    }

    #[test]
    fn a_tickets_asks_travel_as_a_list_and_are_left_out_when_none() {
        let mut t = ticket(117);
        assert!(serde_json::to_value(&t).unwrap().get("asks").is_none(), "nothing asked: the wire as before");
        t.status = TicketStatus::Waiting;
        t.asks = vec!["심사 연락처를 알려 주세요.".into(), "리뷰 일정을 정해 주세요.".into()];
        let wire = serde_json::to_value(&t).unwrap();
        assert_eq!(wire["asks"], json!(["심사 연락처를 알려 주세요.", "리뷰 일정을 정해 주세요."]));
        let back: Ticket = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(back, t);
        // From a daemon that doesn't send them: none, and the note says them.
        let mut old = wire;
        old.as_object_mut().unwrap().remove("asks");
        old["note"] = json!("Waiting on you:\n- [ ] a\n- [ ] b");
        let old: Ticket = serde_json::from_value(old).unwrap();
        assert!(old.asks.is_empty());
        assert_eq!(old.asks(), ["a", "b"]);
    }

    #[test]
    fn a_tickets_priority_and_place_travel_only_when_set_and_older_tickets_are_normal() {
        let t = ticket(4);
        let wire = serde_json::to_value(&t).unwrap();
        assert!(wire.get("priority").is_none() && wire.get("rank").is_none(), "the wire as before: {wire}");
        assert_eq!((t.priority, t.order_key()), (Priority::Normal, 4 * RANK_STEP));
        let set = Ticket { priority: Priority::Urgent, rank: -3, ..ticket(4) };
        let wire = serde_json::to_value(&set).unwrap();
        assert_eq!((wire["priority"].clone(), wire["rank"].clone()), (json!("urgent"), json!(-3)));
        assert_eq!(serde_json::from_value::<Ticket>(wire).unwrap(), set);
        assert!(Priority::Urgent < Priority::High && Priority::Normal < Priority::Low, "sorted most pressing first");
        assert_eq!(Priority::parse(" High "), Some(Priority::High));
    }

    #[test]
    fn the_persons_board_commands_round_trip_and_an_edit_says_what_it_clears() {
        let commands = [
            Command::CreateTicket {
                squad: "acme".into(),
                draft: TicketDraft { title: "Hero".into(), project: Some("/site".into()), assignee: Some("frontend".into()), priority: Priority::High, depends_on: vec![1], ..Default::default() },
            },
            Command::EditTicket { squad: "acme".into(), ticket: 3, changes: TicketEdit { assignee: Some(None), title: Some("x".into()), ..Default::default() } },
            Command::EditTickets { squad: "acme".into(), tickets: vec![3, 4], changes: TicketEdit { priority: Some(Priority::Low), ..Default::default() } },
            Command::MoveTicket { squad: "acme".into(), ticket: 3, status: Some(TicketStatus::Done), before: None },
            Command::MoveTicket { squad: "acme".into(), ticket: 3, status: None, before: Some(2) },
            Command::CommentTicket { squad: "acme".into(), ticket: 3, text: "also the footer".into() },
            Command::TicketHistory { squad: "acme".into(), ticket: 3 },
        ];
        for command in commands {
            let text = serde_json::to_string(&command).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&text).unwrap(), command, "{text}");
        }
        // `null` clears; left out, it stays.
        let clear: TicketEdit = serde_json::from_value(json!({ "assignee": null })).unwrap();
        assert_eq!(clear.assignee, Some(None));
        let keep: TicketEdit = serde_json::from_value(json!({ "title": "x" })).unwrap();
        assert_eq!((keep.assignee, keep.project), (None, None));
        assert!(TicketEdit::default().is_empty());
        let edit = Command::EditTicket { squad: "acme".into(), ticket: 3, changes: TicketEdit { project: Some(None), ..Default::default() } };
        assert_eq!(serde_json::to_value(&edit).unwrap(), json!({ "type": "edit_ticket", "squad": "acme", "ticket": 3, "changes": { "project": null } }));
        let history = Event::TicketHistory { squad: "acme".into(), ticket: 3, entries: vec![TicketEntry { at: 1, by: "you".into(), kind: "edited".into(), text: "title".into() }] };
        assert_eq!(history.squad(), Some("acme"));
        assert_eq!(serde_json::from_value::<Event>(serde_json::to_value(&history).unwrap()).unwrap(), history);
    }

    #[test]
    fn a_move_and_its_hand_over_travel_as_the_squads_and_an_older_snapshot_has_none() {
        let read = Command::HandOver { squad: "acme".into(), session: 12 };
        assert_eq!(serde_json::to_value(&read).unwrap(), json!({ "type": "hand_over", "squad": "acme", "session": 12 }));
        let moved = engines::HandOver { member: "backend".into(), from_session: 2, to_session: 12, from: Engine::Claude, to: Engine::Codex, why: engines::Why::Drain, at: 1_760_000_000, ticket: Some(42) };
        let told = Event::MemberMoved { squad: "acme".into(), hand_over: moved.clone() };
        let back = Event::HandOver { squad: "acme".into(), session: 12, packet: "[equipe] You are backend".into(), lines: vec![Entry::Reply { text: "on it".into() }], lines_at: vec![Some(1_759_999_000)] };
        for event in [told, back] {
            assert_eq!(event.squad(), Some("acme"));
            assert_eq!(event.session(), None, "the squad's, not a conversation's own event");
            assert_eq!(serde_json::from_value::<Event>(serde_json::to_value(&event).unwrap()).unwrap(), event);
        }
        // An older daemon's answer: nothing kept, nothing shown.
        let bare: Event = serde_json::from_value(json!({ "type": "hand_over", "squad": "acme", "session": 12 })).unwrap();
        assert_eq!(bare, Event::HandOver { squad: "acme".into(), session: 12, packet: String::new(), lines: vec![], lines_at: vec![] });
        let snapshot: Snapshot = serde_json::from_value(json!({ "squad": "acme", "sessions": [] })).unwrap();
        assert!(snapshot.hand_overs.is_empty());
        let with = Snapshot { hand_overs: vec![moved], ..snapshot };
        assert_eq!(serde_json::from_value::<Snapshot>(serde_json::to_value(&with).unwrap()).unwrap(), with);
    }

    #[test]
    fn a_deleted_squad_is_told_every_screen_with_where_it_went_and_where_to_go() {
        let cmd = Command::DeleteSquad { squad: "acme".into(), purge: false };
        assert_eq!(serde_json::to_value(&cmd).unwrap(), json!({ "type": "delete_squad", "squad": "acme" }), "as an older daemon reads it");
        let purge = Command::DeleteSquad { squad: "acme".into(), purge: true };
        assert_eq!(serde_json::to_value(&purge).unwrap(), json!({ "type": "delete_squad", "squad": "acme", "purge": true }));
        let gone = Event::SquadDeleted { squad: "acme".into(), moved_to: "/h/.equipe/deleted/acme-20261110-090000".into(), next: Some("beta".into()), freed: 12_000_000_000, purged: false };
        let purged = Event::SquadDeleted { squad: "acme".into(), moved_to: "/h/.equipe/deleted/acme-20261110-090000".into(), next: None, freed: 1, purged: true };
        let failed = Event::SquadNotDeleted { squad: "acme".into(), why: "no such squad".into() };
        for event in [gone, purged, failed] {
            assert!(event.for_everyone(), "screens on other squads drop it from their lists too");
            assert_eq!(event.session(), None);
            assert_eq!(serde_json::from_value::<Event>(serde_json::to_value(&event).unwrap()).unwrap(), event);
        }
        let last: Event = serde_json::from_value(json!({ "type": "squad_deleted", "squad": "acme", "moved_to": "/x" })).unwrap();
        assert_eq!(last, Event::SquadDeleted { squad: "acme".into(), moved_to: "/x".into(), next: None, freed: 0, purged: false }, "an older daemon's: none left, nothing said freed");
    }

    #[test]
    fn only_the_person_accepts_and_it_travels_as_json() {
        let cmd = Command::Accept { squad: "acme".into(), ticket: 3 };
        assert_eq!(serde_json::to_value(&cmd).unwrap(), json!({ "type": "accept", "squad": "acme", "ticket": 3 }));
        assert_eq!(serde_json::to_value(TicketStatus::InProgress).unwrap(), json!("in_progress"));
    }

    #[test]
    fn why_work_is_off_main_travels_only_when_known_and_kept_work_stops_asking() {
        let cmd = Command::KeepOnBranch { squad: "acme".into(), ticket: 3 };
        assert_eq!(serde_json::to_value(&cmd).unwrap(), json!({ "type": "keep_on_branch", "squad": "acme", "ticket": 3 }));
        let done = Ticket { status: TicketStatus::Done, branch: Some("equipe/x".into()), merged: Some(false), ..ticket(3) };
        // Unknown: left out of the wire, and an older daemon's ticket reads as unknown.
        let wire = serde_json::to_value(&done).unwrap();
        assert!(wire.get("off_main").is_none(), "{wire}");
        assert_eq!(serde_json::from_value::<Ticket>(wire).unwrap().off_main, None);
        let failed = Ticket { off_main: Some(OffMain::Conflict { detail: "a.rs".into() }), ..done.clone() };
        assert_eq!(serde_json::to_value(&failed).unwrap()["off_main"], json!({ "why": "conflict", "detail": "a.rs" }));
        assert!(done.waits_to_merge() && failed.waits_to_merge());
        let kept = Ticket { off_main: Some(OffMain::Kept), ..done };
        assert_eq!(serde_json::to_value(&kept).unwrap()["off_main"], json!({ "why": "kept" }));
        assert!(kept.not_on_main() && !kept.waits_to_merge(), "still off main, no longer asking");
    }

    #[test]
    fn modes_read_the_way_people_type_them_and_default_to_auto() {
        assert_eq!(Mode::default(), Mode::Auto);
        assert_eq!(Mode::parse("Ask"), Some(Mode::Ask));
        assert_eq!(Mode::parse("full-access"), Some(Mode::Full));
        assert_eq!(Mode::parse("yolo"), None);
        let cmd = Command::Decide { squad: "acme".into(), approval: 7, decision: Decision::Always, words: None, said: None };
        assert_eq!(serde_json::to_value(&cmd).unwrap(), json!({ "type": "decide", "squad": "acme", "approval": 7, "decision": "always" }));
        let event = Event::ApprovalRequested {
            squad: "acme".into(),
            approval: Approval {
                id: 7,
                session: 2,
                member: "frontend".into(),
                ticket: Some(3),
                tool: "Bash".into(),
                action: "npm publish".into(),
                reason: None,
                preview: None,
                ask: None,
            },
        };
        assert_eq!(event.squad(), Some("acme"));
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&event).unwrap()).unwrap(), event);
    }

    #[test]
    fn plan_usage_says_its_engine_and_an_older_one_without_is_claudes() {
        let window = PlanWindow { used_percent: 42, resets_at: 1_760_630_400 };
        let codex = Event::PlanUsage { usage: PlanUsage { five_hour: None, seven_day: Some(window) }, engine: Engine::Codex };
        let json = serde_json::to_value(&codex).unwrap();
        assert_eq!(json, json!({ "type": "plan_usage", "engine": "codex", "usage": { "five_hour": null, "seven_day": { "used_percent": 42, "resets_at": 1_760_630_400 } } }));
        assert_eq!(serde_json::from_value::<Event>(json).unwrap(), codex);
        // From a daemon before engines were told apart: Claude's.
        let old = json!({ "type": "plan_usage", "usage": { "five_hour": { "used_percent": 7, "resets_at": 1 }, "seven_day": null } });
        assert!(matches!(serde_json::from_value::<Event>(old).unwrap(), Event::PlanUsage { engine: Engine::Claude, usage } if usage.five_hour.is_some()));
        assert!(codex.for_everyone() && codex.session().is_none());
    }

    #[test]
    fn a_snapshot_carries_every_engines_plan_and_an_older_one_none() {
        let plan = EnginePlan { engine: Engine::Codex, usage: PlanUsage::default(), plan_type: Some("pro".into()), at: 1_760_000_000 };
        let snapshot = Snapshot { squad: "acme".into(), plans: vec![plan.clone()], ..Default::default() };
        let json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(json["plans"][0], json!({ "engine": "codex", "usage": { "five_hour": null, "seven_day": null }, "plan_type": "pro", "at": 1_760_000_000 }));
        assert_eq!(serde_json::from_value::<Snapshot>(json).unwrap(), snapshot);
        // An older daemon's snapshot: no `plans`; an older plan: no type, no time.
        let old: Snapshot = serde_json::from_value(json!({ "squad": "acme", "sessions": [] })).unwrap();
        assert!(old.plans.is_empty() && old.plan.is_none());
        let bare: EnginePlan = serde_json::from_value(json!({ "engine": "claude", "usage": { "five_hour": null, "seven_day": null } })).unwrap();
        assert_eq!((bare.plan_type, bare.at), (None, 0));
    }

    #[test]
    fn commands_serialize_with_a_type_tag() {
        let cmd = Command::Submit { session: 1, text: "hi".into(), about: None };
        assert_eq!(
            serde_json::to_value(&cmd).unwrap(),
            json!({ "type": "submit", "session": 1, "text": "hi" })
        );
    }

    #[test]
    fn design_session_and_taste_commands_and_events_round_trip() {
        use design::{PickReason, PickSide, QuickReaction, TasteSignal};
        use design_session::SessionFrom;
        let commands = [
            Command::StartDesignSession { squad: "acme".into(), project: Some("web".into()), page: "Pricing".into(), from: SessionFrom::Ticket { ticket: 9 } },
            Command::StartDesignSession { squad: "acme".into(), project: None, page: "Home".into(), from: SessionFrom::DesignScreen },
            Command::TasteSignals {
                squad: "acme".into(),
                project: Some("web".into()),
                signals: vec![
                    TasteSignal::Pick { a: "/a.png".into(), b: "/b.png".into(), chose: Some(PickSide::A), reasons: vec![PickReason::Colors] },
                    TasteSignal::React { picture: None, label: "Round 1".into(), reaction: QuickReaction::Up, reasons: vec![] },
                ],
            },
            Command::KeepReference {
                squad: "acme".into(),
                session: Some(3),
                project: Some("web".into()),
                card: references::RefCard { picture: "/h/visuals/refs/0123456789abcdef.png".into(), title: "Command menu".into(), site: "21st.dev".into(), link: "https://21st.dev/r/cmdk".into(), kind: references::RefKind::Component, why: "Fast".into(), take: "Grouped rows".into(), leave: "Neon".into(), pattern: "command-menu".into() },
            },
            Command::TryReference { squad: "acme".into(), project: None, card: references::RefCard { title: "Button".into(), link: "https://ui.shadcn.com/docs/components/button".into(), ..Default::default() } },
            Command::LivePreview { squad: "acme".into(), session: Some(3), url: "http://localhost:4899/".into(), open: true },
            Command::EndDesignSession { squad: "acme".into(), designer: 4 },
            Command::UseDesignVariant { squad: "acme".into(), designer: 4, project: Some("web".into()), page: "Pricing".into(), variant: Some("B".into()), url: Some("http://localhost:5173/b".into()) },
        ];
        for command in commands {
            let json = serde_json::to_string(&command).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), command, "{json}");
        }
        assert_eq!(
            serde_json::to_value(Command::StartDesignSession { squad: "a".into(), project: None, page: "Home".into(), from: SessionFrom::Member }).unwrap(),
            json!({ "type": "start_design_session", "squad": "a", "page": "Home", "from": { "kind": "member" } })
        );
        let events = [
            Event::DesignSessionStarted { squad: "acme".into(), designer: 4, project: Some("web".into()), page: "Pricing".into(), from: SessionFrom::Pm { ticket: Some(9) } },
            Event::OpenTasteTuner { squad: "acme".into(), project: None },
            Event::DesignVariantUsed { squad: "acme".into(), designer: 4, ticket: 12, variant: Some("B".into()), updated: false },
        ];
        for event in events {
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event, "{json}");
            assert_eq!(event.squad(), Some("acme"));
            assert_eq!(event.session(), None, "a screen's, never a conversation's");
        }
    }

    #[test]
    fn events_round_trip_through_json() {
        // The contract must survive a socket, not just a channel.
        let events = [
            Event::SessionStarted {
                session: 1,
                project: "/repo".into(),
                engine: Engine::Claude,
                model: None,
                workspace: Some(Workspace { branch: "equipe/try-1".into(), base: "abc".into(), path: "/w".into() }),
                member: Some(Member { role: "frontend".into(), name: "frontend-2".into() }),
                squad: Some("acme".into()),
            },
            Event::TicketChanged { squad: "acme".into(), ticket: ticket(3) },
            Event::WorkStarted { session: 1, ticket: 3, title: "Hero".into(), project: "/site".into(), workspace: None, of: None },
            Event::MessageQueued { session: 1, text: "also the footer".into(), project: None },
            Event::Notice { undo: None, session: 2, text: "↪ You → frontend: hi".into() },
            Event::TextDelta { session: 1, text: "안녕".into() },
            Event::ToolUse { session: 1, tool: "Edit".into(), target: Some("a.rs".into()), label: None, background: false },
            Event::Plan { session: 1, steps: vec![PlanStep { text: "Write the test".into(), state: PlanState::Active }, PlanStep { text: "Fix it".into(), state: PlanState::Pending }] },
            Event::TurnEnded {
                session: 1,
                outcome: TurnOutcome::Interrupted,
                usage: Some(Usage { input_tokens: Some(3), output_tokens: None, ..Default::default() }),
            },
            Event::Error { session: None, message: "no engine".into(), next: Some("equipe login".into()) },
        ];
        for event in events {
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event, "{json}");
        }
    }

    #[test]
    fn a_session_spec_round_trips() {
        let spec = SessionSpec {
            engine: None,
            model: Some("haiku".into()),
            access: Access::EditFiles,
            cwd: "/repo".into(),
            role: Some("frontend".into()),
            squad: Some("acme".into()),
        };
        let cmd = Command::Start { session: 7, spec };
        let json = serde_json::to_string(&cmd).unwrap();
        assert!(json.contains("\"edit_files\""), "{json}");
        assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), cmd);
    }

    #[test]
    fn session_ids_are_random_and_json_safe() {
        let a = new_session_id();
        let b = new_session_id();
        assert_ne!(a, b);
        assert!(a < (1 << 53) && a > 0);
    }

    #[test]
    fn requeue_and_execution_lifecycle_are_stable_on_the_wire() {
        let command = Command::Requeue { squad: "acme".into(), ticket: 7, operation: "approve:9".into(), how: Recovery::Resume };
        assert_eq!(serde_json::to_value(&command).unwrap(), json!({
            "type": "requeue", "squad": "acme", "ticket": 7, "operation": "approve:9", "how": { "how": "resume" }
        }));
        // Sent without `how`: the same member goes on.
        let bare: Command = serde_json::from_value(json!({ "type": "requeue", "squad": "acme", "ticket": 7, "operation": "approve:9" })).unwrap();
        assert_eq!(bare, command);
        let reassign = Command::Requeue { squad: "acme".into(), ticket: 7, operation: "o".into(), how: Recovery::Reassign("backend-3".into()) };
        let wire = serde_json::to_value(&reassign).unwrap();
        assert_eq!(wire["how"], json!({ "how": "reassign", "member": "backend-3" }));
        assert_eq!(serde_json::from_value::<Command>(wire).unwrap(), reassign);
        let execution = TicketExecution {
            state: ExecutionState::Stalled,
            session: 11,
            operation: "start:1".into(),
            generation: 2,
            heartbeat_at: 100,
            lease_expires_at: 0,
            reason: Some(stall_reason::LEASE_EXPIRED.into()),
            pause: None,
            head: Some("1a2b3c4".into()),
            dirty: Some(2),
            waited_for: None,
        };
        assert_eq!(serde_json::from_value::<TicketExecution>(serde_json::to_value(&execution).unwrap()).unwrap(), execution);
        // A paused run says why and when it goes on; a run that isn't says nothing of it.
        let paused = TicketExecution {
            state: ExecutionState::Active,
            pause: Some(RunPause { why: PauseWhy::EngineLimit, engine: Some(Engine::Claude), resumes_at: Some(500), moves_to: Some(Engine::Codex), cause: None, attempt: 0 }),
            ..execution.clone()
        };
        let wire = serde_json::to_value(&paused).unwrap();
        assert_eq!(wire["pause"], json!({ "why": "engine_limit", "engine": "claude", "resumes_at": 500, "moves_to": "codex" }));
        assert_eq!(serde_json::from_value::<TicketExecution>(wire).unwrap(), paused);
        assert!(serde_json::to_value(&execution).unwrap().get("pause").is_none());
        for state in [ExecutionState::Active, ExecutionState::Queued, ExecutionState::Waiting, ExecutionState::Stalled, ExecutionState::Stopped] {
            assert_eq!(ExecutionState::parse(state.code()), state);
            assert_eq!(serde_json::to_value(state).unwrap(), json!(state.code()));
        }
    }

    #[test]
    fn every_screen_reads_a_tickets_run_the_same_way() {
        let run = |state: ExecutionState, lease_expires_at: u64| {
            Some(Box::new(TicketExecution {
                state,
                session: 1,
                operation: "start:1".into(),
                generation: 1,
                heartbeat_at: 0,
                lease_expires_at,
                reason: None,
                pause: None,
                head: None,
                dirty: None,
                waited_for: None,
            }))
        };
        let mut t = ticket(1);
        t.status = TicketStatus::InProgress;
        assert_eq!(t.run_view(100, None), None, "an older daemon keeps no runs: nothing is said");
        t.execution = run(ExecutionState::Active, 200);
        assert_eq!(t.run_view(100, None), Some(RunView::Active));
        assert_eq!(t.run_view(100, Some(true)), Some(RunView::Active));
        assert_eq!(t.run_view(100, Some(false)), Some(RunView::Paused), "its member idle while it says active: paused");
        assert_eq!(t.run_view(300, Some(true)), Some(RunView::Paused), "its lease ran out");
        t.execution = run(ExecutionState::Stalled, 0);
        assert_eq!(t.run_view(100, Some(true)), Some(RunView::Stalled));
        t.status = TicketStatus::Todo;
        assert_eq!(t.run_view(100, None), None);
        t.execution = run(ExecutionState::Queued, 0);
        assert_eq!(t.run_view(100, None), Some(RunView::Queued));
        t.status = TicketStatus::Review;
        t.execution = run(ExecutionState::Stopped, 0);
        assert_eq!(t.run_view(100, None), None, "work handed in has no run to show");
    }

    #[test]
    fn a_snapshot_round_trips() {
        let snapshot = Snapshot {
            squad: "acme".into(),
            projects: vec!["/repo".into()],
            hq: Some("/repo".into()),
            hand_overs: Vec::new(),
            requests: Vec::new(),
            stops: Vec::new(),
            decided: Vec::new(),
            returns: Vec::new(),
            cancels: Vec::new(),
            reviews_run: Vec::new(),
            cost_policy: None,
            deploys: Vec::new(),
            resting: vec!["qa".into()],
            put_away: vec![PutAway { session: 51, project: Some("web".into()), title: Some("the pricing page".into()), at: 1_760_000_000, auto: false }],
            words: None,
            words_all: false,
            auto_put_away_off: false,
            routines: vec![routines::Routine { id: 1, title: "Weekly report".into(), prompt: "Sum up the week".into(), when: routines::Schedule::Daily { hour: 9, minute: 0 }, on: true, last_run: None, next_run: Some(1) }],
            tickets: vec![ticket(1)],
            reviews: vec![review::CodeReview {
                ticket: 1,
                model: "nvidia/nemotron-test".into(),
                verdict: review::ReviewVerdict::Risky,
                summary: "The check is skipped on error.".into(),
                risks: vec![review::ReviewPoint { file: "src/auth.rs".into(), line: Some(42), why: "An error lets the request through.".into() }],
                missing_tests: vec!["A failed lookup is refused.".into()],
                truncated: true,
                at: 3,
            }],
            mode: Mode::ReadOnly,
            approvals: Vec::new(),
            questions: vec![decide::QuestionSet {
                id: 3,
                session: 9,
                member: "pm".into(),
                ticket: None,
                questions: vec![decide::Question {
                    question: "Which plan?".into(),
                    header: "Plan".into(),
                    options: vec![decide::Choice { label: "Pro".into(), description: String::new(), ..Default::default() }, decide::Choice { label: "Free".into(), description: "for now".into(), ..Default::default() }],
                    multi_select: false,
                    ..Default::default()
                }],
                asked_at: 1,
                review: false,
                retro: None,
            }],
            team_changes: vec![team::TeamChange {
                id: 5,
                change: team::Change::Add,
                role: "mobile".into(),
                count: 1,
                member: None,
                engine: None,
                model: None,
                effort: None,
                reason: "T-1 waits".into(),
                unblocks: vec![1],
                by: "pm".into(),
                session: 9,
                proposed_at: 2,
                busy_on: None,
            }],
            accepts: vec![accept::AcceptProposal {
                id: 6,
                verdict: accept::Verdict::Accept,
                tickets: vec![1],
                note: String::new(),
                summary: String::new(),
                by: "pm".into(),
                session: 9,
                proposed_at: 2,
            }],
            routine_proposals: vec![routines::RoutineProposal {
                id: 8,
                routine: routines::Routine { id: 0, title: "Weekly check-in".into(), prompt: "Sum up the week".into(), when: routines::Schedule::Weekly { weekday: 1, hour: 9, minute: 0 }, on: true, last_run: None, next_run: None },
                reason: "Nobody wakes the PM".into(),
                by: "pm".into(),
                session: 9,
                proposed_at: 3,
            }],
            idle_wake_hours: Some(24),
            notify: None,
            subagents_at_once: Some(8),
            parallel: lanes::Parallel::max(8, 20),
            pacing: Vec::new(),
            model_choice: tiers::ModelChoice::Off,
            design_reviewer: engines::Reviewer::Same,
            signals: Vec::new(),
            scale: Some(2),
            suggestions_off: false,
            plan: None,
            plans: vec![EnginePlan { engine: Engine::Codex, usage: PlanUsage::default(), plan_type: None, at: 7 }],
            engine_switching: engines::Switching::Auto,
            pm_accepts: true,
            role_models: vec![RoleModel { role: "qa".into(), engine: Engine::Codex, model: Some("gpt-6.1-sol".into()), effort: Some("high".into()) }],
            secret_asks: Vec::new(),
            cli_sign_ins: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_status: Vec::new(),
            verifications: Vec::new(),
            login_offers: Vec::new(),
            engine_proposals: Vec::new(),
            desktop: DesktopState::default(),
            sessions: vec![SessionInfo {
                session: 9,
                project: "/repo".into(),
                member: Some(Member { role: "pm".into(), name: "pm".into() }),
                engine: Engine::Codex,
                model: Some("m".into()),
                asked_model: None,
                access: Access::ReadOnly,
                workspace: None,
                state: SessionState::Working,
                title: Some("fix it".into()),
                tokens: 12,
                context: None,
                recent: vec![Entry::User { text: "fix it".into(), kept: Vec::new() }, Entry::Reply { text: "on it".into() }],
                recent_at: vec![Some(1_762_300_000), None],
                queued: vec!["and the tests".into()],
                queued_project: None,
                queued_in: vec![None],
                steering: Vec::new(),
                steering_in: vec![],
                lane: None,
                run: None,
                estimate: None,
                work: Some(WorkInfo { ticket: 1, project: "/repo".into(), workspace: None }),
                mode: Some(Mode::Ask),
                effort: Some("high".into()),
                subagents: vec![SubagentInfo { id: "toolu_1".into(), what: "Read the logs".into(), step: Some("Read build.log".into()), secs: 42, ..Default::default() }],
                compacting: None,
                visuals: Vec::new(),
            }],
            allowed: vec!["Bash(npm install:*)".into()],
            autonomy: Some(autonomy::State::default()),
            browsers_shown: true,
            disk: None,
            next_wake_at: Some(1_795_300_800),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(serde_json::from_str::<Snapshot>(&json).unwrap(), snapshot);
        // A top-level number, as the hosted team's agent reads it; left out when nothing is scheduled.
        assert_eq!(serde_json::to_value(&snapshot).unwrap()["next_wake_at"], json!(1_795_300_800));
        let none = Snapshot { next_wake_at: None, ..snapshot };
        assert!(serde_json::to_value(&none).unwrap().get("next_wake_at").is_none());
    }

    #[test]
    fn when_lines_were_said_travels_beside_them_and_older_peers_go_without() {
        let info = |recent_at: Option<serde_json::Value>| {
            let mut v = json!({
                "session": 2, "project": "/repo", "engine": "claude", "model": null, "access": "read_only", "workspace": null,
                "state": "ready", "title": null, "tokens": 0, "recent": [{ "kind": "user", "text": "hi" }, { "kind": "reply", "text": "hello" }],
            });
            if let Some(at) = recent_at {
                v["recent_at"] = at;
            }
            v
        };
        // An older daemon's snapshot: no times, and none shown.
        let old: SessionInfo = serde_json::from_value(info(None)).unwrap();
        assert!(old.recent_at.is_empty());
        // A newer one's: one per line, `null` where not known.
        let new: SessionInfo = serde_json::from_value(info(Some(json!([1_762_300_000, null])))).unwrap();
        assert_eq!(new.recent_at, vec![Some(1_762_300_000), None]);
        let sent = serde_json::to_value(&new).unwrap();
        assert_eq!(sent["recent_at"], json!([1_762_300_000, null]));
        assert_eq!(sent["recent"], info(None)["recent"], "the lines themselves as before, for an older screen");
        assert!(serde_json::to_value(&old).unwrap().get("recent_at").is_none(), "none known: not sent");

        let back = json!({ "type": "conversation_back", "session": 5, "lines": [{ "kind": "user", "text": "hi" }] });
        let Event::ConversationBack { lines_at, .. } = serde_json::from_value(back).unwrap() else { panic!("conversation back") };
        assert!(lines_at.is_empty());
        let back = Event::ConversationBack { session: 5, title: None, lines: vec![Entry::User { text: "hi".into(), kept: Vec::new() }], lines_at: vec![Some(9)] };
        assert_eq!(serde_json::to_value(&back).unwrap()["lines_at"], json!([9]));
        assert_eq!(serde_json::from_value::<Event>(serde_json::to_value(&back).unwrap()).unwrap(), back);
    }

    #[test]
    fn questions_are_asked_answered_and_closed_as_json_and_older_snapshots_have_none() {
        let answers = vec![decide::Answer::pick(0), decide::Answer::skipped()];
        let cmd = Command::AnswerQuestions { squad: "acme".into(), id: 7, answers: answers.clone(), about: None };
        assert_eq!(serde_json::to_value(&cmd).unwrap(), json!({ "type": "answer_questions", "squad": "acme", "id": 7, "answers": [{ "picked": [0] }, {}] }));
        let dismiss = Command::DismissQuestions { squad: "acme".into(), id: 7 };
        assert_eq!(serde_json::to_value(&dismiss).unwrap(), json!({ "type": "dismiss_questions", "squad": "acme", "id": 7 }));
        for command in [cmd, dismiss] {
            assert_eq!(serde_json::from_str::<Command>(&serde_json::to_string(&command).unwrap()).unwrap(), command);
        }
        let set = decide::QuestionSet { id: 7, session: 2, member: "backend".into(), ticket: Some(3), questions: vec![], asked_at: 5, review: false, retro: None };
        let events = [
            Event::QuestionsAsked { squad: "acme".into(), questions: set },
            Event::QuestionsClosed { squad: "acme".into(), id: 7, answers: Some(answers) },
            Event::QuestionsClosed { squad: "acme".into(), id: 7, answers: None },
        ];
        for event in events {
            assert_eq!((event.squad(), event.session()), (Some("acme"), None));
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event, "{json}");
        }
        assert_eq!(serde_json::to_value(Event::QuestionsClosed { squad: "a".into(), id: 1, answers: None }).unwrap(), json!({ "type": "questions_closed", "squad": "a", "id": 1 }));
        let old: Snapshot = serde_json::from_str(r#"{"squad":"acme","sessions":[]}"#).unwrap();
        assert!(old.questions.is_empty());
        assert!(serde_json::to_value(&old).unwrap().get("questions").is_none(), "none: the wire as before");
    }

    #[test]
    fn decisions_in_words_go_on_the_wire_beside_what_older_phones_and_daemons_send() {
        use by_words::{Said, Via};
        // An older phone's decide and confirm_accept: no `via`, read as a card's.
        let old: Command = serde_json::from_value(json!({ "type": "decide", "squad": "acme", "approval": 7, "decision": "allow" })).unwrap();
        assert_eq!(old, Command::Decide { squad: "acme".into(), approval: 7, decision: Decision::Allow, words: None, said: None });
        let old: Command = serde_json::from_value(json!({ "type": "confirm_accept", "squad": "acme", "id": 7, "tickets": [{ "ticket": 1 }] })).unwrap();
        assert!(matches!(old, Command::ConfirmAccept { said: None, .. }));
        // Call mode's: how it was said, and the words, beside the same fields.
        let voiced = Command::Decide { squad: "acme".into(), approval: 7, decision: Decision::Allow, words: None, said: Some(Said { via: Via::Voice, utterance: "응 해".into() }) };
        let wire = json!({ "type": "decide", "squad": "acme", "approval": 7, "decision": "allow", "via": "voice", "utterance": "응 해" });
        assert_eq!(serde_json::to_value(&voiced).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Command>(wire).unwrap(), voiced);
        let confirmed = Command::ConfirmAccept { squad: "acme".into(), id: 7, tickets: vec![accept::Confirmed::only(1)], said: Some(Said { via: Via::Voice, utterance: "yes".into() }) };
        let wire = serde_json::to_value(&confirmed).unwrap();
        assert_eq!((wire["via"].clone(), wire["utterance"].clone()), (json!("voice"), json!("yes")));
        assert_eq!(serde_json::from_value::<Command>(wire).unwrap(), confirmed);
        // A message said: only what it has.
        let say: Command = serde_json::from_value(json!({ "type": "say", "squad": "acme", "session": 3, "text": "merge T-12" })).unwrap();
        assert_eq!(say, Command::Say { squad: "acme".into(), session: 3, text: "merge T-12".into(), via: Via::Typed, all: false, later: false, pasted: false, about: None, device: None, nonce: None, attachments: Vec::new(), system: false });
        let all = Command::Say { squad: "acme".into(), session: 3, text: "ㄱㄱ".into(), via: Via::Dictated, all: true, later: false, pasted: false, about: Some(None), device: None, nonce: None, attachments: Vec::new(), system: false };
        assert_eq!(serde_json::to_value(&all).unwrap(), json!({ "type": "say", "squad": "acme", "session": 3, "text": "ㄱㄱ", "via": "dictated", "all": true, "about": null }));
        assert_eq!(serde_json::from_value::<Command>(serde_json::to_value(&all).unwrap()).unwrap(), all);
        // Its key, for a message sent again: on the wire only when there is one.
        let keyed = Command::Say { squad: "acme".into(), session: 3, text: "ㄱㄱ".into(), via: Via::Dictated, all: true, later: false, pasted: false, about: Some(None), device: None, nonce: Some(42), attachments: Vec::new(), system: false };
        assert_eq!(serde_json::to_value(&keyed).unwrap()["nonce"], json!(42));
        assert_eq!(serde_json::from_value::<Command>(serde_json::to_value(&keyed).unwrap()).unwrap(), keyed);
        // A daemon from before has no words in its snapshot: the screen sends `submit`.
        let before: Snapshot = serde_json::from_str(r#"{"squad":"acme","sessions":[]}"#).unwrap();
        assert_eq!(before.words, None);
        let now = Snapshot { words: Some(vec![]), ..Snapshot::default() };
        assert_eq!(serde_json::to_value(&now).unwrap()["words"], json!([]));
        assert!(!before.words_all, "off unless the person turned it on");
        let set = Command::SetWordsAll { squad: "acme".into(), on: true };
        assert_eq!(serde_json::to_value(&set).unwrap(), json!({ "type": "set_words_all", "squad": "acme", "on": true }));
        let closed = Event::WordsClosed { squad: "acme".into(), id: 4, outcome: by_words::Outcome::Undone, text: String::new() };
        assert_eq!(serde_json::to_value(&closed).unwrap(), json!({ "type": "words_closed", "squad": "acme", "id": 4, "outcome": "undone" }));
    }

    #[test]
    fn acceptances_are_proposed_confirmed_or_declined_as_json_and_older_snapshots_have_none() {
        let confirm = Command::ConfirmAccept {
            squad: "acme".into(),
            id: 7,
            tickets: vec![accept::Confirmed { ticket: 1, merge: Some(accept::Land::Merge) }, accept::Confirmed::only(3)],
            said: None,
        };
        assert_eq!(
            serde_json::to_value(&confirm).unwrap(),
            json!({ "type": "confirm_accept", "squad": "acme", "id": 7, "tickets": [{ "ticket": 1, "merge": "merge" }, { "ticket": 3 }] })
        );
        let decline = Command::DeclineAccept { squad: "acme".into(), id: 7 };
        assert_eq!(serde_json::to_value(&decline).unwrap(), json!({ "type": "decline_accept", "squad": "acme", "id": 7 }));
        let words = Command::ProposeAccept { squad: "acme".into(), session: 1, verdict: accept::Verdict::Accept, tickets: vec![1, 3], note: String::new() };
        assert_eq!(serde_json::to_value(&words).unwrap(), json!({ "type": "propose_accept", "squad": "acme", "session": 1, "verdict": "accept", "tickets": [1, 3] }));
        for command in [confirm, decline, words] {
            assert_eq!(serde_json::from_str::<Command>(&serde_json::to_string(&command).unwrap()).unwrap(), command);
        }
        let proposal = accept::AcceptProposal { id: 7, verdict: accept::Verdict::Changes, tickets: vec![4], note: "헤더가 깨져요".into(), summary: String::new(), by: "pm".into(), session: 1, proposed_at: 3 };
        let events = [
            Event::AcceptProposed { squad: "acme".into(), proposal },
            Event::AcceptClosed { squad: "acme".into(), id: 7, confirmed: true, tickets: vec![4] },
            Event::AcceptClosed { squad: "acme".into(), id: 7, confirmed: false, tickets: vec![] },
        ];
        for event in events {
            assert_eq!((event.squad(), event.session(), event.for_everyone()), (Some("acme"), None, false));
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event, "{json}");
        }
        assert_eq!(
            serde_json::to_value(Event::AcceptClosed { squad: "a".into(), id: 1, confirmed: false, tickets: vec![] }).unwrap(),
            json!({ "type": "accept_closed", "squad": "a", "id": 1, "confirmed": false })
        );
        let old: Snapshot = serde_json::from_str(r#"{"squad":"acme","sessions":[]}"#).unwrap();
        assert!(old.accepts.is_empty());
        assert!(serde_json::to_value(&old).unwrap().get("accepts").is_none(), "none: the wire as before");
    }

    #[test]
    fn team_changes_are_proposed_approved_or_declined_as_json_and_older_snapshots_have_none() {
        let approve = Command::ApproveTeamChange { squad: "acme".into(), id: 7 };
        assert_eq!(serde_json::to_value(&approve).unwrap(), json!({ "type": "approve_team_change", "squad": "acme", "id": 7 }));
        let decline = Command::DeclineTeamChange { squad: "acme".into(), id: 7 };
        assert_eq!(serde_json::to_value(&decline).unwrap(), json!({ "type": "decline_team_change", "squad": "acme", "id": 7 }));
        for command in [approve, decline] {
            assert_eq!(serde_json::from_str::<Command>(&serde_json::to_string(&command).unwrap()).unwrap(), command);
        }
        let change = team::TeamChange {
            id: 7,
            change: team::Change::Remove,
            role: "qa".into(),
            count: 1,
            member: Some("qa-2".into()),
            engine: None,
            model: None,
            effort: None,
            reason: "idle".into(),
            unblocks: vec![],
            by: "pm".into(),
            session: 1,
            proposed_at: 3,
            busy_on: Some(4),
        };
        let events = [
            Event::TeamChangeProposed { squad: "acme".into(), change },
            Event::TeamChangeClosed { squad: "acme".into(), id: 7, approved: true, members: vec!["qa-2".into()] },
            Event::TeamChangeClosed { squad: "acme".into(), id: 7, approved: false, members: vec![] },
        ];
        for event in events {
            assert_eq!((event.squad(), event.session(), event.for_everyone()), (Some("acme"), None, false));
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event, "{json}");
        }
        assert_eq!(
            serde_json::to_value(Event::TeamChangeClosed { squad: "a".into(), id: 1, approved: false, members: vec![] }).unwrap(),
            json!({ "type": "team_change_closed", "squad": "a", "id": 1, "approved": false })
        );
        let old: Snapshot = serde_json::from_str(r#"{"squad":"acme","sessions":[]}"#).unwrap();
        assert!(old.team_changes.is_empty());
        assert!(serde_json::to_value(&old).unwrap().get("team_changes").is_none(), "none: the wire as before");
    }

    #[test]
    fn older_messages_without_members_still_parse() {
        // A screen from before members existed sends specs without a role.
        let spec: SessionSpec = serde_json::from_str(r#"{"engine":null,"model":null,"access":"read_only","cwd":"/r"}"#).unwrap();
        assert_eq!(spec.role, None);
    }

    #[test]
    fn always_allow_rules_are_listed_and_taken_back_per_squad() {
        let cmd = Command::Disallow { squad: "acme".into(), rule: "Bash(npm install:*)".into() };
        assert_eq!(serde_json::to_value(&cmd).unwrap(), json!({ "type": "disallow", "squad": "acme", "rule": "Bash(npm install:*)" }));
        let event = Event::Allowed { squad: "acme".into(), rules: vec!["Bash(gh:*)".into()] };
        assert_eq!((event.squad(), event.session()), (Some("acme"), None));
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
    }

    #[test]
    fn a_snapshot_from_an_older_daemon_has_no_rules_and_browsers_hidden_and_says_nothing_new() {
        let snapshot: Snapshot = serde_json::from_str(r#"{"squad":"acme","sessions":[]}"#).unwrap();
        assert!(snapshot.allowed.is_empty() && !snapshot.browsers_shown);
        // Nothing new is written when there is nothing to say: older screens read the same bytes.
        let json = serde_json::to_value(&snapshot).unwrap();
        assert!(json.get("allowed").is_none() && json.get("browsers_shown").is_none(), "{json}");
    }

    #[test]
    fn a_session_lists_its_subagents_only_when_it_has_some() {
        let old = r#"{"session":1,"project":"/r","engine":"claude","model":null,"access":"read_only","workspace":null,"state":"working","title":null,"tokens":0,"recent":[]}"#;
        let mut info: SessionInfo = serde_json::from_str(old).unwrap();
        assert!(info.subagents.is_empty(), "an older daemon's session has none");
        assert!(serde_json::to_value(&info).unwrap().get("subagents").is_none(), "none: the wire as before");
        info.subagents.push(SubagentInfo { id: "toolu_1".into(), what: "Read the logs".into(), step: None, secs: 3, ..Default::default() });
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["subagents"], json!([{ "id": "toolu_1", "what": "Read the logs", "secs": 3 }]));
        assert_eq!(serde_json::from_value::<SessionInfo>(json).unwrap(), info);
    }

    #[test]
    fn a_plans_usage_names_its_engine_and_an_older_daemons_is_claudes() {
        let window = Some(PlanWindow { used_percent: 86, resets_at: 1_760_007_200 });
        let event = Event::PlanUsage { usage: PlanUsage { five_hour: window, seven_day: None }, engine: Engine::Codex };
        assert!(event.for_everyone() && event.squad().is_none() && event.session().is_none());
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["engine"], json!("codex"));
        assert_eq!(serde_json::from_value::<Event>(wire).unwrap(), event);
        let old: Event = serde_json::from_value(json!({ "type": "plan_usage", "usage": { "five_hour": null, "seven_day": null } })).unwrap();
        assert!(matches!(old, Event::PlanUsage { engine: Engine::Claude, .. }));
        let plan = EnginePlan { engine: Engine::Codex, usage: PlanUsage { five_hour: window, seven_day: None }, plan_type: Some("pro".into()), at: 1_760_000_000 };
        let snapshot = Snapshot { squad: "acme".into(), plans: vec![plan.clone()], ..Default::default() };
        let back: Snapshot = serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        assert_eq!(back.plans, vec![plan]);
        let bare: EnginePlan = serde_json::from_value(json!({ "engine": "claude", "usage": { "five_hour": null, "seven_day": null } })).unwrap();
        assert_eq!((bare.plan_type, bare.at), (None, 0));
    }

    #[test]
    fn moves_between_engines_are_proposed_and_answered_as_json_and_older_snapshots_have_none() {
        use engines::{Proposal, Switching, Why};
        let commands = [
            Command::SetEngineSwitching { squad: "acme".into(), mode: Switching::Auto },
            Command::ApplyEngineProposal { squad: "acme".into(), id: 3, now: false },
            Command::ApplyEngineProposal { squad: "acme".into(), id: 3, now: true },
            Command::DismissEngineProposal { squad: "acme".into(), id: 3 },
            Command::UndoEngineProposal { squad: "acme".into(), id: 3 },
            Command::ShowEngineSetup { squad: "acme".into() },
        ];
        for command in commands {
            let text = serde_json::to_string(&command).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&text).unwrap(), command, "{text}");
        }
        assert_eq!(serde_json::to_value(Command::SetEngineSwitching { squad: "a".into(), mode: Switching::Off }).unwrap(), json!({ "type": "set_engine_switching", "squad": "a", "mode": "off" }));
        let proposal = Proposal { id: 3, why: Why::Setup, engine: None, window: None, used_percent: 0, resets_at: 0, moves: vec![], applied: false, proposed_at: 1, forecast: None };
        let events = [
            Event::EngineProposed { squad: "acme".into(), proposal },
            Event::EngineProposalClosed { squad: "acme".into(), id: 3, applied: true },
            Event::EngineSwitchingChanged { squad: "acme".into(), mode: Switching::Suggest },
        ];
        for event in events {
            assert_eq!((event.squad(), event.session(), event.for_everyone()), (Some("acme"), None, false));
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event, "{json}");
        }
        let old: Snapshot = serde_json::from_str(r#"{"squad":"acme","sessions":[]}"#).unwrap();
        assert_eq!((old.engine_switching, old.engine_proposals.len(), old.plans.len()), (Switching::Suggest, 0, 0));
        let wire = serde_json::to_value(&old).unwrap();
        assert!(wire.get("engine_switching").is_none() && wire.get("engine_proposals").is_none(), "{wire}");
    }

    #[test]
    fn parallel_work_is_set_and_told_as_json_and_older_snapshots_read_as_auto() {
        use lanes::{Parallel, ParallelMode};
        let command = Command::SetParallel { squad: "acme".into(), parallel: Parallel::max(8, 20) };
        assert_eq!(serde_json::to_value(&command).unwrap(), json!({ "type": "set_parallel", "squad": "acme", "parallel": { "mode": "max", "per_member": 8, "per_engine": 20 } }));
        assert_eq!(serde_json::from_value::<Command>(serde_json::to_value(&command).unwrap()).unwrap(), command);
        let event = Event::ParallelChanged { squad: "acme".into(), parallel: Parallel::default() };
        assert_eq!((event.squad(), event.session(), event.for_everyone()), (Some("acme"), None, false));
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event, "{json}");
        // A screen that predates the caps sends the mode alone: max's defaults.
        let bare: Command = serde_json::from_value(json!({ "type": "set_parallel", "squad": "acme", "parallel": { "mode": "max" } })).unwrap();
        assert_eq!(bare, Command::SetParallel { squad: "acme".into(), parallel: Parallel::max(6, 16) });
        // A daemon that predates it says nothing: auto. Auto at the defaults is left out again.
        let old: Snapshot = serde_json::from_str(r#"{"squad":"acme","sessions":[]}"#).unwrap();
        assert_eq!(old.parallel.mode, ParallelMode::Auto);
        assert!(serde_json::to_value(&old).unwrap().get("parallel").is_none());
        let max = Snapshot { parallel: Parallel::max(12, 32), ..old };
        let back: Snapshot = serde_json::from_value(serde_json::to_value(&max).unwrap()).unwrap();
        assert_eq!(back.parallel, Parallel::max(12, 32));
    }

    #[test]
    fn every_session_event_names_its_session() {
        assert_eq!(Event::NothingChanged { session: 4 }.session(), Some(4));
        assert_eq!(Event::Error { session: None, message: String::new(), next: None }.session(), None);
    }

    #[test]
    fn pairing_a_phone_travels_as_json_and_names_no_squad_or_session() {
        for command in [Command::PairStart, Command::PairAnswer { approve: true }, Command::PairCancel, Command::Devices, Command::Unpair { device: "ab12".into() }] {
            let json = serde_json::to_string(&command).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), command);
        }
        assert_eq!(serde_json::to_string(&Command::PairStart).unwrap(), r#"{"type":"pair_start"}"#);
        let device = PairedDevice { id: "ab12".into(), name: "Abel's iPhone".into(), platform: "ios".into(), added: 1_760_000_000, online: false, seen: Some(1_760_000_100) };
        let events = [
            Event::PairOffer { url: "equipe://pair?r=x".into(), seconds: 300 },
            Event::PairAsked { name: "Abel's iPhone".into(), platform: "ios".into() },
            Event::Paired { name: "Abel's iPhone".into() },
            Event::PairEnded { why: PairEnd::Expired, message: "The code ran out of time.".into() },
            Event::Devices { devices: vec![device], relay: "https://relay.equipe.im".into(), connected: true },
        ];
        for event in events {
            assert_eq!((event.squad(), event.session()), (None, None));
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
        }
        // A device the daemon has never seen leaves `seen` out; older lists parse.
        let old: Event = serde_json::from_str(r#"{"type":"devices","devices":[{"id":"a","name":"p"}]}"#).unwrap();
        let Event::Devices { devices, connected, .. } = old else { panic!() };
        assert_eq!((devices[0].seen, devices[0].online, connected), (None, false, false));
        assert_eq!(serde_json::to_value(PairEnd::Unavailable).unwrap(), "unavailable");
    }

    #[test]
    fn signing_in_to_an_engine_travels_as_json_to_every_screen() {
        let commands = [
            Command::Engines,
            Command::SignIn { engine: Engine::Codex, device: false },
            Command::SignIn { engine: Engine::Codex, device: true },
            Command::SignInCancel { engine: Engine::Codex },
            Command::SignOut { engine: Engine::Codex },
            Command::SignOutAfterTurns { engine: Engine::Claude },
            Command::SignOutCancel { engine: Engine::Claude },
        ];
        for command in commands {
            let json = serde_json::to_string(&command).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), command);
        }
        assert_eq!(serde_json::to_value(Command::SignIn { engine: Engine::Codex, device: false }).unwrap(), json!({ "type": "sign_in", "engine": "codex" }));
        assert_eq!(serde_json::to_value(Command::SignIn { engine: Engine::Codex, device: true }).unwrap(), json!({ "type": "sign_in", "engine": "codex", "device": true }));

        let mut codex = EngineStatus::new(Engine::Codex, EngineState::SignedIn);
        codex.legacy = true;
        codex.members = vec![MemberRef { squad: "acme".into(), member: "backend".into() }];
        let mut claude = EngineStatus::new(Engine::Claude, EngineState::SignedIn);
        claude.plan = Some("max".into());
        claude.working = vec![MemberRef { squad: "acme".into(), member: "backend".into() }];
        claude.sign_out_after_turns = true;
        let mut unreadable = EngineStatus::new(Engine::Codex, EngineState::Unknown);
        unreadable.check = Some(CheckProblem::TimedOut);
        assert_eq!(serde_json::to_value(&unreadable).unwrap()["check"], "timed_out");
        // An older daemon leaves the new fields out; a newer one's reason this build can't name is still read.
        let old: EngineStatus = serde_json::from_str(r#"{"engine":"codex","state":"unknown"}"#).unwrap();
        assert_eq!((old.check, old.working.len(), old.sign_out_after_turns), (None, 0, false));
        let newer: EngineStatus = serde_json::from_str(r#"{"engine":"codex","state":"unknown","check":"somewhere_new"}"#).unwrap();
        assert_eq!(newer.check, Some(CheckProblem::Other));
        let events = [
            Event::Engines { engines: vec![claude, codex, EngineStatus::new(Engine::Codex, EngineState::NotInstalled)] },
            Event::SignIn { engine: Engine::Codex, step: SignInStep::Browser { url: Some("https://auth.openai.com/oauth/authorize?state=s".into()) } },
            Event::SignIn { engine: Engine::Codex, step: SignInStep::DeviceCode { url: "https://auth.openai.com/codex/device".into(), code: "ABCD-12345".into() } },
            Event::SignIn { engine: Engine::Codex, step: SignInStep::Done },
            Event::SignIn { engine: Engine::Codex, step: SignInStep::Failed { why: SignInFailure::DeviceCodeOff, detail: "device code login is not enabled".into() } },
            Event::SignIn { engine: Engine::Codex, step: SignInStep::Cancelled },
        ];
        for event in events {
            assert_eq!((event.squad(), event.session(), event.for_everyone()), (None, None, true));
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
        }
        // Quiet when there's nothing to say: a signed-out engine is its name and state.
        let quiet = serde_json::to_value(EngineStatus::new(Engine::Codex, EngineState::SignedOut)).unwrap();
        assert_eq!(quiet, json!({ "engine": "codex", "state": "signed_out" }));
        let step = serde_json::to_value(SignInStep::Failed { why: SignInFailure::Expired, detail: String::new() }).unwrap();
        assert_eq!(step, json!({ "kind": "failed", "why": "expired" }));
        assert_eq!(serde_json::to_value(SignInStep::Browser { url: None }).unwrap(), json!({ "kind": "browser" }));
    }

    #[test]
    fn an_engines_lost_sign_in_and_its_fix_travel_to_every_screen() {
        let commands = [
            Command::SignIn { engine: Engine::Claude, device: true },
            Command::SignInCode { engine: Engine::Claude, code: "abc#def".into() },
            Command::CheckEngine { engine: Engine::Claude },
            Command::MoveIntoLogin,
        ];
        for command in commands {
            let json = serde_json::to_string(&command).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), command);
        }
        assert_eq!(serde_json::to_value(Command::MoveIntoLogin).unwrap(), json!({ "type": "move_into_login" }));
        let states = [
            AuthState::Checking,
            AuthState::OutsideLogin { movable: true },
            AuthState::OutsideLogin { movable: false },
            AuthState::Moving,
            AuthState::KeychainLocked,
            AuthState::SignedOut,
            AuthState::NotInstalled,
            AuthState::SignedIn { resumed: 2 },
            AuthState::Unknown,
        ];
        for state in states {
            let event = Event::EngineAuth { engine: Engine::Claude, state, detail: "said".into(), stopped: vec![3, 4] };
            assert_eq!((event.squad(), event.session(), event.for_everyone()), (None, None, true));
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
        }
        let quiet = serde_json::to_value(Event::EngineAuth { engine: Engine::Claude, state: AuthState::SignedIn { resumed: 0 }, detail: String::new(), stopped: vec![] }).unwrap();
        assert_eq!(quiet, json!({ "type": "engine_auth", "engine": "claude", "state": { "kind": "signed_in" } }));
        // A newer daemon's reason reads as one this build can't tell.
        let newer: AuthState = serde_json::from_value(json!({ "kind": "disk_encrypted" })).unwrap();
        assert_eq!(newer, AuthState::Unknown);
        let paste = Event::SignIn { engine: Engine::Claude, step: SignInStep::Paste { url: "https://claude.com/cai/oauth/authorize?code=true".into() } };
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&paste).unwrap()).unwrap(), paste);
    }

    #[test]
    fn a_newer_daemons_engines_and_reasons_dont_break_an_older_screen() {
        let said = json!({ "type": "engines", "engines": [
            { "engine": "gemini", "state": "signed_in" },
            { "engine": "codex", "state": "rate_limited" },
            { "engine": "claude", "state": "signed_in", "plan": "max" },
        ]});
        let Event::Engines { engines } = serde_json::from_value(said).unwrap() else { panic!() };
        assert_eq!(engines.iter().map(|e| (e.engine, e.state)).collect::<Vec<_>>(), [(Engine::Codex, EngineState::Unknown), (Engine::Claude, EngineState::SignedIn)]);
        let failed: SignInStep = serde_json::from_value(json!({ "kind": "failed", "why": "region_blocked" })).unwrap();
        assert_eq!(failed, SignInStep::Failed { why: SignInFailure::Failed, detail: String::new() });
    }

    #[test]
    fn a_stuck_subagent_and_its_stop_travel_as_json_and_back() {
        let stuck = Event::SubagentStuck { session: 3, id: "h1".into(), quiet_secs: Some(320) };
        let text = serde_json::to_string(&stuck).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), stuck);
        assert_eq!(stuck.session(), Some(3));
        let moving = serde_json::to_string(&Event::SubagentStuck { session: 3, id: "h1".into(), quiet_secs: None }).unwrap();
        assert!(!moving.contains("quiet_secs"), "{moving}");
        let stop = Command::StopSubagent { session: 3, id: "thr-sub".into() };
        assert_eq!(serde_json::from_str::<Command>(&serde_json::to_string(&stop).unwrap()).unwrap(), stop);
        let info: SubagentInfo = serde_json::from_value(json!({ "id": "h1", "what": "look" })).unwrap();
        assert_eq!(info.stuck_secs, None, "an older daemon's says nothing of it");
    }

    #[test]
    fn a_providers_key_goes_on_the_wire_but_never_in_a_log_and_its_status_never_carries_one() {
        let add = Command::AddProvider { preset: "openrouter".into(), base_url: None, key: Some(secrets::SecretValue("sk-or-hunter2".into())) };
        let wire = serde_json::to_value(&add).unwrap();
        assert_eq!(wire, json!({ "type": "add_provider", "preset": "openrouter", "key": "sk-or-hunter2" }));
        assert_eq!(serde_json::from_value::<Command>(wire).unwrap(), add);
        assert!(!format!("{add:?}").contains("hunter2"));
        let local: Command = serde_json::from_value(json!({ "type": "add_provider", "preset": "other", "base_url": "http://localhost:8000/v1" })).unwrap();
        assert_eq!(local, Command::AddProvider { preset: "other".into(), base_url: Some("http://localhost:8000/v1".into()), key: None });
        let status = ProviderStatus { id: "groq".into(), preset: "groq".into(), name: "Groq".into(), base_url: "https://api.groq.com/openai/v1".into(), key: ProviderKey::Saved, removable: true, models: vec![ModelChoice { id: "@groq/qwen/qwen3-32b".into(), ..Default::default() }], test: ProviderTest::Ok { count: 1 }, engine: Some(Engine::Codex), default_model: Some("@groq/qwen/qwen3-32b".into()) };
        let event = Event::Providers { providers: vec![status.clone()], codex: true, claude: true, presets: vec![ProviderPreset { id: "anthropic".into(), name: "Anthropic (API key)".into(), needs_key: true, engine: Some(Engine::Claude), ..Default::default() }] };
        let text = serde_json::to_string(&event).unwrap();
        assert!(text.contains(r#""state":"ok""#) && text.contains(r#""key":"saved""#), "{text}");
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
        // An older screen's minimum: what a newer daemon adds is optional.
        let bare: ProviderStatus = serde_json::from_value(json!({ "id": "x", "preset": "other", "name": "x", "base_url": "http://localhost:1/v1", "key": "not_needed" })).unwrap();
        assert_eq!((bare.test, bare.removable, bare.models.len(), bare.engine, bare.default_model), (ProviderTest::Untested, false, 0, None, None));
        // An older daemon's list has neither Claude Code's presence nor presets.
        let old: Event = serde_json::from_value(json!({ "type": "providers", "providers": [], "codex": true })).unwrap();
        assert_eq!(old, Event::Providers { providers: vec![], codex: true, claude: false, presets: vec![] });
        assert!(event.for_everyone() && event.squad().is_none());
        assert_eq!(serde_json::to_value(Command::Providers).unwrap(), json!({ "type": "providers" }));
        // Why it failed goes as a problem a screen words in its own language.
        let failed = ProviderTest::Failed { why: "Groq didn't accept the key.".into(), problem: Some(ProviderProblem::Http { status: 502 }) };
        let wire = serde_json::to_value(&failed).unwrap();
        assert_eq!(wire, json!({ "state": "failed", "why": "Groq didn't accept the key.", "problem": { "kind": "http", "status": 502 } }));
        assert_eq!(serde_json::from_value::<ProviderTest>(wire).unwrap(), failed);
        // A problem a newer daemon knows: the screen says its words as they came.
        let newer: ProviderTest = serde_json::from_value(json!({ "state": "failed", "why": "w", "problem": { "kind": "quota_gone" } })).unwrap();
        assert_eq!(newer, ProviderTest::Failed { why: "w".into(), problem: Some(ProviderProblem::Other) });
        let older: ProviderTest = serde_json::from_value(json!({ "state": "failed", "why": "w" })).unwrap();
        assert_eq!(older, ProviderTest::Failed { why: "w".into(), problem: None });
    }

    #[test]
    fn a_move_carries_the_model_picked_and_a_listed_model_what_its_tool_says_of_it() {
        let plain = Command::MoveEngine { squad: "acme".into(), members: vec!["pm".into()], engine: Engine::Codex, model: None, effort: None, now: false };
        assert_eq!(serde_json::to_value(&plain).unwrap(), json!({ "type": "move_engine", "squad": "acme", "members": ["pm"], "engine": "codex" }), "as an older daemon reads it");
        let picked: Command = serde_json::from_value(json!({ "type": "move_engine", "squad": "acme", "members": ["pm"], "engine": "codex", "model": "gpt-6.1-sol" })).unwrap();
        assert!(matches!(picked, Command::MoveEngine { model: Some(ref m), .. } if m == "gpt-6.1-sol"));
        let thought: Command = serde_json::from_value(json!({ "type": "move_engine", "squad": "acme", "members": ["pm"], "engine": "codex", "effort": "high" })).unwrap();
        assert!(matches!(thought, Command::MoveEngine { effort: Some(ref e), model: None, .. } if e == "high"));
        let now: Command = serde_json::from_value(json!({ "type": "move_engine", "squad": "acme", "members": ["pm"], "engine": "codex", "now": true })).unwrap();
        assert!(matches!(now, Command::MoveEngine { now: true, .. }), "at the end of its turn, mid-ticket");
        let older: Command = serde_json::from_value(json!({ "type": "apply_engine_proposal", "squad": "acme", "id": 3 })).unwrap();
        assert!(matches!(older, Command::ApplyEngineProposal { now: false, .. }), "as an older screen sends it");
        let older: ModelChoice = serde_json::from_value(json!({ "id": "gpt-6-luna" })).unwrap();
        assert_eq!((older.description, older.default), (None, false), "from a daemon that predates them");
        let said = ModelChoice { id: "gpt-6.1-sol".into(), description: Some("Frontier.".into()), default: true, ..Default::default() };
        assert_eq!(serde_json::to_value(&said).unwrap(), json!({ "id": "gpt-6.1-sol", "description": "Frontier.", "default": true }));
    }

    #[test]
    fn resting_travels_by_name_and_is_left_out_when_nobody_rests() {
        let rest = Command::SetResting { squad: "acme".into(), member: "designer".into(), resting: true, stop: false, why: None };
        let wire = serde_json::to_value(&rest).unwrap();
        assert_eq!(wire, json!({ "type": "set_resting", "squad": "acme", "member": "designer", "resting": true }), "letting work finish: no stop on the wire");
        assert_eq!(serde_json::from_value::<Command>(wire).unwrap(), rest);
        let stop = Command::SetResting { squad: "acme".into(), member: "designer".into(), resting: true, stop: true, why: None };
        assert_eq!(serde_json::from_value::<Command>(serde_json::to_value(&stop).unwrap()).unwrap(), stop);
        // A platform says why (credits out, credits back); an older daemon reads the rest as before.
        let paid = json!({ "type": "set_resting", "squad": "acme", "member": "designer", "resting": false, "why": "credits are back" });
        assert!(matches!(serde_json::from_value::<Command>(paid).unwrap(), Command::SetResting { why: Some(ref w), resting: false, .. } if w == "credits are back"));
        let told = Event::RestingChanged { squad: "acme".into(), resting: vec!["designer".into()] };
        let wire = serde_json::to_value(&told).unwrap();
        assert_eq!(wire, json!({ "type": "resting_changed", "squad": "acme", "resting": ["designer"] }));
        assert_eq!(serde_json::from_value::<Event>(wire).unwrap(), told);
        assert_eq!(told.squad(), Some("acme"));
        // Nobody resting: the snapshot as before; one from a daemon that predates it: nobody rests.
        let snapshot = Snapshot { squad: "acme".into(), ..Default::default() };
        assert!(serde_json::to_value(&snapshot).unwrap().get("resting").is_none());
        let rested = Snapshot { resting: vec!["qa".into()], ..snapshot };
        let wire = serde_json::to_value(&rested).unwrap();
        assert_eq!(wire["resting"], json!(["qa"]));
        assert_eq!(serde_json::from_value::<Snapshot>(wire).unwrap(), rested);
        let older: Snapshot = serde_json::from_value(json!({ "squad": "acme", "sessions": [] })).unwrap();
        assert!(older.resting.is_empty());
    }

    #[test]
    fn what_design_tickets_made_is_asked_and_told_as_json_and_belongs_to_its_squad() {
        let ask = Command::DesignResults { squad: "acme".into() };
        assert_eq!(serde_json::to_value(&ask).unwrap(), json!({ "type": "design_results", "squad": "acme" }));
        assert_eq!(serde_json::from_value::<Command>(serde_json::to_value(&ask).unwrap()).unwrap(), ask);
        let work = design::DesignWork { ticket: 2562, title: "Dashboard".into(), state: design::DesignState::Accepted, hero: Some("/p/design/directions/t2562-x/mock-b-1440.png".into()), ..Default::default() };
        let told = Event::DesignResults { squad: "acme".into(), designs: vec![work] };
        let wire = serde_json::to_value(&told).unwrap();
        assert_eq!(wire["type"], "design_results");
        assert_eq!(serde_json::from_value::<Event>(wire).unwrap(), told);
        assert_eq!(told.squad(), Some("acme"));
        // An older daemon's answer, with nothing in it, is no designs.
        let bare: Event = serde_json::from_value(json!({ "type": "design_results", "squad": "acme" })).unwrap();
        assert_eq!(bare, Event::DesignResults { squad: "acme".into(), designs: vec![] });
    }

    #[test]
    fn tidying_conversations_pins_and_the_switch_are_json_and_older_peers_read_as_on_and_unpinned() {
        let pin = Command::PinConversation { session: 7, pinned: true };
        assert_eq!(serde_json::to_value(&pin).unwrap(), json!({ "type": "pin_conversation", "session": 7, "pinned": true }));
        let aside = Command::SetAside { squad: "acme".into(), apps: vec!["old-site".into()] };
        assert_eq!(serde_json::to_value(&aside).unwrap(), json!({ "type": "set_aside", "squad": "acme", "apps": ["old-site"] }));
        assert_eq!(serde_json::from_value::<Command>(json!({ "type": "set_aside", "squad": "acme", "apps": [] })).unwrap(), Command::SetAside { squad: "acme".into(), apps: vec![] });
        let off = Command::SetAutoPutAway { squad: "acme".into(), on: false };
        assert_eq!(serde_json::to_value(&off).unwrap(), json!({ "type": "set_auto_put_away", "squad": "acme", "on": false }));
        let told = Event::AutoPutAwayChanged { squad: "acme".into(), on: false };
        assert_eq!(serde_json::from_value::<Event>(serde_json::to_value(&told).unwrap()).unwrap(), told);
        assert_eq!(Event::ConversationPinned { session: 7, pinned: true }.session(), Some(7));
        // A snapshot from a daemon before them: tidying on, nothing pinned, no activity known.
        let before: Snapshot = serde_json::from_str(r#"{"squad":"acme","sessions":[]}"#).unwrap();
        assert!(!before.auto_put_away_off);
        let lane: Lane = serde_json::from_value(json!({ "of": 1, "project": null, "kept": true })).unwrap();
        assert_eq!((lane.active, lane.pinned), (0, false));
        assert!(serde_json::to_value(&lane).unwrap().get("pinned").is_none());
        // One put away by equipe says so; the person's own says nothing more than before.
        let away = PutAway { session: 3, project: None, title: None, at: 9, auto: true };
        assert_eq!(serde_json::to_value(&away).unwrap()["auto"], json!(true));
        assert!(serde_json::to_value(PutAway { auto: false, ..away }).unwrap().get("auto").is_none());
    }
}
