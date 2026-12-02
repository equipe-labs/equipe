//! What the window knows about the squad it follows: the members and how each
//! one stands, kept up to date from the daemon's snapshot and events alone.
//! No UI types here, so the rules can be tested without a window.

use equipe_core::t;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use equipe_core::importance::Waiter;
use equipe_core::protocol::engines::HandOver;
use equipe_core::protocol::importance::WaitKind;
use equipe_core::protocol::rpc::{Hello, SquadEntry};
use equipe_core::protocol::{
    Command, DesktopState, Engine, Entry, Estimate, Event, HumanCheck, Mode, OffMain, PauseWhy, PlanUsage, RunPause, RunView, SessionId, SessionState, Ticket, TicketEntry, TicketId, TicketKind,
    TicketStatus, TurnOutcome, stall_reason,
};

use crate::convo::Convo;
use crate::daemon::Update;
use crate::failure::Failure;
use crate::notify::Alert;
use crate::views::approvals::Queue;

/// A wall-clock time of day, as shown ("14:02"). Passed in, never read here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl Clock {
    pub fn now() -> Self {
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let tm = equipe_providers::platform::local_time(unix).unwrap_or(equipe_providers::platform::CalendarTime {
            year: 1970, month: 1, day: 1, weekday: 4, hour: 0, minute: 0, second: 0,
        });
        Self { hour: tm.hour as u8, minute: tm.minute as u8, second: tm.second as u8 }
    }

    /// "14:02", for what is stamped per event: it changes once a minute.
    pub fn hm(self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }
}

impl fmt::Display for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }
}

/// What the member is busy with, from the latest thing it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Thinking,
    Reading,
    Editing,
    Running,
    Searching,
    Writing,
    Working,
}

impl Verb {
    fn of_tool(tool: &str) -> Self {
        match tool {
            "Read" => Self::Reading,
            "Edit" | "MultiEdit" | "NotebookEdit" | "Write" => Self::Editing,
            "Bash" => Self::Running,
            "Grep" | "Glob" | "WebSearch" => Self::Searching,
            _ => Self::Working,
        }
    }

    fn of_entry(entry: Option<&Entry>) -> Self {
        match entry {
            Some(Entry::Tool { tool, .. }) => Self::of_tool(tool),
            Some(Entry::Reply { .. }) => Self::Writing,
            _ => Self::Thinking,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Ready,
    Working,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub session: SessionId,
    pub name: String,
    pub role: String,
    pub presence: Presence,
    pub verb: Verb,
    pub ticket: Option<TicketId>,
    /// Memos waiting for the turn in progress to end.
    pub memos: usize,
    /// How full its context is, in percent, once known.
    pub context: Option<u8>,
    /// The model it runs, as its engine named it — else what it is set to.
    pub model: Option<String>,
    /// What it is set to, when that differs from `model`: an alias its
    /// engine resolved (`opus`, running as `claude-opus-4-8`).
    pub asked: Option<String>,
    pub engine: Option<Engine>,
    /// When it expects what it is doing done, as it said (or equipe guessed).
    pub estimate: Option<Estimate>,
    /// What its latest tool was about: a file, a command.
    pub target: Option<String>,
    /// When it was last heard from (unix seconds; 0: not since the window opened).
    pub last_seen: u64,
    /// Its last turn failed, or it said something went wrong.
    pub failed: bool,
}

/// A member's conversation about one project, run beside its others. Lanes
/// aren't listed: choosing the member and the project shows one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    pub session: SessionId,
    /// The member's own session.
    pub of: SessionId,
    pub project: Option<String>,
    pub presence: Presence,
    pub verb: Verb,
    /// A conversation the person opened with the PM: listed in the sidebar,
    /// opened by itself (`Side::Conversation`), never folded back.
    pub kept: bool,
    /// Its first message's first line, once said.
    pub title: Option<String>,
    /// When something last happened in it (unix seconds; 0 before this
    /// window saw anything), for the most lately used first.
    pub active: u64,
    /// The person pinned it: equipe never puts it away by itself.
    pub pinned: bool,
    /// When it was pinned (unix seconds; 0 where not known): the pins list latest first.
    pub pinned_at: u64,
}

/// One ticket a member runs, in a session of its own beside its
/// conversation ([`equipe_core::protocol::RunOf`]). The team lists the
/// member once; its runs show under it, and one opens like the ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub session: SessionId,
    /// The member's own session.
    pub of: SessionId,
    pub ticket: TicketId,
    pub presence: Presence,
    pub verb: Verb,
    /// Its last turn failed.
    pub failed: bool,
}

/// What can be opened in the conversation's place: the PM (the one
/// conversation to talk to), a ticket's work, someone on the team.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Pm,
    Ticket(TicketId),
    Member(SessionId),
    /// A conversation the person opened with the PM (a kept lane).
    Conversation(SessionId),
}

/// The sections of what waits for the person, in their order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Section {
    /// A member asks for permission.
    Permission,
    /// A member puts a decision to the person: questions with options. Decisions.
    Decide,
    /// A ticket put down until the person does their part: Your turn.
    Waiting,
    /// Work in progress whose run stopped without a hand-in: the person
    /// resumes, requeues or reassigns it. Stopped runs.
    Stalled,
    /// Work handed in: Review.
    Review,
    /// Suggested work to take on or drop: Proposed.
    Proposed,
    /// Accepted, but not on main yet — and not left on its branch by the
    /// person's choice: Accepted, not in main yet.
    NotOnMain,
}

impl Section {
    pub const ALL: [Section; 7] = [Section::Permission, Section::Decide, Section::Waiting, Section::Stalled, Section::Review, Section::Proposed, Section::NotOnMain];
    /// The sections that list tickets.
    const TICKETS: [Section; 5] = [Section::Waiting, Section::Stalled, Section::Review, Section::Proposed, Section::NotOnMain];

    pub fn label(self) -> &'static str {
        match self {
            Section::Permission => t!("state.section_permission"),
            Section::Decide => t!("state.section_decide"),
            Section::Waiting => t!("state.status_waiting"),
            Section::Stalled => t!("state.section_stalled"),
            Section::Review => t!("state.status_review"),
            Section::Proposed => t!("state.status_proposed"),
            Section::NotOnMain => t!("state.not_on_main"),
        }
    }

    /// The line under a section's heading that says what it means, where its
    /// name alone doesn't.
    pub fn hint(self) -> Option<&'static str> {
        match self {
            Section::NotOnMain => Some(t!("state.not_on_main_hint")),
            Section::Stalled => Some(t!("state.section_stalled_hint")),
            _ => None,
        }
    }
}

/// One thing waiting for the person: a request for permission, a member's
/// questions, or a ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Need {
    Permission(u64),
    /// A set of questions (`crate::decide`), by its id.
    Questions(u64),
    /// A change to the team the PM proposed (`crate::team`), by its id.
    Team(u64),
    /// A routine the PM proposed (`crate::routine`), by its id.
    Routine(u64),
    /// Handed-in work the person said in words to accept, on a card to
    /// confirm (`crate::accept`), by its id.
    Accept(u64),
    Ticket(TicketId),
    /// A secret a member asked the person to type (`ask_secret`), by its id.
    Secret(u64),
    /// A member's browser page waiting for the person's own hand (a human
    /// check, a sign-in), by its page id ([`BrowserWait`]).
    Browser(u64),
    /// equipe's offer to keep a login the person just signed in with, by its id.
    LoginOffer(u64),
    /// A sign-in card (an outside MCP server's, or a command-line tool's) that
    /// waits for the person, by its id: where a remote person finds it.
    SignIn(u64),
    /// What a designer handed in or the PM accepted, to look at on the design
    /// screen's Designs tab (`crate::designs`), by its ticket.
    Design(TicketId),
}

/// A thing waiting for the person with what it holds up
/// ([`Model::needs_ranked`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ranked {
    pub section: Section,
    pub need: Need,
    pub impact: equipe_core::protocol::importance::Impact,
}

/// What a status is called, everywhere: one word each.
pub fn status_word(status: TicketStatus) -> &'static str {
    match status {
        TicketStatus::Waiting => t!("state.status_waiting"),
        TicketStatus::Review => t!("state.status_review"),
        TicketStatus::Proposed => t!("state.status_proposed"),
        TicketStatus::Idea => t!("state.status_idea"),
        TicketStatus::Todo => t!("state.status_todo"),
        TicketStatus::InProgress => t!("state.status_in_progress"),
        TicketStatus::Done => t!("state.status_done"),
        TicketStatus::Cancelled => t!("state.status_cancelled"),
    }
}

/// How a ticket looked when the person acted on it: hidden from what waits
/// for them until it looks different — a merge that failed, say.
pub type Look = (TicketStatus, Option<bool>, Option<OffMain>);

pub fn look_of(t: &Ticket) -> Look {
    (t.status, t.merged, t.off_main.clone())
}

/// What a ticket's state is called where one ticket is shown: its status's
/// word — or, for accepted work not in main, that and where it is.
pub fn state_word(t: &Ticket) -> &'static str {
    match t.off_main {
        _ if t.in_design_qa() => t!("state.status_design_qa"),
        _ if !t.not_on_main() => status_word(t.status),
        _ if t.landing_now() => t!("state.accepted_landing"),
        Some(OffMain::Kept) => t!("state.accepted_kept"),
        _ => t!("state.accepted_not_on_main"),
    }
}

/// What a ticket's run is called, the same on every screen (the terminal
/// board's words are the same): only the states that need a word — work
/// running as it should shows as in progress.
pub fn run_word(view: RunView) -> Option<&'static str> {
    match view {
        RunView::Active => None,
        RunView::Paused => Some(t!("run.paused")),
        RunView::Stalled => Some(t!("run.stalled")),
        RunView::Queued => Some(t!("run.queued")),
    }
}

/// Why a run stalled, in the person's words, from the daemon's code; any
/// code this screen doesn't know is said plainly.
pub fn stall_reason_words(code: Option<&str>) -> &'static str {
    match code {
        Some(stall_reason::LEASE_EXPIRED) => t!("run.reason_lease_expired"),
        Some(stall_reason::NOT_RESUMED) => t!("run.reason_not_resumed"),
        Some(stall_reason::MIGRATED) => t!("run.reason_migrated"),
        _ => t!("run.reason_unknown"),
    }
}

/// Why equipe paused a run, and when it goes on, in the person's words.
pub fn pause_words(pause: &RunPause, now: i64) -> String {
    use crate::switching::{engine_name, span};
    let engine = pause.engine.map(engine_name).unwrap_or_default();
    let cause = pause.cause.clone().unwrap_or_default();
    match (pause.why, pause.moves_to, pause.resumes_at) {
        (PauseWhy::EngineLimit, Some(to), _) => t!("run.pause_limit_moves", engine = engine, to = engine_name(to)),
        (PauseWhy::EngineLimit, None, Some(at)) => t!("run.pause_limit_at", engine = engine, span = span(at as i64, now)),
        (PauseWhy::EngineLimit, None, None) => t!("run.pause_limit", engine = engine),
        (PauseWhy::Retrying, _, at) => t!("run.pause_retry", cause = cause, span = span(at.map_or(now, |at| at as i64), now)),
        (PauseWhy::SquadPaused, _, _) => t!("run.pause_squad", cause = cause),
        (PauseWhy::SignIn, _, _) => t!("run.pause_sign_in", engine = engine),
        (PauseWhy::Allowance, _, at) => t!("run.pause_allowance", span = span(at.map_or(now, |at| at as i64), now)),
    }
}

/// A member at work on a ticket is quiet past this many seconds without a word.
pub const QUIET_AFTER: u64 = 10 * 60;

/// How a member shows in the list. The most pressing thing wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Waits for the person: a permission to give, or a ticket put down for them.
    NeedsYou(Option<TicketId>),
    Working { ticket: Option<TicketId>, verb: Verb },
    Ready { ticket: Option<TicketId>, model: Option<String> },
    Closed,
}

/// The line to the daemon, as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conn {
    /// Not heard from yet.
    Connecting,
    Connected {
        /// When the last event came, to the minute.
        last_event: Option<Clock>,
    },
    Down {
        reason: Failure,
        /// When we first noticed.
        since: Clock,
        /// Whether we ever held a snapshot: then the last state stays readable
        /// under a banner; otherwise the whole body says the daemon is off.
        had_snapshot: bool,
    },
}

/// What a member's turns have used, for `/usage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spent {
    /// Everything its turns processed, cached history included.
    pub tokens: u64,
    /// Of `seen.0` tokens, `seen.1` came from the prompt cache.
    pub seen: (u64, u64),
    /// (used, window) tokens of its context, once known.
    pub context: Option<(u64, u64)>,
}

type CardHint = (Vec<u64>, Vec<(TicketId, TicketStatus, Option<String>)>, Option<String>);

#[derive(Debug, Clone)]
pub struct Model {
    pub squad: String,
    pub members: Vec<Member>,
    /// Members' lanes, kept apart from `members`.
    pub lanes: Vec<Lane>,
    /// Members' ticket runs, kept apart from `members`: by when they started.
    pub runs: Vec<Run>,
    pub conn: Conn,
    pub tickets: Vec<Ticket>,
    /// The squad's projects, in the order they joined.
    pub projects: Vec<PathBuf>,
    /// The order the person dragged the projects into, by name (this Mac's).
    pub project_order: Vec<String>,
    /// The project that is the squad's HQ, where its operations live: first
    /// among the projects, wherever the others were dragged.
    pub hq: Option<PathBuf>,
    /// The squad's routines (`protocol::routines`), as the daemon has them.
    pub routines: Vec<equipe_core::protocol::routines::Routine>,
    /// The person's requests under way, and those finished lately, as the
    /// daemon works out where each stands (`crate::requests`).
    pub requests: Vec<equipe_core::protocol::requests::Request>,
    /// The kinds of work the person stopped, in force.
    pub stops: Vec<equipe_core::protocol::requests::Stop>,
    /// What the PM decided for the person in the last day without a card.
    pub decided: Vec<equipe_core::protocol::requests::Decided>,
    /// What went live lately in the squad's projects, the newest first.
    pub deploys: Vec<equipe_core::protocol::deploys::Deploy>,
    /// The logins members sign in with, as the daemon keeps them (no passwords).
    pub logins: Vec<equipe_core::protocol::vault::Login>,
    /// Login autopilot as a whole (Settings › Accounts).
    pub autopilot: equipe_core::protocol::vault::AutopilotStatus,
    /// What the Logins page shows of the sign-in record, as last read.
    pub login_insights: Option<equipe_core::protocol::vault::LoginInsights>,
    /// The keys, tokens and passwords members kept, every squad's: facts only (Logins › Keys & secrets).
    pub squad_secrets: Vec<equipe_core::protocol::secrets::SquadSecret>,
    /// The PM accepts the team's handed-in work itself: the person's inbox
    /// keeps only what is theirs.
    pub pm_accepts: bool,
    /// The squad's autonomy policy, standing allowances and the choices
    /// members took on their own; `None` from a daemon that predates it.
    pub autonomy: Option<equipe_core::protocol::autonomy::State>,
    /// Automatic picks the person has looked at here ("OK"), by set id: off the dock.
    pub picks_seen: std::collections::HashSet<u64>,
    /// What new members of a role start with, where the person set it.
    pub role_models: Vec<equipe_core::protocol::RoleModel>,
    /// The models each engine offers on the daemon's machine, as last listed
    /// ([`Event::Models`]); none yet: what this app knows of them.
    pub catalogs: HashMap<Engine, Vec<equipe_core::protocol::ModelChoice>>,
    /// Hours an empty board waits before the PM is woken; 0: never.
    pub idle_wake_hours: u32,
    /// How the squad escalates what stays a bottleneck, as its daemon has it.
    pub notify: equipe_core::protocol::importance::NotifySettings,
    /// The members the person rested, by name: they take no new work.
    pub resting: Vec<String>,
    /// How many subagents each member runs at once, where its engine has
    /// them, as the person set it; `None`: each engine's own.
    pub subagents_at_once: Option<u32>,
    /// How many tickets the squad works at once: by the plans' usage, or
    /// max at the person's caps. Auto from a daemon that predates it.
    pub parallel: equipe_core::protocol::lanes::Parallel,
    /// The engines under their reserve now, where only the PM and urgent
    /// work start (auto only); none from a daemon that predates it.
    pub pacing: Vec<equipe_core::protocol::lanes::Pacing>,
    /// Whether equipe picks each ticket's model: quality first unless the
    /// person turned it off. Quality first from a daemon that predates it.
    pub model_choice: equipe_core::protocol::tiers::ModelChoice,
    /// Which engine reviews the designer's work, as the squad set it.
    pub design_reviewer: equipe_core::protocol::engines::Reviewer,
    /// The squad's signals, each with its latest readings.
    pub signals: Vec<equipe_core::protocol::signals::SignalView>,
    /// Conversations with the PM the person put away, the latest first.
    pub put_away: Vec<equipe_core::protocol::PutAway>,
    /// equipe puts conversations away by itself when they lie unused for days
    /// (on unless the person turned it off).
    pub auto_put_away: bool,
    /// Secrets members asked the person to type, oldest first.
    pub secret_asks: Vec<equipe_core::protocol::secrets::SecretAsk>,
    /// Command-line sign-ins a member asked the person to finish on a card (`cli_sign_in`).
    pub cli_sign_ins: Vec<equipe_core::protocol::cli_signin::CliSignIn>,
    /// The outside MCP servers the squad connected, and where each stands (Logins › Connections).
    pub mcp_servers: Vec<equipe_core::protocol::mcp_servers::McpServer>,
    pub mcp_status: Vec<equipe_core::protocol::mcp_servers::McpServerStatus>,
    /// Verification cards: a code a site emailed while a member's page waits on it (never the code).
    pub verifications: Vec<equipe_core::protocol::verify::Verification>,
    /// equipe's offers to keep a login the person just signed in with by hand.
    pub login_offers: Vec<equipe_core::protocol::vault::LoginOffer>,
    /// The browser profiles besides the main one (other people's accounts).
    pub browser_profiles: Vec<equipe_core::protocol::BrowserProfile>,
    /// The squad's mode, for completion's sake.
    pub mode: Mode,
    /// The Claude plan's usage windows, as last reported.
    pub plan: Option<PlanUsage>,
    /// The daemon is on another machine (SSH): its folders aren't on this disk.
    pub remote: bool,
    /// What the window calls the daemon's machine when it isn't this one (empty here).
    pub host: String,
    /// Whether a guess at the next message is offered after an answer (`/suggest`).
    pub suggestions: bool,
    /// What each member's turns have used.
    pub spent: HashMap<SessionId, Spent>,
    /// The daemon machine's squads: where each one's folder is.
    pub squad_list: Vec<SquadEntry>,
    /// Open permission requests, oldest first.
    pub approvals: Queue,
    /// Members' questions waiting for the person, oldest first.
    pub asked: crate::decide::Asked,
    /// Changes to the team the PM proposed, waiting for the person, oldest first.
    pub team: crate::team::Proposals,
    /// Routines the PM proposed, waiting for the person, oldest first.
    pub routine_asks: crate::routine::Proposals,
    /// Handed-in work put to the person to confirm, oldest first.
    pub accepts: crate::accept::Cards,
    /// What waits on the person in their own words, and whether the daemon reads them.
    pub words: crate::words::Words,
    /// Both engines' plans, the squad's switching and its cards (`engines`).
    pub engines: crate::switching::Engines,
    /// Things that need the person and have not been announced yet: the shell
    /// takes them and tells the person if the window is out of sight.
    alerts: Vec<Alert>,
    /// One quiet line the shell shows under the conversation, until taken.
    flash: Option<String>,
    /// Something the person asked for went wrong (a merge that didn't land):
    /// a notice of its own over the box, until taken.
    problem: Option<String>,
    /// Each member's conversation.
    pub convos: HashMap<SessionId, Convo>,
    /// What is to be said to VoiceOver ([`Model::take_voice`]).
    voice: Vec<Say>,
    /// Whose conversation is on screen.
    pub selected: Option<SessionId>,
    /// The conversation with the PM open, when one the person opened is
    /// (`Side::Conversation`): it is what shows and what is said goes to.
    pub talk: Option<SessionId>,
    /// A conversation with the PM about to start ("New conversation"), and its project
    /// (`None`: the whole squad): it is made with its first message, so none
    /// is left empty.
    pub draft_talk: Option<(SessionId, Option<String>)>,
    /// The person's messages on their way, until the daemon says it has them
    /// (`crate::outbox`): shown as theirs meanwhile, never dropped silently.
    pub outbox: crate::outbox::Outbox,
    /// What the outbox has to send now (after a hello), for the window to send.
    to_send: Vec<Command>,
    /// The ticket open on screen: its work in place of a conversation.
    pub opened: Option<TicketId>,
    /// The project in focus, by name; `None`: the whole squad.
    pub focus: Option<String>,
    /// Bumped whenever the selected conversation shows something new, so a
    /// screen can tell it must draw again.
    pub revision: u64,
    /// The side chats opened from this window, by their id (`crate::side_chat`).
    pub side_chats: HashMap<equipe_core::protocol::SideChatId, crate::side_chat::SideConvo>,
    /// Now, in unix seconds: set by the shell before each update.
    pub unix: u64,
    /// When each ticket came to the state it is in, as seen from here.
    pub since: HashMap<TicketId, u64>,
    /// When the person last said something in each conversation, as seen
    /// from here (unix seconds): what a member asked since is its reply.
    pub said_at: HashMap<SessionId, u64>,
    /// Tickets the person just acted on, as they looked then: out of what
    /// waits for them until the daemon says they changed.
    pub acted: HashMap<TicketId, Look>,
    /// Designs handed in or accepted that the person may not have looked at
    /// (`crate::designs::news`), as the daemon last said.
    pub design_news: Vec<crate::designs::News>,
    /// The tickets whose design the person looked at.
    pub design_seen: std::collections::HashSet<TicketId>,
    /// Tickets that moved since the person last looked at them: news.
    pub news: std::collections::HashSet<TicketId>,
    /// The daemon's own version, as it said when the window attached.
    pub daemon_version: String,
    /// Each member's own mode, by session; absent: it follows the squad's.
    pub member_modes: HashMap<SessionId, Mode>,
    /// How hard each member thinks; absent: its engine's default.
    pub efforts: HashMap<SessionId, String>,
    /// The squad's "always allow" rules, oldest first.
    pub allowed: Vec<String>,
    /// The person turned off guesses at their next message.
    pub suggestions_off: bool,
    /// Every member's browser opens on screen.
    pub browsers_shown: bool,
    /// The person took the Mac's screen back from the members.
    pub desktop_stopped: bool,
    /// Who has the Mac's screen, and who waits for it.
    pub desktop: DesktopState,
    /// What members working the desktop need on the daemon's machine, as last
    /// checked (Settings › Squad); `None` before the first check.
    pub desktop_ready: Option<equipe_core::protocol::DesktopReadiness>,
    /// What the person answered tickets that waited for them with, here or on
    /// another screen (`crate::yourturn`), for the cards that asked.
    pub answers: HashMap<TicketId, crate::yourturn::Answered>,
    /// Members' browser pages waiting for the person — a "verify you are
    /// human" check, a sign-in, a code: in Needs you until they pass or the
    /// browser is handed back.
    pub browser_waits: Vec<BrowserWait>,
    /// Members' browsers handed to the person (`show_my_browser`), by lane,
    /// with what to do there: waiting for their tabs to be told, then in
    /// `browser_waits`, until handed back.
    browser_asked: HashMap<String, String>,
    /// Each member's browser's tabs as last told, by lane.
    browser_tabs: HashMap<String, LaneTabs>,
    /// Tickets' records, as the daemon last sent them (a ticket page asks).
    pub histories: HashMap<TicketId, Vec<TicketEntry>>,
    /// Tickets the daemon was asked about and answered that it has none of
    /// (a card's number that is not on the board): only these read "Not found".
    pub absent: HashSet<TicketId>,
    /// Nemotron's reviews of handed-in work, by ticket (Nebius Token Factory).
    pub reviews: HashMap<TicketId, equipe_core::protocol::review::CodeReview>,
    /// Bumped whenever a ticket or a record changes, so the screens draw again.
    pub board_rev: u64,
    /// Bumped on every error the daemon says about the squad (a refused edit).
    pub squad_errors: u64,
    /// The squad's moves to the other engine, oldest first: which closed
    /// session each member carries on from, so it shows as one member.
    pub hand_overs: Vec<HandOver>,
    /// What each session that took over was handed, by that session, as the
    /// daemon read it back ([`Event::HandOver`]).
    pub handed: HashMap<SessionId, Handed>,
    /// Hand-overs asked of the daemon and not answered yet.
    handed_asked: std::collections::HashSet<SessionId>,
}

/// What a session that took over from another on the other engine was
/// handed: the packet it opened with, and the conversation before it.
#[derive(Debug, Clone)]
pub struct Handed {
    /// Empty when the daemon didn't keep it.
    pub packet: String,
    pub before: Convo,
}

/// A member's browser page that waits for the person. No member decides it,
/// and none can do it: a page that asks for a person (`check`), or a browser
/// its member handed them, saying what to do (`why`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserWait {
    pub page: u64,
    pub lane: String,
    pub session: Option<SessionId>,
    pub member: String,
    pub site: String,
    pub check: Option<HumanCheck>,
    /// Its member handed it over, for this — in its own words.
    pub why: Option<String>,
}

/// A member's browser's tabs, as last told.
#[derive(Debug, Clone, Default)]
struct LaneTabs {
    session: Option<SessionId>,
    member: Option<String>,
    pages: Vec<equipe_core::protocol::BrowserPage>,
    agent_page: Option<u64>,
}

/// The header's line about the Mac's screen; `None` when nobody is on it.
pub fn screen_line(desktop: &DesktopState, here: &str) -> Option<String> {
    let name = |m: &equipe_core::protocol::MemberRef| if m.squad == here { m.member.clone() } else { m.to_string() };
    if desktop.stopped {
        return Some(t!("header.screen_stopped").into());
    }
    let holder = desktop.holder.as_ref().map(|m| t!("header.screen_holder", name = name(m)));
    let waiting = match desktop.queue.as_slice() {
        [] => None,
        [one] => Some(t!("header.screen_waiting_one", name = name(one))),
        [first, rest @ ..] => Some(t!("header.screen_waiting_more", name = name(first), n = rest.len())),
    };
    let parts: Vec<String> = holder.into_iter().chain(waiting).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

impl Model {
    pub fn new(squad: &str) -> Self {
        Self {
            squad: squad.to_owned(),
            members: Vec::new(),
            lanes: Vec::new(),
            runs: Vec::new(),
            conn: Conn::Connecting,
            tickets: Vec::new(),
            projects: Vec::new(),
            project_order: Vec::new(),
            hq: None,
            routines: Vec::new(),
            requests: Vec::new(),
            stops: Vec::new(),
            decided: Vec::new(),
            deploys: Vec::new(),
            logins: Vec::new(),
            autopilot: Default::default(),
            login_insights: None,
            squad_secrets: Vec::new(),
            pm_accepts: false,
            autonomy: None,
            picks_seen: Default::default(),
            role_models: Vec::new(),
            catalogs: HashMap::new(),
            idle_wake_hours: equipe_core::protocol::routines::IDLE_WAKE_HOURS,
            notify: Default::default(),
            resting: Vec::new(),
            subagents_at_once: None,
            parallel: Default::default(),
            pacing: Vec::new(),
            model_choice: Default::default(),
            design_reviewer: Default::default(),
            signals: Vec::new(),
            put_away: Vec::new(),
            auto_put_away: true,
            secret_asks: Vec::new(),
            cli_sign_ins: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_status: Vec::new(),
            verifications: Vec::new(),
            login_offers: Vec::new(),
            browser_profiles: Vec::new(),
            mode: Mode::default(),
            plan: None,
            remote: false,
            host: String::new(),
            suggestions: true,
            spent: HashMap::new(),
            squad_list: Vec::new(),
            approvals: Queue::default(),
            asked: Default::default(),
            team: Default::default(),
            routine_asks: Default::default(),
            accepts: Default::default(),
            words: Default::default(),
            engines: Default::default(),
            alerts: Vec::new(),
            flash: None,
            problem: None,
            convos: HashMap::new(),
            voice: Vec::new(),
            selected: None,
            talk: None,
            draft_talk: None,
            outbox: crate::outbox::Outbox::default(),
            to_send: Vec::new(),
            focus: None,
            opened: None,
            revision: 0,
            side_chats: HashMap::new(),
            unix: 0,
            since: HashMap::new(),
            said_at: HashMap::new(),
            acted: HashMap::new(),
            design_news: Vec::new(),
            design_seen: Default::default(),
            news: Default::default(),
            daemon_version: String::new(),
            member_modes: HashMap::new(),
            efforts: HashMap::new(),
            allowed: Vec::new(),
            suggestions_off: false,
            browsers_shown: false,
            desktop_stopped: false,
            desktop_ready: None,
            desktop: DesktopState::default(),
            answers: HashMap::new(),
            browser_waits: Vec::new(),
            browser_asked: HashMap::new(),
            browser_tabs: HashMap::new(),
            histories: HashMap::new(),
            absent: HashSet::new(),
            reviews: HashMap::new(),
            board_rev: 0,
            squad_errors: 0,
            hand_overs: Vec::new(),
            handed: HashMap::new(),
            handed_asked: Default::default(),
        }
    }

    /// The models `engine` offers, as the daemon last listed them (none yet:
    /// the menus offer what this app knows).
    pub fn listed(&self, engine: Option<Engine>) -> &[equipe_core::protocol::ModelChoice] {
        engine.and_then(|e| self.catalogs.get(&e)).map_or(&[], Vec::as_slice)
    }

    /// The member on screen.
    pub fn selected_member(&self) -> Option<&Member> {
        self.selected.and_then(|id| self.members.iter().find(|m| m.session == id))
    }

    /// The session whose conversation shows: a ticket's member's, with the
    /// ticket open; else the selected member's — or its conversation beside
    /// its work, when the PM runs one.
    pub fn viewed(&self) -> Option<SessionId> {
        if let Some(ticket) = self.opened {
            if let Some(run) = self.run_on(ticket) {
                return Some(run.session);
            }
            return self.convos.iter().find(|(_, c)| c.showing == Some(ticket)).map(|(&id, _)| id);
        }
        if let Some((draft, _)) = self.draft_talk {
            return Some(draft);
        }
        if let Some(talk) = self.talk.filter(|t| self.lanes.iter().any(|l| l.session == *t)) {
            return Some(talk);
        }
        let selected = self.selected?;
        Some(self.lane_of(selected).map_or(selected, |l| l.session))
    }

    /// The run working `ticket` now, if one does.
    pub fn run_on(&self, ticket: TicketId) -> Option<&Run> {
        self.runs.iter().find(|r| r.ticket == ticket)
    }

    /// A member's ticket runs, in the order they started.
    pub fn runs_of(&self, member: SessionId) -> Vec<&Run> {
        self.runs.iter().filter(|r| r.of == member).collect()
    }

    /// The member a session is: a run's or a lane's own, else itself.
    pub fn member_of(&self, session: SessionId) -> SessionId {
        self.runs.iter().find(|r| r.session == session).map(|r| r.of).or_else(|| self.lanes.iter().find(|l| l.session == session).map(|l| l.of)).unwrap_or(session)
    }

    /// The member's conversation beside its work, if one runs — not one the
    /// person opened, which shows only when opened itself.
    fn lane_of(&self, member: SessionId) -> Option<&Lane> {
        self.lanes.iter().find(|l| l.of == member && !l.kept)
    }

    /// The conversations the person opened with the PM, most lately used first.
    pub fn conversations(&self) -> Vec<&Lane> {
        let mut kept: Vec<&Lane> = self.lanes.iter().filter(|l| l.kept).collect();
        kept.sort_by(|a, b| b.active.cmp(&a.active).then(b.session.cmp(&a.session)));
        kept
    }

    /// The conversations the person pinned, in the order they pinned them
    /// (the latest pin first; pins of one moment by their last use).
    pub fn pinned_conversations(&self) -> Vec<&Lane> {
        let mut pins: Vec<&Lane> = self.conversations().into_iter().filter(|l| l.pinned).collect();
        pins.sort_by(|a, b| b.pinned_at.cmp(&a.pinned_at));
        pins
    }

    /// Start a new conversation with the PM about `project`: empty on
    /// screen until its first message makes it ([`Command::NewConversation`]).
    pub fn draft_conversation(&mut self, project: Option<String>) {
        self.open(Side::Pm);
        let id = equipe_core::protocol::new_session_id();
        self.talk = Some(id);
        self.draft_talk = Some((id, project));
        self.revision += 1;
    }

    /// The project the open conversation with the PM is about (`Some(None)`:
    /// the whole squad) — one the person opened, or one about to start.
    pub fn talk_project(&self) -> Option<Option<String>> {
        if let Some((_, project)) = &self.draft_talk {
            return Some(project.clone());
        }
        self.talking().map(|l| l.project.clone())
    }

    /// The conversation open now, if it is one the person opened.
    /// On screen, a conversation with the PM: one the person opened (or is
    /// starting), or the PM's own — no ticket open over it.
    pub fn with_pm(&self) -> bool {
        self.talk_project().is_some() || (self.side_open() == Some(Side::Pm) && self.opened.is_none())
    }

    pub fn talking(&self) -> Option<&Lane> {
        self.talk.and_then(|t| self.lanes.iter().find(|l| l.session == t))
    }

    /// The team as the sidebar lists it: the PM first, then whoever needs
    /// the person, who works, who is idle, who left — and last, those the
    /// person rested.
    pub fn team(&self) -> Vec<SessionId> {
        let pm = self.pm();
        let (resting, at_hand): (Vec<&Member>, Vec<&Member>) = self.ordered().into_iter().filter(|m| !self.moved_on(m) && Some(m.session) != pm).partition(|m| self.is_resting(m));
        pm.into_iter().chain(at_hand.into_iter().chain(resting).map(|m| m.session)).collect()
    }

    /// Whether the person rested `member`: it takes no new work.
    pub fn is_resting(&self, member: &Member) -> bool {
        self.resting.contains(&member.name)
    }

    /// A closed session whose member carries on in an open one under the same
    /// name — what a move to the other engine leaves behind. Its work went
    /// with the hand-over, so the team doesn't list it twice.
    pub fn moved_on(&self, member: &Member) -> bool {
        self.status(member) == Status::Closed && self.members.iter().any(|o| o.session != member.session && o.name == member.name && self.status(o) != Status::Closed)
    }

    /// The PM's session, or whoever came first without one.
    pub fn pm(&self) -> Option<SessionId> {
        // The PM on duty: a closed one (left behind by a move to the other
        // engine) only when no PM is open.
        let open = |m: &&Member| self.status(m) != Status::Closed;
        self.members.iter().filter(|m| Self::is_pm(m)).find(open).or(self.members.iter().find(|m| Self::is_pm(m))).or(self.members.first()).map(|m| m.session)
    }

    /// Whether a ticket shows under the project in focus.
    pub fn in_focus(&self, ticket: &Ticket) -> bool {
        self.focus.is_none() || self.ticket_project_name(ticket) == self.focus
    }

    /// The sidebar's line open now.
    pub fn side_open(&self) -> Option<Side> {
        if let Some(ticket) = self.opened {
            return Some(Side::Ticket(ticket));
        }
        if let Some(talk) = self.talking() {
            return Some(Side::Conversation(talk.session));
        }
        let selected = self.selected_member()?;
        Some(if Self::is_pm(selected) { Side::Pm } else { Side::Member(selected.session) })
    }

    /// Open a line of the sidebar: the PM's conversation, someone's, or a
    /// ticket — its member's work on it, while there is any to show. False for
    /// a ticket with none: it is the board's to show.
    pub fn open(&mut self, side: Side) -> bool {
        for convo in self.convos.values_mut() {
            convo.showing = None;
        }
        self.opened = None;
        self.talk = None;
        self.draft_talk = None;
        self.revision += 1;
        match side {
            Side::Conversation(session) => {
                let Some(of) = self.lanes.iter().find(|l| l.session == session && l.kept).map(|l| l.of) else { return false };
                self.selected = Some(of);
                self.talk = Some(session);
                true
            }
            Side::Pm => {
                self.selected = self.members.iter().find(|m| Self::is_pm(m)).or(self.members.first()).map(|m| m.session);
                true
            }
            Side::Member(session) => {
                self.selected = Some(session);
                true
            }
            // A ticket a run works: that run's own conversation, whole.
            Side::Ticket(id) if self.run_on(id).is_some() => {
                let run = self.run_on(id).expect("checked");
                self.selected = Some(run.of);
                self.opened = Some(id);
                true
            }
            Side::Ticket(id) => {
                // Whose work it is: the member on it now, else who did it.
                let assignee = self.tickets.iter().find(|t| t.id == id).and_then(|t| t.assignee.clone());
                let who = self
                    .members
                    .iter()
                    .find(|m| m.ticket == Some(id))
                    .or_else(|| self.members.iter().find(|m| assignee.as_deref() == Some(m.name.as_str())))
                    .map(|m| m.session);
                let Some(who) = who.filter(|s| self.convos.get(s).is_some_and(|c| c.has_work_on(id))) else {
                    return false;
                };
                self.selected = Some(who);
                self.opened = Some(id);
                if let Some(convo) = self.convos.get_mut(&who) {
                    convo.showing = Some(id);
                }
                true
            }
        }
    }

    /// How many of a member's lanes are at work now.
    pub fn lanes_working(&self, member: SessionId) -> usize {
        self.lanes.iter().filter(|l| l.of == member && l.presence == Presence::Working).count()
    }

    /// The subagents a member handed work to and that are at it now — from
    /// its own conversation and its lanes' — oldest first, each with the
    /// conversation it works for.
    pub fn subagents_of(&self, member: SessionId) -> Vec<(SessionId, &crate::convo::Sub)> {
        let lanes = self.lanes.iter().filter(|l| l.of == member).map(|l| l.session);
        let mut subs: Vec<(SessionId, &crate::convo::Sub)> =
            std::iter::once(member).chain(lanes).filter_map(|s| self.convos.get(&s).map(|c| (s, c))).flat_map(|(s, c)| c.subagents.iter().map(move |sub| (s, sub))).collect();
        subs.sort_by_key(|(_, sub)| sub.since);
        subs
    }

    /// Every subagent of a member's there is to look into — at work, and
    /// those that handed back — oldest first, each with its conversation.
    pub fn subagents_all(&self, member: SessionId) -> Vec<(SessionId, &crate::convo::Sub)> {
        let lanes = self.lanes.iter().filter(|l| l.of == member).map(|l| l.session);
        let mut subs: Vec<(SessionId, &crate::convo::Sub)> = std::iter::once(member)
            .chain(lanes)
            .filter_map(|s| self.convos.get(&s).map(|c| (s, c)))
            .flat_map(|(s, c)| c.subagents.iter().chain(&c.finished).map(move |sub| (s, sub)))
            .collect();
        subs.sort_by_key(|(_, sub)| sub.since);
        subs
    }

    /// How many of a member's conversations are at work at once.
    pub fn at_once(&self, member: &Member) -> usize {
        self.lanes_working(member.session) + usize::from(member.presence == Presence::Working)
    }

    /// Whether the conversation in view is at work. The PM at work on a ticket
    /// of its own is free to talk: what is said opens its conversation beside
    /// the work.
    pub fn viewed_presence(&self) -> Option<Presence> {
        if self.draft_talk.is_some() {
            return Some(Presence::Ready);
        }
        if let Some(talk) = self.talking() {
            return Some(talk.presence);
        }
        if let Some(run) = self.opened.and_then(|t| self.run_on(t)) {
            return Some(run.presence);
        }
        let member = self.selected_member()?;
        if self.opened.is_some() {
            return Some(member.presence);
        }
        Some(self.presence_to_talk(member))
    }

    /// How a member stands for what is said to it: its conversation beside
    /// its work, when one runs or the PM's would open.
    pub fn presence_to_talk(&self, member: &Member) -> Presence {
        if let Some(lane) = self.lane_of(member.session) {
            return lane.presence;
        }
        let beside = Self::is_pm(member) && member.presence == Presence::Working && member.ticket.is_some();
        if beside { Presence::Ready } else { member.presence }
    }

    /// Whether what is said now would open the PM's conversation beside its work.
    pub fn opens_lane(&self) -> bool {
        self.selected_member().is_some_and(|m| m.presence == Presence::Working) && self.viewed_presence() == Some(Presence::Ready)
    }

    pub fn convo(&self) -> Option<&Convo> {
        self.convos.get(&self.viewed()?)
    }

    /// The slice of the conversation in view the person sees: the project in
    /// focus (`Some(None)`: every project) — when they want the conversation
    /// to follow the project (`follow`) and it is the PM's. `None`: whole, as
    /// it always was.
    pub fn chat_slice(&self, follow: bool) -> Option<Option<String>> {
        // A conversation the person opened is one project's already: whole.
        self.convo().filter(|c| follow && c.sliceable() && self.talk.is_none()).map(|_| self.focus.clone())
    }

    /// The conversation in view as it shows (see [`Convo::sliced`]): with a
    /// project in focus, its thread and the squad's — never another project's.
    pub fn conversation(&self, follow: bool) -> crate::convo::Sliced {
        let mut out = self.conversation_said(follow);
        // Last, what the person said that the daemon hasn't taken in yet.
        if let Some(session) = self.viewed() {
            for item in self.outbox.in_session(session) {
                out.blocks.push(crate::convo::Block::Outgoing { id: item.id, text: item.text.clone(), shown: item.shown, why: item.why.clone() });
                out.about.push(None);
                out.at.push(None);
            }
        }
        out
    }

    /// The conversation in view as the daemon has it.
    fn conversation_said(&self, follow: bool) -> crate::convo::Sliced {
        let Some(convo) = self.convo() else { return Default::default() };
        let slice = self.chat_slice(follow);
        let now = shown_of(convo, slice.as_ref().map(Option::as_deref));
        // A member's own conversation, after a move to the other engine: the
        // one before above it, each move a line between — one member, one thread.
        match self.viewed().filter(|s| self.shows_own(*s)) {
            Some(session) => self.stitched(session, slice.as_ref().map(Option::as_deref), now),
            None => now,
        }
    }

    /// The person's message among `commands`, kept until the daemon has it
    /// (`crate::outbox`): what goes now — nothing while not attached.
    pub fn send_said(&mut self, commands: Vec<Command>, now: Instant) -> Vec<Command> {
        let attached = self.attached();
        let out = self.outbox.push(commands, attached, now);
        self.revision += 1;
        out
    }

    /// The person's retry on message `id`: what goes now.
    pub fn retry_said(&mut self, id: u64, now: Instant) -> Vec<Command> {
        let attached = self.attached();
        let out = self.outbox.retry(id, attached, now);
        self.revision += 1;
        out
    }

    /// Message `id` taken back: its words, for the box.
    pub fn take_back_said(&mut self, id: u64) -> Option<String> {
        let text = self.outbox.take_back(id);
        self.revision += 1;
        text
    }

    /// Time passed: a message unanswered too long shows as not sent. Whether it changed.
    pub fn tick_said(&mut self, now: Instant) -> bool {
        let changed = self.outbox.tick(now, self.attached());
        if changed {
            self.revision += 1;
        }
        changed
    }

    /// What the outbox has to send now, taken.
    pub fn take_to_send(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.to_send)
    }

    /// The moves member session `session` carries on from, oldest first.
    pub fn moves_into(&self, session: SessionId) -> Vec<&HandOver> {
        let mut chain = HandOver::chain(&self.hand_overs, session);
        chain.reverse();
        chain
    }

    /// `now`, the conversation of member session `session`, with every one it
    /// carries on from above it, oldest first, each followed by its move's
    /// divider. What was said before shows as the daemon read it back, else
    /// as this window saw it, if it did.
    fn stitched(&self, session: SessionId, slice: Option<Option<&str>>, now: crate::convo::Sliced) -> crate::convo::Sliced {
        let moves = self.moves_into(session);
        if moves.is_empty() {
            return now;
        }
        let mut out = crate::convo::Sliced::default();
        for h in moves {
            let before = self.handed.get(&h.to_session).map(|x| &x.before).or_else(|| self.convos.get(&h.from_session));
            if let Some(before) = before {
                let part = shown_of(before, slice);
                // What waited for the old session went with the hand-over.
                let said = part.blocks.iter().rposition(|b| !matches!(b, crate::convo::Block::Pending { .. })).map_or(0, |at| at + 1);
                out.blocks.extend(part.blocks.into_iter().take(said));
                out.about.extend(part.about.into_iter().take(said));
                out.at.extend(part.at.into_iter().take(said));
            }
            let at = u64::try_from(h.at).unwrap_or(0);
            out.blocks.push(crate::convo::Block::Moved { from: h.from, to: h.to, at, session: h.to_session });
            out.about.push(None);
            out.at.push(Some(at));
        }
        out.blocks.extend(now.blocks);
        out.about.extend(now.about);
        out.at.extend(now.at);
        // One member speaks throughout: named over its first reply only.
        let mut named = false;
        for block in &mut out.blocks {
            if let crate::convo::Block::Reply { first, .. } = block {
                *first = !named;
                named = true;
            }
        }
        out
    }

    /// The hand-overs the member in view carries on from that the daemon
    /// hasn't sent yet, nor been asked for: asked now ([`Command::HandOver`]).
    pub fn hand_overs_wanted(&mut self) -> Vec<SessionId> {
        let Some(session) = self.selected else { return Vec::new() };
        let wanted: Vec<SessionId> = self.moves_into(session).iter().map(|h| h.to_session).filter(|s| !self.handed.contains_key(s) && !self.handed_asked.contains(s)).collect();
        self.handed_asked.extend(wanted.iter().copied());
        wanted
    }

    /// A member's moves between engines, as its header tells them: each
    /// one's engines, when, why, and whether it was mid-ticket — oldest first.
    pub fn engine_history(&self, session: SessionId) -> Vec<String> {
        self.moves_into(session).iter().map(|h| moved_line(h, self.unix)).collect()
    }

    pub fn convo_mut(&mut self) -> Option<&mut Convo> {
        let id = self.viewed()?;
        self.convos.get_mut(&id)
    }

    pub fn is_pm(member: &Member) -> bool {
        member.role == "pm"
    }

    /// A member by the name the person types after `@`, if it is still on the squad.
    pub fn open_member(&self, name: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.name == name && m.presence != Presence::Closed)
    }

    /// Show a member's conversation — its own: not a ticket's work, nor a
    /// conversation the person opened with the PM, which would otherwise stay
    /// in view and take what is said. True when that changed what is on screen.
    pub fn select(&mut self, session: SessionId) -> bool {
        if self.shows_own(session) || !self.members.iter().any(|m| m.session == session) {
            return false;
        }
        for convo in self.convos.values_mut() {
            convo.showing = None;
        }
        self.opened = None;
        self.talk = None;
        self.draft_talk = None;
        self.selected = Some(session);
        self.revision += 1;
        true
    }

    /// Whom the design screen talks to and asks: the designer — at work or
    /// not, while on the team — else the PM (`true`).
    pub fn design_talker(&self) -> Option<(&Member, bool)> {
        let designer = self.members.iter().find(|m| m.role == "designer" && m.presence != Presence::Closed);
        designer.map(|d| (d, false)).or_else(|| self.members.iter().find(|m| Self::is_pm(m)).map(|pm| (pm, true)))
    }

    /// Whether member `session`'s own conversation is the one in view.
    pub fn shows_own(&self, session: SessionId) -> bool {
        self.selected == Some(session) && self.opened.is_none() && self.talk.is_none() && self.draft_talk.is_none()
    }

    /// The names of the squad's projects, as chips show them.
    /// The projects in the person's order: those they placed first, as
    /// placed; the rest after, as the daemon lists them.
    pub fn order_projects(&mut self) {
        let (order, hq) = (&self.project_order, &self.hq);
        let rank = |p: &PathBuf| (Some(p) != hq.as_ref(), order.iter().position(|n| *n == equipe_core::board::project_name(p)).unwrap_or(usize::MAX));
        self.projects.sort_by_key(rank);
    }

    /// Project `name` moved to where `before` is (`None`: the end). The new
    /// order, by name, to keep.
    pub fn move_project(&mut self, name: &str, before: Option<&str>) -> Vec<String> {
        let mut names = self.project_names();
        let Some(from) = names.iter().position(|n| n == name) else { return names };
        let moved = names.remove(from);
        let to = before.and_then(|b| names.iter().position(|n| n == b)).unwrap_or(names.len());
        names.insert(to, moved);
        self.project_order = names.clone();
        self.order_projects();
        self.revision += 1;
        names
    }

    /// Whether the project called `name` is the squad's HQ.
    pub fn is_hq(&self, name: &str) -> bool {
        self.hq.as_ref().is_some_and(|hq| equipe_core::board::project_name(hq) == name)
    }

    pub fn project_names(&self) -> Vec<String> {
        self.projects.iter().map(|p| equipe_core::board::project_name(p)).collect()
    }

    /// Put a project (by name; `None`: the whole squad) in focus. Every
    /// conversation follows: the PM's thread for it, each member's part of its
    /// work there. True when it changed.
    pub fn set_focus(&mut self, project: Option<String>) -> bool {
        if self.focus == project {
            return false;
        }
        self.focus = project;
        self.revision += 1;
        true
    }

    fn keep_selection(&mut self) {
        let valid = self.selected.is_some_and(|id| self.members.iter().any(|m| m.session == id));
        if !valid {
            // A member that moved to the other engine meanwhile: where it carries on.
            let mut at = self.selected;
            for _ in 0..self.hand_overs.len() {
                at = at.and_then(|s| self.hand_overs.iter().rev().find(|h| h.from_session == s).map(|h| h.to_session));
                if let Some(heir) = at.filter(|s| self.members.iter().any(|m| m.session == *s)) {
                    self.selected = Some(heir);
                    return;
                }
            }
            self.selected = self.members.iter().find(|m| Self::is_pm(m)).or(self.members.first()).map(|m| m.session);
        }
    }

    /// Apply one update from the link. True when something on screen changed.
    pub fn apply(&mut self, update: Update, now: Clock) -> bool {
        match update {
            Update::Attached(hello) => {
                // What the person said meanwhile goes now, in order: what
                // arrived before the line went is taken in.
                let flush = self.outbox.attached(&hello.snapshot, Instant::now());
                self.to_send.extend(flush);
                self.load(hello);
                self.conn = Conn::Connected { last_event: None };
                true
            }
            Update::Down(reason) => {
                // What was handed to the line waits for the next hello.
                let said = self.outbox.down();
                if said {
                    self.revision += 1;
                }
                // Answers sent into a dead link never came back as resolved.
                self.approvals.forget_answers();
                self.asked.forget_sent();
                self.team.forget_sent();
                self.routine_asks.forget_sent();
                self.accepts.forget_sent();
                self.engines.forget_sent();
                let next = match &self.conn {
                    // Already down: only the reason may have moved on, and it
                    // is not shown while the banner is up.
                    Conn::Down { since, had_snapshot, .. } => Conn::Down { reason, since: *since, had_snapshot: *had_snapshot },
                    Conn::Connected { .. } => Conn::Down { reason, since: now, had_snapshot: true },
                    Conn::Connecting => Conn::Down { reason, since: now, had_snapshot: false },
                };
                // With a snapshot on screen only the banner shows, and it doesn't
                // say why; without one, the whole body is the reason's guide.
                let changed = !matches!((&self.conn, &next), (Conn::Down { since: a, had_snapshot: x, reason: r }, Conn::Down { since: b, had_snapshot: y, reason: q }) if a == b && x == y && (*x || r == q));
                self.conn = next;
                changed || said
            }
            // The shell reads the bridge's greeting itself; the squad list is kept for
            // `/home` (where the folder is) and `/squad` (what to switch to).
            Update::Squads(list) => {
                self.squad_list = list.squads;
                false
            }
            // The connecting screen's, kept by the shell.
            Update::Bridge(_) | Update::Leg(_) | Update::Door(_) => false,
            Update::Event(event) => {
                let before = (self.members.clone(), self.lanes.clone(), self.ticket_hint(), self.subagents_hint(), self.revision, self.card_hint(), self.settings_hint(), self.compact_hint());
                // What waits in words is drawn over the composer: always a redraw.
                let words = matches!(event, Event::WordsLive { .. } | Event::WordsClosed { .. } | Event::WordsLog { .. } | Event::WordsAllChanged { .. });
                // So is a side chat, beside the conversation.
                let words = words || matches!(event, Event::SideChatOpened { .. } | Event::SideChat { .. } | Event::SideChatClosed { .. });
                // A message on its way heard back: its bubble gives way to the conversation's own line.
                if self.outbox.on_event(&event) {
                    self.revision += 1;
                }
                self.on_event(event, now);
                let mut changed = words || before != (self.members.clone(), self.lanes.clone(), self.ticket_hint(), self.subagents_hint(), self.revision, self.card_hint(), self.settings_hint(), self.compact_hint());
                // The footer's "last event" moves when the minute does.
                if let Conn::Connected { last_event } = &mut self.conn {
                    let stamp = Some(now);
                    if last_event.map(Clock::hm) != stamp.map(Clock::hm) {
                        changed = true;
                    }
                    *last_event = stamp;
                }
                changed
            }
        }
    }

    /// Which conversations are being summarized, to tell when the sidebar
    /// must be drawn again.
    fn compact_hint(&self) -> Vec<(SessionId, bool)> {
        let mut now: Vec<(SessionId, bool)> = self.convos.iter().filter_map(|(s, c)| c.compact.map(|k| (*s, matches!(k, crate::convo::Compact::Running { .. })))).collect();
        now.sort_unstable();
        now
    }

    /// How long a member's conversation (or a lane's) has been summarized, if it is.
    pub fn compacting_of(&self, member: SessionId) -> Option<std::time::Duration> {
        let lanes = self.lanes.iter().filter(|l| l.of == member).map(|l| l.session);
        std::iter::once(member).chain(lanes).filter_map(|s| self.convos.get(&s)).filter_map(|c| c.compacting_for()).max()
    }

    /// What settings show of the squad, to tell when it changed.
    fn settings_hint(&self) -> (Mode, Vec<(SessionId, Mode)>, Vec<String>, bool) {
        let mut modes: Vec<(SessionId, Mode)> = self.member_modes.iter().map(|(s, m)| (*s, *m)).collect();
        modes.sort_by_key(|(s, _)| *s);
        (self.mode, modes, self.allowed.clone(), self.desktop_stopped)
    }

    fn load(&mut self, hello: Hello) {
        // The daemon tells its browser's tabs again right after.
        self.browser_waits.clear();
        self.browser_asked.clear();
        self.browser_tabs.clear();
        let version = hello.version;
        let snapshot = hello.snapshot;
        self.engines.load(&snapshot, self.unix as i64);
        // What came before a move is kept as read; asked again only if lost on the way.
        self.hand_overs = snapshot.hand_overs.clone();
        self.handed_asked.clear();
        self.squad = snapshot.squad;
        // When each came to where it stands: what the journal says, unless it
        // was seen here already in that state.
        for t in &snapshot.tickets {
            let seen = self.tickets.iter().find(|o| o.id == t.id).is_some_and(|o| o.status == t.status) && self.since.contains_key(&t.id);
            if let (false, Some(at)) = (seen, t.updated_at) {
                self.since.insert(t.id, at);
            }
        }
        self.tickets = snapshot.tickets.clone();
        self.absent.clear();
        self.projects = snapshot.projects.clone();
        self.hq = snapshot.hq.clone();
        self.pm_accepts = snapshot.pm_accepts;
        self.autonomy = snapshot.autonomy.clone();
        self.role_models = snapshot.role_models.clone();
        // An older daemon says nothing: it wakes nobody, but the setting shows its default.
        self.idle_wake_hours = snapshot.idle_wake_hours.unwrap_or(equipe_core::protocol::routines::IDLE_WAKE_HOURS);
        self.notify = snapshot.notify.clone().unwrap_or_default();
        self.resting = snapshot.resting.clone();
        self.subagents_at_once = snapshot.subagents_at_once;
        self.parallel = snapshot.parallel;
        self.pacing = snapshot.pacing.clone();
        self.model_choice = snapshot.model_choice;
        self.design_reviewer = snapshot.design_reviewer;
        self.signals = snapshot.signals.clone();
        self.put_away = snapshot.put_away.clone();
        self.auto_put_away = !snapshot.auto_put_away_off;
        self.secret_asks = snapshot.secret_asks.clone();
        self.cli_sign_ins = snapshot.cli_sign_ins.clone();
        self.mcp_servers = snapshot.mcp_servers.clone();
        self.mcp_status = snapshot.mcp_status.clone();
        self.verifications = snapshot.verifications.clone();
        self.login_offers = snapshot.login_offers.clone();
        self.routines = snapshot.routines.clone();
        self.reviews = snapshot.reviews.iter().map(|r| (r.ticket, r.clone())).collect();
        self.order_projects();
        self.mode = snapshot.mode;
        self.plan = snapshot.plan;
        self.suggestions = !snapshot.suggestions_off;
        self.spent = snapshot
            .sessions
            .iter()
            .filter(|s| s.lane.is_none() && s.run.is_none())
            .map(|s| (s.session, Spent { tokens: s.tokens, seen: (0, 0), context: s.context }))
            .collect();
        self.approvals.load(snapshot.approvals.clone());
        self.asked.load(snapshot.questions.clone());
        self.team.load(snapshot.team_changes.clone());
        self.routine_asks.load(snapshot.routine_proposals.clone());
        self.accepts.load(snapshot.accepts.clone());
        self.requests = snapshot.requests.clone();
        self.stops = snapshot.stops.clone();
        self.decided = snapshot.decided.clone();
        self.deploys = snapshot.deploys.clone();
        self.words.load(snapshot.words.clone(), snapshot.words_all);
        // An older daemon: the banner over the conversation says so, with its button.
        self.daemon_version = version;
        self.member_modes = snapshot.sessions.iter().filter_map(|s| Some((s.session, s.mode?))).collect();
        self.efforts = snapshot.sessions.iter().filter_map(|s| Some((s.session, s.effort.clone()?))).collect();
        self.allowed = snapshot.allowed.clone();
        self.suggestions_off = snapshot.suggestions_off;
        self.browsers_shown = snapshot.browsers_shown;
        self.desktop_stopped = snapshot.desktop.stopped;
        self.desktop = snapshot.desktop.clone();
        self.runs = snapshot
            .sessions
            .iter()
            .filter_map(|s| {
                let run = s.run?;
                Some(Run {
                    session: s.session,
                    of: run.of,
                    ticket: run.ticket,
                    presence: if s.state == SessionState::Working { Presence::Working } else { Presence::Ready },
                    verb: Verb::of_entry(s.recent.iter().rev().find(|e| matches!(e, Entry::Tool { .. } | Entry::Reply { .. } | Entry::User { .. }))),
                    failed: false,
                })
            })
            .collect();
        let (lanes, own): (Vec<&_>, Vec<&_>) = snapshot.sessions.iter().filter(|s| s.run.is_none()).partition(|s| s.lane.is_some());
        self.lanes = lanes
            .iter()
            .filter_map(|s| {
                let lane = s.lane.as_ref()?;
                Some(Lane {
                    session: s.session,
                    of: lane.of,
                    project: lane.project.clone(),
                    presence: if s.state == SessionState::Working { Presence::Working } else { Presence::Ready },
                    verb: Verb::of_entry(s.recent.iter().rev().find(|e| matches!(e, Entry::Tool { .. } | Entry::Reply { .. } | Entry::User { .. }))),
                    kept: lane.kept,
                    title: s.title.clone(),
                    // What this window last saw, if later than what the daemon kept.
                    active: self.lanes.iter().find(|l| l.session == s.session).map_or(0, |l| l.active).max(lane.active),
                    pinned: lane.pinned,
                    pinned_at: lane.pinned_at,
                })
            })
            .collect();
        self.members = own
            .iter()
            .map(|s| {
                let (name, role) = s.member.as_ref().map_or(("session".to_owned(), String::new()), |m| (m.name.clone(), m.role.clone()));
                Member {
                    session: s.session,
                    name,
                    role,
                    presence: match s.state {
                        SessionState::Working => Presence::Working,
                        SessionState::Ready => Presence::Ready,
                    },
                    verb: Verb::of_entry(s.recent.iter().rev().find(|e| matches!(e, Entry::Tool { .. } | Entry::Reply { .. } | Entry::User { .. }))),
                    ticket: s.work.as_ref().map(|w| w.ticket),
                    memos: s.queued.len(),
                    context: s.context.and_then(percent),
                    model: s.model.clone(),
                    asked: s.asked_model.clone(),
                    engine: Some(s.engine),
                    estimate: s.estimate.clone(),
                    target: s.recent.iter().rev().find_map(|e| match e {
                        Entry::Tool { target, .. } => target.clone(),
                        _ => None,
                    }),
                    last_seen: self.unix,
                    failed: false,
                }
            })
            .collect();
        let now = Instant::now();
        self.convos = snapshot
            .sessions
            .iter()
            .map(|s| {
                let mut convo = Convo::from_info(s, now);
                convo.lane = s.lane.is_some();
                (s.session, convo)
            })
            .collect();
        // The new conversation this window started, made while the line was
        // down (its word lost with it): made, and open.
        if self.draft_talk.as_ref().is_some_and(|(draft, _)| self.lanes.iter().any(|l| l.session == *draft)) {
            self.draft_talk = None;
        }
        self.keep_selection();
        self.revision += 1;
    }

    fn on_event(&mut self, event: Event, now: Clock) {
        match &event {
            Event::PlanUsage { usage, engine } => {
                if *engine == Engine::Claude {
                    self.plan = Some(*usage);
                }
                self.engines.read(*engine, *usage, self.unix as i64);
            }
            Event::EngineProposed { squad, proposal } if *squad == self.squad => {
                self.engines.propose(proposal.clone());
            }
            Event::EngineProposalClosed { squad, id, .. } if *squad == self.squad => self.engines.close(*id),
            Event::EngineSwitchingChanged { squad, mode } if *squad == self.squad => self.engines.mode = *mode,
            Event::MemberMoved { squad, hand_over } if *squad == self.squad => {
                if !self.hand_overs.iter().any(|h| h.to_session == hand_over.to_session) {
                    self.hand_overs.push(hand_over.clone());
                }
                self.retire_moved();
                self.revision += 1;
            }
            Event::HandOver { squad, session, packet, lines, lines_at } if *squad == self.squad => {
                self.handed_asked.remove(session);
                let Some(h) = self.hand_overs.iter().find(|h| h.to_session == *session) else { return };
                // Drawn as its member's conversation was: from where it worked, the PM's sliced.
                let old = self.convos.get(&h.from_session);
                let base = old.map_or_else(|| self.convos.get(session).map(|c| c.base.clone()).unwrap_or_default(), |c| c.base.clone());
                let is_pm = old.or(self.convos.get(session)).is_some_and(|c| c.is_pm);
                let mut before = Convo::new(base, is_pm);
                before.transcript = equipe_core::protocol::Transcript::with_times(lines.clone(), lines_at.clone());
                self.handed.insert(*session, Handed { packet: packet.clone(), before });
                self.revision += 1;
            }
            Event::SecretAsked { squad, ask } if *squad == self.squad => {
                if !self.secret_asks.iter().any(|a| a.id == ask.id) {
                    self.secret_asks.push(ask.clone());
                    self.revision += 1;
                }
            }
            Event::SecretClosed { squad, id, .. } if *squad == self.squad => {
                self.secret_asks.retain(|a| a.id != *id);
                self.revision += 1;
            }
            Event::CliSignInChanged { squad, card } if *squad == self.squad => {
                match self.cli_sign_ins.iter_mut().find(|c| c.id == card.id) {
                    Some(old) => *old = card.clone(),
                    None => self.cli_sign_ins.push(card.clone()),
                }
                self.revision += 1;
            }
            Event::CliSignInClosed { squad, id } if *squad == self.squad => {
                self.cli_sign_ins.retain(|c| c.id != *id);
                self.revision += 1;
            }
            Event::McpServers { squad, servers, status } if *squad == self.squad => {
                self.mcp_servers = servers.clone();
                self.mcp_status = status.clone();
                self.revision += 1;
            }
            Event::VerificationChanged { squad, card } if *squad == self.squad => {
                match self.verifications.iter_mut().find(|c| c.id == card.id) {
                    Some(old) => *old = card.clone(),
                    None => self.verifications.push(card.clone()),
                }
                self.revision += 1;
            }
            Event::VerificationClosed { squad, id } if *squad == self.squad => {
                self.verifications.retain(|c| c.id != *id);
                self.revision += 1;
            }
            Event::LoginOffered { offer } => {
                if !self.login_offers.iter().any(|o| o.id == offer.id) {
                    self.login_offers.push(offer.clone());
                    self.revision += 1;
                }
            }
            Event::LoginOfferClosed { id } => {
                self.login_offers.retain(|o| o.id != *id);
                self.revision += 1;
            }
            Event::PmAcceptsChanged { squad, on } if *squad == self.squad => {
                self.pm_accepts = *on;
                self.revision += 1;
            }
            Event::AutonomyChanged { squad, state } if *squad == self.squad => {
                self.autonomy = Some(state.clone());
                self.revision += 1;
            }
            Event::RoleModelsChanged { squad, defaults } if *squad == self.squad => {
                self.role_models = defaults.clone();
                self.revision += 1;
            }
            Event::Models { engine, models } => {
                self.catalogs.insert(*engine, models.clone());
                self.revision += 1;
            }
            Event::IdleWakeChanged { squad, hours } if *squad == self.squad => {
                self.idle_wake_hours = *hours;
                self.revision += 1;
            }
            Event::NotifyChanged { squad, settings } if *squad == self.squad => {
                self.notify = settings.clone();
                self.revision += 1;
            }
            // What stays a bottleneck, told once by the daemon: every screen of the squad shows it.
            Event::Escalated { squad, notice } if *squad == self.squad => {
                self.alerts.push(Alert::Escalated { notice: notice.clone() });
            }
            Event::RequestChanged { squad, request } if *squad == self.squad => {
                match self.requests.iter_mut().find(|r| r.id == request.id) {
                    Some(kept) => *kept = request.clone(),
                    None => self.requests.push(request.clone()),
                }
                self.revision += 1;
            }
            Event::StopsChanged { squad, stops } if *squad == self.squad => {
                self.stops = stops.clone();
                self.revision += 1;
            }
            Event::DecidedChanged { squad, decided } if *squad == self.squad => {
                self.decided = decided.clone();
                self.revision += 1;
            }
            // A request's milestone, told once by the daemon in its conversation: a notice too.
            Event::RequestNews { squad, request, title, session, member, line, .. } if *squad == self.squad => {
                self.alerts.push(Alert::Request { request: *request, title: title.clone(), session: *session, member: member.clone(), line: line.clone() });
            }
            Event::DeploysChanged { squad, deploys } if *squad == self.squad => {
                self.deploys = deploys.clone();
                self.revision += 1;
            }
            // Told once by the daemon, in the conversations too: a notice of its own.
            Event::Deployed { squad, deploy, line } if *squad == self.squad => {
                self.alerts.push(Alert::Live { deploy: deploy.id, project: deploy.project.clone(), live: deploy.source.is_live(), line: line.clone() });
            }
            Event::RestingChanged { squad, resting } if *squad == self.squad => {
                self.resting = resting.clone();
                self.revision += 1;
            }
            Event::SubagentsAtOnceChanged { squad, at_once } if *squad == self.squad => {
                self.subagents_at_once = *at_once;
                self.revision += 1;
            }
            Event::ModelChoiceChanged { squad, choice } if *squad == self.squad => {
                self.model_choice = *choice;
                self.revision += 1;
            }
            Event::ParallelChanged { squad, parallel } if *squad == self.squad => {
                self.parallel = *parallel;
                self.revision += 1;
            }
            Event::PacingChanged { squad, pacing } if *squad == self.squad => {
                self.pacing = pacing.clone();
                self.revision += 1;
            }
            Event::DesignReviewerChanged { squad, reviewer } if *squad == self.squad => {
                self.design_reviewer = *reviewer;
                self.revision += 1;
            }
            Event::SignalsChanged { squad, signals } if *squad == self.squad => {
                self.signals = signals.clone();
                self.revision += 1;
            }
            Event::PutAwayChanged { squad, list } if *squad == self.squad => {
                self.put_away = list.clone();
                self.revision += 1;
            }
            Event::RoutinesChanged { squad, routines } if *squad == self.squad => self.routines = routines.clone(),
            Event::Logins { logins } => self.logins = logins.clone(),
            Event::Autopilot { status } => self.autopilot = status.clone(),
            Event::SquadSecrets { secrets } => self.squad_secrets = secrets.clone(),
            Event::LoginInsights { insights } => self.login_insights = Some(insights.clone()),
            Event::BrowserProfiles { profiles } => self.browser_profiles = profiles.clone(),
            Event::ProjectsChanged { squad, projects, hq } if *squad == self.squad => {
                self.hq = hq.clone();
                // The one just added, said under the box.
                if let Some(new) = projects.iter().find(|p| !self.projects.contains(p)) {
                    self.flash = Some(t!("header.project_added", name = equipe_core::board::project_name(new)));
                }
                self.projects = projects.clone();
                self.order_projects();
            }
            // A side chat's: its own words, and what it used counted as its member's.
            Event::SideChatOpened { squad, side, search, .. } if squad.as_ref().is_none_or(|s| *s == self.squad) => {
                if let Some(chat) = self.side_chats.get_mut(side) {
                    chat.search = Some(*search);
                    chat.gone = false;
                }
            }
            Event::SideChat { side, session, event: inner, .. } => {
                if let Some(chat) = self.side_chats.get_mut(side) {
                    chat.on_event(inner);
                }
                if let Event::TurnEnded { usage: Some(u), .. } = &**inner {
                    let member = self.lanes.iter().find(|l| l.session == *session).map_or(*session, |l| l.of);
                    let spent = self.spent.entry(member).or_default();
                    spent.tokens += u.total();
                    spent.seen.0 += u.total();
                    spent.seen.1 += u.cache_tokens.unwrap_or(0);
                }
            }
            Event::SideChatClosed { side, .. } => {
                if let Some(chat) = self.side_chats.get_mut(side) {
                    chat.gone = true;
                    chat.working = false;
                }
            }
            Event::TurnEnded { session, usage: Some(u), .. } if !self.lanes.iter().any(|l| l.session == *session) => {
                let spent = self.spent.entry(self.member_of(*session)).or_default();
                spent.tokens += u.total();
                spent.seen.0 += u.total();
                spent.seen.1 += u.cache_tokens.unwrap_or(0);
                if let (Some(used), Some(window)) = (u.context_tokens, u.context_window) {
                    spent.context = Some((used, window));
                }
            }
            _ => {}
        }
        // The conversation first: what the selected one shows decides redraws.
        if let Some(id) = event.session() {
            if let Event::SessionStarted { squad, member, project, .. } = &event {
                let ours = squad.as_ref().is_none_or(|s| *s == self.squad);
                if ours && !self.convos.contains_key(&id) {
                    let convo = Convo::new(project.clone(), member.as_ref().is_some_and(|m| m.role == "pm"));
                    self.convos.insert(id, convo);
                }
            }
            // The conversation on screen: the selected member's — or its lane,
            // the PM's conversation beside its work, whose events are not the
            // member's session's (a steer said to it showed nothing).
            let viewed = self.selected == Some(id) || self.viewed() == Some(id);
            if let Some(convo) = self.convos.get_mut(&id)
                && convo.on_event(&event, Instant::now(), now)
                && viewed
            {
                self.revision += 1;
            }
            // A summary beginning, done or failed in the conversation on
            // screen is said to VoiceOver, once (the seconds never are).
            if viewed {
                match &event {
                    Event::Compacting { trigger, .. } => self.voice.push(Say::Started(id, *trigger == equipe_core::protocol::CompactTrigger::Manual)),
                    Event::Compacted { .. } => self.voice.push(Say::Done),
                    Event::CompactFailed { .. } => self.voice.push(Say::Failed),
                    _ => {}
                }
            }
            // An answer: the shell tells it if it is to what the person last wrote.
            if let Event::TurnEnded { outcome: TurnOutcome::Completed | TurnOutcome::Incomplete, .. } = &event
                && let Some(line) = self.convos.get(&id).and_then(|c| crate::notify::reply_line(c.transcript.entries()))
                && let Some(member) = self.members.iter().find(|m| m.session == self.member_of(id))
            {
                self.alerts.push(Alert::Reply { session: id, member: member.name.clone(), line });
            }
        }
        self.on_member_event(event);
        self.keep_selection();
    }

    fn on_member_event(&mut self, event: Event) {
        // A member starting or leaving may be a move to the other engine.
        let comes_or_goes = matches!(event, Event::SessionStarted { .. } | Event::SessionClosed { .. });
        match event {
            Event::TicketChanged { ticket, .. } => self.on_ticket(&ticket),
            Event::TicketHistory { squad, ticket, entries } if squad == self.squad => {
                // The ticket itself comes before its record: still not here, it is not on the board.
                if !self.tickets.iter().any(|t| t.id == ticket) {
                    self.absent.insert(ticket);
                }
                if self.histories.get(&ticket) != Some(&entries) {
                    self.histories.insert(ticket, entries);
                    self.board_rev += 1;
                }
            }
            Event::CodeReviewed { squad, review } if squad == self.squad => {
                self.reviews.insert(review.ticket, review);
                self.board_rev += 1;
            }
            Event::ApprovalRequested { squad, approval } => {
                if squad == self.squad && !self.approvals.has(approval.id) {
                    self.alerts.push(Alert::Approval { approval: approval.clone(), squad });
                    self.approvals.push(approval);
                }
            }
            Event::ApprovalResolved { approval, .. } => self.approvals.resolve(approval),
            Event::QuestionsAsked { squad, questions } if squad == self.squad => {
                if self.asked.get(questions.id).is_none() {
                    let session = self.members.iter().find(|m| m.name == questions.member).map_or(questions.session, |m| m.session);
                    self.alerts.push(Alert::Decision { session, member: questions.member.clone(), count: questions.questions.len() });
                }
                self.asked.push(questions);
            }
            Event::QuestionsClosed { squad, id, .. } if squad == self.squad => {
                self.asked.close(id);
            }
            // A change to the team waits for the person: announced as a decision is.
            Event::TeamChangeProposed { squad, change } if squad == self.squad => {
                let session = self.members.iter().find(|m| m.name == change.by).map_or(change.session, |m| m.session);
                let member = change.by.clone();
                if self.team.push(change) {
                    self.alerts.push(Alert::Decision { session, member, count: 1 });
                }
            }
            Event::TeamChangeClosed { squad, id, .. } if squad == self.squad => self.team.close(id),
            // A routine proposed waits for the person: announced as a decision is.
            Event::RoutineProposed { squad, proposal } if squad == self.squad => {
                let session = self.members.iter().find(|m| m.name == proposal.by).map_or(proposal.session, |m| m.session);
                let member = proposal.by.clone();
                if self.routine_asks.push(proposal) {
                    self.alerts.push(Alert::Decision { session, member, count: 1 });
                }
            }
            Event::RoutineProposalClosed { squad, id, .. } if squad == self.squad => self.routine_asks.close(id),
            // Work to confirm: announced as a decision is — unless the person's own words raised it.
            Event::AcceptProposed { squad, proposal } if squad == self.squad => {
                let (session, member, words) = (proposal.session, proposal.by.clone(), proposal.from_words());
                if self.accepts.push(proposal) && !words {
                    self.alerts.push(Alert::Decision { session, member, count: 1 });
                }
            }
            Event::AcceptClosed { squad, id, .. } if squad == self.squad => self.accepts.close(id),
            Event::WordsLive { squad, live } if squad == self.squad => self.words.live(live),
            // Its card goes; its line shows under the composer — never inside a member's reply.
            Event::WordsClosed { squad, id, text, .. } if squad == self.squad => {
                self.words.close(id);
                if !text.is_empty() {
                    self.flash = Some(text);
                }
            }
            Event::WordsAllChanged { squad, on } if squad == self.squad => self.words.all = on,
            Event::AutoPutAwayChanged { squad, on } if squad == self.squad => {
                self.auto_put_away = on;
                self.revision += 1;
            }
            Event::ConversationPinned { session, pinned } => {
                if let Some(lane) = self.lanes.iter_mut().find(|l| l.session == session) {
                    lane.pinned = pinned;
                    lane.pinned_at = if pinned { self.unix.max(1) } else { 0 };
                    self.revision += 1;
                }
            }
            Event::WordsLog { squad, entries } if squad == self.squad => self.words.got_log(entries),
            Event::ModeChanged { squad, member, mode } if squad == self.squad => match member {
                None => self.mode = mode.unwrap_or_default(),
                Some(name) => {
                    if let Some(session) = self.members.iter().find(|m| m.name == name).map(|m| m.session) {
                        match mode {
                            Some(mode) => self.member_modes.insert(session, mode),
                            None => self.member_modes.remove(&session),
                        };
                    }
                }
            },
            Event::Allowed { squad, rules } if squad == self.squad => self.allowed = rules,
            Event::Desktop { desktop } => {
                self.desktop_stopped = desktop.stopped;
                self.desktop = desktop;
            }
            Event::DesktopReady { ready } => self.desktop_ready = Some(ready),
            Event::LaneOpened { session, of, project, kept } => self.open_lane(session, of, project, kept),
            // A ticket run: listed under its member, never as one of its own.
            Event::RunOpened { session, of, ticket, .. } => {
                self.members.retain(|m| m.session != session);
                if !self.runs.iter().any(|r| r.session == session) {
                    self.runs.push(Run { session, of, ticket, presence: Presence::Ready, verb: Verb::Thinking, failed: false });
                }
                self.revision += 1;
            }
            // Its ticket put down: it goes from under its member. What was said
            // in it stays while this window is open.
            Event::SessionClosed { session } if self.runs.iter().any(|r| r.session == session) => {
                self.runs.retain(|r| r.session != session);
                if let Some(ticket) = self.opened.filter(|t| !self.runs.iter().any(|r| r.ticket == *t))
                    && let Some(convo) = self.convos.get_mut(&session)
                    && convo.has_work_on(ticket)
                {
                    convo.showing = Some(ticket);
                }
                self.revision += 1;
            }
            // Taken up again: its name and what was said, as it was left.
            Event::ConversationBack { session, title, lines, lines_at } => {
                if let Some(lane) = self.lanes.iter_mut().find(|l| l.session == session) {
                    lane.title = title;
                }
                if let Some(convo) = self.convos.get_mut(&session) {
                    convo.transcript = equipe_core::protocol::Transcript::with_times(lines, lines_at);
                }
                self.revision += 1;
            }
            // A title from the daemon: one the person gave (here, on another screen,
            // on the phone) always shows; a topic equipe made up only fills a
            // conversation still without a name.
            Event::ConversationTitle { session, title, named } => {
                if let Some(lane) = self.lanes.iter_mut().find(|lane| lane.session == session)
                    && (named || lane.title.is_none())
                {
                    lane.title = Some(title);
                    self.revision += 1;
                }
            }
            // The screen that asked puts its old name back (`views::rename`).
            Event::ConversationRenameRefused { .. } => {}
            Event::LaneMoved { session, project } => {
                if let Some(lane) = self.lanes.iter_mut().find(|l| l.session == session) {
                    lane.project = project;
                    self.revision += 1;
                }
            }
            // Taken back, or sent at once: the member's count follows its conversation's.
            Event::MemoWithdrawn { session, .. } | Event::QueueSent { session, .. } => {
                let memos = self.convos.get(&session).map(|c| c.queue.memo_count());
                if let (Some(member), Some(memos)) = (self.members.iter_mut().find(|m| m.session == session), memos) {
                    member.memos = memos;
                }
            }
            Event::SessionClosed { session } if self.lanes.iter().any(|l| l.session == session) => self.fold_lane(session),
            // The squad's, or a member's start that failed before it began (no
            // engine, none installed): with no conversation to show it in, it
            // would be lost, and the person would see nothing happen.
            Event::Error { session, message, .. }
                if session.is_none_or(|id| !self.convos.contains_key(&id) && !self.members.iter().any(|m| m.session == id)) =>
            {
                self.problem = Some(message);
                self.squad_errors += 1;
                self.board_rev += 1;
            }
            Event::SessionStarted { session, member, model, squad, engine, .. } => {
                if squad.is_some_and(|s| s != self.squad) || self.members.iter().any(|m| m.session == session) || self.runs.iter().any(|r| r.session == session) {
                    return;
                }
                let (name, role) = member.map_or(("session".to_owned(), String::new()), |m| (m.name, m.role));
                self.members.push(Member {
                    session,
                    name,
                    role,
                    presence: Presence::Ready,
                    verb: Verb::Thinking,
                    ticket: None,
                    memos: 0,
                    context: None,
                    model,
                    asked: None,
                    engine: Some(engine),
                    estimate: None,
                    target: None,
                    last_seen: self.unix,
                    failed: false,
                });
            }
            other => {
                let Some(id) = other.session() else { return };
                let unix = self.unix;
                if matches!(other, Event::UserMessage { .. }) {
                    self.said_at.insert(id, unix);
                }
                if let Some(run) = self.runs.iter_mut().find(|r| r.session == id) {
                    match other {
                        Event::UserMessage { .. } | Event::WorkStarted { .. } => (run.presence, run.verb, run.failed) = (Presence::Working, Verb::Thinking, false),
                        Event::ToolUse { tool, .. } => (run.presence, run.verb) = (Presence::Working, Verb::of_tool(&tool)),
                        Event::TextDelta { .. } => (run.presence, run.verb) = (Presence::Working, Verb::Writing),
                        Event::TurnEnded { outcome, .. } => (run.presence, run.failed) = (Presence::Ready, outcome == TurnOutcome::Failed),
                        _ => {}
                    }
                    return;
                }
                if let Some(lane) = self.lanes.iter_mut().find(|l| l.session == id) {
                    if matches!(other, Event::UserMessage { .. } | Event::TurnEnded { .. }) {
                        lane.active = unix;
                    }
                    match other {
                        Event::UserMessage { .. } => (lane.presence, lane.verb) = (Presence::Working, Verb::Thinking),
                        Event::ToolUse { tool, .. } => (lane.presence, lane.verb) = (Presence::Working, Verb::of_tool(&tool)),
                        Event::TextDelta { .. } => (lane.presence, lane.verb) = (Presence::Working, Verb::Writing),
                        Event::TurnEnded { .. } => lane.presence = Presence::Ready,
                        _ => {}
                    }
                    return;
                }
                let unix = self.unix;
                let Some(member) = self.members.iter_mut().find(|m| m.session == id) else { return };
                if !matches!(other, Event::Output { .. }) {
                    member.last_seen = unix;
                }
                match other {
                    Event::UserMessage { .. } => {
                        member.presence = Presence::Working;
                        member.verb = Verb::Thinking;
                        member.memos = 0;
                        member.failed = false;
                    }
                    Event::Estimated { estimate, .. } => member.estimate = estimate,
                    Event::Error { .. } => member.failed = true,
                    Event::MessageQueued { .. } => member.memos += 1,
                    Event::WorkStarted { ticket, .. } => {
                        member.failed = false;
                        member.ticket = Some(ticket);
                        member.presence = Presence::Working;
                        member.verb = Verb::Thinking;
                    }
                    Event::WorkEnded { .. } => member.ticket = None,
                    Event::ToolUse { tool, target, .. } => {
                        member.presence = Presence::Working;
                        member.verb = Verb::of_tool(&tool);
                        member.target = target;
                    }
                    Event::TextDelta { .. } => {
                        member.presence = Presence::Working;
                        member.verb = Verb::Writing;
                    }
                    Event::ModelKnown { model, asked, .. } => {
                        // What it is set to, kept apart only while it differs.
                        member.asked = asked.filter(|a| *a != model);
                        member.model = Some(model);
                    }
                    Event::TurnEnded { usage, outcome, .. } => {
                        member.failed = outcome == TurnOutcome::Failed;
                        if member.failed {
                            self.alerts.push(Alert::Failed { session: member.session, member: member.name.clone() });
                        }
                        if member.presence == Presence::Working {
                            member.presence = Presence::Ready;
                        }
                        if let Some(u) = usage
                            && let (Some(used), Some(window)) = (u.context_tokens, u.context_window)
                        {
                            member.context = percent((used, window));
                        }
                    }
                    Event::SessionClosed { .. } => member.presence = Presence::Closed,
                    _ => {}
                }
            }
        }
        if comes_or_goes {
            self.retire_moved();
        }
    }

    /// A member's closed session that an open one under the same name carries
    /// on from — what a move to the other engine leaves — leaves the team:
    /// every list shows the member once, as the session that is open. Its
    /// conversation stays, to show above the new one's; whoever looked at
    /// it looks at the new one.
    fn retire_moved(&mut self) {
        let gone: Vec<(SessionId, SessionId)> = self
            .members
            .iter()
            .filter(|m| self.moved_on(m))
            .filter_map(|m| Some((m.session, self.members.iter().find(|o| o.name == m.name && self.status(o) != Status::Closed)?.session)))
            .collect();
        for (old, heir) in gone {
            // The member keeps its place in the team: the open session takes the closed one's.
            if let (Some(at), Some(from)) = (self.members.iter().position(|m| m.session == old), self.members.iter().position(|m| m.session == heir)) {
                self.members.swap(at, from);
            }
            self.members.retain(|m| m.session != old);
            if self.selected == Some(old) {
                self.selected = Some(heir);
            }
            self.revision += 1;
        }
    }

    /// A session just started turns out to be a lane: it leaves the list.
    fn open_lane(&mut self, session: SessionId, of: SessionId, project: Option<String>, kept: bool) {
        let Some(at) = self.members.iter().position(|m| m.session == session) else { return };
        let lane = self.members.remove(at);
        let main = self.convos.get(&of).cloned();
        if let Some(convo) = self.convos.get_mut(&session) {
            match &main {
                // A conversation the person opened starts empty; one beside
                // the work picks up where the member's left off.
                Some(main) if !kept => convo.open_lane(main),
                _ => convo.lane = true,
            }
        }
        self.lanes.push(Lane { session, of, project, presence: lane.presence, verb: lane.verb, kept, title: None, active: self.unix, pinned: false, pinned_at: 0 });
        // The new conversation this window started: made now, and open.
        if self.draft_talk.as_ref().is_some_and(|(draft, _)| *draft == session) {
            self.draft_talk = None;
        }
        self.revision += 1;
    }

    /// A lane goes back into its member: what was said there stays, in the
    /// member's conversation about that project.
    fn fold_lane(&mut self, session: SessionId) {
        let Some(at) = self.lanes.iter().position(|l| l.session == session) else { return };
        let lane = self.lanes.remove(at);
        // A conversation put away goes, lines and all; the PM is shown instead.
        if lane.kept {
            self.convos.remove(&session);
            if self.talk == Some(session) {
                self.talk = None;
            }
            self.revision += 1;
            return;
        }
        if let Some(convo) = self.convos.remove(&session)
            && let Some(main) = self.convos.get_mut(&lane.of)
        {
            main.take_back(lane.project, &convo);
        }
        self.revision += 1;
    }

    fn on_ticket(&mut self, ticket: &Ticket) {
        self.absent.remove(&ticket.id);
        let was = self.tickets.iter().find(|t| t.id == ticket.id).map(|t| t.status);
        // Past its design QA: ready for the person now, as if just handed in.
        let qa_passed = ticket.ready_for_review() && self.tickets.iter().any(|t| t.id == ticket.id && t.in_design_qa());
        if let Some(alert) = self.tickets.iter().find(|t| t.id == ticket.id).and_then(|old| crate::notify::merge_alert(old, ticket, self.ticket_project_name(ticket))) {
            self.alerts.push(alert);
        }
        // Work back in hand: its review was of what came before.
        if !matches!(ticket.status, TicketStatus::Review | TicketStatus::Done) {
            self.reviews.remove(&ticket.id);
        }
        if was != Some(ticket.status) {
            self.since.insert(ticket.id, self.unix);
            if was.is_some() {
                self.news.insert(ticket.id);
            }
        }
        // What the person acted on came back changed: its look is news again.
        if self.acted.get(&ticket.id).is_some_and(|look| *look != look_of(ticket)) {
            self.acted.remove(&ticket.id);
        }
        if was.is_some() && (was != Some(ticket.status) || qa_passed) {
            match ticket.status {
                // A designer checks it first: the person hears once that passes.
                TicketStatus::Review if ticket.in_design_qa() => {}
                TicketStatus::Review => {
                    self.flash = Some(t!("state.review_flash", id = ticket.id));
                    self.alerts.push(Alert::Review { ticket: ticket.id, title: ticket.title.clone(), by: ticket.assignee.clone().or(ticket.owner.clone()), project: self.ticket_project_name(ticket) });
                }
                TicketStatus::Waiting => {
                    // Its card is in the conversation on screen: no need to say it twice.
                    let by = ticket.assignee.clone().or(ticket.owner.clone());
                    let here = self.selected_member().is_some_and(|m| by.as_deref() == Some(m.name.as_str()));
                    if !here {
                        let name = by.clone().unwrap_or_default();
                        self.flash = Some(t!("state.waiting_flash", id = ticket.id, name = name, count = ticket.asks().len().max(1)));
                    }
                    self.alerts.push(Alert::Waiting { ticket: ticket.id, by });
                }
                _ => {}
            }
        }
        // A card asking the person, answered here or elsewhere: it shows so.
        let asked = was == Some(TicketStatus::Waiting) || ticket.status == TicketStatus::Waiting;
        let answered = crate::yourturn::on_ticket(&mut self.answers, was, ticket, self.unix);
        if asked || answered {
            self.revision += 1;
        }
        match self.tickets.iter_mut().find(|t| t.id == ticket.id) {
            Some(slot) if slot == ticket => {}
            Some(slot) => {
                *slot = ticket.clone();
                self.board_rev += 1;
            }
            None => {
                self.tickets.push(ticket.clone());
                self.board_rev += 1;
            }
        }
    }

    /// The person sent a card's answers from here: it says so until the
    /// daemon moves the ticket.
    pub fn answer_sent(&mut self, id: TicketId, text: String) {
        crate::yourturn::sent(&mut self.answers, id, text, self.unix);
        self.revision += 1;
    }

    /// The subagents under each member, which the sidebar lists.
    fn subagents_hint(&self) -> Vec<(SessionId, Vec<crate::convo::Sub>)> {
        self.members
            .iter()
            .map(|m| (m.session, self.subagents_of(m.session).into_iter().map(|(_, s)| s.clone()).collect::<Vec<_>>()))
            .filter(|(_, subs)| !subs.is_empty())
            .collect()
    }

    /// What the cards above the composer show, for change detection.
    fn card_hint(&self) -> CardHint {
        (
            self.approvals.ids().into_iter().chain(self.asked.ids()).chain(self.team.ids()).chain(self.routine_asks.ids()).chain(self.accepts.ids()).collect(),
            self.for_you_here().iter().map(|t| (t.id, t.status, t.note.clone())).collect(),
            self.flash.clone(),
        )
    }

    /// What the sidebar derives from tickets and approvals, for change detection.
    fn ticket_hint(&self) -> (usize, Vec<Status>, u64) {
        (self.needs_you_count(), self.members.iter().map(|m| self.status(m)).collect(), self.board_rev)
    }

    /// One of the daemon's browser events (the panel's, told here too): a
    /// member's page that starts waiting for the person, or a browser its
    /// member hands them, goes into Needs you and is announced; one that passed,
    /// or a browser handed back, leaves.
    pub fn on_browser(&mut self, event: &Event) -> bool {
        let before = self.browser_waits.clone();
        match event {
            Event::BrowserTabs { squad, lane, session, member, pages, agent_page, .. } => {
                if lane.is_empty() || squad.as_deref().is_some_and(|s| s != self.squad) {
                    return false;
                }
                if pages.is_empty() {
                    self.browser_tabs.remove(lane);
                } else {
                    self.browser_tabs.insert(lane.clone(), LaneTabs { session: *session, member: member.clone(), pages: pages.clone(), agent_page: *agent_page });
                }
                // Handed over by its member: that says what waits, below.
                if !self.browser_asked.contains_key(lane) {
                    let waiting = pages.iter().filter(|p| p.check.is_some()).min_by_key(|p| Some(p.id) != *agent_page);
                    let kept = waiting.and_then(|p| self.browser_waits.iter().find(|w| w.lane == *lane && w.page == p.id).cloned());
                    self.browser_waits.retain(|w| w.lane != *lane);
                    if let Some(page) = waiting {
                        let name = self.lane_member(lane);
                        let site = crate::browse::site(&page.url).unwrap_or_default();
                        let wait = BrowserWait { page: page.id, lane: lane.clone(), session: *session, member: name, site, check: page.check, why: None };
                        // A sign-in another member's page waits on already: announced once, for the site.
                        let told = page.check == Some(HumanCheck::SignIn) && self.browser_waits.iter().any(|w| w.lane != *lane && w.check == Some(HumanCheck::SignIn) && w.site == wait.site);
                        if kept.is_none() && !told {
                            self.alerts.push(Alert::Browser { page: wait.page, session: wait.session, member: wait.member.clone(), site: wait.site.clone(), check: wait.check, why: None });
                        }
                        self.browser_waits.push(wait);
                    }
                }
            }
            // A member hands the person its browser, saying what for.
            Event::BrowserControl { squad, lane, by: Some(_), why: Some(why), .. } if squad.as_deref().is_none_or(|s| s == self.squad) && !lane.is_empty() => {
                self.browser_asked.insert(lane.clone(), why.clone());
            }
            // Handed back to its member: not the person's to do any more.
            Event::BrowserControl { squad, lane, by: None, .. } if squad.as_deref().is_none_or(|s| s == self.squad) => {
                self.browser_asked.remove(lane);
                self.browser_waits.retain(|w| w.lane != *lane);
            }
            _ => {}
        }
        self.settle_handed();
        before != self.browser_waits
    }

    /// The browsers handed to the person whose tabs are known: in Needs you, on
    /// the tab its member works in, announced the first time.
    fn settle_handed(&mut self) {
        let mut asked: Vec<(String, String)> = self.browser_asked.iter().map(|(l, w)| (l.clone(), w.clone())).collect();
        asked.sort();
        for (lane, why) in asked {
            let Some(tabs) = self.browser_tabs.get(&lane) else { continue };
            let Some(page) = tabs.agent_page.and_then(|a| tabs.pages.iter().find(|p| p.id == a)).or(tabs.pages.last()).cloned() else { continue };
            let session = tabs.session;
            let site = crate::browse::site(&page.url).unwrap_or_default();
            let had = self.browser_waits.iter().any(|w| w.lane == lane && w.why.is_some());
            let member = self.lane_member(&lane);
            self.browser_waits.retain(|w| w.lane != lane);
            let wait = BrowserWait { page: page.id, lane, session, member, site, check: page.check, why: Some(why.clone()) };
            if !had {
                self.alerts.push(Alert::Browser { page: wait.page, session: wait.session, member: wait.member.clone(), site: wait.site.clone(), check: wait.check, why: Some(why) });
            }
            self.browser_waits.push(wait);
        }
    }

    /// Whether `wait` is the first of the waits for a sign-in to its site (or
    /// isn't a sign-in): the others wait on the same sign-in, shown with it.
    pub fn first_for_site(&self, wait: &BrowserWait) -> bool {
        if wait.check != Some(HumanCheck::SignIn) || wait.site.is_empty() {
            return true;
        }
        self.browser_waits.iter().find(|w| w.check == Some(HumanCheck::SignIn) && w.site == wait.site).is_none_or(|first| first.page == wait.page)
    }

    /// How many members wait on the sign-in `wait` is for, itself among them.
    pub fn waiting_for_site(&self, wait: &BrowserWait) -> usize {
        if wait.check != Some(HumanCheck::SignIn) {
            return 1;
        }
        self.browser_waits.iter().filter(|w| w.check == Some(HumanCheck::SignIn) && w.site == wait.site).count()
    }

    /// Whose a member's browser is, by name: its conversation's member, else
    /// the host's label (`pm (site)`), else the lane's key.
    fn lane_member(&self, lane: &str) -> String {
        let tabs = self.browser_tabs.get(lane);
        tabs.and_then(|t| t.session)
            .and_then(|s| self.members.iter().find(|m| m.session == s).or_else(|| self.lanes.iter().find(|l| l.session == s).and_then(|l| self.members.iter().find(|m| m.session == l.of))))
            .map(|m| m.name.clone())
            .or_else(|| tabs.and_then(|t| t.member.as_deref()).map(|m| m.split_once(" (").map_or(m, |(n, _)| n).to_owned()))
            .unwrap_or_else(|| {
                let key = lane.rsplit('/').next().unwrap_or(lane);
                key.split_once('@').map_or(key, |(n, _)| n).to_owned()
            })
    }

    /// What VoiceOver is to be told, once.
    pub fn take_voice(&mut self) -> Vec<Say> {
        std::mem::take(&mut self.voice)
    }

    pub fn take_alerts(&mut self) -> Vec<Alert> {
        std::mem::take(&mut self.alerts)
    }

    pub fn take_flash(&mut self) -> Option<String> {
        self.flash.take()
    }

    /// Connected to the daemon, and told how things stand.
    pub fn attached(&self) -> bool {
        matches!(self.conn, Conn::Connected { .. })
    }

    pub fn take_problem(&mut self) -> Option<String> {
        self.problem.take()
    }

    /// The project a ticket is about: its own; for code, else the squad's first.
    /// A task or action with none is the squad's own, not a project's.
    pub fn ticket_project(&self, ticket: &Ticket) -> Option<PathBuf> {
        if ticket.kind.in_home() {
            return ticket.project.clone();
        }
        ticket.project.clone().or_else(|| self.projects.first().cloned())
    }

    /// The plan a ticket was cut from, or reviews, on the daemon's machine:
    /// its path in the ticket's project, or one of its own in the squad's folder.
    pub fn ticket_plan(&self, ticket: &Ticket) -> Option<PathBuf> {
        let plan = Path::new(ticket.plan.as_deref().map(str::trim).filter(|p| !p.is_empty())?);
        if plan.is_absolute() {
            return Some(plan.to_owned());
        }
        self.ticket_project(ticket).map(|project| project.join(plan))
    }

    pub fn ticket_project_name(&self, ticket: &Ticket) -> Option<String> {
        self.ticket_project(ticket).map(|p| equipe_core::board::project_name(&p))
    }

    /// Everything waiting for the person, in one list, by section: requests
    /// for permission, tickets put down for them, work handed in, proposals,
    /// work accepted but not on main. The one definition the sidebar's count,
    /// Needs you and notifications all read. Whatever project is in focus, it
    /// holds every project's and the PM desk's (a task in the squad's own
    /// folder has no project): what waits on the person never hides behind a
    /// focus. Tickets leave once the person acted on them.
    pub fn needs_you(&self) -> Vec<(Section, Need)> {
        let mut out: Vec<(Section, Need)> = self.approvals.open_items().map(|a| (Section::Permission, Need::Permission(a.id))).collect();
        out.extend(self.questions_waiting().into_iter().map(|(s, _)| (Section::Decide, Need::Questions(s.id))));
        out.extend(self.team.open().map(|c| (Section::Decide, Need::Team(c.id))));
        out.extend(self.routine_asks.open().map(|r| (Section::Decide, Need::Routine(r.id))));
        out.extend(self.accepts.open().map(|c| (Section::Decide, Need::Accept(c.id))));
        // A secret a member waits for: theirs to type.
        out.extend(self.secret_asks.iter().map(|a| (Section::Waiting, Need::Secret(a.id))));
        // A page that waits for the person's own hand: their turn, first —
        // one row per site a sign-in waits on, however many members wait.
        out.extend(self.browser_waits.iter().filter(|w| self.first_for_site(w)).map(|w| (Section::Waiting, Need::Browser(w.page))));
        // A login they just signed in with, to keep if they like.
        out.extend(self.login_offers.iter().map(|o| (Section::Waiting, Need::LoginOffer(o.id))));
        // A sign-in that waits for them — or ran out, with a new link a tap away.
        out.extend(self.cli_sign_ins.iter().filter(|c| c.phase != equipe_core::protocol::cli_signin::Phase::SignedIn).map(|c| (Section::Waiting, Need::SignIn(c.id))));
        for section in &Section::TICKETS {
            let mut tickets: Vec<&Ticket> = self.tickets.iter().filter(|t| self.section_of(t) == Some(*section) && !self.is_acted(t)).collect();
            let since = |t: &Ticket| self.since.get(&t.id).copied().unwrap_or(0);
            match section {
                // What it unblocks first, then the longest waiting.
                Section::Review => tickets.sort_by_key(|t| (std::cmp::Reverse(self.unblocks(t.id).len()), since(t), t.id)),
                _ => tickets.sort_by_key(|t| (since(t), t.id)),
            }
            out.extend(tickets.into_iter().map(|t| (*section, Need::Ticket(t.id))));
        }
        // A design handed in or accepted, to look at: light, under the review it may belong to.
        out.extend(self.design_news.iter().filter(|d| !self.design_seen.contains(&d.ticket)).map(|d| (Section::Review, Need::Design(d.ticket))));
        out
    }

    /// The designs to look at: handed in or accepted lately, not looked at,
    /// and of a ticket the board still has.
    pub fn new_designs(&self) -> impl Iterator<Item = &crate::designs::News> {
        self.design_news.iter().filter(|d| !self.design_seen.contains(&d.ticket) && self.in_focus_ticket(d.ticket))
    }

    /// Whether the project in focus is the one ticket `id` is in (all, with none in focus).
    fn in_focus_ticket(&self, id: TicketId) -> bool {
        self.focus.is_none() || self.tickets.iter().find(|t| t.id == id).is_none_or(|t| self.in_focus(t))
    }

    /// What `need` waits on, for [`equipe_core::importance`] to score: the
    /// tickets it is about, how long it has waited, and which members are
    /// parked on it.
    fn waiter_of(&self, section: Section, need: Need) -> Waiter {
        let ticket_of_member = |name: &str| self.members.iter().find(|m| m.name == name).and_then(|m| m.ticket);
        let mut w = Waiter::new(WaitKind::Other);
        match need {
            // A request holds its member's turn: a lane parked on it.
            Need::Permission(id) => {
                w.kind = WaitKind::Permission;
                w.idle_members = 1;
                w.tickets = self.approvals.open_items().find(|a| a.id == id).and_then(|a| a.ticket).into_iter().collect();
            }
            // Questions don't hold the member up: it goes on without the answer.
            Need::Questions(id) => {
                w.kind = WaitKind::Decision;
                if let Some(set) = self.asked.open().find(|s| s.id == id) {
                    w.tickets = set.ticket.into_iter().collect();
                    w.since = set.asked_at;
                }
            }
            Need::Team(id) => {
                w.kind = WaitKind::Decision;
                if let Some(c) = self.team.open().find(|c| c.id == id) {
                    w.holding = c.unblocks.clone();
                    w.since = c.proposed_at;
                }
            }
            Need::Routine(id) => {
                w.kind = WaitKind::Decision;
                w.since = self.routine_asks.open().find(|r| r.id == id).map_or(0, |r| r.proposed_at);
            }
            Need::Accept(id) => {
                w.kind = WaitKind::Decision;
                if let Some(c) = self.accepts.open().find(|c| c.id == id) {
                    w.tickets = c.tickets.clone();
                    w.since = c.proposed_at;
                }
            }
            Need::Secret(id) => {
                w.kind = WaitKind::SignIn;
                w.idle_members = 1;
                if let Some(a) = self.secret_asks.iter().find(|a| a.id == id) {
                    w.tickets = a.ticket.into_iter().collect();
                    w.since = a.at;
                }
            }
            // A sign-in or check: every member waiting on that site is parked.
            Need::Browser(page) => {
                w.kind = WaitKind::SignIn;
                if let Some(wait) = self.browser_waits.iter().find(|b| b.page == page) {
                    let sign_in = wait.check == Some(HumanCheck::SignIn) && !wait.site.is_empty();
                    let same: Vec<&BrowserWait> = self.browser_waits.iter().filter(|b| if sign_in { b.check == wait.check && b.site == wait.site } else { b.page == page }).collect();
                    w.idle_members = same.len() as u32;
                    w.tickets = same.iter().filter_map(|b| ticket_of_member(&b.member)).collect();
                }
            }
            Need::LoginOffer(_) => {}
            Need::SignIn(id) => {
                w.kind = WaitKind::SignIn;
                if let Some(c) = self.cli_sign_ins.iter().find(|c| c.id == id) {
                    w.tickets = c.ticket.into_iter().collect();
                    w.since = c.at;
                }
            }
            // Nothing waits on a design to be looked at: it ranks by how long it has been there.
            Need::Design(id) => {
                w.since = self.design_news.iter().find(|d| d.ticket == id).map_or(0, |d| d.at);
            }
            Need::Ticket(id) => {
                w.kind = match section {
                    Section::Stalled => WaitKind::Stalled,
                    Section::Review => WaitKind::Review,
                    Section::Proposed => WaitKind::Proposal,
                    Section::NotOnMain => WaitKind::NotOnMain,
                    _ => WaitKind::Ticket,
                };
                w.tickets = vec![id];
                w.since = self.since.get(&id).copied().unwrap_or(0);
                // A stopped run leaves its member with nothing to do on it; accepted work off main holds the merge.
                w.idle_members = u32::from(section == Section::Stalled);
                w.holds_deploy = section == Section::NotOnMain;
            }
        }
        w
    }

    /// Everything waiting for the person in the order of importance: what it
    /// holds up first ([`equipe_core::importance`]), the longest waiting
    /// among equals — each with the impact it was ordered by.
    pub fn needs_ranked(&self) -> Vec<Ranked> {
        let items = self.needs_you();
        let waiters: Vec<Waiter> = items.iter().map(|(s, n)| self.waiter_of(*s, *n)).collect();
        let (impacts, by) = equipe_core::importance::rank(&self.tickets, &waiters);
        by.into_iter().map(|i| Ranked { section: items[i].0, need: items[i].1, impact: impacts[i].clone() }).collect()
    }

    /// Whether something waiting for the person holds up urgent or high work:
    /// the sidebar's count turns to its attention color.
    pub fn needs_pressing(&self) -> bool {
        self.needs_ranked().iter().any(|r| r.impact.is_pressing())
    }

    /// Whether a question set holds work up: it is about a ticket still open.
    pub fn question_blocks(&self, set: &equipe_core::protocol::decide::QuestionSet) -> bool {
        set.ticket.is_some_and(|id| self.tickets.iter().any(|t| t.id == id && !t.status.is_closed()))
    }

    /// Every question set waiting, in the order they are offered away from
    /// any one conversation (Needs you): those that hold work up first, then
    /// the newest; the older ones last.
    pub fn questions_waiting(&self) -> Vec<(&equipe_core::protocol::decide::QuestionSet, crate::decide::Rank)> {
        crate::decide::order(self.asked.open().collect(), None, self.unix, |s| self.question_blocks(s))
    }

    /// The question sets the conversation on screen offers, in order: what
    /// its member asked since the person last spoke there first
    /// ([`crate::decide::order`]). None with no member on screen.
    pub fn questions_here(&self) -> Vec<(&equipe_core::protocol::decide::QuestionSet, crate::decide::Rank)> {
        let Some(member) = self.selected_member() else { return Vec::new() };
        let mut sessions = vec![member.session];
        sessions.extend(self.viewed().filter(|v| *v != member.session));
        let said_at = sessions.iter().filter_map(|s| self.said_at.get(s)).max().copied();
        let here = crate::decide::Here { member: &member.name, sessions, said_at };
        crate::decide::order(self.asked.in_conversation(&member.name, Self::is_pm(member)), Some(&here), self.unix, |s| self.question_blocks(s))
    }

    /// How many things wait for the person.
    pub fn needs_you_count(&self) -> usize {
        self.needs_you().len()
    }

    /// The project each thing waiting for the person is about: its ticket's,
    /// else the conversation it was asked in; None for the squad's own.
    pub fn need_project(&self, need: &Need) -> Option<String> {
        let ticket = |id: TicketId| self.tickets.iter().find(|t| t.id == id).and_then(|t| self.ticket_project_name(t));
        let asked_in = |session: SessionId| self.lanes.iter().find(|l| l.session == session).and_then(|l| l.project.clone());
        let by = |ticket_id: Option<TicketId>, session: SessionId| ticket_id.and_then(ticket).or_else(|| asked_in(session));
        match *need {
            Need::Permission(id) => self.approvals.open_items().find(|a| a.id == id).and_then(|a| by(a.ticket, a.session)),
            Need::Questions(id) => self.asked.open().find(|s| s.id == id).and_then(|s| by(s.ticket, s.session)),
            Need::Accept(id) => self.accepts.open().find(|c| c.id == id).and_then(|c| c.tickets.first().copied()).and_then(ticket),
            Need::Secret(id) => self.secret_asks.iter().find(|a| a.id == id).and_then(|a| by(a.ticket, a.session)),
            Need::SignIn(id) => self.cli_sign_ins.iter().find(|c| c.id == id).and_then(|c| by(c.ticket, c.session)),
            Need::Ticket(id) | Need::Design(id) => ticket(id),
            _ => None,
        }
    }

    /// What waits for the person, counted by project (None: the squad's own):
    /// the counts add up to [`Model::needs_you_count`].
    pub fn needs_by_project(&self) -> std::collections::BTreeMap<Option<String>, usize> {
        let mut out = std::collections::BTreeMap::new();
        for (_, need) in self.needs_you() {
            *out.entry(self.need_project(&need)).or_insert(0) += 1;
        }
        out
    }

    /// Whether a ticket waits for the person, and under which section.
    pub fn section_of(&self, t: &Ticket) -> Option<Section> {
        match t.status {
            TicketStatus::Waiting => Some(Section::Waiting),
            // Its run stopped without a hand-in: only the person brings it back.
            TicketStatus::InProgress if self.run_view(t) == Some(RunView::Stalled) => Some(Section::Stalled),
            // A designer checks its screens first.
            TicketStatus::Review if t.in_design_qa() => None,
            // Where the PM accepts, handed-in work is the PM's: the person sees
            // only what it puts to them, on a card — and code the PM changed
            // itself, which is never its own to accept.
            TicketStatus::Review if self.pm_accepts && !self.pm_coded(t) => None,
            TicketStatus::Review => Some(Section::Review),
            // …and so are members' proposals; the PM's own are for the person,
            // as is an idea of theirs the PM brings back, whoever kept it.
            TicketStatus::Proposed if self.pm_accepts && t.why_now().is_none() && (!self.is_pm_name(&t.created_by) || t.could_not_start()) => None,
            TicketStatus::Proposed => Some(Section::Proposed),
            // A conflict its owner is resolving comes back through the PM.
            TicketStatus::Done if self.pm_accepts && matches!(t.off_main, Some(equipe_core::protocol::OffMain::Conflict { .. })) => None,
            TicketStatus::Done if t.waits_to_merge() => Some(Section::NotOnMain),
            _ => None,
        }
    }

    /// Whether `t` is code the PM changed itself, on a ticket of its own.
    fn pm_coded(&self, t: &Ticket) -> bool {
        t.kind == equipe_core::protocol::TicketKind::Code && t.assignee.as_deref().is_some_and(|a| self.is_pm_name(a))
    }

    /// Whether `name` is the squad's PM (or one of them).
    fn is_pm_name(&self, name: &str) -> bool {
        self.members.iter().any(|m| m.name == name && m.role == equipe_core::roles::PM) || name == equipe_core::roles::PM || name.starts_with("pm-")
    }

    pub fn is_acted(&self, t: &Ticket) -> bool {
        self.acted.get(&t.id).is_some_and(|look| *look == look_of(t))
    }

    /// The person acted on a ticket: out of what waits for them until it changes.
    pub fn act_on(&mut self, id: TicketId) {
        if let Some(t) = self.tickets.iter().find(|t| t.id == id) {
            self.acted.insert(id, look_of(t));
            self.revision += 1;
        }
    }

    /// The person looked at a ticket: no longer news.
    pub fn seen(&mut self, id: TicketId) {
        self.news.remove(&id);
    }

    /// An action taken back: the ticket waits for the person again.
    pub fn unact(&mut self, id: TicketId) {
        if self.acted.remove(&id).is_some() {
            self.revision += 1;
        }
    }

    /// Open tickets that wait for `id`.
    pub fn unblocks(&self, id: TicketId) -> Vec<TicketId> {
        self.tickets.iter().filter(|o| o.depends_on.contains(&id) && !o.status.is_closed()).map(|o| o.id).collect()
    }

    /// The first thing a ticket waits for that is not done yet.
    pub fn blocked_by(&self, t: &Ticket) -> Option<TicketId> {
        if t.status.is_closed() {
            return None;
        }
        t.depends_on.iter().copied().find(|d| self.tickets.iter().find(|o| o.id == *d).is_none_or(|o| o.status != TicketStatus::Done))
    }

    /// The member on a ticket now.
    pub fn member_on(&self, id: TicketId) -> Option<&Member> {
        self.members
            .iter()
            .find(|m| m.ticket == Some(id) && m.presence != Presence::Closed)
            .or_else(|| self.run_on(id).and_then(|r| self.members.iter().find(|m| m.session == r.of)))
    }

    /// How a ticket's run reads now ([`Ticket::run_view`], the one reading
    /// every screen shares): whether its assignee has a turn running on it
    /// is what this screen knows of its members.
    pub fn run_view(&self, t: &Ticket) -> Option<RunView> {
        // A ticket run in a lane of its own: that lane's presence, not its member's own session (idle while the lane works).
        let working = t.assignee.as_ref().map(|_| match self.run_on(t.id) {
            Some(run) => run.presence == Presence::Working,
            None => self.member_on(t.id).is_some_and(|m| m.presence == Presence::Working),
        });
        t.run_view(self.unix, working)
    }

    /// What a ticket's state is called where one ticket is shown: its run's
    /// word when its run needs one (paused, stalled, queued), else
    /// [`state_word`].
    pub fn state_word_of(&self, t: &Ticket) -> &'static str {
        self.run_view(t).and_then(run_word).unwrap_or_else(|| state_word(t))
    }

    /// Why a ticket's run reads as it does, in a line — `None` for one
    /// running as it should, or with no run.
    pub fn run_reason(&self, t: &Ticket) -> Option<String> {
        let who = t.assignee.clone().or_else(|| t.owner.clone()).unwrap_or_default();
        Some(match self.run_view(t)? {
            RunView::Active => return None,
            // It waited on the person (a sign-in, say) past its grace: what for, to do and resume.
            RunView::Stalled if let Some(e) = t.execution.as_ref().filter(|e| e.reason.as_deref() == Some(stall_reason::WAITED_ON_PERSON)) => {
                t!("run.reason_waited_on_person", what = e.waited_for.as_deref().unwrap_or("…"))
            }
            RunView::Stalled => stall_reason_words(t.execution.as_ref().and_then(|e| e.reason.as_deref())).to_owned(),
            // Paused by equipe: why, and when it goes on by itself.
            RunView::Paused if let Some(pause) = t.execution.as_ref().and_then(|e| e.pause.as_ref()) => pause_words(pause, self.unix as i64),
            RunView::Paused if self.member_on(t.id).is_none_or(|m| m.presence != Presence::Working) => t!("run.paused_idle", who = who),
            RunView::Paused => t!("run.paused_lease").to_owned(),
            RunView::Queued => t!("run.queued_for", who = who),
        })
    }

    /// Whether the member on a ticket is in the middle of a turn.
    pub fn is_live(&self, t: &Ticket) -> bool {
        t.status == TicketStatus::InProgress && self.member_on(t.id).is_some_and(|m| m.presence == Presence::Working)
    }

    /// How long, in seconds, the member on a ticket in progress has said nothing
    /// — once past [`QUIET_AFTER`].
    pub fn quiet_for(&self, t: &Ticket) -> Option<u64> {
        if t.status != TicketStatus::InProgress {
            return None;
        }
        // Its lane at work is not quiet, however long its member's own session has been.
        if self.run_on(t.id).is_some_and(|r| r.presence == Presence::Working) {
            return None;
        }
        let member = self.member_on(t.id)?;
        let quiet = self.unix.saturating_sub(member.last_seen);
        (member.last_seen > 0 && quiet >= QUIET_AFTER).then_some(quiet)
    }

    /// Whether the member on a ticket in progress hit an error.
    pub fn failed(&self, t: &Ticket) -> bool {
        t.status == TicketStatus::InProgress && self.member_on(t.id).is_some_and(|m| m.failed)
    }

    /// When the work on a ticket is expected done: the estimate of the member on it.
    pub fn eta(&self, t: &Ticket) -> Option<Eta> {
        if t.status != TicketStatus::InProgress {
            return None;
        }
        let estimate = self.member_on(t.id)?.estimate.as_ref()?;
        Some(Eta { at: estimate.done_at?, guessed: estimate.guessed })
    }

    /// How many tickets were finished since `midnight` (unix seconds, the
    /// local day's start: [`local_midnight`]) — done, not cancelled.
    pub fn done_since(&self, midnight: u64) -> usize {
        self.tickets.iter().filter(|t| t.status == TicketStatus::Done && self.since.get(&t.id).is_some_and(|at| *at >= midnight)).count()
    }

    /// How many tickets were finished today, local time.
    pub fn done_today(&self) -> usize {
        self.done_since(local_midnight(self.unix))
    }

    /// How long a ticket has been where it is, in seconds, when known.
    pub fn in_state_for(&self, t: &Ticket) -> Option<u64> {
        self.since.get(&t.id).filter(|s| **s > 0).map(|s| self.unix.saturating_sub(*s))
    }

    /// Tickets put down for the person or handed in, under the project in focus:
    /// reviews, then waits.
    pub fn for_you_here(&self) -> Vec<&Ticket> {
        let mut out: Vec<&Ticket> = Vec::new();
        for status in [TicketStatus::Review, TicketStatus::Waiting] {
            let mut group: Vec<&Ticket> = self.tickets.iter().filter(|t| t.status == status && !t.in_design_qa() && self.in_focus(t)).collect();
            group.sort_by_key(|t| t.id);
            out.extend(group);
        }
        out
    }

    /// Whether a ticket's work changes a repository and lands by a merge.
    pub fn merges(t: &Ticket) -> bool {
        t.kind == TicketKind::Code && t.branch.is_some()
    }

    pub fn status(&self, member: &Member) -> Status {
        let waiting = self
            .tickets
            .iter()
            .find(|t| t.status == TicketStatus::Waiting && t.owner.as_deref() == Some(member.name.as_str()))
            .map(|t| t.id);
        let asking = self.approvals.first_for(member.session).or_else(|| self.runs_of(member.session).into_iter().find_map(|r| self.approvals.first_for(r.session)));
        let deciding = self.asked.from(&member.name).is_some();
        if member.presence != Presence::Closed && (asking.is_some() || waiting.is_some() || deciding) {
            return Status::NeedsYou(asking.and_then(|a| a.ticket).or(member.ticket).or(waiting));
        }
        match member.presence {
            Presence::Closed => Status::Closed,
            Presence::Working => Status::Working { ticket: member.ticket, verb: member.verb },
            Presence::Ready if self.runs_of(member.session).iter().any(|r| r.presence == Presence::Working) => {
                let run = self.runs_of(member.session).into_iter().find(|r| r.presence == Presence::Working).expect("checked");
                Status::Working { ticket: Some(run.ticket), verb: run.verb }
            }
            Presence::Ready if self.lanes_working(member.session) > 0 => {
                let verb = self.lanes.iter().find(|l| l.of == member.session && l.presence == Presence::Working).map_or(Verb::Working, |l| l.verb);
                Status::Working { ticket: member.ticket, verb }
            }
            Presence::Ready => Status::Ready { ticket: member.ticket, model: member.model.clone() },
        }
    }

    /// Members in list order: the PM first, then whoever needs the person, who
    /// is working, who is resting, and who has left — each in the order they joined.
    pub fn ordered(&self) -> Vec<&Member> {
        let rank = |m: &Member| match self.status(m) {
            Status::Closed => 4,
            _ if m.role == "pm" => 0,
            Status::NeedsYou(_) => 1,
            Status::Working { .. } => 2,
            Status::Ready { .. } => 3,
        };
        let mut list: Vec<&Member> = self.members.iter().collect();
        list.sort_by_key(|m| rank(m));
        list
    }
}

/// When work is expected done (unix seconds), and whether that is equipe's guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eta {
    pub at: u64,
    pub guessed: bool,
}

/// A conversation as it shows: whole (`None`), or a slice of the PM's (see
/// [`Convo::sliced`]).
fn shown_of(convo: &Convo, slice: Option<Option<&str>>) -> crate::convo::Sliced {
    match slice {
        Some(slice) => convo.sliced(slice),
        None => {
            let (blocks, at) = convo.blocks_at();
            crate::convo::Sliced { about: vec![None; blocks.len()], blocks, at }
        }
    }
}

/// The line between a member's conversations where it moved: "Moved from
/// Claude to Codex" — or, the other engine not starting it, "Started again on Claude".
pub fn moved_words(from: Engine, to: Engine) -> String {
    let name = crate::switching::engine_name;
    if from == to { t!("moved.divider_same", engine = name(to)) } else { t!("moved.divider", from = name(from), to = name(to)) }
}

/// What the document panel calls a hand-over packet: "backend — hand-over to Codex".
pub fn packet_name(h: &HandOver) -> String {
    // A name, never a path: nothing in it reads as a folder.
    t!("moved.packet_name", name = h.member, engine = crate::switching::engine_name(h.to)).replace(['/', '\\'], "-")
}

/// Why a member moved, as its engine history says it.
pub fn moved_why(h: &HandOver) -> String {
    use equipe_core::protocol::engines::Why;
    let name = crate::switching::engine_name;
    match h.why {
        Why::Person | Why::Setup => t!("moved.why_person").to_owned(),
        Why::Exhausted => t!("moved.why_out", engine = name(h.from)),
        Why::Return => t!("moved.why_back", engine = name(h.to)),
        Why::Shift | Why::Drain | Why::StepDown => t!("moved.why_pace", engine = name(h.from)),
    }
}

/// One move, as a member's engine history lists it: "Claude → Codex · 14:05
/// · Claude's plan ran out · mid-ticket, T-42 handed over".
pub fn moved_line(h: &HandOver, now: u64) -> String {
    let name = crate::switching::engine_name;
    let place = match h.ticket {
        Some(id) => t!("moved.mid_ticket", id = id),
        None => t!("moved.between").to_owned(),
    };
    t!("moved.line", from = name(h.from), to = name(h.to), when = crate::metrics::moment(u64::try_from(h.at).unwrap_or(0), now), why = moved_why(h), place = place)
}

/// `14:30` in local time.
pub fn local_hm(unix: u64) -> String {
    let Some(tm) = equipe_providers::platform::local_time(unix) else { return format!("{unix}") };
    format!("{:02}:{:02}", tm.hour, tm.minute)
}

/// The start of the local day `unix` falls in (midnight, as the Mac's clock
/// and time zone have it), in unix seconds.
pub fn local_midnight(unix: u64) -> u64 {
    equipe_providers::platform::local_midnight(unix).filter(|midnight| *midnight <= unix).unwrap_or(unix - unix % 86_400)
}

/// What `unix` reads on the Mac's clock, in its time zone.
pub fn local_time(unix: u64) -> crate::activity::Local {
    let tm = equipe_providers::platform::local_time(unix).unwrap_or(equipe_providers::platform::CalendarTime {
        year: 1970, month: 1, day: 1, weekday: 4, hour: 0, minute: 0, second: 0,
    });
    crate::activity::Local {
        year: i64::from(tm.year),
        month: tm.month,
        day: tm.day,
        weekday: tm.weekday,
        hour: tm.hour,
        minute: tm.minute,
    }
}

/// How this Mac's clock tells the hour — as its region does, or as the
/// person set it (System Settings › General › Date & Time) — if it says.
pub fn system_hours() -> Option<crate::activity::Hours> {
    static HOURS: std::sync::OnceLock<Option<crate::activity::Hours>> = std::sync::OnceLock::new();
    *HOURS.get_or_init(mac_hours)
}

/// The hour in the Mac's own short time format (`h:mm a`, `HH:mm`).
#[cfg(target_os = "macos")]
fn mac_hours() -> Option<crate::activity::Hours> {
    use objc2_core_foundation::{CFRetained, CFString};
    use std::ffi::c_void;
    use std::ptr::NonNull;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyCurrent() -> *const c_void;
        fn CFDateFormatterCreateDateFormatFromTemplate(allocator: *const c_void, template: &CFString, options: usize, locale: *const c_void) -> Option<NonNull<CFString>>;
        fn CFRelease(cf: *const c_void);
    }
    // `j`: the hour as the locale tells it, its 12- or 24-hour clock and all.
    let template = CFString::from_str("j");
    let format = unsafe {
        let locale = CFLocaleCopyCurrent();
        if locale.is_null() {
            return None;
        }
        let format = CFDateFormatterCreateDateFormatFromTemplate(std::ptr::null(), &template, 0, locale);
        CFRelease(locale);
        CFRetained::from_raw(format?)
    };
    hours_of_format(&format.to_string())
}

#[cfg(not(target_os = "macos"))]
fn mac_hours() -> Option<crate::activity::Hours> {
    None
}

/// The clock a date format tells the hour on: `h` and `K` 12-hour, `H` and
/// `k` 24-hour (words in quotes aside).
fn hours_of_format(format: &str) -> Option<crate::activity::Hours> {
    let mut quoted = false;
    for c in format.chars() {
        match c {
            '\'' => quoted = !quoted,
            'h' | 'K' if !quoted => return Some(crate::activity::Hours::Twelve),
            'H' | 'k' if !quoted => return Some(crate::activity::Hours::TwentyFour),
            _ => {}
        }
    }
    None
}

/// Now, in unix seconds: for the shell to hand the model.
pub fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Something for VoiceOver to say about the conversation on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Say {
    /// A summary began in this session's conversation (`true`: the person's `/compact`).
    Started(SessionId, bool),
    Done,
    Failed,
}

/// Unix milliseconds now.
pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A span of time, short: `45s`, `25m`, `3h`, `2d`.
pub fn short_span(secs: u64) -> String {
    match secs {
        0..=59 => t!("time.span_secs", n = secs),
        60..=3599 => t!("time.span_mins", n = secs / 60),
        3600..=86_399 => t!("time.span_hours", n = secs / 3600),
        _ => t!("time.span_days", n = secs / 86_400),
    }
}

fn percent((used, window): (u64, u64)) -> Option<u8> {
    (window > 0).then(|| (used * 100 / window).min(100) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use equipe_core::protocol::rpc::Hello;
    use equipe_core::protocol::{Access, Approval, Command, Engine, Member as Who, SessionInfo, Snapshot, SubagentInfo, WorkInfo};
    use std::time::Duration;

    const T0: Clock = Clock { hour: 14, minute: 2, second: 10 };
    const T1: Clock = Clock { hour: 14, minute: 3, second: 12 };

    #[test]
    fn a_member_that_never_started_says_why_rather_than_nothing() {
        let mut model = Model::new("acme");
        let failed = Event::Error { session: Some(7), message: "No engine is ready.".into(), next: Some("equipe login".into()) };
        model.apply(Update::Event(failed), T0);
        assert_eq!(model.take_problem().as_deref(), Some("No engine is ready."), "no conversation to show it in: the squad's problem");
        assert_eq!(model.squad_errors, 1);
    }

    #[test]
    fn a_side_chats_words_stay_in_it_and_what_it_used_counts_as_its_members() {
        let mut model = Model::new("acme");
        model.side_chats.insert(9, crate::side_chat::SideConvo::new(2, "the header"));
        let inside = |event: Event| Update::Event(Event::SideChat { squad: Some("acme".into()), session: 2, side: 9, event: Box::new(event) });
        assert!(model.apply(Update::Event(Event::SideChatOpened { squad: Some("acme".into()), session: 2, side: 9, search: false }), T0), "drawn again");
        assert_eq!(model.side_chats[&9].search, Some(false));
        model.apply(inside(Event::UserMessage { session: 9, text: "why?".into(), kept: Vec::new() }), T0);
        model.apply(inside(Event::TextDelta { session: 9, text: "Because.".into() }), T0);
        let usage = equipe_core::protocol::Usage { input_tokens: Some(10), output_tokens: Some(5), cache_tokens: Some(100), ..Default::default() };
        model.apply(inside(Event::TurnEnded { session: 9, outcome: TurnOutcome::Completed, usage: Some(usage) }), T0);
        assert_eq!(model.side_chats[&9].last_answer().as_deref(), Some("Because."));
        assert!(model.convos.get(&2).is_none_or(|c| c.transcript.is_empty()), "nothing of it in the member's conversation");
        assert_eq!(model.spent.get(&2).map(|s| (s.tokens, s.seen.1)), Some((115, 100)), "its usage counts as the member's");
        model.apply(Update::Event(Event::SideChatClosed { squad: Some("acme".into()), side: 9 }), T0);
        assert!(model.side_chats[&9].gone, "let go, its words kept");
    }

    #[test]
    fn projects_keep_the_order_they_were_dragged_into() {
        let mut model = Model::new("acme");
        model.projects = vec!["/c/mcp".into(), "/c/website".into(), "/c/hq".into()];
        assert_eq!(model.move_project("hq", Some("mcp")), ["hq", "mcp", "website"]);
        assert_eq!(model.project_names(), ["hq", "mcp", "website"]);
        assert_eq!(model.move_project("hq", None), ["mcp", "website", "hq"], "dropped at the end");
        // A list from the daemon keeps the order; a new project goes after.
        model.projects = vec!["/c/hq".into(), "/c/new".into(), "/c/website".into(), "/c/mcp".into()];
        model.order_projects();
        assert_eq!(model.project_names(), ["mcp", "website", "hq", "new"]);
    }

    #[test]
    fn the_hq_comes_first_wherever_the_others_were_dragged() {
        let mut model = Model::new("acme");
        model.projects = vec!["/c/mcp".into(), "/c/website".into(), "/c/hq".into()];
        model.project_order = vec!["website".into(), "mcp".into(), "hq".into()];
        model.hq = Some("/c/hq".into());
        model.order_projects();
        assert_eq!(model.project_names(), ["hq", "website", "mcp"]);
        assert!(model.is_hq("hq") && !model.is_hq("mcp"));
        // Dragged below another, it stays on top: the HQ is the squad's, not a slot.
        model.move_project("hq", None);
        assert_eq!(model.project_names(), ["hq", "website", "mcp"]);
        // The mark taken off: back where it was dragged.
        model.apply(Update::Event(Event::ProjectsChanged { squad: "acme".into(), projects: model.projects.clone(), hq: None }), T0);
        assert_eq!(model.project_names(), ["website", "mcp", "hq"]);
    }

    #[test]
    fn members_waiting_on_one_sites_sign_in_are_one_row_announced_once() {
        use equipe_core::protocol::{BrowserPage, HumanCheck};
        let mut model = Model::new("acme");
        let tabs = |lane: &str, page: u64, url: &str| Event::BrowserTabs {
            squad: Some("acme".into()),
            lane: lane.into(),
            session: None,
            member: None,
            color: None,
            pages: vec![BrowserPage { id: page, url: url.into(), title: "Sign in".into(), check: Some(HumanCheck::SignIn), ..Default::default() }],
            agent_page: Some(page),
        };
        model.on_browser(&tabs("acme/qa-2", 1, "https://github.com/login"));
        model.on_browser(&tabs("acme/backend", 2, "https://github.com/login?return_to=%2Fbilling"));
        model.on_browser(&tabs("acme/pm", 3, "https://slack.com/signin"));
        let rows: Vec<Need> = model.needs_you().into_iter().map(|(_, n)| n).filter(|n| matches!(n, Need::Browser(_))).collect();
        assert_eq!(rows, [Need::Browser(1), Need::Browser(3)], "one row for github.com, one for slack.com");
        assert_eq!(model.waiting_for_site(&model.browser_waits[0]), 2);
        let alerts = model.take_alerts();
        assert_eq!(alerts.iter().filter(|a| matches!(a, Alert::Browser { .. })).count(), 2, "github.com announced once: {alerts:?}");
        // The first passes: the other is the row now.
        model.on_browser(&Event::BrowserTabs { squad: Some("acme".into()), lane: "acme/qa-2".into(), session: None, member: None, color: None, pages: vec![BrowserPage { id: 1, url: "https://github.com/".into(), ..Default::default() }], agent_page: Some(1) });
        let rows: Vec<Need> = model.needs_you().into_iter().map(|(_, n)| n).filter(|n| matches!(n, Need::Browser(_))).collect();
        assert_eq!(rows, [Need::Browser(2), Need::Browser(3)]);
    }

    #[test]
    fn a_design_handed_in_or_accepted_is_a_light_line_in_review_until_looked_at() {
        use crate::designs::News;
        let mut model = Model::new("acme");
        model.design_news = vec![News { ticket: 7, title: "Dashboard".into(), accepted: true, at: 5, hero: Some("/p/d.png".into()) }, News { ticket: 8, title: "Settings".into(), accepted: false, at: 9, hero: None }];
        let designs = |model: &Model| model.needs_you().into_iter().filter(|(_, n)| matches!(n, Need::Design(_))).collect::<Vec<_>>();
        assert_eq!(designs(&model), [(Section::Review, Need::Design(7)), (Section::Review, Need::Design(8))]);
        assert_eq!(model.needs_you_count(), 2, "they count with what waits");
        // It ranks by how long it has been there, holding nothing up.
        let ranked: Vec<Need> = model.needs_ranked().into_iter().map(|r| r.need).collect();
        assert_eq!(ranked.len(), 2);
        assert!(model.needs_ranked().iter().all(|r| !r.impact.is_pressing()));
        // Looked at: gone, and the sidebar's count with it.
        model.design_seen.insert(7);
        assert_eq!(designs(&model), [(Section::Review, Need::Design(8))]);
        assert_eq!(model.needs_you_count(), 1);
    }

    #[test]
    fn an_offer_to_keep_a_login_is_the_persons_until_answered() {
        use equipe_core::protocol::vault::LoginOffer;
        let mut model = Model::new("acme");
        let offer = LoginOffer { id: 4, site: "github.com".into(), url: Some("https://github.com/login".into()), squad: Some("acme".into()), member: Some("qa-2".into()), at: 1 };
        model.apply(Update::Event(Event::LoginOffered { offer: offer.clone() }), T0);
        model.apply(Update::Event(Event::LoginOffered { offer }), T0);
        assert_eq!(model.login_offers.len(), 1, "once");
        assert!(model.needs_you().contains(&(Section::Waiting, Need::LoginOffer(4))));
        model.apply(Update::Event(Event::LoginOfferClosed { id: 4 }), T0);
        assert!(model.login_offers.is_empty() && !model.needs_you().iter().any(|(_, n)| matches!(n, Need::LoginOffer(_))));
    }

    #[test]
    fn a_members_page_waiting_for_the_person_is_theirs_to_do_until_it_passes() {
        use equipe_core::protocol::{BrowserPage, HumanCheck};
        let mut model = Model::new("acme");
        let tabs = |check: Option<HumanCheck>| Event::BrowserTabs {
            squad: Some("acme".into()),
            lane: "acme/backend@squad".into(),
            session: None,
            member: Some("backend (the whole squad)".into()),
            color: None,
            pages: vec![BrowserPage { id: 9_000_001, url: "https://dash.cloudflare.com/login".into(), title: "Just a moment...".into(), check, ..Default::default() }],
            agent_page: Some(9_000_001),
        };
        assert!(!model.on_browser(&tabs(None)));
        assert!(model.on_browser(&tabs(Some(HumanCheck::Challenge))));
        assert_eq!(model.browser_waits[0].site, "dash.cloudflare.com");
        assert_eq!(model.browser_waits[0].member, "backend");
        assert!(model.needs_you().contains(&(Section::Waiting, Need::Browser(9_000_001))), "in 나에게, as the person's turn");
        assert!(matches!(&model.take_alerts()[..], [Alert::Browser { page: 9_000_001, .. }]), "announced once");
        // Told again (a title changed): not announced again.
        assert!(!model.on_browser(&tabs(Some(HumanCheck::Challenge))));
        assert!(model.take_alerts().is_empty());
        // Passed: it leaves.
        assert!(model.on_browser(&tabs(None)));
        assert!(model.needs_you().is_empty());
        // Handed back while it still waits: not the person's any more.
        model.on_browser(&tabs(Some(HumanCheck::Captcha)));
        assert!(model.on_browser(&Event::BrowserControl { squad: Some("acme".into()), lane: "acme/backend@squad".into(), by: None, why: None, check: None }));
        assert!(model.browser_waits.is_empty());
        // Another squad's, or the person's own tabs: none.
        let mut other = tabs(Some(HumanCheck::SignIn));
        if let Event::BrowserTabs { squad, .. } = &mut other {
            *squad = Some("side".into());
        }
        assert!(!model.on_browser(&other));
    }

    #[test]
    fn a_browser_its_member_hands_over_is_the_persons_to_do_until_it_comes_back() {
        use equipe_core::protocol::{BrowserPage, HumanCheck};
        let mut model = Model::new("acme");
        let why = "Umbriles Inc. 계정 소유자 Apple ID로 App Store Connect에 로그인해 주세요";
        let tabs = |url: &str, check: Option<HumanCheck>| Event::BrowserTabs {
            squad: Some("acme".into()),
            lane: "acme/pm".into(),
            session: None,
            member: Some("pm".into()),
            color: None,
            pages: vec![BrowserPage { id: 7_000_001, url: url.into(), title: "App Store Connect".into(), check, ..Default::default() }],
            agent_page: Some(7_000_001),
        };
        let handed = Event::BrowserControl { squad: Some("acme".into()), lane: "acme/pm".into(), by: Some("person".into()), why: Some(why.into()), check: None };
        // Handed over before its tabs are told (the lane just opened): waits for them.
        assert!(!model.on_browser(&handed));
        assert!(model.needs_you().is_empty() && model.take_alerts().is_empty());
        assert!(model.on_browser(&tabs("https://appstoreconnect.apple.com/", None)));
        assert!(model.needs_you().contains(&(Section::Waiting, Need::Browser(7_000_001))), "in 나에게");
        let wait = &model.browser_waits[0];
        assert_eq!((wait.member.as_str(), wait.why.as_deref(), wait.check), ("pm", Some(why), None));
        assert!(matches!(&model.take_alerts()[..], [Alert::Browser { page: 7_000_001, why: Some(_), .. }]), "announced once");
        // On to Apple's sign-in: the same hand-over, now known to be a sign-in — not announced again.
        model.on_browser(&tabs("https://idmsa.apple.com/appleauth/auth/signin", Some(HumanCheck::SignIn)));
        assert_eq!(model.browser_waits.len(), 1);
        assert_eq!((model.browser_waits[0].check, model.browser_waits[0].site.as_str()), (Some(HumanCheck::SignIn), "idmsa.apple.com"));
        assert!(model.take_alerts().is_empty());
        // The host saying the person has it (no words this time) changes nothing.
        assert!(!model.on_browser(&Event::BrowserControl { squad: Some("acme".into()), lane: "acme/pm".into(), by: Some("person".into()), why: None, check: None }));
        // Signed in, the page waits no more — but it is still theirs until handed back.
        model.on_browser(&tabs("https://appstoreconnect.apple.com/apps", None));
        assert_eq!(model.needs_you().len(), 1);
        assert!(model.on_browser(&Event::BrowserControl { squad: Some("acme".into()), lane: "acme/pm".into(), by: None, why: None, check: None }));
        assert!(model.needs_you().is_empty(), "handed back: gone from 나에게");
        model.on_browser(&tabs("https://appstoreconnect.apple.com/apps", None));
        assert!(model.needs_you().is_empty(), "and it stays gone");
    }

    fn session(id: SessionId, role: &str, name: &str, state: SessionState) -> SessionInfo {
        SessionInfo {
            session: id,
            project: "/p".into(),
            member: Some(Who { role: role.into(), name: name.into() }),
            engine: Engine::Claude,
            model: Some("opus".into()),
            asked_model: None,
            access: Access::EditFiles,
            workspace: None,
            state,
            title: None,
            tokens: 0,
            context: None,
            recent: vec![],
            recent_at: Vec::new(),
            queued: vec![],
            queued_project: None,
            queued_in: vec![],
            steering: vec![],
            steering_in: vec![],
            lane: None,
            run: None,
            estimate: None,
            work: None,
            mode: None,
            effort: None,
            subagents: Vec::new(),
            compacting: None,
            visuals: Vec::new(),
        }
    }

    fn hello(sessions: Vec<SessionInfo>) -> Update {
        Update::Attached(Hello { version: "x".into(), snapshot: Snapshot { squad: "acme".into(), sessions, ..Default::default() }, features: Vec::new() })
    }

    fn approval(id: u64, session: SessionId) -> Approval {
        serde_json::from_value(serde_json::json!({"id": id, "session": session, "member": "m", "ticket": 9, "tool": "Bash", "action": "ls", "reason": null})).unwrap()
    }

    fn names(model: &Model) -> Vec<&str> {
        model.ordered().iter().map(|m| m.name.as_str()).collect()
    }

    /// A PM whose history went over the app, then the site.
    fn pm_in_two_projects() -> Model {
        let mut model = Model::new("acme");
        let mut pm = session(1, "pm", "pm", SessionState::Ready);
        let about = |p: &str| Entry::Thread { project: Some(p.into()) };
        let said = |t: &str| Entry::User { text: t.into(), kept: Vec::new() };
        let reply = |t: &str| Entry::Reply { text: t.into() };
        pm.recent = vec![about("app"), said("app q"), reply("app a"), about("site"), said("site q"), reply("site a")];
        model.apply(hello(vec![pm, session(2, "frontend", "frontend", SessionState::Ready)]), T0);
        model
    }

    /// A ticket run of member `of`, as a daemon lists it.
    fn run(id: SessionId, of: SessionId, ticket: TicketId, state: SessionState) -> SessionInfo {
        let mut run = session(id, "frontend", "frontend", state);
        run.run = Some(equipe_core::protocol::RunOf { of, ticket, generation: 1 });
        run.work = Some(equipe_core::protocol::WorkInfo { ticket, project: "/p".into(), workspace: None });
        run
    }

    #[test]
    fn a_member_running_several_tickets_is_listed_once_and_each_run_opens_as_its_ticket() {
        let mut model = Model::new("acme");
        model.apply(
            hello(vec![
                session(1, "pm", "pm", SessionState::Ready),
                session(2, "frontend", "frontend", SessionState::Ready),
                run(20, 2, 7, SessionState::Working),
                run(21, 2, 8, SessionState::Ready),
            ]),
            T0,
        );
        assert_eq!(names(&model), ["pm", "frontend"], "runs are never members");
        assert_eq!(model.runs_of(2).iter().map(|r| (r.session, r.ticket)).collect::<Vec<_>>(), [(20, 7), (21, 8)]);
        let frontend = model.members.iter().find(|m| m.session == 2).unwrap().clone();
        assert!(matches!(model.status(&frontend), Status::Working { ticket: Some(7), .. }), "at work through its run");
        // Opened, a ticket a run works shows that run: what is said goes there.
        assert!(model.open(Side::Ticket(8)));
        assert_eq!((model.viewed(), model.side_open(), model.selected), (Some(21), Some(Side::Ticket(8)), Some(2)));
        assert_eq!(model.viewed_presence(), Some(Presence::Ready));
        // A request from a run is its member's to show; the run says it asks.
        model.apply(Update::Event(Event::ApprovalRequested { squad: "acme".into(), approval: approval(5, 21) }), T0);
        assert!(matches!(model.status(&frontend), Status::NeedsYou(_)));
        // A new run comes under the member, never as one of its own; a run ending leaves.
        model.apply(Update::Event(Event::RunOpened { session: 22, of: 2, ticket: 9, generation: 1 }), T0);
        model.apply(Update::Event(Event::SessionStarted { session: 22, project: "/p".into(), engine: Engine::Claude, model: None, workspace: None, member: Some(Who { role: "frontend".into(), name: "frontend".into() }), squad: Some("acme".into()) }), T0);
        assert_eq!(names(&model), ["pm", "frontend"]);
        assert_eq!(model.runs_of(2).len(), 3);
        model.apply(Update::Event(Event::UserMessage { session: 22, text: "go".into(), kept: Vec::new() }), T0);
        assert_eq!(model.runs.iter().find(|r| r.session == 22).map(|r| r.presence), Some(Presence::Working));
        model.apply(Update::Event(Event::SessionClosed { session: 20 }), T0);
        assert_eq!(model.runs_of(2).iter().map(|r| r.ticket).collect::<Vec<_>>(), [8, 9]);
        assert_eq!(model.member_of(21), 2);
    }

    fn said(sliced: &crate::convo::Sliced) -> Vec<String> {
        use crate::convo::Block;
        sliced.blocks.iter().filter_map(|b| if let Block::User(t) = b { Some(t.clone()) } else { None }).collect()
    }

    #[test]
    fn a_project_in_focus_shows_its_own_thread_and_never_another_projects() {
        let mut model = pm_in_two_projects();
        // Every project: everything, each stretch saying its project.
        assert_eq!(said(&model.conversation(true)), ["app q", "site q"]);
        let before = model.revision;
        assert!(model.set_focus(Some("app".into())));
        assert!(model.revision > before, "a draw is due");
        assert_eq!(model.chat_slice(true), Some(Some("app".into())));
        // The app's thread alone: the site's lines are not there at all —
        // no fold row, no pill pointing at them.
        let app = model.conversation(true);
        assert_eq!(said(&app), ["app q"]);
        assert!(!app.blocks.iter().any(|b| matches!(b, crate::convo::Block::Reply { text, .. } if text == "site a")));
        model.set_focus(Some("site".into()));
        let site = model.conversation(true);
        assert_eq!(said(&site), ["site q"]);
        assert!(matches!(site.blocks.last(), Some(crate::convo::Block::Reply { text, .. }) if text == "site a"), "its latest line last");
        // Following the project off in settings: the whole conversation.
        assert_eq!(said(&model.conversation(false)), ["app q", "site q"]);
    }

    #[test]
    fn when_each_message_was_said_comes_with_the_snapshot_and_with_a_conversation_taken_up_again() {
        use crate::convo::Block;
        let at = |sliced: &crate::convo::Sliced| -> Vec<Option<u64>> { sliced.blocks.iter().zip(&sliced.at).filter(|(b, _)| matches!(b, Block::User(_) | Block::Reply { .. })).map(|(_, at)| *at).collect() };
        let mut model = pm_in_two_projects();
        assert_eq!(at(&model.conversation(true)), [None; 4], "an older daemon's snapshot: no times");
        let mut pm = session(1, "pm", "pm", SessionState::Ready);
        pm.recent = vec![Entry::Thread { project: Some("app".into()) }, Entry::User { text: "app q".into(), kept: Vec::new() }, Entry::Reply { text: "app a".into() }];
        pm.recent_at = vec![None, Some(1_762_300_000), Some(1_762_300_090)];
        model.apply(hello(vec![pm]), T0);
        assert_eq!(at(&model.conversation(true)), [Some(1_762_300_000), Some(1_762_300_090)]);
        assert_eq!(at(&model.conversation(false)), [Some(1_762_300_000), Some(1_762_300_090)], "the whole conversation too");
        // A conversation put away, taken up again: as it was left, times and all.
        model.apply(Update::Event(Event::SessionStarted { session: 51, project: "/p".into(), engine: Engine::Claude, model: None, workspace: None, member: Some(Who { role: "pm".into(), name: "pm".into() }), squad: Some("acme".into()) }), T0);
        model.apply(Update::Event(Event::LaneOpened { session: 51, of: 1, project: Some("app".into()), kept: true }), T0);
        let lines = vec![Entry::User { text: "what next?".into(), kept: Vec::new() }, Entry::Reply { text: "this".into() }];
        model.apply(Update::Event(Event::ConversationBack { session: 51, title: None, lines, lines_at: vec![Some(10), Some(20)] }), T0);
        assert_eq!(model.convos[&51].transcript.times(), &[Some(10), Some(20)]);
    }

    #[test]
    fn a_new_conversation_stays_new_until_its_saved_topic_arrives_and_never_renames() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        model.apply(Update::Event(Event::SessionStarted { session: 60, project: "/p".into(), engine: Engine::Claude, model: None, workspace: None, member: Some(Who { role: "pm".into(), name: "pm".into() }), squad: Some("acme".into()) }), T0);
        model.apply(Update::Event(Event::LaneOpened { session: 60, of: 1, project: Some("desktop".into()), kept: true }), T0);
        model.apply(Update::Event(Event::UserMessage { session: 60, text: "질문 원문 전체가 제목이면 안 돼".into(), kept: Vec::new() }), T0);
        assert_eq!(model.lanes.iter().find(|lane| lane.session == 60).and_then(|lane| lane.title.as_deref()), None, "the sidebar and header still read New conversation");
        model.apply(Update::Event(Event::ConversationTitle { session: 60, title: "세션 주제 제목".into(), named: false }), T0);
        assert_eq!(model.lanes.iter().find(|lane| lane.session == 60).and_then(|lane| lane.title.as_deref()), Some("세션 주제 제목"));
        model.apply(Update::Event(Event::ConversationTitle { session: 60, title: "두 번째 제목".into(), named: false }), T0);
        assert_eq!(model.lanes.iter().find(|lane| lane.session == 60).and_then(|lane| lane.title.as_deref()), Some("세션 주제 제목"));
        // A name the person gave (T-643) replaces it, and a made-up topic after it doesn't.
        model.apply(Update::Event(Event::ConversationTitle { session: 60, title: "결제 화면 문구".into(), named: true }), T0);
        assert_eq!(model.lanes.iter().find(|lane| lane.session == 60).and_then(|lane| lane.title.as_deref()), Some("결제 화면 문구"));
        model.apply(Update::Event(Event::ConversationTitle { session: 60, title: "다른 주제".into(), named: false }), T0);
        assert_eq!(model.lanes.iter().find(|lane| lane.session == 60).and_then(|lane| lane.title.as_deref()), Some("결제 화면 문구"));
    }

    #[test]
    fn what_was_said_to_the_whole_squad_shows_in_every_project() {
        let mut model = Model::new("acme");
        let mut pm = session(1, "pm", "pm", SessionState::Ready);
        let about = |p: Option<&str>| Entry::Thread { project: p.map(Into::into) };
        let said = |t: &str| Entry::User { text: t.into(), kept: Vec::new() };
        let reply = |t: &str| Entry::Reply { text: t.into() };
        pm.recent = vec![about(None), said("plan the week"), reply("ok"), about(Some("site")), said("site q"), reply("site a"), about(Some("app")), said("app q"), reply("app a")];
        model.apply(hello(vec![pm]), T0);
        model.set_focus(Some("app".into()));
        assert_eq!(self::said(&model.conversation(true)), ["plan the week", "app q"], "the squad's own lines are every project's; the site's are not");
        // A project nothing was said about yet: only what was said to everyone.
        model.projects.push("/c/new".into());
        model.set_focus(Some("new".into()));
        assert_eq!(self::said(&model.conversation(true)), ["plan the week"]);
    }

    #[test]
    fn with_the_setting_off_the_conversation_is_as_it_always_was() {
        let mut model = pm_in_two_projects();
        let whole = model.convo().unwrap().blocks();
        for focus in [None, Some("app"), Some("site")] {
            model.set_focus(focus.map(str::to_owned));
            assert_eq!(model.chat_slice(false), None);
            let shown = model.conversation(false);
            assert_eq!(shown.blocks, whole);
            assert!(shown.about.iter().all(Option::is_none));
        }
        // A member's conversation never follows the project.
        model.set_focus(Some("app".into()));
        model.select(2);
        assert_eq!(model.chat_slice(true), None);
    }

    #[test]
    fn a_member_keeps_what_it_is_set_to_apart_from_what_its_engine_runs() {
        let mut model = Model::new("acme");
        let mut pm = session(1, "pm", "pm", SessionState::Ready);
        pm.model = Some("claude-opus-4-8".into());
        pm.asked_model = Some("opus".into());
        let mut snapshot = Snapshot { squad: "acme".into(), sessions: vec![pm], ..Default::default() };
        snapshot.role_models = vec![equipe_core::protocol::RoleModel { role: "qa".into(), engine: Engine::Claude, model: Some("claude-opus-5-5".into()), effort: None }];
        model.apply(Update::Attached(Hello { version: "x".into(), snapshot, features: Vec::new() }), T0);
        assert_eq!((model.members[0].model.as_deref(), model.members[0].asked.as_deref()), (Some("claude-opus-4-8"), Some("opus")));
        assert_eq!(model.role_models.len(), 1);
        // Set to the newest by its id: once it runs as that, nothing is kept apart.
        model.apply(Update::Event(Event::ModelKnown { session: 1, model: "claude-opus-5-5".into(), asked: Some("claude-opus-5-5".into()) }), T0);
        assert_eq!((model.members[0].model.as_deref(), model.members[0].asked.as_deref()), (Some("claude-opus-5-5"), None));
        // The daemon's lists, for the menus; and what a role starts with, changed.
        let listed = vec![equipe_core::protocol::ModelChoice { id: "gpt-6.1-sol".into(), ..Default::default() }];
        model.apply(Update::Event(Event::Models { engine: Engine::Codex, models: listed.clone() }), T0);
        assert_eq!(model.listed(Some(Engine::Codex)), listed.as_slice());
        assert!(model.listed(Some(Engine::Claude)).is_empty() && model.listed(None).is_empty());
        model.apply(Update::Event(Event::RoleModelsChanged { squad: "acme".into(), defaults: vec![] }), T0);
        assert!(model.role_models.is_empty());
    }

    #[test]
    fn the_snapshot_fills_the_list_and_connects() {
        let mut model = Model::new("acme");
        let mut busy = session(2, "frontend", "frontend", SessionState::Working);
        busy.work = Some(WorkInfo { ticket: 61, project: "/p".into(), workspace: None });
        busy.recent = vec![Entry::Tool { tool: "Edit".into(), target: None, outcome: None, label: None, background: false }];
        assert!(model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), busy]), T0));
        assert_eq!(model.conn, Conn::Connected { last_event: None });
        assert_eq!(model.status(&model.members[1]), Status::Working { ticket: Some(61), verb: Verb::Editing });
        assert_eq!(model.status(&model.members[0]), Status::Ready { ticket: None, model: Some("opus".into()) });
    }

    #[test]
    fn what_settings_show_of_the_squad_follows_the_snapshot_and_the_daemon() {
        let mut model = Model::new("acme");
        let mut backend = session(2, "backend", "backend", SessionState::Ready);
        backend.mode = Some(Mode::Ask);
        backend.effort = Some("high".into());
        let snapshot = Snapshot {
            squad: "acme".into(),
            sessions: vec![session(1, "pm", "pm", SessionState::Ready), backend],
            mode: Mode::ReadOnly,
            allowed: vec!["Bash(gh:*)".into()],
            suggestions_off: true,
            browsers_shown: true,
            ..Default::default()
        };
        model.apply(Update::Attached(Hello { version: "0.37.0+1".into(), snapshot, features: Vec::new() }), T0);
        assert_eq!(model.daemon_version, "0.37.0+1");
        assert_eq!((model.mode, model.member_modes.get(&2), model.member_modes.get(&1)), (Mode::ReadOnly, Some(&Mode::Ask), None));
        assert_eq!(model.efforts.get(&2).map(String::as_str), Some("high"));
        assert_eq!(model.allowed, ["Bash(gh:*)"]);
        assert!(model.suggestions_off && model.browsers_shown && !model.desktop_stopped);

        let event = |e: Event| Update::Event(e);
        assert!(model.apply(event(Event::ModeChanged { squad: "acme".into(), member: None, mode: Some(Mode::Full) }), T0), "a mode changed redraws");
        assert!(model.apply(event(Event::ModeChanged { squad: "acme".into(), member: Some("backend".into()), mode: None }), T0));
        assert_eq!((model.mode, model.member_modes.get(&2)), (Mode::Full, None), "the member follows the squad again");
        // Another squad's word changes nothing here.
        model.apply(event(Event::Allowed { squad: "other".into(), rules: Vec::new() }), T0);
        assert_eq!(model.allowed, ["Bash(gh:*)"]);
        assert!(model.apply(event(Event::Allowed { squad: "acme".into(), rules: Vec::new() }), T0));
        assert!(model.allowed.is_empty());
        let stopped = equipe_core::protocol::DesktopState { stopped: true, ..Default::default() };
        assert!(model.apply(event(Event::Desktop { desktop: stopped }), T0));
        assert!(model.desktop_stopped);
    }

    #[test]
    fn a_turn_that_failed_is_announced() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(2, "backend", "backend", SessionState::Working)]), T0);
        let ended = |outcome| Update::Event(Event::TurnEnded { session: 2, outcome, usage: None });
        model.apply(ended(equipe_core::protocol::TurnOutcome::Interrupted), T0);
        assert!(model.take_alerts().is_empty(), "stopped by the person: nothing to say");
        model.apply(ended(equipe_core::protocol::TurnOutcome::Failed), T0);
        assert_eq!(model.take_alerts(), vec![Alert::Failed { session: 2, member: "backend".into() }]);
    }

    #[test]
    fn an_answer_and_a_merge_are_news_for_the_shell_to_tell() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        let event = |e: Event| Update::Event(e);
        model.apply(event(Event::UserMessage { session: 1, text: "어떻게 됐어?".into(), kept: Vec::new() }), T0);
        model.apply(event(Event::TextDelta { session: 1, text: "**다 됐어요.** 테스트도\n통과".into() }), T0);
        assert!(model.take_alerts().is_empty(), "not before the turn ends");
        model.apply(event(Event::TurnEnded { session: 1, outcome: TurnOutcome::Completed, usage: None }), T0);
        assert_eq!(model.take_alerts(), vec![Alert::Reply { session: 1, member: "pm".into(), line: "다 됐어요. 테스트도".into() }]);
        model.apply(event(Event::UserMessage { session: 1, text: "멈춰".into(), kept: Vec::new() }), T0);
        model.apply(event(Event::TurnEnded { session: 1, outcome: TurnOutcome::Interrupted, usage: None }), T0);
        assert!(model.take_alerts().is_empty(), "stopped, and nothing said since the person spoke");

        let code = |status: &str, merged: Option<bool>| -> Ticket {
            serde_json::from_value(serde_json::json!({"id": 4, "title": "로그인", "body": "", "status": status, "owner": "backend", "assignee": "backend", "project": null, "depends_on": [], "branch": "eq/t4", "merged": merged, "created_by": "pm", "note": null})).unwrap()
        };
        model.apply(event(Event::TicketChanged { squad: "acme".into(), ticket: code("done", Some(true)) }), T0);
        assert!(model.take_alerts().is_empty(), "a ticket seen for the first time isn't news");
        model.apply(event(Event::TicketChanged { squad: "acme".into(), ticket: code("review", None) }), T0);
        model.take_alerts();
        model.apply(event(Event::TicketChanged { squad: "acme".into(), ticket: code("done", Some(true)) }), T0);
        assert!(matches!(&model.take_alerts()[..], [Alert::Merged { ticket: 4, .. }]));
    }

    #[test]
    fn a_move_to_the_other_engine_leaves_no_closed_double_in_the_team() {
        let mut model = Model::new("acme");
        // The PM and backend moved: their old sessions closed, new ones open under the same names.
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "backend", "backend", SessionState::Ready), session(3, "qa", "qa", SessionState::Ready), session(11, "pm", "pm", SessionState::Ready), session(12, "backend", "backend", SessionState::Ready)]), T0);
        for gone in [1, 2, 3] {
            model.apply(Update::Event(Event::SessionClosed { session: gone }), T0);
        }
        assert_eq!(model.pm(), Some(11), "the open PM, not the closed one");
        let team = model.team();
        assert_eq!(team.first(), Some(&11));
        assert!(!team.contains(&1) && !team.contains(&2), "the moved members' old sessions aren't listed twice: {team:?}");
        assert!(team.contains(&3), "someone who left, with no open session, still shows as closed");
        assert_eq!(team.last(), Some(&3), "closed last");
    }

    fn moved(from: SessionId, to: SessionId, engines: (Engine, Engine), ticket: Option<TicketId>) -> HandOver {
        use equipe_core::protocol::engines::Why;
        HandOver { member: "backend".into(), from_session: from, to_session: to, from: engines.0, to: engines.1, why: if ticket.is_some() { Why::Exhausted } else { Why::Person }, at: 1_762_300_000 + to as i64, ticket }
    }

    fn person(text: &str) -> Entry {
        Entry::User { text: text.into(), kept: Vec::new() }
    }

    fn reply(text: &str) -> Entry {
        Entry::Reply { text: text.into() }
    }

    #[test]
    fn a_member_that_moves_engines_mid_ticket_is_one_member_in_every_list_and_whoever_looked_follows() {
        let mut model = Model::new("acme");
        let mut backend = session(2, "backend", "backend", SessionState::Ready);
        backend.recent = vec![person("로그인 횟수 제한해 줘"), reply("T-42 시작할게요")];
        backend.work = Some(equipe_core::protocol::WorkInfo { ticket: 42, project: "/p".into(), workspace: None });
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), backend, session(3, "qa", "qa", SessionState::Ready)]), T0);
        model.select(2);
        // The move, as the daemon makes it: the old session closed, the new one
        // started under the same name, then the move told.
        model.apply(Update::Event(Event::SessionClosed { session: 2 }), T0);
        model.apply(Update::Event(Event::SessionStarted { session: 12, project: "/p".into(), engine: Engine::Codex, model: Some("gpt-5.5-codex".into()), workspace: None, member: Some(Who { role: "backend".into(), name: "backend".into() }), squad: Some("acme".into()) }), T0);
        model.apply(Update::Event(Event::MemberMoved { squad: "acme".into(), hand_over: moved(2, 12, (Engine::Claude, Engine::Codex), Some(42)) }), T0);
        let backends: Vec<(SessionId, Option<Engine>)> = model.members.iter().filter(|m| m.name == "backend").map(|m| (m.session, m.engine)).collect();
        assert_eq!(backends, [(12, Some(Engine::Codex))], "one backend, the open one, on Codex");
        assert_eq!(model.team(), [1, 12, 3], "the sidebar and the header's list");
        assert_eq!(model.selected, Some(12), "looking at it, the person looks at it still");
        assert_eq!(model.viewed(), Some(12), "what is said goes to the open session");
        assert_eq!(model.open_member("backend").map(|m| m.session), Some(12), "@backend");
        let lanes: Vec<String> = crate::orchestra::overview(&model, Instant::now()).lanes.into_iter().map(|l| l.name).collect();
        assert_eq!(lanes.iter().filter(|n| *n == "backend").count(), 1, "orchestration: {lanes:?}");
        // A question it asks waits under the member that is there.
        let set: equipe_core::protocol::decide::QuestionSet = serde_json::from_value(serde_json::json!({ "id": 5, "session": 2, "member": "backend", "ticket": 42, "questions": [] })).unwrap();
        model.apply(Update::Event(Event::QuestionsAsked { squad: "acme".into(), questions: set }), T0);
        assert!(matches!(&model.take_alerts()[..], [.., Alert::Decision { session: 12, .. }]));
        // Its conversation so far stays above the new one's, until the daemon's comes.
        let blocks = model.conversation(false).blocks;
        assert!(matches!(&blocks[..], [crate::convo::Block::User(t), crate::convo::Block::Reply { .. }, crate::convo::Block::Moved { from: Engine::Claude, to: Engine::Codex, session: 12, .. }] if t == "로그인 횟수 제한해 줘"), "{blocks:#?}");
        // Seen again after a restart: only the open session, its move in the snapshot.
        let mut again = Model::new("acme");
        again.selected = Some(2);
        let snapshot = Snapshot { squad: "acme".into(), sessions: vec![session(1, "pm", "pm", SessionState::Ready), session(12, "backend", "backend", SessionState::Ready)], hand_overs: vec![moved(2, 12, (Engine::Claude, Engine::Codex), Some(42))], ..Default::default() };
        again.apply(Update::Attached(Hello { version: "x".into(), snapshot, features: Vec::new() }), T0);
        assert_eq!(again.team(), [1, 12]);
        assert_eq!(again.moves_into(12).len(), 1);
        assert_eq!(again.selected, Some(12), "the window was on its old session: on the one it carries on in, not the PM");
    }

    #[test]
    fn the_conversations_before_moves_stack_above_in_order_each_move_a_line_and_search_reaches_them() {
        use crate::convo::Block;
        let mut model = Model::new("acme");
        let mut backend = session(3, "backend", "backend", SessionState::Ready);
        backend.recent = vec![person("세 번째: 다시 Claude"), reply("이어서 할게요")];
        // Claude, then Codex, then Claude again.
        let moves = vec![moved(29, 30, (Engine::Claude, Engine::Codex), None), moved(30, 3, (Engine::Codex, Engine::Claude), Some(42))];
        let snapshot = Snapshot { squad: "acme".into(), sessions: vec![session(1, "pm", "pm", SessionState::Ready), backend], hand_overs: moves, ..Default::default() };
        model.apply(Update::Attached(Hello { version: "x".into(), snapshot, features: Vec::new() }), T0);
        model.select(3);
        // Asked of the daemon once each, oldest first.
        assert_eq!(model.hand_overs_wanted(), [30, 3]);
        assert!(model.hand_overs_wanted().is_empty(), "not asked twice");
        // Before they come: the lines, where they will be.
        let kinds = |m: &Model| m.conversation(false).blocks.iter().map(|b| match b { Block::User(t) => format!("you: {t}"), Block::Reply { text, first, .. } => format!("reply{}: {text}", if *first { " (named)" } else { "" }), Block::Moved { from, to, .. } => format!("{from:?}→{to:?}"), other => format!("{other:?}") }).collect::<Vec<_>>();
        assert_eq!(kinds(&model), ["Claude→Codex", "Codex→Claude", "you: 세 번째: 다시 Claude", "reply (named): 이어서 할게요"]);
        let back = |session: SessionId, lines: Vec<Entry>| Update::Event(Event::HandOver { squad: "acme".into(), session, packet: format!("[equipe] You are backend ({session})"), lines_at: vec![None; lines.len()], lines });
        // Answered in any order: shown in the order they were said.
        model.apply(back(3, vec![person("두 번째: Codex에서"), reply("Codex에서 했어요")]), T0);
        model.apply(back(30, vec![person("첫 번째: Claude에서"), reply("Claude에서 했어요")]), T0);
        assert_eq!(
            kinds(&model),
            ["you: 첫 번째: Claude에서", "reply (named): Claude에서 했어요", "Claude→Codex", "you: 두 번째: Codex에서", "reply: Codex에서 했어요", "Codex→Claude", "you: 세 번째: 다시 Claude", "reply: 이어서 할게요"],
            "one member speaking throughout, named once"
        );
        // ⌘F finds words of every part, the lines between them too.
        let found: Vec<String> = model.conversation(false).blocks.iter().filter_map(Block::searchable).collect();
        assert!(found.iter().any(|t| t.contains("첫 번째")) && found.iter().any(|t| t.contains("두 번째")), "{found:?}");
        assert!(found.iter().any(|t| t == "Claude에서 Codex로 옮겼어요"), "{found:?}");
        // The packet each one opened with, kept to show.
        assert_eq!(model.handed[&3].packet, "[equipe] You are backend (3)");
        // The header's engine history: when, why, and whether mid-ticket.
        let history = model.engine_history(3);
        assert_eq!(history.len(), 2);
        assert!(history[0].starts_with("Claude → Codex · ") && history[0].ends_with(" · 직접 요청함 · 작업 사이"), "{history:?}");
        assert!(history[1].starts_with("Codex → Claude · ") && history[1].ends_with(" · Codex 사용량을 다 씀 · 작업 중, T-42 넘김"), "{history:?}");
        // A ticket's work, a conversation with the PM: their own, not stitched.
        assert!(model.engine_history(1).is_empty());
        model.select(1);
        assert!(!model.conversation(false).blocks.iter().any(|b| matches!(b, Block::Moved { .. })));
    }

    #[test]
    fn the_line_where_a_member_moved_and_its_history_read_in_every_language() {
        use equipe_core::i18n::Lang;
        let keys = ["moved.divider", "moved.divider_same", "moved.see", "moved.packet_name", "moved.packet_gone", "moved.history", "moved.line", "moved.why_person", "moved.why_pace", "moved.why_out", "moved.why_back", "moved.mid_ticket", "moved.between", "moved.packet_note"];
        for lang in Lang::ALL {
            for key in keys {
                assert!(crate::i18n::of(lang).own(key).is_some_and(|w| !w.trim().is_empty()), "{lang:?} {key}");
            }
            let line = crate::i18n::of(lang).fill("moved.divider", &[("from", "Claude".into()), ("to", "Codex".into())]);
            assert!(line.contains("Claude") && line.contains("Codex") && !line.contains('{'), "{lang:?}: {line}");
        }
        let en = crate::i18n::of(Lang::En);
        assert_eq!(en.fill("moved.divider", &[("from", "Claude".into()), ("to", "Codex".into())]), "Moved from Claude to Codex");
        assert_eq!(en.get("moved.see"), "See what was handed over");
        assert_eq!(moved_words(Engine::Claude, Engine::Codex), "Claude에서 Codex로 옮겼어요");
        assert_eq!(moved_words(Engine::Claude, Engine::Claude), "Claude에서 새로 이어 가요", "the other engine couldn't start it");
        assert_eq!(packet_name(&moved(2, 12, (Engine::Claude, Engine::Codex), None)), "backend — Codex로 넘긴 내용");
    }

    #[test]
    fn events_move_a_member_between_states() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);

        assert!(model.apply(Update::Event(Event::WorkStarted { session: 1, ticket: 5, title: "t".into(), project: "/p".into(), workspace: None, of: None }), T0));
        assert_eq!(model.status(&model.members[0]), Status::Working { ticket: Some(5), verb: Verb::Thinking });
        model.apply(Update::Event(Event::ToolUse { session: 1, tool: "Read".into(), target: None, label: None, background: false }), T0);
        assert_eq!(model.status(&model.members[0]), Status::Working { ticket: Some(5), verb: Verb::Reading });
        model.apply(Update::Event(Event::TurnEnded { session: 1, outcome: equipe_core::protocol::TurnOutcome::Completed, usage: None }), T0);
        assert!(matches!(model.status(&model.members[0]), Status::Ready { ticket: Some(5), .. }));
        model.apply(Update::Event(Event::SessionClosed { session: 1 }), T0);
        assert_eq!(model.status(&model.members[0]), Status::Closed);
    }

    #[test]
    fn a_permission_request_marks_the_member_until_it_is_answered() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "backend", "backend", SessionState::Working)]), T0);
        model.apply(Update::Event(Event::ApprovalRequested { squad: "acme".into(), approval: approval(7, 2) }), T0);
        assert_eq!(model.status(&model.members[1]), Status::NeedsYou(Some(9)));
        model.apply(Update::Event(Event::ApprovalResolved { squad: "acme".into(), approval: 7, decision: equipe_core::protocol::Decision::Allow }), T0);
        assert!(matches!(model.status(&model.members[1]), Status::Working { .. }));
    }

    #[test]
    fn a_ticket_put_down_for_the_person_marks_its_owner() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(2, "backend", "backend", SessionState::Ready)]), T0);
        let ticket: Ticket = serde_json::from_value(serde_json::json!({"id": 3, "title": "t", "body": "", "status": "waiting", "owner": "backend", "assignee": null, "project": null, "depends_on": [], "branch": null, "created_by": "pm", "note": null})).unwrap();
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket }), T0);
        assert_eq!(model.status(&model.members[0]), Status::NeedsYou(Some(3)));
        assert_eq!(model.needs_you(), vec![(Section::Waiting, Need::Ticket(3))]);
    }

    #[test]
    fn nemotron_reviews_come_with_the_snapshot_and_as_they_arrive() {
        use equipe_core::protocol::review::{CodeReview, ReviewVerdict};
        let review = |ticket, verdict| CodeReview { ticket, model: "nvidia/mock".into(), verdict, summary: "s".into(), ..Default::default() };
        let mut model = Model::new("acme");
        let snapshot = Snapshot { squad: "acme".into(), reviews: vec![review(3, ReviewVerdict::Risky)], ..Default::default() };
        model.apply(Update::Attached(Hello { version: "x".into(), snapshot, features: Vec::new() }), T0);
        assert_eq!(model.reviews.get(&3).map(|r| r.verdict), Some(ReviewVerdict::Risky));
        let rev = model.board_rev;
        model.apply(Update::Event(Event::CodeReviewed { squad: "acme".into(), review: review(3, ReviewVerdict::LooksGood) }), T0);
        assert_eq!(model.reviews.get(&3).map(|r| r.verdict), Some(ReviewVerdict::LooksGood));
        assert!(model.board_rev > rev, "the peek draws again");
        // Sent back, its review goes: it was of the work before.
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(3, "in_progress", None) }), T0);
        assert!(!model.reviews.contains_key(&3));
        // Another squad's is not this one's.
        model.apply(Update::Event(Event::CodeReviewed { squad: "zeta".into(), review: review(4, ReviewVerdict::Risky) }), T0);
        assert!(!model.reviews.contains_key(&4));
    }

    fn ticket(id: u32, status: &str, note: Option<&str>) -> Ticket {
        serde_json::from_value(serde_json::json!({"id": id, "title": "t", "body": "", "status": status, "owner": "backend", "assignee": null, "project": null, "depends_on": [], "branch": null, "created_by": "pm", "note": note})).unwrap()
    }

    fn with_run(mut t: Ticket, state: &str, lease_expires_at: u64, reason: Option<&str>) -> Ticket {
        t.assignee = Some("backend".into());
        t.execution = serde_json::from_value(serde_json::json!({
            "state": state, "session": 3, "operation": "start:3", "generation": 1, "heartbeat_at": 0, "lease_expires_at": lease_expires_at, "reason": reason
        }))
        .ok()
        .map(Box::new);
        t
    }

    #[test]
    fn a_tickets_run_reads_the_same_on_the_board_the_sidebar_and_the_ticket() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "backend", "backend", SessionState::Working)]), T0);
        model.unix = 1_000;
        let stalled = with_run(ticket(3, "in_progress", None), "stalled", 0, Some(stall_reason::LEASE_EXPIRED));
        let idle = with_run(ticket(4, "in_progress", None), "active", 2_000, None);
        let queued = Ticket { status: TicketStatus::Todo, ..with_run(ticket(5, "todo", None), "queued", 0, None) };
        let old = ticket(6, "in_progress", None);
        model.tickets = vec![stalled.clone(), idle.clone(), queued.clone(), old.clone()];
        // The protocol's one reading; backend has no turn on T-4, so it is paused.
        assert_eq!(model.run_view(&stalled), Some(RunView::Stalled));
        assert_eq!(model.run_view(&idle), Some(RunView::Paused));
        assert_eq!(model.run_view(&queued), Some(RunView::Queued));
        assert_eq!(model.run_view(&old), None, "an older daemon keeps no runs: nothing new is said");
        // At work on it: active, and no word beyond in progress.
        model.apply(Update::Event(Event::WorkStarted { session: 2, ticket: 4, title: "t".into(), project: "/p".into(), workspace: None, of: None }), T0);
        assert_eq!(model.run_view(&idle), Some(RunView::Active));
        assert_eq!(model.state_word_of(&idle), state_word(&idle));
        assert_eq!(model.run_reason(&idle), None);
        // The words each screen shows, and why.
        assert_eq!(model.state_word_of(&stalled), "실행 멈춤");
        assert_eq!(model.state_word_of(&queued), "다시 대기 중");
        assert!(model.run_reason(&stalled).is_some_and(|r| r.contains("제출이나 요청 없이")), "{:?}", model.run_reason(&stalled));
        assert_eq!(stall_reason_words(Some("something_new")), stall_reason_words(None), "a code this screen doesn't know is said plainly");
        // A run equipe paused says why, and what it goes on with.
        let pause = |why, moves_to, cause: Option<&str>| RunPause { why, engine: Some(Engine::Claude), resumes_at: Some(10_000), moves_to, cause: cause.map(str::to_owned), attempt: 1 };
        assert!(pause_words(&pause(PauseWhy::EngineLimit, Some(Engine::Codex), None), 100).contains("Codex"));
        assert!(pause_words(&pause(PauseWhy::EngineLimit, None, None), 100).contains("Claude"));
        assert!(pause_words(&pause(PauseWhy::Retrying, None, Some("disk full")), 100).contains("disk full"));
        assert!(pause_words(&pause(PauseWhy::SquadPaused, None, Some("disk full")), 100).contains("disk full"));
        assert!(pause_words(&pause(PauseWhy::SignIn, None, None), 100).contains("Claude"));
        let mut limited = stalled.clone();
        if let Some(run) = limited.execution.as_mut() {
            run.state = equipe_core::protocol::ExecutionState::Active;
            run.pause = Some(pause(PauseWhy::EngineLimit, Some(Engine::Codex), None));
        }
        assert!(model.run_reason(&limited).is_some_and(|r| r.contains("Codex")), "{:?}", model.run_reason(&limited));
        // Only the stalled one waits for the person — in Needs you, and so on the sidebar's count.
        assert_eq!(model.needs_you(), vec![(Section::Stalled, Need::Ticket(3))]);
        assert_eq!(model.needs_by_project().values().sum::<usize>(), 1);
        for lang in equipe_core::i18n::Lang::ALL {
            for key in ["run.paused", "run.stalled", "run.queued", "state.section_stalled", "recover.resume", "recover.requeue", "recover.reassign", "recover.kept", "run.reason_lease_expired", "run.pause_limit", "run.pause_limit_at", "run.pause_limit_moves", "run.pause_retry", "run.pause_squad", "run.pause_sign_in"] {
                assert!(crate::i18n::of(lang).own(key).is_some_and(|w| !w.trim().is_empty()), "{lang:?} {key}");
            }
        }
    }

    #[test]
    fn a_run_that_waited_on_the_person_past_its_grace_is_in_needs_you_with_what_it_waited_for() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "backend", "backend", SessionState::Ready)]), T0);
        model.unix = 1_000;
        let mut waited = with_run(ticket(3, "in_progress", None), "stalled", 0, Some(stall_reason::WAITED_ON_PERSON));
        if let Some(run) = waited.execution.as_mut() {
            run.waited_for = Some("Open the settings page (example.com)".into());
        }
        model.tickets = vec![waited.clone()];
        assert_eq!(model.needs_you(), vec![(Section::Stalled, Need::Ticket(3))]);
        assert!(model.run_reason(&waited).is_some_and(|r| r.contains("Open the settings page (example.com)")), "{:?}", model.run_reason(&waited));
        for lang in equipe_core::i18n::Lang::ALL {
            assert!(crate::i18n::of(lang).own("run.reason_waited_on_person").is_some_and(|w| w.contains("{what}")), "{lang:?}");
        }
    }

    #[test]
    fn a_ticket_missing_from_the_snapshot_is_found_again_by_its_lookup_and_only_a_real_absence_reads_not_found() {
        let mut model = Model::new("acme");
        let tickets = |ids: &[u32]| Update::Attached(Hello { version: "x".into(), snapshot: Snapshot { squad: "acme".into(), tickets: ids.iter().map(|i| ticket(*i, "todo", None)).collect(), ..Default::default() }, features: Vec::new() });
        // The first snapshot lacks T-513, which the board has.
        model.apply(tickets(&[1]), T0);
        assert!(model.tickets.iter().all(|t| t.id != 513) && !model.absent.contains(&513), "not yet asked: not 'gone'");
        // The daemon's answer to the lookup: the ticket, then its record. Mended without a reattach.
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(513, "review", None) }), T0);
        model.apply(Update::Event(Event::TicketHistory { squad: "acme".into(), ticket: 513, entries: Vec::new() }), T0);
        assert!(model.tickets.iter().any(|t| t.id == 513) && !model.absent.contains(&513));
        // A number the board never had: the record comes alone, and that is "Not found".
        model.apply(Update::Event(Event::TicketHistory { squad: "acme".into(), ticket: 999, entries: Vec::new() }), T0);
        assert!(model.absent.contains(&999));
        // It turns up later (created): found, no longer absent.
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(999, "todo", None) }), T0);
        assert!(!model.absent.contains(&999) && model.tickets.iter().any(|t| t.id == 999));
        // A snapshot that comes later and stale again lacks 513: the next lookup mends it, absence is forgotten.
        model.apply(Update::Event(Event::TicketHistory { squad: "acme".into(), ticket: 7, entries: Vec::new() }), T0);
        model.apply(tickets(&[1]), T0);
        assert!(model.absent.is_empty() && model.tickets.iter().all(|t| t.id != 513));
    }

    #[test]
    fn a_late_answer_shows_the_ticket_though_the_first_look_got_none() {
        let mut model = Model::new("acme");
        model.apply(Update::Attached(Hello { version: "x".into(), snapshot: Snapshot { squad: "acme".into(), tickets: vec![ticket(1, "todo", None)], ..Default::default() }, features: Vec::new() }), T0);
        // The lookup for T-42 got no answer: nothing said it is gone.
        assert!(!model.absent.contains(&42) && model.tickets.iter().all(|t| t.id != 42));
        // Much later the ticket and its record arrive: the card has its ticket, and nothing reads absent.
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(42, "review", None) }), T0);
        model.apply(Update::Event(Event::TicketHistory { squad: "acme".into(), ticket: 42, entries: Vec::new() }), T0);
        assert!(model.tickets.iter().any(|t| t.id == 42) && !model.absent.contains(&42));
    }

    #[test]
    fn pinned_conversations_are_their_own_list_latest_pin_first_and_unpinning_gives_them_back() {
        let mut model = Model::new("acme");
        model.unix = 1_000;
        let lane = |session, active, pinned, pinned_at| Lane { session, of: 1, project: None, presence: Presence::Ready, verb: Verb::Thinking, kept: true, title: None, active, pinned, pinned_at };
        // 1 is the oldest, pinned first; 2 is newest, not pinned; 3 pinned later than 1; 4 never pinned.
        model.lanes = vec![lane(1, 10, true, 100), lane(2, 900, false, 0), lane(3, 50, true, 200), lane(4, 20, false, 0)];
        let pins = |m: &Model| m.pinned_conversations().iter().map(|l| l.session).collect::<Vec<_>>();
        assert_eq!(pins(&model), [3, 1], "the latest pin first, whatever their last use");
        // A pin made now goes on top.
        model.apply(Update::Event(Event::ConversationPinned { session: 4, pinned: true }), T0);
        assert_eq!(pins(&model), [4, 3, 1]);
        // Letting go returns it to its day group: it is among the rest again.
        model.apply(Update::Event(Event::ConversationPinned { session: 3, pinned: false }), T0);
        assert_eq!(pins(&model), [4, 1]);
        let rest: Vec<u64> = model.conversations().into_iter().filter(|l| !l.pinned).map(|l| l.session).collect();
        assert_eq!(rest, [2, 3], "newest activity first, as before");
    }

    #[test]
    fn conversations_list_newest_activity_first_each_with_its_project_and_a_new_one_on_top() {
        let mut model = Model::new("acme");
        let lane = |session, project: Option<&str>, active| Lane { session, of: 1, project: project.map(str::to_owned), presence: Presence::Ready, verb: Verb::Thinking, kept: true, title: None, active, pinned: false, pinned_at: 0 };
        model.lanes.push(lane(40, None, 100));
        model.lanes.push(lane(41, Some("web"), 300));
        model.lanes.push(lane(42, Some("app"), 200));
        // A lane beside a member's work is not a conversation of the person's.
        model.lanes.push(Lane { kept: false, ..lane(43, None, 900) });
        let order = |m: &Model| m.conversations().iter().map(|l| (l.session, l.project.clone())).collect::<Vec<_>>();
        assert_eq!(order(&model), [(41, Some("web".into())), (42, Some("app".into())), (40, None)], "newest activity first, the project kept with each");
        model.unix = 400;
        model.lanes.push(lane(44, None, model.unix));
        assert_eq!(order(&model)[0], (44, None), "a new conversation is first at once");
        model.draft_conversation(Some("web".into()));
        assert_eq!(model.draft_talk.as_ref().map(|(_, p)| p.clone()), Some(Some("web".into())), "one being started names its project; the sidebar lists it above the rest");
    }

    #[test]
    fn what_waits_is_counted_by_its_project_and_the_counts_add_up() {
        let mut model = Model::new("acme");
        model.projects = vec!["/r/web".into(), "/r/app".into()];
        let in_project = |id, project: &str| Ticket { project: Some(format!("/r/{project}").into()), ..ticket(id, "waiting", None) };
        model.tickets = vec![in_project(3, "web"), in_project(4, "web"), in_project(5, "app")];
        // Asked about T-3 (web); asked in a conversation about app; asked in the PM's own.
        let mut on_web = approval(7, 2);
        on_web.ticket = Some(3);
        let mut in_talk = approval(8, 40);
        in_talk.ticket = None;
        let mut squad_wide = approval(9, 1);
        squad_wide.ticket = None;
        model.lanes.push(Lane { session: 40, of: 1, project: Some("app".into()), presence: Presence::Ready, verb: Verb::Thinking, kept: true, title: None, active: 0, pinned: false, pinned_at: 0 });
        for a in [on_web, in_talk, squad_wide] {
            model.apply(Update::Event(Event::ApprovalRequested { squad: "acme".into(), approval: a }), T0);
        }
        let counts = model.needs_by_project();
        assert_eq!(counts.get(&Some("web".to_owned())), Some(&3), "two tickets and the request on one: {counts:?}");
        assert_eq!(counts.get(&Some("app".to_owned())), Some(&2), "its ticket, and the request in its conversation");
        assert_eq!(counts.get(&None), Some(&1), "the squad's own");
        assert_eq!(counts.values().sum::<usize>(), model.needs_you_count(), "the sidebar's numbers add up to 확인 필요");
    }

    #[test]
    fn a_new_request_or_a_ticket_turning_to_review_or_waiting_is_announced_once() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(2, "backend", "backend", SessionState::Working)]), T0);
        assert!(model.take_alerts().is_empty(), "what the snapshot holds is not news");
        model.apply(Update::Event(Event::ApprovalRequested { squad: "acme".into(), approval: approval(7, 2) }), T0);
        // The same request again changes nothing.
        model.apply(Update::Event(Event::ApprovalRequested { squad: "acme".into(), approval: approval(7, 2) }), T0);
        let tick = |status, note| Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(3, status, note) });
        model.apply(tick("in_progress", None), T0);
        assert!(model.apply(tick("review", None), T0));
        model.apply(tick("review", None), T0);
        assert!(model.apply(tick("waiting", Some("Waiting on you:\n- [ ] GitHub token")), T0));
        let alerts = model.take_alerts();
        assert_eq!(alerts.len(), 3);
        assert!(matches!(alerts[0], Alert::Approval { .. }));
        assert!(matches!(alerts[1], Alert::Review { ticket: 3, .. }));
        assert!(matches!(alerts[2], Alert::Waiting { ticket: 3, .. }));
        // backend's conversation is on screen: its card says it there, the flash doesn't.
        assert_eq!(model.take_flash().as_deref(), Some("T-3 검토 · 나에게에서 A 수락, R 변경 요청"));
        assert!(model.take_alerts().is_empty());
    }

    #[test]
    fn a_wait_elsewhere_is_one_short_line_and_its_card_follows_where_it_was_answered() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "backend", "backend", SessionState::Working)]), T0);
        model.select(1);
        let tick = |status, note: Option<&str>| {
            let mut t = ticket(3, status, note);
            t.assignee = Some("backend".into());
            Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: t })
        };
        model.apply(tick("in_progress", None), T0);
        model.apply(tick("waiting", Some("Waiting on you:\n- [ ] 토큰을 알려 주세요.\n- [ ] 일정을 정해 주세요.")), T0);
        assert_eq!(model.take_flash().as_deref(), Some("T-3 내 차례 — backend가 2가지를 물어요"), "no asks run together, no keys to learn");
        // Answered on another screen: the card learns it as the ticket moves.
        let revision = model.revision;
        model.unix = 1_000;
        model.apply(tick("todo", Some("Resumed: 1. 토큰을 알려 주세요.\n→ ghp_x")), T0);
        assert!(model.revision > revision, "the conversation draws its card again");
        let answered = &model.answers[&3];
        assert_eq!((answered.here, answered.settled, answered.at), (false, true, Some(1_000)));
        assert_eq!(answered.text, "1. 토큰을 알려 주세요.\n→ ghp_x");
        // Asked again, then answered from here.
        model.apply(tick("waiting", Some("Waiting on you:\n- [ ] 다시 알려 주세요.")), T0);
        assert!(!model.answers.contains_key(&3), "a new round");
        model.answer_sent(3, "1. 다시 알려 주세요.\n→ ok".into());
        let t = model.tickets.iter().find(|t| t.id == 3).cloned();
        assert_eq!(crate::yourturn::phase(t.as_ref(), model.answers.get(&3)), crate::yourturn::Phase::Sending);
        model.apply(tick("todo", Some("Resumed: 1. 다시 알려 주세요.\n→ ok")), T0);
        let t = model.tickets.iter().find(|t| t.id == 3).cloned();
        assert_eq!(crate::yourturn::phase(t.as_ref(), model.answers.get(&3)), crate::yourturn::Phase::Answered { here: true });
    }

    #[test]
    fn the_card_lists_reviews_before_waits_and_follows_the_project_in_focus() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![]), T0);
        for t in [ticket(5, "waiting", None), ticket(9, "review", None), ticket(2, "review", None), ticket(1, "in_progress", None)] {
            model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: t }), T0);
        }
        let ids: Vec<u32> = model.for_you_here().iter().map(|t| t.id).collect();
        assert_eq!(ids, [2, 9, 5]);
        model.set_focus(Some("elsewhere".into()));
        assert!(model.for_you_here().is_empty());
    }

    #[test]
    fn the_list_puts_the_pm_first_then_who_needs_you_then_who_works() {
        let mut model = Model::new("acme");
        model.apply(
            hello(vec![
                session(4, "qa", "qa", SessionState::Ready),
                session(3, "frontend", "frontend", SessionState::Working),
                session(2, "backend", "backend", SessionState::Ready),
                session(1, "pm", "pm", SessionState::Ready),
            ]),
            T0,
        );
        model.apply(Update::Event(Event::ApprovalRequested { squad: "acme".into(), approval: approval(1, 2) }), T0);
        assert_eq!(names(&model), ["pm", "backend", "frontend", "qa"]);
    }

    #[test]
    fn going_down_keeps_the_list_and_the_first_time_noticed() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert!(model.apply(Update::Down(Failure::Closed), T0));
        // A later reason is not news, and the time stays the first one.
        assert!(!model.apply(Update::Down(Failure::NoAnswer), T1));
        assert_eq!(model.conn, Conn::Down { reason: Failure::NoAnswer, since: T0, had_snapshot: true });
        assert_eq!(model.members.len(), 1);
        // Back: the snapshot replaces the list.
        model.apply(hello(vec![]), T1);
        assert!(model.members.is_empty());
        assert!(matches!(model.conn, Conn::Connected { .. }));
    }

    #[test]
    fn a_daemon_that_was_never_there_has_no_snapshot() {
        let mut model = Model::new("acme");
        model.apply(Update::Down(Failure::NoAnswer), T0);
        assert!(matches!(model.conn, Conn::Down { had_snapshot: false, .. }));
    }

    #[test]
    fn an_event_that_changes_nothing_in_the_same_minute_draws_nothing() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        // First event stamps the footer: a change.
        assert!(model.apply(Update::Event(Event::Output { session: 1, tokens: 5 }), T0));
        assert!(!model.apply(Update::Event(Event::Output { session: 1, tokens: 9 }), Clock { second: 50, ..T0 }));
        assert!(model.apply(Update::Event(Event::Output { session: 1, tokens: 9 }), T1));
    }

    #[test]
    fn the_pm_is_on_screen_first_and_selecting_a_member_changes_what_shows() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(2, "frontend", "frontend", SessionState::Ready), session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert_eq!(model.selected, Some(1));
        let before = model.revision;
        assert!(model.select(2));
        assert!(model.revision > before, "a draw is due");
        assert!(!model.select(2), "already there");
        assert!(!model.select(99), "nobody by that session");
        assert_eq!(model.selected_member().map(|m| m.name.as_str()), Some("frontend"));
    }

    #[test]
    fn only_what_the_selected_conversation_shows_asks_for_a_draw() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "frontend", "frontend", SessionState::Ready)]), T0);
        // Another member's reply is not on screen: no draw for the text itself.
        let busy = Event::TextDelta { session: 2, text: "x".into() };
        let first = model.apply(Update::Event(busy.clone()), T0);
        assert!(first, "its row says it is writing now");
        assert!(!model.apply(Update::Event(busy), Clock { second: 50, ..T0 }), "more of the same changes nothing the person sees");
        // The selected one's every piece does.
        let delta = |t: &str| Update::Event(Event::TextDelta { session: 1, text: t.into() });
        assert!(model.apply(delta("a"), T0));
        assert!(model.apply(delta("b"), T0));
        assert_eq!(model.convo().unwrap().blocks().len(), 1);
        // The token counter is not a change.
        assert!(!model.apply(Update::Event(Event::Output { session: 1, tokens: 5 }), Clock { second: 50, ..T0 }));
    }

    #[test]
    fn what_waits_on_the_person_shows_from_every_project_and_the_pm_desk_whatever_is_in_focus() {
        // The owner's report: approvals and sign-ins the PM's desk put down for them never showed
        // while a project was in focus — a task in the squad's own folder has no project.
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        model.projects = vec!["/code/site".into(), "/code/app".into()];
        let mut desk = ticket(5, "waiting", Some("Waiting on you:\n- [ ] Sign in to AWS"));
        desk.kind = TicketKind::Task;
        let mut app = ticket(6, "waiting", Some("Waiting on you:\n- [ ] Pick an approval line"));
        app.project = Some("/code/app".into());
        model.tickets = vec![desk, app];
        let everything = vec![(Section::Waiting, Need::Ticket(5)), (Section::Waiting, Need::Ticket(6))];
        assert_eq!(model.needs_you(), everything);
        for focus in ["site", "app"] {
            model.set_focus(Some(focus.into()));
            assert_eq!(model.needs_you(), everything, "in focus: {focus}");
            assert_eq!(model.needs_you_count(), 2, "the squad row's count too");
        }
    }

    #[test]
    fn a_project_in_focus_narrows_the_tickets_not_the_conversation() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        model.projects = vec!["/code/site".into(), "/code/app".into()];
        let mut site = ticket(3, "review", None);
        site.project = Some("/code/site".into());
        let mut app = ticket(4, "todo", None);
        app.project = Some("/code/app".into());
        model.tickets = vec![site, app];
        assert!(model.set_focus(Some("site".into())));
        assert!(!model.set_focus(Some("site".into())));
        assert_eq!(model.viewed(), Some(1));
        assert_eq!(model.needs_you(), vec![(Section::Review, Need::Ticket(3))]);
        assert!(!model.in_focus(&model.tickets[1].clone()));
        model.set_focus(Some("app".into()));
        assert_eq!(model.needs_you(), vec![(Section::Review, Need::Ticket(3))], "what waits on the person shows whatever is in focus");
        assert!(model.set_focus(None));
        assert!(model.in_focus(&model.tickets[1].clone()));
    }

    #[test]
    fn the_sidebar_opens_the_pm_a_tickets_work_or_sends_a_ticket_without_any_to_the_board() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "frontend", "frontend", SessionState::Working)]), T0);
        let mut working = ticket(7, "in_progress", None);
        working.assignee = Some("frontend".into());
        model.tickets = vec![working, ticket(8, "todo", None)];
        model.members[1].ticket = Some(7);
        model.apply(Update::Event(Event::Notice { undo: None, session: 2, text: "── T-7 · Hero — on branch b".into() }), T0);
        model.apply(Update::Event(Event::UserMessage { session: 2, text: "hero work".into(), kept: Vec::new() }), T0);
        assert_eq!(model.team(), [1, 2], "the PM heads the team");
        // A ticket at work: its member's work on it, and what is typed steers it.
        assert!(model.open(Side::Ticket(7)));
        assert_eq!((model.viewed(), model.side_open()), (Some(2), Some(Side::Ticket(7))));
        let plan = crate::compose::plan(&model, "skip the footer", false);
        assert_eq!(plan.commands, vec![equipe_core::protocol::Command::Submit { session: 2, text: "skip the footer".into(), about: Some(None) }]);
        // A ticket with no work to show: the board's to show.
        assert!(!model.open(Side::Ticket(8)));
        assert_eq!(model.opened, None);
        // Back to the PM.
        assert!(model.open(Side::Pm));
        assert_eq!(model.viewed(), Some(1));
    }

    #[test]
    fn a_closed_selection_falls_back_to_the_pm() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "qa", "qa", SessionState::Ready)]), T0);
        model.select(2);
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T1);
        assert_eq!(model.selected, Some(1));
    }

    /// The PM at work on a ticket of its own; the daemon then opens its
    /// conversation (session 77) beside the work.
    fn with_lane() -> Model {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "frontend", "frontend", SessionState::Ready)]), T0);
        model.projects = vec!["/code/site".into(), "/code/app".into()];
        model.apply(Update::Event(Event::UserMessage { session: 1, text: "사이트는?".into(), kept: Vec::new() }), T0);
        model.members[0].ticket = Some(9);
        model.apply(Update::Event(Event::SessionStarted { session: 77, project: "/p".into(), engine: Engine::Claude, model: None, workspace: None, member: Some(Who { role: "pm".into(), name: "pm".into() }), squad: Some("acme".into()) }), T0);
        model.apply(Update::Event(Event::LaneOpened { session: 77, of: 1, project: None, kept: false }), T0);
        model
    }

    #[test]
    fn a_lane_leaves_the_member_list_and_is_what_shows_about_its_project() {
        let mut model = with_lane();
        assert_eq!(names(&model), ["pm", "frontend"], "the lane is no row of its own");
        assert_eq!(model.lanes.len(), 1);
        assert_eq!(model.selected, Some(1));
        assert_eq!(model.viewed(), Some(77));
        model.apply(Update::Event(Event::UserMessage { session: 77, text: "앱은?".into(), kept: Vec::new() }), T0);
        model.apply(Update::Event(Event::TextDelta { session: 77, text: "앱은 괜찮습니다.".into() }), T0);
        // What the member said before, then the lane's own.
        assert_eq!(model.convo().unwrap().blocks().len(), 3);
        // Whatever project is in focus: one conversation.
        model.set_focus(Some("site".into()));
        assert_eq!(model.viewed(), Some(77));
    }

    /// What the conversation on screen draws: its pending bubbles and the
    /// person's own messages, as the chat pane gets them.
    fn on_screen(model: &Model) -> Vec<crate::convo::Block> {
        model.conversation(true).blocks
    }

    #[test]
    fn what_is_said_to_the_pms_lane_at_work_shows_at_once_in_every_slice() {
        // The user's report: the PM's conversation beside its work (a lane)
        // at work; a steer said to it never showed — its events drew nothing,
        // being the lane's, not the selected member's.
        for focus in [None, Some("site".to_owned())] {
            let mut model = with_lane();
            model.set_focus(focus.clone());
            let before = model.revision;
            // As the daemon says it: the PM's desk marks the project the message is about.
            model.apply(Update::Event(Event::Thread { session: 77, project: focus.clone() }), T0);
            assert!(model.apply(Update::Event(Event::UserMessage { session: 77, text: "앱은?".into(), kept: Vec::new() }), T0), "the person's message in the lane is a redraw");
            assert!(model.revision > before, "the chat pane syncs only on a new revision");
            assert!(on_screen(&model).iter().any(|b| matches!(b, crate::convo::Block::User(t) if t == "앱은?")), "their bubble shows at once ({focus:?})");
            let before = model.revision;
            assert!(model.apply(Update::Event(Event::SteerQueued { session: 77, text: "그리고 웹도".into(), project: focus.clone() }), T0), "a steer queued is a redraw");
            assert!(model.revision > before);
            assert!(
                on_screen(&model).iter().any(|b| matches!(b, crate::convo::Block::Pending { text, steer: true, .. } if text == "그리고 웹도")),
                "the pending steer shows ({focus:?}): {:?}",
                on_screen(&model)
            );
            // Read at its next step: the bubble is the conversation's.
            let before = model.revision;
            model.apply(Update::Event(Event::Steered { session: 77, text: "그리고 웹도".into(), kept: Vec::new() }), T0);
            assert!(model.revision > before);
            assert!(!on_screen(&model).iter().any(|b| matches!(b, crate::convo::Block::Pending { .. })));
            // And the lane's reply streams in as it comes.
            let before = model.revision;
            model.apply(Update::Event(Event::TextDelta { session: 77, text: "웹도 봤어요.".into() }), T0);
            assert!(model.revision > before, "a reply streaming in the lane draws");
        }
    }

    #[test]
    fn a_lane_at_work_not_in_view_draws_nothing() {
        let mut model = with_lane();
        model.select(2);
        let before = model.revision;
        model.apply(Update::Event(Event::SteerQueued { session: 77, text: "x".into(), project: None }), T0);
        assert_eq!(model.revision, before, "another conversation's steer doesn't redraw this one");
    }

    #[test]
    fn the_member_row_reads_how_many_conversations_work_at_once() {
        let mut model = with_lane();
        // The lane is at work (the PM too, in site): two at once.
        model.apply(Update::Event(Event::UserMessage { session: 77, text: "앱은?".into(), kept: Vec::new() }), T0);
        assert_eq!(model.at_once(&model.members[0]), 2);
        // Only the lane at work: the member counts as working too.
        model.apply(Update::Event(Event::TurnEnded { session: 1, outcome: equipe_core::protocol::TurnOutcome::Completed, usage: None }), T0);
        assert_eq!(model.at_once(&model.members[0]), 1);
        assert!(matches!(model.status(&model.members[0]), Status::Working { .. }));
        model.apply(Update::Event(Event::TurnEnded { session: 77, outcome: equipe_core::protocol::TurnOutcome::Completed, usage: None }), T0);
        assert!(matches!(model.status(&model.members[0]), Status::Ready { .. }));
    }

    #[test]
    fn stopping_reaches_only_the_conversation_in_view() {
        let mut model = with_lane();
        model.apply(Update::Event(Event::UserMessage { session: 77, text: "앱은?".into(), kept: Vec::new() }), T0);
        assert_eq!((model.viewed(), model.viewed_presence()), (Some(77), Some(Presence::Working)));
        // Without its conversation beside, the PM at work on its ticket is free to talk: one would open.
        model.apply(Update::Event(Event::SessionClosed { session: 77 }), T0);
        assert_eq!((model.viewed(), model.viewed_presence()), (Some(1), Some(Presence::Ready)));
        assert!(model.opens_lane());
    }

    #[test]
    fn a_lane_that_closes_goes_back_into_its_member() {
        let mut model = with_lane();
        model.apply(Update::Event(Event::UserMessage { session: 77, text: "앱은?".into(), kept: Vec::new() }), T0);
        model.apply(Update::Event(Event::TextDelta { session: 77, text: "괜찮습니다.".into() }), T0);
        model.apply(Update::Event(Event::TurnEnded { session: 77, outcome: equipe_core::protocol::TurnOutcome::Completed, usage: None }), T0);
        model.apply(Update::Event(Event::SessionClosed { session: 77 }), T0);
        assert!(model.lanes.is_empty());
        assert!(!model.convos.contains_key(&77));
        assert_eq!(model.members.len(), 2);
        assert!(model.members.iter().all(|m| m.presence != Presence::Closed), "a lane closing is not a member leaving");
        // What was said in it stays, in the member's one conversation.
        assert_eq!(model.viewed(), Some(1));
        let shown = model.convo().unwrap().shown();
        assert!(shown.iter().any(|e| matches!(e.as_ref(), Entry::User { text, .. } if text == "앱은?")), "{shown:?}");
        assert!(shown.iter().any(|e| matches!(e.as_ref(), Entry::User { text, .. } if text == "사이트는?")));
    }

    #[test]
    fn a_snapshot_keeps_lanes_apart_from_members() {
        let mut lane = session(9, "pm", "pm", SessionState::Working);
        lane.lane = Some(equipe_core::protocol::Lane { of: 1, project: Some("app".into()), kept: false, active: 0, pinned: false, pinned_at: 0 });
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), lane]), T0);
        assert_eq!(model.members.len(), 1);
        assert_eq!(model.lanes.len(), 1);
        assert_eq!(model.at_once(&model.members[0]), 1);
        model.set_focus(Some("app".into()));
        assert_eq!(model.viewed(), Some(9));
        // Whatever project is in focus, it is the one shown.
        model.set_focus(Some("site".into()));
        assert_eq!(model.viewed(), Some(9));
    }

    fn subs(model: &Model, member: SessionId) -> Vec<(SessionId, String, Option<String>)> {
        model.subagents_of(member).into_iter().map(|(s, sub)| (s, sub.what.clone(), sub.step.clone())).collect()
    }

    #[test]
    fn a_members_subagents_start_step_and_end_under_it_and_each_is_a_redraw() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "frontend", "frontend", SessionState::Working)]), T0);
        // Not the conversation on screen, yet the sidebar draws again each time.
        assert!(model.apply(Update::Event(Event::SubagentStarted { session: 2, id: "a".into(), what: "Read the logs".into(), brief: String::new() }), T0));
        assert!(model.apply(Update::Event(Event::SubagentStarted { session: 2, id: "b".into(), what: "Run the tests".into(), brief: String::new() }), T0));
        assert!(model.apply(Update::Event(Event::SubagentStep { session: 2, id: "b".into(), step: "Bash cargo test".into() }), T0));
        assert_eq!(subs(&model, 2), [(2, "Read the logs".into(), None), (2, "Run the tests".into(), Some("Bash cargo test".into()))]);
        assert!(subs(&model, 1).is_empty());
        assert!(model.apply(Update::Event(Event::SubagentEnded { session: 2, id: "a".into(), result: None, failed: false }), T0));
        assert_eq!(subs(&model, 2), [(2, "Run the tests".into(), Some("Bash cargo test".into()))]);
        // Someone else's subagent ending changes nothing here.
        assert!(!model.apply(Update::Event(Event::SubagentEnded { session: 2, id: "zz".into(), result: None, failed: false }), T0));
    }

    #[test]
    fn attaching_again_shows_the_subagents_at_work_now_and_not_those_that_ended_meanwhile() {
        let mut model = Model::new("acme");
        let mut frontend = session(2, "frontend", "frontend", SessionState::Working);
        frontend.subagents = vec![SubagentInfo { id: "a".into(), what: "Read the logs".into(), step: Some("Grep error".into()), secs: 30, ..Default::default() }];
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), frontend.clone()]), T0);
        assert_eq!(subs(&model, 2), [(2, "Read the logs".into(), Some("Grep error".into()))]);
        let (_, sub) = model.subagents_of(2)[0];
        assert!(sub.since.elapsed() >= Duration::from_secs(30), "its clock picks up where the daemon's was");
        // The link went down; meanwhile one handed back and another started.
        model.apply(Update::Down(Failure::Closed), T0);
        frontend.subagents = vec![SubagentInfo { id: "c".into(), what: "Compare flows".into(), step: None, secs: 2, ..Default::default() }];
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), frontend]), T0);
        assert_eq!(subs(&model, 2), [(2, "Compare flows".into(), None)]);
    }

    #[test]
    fn a_lanes_subagents_are_its_members_oldest_first() {
        let mut model = with_lane();
        model.apply(Update::Event(Event::SubagentStarted { session: 1, id: "a".into(), what: "own".into(), brief: String::new() }), T0);
        std::thread::sleep(Duration::from_millis(2));
        model.apply(Update::Event(Event::SubagentStarted { session: 77, id: "b".into(), what: "lane's".into(), brief: String::new() }), T0);
        assert_eq!(subs(&model, 1), [(1, "own".into(), None), (77, "lane's".into(), None)]);
    }

    #[test]
    fn a_members_subagents_to_look_into_are_those_at_work_and_those_handed_back() {
        let mut model = with_lane();
        model.apply(Update::Event(Event::SubagentStarted { session: 1, id: "a".into(), what: "own".into(), brief: String::new() }), T0);
        std::thread::sleep(Duration::from_millis(2));
        model.apply(Update::Event(Event::SubagentStarted { session: 77, id: "b".into(), what: "lane's".into(), brief: String::new() }), T0);
        model.apply(Update::Event(Event::SubagentEnded { session: 1, id: "a".into(), result: Some("done".into()), failed: false }), T0);
        let all: Vec<&str> = model.subagents_all(1).into_iter().map(|(_, s)| s.id.as_str()).collect();
        assert_eq!(all, ["a", "b"], "the one that handed back stays, in the order they started");
        assert_eq!(subs(&model, 1).len(), 1, "the sidebar lists only those at work");
    }

    fn needs_model() -> Model {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "backend", "backend", SessionState::Working)]), T0);
        let mut merged_not = ticket(9, "done", None);
        merged_not.branch = Some("b".into());
        merged_not.merged = Some(false);
        let mut unblocker = ticket(6, "review", None);
        unblocker.branch = Some("b6".into());
        let mut blocked = ticket(7, "todo", None);
        blocked.depends_on = vec![6];
        model.tickets = vec![ticket(5, "review", None), unblocker, blocked, ticket(4, "proposed", None), ticket(3, "waiting", None), merged_not, ticket(2, "in_progress", None), ticket(1, "done", None)];
        model.approvals.push(approval(11, 2));
        model
    }

    #[test]
    fn a_members_questions_wait_under_their_own_heading_mark_it_and_go_once_answered_anywhere() {
        use equipe_core::protocol::decide::{Choice, Question, QuestionSet};
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "backend", "backend", SessionState::Working)]), T0);
        model.take_alerts();
        let q = Question { question: "Which?".into(), header: String::new(), options: vec![Choice { label: "a".into(), description: String::new(), ..Choice::default() }, Choice { label: "b".into(), description: String::new(), ..Choice::default() }], multi_select: false, ..Question::default() };
        let set = QuestionSet { id: 40, session: 2, member: "backend".into(), ticket: None, questions: vec![q.clone(), q], asked_at: 1, review: false, retro: None };
        assert!(model.apply(Update::Event(Event::QuestionsAsked { squad: "acme".into(), questions: set.clone() }), T0), "the card shows: a redraw");
        assert_eq!(model.take_alerts(), vec![Alert::Decision { session: 2, member: "backend".into(), count: 2 }]);
        // Another squad's, or the same again: nothing.
        model.apply(Update::Event(Event::QuestionsAsked { squad: "other".into(), questions: QuestionSet { id: 41, ..set.clone() } }), T0);
        model.apply(Update::Event(Event::QuestionsAsked { squad: "acme".into(), questions: set.clone() }), T0);
        assert!(model.take_alerts().is_empty());
        let decide: Vec<Need> = model.needs_you().into_iter().filter(|(s, _)| *s == Section::Decide).map(|(_, n)| n).collect();
        assert_eq!(decide, [Need::Questions(40)]);
        assert_eq!(model.needs_you()[0].0, Section::Decide, "right after requests for permission, before tickets");
        assert_eq!(model.status(&model.members[1]), Status::NeedsYou(None));
        // Answered from here: hidden at once; answered anywhere: gone.
        model.asked.sent(40);
        assert!(!model.needs_you().iter().any(|(s, _)| *s == Section::Decide));
        model.asked.forget_sent();
        assert!(model.apply(Update::Event(Event::QuestionsClosed { squad: "acme".into(), id: 40, answers: None }), T0), "answered on another screen: it goes, live");
        assert!(model.asked.ids().is_empty());
        assert!(matches!(model.status(&model.members[1]), Status::Working { .. }));
    }

    #[test]
    fn the_question_the_pm_just_asked_in_reply_comes_first_in_its_conversation_and_needs_you_puts_blocked_work_first() {
        use equipe_core::protocol::decide::{Choice, Question, QuestionSet};
        // The PM and backend at work; ticket 2 in progress, ticket 1 done.
        let mut model = needs_model();
        let day = 86_400;
        let now = 40 * day;
        model.unix = now;
        let q = Question { question: "Which?".into(), options: vec![Choice { label: "a".into(), ..Choice::default() }, Choice { label: "b".into(), ..Choice::default() }], ..Question::default() };
        let set = |id: u64, member: &str, session: SessionId, ticket: Option<u32>, ago: u64| QuestionSet { id, session, member: member.into(), ticket, questions: vec![q.clone()], asked_at: now - ago, review: false, retro: None };
        // backend's two first, as asked: one on ticket 2 (in progress), one on 1 (done) — then the PM's, nine days back to now.
        model.asked.load(vec![set(50, "backend", 2, Some(1), 5 * day), set(51, "backend", 2, Some(2), 2 * day), set(52, "pm", 1, None, 9 * day), set(53, "pm", 1, None, day), set(54, "backend", 2, Some(1), 3600)]);
        // The person speaks to the PM; the PM asks in reply.
        model.select(1);
        model.unix = now + 10;
        model.apply(Update::Event(Event::UserMessage { session: 1, text: "Let's do office hours".into(), kept: Vec::new() }), T0);
        model.unix = now + 20;
        model.apply(Update::Event(Event::QuestionsAsked { squad: "acme".into(), questions: QuestionSet { asked_at: now + 20, ..set(55, "pm", 1, None, 0) } }), T0);
        let here: Vec<u64> = model.questions_here().iter().map(|(s, _)| s.id).collect();
        assert_eq!(here, [55, 53, 51, 54, 50, 52], "the reply on top, the PM's own, the team's (work held up first), the older ones last");
        assert_eq!(model.questions_here()[0].1, crate::decide::Rank::Reply);
        // In backend's conversation, only its own: the newest it asked there first.
        model.select(2);
        let here: Vec<u64> = model.questions_here().iter().map(|(s, _)| s.id).collect();
        assert_eq!(here, [54, 51, 50], "its newest there stands for the reply: nothing heard from the person here");
        // Needs you: the one holding work up (ticket 2 in progress) first, then the newest; the older last.
        let decide: Vec<Need> = model.needs_you().into_iter().filter(|(s, _)| *s == Section::Decide).map(|(_, n)| n).collect();
        assert_eq!(decide, [51, 55, 54, 53, 50, 52].map(Need::Questions));
    }

    #[test]
    fn a_change_to_the_team_waits_to_be_decided_and_goes_once_decided_anywhere() {
        use equipe_core::protocol::team::{Change, TeamChange};
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready), session(2, "mobile", "mobile", SessionState::Working)]), T0);
        model.take_alerts();
        let change = TeamChange {
            id: 70,
            change: Change::Add,
            role: "mobile".into(),
            count: 1,
            member: None,
            engine: None,
            model: None,
            effort: None,
            reason: "T-7 waits".into(),
            unblocks: vec![7],
            by: "pm".into(),
            session: 1,
            proposed_at: 1,
            busy_on: None,
        };
        assert!(model.apply(Update::Event(Event::TeamChangeProposed { squad: "acme".into(), change: change.clone() }), T0), "the card shows: a redraw");
        assert_eq!(model.take_alerts(), vec![Alert::Decision { session: 1, member: "pm".into(), count: 1 }]);
        model.apply(Update::Event(Event::TeamChangeProposed { squad: "other".into(), change: TeamChange { id: 71, ..change.clone() } }), T0);
        model.apply(Update::Event(Event::TeamChangeProposed { squad: "acme".into(), change: change.clone() }), T0);
        assert!(model.take_alerts().is_empty(), "another squad's, or the same again: nothing");
        let decide: Vec<Need> = model.needs_you().into_iter().filter(|(s, _)| *s == Section::Decide).map(|(_, n)| n).collect();
        assert_eq!(decide, [Need::Team(70)], "결정 필요");
        // Approved here: the person's command, and hidden at once; decided anywhere: gone, live.
        assert_eq!(model.team.decide("acme", 70, true), Some(Command::ApproveTeamChange { squad: "acme".into(), id: 70 }));
        assert!(!model.needs_you().iter().any(|(_, n)| *n == Need::Team(70)));
        model.team.forget_sent();
        assert!(model.apply(Update::Event(Event::TeamChangeClosed { squad: "acme".into(), id: 70, approved: true, members: vec!["mobile-2".into()] }), T0));
        assert!(model.team.ids().is_empty());
    }

    #[test]
    fn a_routine_proposed_waits_to_be_turned_on_and_goes_once_decided_anywhere() {
        use equipe_core::protocol::routines::{Routine, RoutineProposal, Schedule};
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        model.take_alerts();
        let proposal = RoutineProposal {
            id: 9,
            routine: Routine { id: 0, title: "주간 보고".into(), prompt: "정리해 주세요".into(), when: Schedule::Daily { hour: 18, minute: 30 }, on: true, last_run: None, next_run: None },
            reason: String::new(),
            by: "pm".into(),
            session: 1,
            proposed_at: 1,
        };
        assert!(model.apply(Update::Event(Event::RoutineProposed { squad: "acme".into(), proposal: proposal.clone() }), T0), "the card shows: a redraw");
        assert_eq!(model.take_alerts(), vec![Alert::Decision { session: 1, member: "pm".into(), count: 1 }]);
        model.apply(Update::Event(Event::RoutineProposed { squad: "other".into(), proposal: RoutineProposal { id: 10, ..proposal.clone() } }), T0);
        model.apply(Update::Event(Event::RoutineProposed { squad: "acme".into(), proposal: proposal.clone() }), T0);
        assert!(model.take_alerts().is_empty(), "another squad's, or the same again: nothing");
        let decide: Vec<Need> = model.needs_you().into_iter().filter(|(s, _)| *s == Section::Decide).map(|(_, n)| n).collect();
        assert_eq!(decide, [Need::Routine(9)], "결정 필요");
        assert_eq!(model.routine_asks.decide("acme", 9, true), Some(Command::ApproveRoutine { squad: "acme".into(), id: 9 }));
        assert!(!model.needs_you().iter().any(|(_, n)| *n == Need::Routine(9)));
        model.routine_asks.forget_sent();
        assert!(model.apply(Update::Event(Event::RoutineProposalClosed { squad: "acme".into(), id: 9, approved: true }), T0));
        assert!(model.routine_asks.ids().is_empty());
    }

    #[test]
    fn an_empty_board_wakes_the_pm_after_a_day_unless_turned_off() {
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert_eq!(model.idle_wake_hours, 24, "an older daemon says nothing: the default");
        assert!(model.apply(Update::Event(Event::IdleWakeChanged { squad: "acme".into(), hours: 0 }), T0));
        assert_eq!(model.idle_wake_hours, 0);
        model.apply(Update::Event(Event::IdleWakeChanged { squad: "other".into(), hours: 24 }), T0);
        assert_eq!(model.idle_wake_hours, 0, "another squad's");
    }

    #[test]
    fn how_the_squad_escalates_follows_the_daemon_and_an_escalation_becomes_one_notice() {
        use equipe_core::protocol::importance::{Notice, NoticeItem, NoticeKind, NotifySettings, Only};
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert_eq!(model.notify, NotifySettings::default(), "an older daemon says nothing: the default");
        let mine = NotifySettings { only: Only::Urgent, ..NotifySettings::default() };
        assert!(model.apply(Update::Event(Event::NotifyChanged { squad: "acme".into(), settings: mine.clone() }), T0));
        assert_eq!(model.notify, mine);
        model.apply(Update::Event(Event::NotifyChanged { squad: "other".into(), settings: NotifySettings::default() }), T0);
        assert_eq!(model.notify, mine, "another squad's");
        let item = NoticeItem { ticket: Some(7), title: "AWS sign-in".into(), level: 2, blocks: 5, priority: None, holds_deploy: false, waited_secs: 7200, missed: 0 };
        let notice = Notice { kind: NoticeKind::Escalation, items: vec![item], phone: true };
        model.take_alerts();
        model.apply(Update::Event(Event::Escalated { squad: "acme".into(), notice: notice.clone() }), T0);
        model.apply(Update::Event(Event::Escalated { squad: "other".into(), notice: notice.clone() }), T0);
        assert_eq!(model.take_alerts(), vec![Alert::Escalated { notice }], "told once, for this squad only");
    }

    #[test]
    fn how_many_subagents_a_member_runs_at_once_shows_and_follows_the_daemon() {
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert_eq!(model.subagents_at_once, None, "an older daemon says nothing: each engine's own");
        assert!(model.apply(Update::Event(Event::SubagentsAtOnceChanged { squad: "acme".into(), at_once: Some(4) }), T0));
        assert_eq!(model.subagents_at_once, Some(4));
        model.apply(Update::Event(Event::SubagentsAtOnceChanged { squad: "other".into(), at_once: Some(40) }), T0);
        assert_eq!(model.subagents_at_once, Some(4), "another squad's");
        assert!(model.apply(Update::Event(Event::SubagentsAtOnceChanged { squad: "acme".into(), at_once: None }), T0));
        assert_eq!(model.subagents_at_once, None, "back to each engine's own");
    }

    #[test]
    fn parallel_work_shows_and_follows_the_daemon_and_an_older_one_reads_as_auto() {
        use equipe_core::protocol::lanes::Parallel;
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert_eq!(model.parallel, Parallel::default(), "an older daemon says nothing: auto");
        assert!(model.apply(Update::Event(Event::ParallelChanged { squad: "acme".into(), parallel: Parallel::max(8, 20) }), T0));
        assert_eq!(model.parallel, Parallel::max(8, 20));
        model.apply(Update::Event(Event::ParallelChanged { squad: "other".into(), parallel: Parallel::default() }), T0);
        assert_eq!(model.parallel, Parallel::max(8, 20), "another squad's");
        let paced = equipe_core::protocol::lanes::Pacing { engine: Engine::Claude, left: 12, reserve: 15, until: 99, other_engine: false, since: 5 };
        assert!(model.apply(Update::Event(Event::PacingChanged { squad: "acme".into(), pacing: vec![paced] }), T0));
        assert_eq!(model.pacing, vec![paced], "pacing shows as the daemon tells it");
        model.apply(Update::Event(Event::PacingChanged { squad: "other".into(), pacing: vec![] }), T0);
        assert_eq!(model.pacing, vec![paced], "another squad's");
        let snapshot = Snapshot { squad: "acme".into(), parallel: Parallel::max(3, 9), ..Default::default() };
        model.apply(Update::Attached(Hello { version: "x".into(), snapshot, features: Vec::new() }), T0);
        assert_eq!(model.parallel, Parallel::max(3, 9), "the snapshot's on attaching");
    }

    #[test]
    fn model_choice_shows_and_follows_the_daemon_and_an_older_one_reads_as_quality_first() {
        use equipe_core::protocol::tiers::ModelChoice;
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert_eq!(model.model_choice, ModelChoice::QualityFirst, "an older daemon says nothing: the default");
        assert!(model.apply(Update::Event(Event::ModelChoiceChanged { squad: "acme".into(), choice: ModelChoice::Off }), T0));
        assert_eq!(model.model_choice, ModelChoice::Off);
        model.apply(Update::Event(Event::ModelChoiceChanged { squad: "other".into(), choice: ModelChoice::QualityFirst }), T0);
        assert_eq!(model.model_choice, ModelChoice::Off, "another squad's");
    }

    #[test]
    fn who_reviews_the_designers_work_shows_and_follows_the_daemon() {
        use equipe_core::protocol::engines::Reviewer;
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert_eq!(model.design_reviewer, Reviewer::Auto, "an older daemon says nothing: auto");
        assert!(model.apply(Update::Event(Event::DesignReviewerChanged { squad: "acme".into(), reviewer: Reviewer::Same }), T0));
        assert_eq!(model.design_reviewer, Reviewer::Same);
        model.apply(Update::Event(Event::DesignReviewerChanged { squad: "other".into(), reviewer: Reviewer::Other }), T0);
        assert_eq!(model.design_reviewer, Reviewer::Same, "another squad's");
    }

    #[test]
    fn the_squads_signals_come_with_the_snapshot_and_are_replaced_when_they_change() {
        use equipe_core::protocol::signals::{SignalReading, SignalSource, SignalView};
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert!(model.signals.is_empty(), "an older daemon says nothing: none");
        let signal = SignalView {
            project: "site".into(),
            name: "pageviews".into(),
            source: SignalSource::Posthog,
            what: "PostHog 1 · $pageview · 1d".into(),
            expect: "≥ 1".into(),
            every: 3600,
            on: true,
            readings: vec![SignalReading { at: 1, ok: true, value: Some("12".into()), note: None }],
        };
        assert!(model.apply(Update::Event(Event::SignalsChanged { squad: "acme".into(), signals: vec![signal.clone()] }), T0));
        assert_eq!(model.signals, vec![signal.clone()]);
        model.apply(Update::Event(Event::SignalsChanged { squad: "other".into(), signals: Vec::new() }), T0);
        assert_eq!(model.signals.len(), 1, "another squad's");
        let paused = SignalView { on: false, ..signal };
        model.apply(Update::Event(Event::SignalsChanged { squad: "acme".into(), signals: vec![paused.clone()] }), T0);
        assert_eq!(model.signals, vec![paused], "the whole list replaces");
    }

    #[test]
    fn a_card_to_confirm_waits_to_be_decided_announced_only_when_a_member_raised_it() {
        use equipe_core::protocol::accept::{AcceptProposal, FROM_WORDS, Verdict};
        let mut model = needs_model();
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        model.take_alerts();
        let card = AcceptProposal { id: 80, verdict: Verdict::Accept, tickets: vec![7], note: String::new(), summary: String::new(), by: "pm".into(), session: 1, proposed_at: 1 };
        assert!(model.apply(Update::Event(Event::AcceptProposed { squad: "acme".into(), proposal: card.clone() }), T0), "the card shows: a redraw");
        assert_eq!(model.take_alerts(), vec![Alert::Decision { session: 1, member: "pm".into(), count: 1 }]);
        // Raised from the person's own words a moment ago: they know; nothing to announce.
        model.apply(Update::Event(Event::AcceptProposed { squad: "acme".into(), proposal: AcceptProposal { id: 81, by: FROM_WORDS.into(), ..card.clone() } }), T0);
        model.apply(Update::Event(Event::AcceptProposed { squad: "other".into(), proposal: AcceptProposal { id: 82, ..card.clone() } }), T0);
        assert!(model.take_alerts().is_empty());
        let decide: Vec<Need> = model.needs_you().into_iter().filter(|(s, _)| *s == Section::Decide).map(|(_, n)| n).collect();
        assert_eq!(decide, [Need::Accept(80), Need::Accept(81)], "결정 필요");
        assert_eq!(model.accepts.shown_in(1).map(|c| c.id), Some(80));
        // Confirmed here: the person's command, hidden at once; closed anywhere: gone, live.
        assert!(matches!(model.accepts.decide("acme", 80, true, |_| None), Some(Command::ConfirmAccept { id: 80, .. })));
        assert!(!model.needs_you().iter().any(|(_, n)| *n == Need::Accept(80)));
        model.accepts.forget_sent();
        assert!(model.apply(Update::Event(Event::AcceptClosed { squad: "acme".into(), id: 80, confirmed: true, tickets: vec![7] }), T0));
        assert_eq!(model.accepts.ids(), [81]);
    }

    #[test]
    fn a_tickets_plan_is_found_in_its_project_or_where_its_own_path_says() {
        let mut model = needs_model();
        model.projects = vec![PathBuf::from("/p/site")];
        let mut cut = ticket(20, "todo", None);
        assert_eq!(model.ticket_plan(&cut), None, "no plan, no link");
        cut.plan = Some("docs/plans/2026-11-04-sign-in.md".into());
        assert_eq!(model.ticket_plan(&cut), Some(PathBuf::from("/p/site/docs/plans/2026-11-04-sign-in.md")));
        cut.kind = TicketKind::Task;
        cut.project = Some(PathBuf::from("/p/app"));
        assert_eq!(model.ticket_plan(&cut), Some(PathBuf::from("/p/app/docs/plans/2026-11-04-sign-in.md")), "a review is about its plan's project");
        cut.plan = Some("/h/squads/acme/home/docs/plans/2026-11-04-trip.md".into());
        assert_eq!(model.ticket_plan(&cut), Some(PathBuf::from("/h/squads/acme/home/docs/plans/2026-11-04-trip.md")));
    }

    #[test]
    fn what_needs_you_is_one_list_in_one_order() {
        let model = needs_model();
        let sections: Vec<Section> = model.needs_you().iter().map(|(s, _)| *s).collect();
        assert_eq!(sections, [Section::Permission, Section::Waiting, Section::Review, Section::Review, Section::Proposed, Section::NotOnMain]);
        let needs: Vec<Need> = model.needs_you().into_iter().map(|(_, n)| n).collect();
        assert_eq!(needs, [Need::Permission(11), Need::Ticket(3), Need::Ticket(6), Need::Ticket(5), Need::Ticket(4), Need::Ticket(9)], "the review that unblocks work first");
        assert_eq!(model.needs_you_count(), 6);
    }

    #[test]
    fn a_hand_in_in_design_qa_waits_for_the_designer_then_comes_to_the_person() {
        let mut model = needs_model();
        model.take_alerts();
        let five = model.tickets.iter().find(|t| t.id == 5).unwrap().clone();
        let held = Ticket { design_qa: Some(12), ..five.clone() };
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: held.clone() }), T0);
        assert_eq!(state_word(&held), "디자인 QA 중");
        assert_eq!(model.section_of(&held), None, "not the person's yet");
        assert!(!model.for_you_here().iter().any(|t| t.id == 5));
        assert!(!model.take_alerts().iter().any(|a| matches!(a, Alert::Review { ticket: 5, .. })));
        // Passed: the person hears it is ready, as with any hand-in.
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: five }), T0);
        assert!(model.take_alerts().iter().any(|a| matches!(a, Alert::Review { ticket: 5, .. })));
        assert_eq!(model.section_of(model.tickets.iter().find(|t| t.id == 5).unwrap()), Some(Section::Review));
    }

    #[test]
    fn accepted_work_asks_to_be_merged_only_while_there_is_something_to_merge_and_the_person_hasnt_kept_it() {
        let mut model = needs_model();
        assert_eq!(state_word(model.tickets.iter().find(|t| t.id == 9).unwrap()), "수락함 · main에 안 합쳐짐");
        let not_on_main = |m: &Model| m.needs_you().into_iter().filter(|(s, _)| *s == Section::NotOnMain).map(|(_, n)| n).collect::<Vec<_>>();
        assert_eq!(not_on_main(&model), [Need::Ticket(9)]);
        let nine = model.tickets.iter().find(|t| t.id == 9).unwrap().clone();
        // Merging it was tried and failed: back in the inbox, its reason with it.
        model.act_on(9);
        assert!(not_on_main(&model).is_empty());
        let clash = Ticket { off_main: Some(OffMain::Conflict { detail: "a.rs".into() }), ..nine.clone() };
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: clash }), T0);
        assert_eq!(not_on_main(&model), [Need::Ticket(9)]);
        // Kept on its branch by the person: out of the inbox, still not on main.
        let kept = Ticket { off_main: Some(OffMain::Kept), ..nine.clone() };
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: kept.clone() }), T0);
        assert!(not_on_main(&model).is_empty() && kept.not_on_main());
        assert_eq!(model.section_of(&kept), None);
        assert_eq!(state_word(&kept), "수락함 · 브랜치에 둠");
        // Merged after all: back to its status's word.
        assert_eq!(state_word(&Ticket { merged: Some(true), off_main: None, ..kept.clone() }), "끝남");
        // +0 −0, or in main another way: the daemon finds nothing to merge and
        // says it is merged — done, not waiting.
        let mut empty = ticket(10, "done", None);
        empty.branch = Some("equipe/t-10".into());
        empty.merged = Some(false);
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: empty.clone() }), T0);
        assert_eq!(not_on_main(&model), [Need::Ticket(10)]);
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: Ticket { merged: Some(true), ..empty } }), T0);
        assert!(not_on_main(&model).is_empty());
        // A task's work lands in the squad's folder: never asks.
        let mut task = ticket(11, "done", None);
        task.kind = equipe_core::protocol::TicketKind::Task;
        task.branch = Some("b".into());
        task.merged = Some(false);
        assert_eq!(model.section_of(&task), None);
    }

    #[test]
    fn reviews_that_unblock_as_much_go_oldest_first() {
        let mut model = needs_model();
        model.since.insert(6, 500);
        model.since.insert(5, 100);
        model.tickets.retain(|t| t.id != 7);
        let reviews: Vec<Need> = model.needs_you().into_iter().filter(|(s, _)| *s == Section::Review).map(|(_, n)| n).collect();
        assert_eq!(reviews, [Need::Ticket(5), Need::Ticket(6)]);
    }

    #[test]
    fn what_the_person_acted_on_leaves_until_it_changes_and_comes_back_when_taken_back() {
        let mut model = needs_model();
        model.act_on(5);
        assert!(!model.needs_you().contains(&(Section::Review, Need::Ticket(5))));
        model.unact(5);
        assert!(model.needs_you().contains(&(Section::Review, Need::Ticket(5))));
        model.act_on(5);
        // The daemon says it is done now: news again, and no longer waiting.
        let mut done = ticket(5, "done", None);
        done.owner = None;
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: done }), T0);
        assert!(model.acted.is_empty());
    }

    #[test]
    fn a_status_change_is_stamped_and_reads_as_time_in_state() {
        let mut model = needs_model();
        model.unix = 1_000;
        model.apply(Update::Event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(2, "review", None) }), T0);
        assert_eq!(model.since.get(&2), Some(&1_000));
        model.unix = 1_000 + 25 * 60;
        assert_eq!(model.in_state_for(&model.tickets.iter().find(|t| t.id == 2).unwrap().clone()), Some(25 * 60));
        assert_eq!(short_span(25 * 60), "25분");
        assert_eq!(short_span(3 * 3600), "3시간");
        assert_eq!(short_span(2 * 86_400), "2일");
    }

    #[test]
    fn work_under_way_knows_its_blocker_eta_quiet_and_error() {
        let mut model = needs_model();
        let t = |m: &Model, id: u32| m.tickets.iter().find(|t| t.id == id).unwrap().clone();
        assert_eq!(model.blocked_by(&t(&model, 7)), Some(6));
        assert_eq!(model.unblocks(6), vec![7]);
        model.unix = 10_000;
        model.members[1].ticket = Some(2);
        model.members[1].last_seen = 10_000 - 25 * 60;
        model.members[1].estimate = Some(Estimate { done_at: Some(10_600), guessed: true, ..Default::default() });
        let working = t(&model, 2);
        assert_eq!(model.quiet_for(&working), Some(25 * 60));
        assert_eq!(model.eta(&working), Some(Eta { at: 10_600, guessed: true }));
        assert!(model.is_live(&working));
        assert!(!model.failed(&working));
        model.apply(Update::Event(Event::TurnEnded { session: 2, outcome: TurnOutcome::Failed, usage: None }), T0);
        assert!(model.failed(&working));
        assert!(model.quiet_for(&working).is_none(), "just heard from");
    }

    #[test]
    fn every_status_has_one_word() {
        let words: Vec<&str> = [TicketStatus::Waiting, TicketStatus::Review, TicketStatus::Proposed, TicketStatus::Todo, TicketStatus::InProgress, TicketStatus::Done, TicketStatus::Cancelled].into_iter().map(status_word).collect();
        assert_eq!(words, ["내 차례", "검토", "제안", "할 일", "작업 중", "끝남", "취소"]);
        assert_eq!(Section::NotOnMain.label(), "수락했지만 아직 main에 안 합쳐짐");
        assert!(Section::NotOnMain.hint().is_some_and(|h| h.contains("main")) && Section::Review.hint().is_none());
        assert_eq!(Section::Permission.label(), "허락 요청");
    }

    #[test]
    fn context_shows_as_a_percentage() {
        assert_eq!(percent((63, 100)), Some(63));
        assert_eq!(percent((5, 0)), None);
    }

    #[test]
    fn a_memo_taken_back_leaves_the_conversation_and_the_count() {
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Working)]), T0);
        for text in ["a", "b", "a"] {
            model.apply(Update::Event(Event::MessageQueued { session: 1, text: text.into(), project: None }), T0);
        }
        assert_eq!(model.members[0].memos, 3);
        assert!(model.apply(Update::Event(Event::MemoWithdrawn { session: 1, text: "a".into() }), T0));
        assert_eq!(model.convo().unwrap().queue.texts(), ["b", "a"], "only the first with that text");
        assert_eq!(model.members[0].memos, 2);
        // Sent at once: none waits.
        model.apply(Update::Event(Event::QueueSent { session: 1, texts: vec!["b".into(), "a".into()] }), T0);
        assert!(model.convo().unwrap().queue.is_empty());
        assert_eq!(model.members[0].memos, 0);
    }

    #[test]
    fn the_screen_line_says_who_is_on_it() {
        use equipe_core::protocol::MemberRef;
        let m = |squad: &str, member: &str| MemberRef { squad: squad.into(), member: member.into() };
        let mut model = Model::new("acme");
        model.apply(hello(vec![session(1, "pm", "pm", SessionState::Ready)]), T0);
        assert_eq!(screen_line(&model.desktop, "acme"), None);
        let busy = DesktopState { holder: Some(m("acme", "frontend")), queue: vec![m("tax", "pm"), m("acme", "qa")], stopped: false, ..Default::default() };
        assert!(model.apply(Update::Event(Event::Desktop { desktop: busy }), T0));
        let line = screen_line(&model.desktop, "acme").unwrap();
        assert!(line.contains("frontend") && line.contains("tax/pm"), "{line}");
        assert!(!line.contains("acme"), "a member of this squad goes by name alone: {line}");
        let stopped = DesktopState { stopped: true, ..Default::default() };
        assert!(screen_line(&stopped, "acme").is_some());
    }

    #[test]
    fn the_macs_clock_reads_as_its_time_format_says() {
        use crate::activity::Hours;
        assert_eq!(hours_of_format("h:mm a"), Some(Hours::Twelve));
        assert_eq!(hours_of_format("a h:mm"), Some(Hours::Twelve));
        assert_eq!(hours_of_format("K:mm a"), Some(Hours::Twelve));
        assert_eq!(hours_of_format("HH:mm"), Some(Hours::TwentyFour));
        assert_eq!(hours_of_format("H 'h' mm"), Some(Hours::TwentyFour), "the h in quotes is a word");
        assert_eq!(hours_of_format("mm"), None);
        // This Mac's own, whatever it is: a clock either way, and what it reads agrees with the rest.
        let now = now_unix();
        let local = local_time(now);
        assert_eq!(format!("{:02}:{:02}", local.hour, local.minute), local_hm(now));
        let midnight = local_midnight(now);
        assert_eq!((local_time(midnight).hour, local_time(midnight).minute), (0, 0));
        assert_eq!(local_time(midnight).day, local.day);
    }
}
