//! What the terminal UI knows and how it reacts — no terminal, no engines.
//!
//! Keys and core [`Event`]s go in; the [`Command`]s to send to the core come
//! out. Everything here is plain state, so it is tested without a terminal.
//!
//! The UI is a view of one squad as the daemon has it: its members, their
//! conversations, and the board. It starts from a snapshot, follows events, and
//! leaving it changes nothing — the squad keeps working.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use equipe_core::board;
use equipe_core::protocol::{
    Access, Approval, Command, Decision, Engine, Entry, Event, Member, Mode, Recovery, RunView, SessionId, SessionInfo, SessionSpec,
    SessionState, Snapshot, Ticket, TicketDraft, TicketEdit, TicketId, TicketStatus, Transcript, new_session_id,
};
use equipe_core::i18n::label;
use equipe_core::roles;
use equipe_core::t;

use super::commands;
use super::composer::Composer;

mod accept;
mod decide;
pub mod engines;
mod team;
mod routine;
mod turn;
pub use decide::Picking;
pub use accept::ids as accept_ids;
pub use team::describe as describe_team_change;
pub use routine::schedule_words;
pub use turn::{TurnForm, Typing};

/// How long a turn goes on before equipe's guess at its end shows.
const GUESS_SHOWN_AFTER: Duration = Duration::from_secs(60);

/// How long a first Ctrl-C waits for a second before it stops meaning "leave".
const QUIT_WINDOW: Duration = Duration::from_secs(2);

/// Lines a lone wheel event scrolls — a mouse wheel's notch.
const WHEEL_NOTCH: isize = 3;

/// Wheel events closer together than this are one gesture — a trackpad's —
/// and each moves one line, so the view follows the fingers exactly.
const WHEEL_GESTURE: Duration = Duration::from_millis(40);
/// Opens the screen's own line for a stretch of other projects folded out of
/// the PM's conversation; how many things were said there follows. A
/// private-use character, so no note from the daemon starts so.
pub const FOLDED: char = '\u{E010}';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Starting,
    Ready,
    Working,
    Closing,
    Closed,
    /// It never started; the transcript says why.
    Failed,
}

/// Something on screen a click acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// The squad's name in the header: lists the other squads.
    Squads,
    /// "+N" in the header, for the projects that didn't fit: the picker.
    Projects,
    /// A line of the side list: the PM, a ticket, someone on the team.
    Side(Side),
    /// A completion in the list above the composer: take it.
    Choice(usize),
    /// A project's chip in the header — or "all" (`None`): filters to it.
    Project(Option<usize>),
    Pane(Pane),
    Ticket(TicketId),
}

/// A line of the side list: what can be opened on the right — the PM (the
/// one conversation to talk to), a menu of the board (Inbox, In progress, All work),
/// a project (its line puts it in focus), a ticket's work, the rest of a
/// project's live work, what finished lately, someone on the team — and the
/// headings between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Heading(Group, usize),
    Pm,
    Menu(BoardMenu),
    /// A project by its place in the squad's; `None`: the squad's shared folder.
    Project(Option<usize>),
    Ticket(TicketId),
    /// "+N more": the board on that project.
    More(Option<usize>),
    /// "Recently done N": the board, its finished last.
    Done,
    Member(usize),
}

/// How a ticket is live work in the side list, as the desktop's sidebar: a
/// member at it now, or the person's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    Working,
    YourTurn,
}

/// At most this many live tickets under a project; the rest are "+N more".
pub const SIDE_CAP: usize = 5;

/// A project's live work in the side list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideGroup {
    /// Its place among the squad's projects; `None`: the shared folder.
    pub at: Option<usize>,
    pub rows: Vec<(TicketId, Live)>,
    pub more: usize,
    pub working: usize,
    pub waiting: usize,
}

/// The start of the local day `unix` falls in, in unix seconds.
pub fn local_midnight(unix: u64) -> u64 {
    equipe_providers::platform::local_midnight(unix).filter(|midnight| *midnight <= unix).unwrap_or(unix - unix % 86_400)
}

/// The side list's groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Team,
}

impl Group {
    pub fn label(self) -> &'static str {
        match self {
            Group::Team => t!("app.group_team"),
        }
    }
}

/// What the board lists, as the desktop's menu: what waits for the person,
/// work in progress, or everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoardMenu {
    Inbox,
    Working,
    #[default]
    All,
}

impl BoardMenu {
    pub fn label(self) -> &'static str {
        match self {
            BoardMenu::Inbox => t!("app.menu_inbox"),
            BoardMenu::Working => t!("app.menu_working"),
            BoardMenu::All => t!("app.menu_all"),
        }
    }
}

/// The sections of what waits for the person, in their order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Section {
    Permission,
    Waiting,
    /// Work in progress whose run stopped without a hand-in.
    Stalled,
    Review,
    Proposed,
    NotOnMain,
}

impl Section {
    pub const ALL: [Section; 6] = [Section::Permission, Section::Waiting, Section::Stalled, Section::Review, Section::Proposed, Section::NotOnMain];

    pub fn label(self) -> &'static str {
        match self {
            Section::Permission => t!("app.section_permission"),
            Section::Waiting => status_word(TicketStatus::Waiting),
            Section::Stalled => t!("app.section_stalled"),
            Section::Review => status_word(TicketStatus::Review),
            Section::Proposed => status_word(TicketStatus::Proposed),
            Section::NotOnMain => t!("app.not_on_main"),
        }
    }
}

/// One thing waiting for the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Need {
    Permission(u64),
    Ticket(TicketId),
}

/// What a status is called, everywhere: one word each.
pub fn status_word(status: TicketStatus) -> &'static str {
    match status {
        TicketStatus::Waiting => t!("app.status_waiting"),
        TicketStatus::Review => t!("app.status_review"),
        TicketStatus::Proposed => t!("app.status_proposed"),
        TicketStatus::Idea => t!("app.status_idea"),
        TicketStatus::Todo => t!("app.status_todo"),
        TicketStatus::InProgress => t!("app.status_in_progress"),
        TicketStatus::Done => t!("app.status_done"),
        TicketStatus::Cancelled => t!("app.status_cancelled"),
    }
}

/// What a ticket's run is called — the app's words for the protocol's one
/// reading ([`Ticket::run_view`]): only the states that need a word.
pub fn run_word(view: RunView) -> Option<&'static str> {
    match view {
        RunView::Active => None,
        RunView::Paused => Some(t!("app.run_paused")),
        RunView::Stalled => Some(t!("app.run_stalled")),
        RunView::Queued => Some(t!("app.run_queued")),
    }
}

/// Why a run stalled, from the daemon's code; one this screen doesn't know is said plainly.
pub fn stall_reason_words(code: Option<&str>) -> &'static str {
    use equipe_core::protocol::stall_reason;
    match code {
        Some(stall_reason::LEASE_EXPIRED) => t!("app.run_reason_lease_expired"),
        Some(stall_reason::NOT_RESUMED) => t!("app.run_reason_not_resumed"),
        Some(stall_reason::MIGRATED) => t!("app.run_reason_migrated"),
        Some(stall_reason::WAITED_ON_PERSON) => t!("app.run_reason_waited_on_person"),
        _ => t!("app.run_reason_unknown"),
    }
}

/// Why equipe paused a run, and when it goes on, in the person's words.
pub fn pause_words(pause: &equipe_core::protocol::RunPause) -> String {
    use equipe_core::protocol::PauseWhy;
    use engines::{engine_name, span};
    let engine = pause.engine.map(engine_name).unwrap_or_default();
    let cause = pause.cause.clone().unwrap_or_default();
    match (pause.why, pause.moves_to, pause.resumes_at) {
        (PauseWhy::EngineLimit, Some(to), _) => t!("app.run_pause_limit_moves", engine = engine, to = engine_name(to)),
        (PauseWhy::EngineLimit, None, Some(at)) => t!("app.run_pause_limit_at", engine = engine, span = span(at as i64)),
        (PauseWhy::EngineLimit, None, None) => t!("app.run_pause_limit", engine = engine),
        (PauseWhy::Retrying, _, at) => t!("app.run_pause_retry", cause = cause, span = span(at.unwrap_or_default() as i64)),
        (PauseWhy::SquadPaused, _, _) => t!("app.run_pause_squad", cause = cause),
        (PauseWhy::SignIn, _, _) => t!("app.run_pause_sign_in", engine = engine),
        (PauseWhy::Allowance, _, at) => t!("app.run_pause_allowance", span = span(at.unwrap_or_default() as i64)),
    }
}

/// The person's three ways back for a stalled ticket, each on the same
/// ticket, branch and worktree — never a new ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverHow {
    /// Its member goes on, in a fresh session (a).
    Resume,
    /// The next free member of its role starts a fresh run (r).
    Requeue,
    /// A member the person picks takes it over (o, then 1–9).
    Reassign,
}

/// The command a recovery's confirmation sends, under the question's own
/// `key`: the same question answered twice is one recovery. `None` for a
/// reassignment with nobody picked.
pub fn recover_command(squad: &str, t: &Ticket, how: RecoverHow, to: Option<&str>, key: u64) -> Option<Command> {
    let how = match how {
        RecoverHow::Resume => Recovery::Resume,
        RecoverHow::Requeue => Recovery::Requeue,
        RecoverHow::Reassign => Recovery::Reassign(to.filter(|m| !m.is_empty())?.to_owned()),
    };
    Some(Command::Requeue { squad: squad.to_owned(), ticket: t.id, operation: format!("recover:{}:{key:x}", t.id), how })
}

/// Whether a ticket's run stopped and waits for the person to bring it back.
pub fn is_stalled(t: &Ticket) -> bool {
    t.run_view(0, None) == Some(RunView::Stalled)
}

/// What accepting code lands: merge and push, merge only, or leave it on its branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeWay {
    Push,
    Merge,
    Branch,
}

impl MergeWay {
    pub const ALL: [MergeWay; 3] = [MergeWay::Push, MergeWay::Merge, MergeWay::Branch];

    pub fn label(self) -> &'static str {
        match self {
            MergeWay::Push => t!("app.way_push"),
            MergeWay::Merge => t!("app.way_merge"),
            MergeWay::Branch => t!("app.way_branch"),
        }
    }
}

/// What the right-hand pane shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Conversation,
    Board,
}

/// How a project is doing: members at work on it, and what in it waits for
/// the person (work to review, tickets put down until they do their part).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectStatus {
    pub working: usize,
    pub for_you: usize,
}

/// A project on the whole squad's overview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLine {
    /// Its place among the squad's projects.
    pub at: usize,
    pub name: String,
    pub busy: Vec<Busy>,
    /// Work waiting for the person: to review, or put down until they act.
    pub for_you: usize,
    /// Tickets to do or in progress.
    pub open: usize,
}

/// Someone at a project: a member on one of its tickets, or in a conversation
/// about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Busy {
    pub member: String,
    /// When it expects this done, and what it ships live.
    pub estimate: Option<equipe_core::protocol::Estimate>,
    pub ticket: Option<TicketId>,
    /// For a conversation: what the person said last in it.
    pub about: Option<String>,
    pub working: bool,
}

/// A picture of a member's browser, as the daemon sent it.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Counts the pictures, so a new one is drawn anew.
    pub seq: u64,
    pub session: SessionId,
    /// The PNG, decoded.
    pub png: Vec<u8>,
    pub url: Option<String>,
}

pub struct Agent {
    pub id: SessionId,
    pub member: Option<Member>,
    pub engine: Option<Engine>,
    pub model: Option<String>,
    /// Its role edits files (on a ticket, in a worktree).
    pub edit: bool,
    /// The ticket it is on.
    pub ticket: Option<TicketId>,
    pub branch: Option<String>,
    pub state: AgentState,
    pub transcript: Transcript,
    /// Memos waiting for its turn to end.
    pub queued: Vec<String>,
    /// The project each memo was left about (`None`: the whole squad): each
    /// shows in that project's conversation.
    pub queued_in: Vec<Option<String>>,
    pub tokens: u64,
    /// How full its conversation's context is, and the window.
    pub context: Option<(u64, u64)>,
    /// Of the tokens counted while this screen watched: all, and those read
    /// from or written to the prompt cache.
    pub seen: (u64, u64),
    /// Output its current turn has produced so far, in tokens.
    pub output: u64,
    /// Lines scrolled up from the bottom; 0 follows new output.
    pub scroll_back: usize,
    /// Lines that arrived while the person was scrolled up.
    pub unseen: usize,
    /// When its current turn started, for the elapsed time shown while it works.
    pub working_since: Option<Instant>,
    /// Long runs of tool use shown in full rather than folded.
    pub expanded: bool,
    /// Where it works now; tool paths are shown relative to it.
    pub base: PathBuf,
    /// Its desk, where it works between tickets.
    desk: PathBuf,
    /// Its own mode; `None` follows the squad's.
    pub mode: Option<Mode>,
    /// For the PM: the thread on screen — the project in focus, `None` for the
    /// whole squad's. Each is a conversation of its own.
    pub thread_view: Option<String>,
    /// Subagents it handed work to this turn and that haven't handed back:
    /// id, what, and their latest step.
    pub subagents: Vec<(String, String, Option<String>)>,
    /// Its conversation being compacted, since when. Only how long so far
    /// shows: the event's estimate is a guess, not progress.
    pub compacting: Option<Instant>,
    /// How its last compaction ended, while that still shows.
    pub compacted: Option<Compacted>,
    /// Shown as the work on this ticket only — the ticket open on the right.
    pub showing: Option<TicketId>,
    /// A guess at what the person says next to it, after it answered them.
    pub suggestion: Option<String>,
    /// What the person said while it works, not read yet (steering).
    pub steering: Vec<String>,
    /// The project each of those was said about (`None`: the whole squad).
    pub steering_in: Vec<Option<String>>,
    /// Set for a lane: another member's conversation about one project,
    /// running beside its others. Lanes aren't listed; they show when their
    /// member is talked to about their project.
    pub lane: Option<equipe_core::protocol::Lane>,
    /// When it expects its work done, and what it ships live, as it said.
    pub estimate: Option<equipe_core::protocol::Estimate>,
    /// A message to send once the session has started.
    pending: Option<String>,
}

impl Agent {
    fn new(id: SessionId, member: Option<Member>, edit: bool, base: PathBuf) -> Self {
        Self {
            id,
            member,
            engine: None,
            model: None,
            edit,
            ticket: None,
            branch: None,
            state: AgentState::Starting,
            transcript: Transcript::default(),
            queued: Vec::new(),
            queued_in: Vec::new(),
            tokens: 0,
            context: None,
            seen: (0, 0),
            output: 0,
            scroll_back: 0,
            unseen: 0,
            working_since: None,
            expanded: false,
            desk: base.clone(),
            base,
            pending: None,
            mode: None,
            thread_view: None,
            subagents: Vec::new(),
            compacting: None,
            compacted: None,
            suggestion: None,
            showing: None,
            steering: Vec::new(),
            steering_in: vec![],
            lane: None,
            estimate: None,
        }
    }

    /// The conversation as it shows. A ticket opened (`showing`): only its
    /// work. Otherwise everything — but the PM's own tickets' work, which each
    /// shows as its ticket. Never the markers.
    pub fn shown(&self) -> Vec<std::borrow::Cow<'_, Entry>> {
        self.shown_about().into_iter().map(|(entry, _)| entry).collect()
    }

    /// The conversation as the screen draws it: [`Agent::shown`] — and, for
    /// the PM with a project in focus, that project's lines only, each
    /// stretch about others folded into a line ([`FOLDED`] and how many
    /// things were said there). The PM still has the whole conversation.
    pub fn drawn(&self) -> Vec<std::borrow::Cow<'_, Entry>> {
        use equipe_core::protocol::transcript::scope::{self, Part};
        use std::borrow::Cow;
        let lines = self.shown_about();
        let Some(project) = self.thread_view.as_deref().filter(|_| self.is_pm() && self.showing.is_none()) else {
            return lines.into_iter().map(|(entry, _)| entry).collect();
        };
        let mut out = Vec::new();
        for part in scope::slice(&lines, project, self.state == AgentState::Working) {
            match part {
                Part::Here(range) => out.extend(lines[range].iter().map(|(entry, _)| entry.clone())),
                Part::Elsewhere { said, kept, .. } => {
                    out.push(Cow::Owned(Entry::Note { undo: None, text: format!("{FOLDED}{said}") }));
                    // The project's own news within it, after the fold.
                    for range in kept {
                        out.extend(lines[range].iter().map(|(entry, _)| entry.clone()));
                    }
                }
            }
        }
        out
    }

    /// The same as [`Agent::shown`], each line with the project it is about.
    fn shown_about(&self) -> Vec<(std::borrow::Cow<'_, Entry>, Option<String>)> {
        use std::borrow::Cow;
        let entries = self.transcript.entries();
        let mut about = equipe_core::protocol::transcript::scope::of(entries).into_iter();
        let mut out = Vec::new();
        // The ticket whose work the lines are, while they are.
        let mut on: Option<TicketId> = None;
        for entry in entries {
            let here = about.next().flatten();
            match entry {
                Entry::Thread { .. } => {
                    on = None;
                    continue;
                }
                Entry::Note { text, .. } if text.starts_with("── T-") => {
                    on = text["── T-".len()..].split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse().ok());
                }
                _ => {}
            }
            let keep = match self.showing {
                Some(ticket) => on == Some(ticket),
                None => on.is_none() || !self.is_pm(),
            };
            if keep {
                out.push((Cow::Borrowed(entry), here));
            }
        }
        out
    }

    fn from_info(info: SessionInfo) -> Self {
        let work = info.work.clone();
        let base = match &work {
            Some(w) => w.workspace.as_ref().map_or_else(|| w.project.clone(), |ws| ws.path.clone()),
            None => info.project.clone(),
        };
        Self {
            id: info.session,
            member: info.member,
            engine: Some(info.engine),
            model: info.model,
            edit: info.access == Access::EditFiles,
            ticket: work.as_ref().map(|w| w.ticket),
            branch: work.and_then(|w| w.workspace).map(|ws| ws.branch),
            state: match info.state {
                SessionState::Ready => AgentState::Ready,
                SessionState::Working => AgentState::Working,
            },
            transcript: Transcript::from_entries(info.recent),
            // From an older daemon: one project for them all.
            queued_in: if info.queued_in.len() == info.queued.len() {
                info.queued_in
            } else {
                vec![info.queued_project; info.queued.len()]
            },
            queued: info.queued,
            tokens: info.tokens,
            context: info.context,
            seen: (0, 0),
            output: 0,
            scroll_back: 0,
            unseen: 0,
            // Attached mid-turn: the clock starts now, not when the turn did.
            working_since: (info.state == SessionState::Working).then(Instant::now),
            expanded: false,
            base,
            desk: info.project,
            pending: None,
            mode: info.mode,
            thread_view: None,
            subagents: Vec::new(),
            // Begun before this screen attached: its clock from when it began, as far as this one's can tell.
            compacting: info.compacting.map(|c| {
                let ago = Duration::from_millis(now_ms().saturating_sub(c.started_at));
                Instant::now().checked_sub(ago).unwrap_or_else(Instant::now)
            }),
            compacted: None,
            suggestion: None,
            showing: None,
            steering_in: if info.steering_in.len() == info.steering.len() { info.steering_in } else { vec![None; info.steering.len()] },
            steering: info.steering,
            lane: info.lane,
            estimate: info.estimate,
        }
    }

    /// What the team calls it.
    pub fn label(&self) -> String {
        match &self.member {
            Some(member) => member.name.clone(),
            None => self.engine_label(),
        }
    }

    /// The engine, and whether it edits: `claude code · edit`.
    pub fn engine_label(&self) -> String {
        let engine = self.engine.map_or("…", Engine::label);
        if self.edit { t!("app.engine_edits", engine = engine) } else { engine.to_owned() }
    }

    pub fn is_pm(&self) -> bool {
        self.member.as_ref().is_some_and(|m| m.role == roles::PM)
    }

    /// When it expects its work done, as far as it shows: equipe's guess only
    /// once its turn has gone on a while — a quick answer needs none.
    pub fn shown_estimate(&self) -> Option<&equipe_core::protocol::Estimate> {
        self.estimate.as_ref().filter(|e| {
            !e.guessed || e.live_at.is_some() || self.working_since.is_some_and(|since| since.elapsed() >= GUESS_SHOWN_AFTER)
        })
    }

    /// What the person said last to it.
    pub fn last_said(&self) -> Option<String> {
        self.transcript.entries().iter().rev().find_map(|e| match e {
            Entry::User { text, .. } => Some(super::view::attachments_named(text).lines().next().unwrap_or_default().trim().to_owned()),
            _ => None,
        })
    }

    /// Whether what belongs to `project`'s conversation (`None`: the squad's)
    /// shows in the one in view.
    /// The memos sent as its new turn starts: those of the first project one
    /// was left in.
    fn deliver_memos(&mut self) {
        let Some(project) = self.queued_in.first().cloned() else {
            self.queued.clear();
            return;
        };
        let (mut queued, mut queued_in) = (Vec::new(), Vec::new());
        for (text, about) in self.queued.drain(..).zip(self.queued_in.drain(..)) {
            if about != project {
                queued.push(text);
                queued_in.push(about);
            }
        }
        (self.queued, self.queued_in) = (queued, queued_in);
    }

    /// A steer it read or that was taken back: no longer waiting.
    fn unsteer(&mut self, text: &str) {
        if let Some(at) = self.steering.iter().position(|t| t == text) {
            self.steering.remove(at);
            if at < self.steering_in.len() {
                self.steering_in.remove(at);
            }
        }
    }

    pub fn in_view(&self, project: Option<&str>) -> bool {
        project == self.thread_view.as_deref() || (self.thread_view.is_none() && !self.is_pm())
    }

    /// The conversation its turns go into now.
    pub fn current_thread(&self) -> Option<&str> {
        self.transcript.entries().iter().rev().find_map(|e| match e {
            Entry::Thread { project } => Some(project.as_deref()),
            _ => None,
        })?
    }

    /// The model as a short name: `opus-5-5` for `claude-opus-5-5[1m]`.
    pub fn short_model(&self) -> Option<String> {
        let model = self.model.as_deref()?;
        let model = model.strip_prefix("claude-").unwrap_or(model);
        Some(model.split('[').next().unwrap_or(model).to_owned())
    }

    pub fn is_open(&self) -> bool {
        !matches!(self.state, AgentState::Closed | AgentState::Failed)
    }

    /// It is busy now: start the clock, unless it is already running.
    fn start_working(&mut self) {
        self.state = AgentState::Working;
        self.working_since.get_or_insert_with(Instant::now);
    }

    /// Its turn ended: leave a quiet line saying how long it took.
    fn stop_working(&mut self) {
        self.output = 0;
        if let Some(since) = self.working_since.take() {
            let took = since.elapsed();
            if took >= Duration::from_secs(1) {
                let at = clock_time();
                self.transcript.push_local(Entry::Note { undo: None, text: t!("app.worked", took = elapsed(took), at = at) });
            }
        }
    }
}

/// How a member's conversation compaction ended, shown above the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compacted {
    /// Done, at this moment: says so for [`COMPACTED_SHOWN`], then goes.
    Done(Instant),
    /// It failed: stays until the person says something to it next.
    Failed,
}

/// How long "summarized" stays above the prompt.
pub const COMPACTED_SHOWN: Duration = Duration::from_secs(4);

impl Compacted {
    /// Still to be shown at `now`.
    pub fn showing(self, now: Instant) -> bool {
        match self {
            Compacted::Done(at) => now.saturating_duration_since(at) < COMPACTED_SHOWN,
            Compacted::Failed => true,
        }
    }
}

/// Now, in unix milliseconds.
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `1m 05s`, `42s`, `1h 02m` — how long something has been going.
pub fn elapsed(took: Duration) -> String {
    let s = took.as_secs();
    match s {
        0..=59 => t!("app.elapsed_seconds", s = s),
        60..=3599 => t!("app.elapsed_minutes", m = s / 60, s = format!("{:02}", s % 60)),
        _ => t!("app.elapsed_hours", h = s / 3600, m = format!("{:02}", (s % 3600) / 60)),
    }
}

/// ` · 14:32`, the local time, when the system can tell it.
fn clock_time() -> String {
    std::process::Command::new("date")
        .arg("+%H:%M")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| format!(" · {}", String::from_utf8_lossy(&o.stdout).trim()))
        .unwrap_or_default()
}

/// What the person was asked after accepting work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    /// The first accept in a project: what accepting lands there from now on (1 2 3).
    Way(TicketId),
    /// ⇧A or m: how to land this one, this once (1 2 3).
    Method(TicketId),
    /// n on work under way or handed in: cancel it? (y)
    Cancel(TicketId),
    /// a, r or o on a stalled ticket: bring it back this way? (y; a
    /// reassignment picks its member, 1–9). The key is the question's own.
    Recover(TicketId, RecoverHow, u64),
}

pub struct App {
    pub cwd: PathBuf,
    pub squad: String,
    pub projects: Vec<PathBuf>,
    pub agents: Vec<Agent>,
    /// Members' lanes: their conversations about one project each, run beside
    /// their others.
    pub lanes: Vec<Agent>,
    /// The board: open tickets and the latest closed ones, by id.
    pub tickets: Vec<Ticket>,
    pub selected: usize,
    pub pane: Pane,
    /// Lines the board is scrolled up from its top.
    pub board_scroll: usize,
    /// What the board lists: Inbox, In progress, All work.
    pub board_menu: BoardMenu,
    /// The picked ticket's detail shows under the list (Space).
    pub board_detail_open: bool,
    /// What accepting lands in each project, as the person said this session.
    pub merge_ways: HashMap<String, MergeWay>,
    /// `g` was pressed on the board: the next key goes to a menu (i, l, b).
    chord: bool,
    /// Words the board is narrowed to (`/find`, f), kept after Enter.
    pub board_query: Option<String>,
    /// Long sections and finished work shown whole (e).
    pub board_expanded: bool,
    /// How many rows the board's list takes, as the person dragged it.
    pub board_split: Option<u16>,
    /// The line between the board's list and its ticket, as last drawn.
    board_rule: Option<BoardRule>,
    dragging_board: bool,
    pub composer: Composer,
    /// A one-line message in the status bar, cleared by the next key.
    pub flash: Option<String>,
    /// A yes/no the person was just asked about work they accepted, shown in
    /// the flash and answered with y or n.
    pub question: Option<Question>,
    pub should_quit: bool,
    /// Whether the mouse wheel scrolls (the terminal then can't select text).
    pub mouse: bool,
    /// Work accepted while this screen watched, for the summary on leaving:
    /// `(ticket, title, branch)`.
    pub accepted: Vec<(TicketId, String, String)>,
    /// How much members may do on their own, unless one has its own mode.
    pub mode: Mode,
    /// Guesses at the person's next message, after a member answers them.
    pub suggestions: bool,
    /// `/design` was typed: the design system's summary goes in the flash line when it comes.
    pub design_asked: bool,
    /// The Claude plan's usage windows, as last reported.
    pub plan: Option<equipe_core::protocol::PlanUsage>,
    /// Who has the Mac's screen and who waits for it.
    pub desktop: equipe_core::protocol::DesktopState,
    /// The disk's room, while it is short: a warning in the header.
    pub disk: Option<equipe_core::protocol::disk::DiskStatus>,
    /// The usage screen is open over the conversation.
    pub usage_open: bool,
    /// Requests for permission waiting for the person, oldest first.
    pub approvals: Vec<Approval>,
    /// Members' questions waiting for the person, oldest first (`decide`).
    pub questions: Vec<equipe_core::protocol::decide::QuestionSet>,
    /// Where the person is in each set, by its id.
    pub picking: HashMap<u64, Picking>,
    /// Changes to the team the PM proposed, waiting for the person, oldest first (`team`).
    pub team_changes: Vec<equipe_core::protocol::team::TeamChange>,
    /// Routines the PM proposed, waiting for the person, oldest first (`routine`).
    pub routine_proposals: Vec<equipe_core::protocol::routines::RoutineProposal>,
    /// Hours an empty board waits before the PM is woken; 0: never (`/wake`).
    pub idle_wake_hours: u32,
    /// Handed-in work put to the person to confirm, oldest first (`accept`).
    pub accepts: Vec<equipe_core::protocol::accept::AcceptProposal>,
    /// Both engines' plans, the squad's switching, and its cards (`engines`).
    pub engines: engines::Engines,
    /// A waiting ticket's asks, being answered (`/answer`, r on the board).
    pub turn_form: Option<TurnForm>,
    /// Cards put away with Esc, as they were left, by ticket.
    turn_drafts: HashMap<TicketId, TurnForm>,
    /// Lines a page key moves: half the conversation's height on screen.
    pub page: usize,
    /// How far the selected conversation and the board can scroll, as last drawn.
    conversation_max: usize,
    board_max: usize,
    /// The rows the open ticket shows in on the board.
    board_detail: Option<(u16, u16)>,
    /// The last wheel event: when, and which way.
    last_wheel: Option<(Instant, bool)>,
    /// The selected member's conversation, asked for as a file (`/export`).
    pub export: bool,
    /// Asked to open the sign-in browser (`/browser signin`).
    pub open_browser: bool,
    /// The member whose browser is watched in a pane (Ctrl-W): it follows the
    /// member talked to.
    pub watch: Option<SessionId>,
    /// The latest picture of the watched browser.
    pub frame: Option<Frame>,
    /// The help screen is open over the conversation.
    pub help_open: bool,
    /// Ctrl-V was pressed: attach the clipboard's image.
    pub paste_image: bool,
    /// iTerm2 is sending an upload as typed input: its status line, then base64
    /// lines until an empty one.
    pub upload: Option<Upload>,
    /// An upload received whole, for the loop to unpack.
    pub uploaded: Option<String>,
    /// The project the board, the review card and new requests are about;
    /// `None` shows all of the squad's projects.
    pub focus: Option<PathBuf>,
    /// Commands a click produced, for the loop to send.
    pub outbox: Vec<Command>,
    /// Another squad to show, and the roles to start it with when it is new.
    pub switch_to: Option<(String, Vec<String>)>,
    /// A folder waiting for the person's `y` before it joins a squad.
    pub confirming: Option<Adding>,
    /// A repository the person said not to add: the loop remembers it.
    pub declined: Option<PathBuf>,
    /// The key just handled picked a choice itself: keep it.
    keep_pick: bool,
    /// Which completion is picked, and the text the person closed completion on.
    pub pick: usize,
    /// The person moved the pick with ↑↓: Enter takes it even after a space.
    picked: bool,
    dismissed: Option<String>,
    /// The ticket picked on the board.
    pub board_selected: Option<TicketId>,
    /// The ticket open on the right, its work in place of a conversation.
    pub opened: Option<TicketId>,
    /// What each ticket's branch changed (`git diff --stat`), by ticket and branch.
    pub diffs: HashMap<TicketId, (String, String)>,
    /// Memory each member's open browser takes, in MB, as last sampled.
    pub browsers: HashMap<String, u64>,
    /// A ticket whose whole diff the person asked to see.
    pub view_diff: Option<TicketId>,
    /// Where clickable things were drawn, as `(from column, to column, row, what)`.
    hits: Vec<(u16, u16, u16, Hit)>,
    /// The squad pane's width, once the person dragged its edge.
    pub squad_width: Option<u16>,
    divider: Option<Divider>,
    dragging: bool,
    text_view: Option<TextView>,
    /// Where the person pressed in the conversation, and what they dragged over.
    press: Option<Spot>,
    pub selection: Option<(Spot, Spot)>,
    /// A selection was just made: the loop copies it.
    pub copy_selection: bool,
    quit_armed: Option<Instant>,
}

/// Where the conversation's text was drawn, and which of its lines is at the top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextView {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub top: usize,
}

/// A place in the laid-out conversation: line, and column on it.
pub type Spot = (usize, u16);

/// How many tickets of work not yet started a board section shows before it
/// folds the rest into one line.
pub const SECTION_ROWS: usize = 10;

/// The line between the board's list and the ticket below it, as last
/// drawn: the rows it takes, and the list's first row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardRule {
    pub rows: (u16, u16),
    pub list_top: u16,
}

/// The hairline between the squad and the conversation, as last drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Divider {
    pub x: u16,
    pub top: u16,
    pub bottom: u16,
    /// Where the body starts, so a drag to column c makes the pane c - body_x wide.
    pub body_x: u16,
}


impl App {
    /// The squad as the daemon has it. `joining` are roles to bring in now (a
    /// new squad's starting team); a squad with nobody on it starts with its PM.
    pub fn from_snapshot(cwd: PathBuf, snapshot: Snapshot, joining: &[String]) -> (Self, Vec<Command>) {
        let engines = engines::Engines::from(&snapshot);
        let (lanes, agents): (Vec<Agent>, Vec<Agent>) = snapshot.sessions.into_iter().map(Agent::from_info).partition(|a| a.lane.is_some());
        let mut app = Self {
            engines,
            cwd,
            squad: snapshot.squad,
            projects: snapshot.projects,
            agents,
            lanes,
            tickets: snapshot.tickets,
            selected: 0,
            pane: Pane::Conversation,
            board_scroll: 0,
            board_menu: BoardMenu::All,
            board_detail_open: true,
            merge_ways: HashMap::new(),
            chord: false,
            board_query: None,
            board_expanded: false,
            board_split: None,
            board_rule: None,
            dragging_board: false,
            composer: Composer::default(),
            flash: None,
            should_quit: false,
            mouse: true,
            accepted: Vec::new(),
            question: None,
            mode: snapshot.mode,
            suggestions: !snapshot.suggestions_off,
            design_asked: false,
            plan: snapshot.plan,
            desktop: snapshot.desktop,
            disk: snapshot.disk,
            usage_open: false,
            approvals: snapshot.approvals,
            questions: snapshot.questions,
            picking: HashMap::new(),
            team_changes: snapshot.team_changes,
            routine_proposals: snapshot.routine_proposals,
            idle_wake_hours: snapshot.idle_wake_hours.unwrap_or(equipe_core::protocol::routines::IDLE_WAKE_HOURS),
            accepts: snapshot.accepts,
            turn_form: None,
            turn_drafts: HashMap::new(),
            page: 10,
            conversation_max: usize::MAX,
            board_max: usize::MAX,
            board_detail: None,
            last_wheel: None,
            export: false,
            board_selected: None,
            opened: None,
            diffs: HashMap::new(),
            browsers: HashMap::new(),
            view_diff: None,
            open_browser: false,
            watch: None,
            frame: None,
            help_open: false,
            paste_image: false,
            upload: None,
            uploaded: None,
            switch_to: None,
            confirming: None,
            declined: None,
            focus: None,
            outbox: Vec::new(),
            pick: 0,
            picked: false,
            keep_pick: false,
            dismissed: None,
            hits: Vec::new(),
            squad_width: None,
            divider: None,
            dragging: false,
            text_view: None,
            press: None,
            selection: None,
            copy_selection: false,
            quit_armed: None,
        };
        // Talk to the PM first: it is the main contact.
        app.selected = app.agents.iter().position(Agent::is_pm).unwrap_or(0);
        let mut joining: Vec<String> = joining.to_vec();
        if app.agents.is_empty() && !joining.iter().any(|r| r == roles::PM) {
            joining.insert(0, roles::PM.to_owned());
        }
        let commands = joining.iter().flat_map(|role| app.add_member(role, None, false)).collect();
        (app, commands)
    }

    /// The console opens on the whole squad, whatever folder it was run in:
    /// a filter an earlier console left in the daemon is taken off.
    pub fn unfiltered(&self) -> Command {
        Command::Focus { squad: self.squad.clone(), project: None }
    }

    pub fn selected(&self) -> Option<&Agent> {
        self.agents.get(self.selected)
    }

    /// The conversation shown: the selected member's, or — about the project
    /// in view — its lane's, when one runs beside it.
    pub fn viewed(&self) -> Option<&Agent> {
        if let Some(ticket) = self.opened {
            return self.agents.iter().find(|a| a.showing == Some(ticket));
        }
        let selected = self.selected()?;
        Some(self.lane_of(selected).unwrap_or(selected))
    }

    /// The side list, in order: the PM, the board's menu (Inbox, In progress,
    /// All work), the live work by project (never what finished: one line for
    /// that), then the rest of the team — drawn pinned at the foot.
    pub fn side(&self) -> Vec<Side> {
        let mut out = vec![Side::Pm, Side::Menu(BoardMenu::Inbox), Side::Menu(BoardMenu::Working), Side::Menu(BoardMenu::All)];
        for g in self.side_groups() {
            out.push(Side::Project(g.at));
            out.extend(g.rows.iter().map(|(id, _)| Side::Ticket(*id)));
            if g.more > 0 {
                out.push(Side::More(g.at));
            }
        }
        out.push(Side::Done);
        let pm = self.pm_index();
        let team: Vec<usize> = self.display_order().into_iter().filter(|&i| Some(i) != pm).collect();
        if !team.is_empty() {
            out.push(Side::Heading(Group::Team, team.len()));
            out.extend(team.into_iter().map(Side::Member));
        }
        out
    }

    /// Whether a ticket is live work: its member mid-turn, or the person's
    /// turn (it waits on them, or its member asks their permission).
    pub fn live(&self, t: &Ticket) -> Option<Live> {
        if t.status.is_closed() {
            return None;
        }
        if t.status == TicketStatus::Waiting || self.approvals.iter().any(|a| a.ticket == Some(t.id)) {
            return Some(Live::YourTurn);
        }
        let working = t.status == TicketStatus::InProgress && self.agents.iter().any(|a| a.ticket == Some(t.id) && a.state == AgentState::Working);
        working.then_some(Live::Working)
    }

    /// The side list's projects, in the squad's order, each with its live
    /// tickets — the person's turn first, the latest first — five at most;
    /// then the shared folder, when something in it is live.
    pub fn side_groups(&self) -> Vec<SideGroup> {
        let mut out = Vec::new();
        let places = (0..self.projects.len()).map(Some).chain([None]);
        for at in places {
            let project = at.map(|i| self.projects[i].clone());
            let mut here: Vec<(TicketId, Live)> = self.tickets.iter().filter(|t| self.ticket_project(t) == project).filter_map(|t| self.live(t).map(|l| (t.id, l))).collect();
            if at.is_none() && here.is_empty() {
                continue;
            }
            here.sort_by_key(|(id, l)| (*l != Live::YourTurn, std::cmp::Reverse(*id)));
            let waiting = here.iter().filter(|(_, l)| *l == Live::YourTurn).count();
            let working = here.len() - waiting;
            let more = here.len().saturating_sub(SIDE_CAP);
            here.truncate(SIDE_CAP);
            out.push(SideGroup { at, rows: here, more, working, waiting });
        }
        out
    }

    /// How many tickets were finished since `midnight` (unix seconds), by
    /// when the daemon says each last changed.
    pub fn done_since(&self, midnight: u64) -> usize {
        self.tickets.iter().filter(|t| t.status == TicketStatus::Done && t.updated_at.is_some_and(|at| at >= midnight)).count()
    }

    /// How many things a menu line counts: what waits for the person, work in
    /// progress, open work — under the project filter.
    pub fn menu_count(&self, menu: BoardMenu) -> usize {
        match menu {
            BoardMenu::Inbox => self.needs_you_count(),
            BoardMenu::Working => self.tickets.iter().filter(|t| t.status == TicketStatus::InProgress && self.in_focus(t)).count(),
            BoardMenu::All => self.tickets.iter().filter(|t| !t.status.is_closed() && self.in_focus(t)).count(),
        }
    }

    /// Everything waiting for the person, in one list, by section: requests
    /// for permission, tickets put down for them, work handed in (what it
    /// unblocks first), proposals, work accepted but not on main. The same
    /// definition as the desktop's: the menu's count, the Inbox and the card read it.
    pub fn needs_you(&self) -> Vec<(Section, Need)> {
        let by_kind = self.needs_by_kind();
        let impacts = self.ticket_impacts(&by_kind);
        // What holds other work up comes first among the tickets, the most
        // blocking leading; the rest keep their sections.
        let blocking = |need: &Need| matches!(need, Need::Ticket(id) if impacts.get(id).is_some_and(|i| i.is_blocking()));
        let mut out: Vec<(Section, Need)> = by_kind.iter().filter(|(s, _)| *s == Section::Permission).copied().collect();
        let mut top: Vec<(Section, Need)> = by_kind.iter().filter(|(_, n)| blocking(n)).copied().collect();
        top.sort_by_key(|(_, n)| match n {
            Need::Ticket(id) => (std::cmp::Reverse(impacts[id].score), self.tickets.iter().find(|t| t.id == *id).and_then(|t| t.updated_at).unwrap_or(u64::MAX), *id),
            Need::Permission(id) => (std::cmp::Reverse(0), u64::MAX, *id as TicketId),
        });
        out.extend(top);
        out.extend(by_kind.iter().filter(|(s, n)| *s != Section::Permission && !blocking(n)).copied());
        out
    }

    /// What each ticket in `needs` (as [`App::needs_by_kind`] lists them)
    /// holds up ([`equipe_core::importance`]): the same scoring the desktop's
    /// Needs you is ordered by.
    pub fn ticket_impacts(&self, needs: &[(Section, Need)]) -> HashMap<TicketId, equipe_core::protocol::importance::Impact> {
        use equipe_core::protocol::importance::WaitKind;
        let waiters: Vec<(TicketId, equipe_core::importance::Waiter)> = needs
            .iter()
            .filter_map(|(section, need)| {
                let Need::Ticket(id) = need else { return None };
                let kind = match section {
                    Section::Stalled => WaitKind::Stalled,
                    Section::Review => WaitKind::Review,
                    Section::Proposed => WaitKind::Proposal,
                    Section::NotOnMain => WaitKind::NotOnMain,
                    _ => WaitKind::Ticket,
                };
                let since = self.tickets.iter().find(|t| t.id == *id).and_then(|t| t.updated_at).unwrap_or(0);
                Some((*id, equipe_core::importance::Waiter { kind, tickets: vec![*id], holding: Vec::new(), since, idle_members: u32::from(*section == Section::Stalled), holds_deploy: false }))
            })
            .collect();
        let graph = equipe_core::importance::Graph::new(&self.tickets);
        waiters.iter().map(|(id, w)| (*id, graph.impact(w))).collect()
    }

    /// What waits for the person by section, as before importance: requests
    /// for permission, tickets put down for them, work handed in (what it
    /// unblocks first), proposals, work accepted but not on main.
    fn needs_by_kind(&self) -> Vec<(Section, Need)> {
        let mut out: Vec<(Section, Need)> = self.approvals.iter().map(|a| (Section::Permission, Need::Permission(a.id))).collect();
        for section in &Section::ALL[1..] {
            let mut tickets: Vec<&Ticket> = self.tickets.iter().filter(|t| section_of(t) == Some(*section) && self.in_focus(t)).collect();
            match section {
                Section::Review => tickets.sort_by_key(|t| (std::cmp::Reverse(self.unblocks(t.id).len()), t.id)),
                _ => tickets.sort_by_key(|t| t.id),
            }
            out.extend(tickets.into_iter().map(|t| (*section, Need::Ticket(t.id))));
        }
        out
    }

    pub fn needs_you_count(&self) -> usize {
        self.needs_you().len()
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

    /// Where the PM is listed — or whoever comes first, without one.
    pub fn pm_index(&self) -> Option<usize> {
        self.agents.iter().position(Agent::is_pm).or_else(|| (!self.agents.is_empty()).then_some(0))
    }

    /// The side list's line now open on the right.
    pub fn side_open(&self) -> Side {
        if self.pane == Pane::Board {
            return Side::Menu(self.board_menu);
        }
        match self.opened {
            Some(ticket) => Side::Ticket(ticket),
            None if Some(self.selected) == self.pm_index() => Side::Pm,
            None => Side::Member(self.selected),
        }
    }

    /// Open a line of the side list on the right: the PM's conversation, a
    /// ticket's work (its member's, while it shows), someone's conversation.
    pub fn open(&mut self, side: Side) {
        // A project's line: it comes into focus (the shared folder has none).
        let name = |at: Option<usize>| at.and_then(|i| self.projects.get(i)).map(|p| board::project_name(p));
        match side {
            Side::Heading(..) => return,
            Side::Project(at) => {
                if let Some(name) = name(at) {
                    let commands = self.focus_on(&name);
                    self.outbox.extend(commands);
                }
                return;
            }
            Side::More(at) => {
                if let Some(name) = name(at) {
                    let commands = self.focus_on(&name);
                    self.outbox.extend(commands);
                }
                return self.open(Side::Menu(BoardMenu::All));
            }
            Side::Done => return self.open(Side::Menu(BoardMenu::All)),
            _ => {}
        }
        for agent in self.agents.iter_mut() {
            agent.showing = None;
        }
        self.opened = None;
        match side {
            Side::Heading(..) | Side::Project(_) | Side::More(_) | Side::Done => {}
            Side::Menu(menu) => {
                self.board_menu = menu;
                self.board_selected = None;
                self.board_scroll = 0;
                self.pane = Pane::Board;
                self.help_open = false;
                self.usage_open = false;
                return;
            }
            Side::Pm => self.selected = self.pm_index().unwrap_or(0),
            Side::Member(at) => self.selected = at.min(self.agents.len().saturating_sub(1)),
            Side::Ticket(id) => {
                self.opened = Some(id);
                self.board_selected = Some(id);
                // Whose work it is: the member on it now, else who did it.
                let assignee = self.tickets.iter().find(|t| t.id == id).and_then(|t| t.assignee.clone());
                let who = self
                    .agents
                    .iter()
                    .position(|a| a.ticket == Some(id))
                    .or_else(|| self.agents.iter().position(|a| assignee.as_deref().is_some_and(|n| a.label() == n)));
                match who {
                    Some(at) => {
                        self.agents[at].showing = Some(id);
                        self.selected = at;
                    }
                    None => self.selected = self.pm_index().unwrap_or(0),
                }
            }
        }
        self.pane = Pane::Conversation;
        self.help_open = false;
        self.usage_open = false;
    }

    /// When a member expects its work done, and what it ships live: its own
    /// conversation's word, else one beside it at work.
    pub fn estimate_of<'a>(&'a self, member: &'a Agent) -> Option<&'a equipe_core::protocol::Estimate> {
        member.shown_estimate().or_else(|| {
            self.lanes
                .iter()
                .filter(|l| l.lane.as_ref().is_some_and(|lane| lane.of == member.id))
                .find_map(Agent::shown_estimate)
        })
    }

    /// The conversation shown, to scroll or unfold: the selected member's, or
    /// its lane's about the project in view.
    /// Ctrl-G: the pictures the latest reply on show embeds, in the system's
    /// viewer — on this machine only; from over SSH, where they are.
    fn open_reply_images(&mut self) {
        let Some(agent) = self.viewed() else { return };
        let paths = latest_images(agent.transcript.entries(), &agent.base);
        if paths.is_empty() {
            self.flash = Some(t!("app.reply_images_none").to_owned());
            return;
        }
        let here = !cfg!(test) && std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("EQUIPE_NO_OPEN").is_none();
        if here {
            paths.iter().map(std::path::Path::new).filter(|p| p.exists()).for_each(crate::home::open);
        }
        let (count, list) = (paths.len(), paths.join(", "));
        self.flash = Some(if here { t!("app.decide_images_opened", count = count, paths = list) } else { t!("app.decide_images_there", count = count, paths = list) });
    }

    fn viewed_mut(&mut self) -> Option<&mut Agent> {
        if let Some(ticket) = self.opened {
            return self.agents.iter_mut().find(|a| a.showing == Some(ticket));
        }
        let selected = self.agents.get(self.selected)?;
        let lane = self.lane_of(selected).map(|l| l.id);
        match lane {
            Some(id) => self.lanes.iter_mut().find(|l| l.id == id),
            None => self.agents.get_mut(self.selected),
        }
    }

    /// How many of a member's lanes are at work now.
    pub fn lanes_working(&self, member: &Agent) -> usize {
        self.lanes.iter().filter(|l| l.lane.as_ref().is_some_and(|lane| lane.of == member.id) && l.state == AgentState::Working).count()
    }

    /// Whether what the person says to `member`, at work, goes into its
    /// conversation beside that work rather than steering it: the PM on a
    /// ticket of its own is never out of reach.
    pub fn talks_beside(&self, member: &Agent) -> bool {
        member.is_pm() && member.ticket.is_some()
    }

    fn lane_of(&self, member: &Agent) -> Option<&Agent> {
        self.lanes.iter().find(|l| l.lane.as_ref().is_some_and(|lane| lane.of == member.id))
    }

    pub fn total_tokens(&self) -> u64 {
        self.agents.iter().map(|a| a.tokens).sum()
    }

    pub fn working(&self) -> usize {
        self.agents.iter().filter(|a| a.state == AgentState::Working).count()
    }

    /// Something on screen moves or counts by itself: someone at work, a
    /// conversation being summarized, or "summarized" about to go.
    pub fn ticking(&self) -> bool {
        let now = Instant::now();
        self.agents.iter().chain(self.lanes.iter()).any(|a| {
            a.state == AgentState::Working || a.compacting.is_some() || a.compacted.is_some_and(|c| matches!(c, Compacted::Done(_)) && c.showing(now))
        })
    }

    /// A member's conversation grew by `lines`. Someone scrolled up to read keeps
    /// their place instead of being carried along, and is told what arrived.
    pub fn grew(&mut self, id: SessionId, lines: usize) {
        if let Some(agent) = self.agents.iter_mut().chain(self.lanes.iter_mut()).find(|a| a.id == id)
            && agent.scroll_back > 0
        {
            agent.scroll_back += lines;
            agent.unseen += lines;
        }
    }

    /// Whether a member waits for the person — a request for permission.
    pub fn asks_you(&self, agent: &Agent) -> bool {
        self.approvals.iter().any(|a| a.session == agent.id)
    }

    /// The order the squad is listed in: whoever needs the person first, then
    /// who is working, then the rest — each group in the order they joined.
    pub fn display_order(&self) -> Vec<usize> {
        let rank = |agent: &Agent| match agent.state {
            _ if self.asks_you(agent) => 0,
            AgentState::Working => 1,
            AgentState::Starting | AgentState::Ready => 2,
            AgentState::Closing | AgentState::Closed | AgentState::Failed => 3,
        };
        let mut order: Vec<usize> = (0..self.agents.len()).collect();
        order.sort_by_key(|&i| rank(&self.agents[i]));
        order
    }

    /// The mode a member works in: its own, or the squad's.
    pub fn mode_of(&self, agent: &Agent) -> Mode {
        agent.mode.unwrap_or(self.mode)
    }

    /// The board's tickets in the order they are listed: the person's reviews,
    /// work in progress, to do, proposed, then the latest few finished.
    /// The project a ticket is in: its own, or the squad's first.
    pub fn ticket_project(&self, ticket: &Ticket) -> Option<PathBuf> {
        // A task or action without a project is the squad's, not the first project's.
        if ticket.kind.in_home() {
            return ticket.project.clone();
        }
        ticket.project.clone().or_else(|| self.projects.first().cloned())
    }

    /// Whether a ticket shows under the current focus.
    pub fn in_focus(&self, ticket: &Ticket) -> bool {
        self.focus.is_none() || self.ticket_project(ticket) == self.focus
    }

    /// The project a member works in: its ticket's.
    pub fn agent_project(&self, agent: &Agent) -> Option<PathBuf> {
        let ticket = self.tickets.iter().find(|t| Some(t.id) == agent.ticket)?;
        self.ticket_project(ticket)
    }

    /// How a project is doing, for its place in the header: members at work on
    /// it, and what in it waits for the person.
    pub fn project_status(&self, project: &std::path::Path) -> ProjectStatus {
        let here = |t: &Ticket| self.ticket_project(t).as_deref() == Some(project);
        ProjectStatus {
            working: self
                .agents
                .iter()
                .filter(|a| a.state == AgentState::Working && self.agent_project(a).as_deref() == Some(project))
                .count(),
            for_you: self.tickets.iter().filter(|t| (t.ready_for_review() || t.status == TicketStatus::Waiting) && here(t)).count(),
        }
    }

    /// The whole squad at a glance, a line a project: who is at it — members
    /// on its tickets, conversations about it — and what in it waits. Shown
    /// over the PM's conversation with every project in view.
    pub fn overview(&self) -> Vec<ProjectLine> {
        self.projects
            .iter()
            .enumerate()
            .map(|(at, project)| {
                let name = equipe_core::board::project_name(project);
                let here: Vec<&Ticket> = self.tickets.iter().filter(|t| self.ticket_project(t).as_deref() == Some(project.as_path())).collect();
                let mut busy: Vec<Busy> = Vec::new();
                for agent in &self.agents {
                    let working = agent.state == AgentState::Working;
                    if let Some(id) = agent.ticket.filter(|_| self.agent_project(agent).as_deref() == Some(project.as_path())) {
                        busy.push(Busy { member: agent.label(), estimate: agent.shown_estimate().cloned(), ticket: Some(id), about: None, working });
                    } else if working && agent.ticket.is_none() && agent.current_thread() == Some(name.as_str()) {
                        busy.push(Busy { member: agent.label(), estimate: agent.shown_estimate().cloned(), ticket: None, about: agent.last_said(), working });
                    }
                }
                // Conversations about it beside their members' other work.
                for lane in &self.lanes {
                    let Some(of) = lane.lane.as_ref().filter(|l| l.project.as_deref() == Some(name.as_str())) else {
                        continue;
                    };
                    if lane.state != AgentState::Working {
                        continue;
                    }
                    let member = self.agents.iter().find(|a| a.id == of.of).map_or_else(|| lane.label(), Agent::label);
                    busy.push(Busy { member, estimate: lane.shown_estimate().cloned(), ticket: None, about: lane.last_said(), working: true });
                }
                ProjectLine {
                    at,
                    name,
                    busy,
                    for_you: here.iter().filter(|t| t.ready_for_review() || t.status == TicketStatus::Waiting).count(),
                    open: here.iter().filter(|t| matches!(t.status, TicketStatus::Todo | TicketStatus::InProgress)).count(),
                }
            })
            .collect()
    }

    /// Whether the overview is over the conversation: every project in view,
    /// more than one of them, and the PM — the squad's main contact — on screen.
    pub fn shows_overview(&self) -> bool {
        self.focus.is_none() && self.projects.len() > 1 && self.pane == Pane::Conversation && self.viewed().is_some_and(Agent::is_pm)
    }

    /// Take completion `at` (Enter, or a click): its text into the composer,
    /// and run when it is whole.
    fn take_choice(&mut self, at: usize) -> Vec<Command> {
        let Some(choice) = self.choices().into_iter().nth(at) else {
            return Vec::new();
        };
        self.composer.clear();
        self.composer.insert_str(&choice.text);
        if choice.text.ends_with(' ') { Vec::new() } else { self.submit() }
    }

    /// Ctrl-P, or "+N" in the header: the project picker, with the next
    /// project picked — so Ctrl-P, Enter walks them, and typing finds one.
    fn pick_project(&mut self) {
        if self.projects.is_empty() {
            return;
        }
        self.pane = Pane::Conversation;
        self.help_open = false;
        self.composer.clear();
        self.composer.insert_str("/project ");
        let at = self.focus.as_ref().and_then(|f| self.projects.iter().position(|p| p == f));
        // Projects, then "all": after the last project comes all, after all the first.
        self.pick = at.map_or(0, |i| i + 1);
        self.picked = true;
        self.keep_pick = true;
    }

    /// Work waiting for the person's review, under the project filter.
    pub fn to_review_here(&self) -> Vec<&Ticket> {
        self.to_review().into_iter().filter(|t| self.in_focus(t)).collect()
    }

    /// Everything waiting on the person under the project filter: work to
    /// review, then tickets a member put down until the person does their part.
    pub fn for_you_here(&self) -> Vec<&Ticket> {
        let mut out = self.to_review_here();
        out.extend(self.tickets.iter().filter(|t| t.status == TicketStatus::Waiting && self.in_focus(t)));
        out
    }

    /// The words the board is narrowed to: being typed (`/find …`), or kept.
    pub fn board_query(&self) -> Option<String> {
        let typed = self.composer.text().strip_prefix("/find ").filter(|_| self.pane == Pane::Board).map(str::trim);
        typed.map(str::to_owned).or_else(|| self.board_query.clone()).map(|q| q.to_lowercase()).filter(|q| !q.is_empty())
    }

    /// The board's tickets in the order they are listed: by the menu — what
    /// waits for the person by section; work in progress; or everything by
    /// status, the finished folded into one line until shown (e) or found.
    pub fn board_order(&self) -> Vec<TicketId> {
        if let Some(query) = self.board_query() {
            // What matches, open work first by status, then done work, the latest first.
            let hit = |t: &&Ticket| {
                self.in_focus(t) && (t.title.to_lowercase().contains(&query) || t.body.to_lowercase().contains(&query) || format!("t-{}", t.id) == query)
            };
            let mut open: Vec<&Ticket> = self.tickets.iter().filter(hit).filter(|t| !t.status.is_closed()).collect();
            open.sort_by_key(|t| (status_rank(t.status), t.id));
            let mut closed: Vec<TicketId> = self.tickets.iter().filter(hit).filter(|t| t.status.is_closed()).map(|t| t.id).collect();
            closed.sort_unstable_by(|a, b| b.cmp(a));
            let mut out: Vec<TicketId> = open.into_iter().map(|t| t.id).collect();
            out.extend(closed);
            return out;
        }
        match self.board_menu {
            BoardMenu::Inbox => self.needs_you().into_iter().filter_map(|(_, n)| if let Need::Ticket(id) = n { Some(id) } else { None }).collect(),
            BoardMenu::Working => {
                let mut ids: Vec<TicketId> = self.tickets.iter().filter(|t| t.status == TicketStatus::InProgress && self.in_focus(t)).map(|t| t.id).collect();
                ids.sort_unstable();
                ids
            }
            BoardMenu::All => {
                // Work not yet started folds past a screenful, unless shown whole (e).
                let fold = |mut ids: Vec<TicketId>, status: TicketStatus| -> Vec<TicketId> {
                    if !self.board_expanded && matches!(status, TicketStatus::Todo | TicketStatus::Proposed | TicketStatus::Idea) {
                        ids.truncate(SECTION_ROWS);
                    }
                    ids
                };
                let group = |statuses: &[TicketStatus]| -> Vec<TicketId> { self.tickets.iter().filter(|t| statuses.contains(&t.status) && self.in_focus(t)).map(|t| t.id).collect() };
                let mut order = Vec::new();
                for status in [TicketStatus::Review, TicketStatus::Waiting, TicketStatus::InProgress, TicketStatus::Todo, TicketStatus::Proposed, TicketStatus::Idea] {
                    order.extend(fold(group(&[status]), status));
                }
                if self.board_expanded {
                    let mut done = group(&[TicketStatus::Done, TicketStatus::Cancelled]);
                    done.reverse();
                    order.extend(done);
                }
                order
            }
        }
    }

    /// The ticket picked on the board — the first listed until one is picked.
    pub fn selected_ticket(&self) -> Option<&Ticket> {
        let order = self.board_order();
        let id = self.board_selected.filter(|id| order.contains(id)).or_else(|| order.first().copied())?;
        self.tickets.iter().find(|t| t.id == id)
    }

    fn move_ticket(&mut self, step: isize) {
        let order = self.board_order();
        if order.is_empty() {
            return;
        }
        let at = self.selected_ticket().and_then(|t| order.iter().position(|id| *id == t.id)).unwrap_or(0) as isize;
        let next = order[(at + step).clamp(0, order.len() as isize - 1) as usize];
        // Another ticket reads from its top.
        if self.board_selected != Some(next) {
            self.board_scroll = 0;
        }
        self.board_selected = Some(next);
    }

    /// Where the screen put its clickable things, as last drawn.
    pub fn set_hits(&mut self, hits: Vec<(u16, u16, u16, Hit)>, divider: Option<Divider>) {
        self.hits = hits;
        self.divider = divider;
    }

    pub fn set_text_view(&mut self, view: Option<TextView>) {
        self.text_view = view;
    }

    /// The conversation spot under a screen cell, held to the text's edges.
    fn spot(&self, column: u16, row: u16) -> Option<Spot> {
        let v = self.text_view?;
        let row = row.clamp(v.y, v.y + v.height.saturating_sub(1));
        let column = column.clamp(v.x, v.x + v.width.saturating_sub(1));
        Some((v.top + (row - v.y) as usize, column - v.x))
    }

    /// A click: on a tab, it switches panes; on a ticket, it picks it; on the
    /// squad's edge, it takes hold of it to drag.
    pub fn on_click(&mut self, column: u16, row: u16) {
        // The line under the board's list: take hold of it to resize the list.
        if self.pane == Pane::Board
            && let Some(rule) = self.board_rule
            && (rule.rows.0..=rule.rows.1).contains(&row)
        {
            self.dragging_board = true;
            return;
        }
        // A column either side of the hairline, so it isn't a pixel hunt.
        if let Some(d) = self.divider
            && (d.top..d.bottom).contains(&row)
            && column + 1 >= d.x
            && column <= d.x + 1
        {
            self.dragging = true;
            return;
        }
        let hit = self.hits.iter().find(|(from, to, y, _)| *y == row && (*from..*to).contains(&column)).map(|h| h.3);
        match hit {
            Some(Hit::Pane(pane)) => {
                self.pane = pane;
                self.board_scroll = 0;
            }
            Some(Hit::Project(at)) => {
                let name = at.and_then(|i| self.projects.get(i)).map(|p| equipe_core::board::project_name(p)).unwrap_or_default();
                let commands = self.focus_on(&name);
                self.outbox.extend(commands);
            }
            Some(Hit::Projects) => self.pick_project(),
            Some(Hit::Side(side)) => self.open(side),
            Some(Hit::Choice(at)) => {
                let commands = self.take_choice(at);
                self.outbox.extend(commands);
            }
            Some(Hit::Squads) => {
                self.pane = Pane::Conversation;
                self.help_open = false;
                self.composer.clear();
                self.composer.insert_str("/squad ");
            }
            Some(Hit::Ticket(id)) => {
                self.pane = Pane::Board;
                if self.board_selected != Some(id) {
                    self.board_scroll = 0;
                }
                self.board_selected = Some(id);
            }
            None => {
                // On the conversation's text: the start of a selection.
                let inside = self.text_view.is_some_and(|v| (v.x..v.x + v.width).contains(&column) && (v.y..v.y + v.height).contains(&row));
                self.selection = None;
                self.press = if inside { self.spot(column, row) } else { None };
            }
        }
    }

    /// The board's keys, while nothing is typed — the same as the desktop's:
    /// a yes (accept and land it the project's way, "done", take a proposal),
    /// A how, r in words, n no, d the diff, c talk, m merge; j/k move, Space
    /// folds the ticket below, g i / g l / g b go to Inbox / In progress / All work.
    fn on_board_key(&mut self, code: KeyCode, shift: bool) -> Option<Vec<Command>> {
        let ticket = self.selected_ticket().cloned();
        if std::mem::take(&mut self.chord) {
            let menu = match code {
                KeyCode::Char('i') => Some(BoardMenu::Inbox),
                KeyCode::Char('l') => Some(BoardMenu::Working),
                KeyCode::Char('b') => Some(BoardMenu::All),
                _ => None,
            };
            if let Some(menu) = menu {
                self.open(Side::Menu(menu));
                return Some(Vec::new());
            }
        }
        match code {
            // Find: the board narrows as the words are typed.
            KeyCode::Char('f') | KeyCode::Char('/') => {
                self.composer.clear();
                self.composer.insert_str("/find ");
            }
            // Long sections and the finished, whole — or folded again.
            KeyCode::Char('e') => self.board_expanded = !self.board_expanded,
            KeyCode::Char('g') => self.chord = true,
            KeyCode::Char(' ') => self.board_detail_open = !self.board_detail_open,
            KeyCode::Up | KeyCode::Char('k') => self.move_ticket(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_ticket(1),
            KeyCode::Char('A') => {
                let ticket = ticket.filter(needs_way)?;
                self.ask(Question::Method(ticket.id));
            }
            KeyCode::Char('a') if shift => {
                let ticket = ticket.filter(needs_way)?;
                self.ask(Question::Method(ticket.id));
            }
            KeyCode::Char('a') | KeyCode::Char('y') => {
                let ticket = ticket.filter(|t| section_of(t).is_some())?;
                let commands = self.accept(ticket.id);
                // The next one comes up at once, so they go one after another.
                if self.question.is_none() {
                    self.next_after(ticket.id);
                }
                return Some(commands);
            }
            // A stalled run: r requeues it for its role, o reassigns it — each asked back first.
            KeyCode::Char('r') if ticket.as_ref().is_some_and(is_stalled) => {
                self.ask(Question::Recover(ticket?.id, RecoverHow::Requeue, new_session_id()));
            }
            KeyCode::Char('o') if ticket.as_ref().is_some_and(is_stalled) => {
                self.ask(Question::Recover(ticket?.id, RecoverHow::Reassign, new_session_id()));
            }
            KeyCode::Char('r') if ticket.as_ref().is_some_and(|t| t.status == TicketStatus::Waiting) => {
                let ticket = ticket?;
                // Asked item by item: its card, to answer each.
                if self.open_turn(ticket.id) {
                    return Some(Vec::new());
                }
                self.composer.insert_str(&format!("/resume T-{} ", ticket.id));
                self.flash = Some(t!("app.resume_prompt").into());
            }
            KeyCode::Char('r') => {
                let ticket = ticket.filter(|t| matches!(t.status, TicketStatus::Review | TicketStatus::Done))?;
                self.composer.insert_str(&format!("/reopen T-{} ", ticket.id));
                self.flash = Some(t!("app.reopen_prompt").into());
            }
            KeyCode::Char('n') => {
                let ticket = ticket.filter(|t| !t.status.is_closed())?;
                if matches!(ticket.status, TicketStatus::Proposed | TicketStatus::Idea) {
                    self.flash = Some(t!("app.dropped", id = ticket.id));
                    self.next_after(ticket.id);
                    return Some(vec![Command::Cancel { squad: self.squad.clone(), ticket: ticket.id, by: None, why: None }]);
                }
                self.ask(Question::Cancel(ticket.id));
            }
            KeyCode::Char('m') => {
                let ticket = ticket.filter(Ticket::not_on_main)?;
                self.ask(Question::Method(ticket.id));
            }
            // ⇧N: a new ticket of the person's own; ⇧E: the picked one's title, to change.
            KeyCode::Char('N') => {
                self.composer.clear();
                self.composer.insert_str("/new ");
                self.flash = Some(t!("app.new_prompt").into());
            }
            KeyCode::Char('E') => {
                let ticket = ticket?;
                self.composer.clear();
                self.composer.insert_str(&format!("/title T-{} {}", ticket.id, ticket.title));
                self.flash = Some(t!("app.title_prompt", id = ticket.id));
            }
            KeyCode::Char('d') => {
                let ticket = ticket.filter(|t| t.branch.is_some())?;
                self.view_diff = Some(ticket.id);
            }
            KeyCode::Char('c') | KeyCode::Enter => {
                let ticket = ticket?;
                let who = ticket.assignee.as_ref().or(ticket.owner.as_ref())?.clone();
                let at = self.agents.iter().position(|a| {
                    a.is_open() && a.member.as_ref().is_some_and(|m| m.name == who || m.role == who)
                })?;
                self.selected = at;
                self.pane = Pane::Conversation;
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    /// After acting on `done`: the next ticket listed after it — the rest of
    /// its section, then the next — or the one before it, at the end.
    fn next_after(&mut self, done: TicketId) {
        let list = self.board_order();
        let Some(at) = list.iter().position(|&id| id == done) else { return };
        let next = list[at + 1..].iter().chain(list[..at].iter().rev()).copied().find(|id| *id != done);
        if let Some(next) = next {
            self.board_selected = Some(next);
            self.board_scroll = 0;
        }
    }

    /// Tickets waiting for the person to accept or send back.
    pub fn to_review(&self) -> Vec<&Ticket> {
        self.tickets.iter().filter(|t| t.status == TicketStatus::Review).collect()
    }

    /// Who a message goes to when Enter is pressed, and whether that is someone
    /// other than the PM while a PM is on the team (so the PM hears about it).
    pub fn addressee(&self) -> Option<(String, bool)> {
        let agent = self.selected()?;
        let has_pm = self.agents.iter().any(|a| a.is_pm() && a.is_open());
        Some((agent.label(), agent.member.is_some() && !agent.is_pm() && has_pm))
    }

    /// Bring a member onto the squad. The selection stays where it is. A
    /// custom role edits a project's files only when the person says so.
    fn add_member(&mut self, role: &str, engine: Option<Engine>, custom_edits: bool) -> Vec<Command> {
        let id = new_session_id();
        let edits = roles::role_or_custom(role).edits || custom_edits;
        // Named by the core once it starts; until then, by its role.
        let member = Member { role: role.to_owned(), name: role.to_owned() };
        self.agents.push(Agent::new(id, Some(member), edits, self.cwd.clone()));
        vec![Command::Start {
            session: id,
            spec: SessionSpec {
                engine,
                model: None,
                access: if edits { Access::EditFiles } else { Access::ReadOnly },
                cwd: self.cwd.clone(),
                role: Some(role.to_owned()),
                squad: Some(self.squad.clone()),
            },
        }]
    }

    // ── events from the core ──

    pub fn on_event(&mut self, event: Event) -> Vec<Command> {
        match event {
            // The design system: a line of what it holds, when `/design` asked.
            Event::Design { squad, systems, folder, .. } if squad == self.squad => {
                if std::mem::take(&mut self.design_asked) {
                    self.flash = Some(design_summary(&systems, &folder));
                }
                return Vec::new();
            }
            // A member that leaves the squad leaves its list: a helper by the
            // same name may join later, and must not show twice.
            Event::SessionClosed { session } if self.agents.iter().any(|a| a.id == session && a.member.is_some()) => {
                let talked_to = self.selected().map(|a| a.id).filter(|id| *id != session);
                self.agents.retain(|a| a.id != session);
                self.selected = talked_to
                    .and_then(|id| self.agents.iter().position(|a| a.id == id))
                    .or_else(|| self.agents.iter().position(Agent::is_pm))
                    .unwrap_or(0);
                if self.watch == Some(session) {
                    self.watch = None;
                    self.frame = None;
                }
                return Vec::new();
            }
            Event::BrowserFrame { session, image, url } => {
                use base64::Engine as _;
                if self.watch == Some(session)
                    && let Ok(png) = base64::engine::general_purpose::STANDARD.decode(image.as_bytes())
                {
                    let seq = self.frame.as_ref().map_or(0, |f| f.seq + 1);
                    self.frame = Some(Frame { seq, session, png, url });
                }
                return Vec::new();
            }
            Event::PlanUsage { usage, engine } => {
                if engine == Engine::Claude {
                    self.plan = Some(usage);
                }
                self.engines.read(engine, usage);
                return Vec::new();
            }
            event @ (Event::EngineProposed { .. } | Event::EngineProposalClosed { .. } | Event::EngineSwitchingChanged { .. } | Event::ParallelChanged { .. } | Event::ModelChoiceChanged { .. }) => {
                self.on_engines_event(event);
                return Vec::new();
            }
            Event::Desktop { desktop } => {
                self.desktop = desktop;
                return Vec::new();
            }
            Event::DiskLevel { status } => {
                self.disk = status.level.is_warning().then_some(status);
                return Vec::new();
            }
            Event::TicketChanged { ticket, .. } => {
                // Its work may have moved on: count the changes again when shown.
                self.diffs.remove(&ticket.id);
                self.on_ticket(ticket);
                return Vec::new();
            }
            // Nemotron's reviews show in the desktop's ticket peek and in
            // `equipe review`; the console's board doesn't draw them yet.
            Event::CodeReviewed { .. } => return Vec::new(),
            Event::ApprovalRequested { approval, .. } => {
                self.approvals.push(approval);
                return Vec::new();
            }
            Event::ApprovalResolved { approval, .. } => {
                self.approvals.retain(|a| a.id != approval);
                return Vec::new();
            }
            event @ (Event::QuestionsAsked { .. } | Event::QuestionsClosed { .. }) => {
                self.on_questions(event);
                return Vec::new();
            }
            event @ (Event::TeamChangeProposed { .. } | Event::TeamChangeClosed { .. }) => {
                self.on_team_change(event);
                return Vec::new();
            }
            event @ (Event::RoutineProposed { .. } | Event::RoutineProposalClosed { .. } | Event::IdleWakeChanged { .. }) => {
                self.on_routine_event(event);
                return Vec::new();
            }
            event @ (Event::AcceptProposed { .. } | Event::AcceptClosed { .. }) => {
                self.on_accept(event);
                return Vec::new();
            }
            Event::ModeChanged { member: None, mode: Some(mode), .. } => {
                self.mode = mode;
                return Vec::new();
            }
            Event::ModeChanged { member: Some(name), mode, .. } => {
                if let Some(agent) = self.agents.iter_mut().find(|a| a.member.as_ref().is_some_and(|m| m.name == name)) {
                    agent.mode = mode;
                }
                return Vec::new();
            }
            _ => {}
        }
        let Some(id) = event.session() else {
            if let Event::Error { message, .. } = event {
                self.flash = Some(message);
            }
            return Vec::new();
        };
        // A member another screen brought in joins the team here too.
        if let Event::SessionStarted { squad: Some(squad), member, .. } = &event
            && *squad == self.squad
            && !self.agents.iter().any(|a| a.id == id)
        {
            self.agents.push(Agent::new(id, member.clone(), false, self.cwd.clone()));
        }
        // A session just started that turns out to be a lane: it leaves the list.
        if let Event::LaneOpened { of, project, kept, .. } = &event
            && let Some(at) = self.agents.iter().position(|a| a.id == id)
        {
            let mut lane = self.agents.remove(at);
            if self.selected > at {
                self.selected -= 1;
            }
            // Its conversation so far: what the member said about the project.
            // (A conversation the person opened starts empty.)
            if let Some(main) = self.agents.iter().find(|a| a.id == *of)
                && !*kept
                && main.thread_view == *project
            {
                lane.transcript = Transcript::from_entries(main.shown().into_iter().map(|e| e.into_owned()).collect());
            }
            lane.thread_view = None;
            lane.lane = Some(equipe_core::protocol::Lane { of: *of, project: project.clone(), kept: *kept, active: 0, pinned: false, pinned_at: 0 });
            self.lanes.push(lane);
            return Vec::new();
        }
        // A lane that goes back into its member: what was said in it stays, in
        // the member's conversation about that project.
        if let Event::SessionClosed { .. } = &event
            && let Some(at) = self.lanes.iter().position(|l| l.id == id)
        {
            let lane = self.lanes.remove(at);
            if let Some(of) = lane.lane
                && let Some(main) = self.agents.iter_mut().find(|a| a.id == of.of)
            {
                let back = main.current_thread().map(str::to_owned);
                main.transcript.push_local(Entry::Thread { project: of.project });
                for entry in lane.transcript.entries() {
                    main.transcript.push_local(entry.clone());
                }
                main.transcript.push_local(Entry::Thread { project: back });
            }
            if self.watch == Some(id) {
                self.watch = None;
                self.frame = None;
            }
            return Vec::new();
        }
        let Some(agent) = self.agents.iter_mut().chain(self.lanes.iter_mut()).find(|a| a.id == id) else {
            return Vec::new();
        };
        agent.transcript.apply(&event);
        let mut commands = Vec::new();
        match event {
            Event::SessionStarted { engine, model, member, project, .. } => {
                if member.is_some() {
                    agent.member = member;
                }
                agent.engine = Some(engine);
                agent.model = model;
                agent.state = AgentState::Ready;
                agent.base = project.clone();
                agent.desk = project;
                if let Some(text) = agent.pending.take() {
                    agent.start_working();
                    commands.push(Command::Submit { session: id, text, about: None });
                }
            }
            Event::UserMessage { .. } => {
                // Typed on another screen, perhaps: either way it is busy now.
                agent.start_working();
                agent.compacted = None;
                agent.suggestion = None;
                agent.scroll_back = 0;
                agent.unseen = 0;
                // The memos of one project are delivered together, into its
                // conversation; another project's wait for the next turn's end.
                agent.deliver_memos();
            }
            Event::SteerQueued { text, project, .. } => {
                agent.compacted = agent.compacted.filter(|c| *c != Compacted::Failed);
                agent.steering.push(text);
                agent.steering_in.push(project);
            }
            // Taken back (a memo first, else a steer not read), or sent at once.
            Event::MemoWithdrawn { text, .. } => {
                if let Some(at) = agent.queued.iter().position(|t| *t == text) {
                    agent.queued.remove(at);
                    if at < agent.queued_in.len() {
                        agent.queued_in.remove(at);
                    }
                } else {
                    agent.unsteer(&text);
                }
            }
            Event::QueueSent { texts, .. } => {
                for text in texts {
                    if let Some(at) = agent.queued.iter().position(|t| *t == text) {
                        agent.queued.remove(at);
                        if at < agent.queued_in.len() {
                            agent.queued_in.remove(at);
                        }
                    } else {
                        agent.unsteer(&text);
                    }
                }
            }
            Event::Estimated { estimate, .. } => agent.estimate = estimate,
            Event::Steered { text, .. } => agent.unsteer(&text),
            Event::Suggestion { text, .. } => {
                // Too late once it is at work again, or a memo is on its way.
                if agent.state != AgentState::Working && agent.queued.is_empty() {
                    agent.suggestion = Some(text);
                }
            }
            Event::MessageQueued { text, project, .. } => {
                agent.compacted = agent.compacted.filter(|c| *c != Compacted::Failed);
                agent.suggestion = None;
                agent.queued.push(text);
                agent.queued_in.push(project);
            }
            Event::Output { tokens, .. } => agent.output = tokens,
            Event::WorkStarted { ticket, project, workspace, .. } => {
                agent.ticket = Some(ticket);
                agent.base = workspace.as_ref().map_or(project, |ws| ws.path.clone());
                agent.branch = workspace.map(|ws| ws.branch);
                // Its first turn on the ticket starts right away.
                agent.start_working();
                agent.scroll_back = 0;
                agent.unseen = 0;
            }
            Event::WorkEnded { .. } => {
                agent.ticket = None;
                agent.branch = None;
                agent.base = agent.desk.clone();
            }
            Event::ModelKnown { model, .. } => agent.model = Some(model),
            Event::SubagentStarted { id, what, .. } => agent.subagents.push((id, what, None)),
            Event::SubagentStep { id, step, .. } => {
                if let Some(sub) = agent.subagents.iter_mut().find(|s| s.0 == id) {
                    sub.2 = Some(step);
                }
            }
            Event::SubagentEnded { id, .. } => agent.subagents.retain(|s| s.0 != id),
            Event::Compacting { .. } => {
                agent.compacting = Some(Instant::now());
                agent.compacted = None;
            }
            // Said above the prompt: done for a moment, failed until the person speaks.
            Event::Compacted { .. } => {
                agent.compacting = None;
                agent.compacted = Some(Compacted::Done(Instant::now()));
            }
            Event::CompactFailed { .. } => {
                agent.compacting = None;
                agent.compacted = Some(Compacted::Failed);
            }
            Event::TurnEnded { usage, .. } => {
                agent.subagents.clear();
                agent.compacting = None;
                // Unread, it comes back as a memo, delivered now.
                agent.steering.clear();
                agent.steering_in.clear();
                if agent.state == AgentState::Working {
                    agent.state = AgentState::Ready;
                }
                agent.stop_working();
                if let Some(u) = usage {
                    agent.tokens += u.total();
                    agent.seen.0 += u.total();
                    agent.seen.1 += u.cache_tokens.unwrap_or(0);
                    if let (Some(used), Some(window)) = (u.context_tokens, u.context_window) {
                        agent.context = Some((used, window));
                    }
                }
            }
            Event::SessionClosed { .. } => agent.state = AgentState::Closed,
            Event::Error { message, .. } if agent.state == AgentState::Starting => {
                agent.state = AgentState::Failed;
                // Said in the footer too: the member may not be the one on screen.
                let again = agent.member.as_ref().map(|m| t!("app.add_tries_again", role = m.role)).unwrap_or_default();
                self.flash = Some(t!("app.couldnt_join", name = agent.label(), message = message, again = again));
            }
            _ => {}
        }
        commands
    }

    fn on_ticket(&mut self, ticket: Ticket) {
        let was = self.tickets.iter().find(|t| t.id == ticket.id).map(|t| t.status);
        if ticket.status == TicketStatus::Done
            && was.is_some_and(|s| s != TicketStatus::Done)
            && let Some(branch) = &ticket.branch
        {
            self.accepted.push((ticket.id, ticket.title.clone(), branch.clone()));
        }
        // Ready once handed in — or once its design QA passes, when a designer checks it first.
        let was_ready = self.tickets.iter().any(|t| t.id == ticket.id && t.ready_for_review());
        if ticket.ready_for_review() && !was_ready {
            self.flash = Some(t!("app.ticket_ready", id = ticket.id));
        }
        if ticket.status == TicketStatus::Waiting && was != Some(TicketStatus::Waiting) {
            // Its asks are in the conversation, one under another; here, how many.
            let name = ticket.assignee.clone().or(ticket.owner.clone()).unwrap_or_default();
            self.flash = Some(t!("app.ticket_waits", id = ticket.id, name = name, count = ticket.asks().len().max(1)));
        }
        match self.tickets.iter_mut().find(|t| t.id == ticket.id) {
            Some(slot) => *slot = ticket,
            None => {
                self.tickets.push(ticket);
                self.tickets.sort_by_key(|t| t.id);
            }
        }
    }

    // ── input ──

    pub fn on_paste(&mut self, text: &str) {
        self.flash = None;
        // An image file dropped on the terminal arrives as its path: attach it.
        if let Some(path) = image_path(text) {
            self.attach_image(&path);
            return;
        }
        // A screenshot typed down the terminal (⌃⇧V from the person's Mac).
        match crate::clip::pasted_image(text) {
            Some(Ok(path)) => self.attach_image(&path),
            Some(Err(why)) => self.flash = Some(why),
            None => self.composer.insert_str(text),
        }
    }

    /// Put an image in the message: the member looks at it when it reads it.
    pub fn attach_image(&mut self, path: &std::path::Path) {
        self.composer.insert_str(&format!("[image: {}] ", path.display()));
        self.flash = Some(t!("app.image_attached").into());
    }

    /// The rows the open ticket shows in on the board, as last drawn.
    pub fn set_board_detail(&mut self, rows: Option<(u16, u16)>) {
        self.board_detail = rows;
    }

    /// The wheel (or a button) at screen row `row`: on the board, over the
    /// open ticket it reads on; anywhere else it is `on_mouse`.
    pub fn on_mouse_at(&mut self, kind: MouseEventKind, row: u16, now: Instant) {
        let up = match kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            _ => return self.on_mouse(kind, now),
        };
        if self.pane == Pane::Board && self.board_detail.is_some_and(|(top, bottom)| (top..=bottom).contains(&row)) {
            let in_gesture = self.last_wheel.is_some_and(|(at, was_up)| was_up == up && now.duration_since(at) < WHEEL_GESTURE);
            self.last_wheel = Some((now, up));
            let lines = if in_gesture { 1 } else { WHEEL_NOTCH };
            self.scroll(if up { lines } else { -lines });
            return;
        }
        self.on_mouse(kind, now);
    }

    pub fn on_mouse(&mut self, kind: MouseEventKind, now: Instant) {
        self.mouse(kind, now);
        self.follow_watch();
    }

    /// Watching a browser follows the member talked to.
    fn follow_watch(&mut self) {
        let Some(watched) = self.watch else { return };
        let Some(id) = self.selected().map(|a| a.id) else { return };
        if id != watched {
            self.watch = Some(id);
            self.frame = None;
            self.outbox.push(Command::WatchBrowser { squad: self.squad.clone(), session: Some(id) });
        }
    }

    /// Ctrl-W with nothing typed: watch the selected member's browser in a
    /// pane, or stop.
    fn toggle_watch(&mut self) -> Vec<Command> {
        let session = match self.watch {
            Some(_) => None,
            None => self.selected().map(|a| a.id),
        };
        self.watch(session)
    }

    fn watch(&mut self, session: Option<SessionId>) -> Vec<Command> {
        if session.is_none() && self.watch.is_none() {
            return Vec::new();
        }
        self.watch = session;
        self.frame = None;
        self.flash = Some(match session {
            Some(_) => t!("app.watching").into(),
            None => t!("app.stopped_watching").into(),
        });
        vec![Command::WatchBrowser { squad: self.squad.clone(), session }]
    }

    fn mouse(&mut self, kind: MouseEventKind, now: Instant) {
        if let MouseEventKind::Up(_) = kind {
            self.dragging = false;
            self.dragging_board = false;
            // Letting go after dragging over text copies it.
            if self.press.take().is_some() && self.selection.is_some_and(|(a, b)| a != b) {
                self.copy_selection = true;
            }
            return;
        }
        let up = match kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            _ => return,
        };
        // A trackpad's stream of events moves a line each; a lone notch, three.
        let in_gesture = self.last_wheel.is_some_and(|(at, was_up)| was_up == up && now.duration_since(at) < WHEEL_GESTURE);
        self.last_wheel = Some((now, up));
        // On the board the wheel walks the tickets, a notch at a time.
        if self.pane == Pane::Board {
            if !in_gesture {
                self.move_ticket(if up { -1 } else { 1 });
            }
            return;
        }
        let lines = if in_gesture { 1 } else { WHEEL_NOTCH };
        self.scroll(if up { lines } else { -lines });
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging || self.dragging_board
    }

    /// The line between the squad and the conversation, held.
    pub fn is_dragging_divider(&self) -> bool {
        self.dragging
    }

    /// The board's line between its list and the open ticket, held.
    pub fn is_dragging_board_rule(&self) -> bool {
        self.dragging_board
    }

    pub fn set_board_rule(&mut self, rule: Option<BoardRule>) {
        self.board_rule = rule;
    }

    /// The squad's edge follows the mouse while held; the view keeps it within
    /// bounds.
    pub fn on_drag(&mut self, column: u16, row: u16) {
        if let (true, Some(rule)) = (self.dragging_board, self.board_rule) {
            self.board_split = Some(row.saturating_sub(rule.list_top).max(3));
            return;
        }
        if let (true, Some(d)) = (self.dragging, self.divider) {
            self.squad_width = Some(column.saturating_sub(d.body_x).saturating_sub(1));
            return;
        }
        // Selecting: past the top or bottom edge the conversation scrolls along.
        let (Some(anchor), Some(view)) = (self.press, self.text_view) else {
            return;
        };
        if row < view.y {
            self.scroll(1);
        } else if row >= view.y + view.height {
            self.scroll(-1);
        }
        if let Some(head) = self.spot(column, row) {
            self.selection = Some((anchor, head));
        }
    }

    /// What the screen holds, as last drawn: the page size, and how far the
    /// conversation and the board can scroll. Scrolling stops at the ends rather
    /// than running on past them (and having to come back before anything moves).
    pub fn set_extent(&mut self, page: usize, conversation_max: usize, board_max: usize) {
        self.page = page.max(3);
        self.conversation_max = conversation_max;
        self.board_max = board_max;
        if let Some(agent) = self.viewed_mut() {
            agent.scroll_back = agent.scroll_back.min(conversation_max);
        }
        self.board_scroll = self.board_scroll.min(board_max);
    }

    pub fn on_key(&mut self, key: KeyEvent, now: Instant) -> Vec<Command> {
        let before = self.composer.text().to_owned();
        let commands = self.key(key, now);
        self.follow_watch();
        // A new text starts completion over — unless the key itself picked
        // a choice (Ctrl-P opens the picker on the next project).
        if self.composer.text() != before && !std::mem::take(&mut self.keep_pick) {
            self.pick = 0;
            self.picked = false;
            self.dismissed = None;
        }
        commands
    }

    /// What could complete the composer's text: commands after `/`, their
    /// arguments from the board and the squad, names after `@`.
    pub fn choices(&self) -> Vec<commands::Choice> {
        let text = self.composer.text();
        if text.is_empty() || text.contains('\n') || self.dismissed.as_deref() == Some(text) {
            return Vec::new();
        }
        let tickets = |statuses: &[TicketStatus]| -> Vec<(TicketId, &str)> {
            self.tickets.iter().filter(|t| statuses.contains(&t.status)).map(|t| (t.id, t.title.as_str())).collect()
        };
        let ctx = commands::Context {
            review: tickets(&[TicketStatus::Review]),
            reopenable: tickets(&[TicketStatus::Review, TicketStatus::Done]),
            waiting: tickets(&[TicketStatus::Waiting]),
            open: tickets(&[
                TicketStatus::Proposed,
                TicketStatus::Todo,
                TicketStatus::InProgress,
                TicketStatus::Waiting,
                TicketStatus::Review,
            ]),
            unmerged: self.tickets.iter().filter(|t| t.not_on_main()).map(|t| (t.id, t.title.as_str())).collect(),
            members: self.agents.iter().filter_map(|a| a.member.as_ref().map(|m| (m.name.as_str(), m.role.as_str()))).collect(),
            roles: roles::ROLES.iter().map(|r| r.id).collect(),
            // Read only when it's wanted: it opens every squad's journal.
            squads: if text.starts_with("/squad ") { self.other_squads() } else { Vec::new() },
            mode: Some(self.mode),
            projects: self
                .projects
                .iter()
                .map(|p| {
                    let status = self.project_status(p);
                    let mut about = Vec::new();
                    if status.for_you > 0 {
                        about.push(t!("app.project_for_you", n = status.for_you));
                    }
                    if status.working > 0 {
                        about.push(t!("app.project_working", n = status.working));
                    }
                    if self.focus.as_ref() == Some(p) {
                        about.push(t!("app.in_focus").into());
                    }
                    (equipe_core::board::project_name(p), about.join(" · "))
                })
                .collect(),
            member_modes: self.agents.iter().filter_map(|a| Some((a.member.as_ref()?.name.as_str(), a.mode?))).collect(),
            member_models: self.agents.iter().filter_map(|a| Some((a.member.as_ref()?.name.as_str(), engine_models(a)))).collect(),
            selected_models: self.agents.get(self.selected).map(engine_models).unwrap_or_default(),
        };
        commands::complete(text, &ctx)
    }

    /// What the person would likely type next, offered greyed in the empty
    /// composer — only when the moment calls for one: work waits for their
    /// review, or a member asked them to sign in somewhere.
    pub fn hint(&self) -> Option<String> {
        if !self.composer.is_empty() || !self.approvals.is_empty() || self.pane != Pane::Conversation || self.help_open {
            return None;
        }
        let asked_to_sign_in = self.selected().and_then(|a| a.transcript.entries().iter().rev().find_map(|e| match e {
            Entry::Reply { text } => Some(text.contains("equipe browser") || text.contains("/browser")),
            Entry::User { .. } => Some(false),
            _ => None,
        }));
        if asked_to_sign_in == Some(true) {
            return Some("/browser".into());
        }
        if let Some(guess) = self.selected().and_then(|a| a.suggestion.clone()).filter(|_| self.suggestions) {
            return Some(guess);
        }
        self.to_review_here().iter().map(|t| t.id).max().map(|id| format!("/accept T-{id}"))
    }

    fn key(&mut self, key: KeyEvent, now: Instant) -> Vec<Command> {
        // While iTerm2 sends an upload, its keystrokes are the upload.
        if let Some(upload) = &mut self.upload {
            match upload.take(key) {
                UploadStep::More => {}
                UploadStep::Cancelled => {
                    self.upload = None;
                    self.flash = Some(t!("app.no_image_sent").into());
                }
                UploadStep::Done(data) => {
                    self.upload = None;
                    self.uploaded = Some(data);
                }
            }
            return Vec::new();
        }
        // Any key puts a selection away.
        self.selection = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if let Some(question) = self.question.take()
            && self.composer.is_empty()
            && !ctrl
            && !alt
            && let Some(commands) = self.answer(question, key.code)
        {
            return commands;
        }
        if !(ctrl && key.code == KeyCode::Char('c')) {
            self.quit_armed = None;
            self.flash = None;
        }
        // A folder waiting to be added: `y` adds it, any other key leaves it out.
        // The repository equipe was run in is only offered: `n` is remembered,
        // and any other key goes on to do what it does.
        if let Some(adding) = self.confirming.take() {
            let plain = !ctrl && !alt;
            if key.code == KeyCode::Char('y') && plain {
                self.add_folder(adding);
                return Vec::new();
            }
            let path = adding.folder.path.display().to_string();
            if !adding.offered {
                self.flash = Some(t!("app.not_added", path = path));
                return Vec::new();
            }
            if key.code == KeyCode::Char('n') && plain {
                self.flash = Some(t!("app.not_added_never", path = path));
                self.declined = Some(adding.folder.path);
                return Vec::new();
            }
        }
        // The help and usage screens close on Esc, or as soon as the person types.
        if (self.help_open || self.usage_open) && (key.code == KeyCode::Esc || matches!(key.code, KeyCode::Char(_) | KeyCode::Enter)) {
            self.help_open = false;
            self.usage_open = false;
            if key.code == KeyCode::Esc {
                return Vec::new();
            }
        }
        // A waiting ticket's card, open: its letters, ↑↓, s — while nothing else is typed.
        if let Some(commands) = self.on_turn_key(key.code, ctrl, alt) {
            return commands;
        }
        // A member's questions on screen: numbers pick, o for their own words,
        // Enter on — while nothing else is typed.
        if let Some(commands) = self.on_decide_key(key.code, ctrl, alt) {
            return commands;
        }
        // Work the person said in words to accept, in the conversation they said it: y confirms, n says no.
        if let Some(commands) = self.on_accept_key(key.code, ctrl, alt) {
            return commands;
        }
        // A change to the team the PM proposed, in its conversation: y approves, n says no.
        if let Some(commands) = self.on_team_key(key.code, ctrl, alt) {
            return commands;
        }
        // A routine the PM proposed, in its conversation: y turns it on, n says no.
        if let Some(commands) = self.on_routine_key(key.code, ctrl, alt) {
            return commands;
        }
        // Moving members between engines: y makes the moves, n leaves them, u undoes.
        if let Some(commands) = self.on_engines_key(key.code, ctrl, alt) {
            return commands;
        }
        // Completion, while it offers something: ↑↓ pick, Tab takes, Enter takes
        // (and runs what is whole), Esc puts it away.
        // A character typed takes none of them: not worked out for it (a
        // folder's completion reads the folder, on every key otherwise).
        let choices = if ctrl || alt || matches!(key.code, KeyCode::Char(_)) { Vec::new() } else { self.choices() };
        if !choices.is_empty() {
            let picked = self.pick.min(choices.len() - 1);
            match key.code {
                KeyCode::Up => {
                    self.pick = (picked + choices.len() - 1) % choices.len();
                    self.picked = true;
                    return Vec::new();
                }
                KeyCode::Down => {
                    self.pick = (picked + 1) % choices.len();
                    self.picked = true;
                    return Vec::new();
                }
                KeyCode::Esc => {
                    self.dismissed = Some(self.composer.text().to_owned());
                    return Vec::new();
                }
                // Enter after a space sends what is typed, unless a choice was
                // picked by hand: "/accept " must never accept a ticket nobody chose.
                // So does Enter after a `/`: a folder typed whole is the folder
                // meant, not its first subfolder.
                KeyCode::Enter if self.composer.text().ends_with([' ', '/']) && !self.picked => {}
                KeyCode::Tab if !shift => {
                    let choice = &choices[picked];
                    self.composer.clear();
                    self.composer.insert_str(&choice.text);
                    return Vec::new();
                }
                KeyCode::Enter if !shift => return self.take_choice(picked),
                _ => {}
            }
        }
        // → on an empty composer takes the greyed suggestion.
        if key.code == KeyCode::Right && self.composer.is_empty()
            && let Some(hint) = self.hint()
        {
            self.composer.insert_str(&hint);
            return Vec::new();
        }
        // Esc on the board lets a search go before it leaves the board.
        if key.code == KeyCode::Esc
            && self.pane == Pane::Board
            && (self.board_query.is_some() || self.composer.text().starts_with("/find"))
        {
            self.board_query = None;
            if self.composer.text().starts_with("/find") {
                self.composer.clear();
            }
            return Vec::new();
        }
        // A request for permission answers to one key — while nothing is being
        // typed, and not on the board, where the same keys act on tickets: an
        // "a" meant to accept a ticket must never allow a command for good.
        if let (Some(approval), true, false, false, Pane::Conversation) =
            (self.approvals.first(), self.composer.is_empty(), ctrl, alt, self.pane)
        {
            // As every need is answered: y or a allows once, A always, n declines.
            let decision = match key.code {
                KeyCode::Char('A') => Some(Decision::Always),
                KeyCode::Char('a') if shift => Some(Decision::Always),
                KeyCode::Char('y' | 'a') => Some(Decision::Allow),
                KeyCode::Char('n') => Some(Decision::Deny),
                _ => None,
            };
            if let Some(decision) = decision {
                return vec![Command::Decide { squad: self.squad.clone(), approval: approval.id, decision, words: None, said: None }];
            }
            // The screen a send would go from, in Preview.
            if key.code == KeyCode::Char('o')
                && let Some(preview) = &approval.preview
            {
                let _ = equipe_providers::platform::open(preview);
                return Vec::new();
            }
        }
        // On the board, with nothing typed, single keys act on the picked ticket.
        if self.pane == Pane::Board && self.composer.is_empty() && !ctrl && !alt
            && let Some(commands) = self.on_board_key(key.code, shift)
        {
            return commands;
        }
        // Ctrl-O unfolds (and folds again) long runs of tool use.
        if key.code == KeyCode::Char('o') && ctrl && self.pane == Pane::Conversation {
            if let Some(agent) = self.viewed_mut() {
                agent.expanded = !agent.expanded;
            }
            return Vec::new();
        }
        match key.code {
            KeyCode::Char('c') if ctrl => return self.ctrl_c(now),
            KeyCode::Char('b') if ctrl => self.toggle_board(),
            // Ctrl-P picks a project to filter to.
            KeyCode::Char('p') if ctrl => self.pick_project(),
            // Alt-1…9 filters to a project at once, Alt-0 the whole squad —
            // where the terminal sends Alt (iTerm2's Option sends Esc+).
            KeyCode::Char(c @ '0'..='9') if alt && !self.projects.is_empty() => {
                let name = match c.to_digit(10).and_then(|n| (n as usize).checked_sub(1)) {
                    Some(at) => match self.projects.get(at) {
                        Some(project) => board::project_name(project),
                        None => return Vec::new(),
                    },
                    None => "all".to_owned(),
                };
                return self.focus_on(&name);
            }
            KeyCode::Enter if alt || shift => self.composer.newline(),
            KeyCode::Char('j') if ctrl => self.composer.newline(),
            // Ctrl-V: the clipboard's image, if it holds one (the loop reads it).
            KeyCode::Char('v') if ctrl => self.paste_image = true,
            // A line ending in `\` continues: the way to a new line in terminals
            // that can't tell Shift-Enter from Enter.
            KeyCode::Enter if self.composer.before_cursor().ends_with('\\') => {
                self.composer.backspace();
                self.composer.newline();
            }
            KeyCode::Enter => return self.submit(),
            KeyCode::Esc if self.pane == Pane::Board => self.pane = Pane::Conversation,
            KeyCode::Esc => return self.interrupt(),
            // With words typed to a member at work: a memo for after this turn.
            KeyCode::Tab if !self.composer.is_empty() && !self.composer.text().starts_with('/') && self.viewed().is_some_and(|a| a.state == AgentState::Working) => {
                return self.send(true);
            }
            KeyCode::Tab => self.cycle(1),
            KeyCode::BackTab => self.cycle(-1),
            KeyCode::PageUp => self.scroll(self.page as isize),
            KeyCode::PageDown => self.scroll(-(self.page as isize)),
            KeyCode::Up if !self.composer.recall_older() => self.scroll(1),
            KeyCode::Down if !self.composer.recall_newer() => self.scroll(-1),
            KeyCode::Up | KeyCode::Down => {}
            KeyCode::Left => self.composer.left(),
            KeyCode::Right => self.composer.right(),
            // With nothing typed, Home goes back to the beginning.
            KeyCode::Home if self.composer.is_empty() => self.scroll(isize::MAX / 2),
            KeyCode::Home => self.composer.home(),
            // With nothing typed, End jumps back to the latest line.
            KeyCode::End if self.composer.is_empty() => self.jump_to_latest(),
            KeyCode::End => self.composer.end(),
            KeyCode::Char('a') if ctrl => self.composer.home(),
            KeyCode::Char('e') if ctrl => self.composer.end(),
            KeyCode::Char('u') if ctrl => self.composer.clear(),
            KeyCode::Char('w') if ctrl && self.composer.is_empty() => return self.toggle_watch(),
            KeyCode::Char('g') if ctrl => self.open_reply_images(),
            KeyCode::Char('w') if ctrl => self.composer.delete_word(),
            KeyCode::Backspace => self.composer.backspace(),
            KeyCode::Delete => self.composer.delete(),
            KeyCode::Char(c) if !ctrl && !alt => self.composer.insert_char(c),
            _ => {}
        }
        Vec::new()
    }

    fn toggle_board(&mut self) {
        self.pane = if self.pane == Pane::Board { Pane::Conversation } else { Pane::Board };
        // The board opens on what waits for the person, while anything does.
        if self.pane == Pane::Board {
            self.board_menu = if self.needs_you_count() > 0 { BoardMenu::Inbox } else { BoardMenu::All };
        }
        self.board_scroll = 0;
    }

    fn ctrl_c(&mut self, now: Instant) -> Vec<Command> {
        // First, Ctrl-C clears a draft — the habit from every shell.
        if !self.composer.is_empty() {
            self.composer.clear();
            return Vec::new();
        }
        match self.quit_armed {
            Some(at) if now.duration_since(at) <= QUIT_WINDOW => self.should_quit = true,
            _ => {
                self.quit_armed = Some(now);
                self.flash = Some(t!("app.ctrl_c_again").into());
            }
        }
        Vec::new()
    }

    fn interrupt(&mut self) -> Vec<Command> {
        match self.viewed() {
            Some(agent) if agent.state == AgentState::Working => vec![Command::Interrupt { session: agent.id }],
            _ => Vec::new(),
        }
    }

    fn cycle(&mut self, step: isize) {
        // Tab walks the conversations in the side list: the PM, the team.
        let lines: Vec<Side> = self.side().into_iter().filter(|s| matches!(s, Side::Pm | Side::Member(_))).collect();
        let n = lines.len() as isize;
        if n > 0 {
            let at = lines.iter().position(|s| *s == self.side_open()).unwrap_or(0) as isize;
            self.open(lines[(at + step).rem_euclid(n) as usize]);
        }
        self.pane = Pane::Conversation;
    }

    fn jump_to_latest(&mut self) {
        if let Some(agent) = self.viewed_mut() {
            agent.scroll_back = 0;
            agent.unseen = 0;
        }
    }

    fn scroll(&mut self, lines: isize) {
        let moved = |at: usize, by: isize, max: usize| (at as isize).saturating_add(by).clamp(0, max.min(isize::MAX as usize) as isize) as usize;
        match self.pane {
            // The board reads top-down; the conversation bottom-up.
            Pane::Board => self.board_scroll = moved(self.board_scroll, -lines, self.board_max),
            Pane::Conversation => {
                let max = self.conversation_max;
                if let Some(agent) = self.viewed_mut() {
                    agent.scroll_back = moved(agent.scroll_back, lines, max);
                    if agent.scroll_back == 0 {
                        agent.unseen = 0;
                    }
                }
            }
        }
    }

    fn submit(&mut self) -> Vec<Command> {
        self.send(false)
    }

    /// Send what is typed. To a member at work it steers the work — read at its
    /// next step, nothing stopped — unless `later`: then a memo for when this
    /// turn ends.
    fn send(&mut self, later: bool) -> Vec<Command> {
        if self.composer.is_empty() {
            return Vec::new();
        }
        let text = self.composer.take();
        if let Some(command) = text.strip_prefix('/') {
            return self.slash(command);
        }
        let mut target = self.selected;
        let mut text = text;
        // `@frontend fix the header` goes to frontend without leaving this view.
        if let Some(mention) = text.strip_prefix('@') {
            let (name, rest) = mention.split_once(char::is_whitespace).unwrap_or((mention, ""));
            match self.agents.iter().position(|a| a.is_open() && a.member.as_ref().is_some_and(|m| m.name == name)) {
                Some(i) if rest.trim().is_empty() => {
                    // Just `@frontend`: go and talk to it.
                    self.open(if Some(i) == self.pm_index() { Side::Pm } else { Side::Member(i) });
                    return Vec::new();
                }
                Some(i) => {
                    target = i;
                    text = rest.trim().to_owned();
                }
                None => {
                    self.composer.insert_str(&text);
                    self.flash = Some(t!("app.no_one_called_at", name = name));
                    return Vec::new();
                }
            }
        }
        // A ticket open: what is said steers its work, while a member is on
        // it; otherwise it is said to the PM, about the ticket.
        let mut on_ticket = false;
        if let Some(ticket) = self.opened
            && target == self.selected
        {
            if self.agents.get(target).is_some_and(|a| a.ticket == Some(ticket)) {
                on_ticket = true;
            } else {
                target = self.pm_index().unwrap_or(0);
                text = format!("About T-{ticket}: {text}");
            }
        }
        let away = target != self.selected || self.pane == Pane::Board;
        // The PM on a ticket of its own talks beside that work — its lane's
        // state, or a fresh one's.
        let (state, about) = match self.agents.get(target) {
            Some(agent) if !on_ticket && (target == self.selected || Some(target) == self.pm_index()) => match self.lane_of(agent) {
                Some(lane) => (lane.state, None),
                None if agent.state == AgentState::Working && agent.member.is_some() && self.talks_beside(agent) => {
                    (AgentState::Ready, agent.ticket.map(|t| format!("T-{t}")))
                }
                None => (agent.state, None),
            },
            Some(agent) => (agent.state, None),
            None => return Vec::new(),
        };
        // What it is about: the project this screen shows, whatever another looks at.
        let said_about = Some(self.focus.as_deref().map(equipe_core::board::project_name));
        let Some(agent) = self.agents.get_mut(target) else {
            return Vec::new();
        };
        let name = agent.label();
        if let (AgentState::Ready, Some(project)) = (state, &about) {
            self.flash = Some(t!("app.answers_beside", name = name, project = project));
            return vec![Command::Submit { session: agent.id, text, about: said_about.clone() }];
        }
        match state {
            // The message shows once the daemon echoes it, the same on every screen.
            AgentState::Ready => {
                if away {
                    self.flash = Some(t!("app.sent_to", name = name));
                }
                vec![Command::Submit { session: agent.id, text, about: said_about.clone() }]
            }
            AgentState::Working if later || agent.engine != Some(Engine::Claude) => {
                // A memo: the core holds it until the turn ends.
                self.flash = Some(t!("app.left_memo", name = name));
                vec![Command::SubmitLater { session: agent.id, text, about: said_about.clone() }]
            }
            AgentState::Working => {
                // Steering: read at its next step, the work carrying on.
                self.flash = Some(t!("app.reads_next_step", name = name));
                vec![Command::Submit { session: agent.id, text, about: said_about.clone() }]
            }
            AgentState::Starting => {
                // Sent as soon as the session is up.
                agent.pending = Some(text);
                Vec::new()
            }
            AgentState::Closing | AgentState::Closed | AgentState::Failed => {
                self.composer.insert_str(&text);
                self.flash = Some(t!("app.no_longer_on_squad", name = name));
                Vec::new()
            }
        }
    }

    /// `/lang`: what is in use, or a pick — for every screen, and at once here.
    fn set_lang(&mut self, word: &str) -> Vec<Command> {
        let home = equipe_providers::credentials::equipe_home();
        if word.is_empty() {
            self.flash = Some(format!("{} · /lang {}", crate::lang::now(&home), crate::lang::codes()));
            return Vec::new();
        }
        let Some(choice) = crate::lang::parse_choice(word) else {
            self.flash = Some(t!("lang.unknown", word = word, codes = crate::lang::codes()));
            return Vec::new();
        };
        match crate::lang::choose(&home, choice) {
            Ok(lang) => {
                self.flash = Some(match choice {
                    Some(_) => t!("lang.picked", name = crate::lang::name(lang)),
                    None => t!("lang.picked_system", name = crate::lang::name(lang)),
                });
                // What equipe says in the conversations follows.
                vec![Command::Language { lang: lang.code().to_owned() }]
            }
            Err(why) => {
                self.flash = Some(why);
                Vec::new()
            }
        }
    }

    /// `/unqueue`: the last message waiting for the member in view — a steer
    /// it hasn't read, else a memo — taken back into the box.
    fn unqueue_last(&mut self) -> Vec<Command> {
        let Some(agent) = self.agents.get(self.selected) else {
            return Vec::new();
        };
        let Some(text) = agent.steering.last().or(agent.queued.last()).cloned() else {
            self.flash = Some(t!("app.nothing_waiting").into());
            return Vec::new();
        };
        let session = agent.id;
        self.composer.insert_str(&text);
        self.flash = Some(t!("app.unqueued").into());
        vec![Command::Unqueue { session, text }]
    }

    /// `/now`: the member's turn stops and everything waiting goes to it at
    /// once, as one message — the steers, then the memos.
    fn send_waiting_now(&mut self) -> Vec<Command> {
        let Some(agent) = self.agents.get(self.selected) else {
            return Vec::new();
        };
        let texts: Vec<String> = agent.steering.iter().chain(&agent.queued).cloned().collect();
        if texts.is_empty() {
            self.flash = Some(t!("app.nothing_waiting").into());
            return Vec::new();
        }
        self.flash = Some(t!("app.sent_now").into());
        vec![Command::SendNow { session: agent.id, texts }]
    }

    fn slash(&mut self, command: &str) -> Vec<Command> {
        let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
        let rest = rest.trim();
        match name {
            "add" => self.add(rest),
            "board" => {
                self.toggle_board();
                Vec::new()
            }
            "find" => {
                let words = rest.trim();
                self.board_query = (!words.is_empty()).then(|| words.to_owned());
                self.pane = Pane::Board;
                self.board_selected = None;
                if words.is_empty() {
                    self.flash = Some(t!("app.find_usage").into());
                }
                Vec::new()
            }
            "tidy" => match self.agents.iter().find(|a| a.is_pm()) {
                Some(pm) => vec![Command::Submit {
                    session: pm.id,
                    text: "Look the board over for tickets that have gone stale, overlap or no longer fit, and propose \
what to do with each — close, merge into another, or keep, and why. Don't cancel anything yourself; I'll decide."
                        .into(),
                    about: None,
                }],
                None => {
                    self.flash = Some(t!("app.no_pm").into());
                    Vec::new()
                }
            },
            "accept" | "merge" | "reopen" | "resume" | "cancel" => self.decide(name, rest),
            "unqueue" => self.unqueue_last(),
            "now" => self.send_waiting_now(),
            "answer" => {
                match board::parse_ticket_id(rest.trim()).filter(|_| !rest.trim().is_empty()) {
                    Some(id) => {
                        if !self.open_turn(id) && self.flash.is_none() {
                            self.flash = Some(t!("app.turn_not_waiting", id = id));
                        }
                    }
                    None => {
                        let waiting: Vec<String> = self.tickets.iter().filter(|t| t.status == TicketStatus::Waiting).map(|t| format!("T-{}", t.id)).collect();
                        self.flash = Some(match waiting.as_slice() {
                            [] => t!("app.which_ticket", verb = "answer"),
                            ids => t!("app.which_ticket_of", what = t!("app.waiting_on_you"), ids = ids.join(", ")),
                        });
                    }
                }
                Vec::new()
            }
            "new" => self.new_ticket(rest),
            "title" => self.retitle(rest),
            "mode" => self.set_mode(rest),
            "rest" => self.rest(rest),
            "engines" => self.engines_command(rest),
            "parallel" => self.parallel_command(rest),
            "model-choice" => self.model_choice_command(rest),
            "wake" => self.wake_command(rest),
            "lang" => self.set_lang(rest),
            "close" => match self.agents.get_mut(self.selected) {
                Some(agent) if agent.is_open() => {
                    agent.state = AgentState::Closing;
                    vec![Command::Close { session: agent.id }]
                }
                _ => Vec::new(),
            },
            "export" => {
                self.export = true;
                Vec::new()
            }
            "browser" => self.browser(rest),
            "send-apps" => {
                self.flash = Some(send_apps(&self.squad, rest));
                Vec::new()
            }
            "desktop" => self.desktop_command(rest),
            "squad" => self.squad_command(rest),
            "home" => {
                let dir = crate::home::dir(&equipe_providers::credentials::equipe_home(), &self.squad);
                let words: Vec<&str> = rest.split_whitespace().collect();
                self.flash = Some(match crate::home::run(&dir, &words) {
                    Ok(lines) if words.is_empty() => format!("{} · /home changes · /home undo [n]", lines.join(" · ")),
                    Ok(lines) => lines.join("  ·  "),
                    Err(why) => why,
                });
                Vec::new()
            }
            "memory" => {
                let dir = crate::home::dir(&equipe_providers::credentials::equipe_home(), &self.squad);
                let words: Vec<&str> = rest.split_whitespace().collect();
                self.flash = Some(match crate::home::memory(&dir, &words) {
                    // The folder is open in Finder; the line says how much is there and what changed last.
                    Ok(lines) if words.is_empty() => {
                        let lately = equipe_core::t!("home.lately", change = "");
                        let latest = lines.iter().find(|l| l.starts_with(&lately)).map(|l| format!(" · {l}")).unwrap_or_default();
                        format!("{}{latest} · /memory changes", lines[0])
                    }
                    Ok(lines) => lines.join("  ·  "),
                    Err(why) => why,
                });
                Vec::new()
            }
            "project" => self.focus_on(rest),
            // The squad's design system, in a line: what the desktop app shows in full.
            "design" => {
                self.design_asked = true;
                self.flash = Some(t!("app.design_asking").into());
                vec![Command::Design { squad: self.squad.clone() }]
            }
            "suggest" => {
                let on = match rest.trim() {
                    "" => !self.suggestions,
                    "on" => true,
                    "off" => false,
                    _ => {
                        self.flash = Some("/suggest on · /suggest off".into());
                        return Vec::new();
                    }
                };
                self.suggestions = on;
                self.flash = Some(if on {
                    t!("app.suggest_on").into()
                } else {
                    t!("app.suggest_off").into()
                });
                vec![Command::Suggestions { squad: self.squad.clone(), on }]
            }
            // Gone: members split big work across subagents, and the person adds teammates.
            "scale" => {
                self.flash = Some(t!("app.scale_gone").into());
                Vec::new()
            }
            "compact" | "clear" => {
                let target = match rest.trim() {
                    "" => self.agents.get(self.selected),
                    name => self.agents.iter().find(|a| a.member.as_ref().is_some_and(|m| m.name == name)),
                };
                match target.filter(|a| a.member.is_some()) {
                    Some(agent) => vec![Command::Refresh { session: agent.id, summary: name == "compact" }],
                    None => {
                        self.flash = Some(t!("app.whose", name = name));
                        Vec::new()
                    }
                }
            }
            "model" => {
                let words: Vec<&str> = rest.split_whitespace().collect();
                let (target, model) = match words.as_slice() {
                    [name, model] => (self.agents.iter().find(|a| a.member.as_ref().is_some_and(|m| m.name == *name)), *model),
                    [model] => (self.agents.get(self.selected), *model),
                    _ => {
                        self.flash = Some(t!("app.model_usage").into());
                        return Vec::new();
                    }
                };
                match target.filter(|a| a.member.is_some()) {
                    Some(agent) => {
                        self.flash = Some(t!("app.model_set", name = agent.label(), model = model));
                        vec![Command::SetModel { session: agent.id, model: model.to_owned() }]
                    }
                    None => {
                        self.flash = Some(t!("app.no_member_model", name = words[0]));
                        Vec::new()
                    }
                }
            }
            "mouse" => {
                self.mouse = !self.mouse;
                self.flash = Some(if self.mouse {
                    t!("app.wheel_again").into()
                } else {
                    t!("app.mouse_released").into()
                });
                Vec::new()
            }
            "help" => {
                self.pane = Pane::Conversation;
                self.help_open = true;
                Vec::new()
            }
            "usage" => {
                self.pane = Pane::Conversation;
                self.help_open = false;
                self.usage_open = true;
                Vec::new()
            }
            // The whole look is a command of its own; here, where things stand.
            "disk" => {
                let line = self.disk.as_ref().and_then(|d| equipe_core::i18n::label::disk_line(crate::i18n::lang(), d));
                self.flash = Some(match line {
                    Some(line) => t!("app.disk_short", line = line),
                    None => t!("app.disk_fine").to_owned(),
                });
                Vec::new()
            }
            "quit" | "exit" => {
                self.should_quit = true;
                Vec::new()
            }
            other => {
                self.flash = Some(t!("app.unknown_command", name = other));
                Vec::new()
            }
        }
    }

    /// `/project <name>` filters to one project — the board, the review card
    /// and new requests are about it; `/project all` (or no name) takes the
    /// filter off: the whole squad, which is where the console starts.
    pub fn focus_on(&mut self, name: &str) -> Vec<Command> {
        let name = name.trim();
        let project = match name {
            "" | "all" => None,
            name => match self.projects.iter().find(|p| equipe_core::board::project_name(p) == name) {
                Some(p) => Some(p.clone()),
                None => {
                    let names: Vec<String> = self.projects.iter().map(|p| equipe_core::board::project_name(p)).collect();
                    self.flash = Some(t!("app.no_project", name = name, squad = self.squad, names = names.join(", ")));
                    return Vec::new();
                }
            },
        };
        self.focus = project.clone();
        // Conversations on screen follow: the PM's thread for that project, and
        // each member's part of its work there.
        let thread = project.as_deref().map(equipe_core::board::project_name);
        for agent in self.agents.iter_mut() {
            if agent.thread_view != thread {
                agent.thread_view = thread.clone();
                agent.scroll_back = 0;
            }
        }
        self.board_selected = None;
        let label = project.as_deref().map(equipe_core::board::project_name);
        self.flash = Some(match &label {
            Some(name) => t!("app.only_project", name = name),
            None => t!("app.all_projects", squad = self.squad),
        });
        vec![Command::Focus { squad: self.squad.clone(), project: label }]
    }

    /// Every squad but this one, with what each works on.
    fn other_squads(&self) -> Vec<(String, String)> {
        let home = equipe_providers::credentials::equipe_home();
        equipe_core::squads::list(&home)
            .into_iter()
            .filter(|s| s.name != self.squad)
            .map(|s| {
                let projects: Vec<String> = s.projects.iter().map(|p| equipe_core::board::project_name(p)).collect();
                (s.name, t!("app.works_on", projects = projects.join(", ")))
            })
            .collect()
    }

    /// `/squad <name>` shows another squad; `/squad new <name> [folder]` starts
    /// one, on that folder if one is given, with the PM and the usual team.
    fn squad_command(&mut self, rest: &str) -> Vec<Command> {
        let home = equipe_providers::credentials::equipe_home();
        let words: Vec<&str> = rest.split_whitespace().collect();
        match words.as_slice() {
            [] => {
                let others: Vec<String> = self.other_squads().into_iter().map(|(name, _)| name).collect();
                self.flash = Some(match others.as_slice() {
                    [] => t!("app.only_squad", squad = self.squad),
                    names => t!("app.on_squad_also", squad = self.squad, names = names.join(", ")),
                });
            }
            ["add", folder] => {
                let folder = match typed_folder(folder) {
                    Ok(folder) => folder,
                    Err(err) => {
                        self.flash = Some(err);
                        return Vec::new();
                    }
                };
                if self.projects.contains(&folder.path) {
                    self.flash = Some(t!("app.already_works_on", squad = self.squad, path = folder.path.display()));
                    return Vec::new();
                }
                if let Some(owner) = equipe_core::squads::find(&home, &folder.path).filter(|o| *o != self.squad) {
                    self.flash = Some(t!("app.belongs_to_squad", path = folder.path.display(), owner = owner));
                    return Vec::new();
                }
                self.ask_to_add(Adding { new_squad: None, folder, offered: false });
            }
            ["remove", name] => {
                let Some(project) = self.projects.iter().find(|p| equipe_core::board::project_name(p) == *name || p.to_string_lossy() == *name).cloned() else {
                    self.flash = Some(t!("app.doesnt_work_on", squad = self.squad, name = name));
                    return Vec::new();
                };
                match equipe_core::squads::remove_project(&home, &self.squad, &project) {
                    Ok(()) => {
                        self.projects.retain(|p| *p != project);
                        if self.focus.as_ref() == Some(&project) {
                            self.focus = None;
                        }
                        self.flash = Some(t!("app.no_longer_works_on", squad = self.squad, name = name));
                    }
                    Err(err) => self.flash = Some(err),
                }
            }
            ["add"] | ["remove"] => self.flash = Some(t!("app.squad_add_remove_usage").into()),
            ["new"] => {
                self.flash = Some(t!("app.squad_new_usage").into());
            }
            ["new", name] => match equipe_core::squads::create_without_project(&home, name) {
                Ok(()) => self.switch_to = Some(((*name).to_owned(), crate::onboard::starting_team())),
                Err(err) => self.flash = Some(err),
            },
            ["new", name, folder] => {
                let folder = match typed_folder(folder) {
                    Ok(folder) => folder,
                    Err(err) => {
                        self.flash = Some(err);
                        return Vec::new();
                    }
                };
                if let Some(owner) = equipe_core::squads::find(&home, &folder.path) {
                    self.flash = Some(t!("app.already_owned", name = folder.name, owner = owner));
                    return Vec::new();
                }
                self.ask_to_add(Adding { new_squad: Some((*name).to_owned()), folder, offered: false });
            }
            [name] if *name == self.squad => self.flash = Some(t!("app.already_on", name = name)),
            [name] => {
                if equipe_core::squads::list(&home).iter().any(|s| s.name == *name) {
                    self.switch_to = Some(((*name).to_owned(), Vec::new()));
                } else {
                    self.flash = Some(t!("app.no_squad", name = name));
                }
            }
            _ => self.flash = Some(t!("app.squad_usage").into()),
        }
        Vec::new()
    }

    /// Wait for `y` before the folder is added; the footer asks.
    fn ask_to_add(&mut self, adding: Adding) {
        self.flash = None;
        self.confirming = Some(adding);
    }

    /// Offer the repository equipe was run in, which no squad has: asked once,
    /// in the footer, and never in the way of typing.
    pub fn offer(&mut self, folder: crate::onboard::Folder) {
        self.confirming = Some(Adding { new_squad: None, folder, offered: true });
    }

    /// The question while a folder waits: its full path first, where it can't
    /// be cut off, then the keys, its name and its remote.
    pub fn confirm_prompt(&self) -> Option<String> {
        let adding = self.confirming.as_ref()?;
        let folder = &adding.folder;
        let question = match &adding.new_squad {
            Some(name) => t!("app.start_squad_on", name = name, path = folder.path.display()),
            None if adding.offered => {
                return Some(t!(
                    "app.offer_folder",
                    name = folder.name,
                    path = folder.path.display(),
                    squad = self.squad,
                    about = folder.describe()
                ));
            }
            None => t!("app.add_folder_to", path = folder.path.display(), squad = self.squad),
        };
        Some(t!("app.confirm_add", question = question, about = folder.describe()))
    }

    /// The person said yes: the folder joins this squad, or starts a new one.
    fn add_folder(&mut self, adding: Adding) {
        let home = equipe_providers::credentials::equipe_home();
        let project = adding.folder.path;
        let Some(name) = adding.new_squad else {
            match equipe_core::squads::add_project(&home, &self.squad, &project) {
                Ok(()) => {
                    if !self.projects.contains(&project) {
                        self.projects.push(project.clone());
                    }
                    let has_mobile = self.agents.iter().any(|a| a.member.as_ref().is_some_and(|m| m.role == "mobile"));
                    let tip = if looks_like_an_app(&project) && !has_mobile { t!("app.app_tip") } else { "" };
                    let tip = many_projects_tip(self.projects.len()).unwrap_or(tip);
                    self.flash = Some(t!("app.works_on_too", squad = self.squad, path = project.display(), tip = tip));
                }
                Err(err) => self.flash = Some(err),
            }
            return;
        };
        match equipe_core::squads::create(&home, &name, &project) {
            Ok(()) => self.switch_to = Some((name, crate::onboard::starting_team())),
            Err(err) => self.flash = Some(err),
        }
    }

    /// `/browser` puts the selected member's own browser on this Mac's screen,
    /// where it keeps working; `/browser watch [member]` shows it in a pane here;
    /// `/browser signin` opens the separate sign-in window; `/browser show|hide
    /// [member]` puts browsers on screen or away.
    fn browser(&mut self, rest: &str) -> Vec<Command> {
        let words: Vec<&str> = rest.split_whitespace().collect();
        let named = |app: &Self, name: &str| app.agents.iter().find(|a| a.is_open() && a.member.as_ref().is_some_and(|m| m.name == name)).map(|a| a.id);
        let (show, member) = match words.as_slice() {
            [] => {
                let Some(name) = self.selected().and_then(|a| a.member.as_ref()).map(|m| m.name.clone()) else {
                    self.open_browser = true;
                    return Vec::new();
                };
                self.flash = Some(t!("app.browser_on_screen", name = name));
                return vec![Command::ShowBrowser { squad: self.squad.clone(), member: Some(name), show: true }];
            }
            ["signin"] => {
                self.open_browser = true;
                return Vec::new();
            }
            ["watch"] => return self.toggle_watch(),
            ["watch", name] => match named(self, name) {
                Some(id) => {
                    if let Some(at) = self.agents.iter().position(|a| a.id == id) {
                        self.selected = at;
                        self.pane = Pane::Conversation;
                    }
                    return self.watch(Some(id));
                }
                None => {
                    self.flash = Some(t!("app.no_one_in_squad", name = name));
                    return Vec::new();
                }
            },
            ["max"] => {
                let home = equipe_providers::credentials::equipe_home();
                self.flash = Some(t!("app.browser_max", count = equipe_core::browser::at_once(&home)));
                return Vec::new();
            }
            ["max", n] => {
                let home = equipe_providers::credentials::equipe_home();
                self.flash = Some(match n.parse::<usize>() {
                    Ok(max @ 1..=16) => match equipe_core::browser::set_at_once(&home, max) {
                        Ok(()) => t!("app.browser_max_set", count = max),
                        Err(err) => t!("app.couldnt_keep", err = err),
                    },
                    _ => t!("app.browser_max_range").into(),
                });
                return Vec::new();
            }
            ["show", rest @ ..] if rest.len() <= 1 => (true, rest.first()),
            ["hide", rest @ ..] if rest.len() <= 1 => (false, rest.first()),
            _ => {
                self.flash = Some(t!("app.browser_usage").into());
                return Vec::new();
            }
        };
        self.flash = Some(match (show, member) {
            (true, None) => t!("app.browsers_shown").to_owned(),
            (true, Some(m)) => t!("app.browser_shown", name = m),
            (false, None) => t!("app.browsers_hidden").to_owned(),
            (false, Some(m)) => t!("app.browser_hidden", name = m),
        });
        vec![Command::ShowBrowser { squad: self.squad.clone(), member: member.map(|m| (*m).to_owned()), show }]
    }

    /// `/desktop stop` takes the Mac's screen back from every member at once;
    /// `/desktop resume` opens it to them again.
    fn desktop_command(&mut self, rest: &str) -> Vec<Command> {
        let open = match rest.trim() {
            "stop" => false,
            "resume" => true,
            _ => {
                let now = label::desktop(crate::i18n::lang(), &self.desktop, Some(&self.squad)).unwrap_or_else(|| t!("app.nobody_on_screen").into());
                self.flash = Some(t!("app.desktop_usage", now = now));
                return Vec::new();
            }
        };
        self.flash = Some(if open {
            t!("app.screen_open").into()
        } else {
            t!("app.screen_taken").into()
        });
        vec![Command::Desktop { open }]
    }

    /// Yes to a ticket that waits for the person: accept it — and land code
    /// the project's way, asked once per project (1 merge and push, 2 merge
    /// only, 3 leave it on its branch) — resume it, take on a proposal, merge
    /// what is not on main. A task's or action's work goes into the squad's
    /// folder with the acceptance, unasked.
    fn accept(&mut self, ticket: TicketId) -> Vec<Command> {
        let Some(t) = self.tickets.iter().find(|t| t.id == ticket).cloned() else {
            return vec![Command::Accept { squad: self.squad.clone(), ticket }];
        };
        // Its run stopped: yes resumes it with its member — asked back first.
        if is_stalled(&t) {
            self.ask(Question::Recover(ticket, RecoverHow::Resume, new_session_id()));
            return Vec::new();
        }
        if needs_way(&t) {
            let project = self.project_label(&t);
            return match self.merge_ways.get(&project).copied() {
                Some(way) => self.land(&t, way),
                None => {
                    self.ask(Question::Way(ticket));
                    Vec::new()
                }
            };
        }
        let squad = self.squad.clone();
        match t.status {
            TicketStatus::Waiting => {
                self.flash = Some(t!("app.resumed", id = ticket));
                vec![Command::Resume { squad, ticket, note: String::new() }]
            }
            _ if t.kind.in_home() => {
                self.flash = Some(t!("app.accepted_home", id = ticket));
                vec![Command::Accept { squad, ticket }]
            }
            _ => {
                self.flash = Some(t!("app.accepted", id = ticket));
                vec![Command::Accept { squad, ticket }]
            }
        }
    }

    /// The project a ticket lands in, by name.
    fn project_label(&self, t: &Ticket) -> String {
        self.ticket_project(t).map(|p| board::project_name(&p)).unwrap_or_default()
    }

    /// Land `t` the way chosen: accept it (unless it is accepted already) and merge, push, or neither.
    fn land(&mut self, t: &Ticket, way: MergeWay) -> Vec<Command> {
        let squad = self.squad.clone();
        let mut commands = Vec::new();
        if t.status == TicketStatus::Review {
            commands.push(Command::Accept { squad: squad.clone(), ticket: t.id });
        }
        match way {
            MergeWay::Push | MergeWay::Merge => {
                commands.push(Command::Merge { squad, ticket: t.id, push: way == MergeWay::Push });
                self.flash = Some(t!("app.landing", id = t.id, way = way.label()));
            }
            // Accepted already: kept there for good, and no longer asked about.
            MergeWay::Branch if t.waits_to_merge() => {
                commands.push(Command::KeepOnBranch { squad, ticket: t.id });
                self.flash = Some(t!("app.kept_on_branch", id = t.id));
            }
            MergeWay::Branch => self.flash = Some(t!("app.stays_on_branch", id = t.id)),
        }
        commands
    }

    fn ask(&mut self, question: Question) {
        let project = |app: &Self, id: TicketId| app.tickets.iter().find(|t| t.id == id).map(|t| app.project_label(t)).unwrap_or_default();
        let ways = MergeWay::ALL.iter().enumerate().map(|(i, w)| format!("{} {}", i + 1, w.label())).collect::<Vec<_>>().join(" · ");
        self.flash = Some(match question {
            Question::Way(id) => t!("app.ask_way", id = id, project = project(self, id), ways = ways),
            Question::Method(id) => t!("app.ask_method", id = id, ways = ways),
            Question::Cancel(id) => t!("app.ask_cancel", id = id),
            Question::Recover(id, how, _) => {
                let t = self.tickets.iter().find(|t| t.id == id);
                let who = t.and_then(|t| t.assignee.clone().or_else(|| t.owner.clone())).unwrap_or_default();
                match how {
                    RecoverHow::Resume => t!("app.ask_resume_run", id = id, who = who),
                    RecoverHow::Requeue => t!("app.ask_requeue_run", id = id, role = t.map(|t| self.requeue_role(t)).unwrap_or_default()),
                    RecoverHow::Reassign => {
                        let to = t.map(|t| self.reassign_to(t)).unwrap_or_default();
                        let list = to.iter().take(9).enumerate().map(|(i, m)| format!("{} {m}", i + 1)).collect::<Vec<_>>().join(" · ");
                        t!("app.ask_reassign_run", id = id, members = list)
                    }
                }
            }
        });
        self.question = Some(question);
    }

    /// Whether a ticket's run is running, paused, stalled or queued — the
    /// protocol's one reading, with what this screen knows of its members.
    pub fn run_view(&self, t: &Ticket) -> Option<RunView> {
        let working = t.assignee.as_ref().map(|_| self.agents.iter().any(|a| a.ticket == Some(t.id) && a.state == AgentState::Working));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        t.run_view(now, working)
    }

    /// The role a requeue hands a stalled ticket to: its member's.
    pub fn requeue_role(&self, t: &Ticket) -> String {
        let who = t.assignee.as_deref().or(t.owner.as_deref()).unwrap_or_default();
        if let Some(m) = self.agents.iter().filter_map(|a| a.member.as_ref()).find(|m| m.name == who) {
            return m.role.clone();
        }
        match who.rsplit_once('-') {
            Some((role, n)) if !role.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => role.to_owned(),
            _ => who.to_owned(),
        }
    }

    /// Who a stalled ticket can go to: the team but the PM and its own member.
    pub fn reassign_to(&self, t: &Ticket) -> Vec<String> {
        let now = t.assignee.as_deref().or(t.owner.as_deref());
        self.agents.iter().filter(|a| a.is_open() && !a.is_pm()).filter_map(|a| a.member.as_ref()).filter(|m| Some(m.name.as_str()) != now).map(|m| m.name.clone()).collect()
    }

    /// The answer to a question; `None` for any other key, which puts it away.
    fn answer(&mut self, question: Question, key: KeyCode) -> Option<Vec<Command>> {
        let way = match key {
            KeyCode::Char(c @ '1'..='3') => Some(MergeWay::ALL[c as usize - '1' as usize]),
            _ => None,
        };
        let commands = match (question, key, way) {
            (Question::Way(id) | Question::Method(id), _, Some(way)) => {
                let t = self.tickets.iter().find(|t| t.id == id).cloned()?;
                if let Question::Way(_) = question {
                    let project = self.project_label(&t);
                    self.merge_ways.insert(project, way);
                }
                let commands = self.land(&t, way);
                self.next_after(id);
                commands
            }
            (Question::Cancel(ticket), KeyCode::Char('y') | KeyCode::Enter, _) => {
                self.flash = Some(t!("app.cancelled", id = ticket));
                self.next_after(ticket);
                vec![Command::Cancel { squad: self.squad.clone(), ticket, by: None, why: None }]
            }
            (Question::Recover(id, how, card), KeyCode::Char('y') | KeyCode::Enter, _) if how != RecoverHow::Reassign => {
                let t = self.tickets.iter().find(|t| t.id == id).cloned()?;
                let command = recover_command(&self.squad, &t, how, None, card)?;
                self.flash = Some(t!("app.recovered", id = id));
                self.next_after(id);
                vec![command]
            }
            (Question::Recover(id, RecoverHow::Reassign, card), KeyCode::Char(c @ '1'..='9'), _) => {
                let t = self.tickets.iter().find(|t| t.id == id).cloned()?;
                let to = self.reassign_to(&t).get(c as usize - '1' as usize).cloned()?;
                let command = recover_command(&self.squad, &t, RecoverHow::Reassign, Some(&to), card)?;
                self.flash = Some(t!("app.recovered", id = id));
                self.next_after(id);
                vec![command]
            }
            (_, KeyCode::Char('n') | KeyCode::Esc, _) => {
                self.flash = None;
                Vec::new()
            }
            _ => return None,
        };
        Some(commands)
    }

    /// `/accept T-3`, `/reopen T-3 what to change`, `/resume T-3 what I did`,
    /// `/cancel T-3`: the person's
    /// calls, sent straight to equipe — never through a member.
    /// `/new <title>`: a ticket of the person's own, ready, for the PM to give
    /// an owner (the desktop's sheet sets the rest).
    fn new_ticket(&mut self, title: &str) -> Vec<Command> {
        let title = title.trim();
        if title.is_empty() {
            self.flash = Some(t!("app.new_prompt").into());
            return Vec::new();
        }
        self.flash = Some(t!("app.new_sent", title = title));
        vec![Command::CreateTicket { squad: self.squad.clone(), draft: TicketDraft { title: title.to_owned(), ..Default::default() } }]
    }

    /// `/title T-n <words>`: the ticket's title, changed by the person.
    fn retitle(&mut self, rest: &str) -> Vec<Command> {
        let (id, title) = rest.split_once(' ').unwrap_or((rest, ""));
        let (Some(ticket), false) = (board::parse_ticket_id(id), title.trim().is_empty()) else {
            self.flash = Some(t!("app.title_usage").into());
            return Vec::new();
        };
        let changes = TicketEdit { title: Some(title.trim().to_owned()), ..Default::default() };
        vec![Command::EditTicket { squad: self.squad.clone(), ticket, changes }]
    }

    fn decide(&mut self, verb: &str, rest: &str) -> Vec<Command> {
        let (id, note) = rest.split_once(' ').unwrap_or((rest, ""));
        let Some(ticket) = board::parse_ticket_id(id).filter(|_| !id.is_empty()) else {
            let (status, what) = match verb {
                "resume" => (TicketStatus::Waiting, t!("app.waiting_on_you")),
                _ => (TicketStatus::Review, t!("app.waiting_for_review")),
            };
            let waiting: Vec<String> =
                self.tickets.iter().filter(|t| t.status == status).map(|t| format!("T-{}", t.id)).collect();
            self.flash = Some(match waiting.as_slice() {
                [] => t!("app.which_ticket", verb = verb),
                ids => t!("app.which_ticket_of", what = what, ids = ids.join(", ")),
            });
            return Vec::new();
        };
        // Sent back with no word, the member can only guess what to change.
        if verb == "reopen" && note.trim().is_empty() {
            self.composer.insert_str(&format!("/reopen T-{ticket} "));
            self.flash = Some(t!("app.what_to_change", id = ticket));
            return Vec::new();
        }
        let squad = self.squad.clone();
        match verb {
            "accept" => self.accept(ticket),
            "merge" => {
                self.ask(Question::Method(ticket));
                Vec::new()
            }
            "reopen" => vec![Command::Reopen { squad, ticket, note: note.trim().to_owned() }],
            "resume" => vec![Command::Resume { squad, ticket, note: note.trim().to_owned() }],
            _ => vec![Command::Cancel { squad, ticket, by: None, why: None }],
        }
    }

    /// `/mode auto` for the squad, `/mode frontend ask` for one member,
    /// `/mode frontend squad` to put it back on the squad's.
    fn set_mode(&mut self, rest: &str) -> Vec<Command> {
        let words: Vec<&str> = rest.split_whitespace().collect();
        let usage = || {
            let lang = crate::i18n::lang();
            let modes: Vec<String> = Mode::ALL.iter().map(|m| format!("{} ({})", commands::mode_word(*m), label::mode_short(lang, *m))).collect();
            t!("app.modes_usage", modes = modes.join(" · "))
        };
        let squad = self.squad.clone();
        // The mode that only reads is called that; "plan" isn't one of the names.
        if words.contains(&"plan") {
            self.flash = Some(t!("app.mode_plan").into());
            return Vec::new();
        }
        match words.as_slice() {
            [] => {
                self.flash = Some(t!("app.squad_mode", mode = label::mode(crate::i18n::lang(), self.mode), usage = usage()));
                Vec::new()
            }
            [mode] => match Mode::parse(mode) {
                Some(mode) => vec![Command::SetMode { squad, member: None, mode: Some(mode) }],
                None => {
                    self.flash = Some(usage());
                    Vec::new()
                }
            },
            [name, mode, ..] => {
                if !self.agents.iter().any(|a| a.member.as_ref().is_some_and(|m| m.name == *name)) {
                    self.flash = Some(t!("app.no_one_called", name = name));
                    return Vec::new();
                }
                let mode = match *mode {
                    "squad" | "default" => None,
                    other => match Mode::parse(other) {
                        Some(mode) => Some(mode),
                        None => {
                            self.flash = Some(usage());
                            return Vec::new();
                        }
                    },
                };
                vec![Command::SetMode { squad, member: Some((*name).to_owned()), mode }]
            }
        }
    }

    /// `/rest <member>`: it takes no new work, finishing what it holds;
    /// `/rest <member> stop` stops that too; `/rest <member> off` wakes it.
    fn rest(&mut self, rest: &str) -> Vec<Command> {
        let words: Vec<&str> = rest.split_whitespace().collect();
        let squad = self.squad.clone();
        let (name, resting, stop) = match words.as_slice() {
            [name] => (*name, true, false),
            [name, "stop"] => (*name, true, true),
            [name, "off" | "wake"] => (*name, false, false),
            _ => {
                self.flash = Some(t!("app.rest_usage").into());
                return Vec::new();
            }
        };
        let Some(agent) = self.agents.iter().find(|a| a.member.as_ref().is_some_and(|m| m.name == name)) else {
            self.flash = Some(t!("app.no_one_called", name = name));
            return Vec::new();
        };
        if resting && agent.is_pm() {
            self.flash = Some(t!("app.pm_rests").into());
            return Vec::new();
        }
        vec![Command::SetResting { squad, member: name.to_owned(), resting, stop, why: None }]
    }

    /// `/add designer frontend`, `/add qa codex`, `/add custom writer`,
    /// `/add custom writer --edits`.
    fn add(&mut self, rest: &str) -> Vec<Command> {
        let mut words: Vec<&str> = rest.split_whitespace().collect();
        let custom_edits = words.contains(&"--edits");
        words.retain(|w| *w != "--edits");
        let engine = match words.last() {
            Some(&"codex") => Some(Engine::Codex),
            Some(&"claude") => Some(Engine::Claude),
            _ => None,
        };
        if engine.is_some() {
            words.pop();
        }
        let wanted: Vec<String> = match words.as_slice() {
            [] => {
                self.flash = Some(t!("app.add_who", roles = role_names()));
                return Vec::new();
            }
            ["custom"] => {
                self.flash = Some(t!("app.add_custom_name").into());
                return Vec::new();
            }
            ["custom", name, ..] => vec![name.to_lowercase()],
            _ if custom_edits => {
                self.flash = Some(t!("app.edits_custom").into());
                return Vec::new();
            }
            ids => {
                let mut wanted = Vec::new();
                for id in ids {
                    match roles::role(id) {
                        Some(role) => wanted.push(role.id.to_owned()),
                        None => {
                            self.flash = Some(t!("app.no_role", id = id, roles = role_names()));
                            return Vec::new();
                        }
                    }
                }
                wanted
            }
        };
        let names = wanted.join(t!("app.and"));
        let commands = wanted.iter().flat_map(|role| self.add_member(role, engine, custom_edits)).collect();
        self.flash = Some(t!("app.joining", names = names));
        commands
    }
}

/// A member's conversation as Markdown, for a file the person can search and copy.
/// Whether a ticket waits for the person, and under which section.
pub fn section_of(t: &Ticket) -> Option<Section> {
    match t.status {
        TicketStatus::Waiting => Some(Section::Waiting),
        TicketStatus::InProgress if is_stalled(t) => Some(Section::Stalled),
        TicketStatus::Review if t.in_design_qa() => None,
        TicketStatus::Review => Some(Section::Review),
        TicketStatus::Proposed => Some(Section::Proposed),
        TicketStatus::Done if t.waits_to_merge() => Some(Section::NotOnMain),
        _ => None,
    }
}

/// Whether yes to this ticket lands code, so the project's way is asked for.
pub fn needs_way(t: &Ticket) -> bool {
    (t.status == TicketStatus::Review && !t.kind.in_home() && t.branch.is_some()) || t.not_on_main()
}

/// The order statuses are listed in, the person's calls first.
pub fn status_rank(s: TicketStatus) -> usize {
    [TicketStatus::Review, TicketStatus::Waiting, TicketStatus::InProgress, TicketStatus::Todo, TicketStatus::Proposed, TicketStatus::Idea, TicketStatus::Done, TicketStatus::Cancelled].iter().position(|x| *x == s).unwrap_or(7)
}

/// The files the latest reply or note that embeds pictures shows, where they
/// are — a relative one from `base`, where its member works.
pub fn latest_images(entries: &[Entry], base: &std::path::Path) -> Vec<String> {
    use equipe_core::visuals::markdown;
    entries
        .iter()
        .rev()
        .filter_map(|e| match e {
            Entry::Reply { text } | Entry::Note { text, .. } => Some(text),
            _ => None,
        })
        .map(|text| markdown::local_images(text).iter().filter_map(|i| markdown::lexical(&i.path, base)).map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())
        .find(|paths| !paths.is_empty())
        .unwrap_or_default()
}

pub fn transcript_markdown(agent: &Agent, squad: &str) -> String {
    let mut out = format!("# {} · {squad}\n\n", agent.label());
    for entry in agent.transcript.entries() {
        match entry {
            Entry::User { text, .. } => out.push_str(&format!("**{}:** {text}\n\n", t!("app.md_you"))),
            Entry::Reply { text } => out.push_str(&format!("{text}\n\n")),
            Entry::Tool { tool, target, .. } => {
                out.push_str(&format!("- {} {}\n", super::view::verb_word(tool_verb(tool)), target.as_deref().unwrap_or("")));
            }
            Entry::Note { text, .. } => out.push_str(&format!("_{text}_\n\n")),
            Entry::MemberNote { from, text, .. } => out.push_str(&format!("**{}:** {text}\n\n", from.name)),
            Entry::Thread { project } => out.push_str(&format!("## {}\n\n", project.as_deref().unwrap_or(t!("app.md_whole_squad")))),
            Entry::Error { message, next } => {
                out.push_str(&format!("> ✗ {message}{}\n\n", next.as_ref().map(|n| format!(" → `{n}`")).unwrap_or_default()))
            }
            Entry::Landed { branch, stat } => out.push_str(&format!("{}\n\n```\n{stat}\n```\n\n", t!("app.md_landed", branch = branch))),
            // The plan's one line is already in the export, as its tool step.
            Entry::Plan { .. } => {}
            Entry::System { .. } => {}
        }
    }
    out
}

pub use equipe_core::protocol::transcript::tool_verb;

/// An upload arriving from iTerm2 as typed input: a status line (`ok` or
/// `abort`), then base64 lines, then an empty line.
#[derive(Debug, Default)]
pub struct Upload {
    status: Option<String>,
    line: String,
    data: String,
}

pub enum UploadStep {
    More,
    Cancelled,
    Done(String),
}

impl Upload {
    fn take(&mut self, key: KeyEvent) -> UploadStep {
        let end_of_line = matches!(key.code, KeyCode::Enter)
            || (key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('j' | 'm')));
        match key.code {
            KeyCode::Esc => return UploadStep::Cancelled,
            KeyCode::Char(c) if !end_of_line => self.line.push(c),
            _ if end_of_line => {
                let line = std::mem::take(&mut self.line);
                match &self.status {
                    None if line.trim() == "ok" => self.status = Some(line),
                    None => return UploadStep::Cancelled,
                    Some(_) if line.is_empty() => return UploadStep::Done(std::mem::take(&mut self.data)),
                    Some(_) => self.data.push_str(line.trim()),
                }
            }
            _ => {}
        }
        UploadStep::More
    }
}

/// The image file a paste names — a path, as terminals paste a dropped file,
/// spaces escaped or the whole of it quoted — when it is one that exists.
pub fn image_path(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.contains('\n') {
        return None;
    }
    let unquoted = text.trim_matches(|c| c == '\'' || c == '"');
    let path = PathBuf::from(unquoted.replace("\\ ", " "));
    (is_image(&path) && path.is_absolute() && path.is_file()).then_some(path)
}

/// The models a member's engine takes, for completion: Claude Code's
/// families' latest, then its models by id (`equipe_core::models`); for
/// other engines, what it runs now (any name the engine knows works).
fn engine_models(agent: &Agent) -> Vec<String> {
    use equipe_core::models::{CLAUDE_FAMILIES, CLAUDE_MODELS};
    let mut models: Vec<String> = match agent.engine {
        Some(Engine::Claude) => CLAUDE_FAMILIES.iter().map(|f| f.alias).chain(CLAUDE_MODELS.iter().map(|p| p.id)).map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    if let Some(current) = agent.model.as_ref().filter(|m| !models.contains(m)) {
        models.push(current.clone());
    }
    models
}

/// Past six projects, a word that unrelated ones may do better in a squad of
/// their own: the PM's priorities and the members' memory stay sharp.
pub fn many_projects_tip(projects: usize) -> Option<&'static str> {
    (projects > 6).then(|| t!("app.many_projects_tip"))
}

/// The built-in roles, as `/add` takes them.
/// `/send-apps`: the apps where a member's send waits for the person's yes —
/// shown, or changed — kept in the squad's journal, which the daemon reads at
/// each input.
fn send_apps(squad: &str, words: &str) -> String {
    let journal = match equipe_core::journal::Journal::for_squad(&equipe_providers::credentials::equipe_home(), squad) {
        Ok(journal) => journal,
        Err(err) => return t!("app.couldnt_open_settings", err = err),
    };
    let apps = journal.messaging_apps();
    if words.trim().is_empty() {
        let list = if apps.is_empty() { t!("app.no_app").to_owned() } else { apps.join(", ") };
        return t!("app.send_apps_list", list = list);
    }
    match equipe_core::desktop_gate::edit_apps(&apps, words) {
        Ok(apps) => match journal.set_messaging_apps(&apps) {
            Ok(()) if apps.is_empty() => t!("app.no_app_asks").into(),
            Ok(()) => t!("app.sends_wait_in", apps = apps.join(", ")),
            Err(err) => t!("app.couldnt_keep", err = err),
        },
        Err(why) => why,
    }
}

fn role_names() -> String {
    roles::ROLES.iter().map(|r| r.id).collect::<Vec<_>>().join(" ")
}

/// Whether a folder holds a mobile app: an Xcode project, Flutter, React
/// Native or Expo, or an Android Gradle project.
pub fn looks_like_an_app(folder: &std::path::Path) -> bool {
    let named = |name: &str| folder.join(name).exists();
    let xcode = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.path().extension().is_some_and(|x| x == "xcodeproj" || x == "xcworkspace"));
    xcode || named("pubspec.yaml") || named("app.json") || (named("ios") && named("android")) || named("app/src/main/AndroidManifest.xml")
}

/// Whether a file is an image a member can look at, by its extension.
pub fn is_image(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"))
}

/// The folder the person typed, read exactly — see [`crate::onboard::resolve_folder`].
fn typed_folder(typed: &str) -> Result<crate::onboard::Folder, String> {
    let home = dirs::home_dir().ok_or(t!("app.no_home_folder"))?;
    crate::onboard::resolve_folder(typed, &home, &std::env::current_dir().unwrap_or_default())
}

/// A folder the person is asked about before it joins a squad.
#[derive(Debug, Clone)]
pub struct Adding {
    /// The squad it would start, for `/squad new`; `None` adds to this one.
    pub new_squad: Option<String>,
    pub folder: crate::onboard::Folder,
    /// The repository equipe was run in, offered rather than typed.
    pub offered: bool,
}

/// The memory each member's browser takes, from `ps -axo pid=,ppid=,rss=,command=`:
/// a browser server is known by its output folder (`equipe-browser/<squad>/<member>`),
/// and counts with everything it started — Chrome and its helpers.
pub fn browser_memory(ps: &str, squad: &str) -> HashMap<String, u64> {
    let rows: Vec<(u32, u32, u64, &str)> = ps
        .lines()
        .filter_map(|line| {
            // Three numbers, then the command with its own spaces.
            let mut rest = line.trim_start();
            let mut number = || -> Option<&str> {
                let end = rest.find(char::is_whitespace)?;
                let field = &rest[..end];
                rest = rest[end..].trim_start();
                Some(field)
            };
            let pid = number()?.parse().ok()?;
            let ppid = number()?.parse().ok()?;
            let rss = number()?.parse().ok()?;
            Some((pid, ppid, rss, rest))
        })
        .collect();
    let marker = format!("equipe-browser/{squad}/");
    let mut memory = HashMap::new();
    for &(pid, _, _, command) in &rows {
        // The server itself, not the `npx` that started it.
        if !command.contains("@playwright/mcp") || command.contains("npm exec") {
            continue;
        }
        let Some(member) = command.split(&marker).nth(1).and_then(|rest| rest.split(['/', ' ']).next()) else {
            continue;
        };
        let mut family = vec![pid];
        let mut kb = 0;
        while let Some(parent) = family.pop() {
            for &(child, ppid, rss, _) in &rows {
                if child == parent {
                    kb += rss;
                }
                if ppid == parent {
                    family.push(child);
                }
            }
        }
        *memory.entry(member.to_owned()).or_insert(0) += kb / 1024;
    }
    memory
}

/// A tool's path, relative to where the agent works when it's inside it.
pub fn relative(target: &str, base: &std::path::Path) -> String {
    let path = std::path::Path::new(target);
    // macOS reports temp dirs under /private; compare canonical forms.
    let canon = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
    canon(path)
        .strip_prefix(canon(base))
        .ok()
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(|rel| rel.display().to_string())
        .unwrap_or_else(|| target.to_owned())
}

/// `/design`'s line: how many tokens of each kind the squad's design system
/// has, how many pictures, where it is — and that the desktop app shows it.
pub fn design_summary(systems: &[equipe_core::protocol::design::DesignSystem], folder: &str) -> String {
    let Some(main) = systems.iter().find(|s| s.draft.is_none() && s.project.is_none()).or_else(|| systems.first()) else {
        return t!("app.design_none", folder = folder);
    };
    let count = |kinds: &[&str]| main.tokens.iter().filter(|t| kinds.contains(&t.kind.as_str())).count();
    let mut parts = vec![t!("app.design_tokens", count = main.tokens.len())];
    let (colors, type_styles, sizes, motion) = (count(&["color"]), count(&["typography", "fontFamily", "fontWeight"]), count(&["dimension"]), count(&["duration", "cubicBezier", "transition"]));
    if colors > 0 {
        parts.push(t!("app.design_colors", count = colors));
    }
    if type_styles > 0 {
        parts.push(t!("app.design_type", count = type_styles));
    }
    if sizes > 0 {
        parts.push(t!("app.design_sizes", count = sizes));
    }
    if motion > 0 {
        parts.push(t!("app.design_motion", count = motion));
    }
    if !main.assets.is_empty() {
        parts.push(t!("app.design_assets", count = main.assets.len()));
    }
    let drafts: Vec<String> = systems.iter().filter_map(|s| s.draft.as_ref()).filter(|d| !d.working).map(|d| t!("app.design_draft", id = d.ticket)).collect();
    parts.extend(drafts);
    if !main.problems.is_empty() {
        parts.push(t!("app.design_problems", count = main.problems.len()));
    }
    format!("{} · {} · {}", parts.join(" · "), main.dir, t!("app.design_open_in_app"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use equipe_core::protocol::{TurnOutcome, Usage, WorkInfo, Workspace};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    pub(super) fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)), Instant::now());
        }
    }

    pub(super) fn enter(app: &mut App) -> Vec<Command> {
        app.on_key(key(KeyCode::Enter), Instant::now())
    }

    fn member(name: &str, role: &str) -> Option<Member> {
        Some(Member { role: role.into(), name: name.into() })
    }

    fn started(id: SessionId, member: Option<Member>) -> Event {
        Event::SessionStarted {
            session: id,
            project: "/repo".into(),
            engine: Engine::Claude,
            model: None,
            workspace: None,
            member,
            squad: Some("acme".into()),
        }
    }

    fn empty() -> Snapshot {
        Snapshot { squad: "acme".into(), projects: vec!["/repo".into()], ..Snapshot::default() }
    }

    fn info(id: SessionId, member: Option<Member>) -> SessionInfo {
        SessionInfo {
            session: id,
            project: "/repo".into(),
            member,
            engine: Engine::Claude,
            model: None,
            asked_model: None,
            access: Access::ReadOnly,
            workspace: None,
            state: SessionState::Ready,
            title: None,
            tokens: 0,
            context: None,
            recent: Vec::new(),
            recent_at: Vec::new(),
            queued: Vec::new(),
            queued_project: None,
            queued_in: Vec::new(),
            steering: Vec::new(),
            steering_in: vec![],
            estimate: None,
            lane: None,
            run: None,
            work: None,
            mode: None,
            effort: None,
            subagents: Vec::new(),
            compacting: None,
            visuals: Vec::new(),
        }
    }

    pub(super) fn ticket(id: TicketId, status: TicketStatus) -> Ticket {
        Ticket { extra: false, summary: None,
            id,
            title: format!("ticket {id}"),
            body: String::new(),
            status,
            owner: Some("frontend".into()),
            assignee: None,
            project: Some("/repo".into()),
            depends_on: vec![],
            branch: None,
            worktree: None,
            execution: None,
            merged: None,
            off_main: None,
            design_qa: None, landing: false, plan: None, model: None,
            flow: None,
            kind: equipe_core::protocol::TicketKind::Code,
            created_by: "pm".into(),
            note: None,
            asks: vec![],
            label: None, remaining: Vec::new(), images: Vec::new(),
            updated_at: None,
            started_at: None,
            app: None,
            priority: Default::default(), rank: 0,
        }
    }

    /// The PM (selected) and a frontend engineer, both ready.
    pub(super) fn team() -> (App, SessionId, SessionId) {
        let snapshot = Snapshot { sessions: vec![info(1, member("pm", "pm")), info(2, member("frontend", "frontend"))], ..empty() };
        let (app, _) = App::from_snapshot("/repo".into(), snapshot, &[]);
        (app, 1, 2)
    }

    /// A fresh squad whose PM has started.
    fn ready() -> (App, SessionId) {
        let (mut app, commands) = App::from_snapshot("/repo".into(), empty(), &[]);
        let Some(Command::Start { session, .. }) = commands.first() else { panic!("no start") };
        let id = *session;
        app.on_event(started(id, member("pm", "pm")));
        (app, id)
    }

    #[test]
    fn an_empty_squad_starts_with_its_pm() {
        let (app, commands) = App::from_snapshot("/repo".into(), empty(), &[]);
        assert!(matches!(
            commands.as_slice(),
            [Command::Start { spec, .. }]
                if spec.role.as_deref() == Some("pm") && spec.squad.as_deref() == Some("acme") && spec.access == Access::ReadOnly
        ));
        assert_eq!(app.agents[0].state, AgentState::Starting);
        assert_eq!(app.addressee(), Some(("pm".into(), false)));
    }

    #[test]
    fn a_new_squad_brings_in_its_starting_team() {
        let joining = ["pm".to_owned(), "designer".to_owned(), "frontend".to_owned()];
        let (app, commands) = App::from_snapshot("/repo".into(), empty(), &joining);
        let roles: Vec<_> = commands
            .iter()
            .map(|c| match c {
                Command::Start { spec, .. } => (spec.role.clone().unwrap(), spec.access),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(roles, [("pm".into(), Access::ReadOnly), ("designer".into(), Access::EditFiles), ("frontend".into(), Access::EditFiles)]);
        assert_eq!(app.selected().unwrap().label(), "pm");
    }

    #[test]
    fn attaching_shows_the_squad_as_it_is_and_talks_to_the_pm_first() {
        let mut busy = info(2, member("frontend", "frontend"));
        busy.state = SessionState::Working;
        busy.work = Some(WorkInfo {
            ticket: 3,
            project: "/repo".into(),
            workspace: Some(Workspace { branch: "equipe/frontend-t3".into(), base: "abc".into(), path: "/w/3".into() }),
        });
        busy.recent = vec![Entry::User { text: "fix it".into(), kept: Vec::new() }];
        busy.tokens = 40;
        let snapshot = Snapshot { sessions: vec![busy, info(1, member("pm", "pm"))], tickets: vec![ticket(3, TicketStatus::InProgress)], ..empty() };
        let (app, commands) = App::from_snapshot("/repo".into(), snapshot, &[]);
        assert!(commands.is_empty(), "nothing new starts when a team exists");
        assert_eq!(app.selected().unwrap().label(), "pm");
        let frontend = &app.agents[0];
        assert_eq!((frontend.state, frontend.ticket), (AgentState::Working, Some(3)));
        assert_eq!(frontend.base, PathBuf::from("/w/3"));
        assert_eq!(app.total_tokens(), 40);
        assert_eq!(app.tickets.len(), 1);
    }

    #[test]
    fn enter_sends_and_the_echo_shows_the_message() {
        let (mut app, id) = ready();
        type_text(&mut app, "hello");
        assert_eq!(enter(&mut app), vec![Command::Submit { session: id, text: "hello".into(), about: Some(None) }]);
        app.on_event(Event::UserMessage { session: id, text: "hello".into(), kept: Vec::new() });
        assert_eq!(app.agents[0].state, AgentState::Working);
        assert_eq!(app.agents[0].transcript.entries(), &[Entry::User { text: "hello".into(), kept: Vec::new() }]);
    }

    #[test]
    fn a_pasted_newline_never_sends() {
        let (mut app, id) = ready();
        app.on_paste("fix this\nTypeError: x is undefined\n");
        assert_eq!(app.composer.line_count(), 3);
        assert_eq!(enter(&mut app), vec![Command::Submit { session: id, text: "fix this\nTypeError: x is undefined".into(), about: Some(None) }]);
    }

    #[test]
    fn alt_enter_and_ctrl_j_add_a_line() {
        let (mut app, _) = ready();
        type_text(&mut app, "a");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), Instant::now());
        type_text(&mut app, "b");
        app.on_key(ctrl('j'), Instant::now());
        type_text(&mut app, "c");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), Instant::now());
        type_text(&mut app, "d\\");
        assert!(enter(&mut app).is_empty(), "a line ending in a backslash continues");
        type_text(&mut app, "e");
        assert_eq!(app.composer.text(), "a\nb\nc\nd\ne");
    }

    #[test]
    fn a_message_typed_while_starting_is_sent_once_ready() {
        let (mut app, commands) = App::from_snapshot("/repo".into(), empty(), &[]);
        let Some(Command::Start { session: id, .. }) = commands.first() else { panic!() };
        let id = *id;
        type_text(&mut app, "early");
        assert!(enter(&mut app).is_empty());
        assert_eq!(app.on_event(started(id, member("pm", "pm"))), vec![Command::Submit { session: id, text: "early".into(), about: None }]);
    }

    #[test]
    fn a_member_another_screen_brings_in_joins_this_team() {
        let (mut app, _) = ready();
        app.on_event(started(77, member("qa", "qa")));
        assert_eq!(app.agents.len(), 2);
        let mut elsewhere = started(78, member("qa", "qa"));
        if let Event::SessionStarted { squad, .. } = &mut elsewhere {
            *squad = Some("beta".into());
        }
        app.on_event(elsewhere);
        assert_eq!(app.agents.len(), 2, "another squad's members stay out");
    }

    #[test]
    fn esc_stops_only_a_working_member() {
        let (mut app, id) = ready();
        assert!(app.on_key(key(KeyCode::Esc), Instant::now()).is_empty());
        app.on_event(Event::UserMessage { session: id, text: "go".into(), kept: Vec::new() });
        assert_eq!(app.on_key(key(KeyCode::Esc), Instant::now()), vec![Command::Interrupt { session: id }]);
    }

    #[test]
    fn a_finished_turn_frees_the_member_and_counts_tokens() {
        let (mut app, id) = ready();
        app.on_event(Event::UserMessage { session: id, text: "go".into(), kept: Vec::new() });
        app.on_event(Event::TurnEnded {
            session: id,
            outcome: TurnOutcome::Completed,
            usage: Some(Usage { input_tokens: Some(10), output_tokens: Some(5), ..Default::default() }),
        });
        assert_eq!(app.agents[0].state, AgentState::Ready);
        assert_eq!(app.total_tokens(), 15);
    }

    #[test]
    fn ctrl_c_clears_a_draft_then_leaves_on_a_second_press() {
        let (mut app, _) = ready();
        let t0 = Instant::now();
        type_text(&mut app, "draft");
        app.on_key(ctrl('c'), t0);
        assert!(app.composer.is_empty() && !app.should_quit);
        app.on_key(ctrl('c'), t0);
        assert!(!app.should_quit, "one press only warns");
        assert!(app.flash.as_deref().unwrap().contains("keeps working"));
        app.on_key(ctrl('c'), t0 + Duration::from_millis(500));
        assert!(app.should_quit);
    }

    #[test]
    fn leaving_sends_nothing_to_the_squad() {
        let (mut app, _) = ready();
        type_text(&mut app, "/quit");
        assert!(enter(&mut app).is_empty(), "leaving never closes members");
        assert!(app.should_quit);
    }

    #[test]
    fn a_start_failure_marks_the_member_failed_with_the_fix() {
        let (mut app, commands) = App::from_snapshot("/repo".into(), empty(), &[]);
        let Some(Command::Start { session: id, .. }) = commands.first() else { panic!() };
        app.on_event(Event::Error { session: Some(*id), message: "No engine is ready.".into(), next: Some("equipe login".into()) });
        assert_eq!(app.agents[0].state, AgentState::Failed);
        assert!(matches!(app.agents[0].transcript.entries().last(), Some(Entry::Error { next: Some(n), .. }) if n == "equipe login"));
        assert_eq!(app.flash.as_deref(), Some("pm couldn't join: No engine is ready. · /add pm tries again"));
    }

    #[test]
    fn tool_paths_show_relative_to_where_the_member_works() {
        assert_eq!(relative("/repo/src/x.rs", std::path::Path::new("/repo")), "src/x.rs");
        assert_eq!(relative("/elsewhere/x.rs", std::path::Path::new("/repo")), "/elsewhere/x.rs");
        assert_eq!(relative("*.rs", std::path::Path::new("/repo")), "*.rs");
        assert_eq!(tool_verb("mcp__equipe__submit_for_review"), "hand in");
    }

    #[test]
    fn model_names_shorten_for_the_team_list() {
        let (mut app, id) = ready();
        app.on_event(Event::ModelKnown { session: id, model: "claude-opus-5-5[1m]".into(), asked: None });
        assert_eq!(app.agents[0].short_model().as_deref(), Some("opus-5-5"));
    }

    #[test]
    fn parallel_sets_max_with_its_caps_or_auto_and_follows_the_daemon() {
        use equipe_core::protocol::lanes::{Parallel, ParallelMode};
        let (mut app, _, _) = team();
        let run = |app: &mut App, text: &str| {
            type_text(app, text);
            enter(app)
        };
        assert_eq!(run(&mut app, "/parallel max 8"), vec![Command::SetParallel { squad: "acme".into(), parallel: Parallel::max(8, 16) }]);
        assert!(app.flash.as_deref().is_some_and(|f| f.contains("8")), "{:?}", app.flash);
        assert_eq!(run(&mut app, "/parallel auto"), vec![Command::SetParallel { squad: "acme".into(), parallel: Parallel { mode: ParallelMode::Auto, ..Parallel::max(8, 16) } }], "max's caps kept");
        assert!(run(&mut app, "/parallel max 40").is_empty(), "past the bounds: nothing sent");
        assert!(app.flash.as_deref().is_some_and(|f| f.contains("/parallel")));
        assert!(run(&mut app, "/parallel").is_empty());
        app.on_event(Event::ParallelChanged { squad: "acme".into(), parallel: Parallel::max(3, 9) });
        assert_eq!(app.engines.parallel, Parallel::max(3, 9));
    }

    #[test]
    fn rest_stops_new_work_for_a_member_and_off_wakes_it() {
        let (mut app, _, _) = team();
        let run = |app: &mut App, text: &str| {
            type_text(app, text);
            enter(app)
        };
        let rest = |member: &str, resting: bool, stop: bool| vec![Command::SetResting { squad: "acme".into(), member: member.into(), resting, stop, why: None }];
        assert_eq!(run(&mut app, "/rest frontend"), rest("frontend", true, false), "its work in progress finishes");
        assert_eq!(run(&mut app, "/rest frontend stop"), rest("frontend", true, true));
        assert_eq!(run(&mut app, "/rest frontend off"), rest("frontend", false, false));
        assert!(run(&mut app, "/rest ghost").is_empty(), "nobody by that name: nothing sent");
        assert!(run(&mut app, "/rest pm").is_empty(), "the PM stays on duty");
        assert!(run(&mut app, "/rest").is_empty());
        assert!(app.flash.as_deref().is_some_and(|f| f.contains("/rest")), "{:?}", app.flash);
    }

    #[test]
    fn model_choice_sets_quality_or_off_and_follows_the_daemon() {
        use equipe_core::protocol::tiers::ModelChoice;
        let (mut app, _, _) = team();
        let run = |app: &mut App, text: &str| {
            type_text(app, text);
            enter(app)
        };
        assert_eq!(run(&mut app, "/model-choice off"), vec![Command::SetModelChoice { squad: "acme".into(), choice: ModelChoice::Off }]);
        assert!(app.flash.as_deref().is_some_and(|f| f.contains("own model")), "{:?}", app.flash);
        assert_eq!(run(&mut app, "/model-choice quality"), vec![Command::SetModelChoice { squad: "acme".into(), choice: ModelChoice::QualityFirst }]);
        assert!(run(&mut app, "/model-choice cheap").is_empty(), "nothing sent");
        assert!(app.flash.as_deref().is_some_and(|f| f.contains("/model-choice")));
        assert!(run(&mut app, "/model-choice").is_empty());
        app.on_event(Event::ModelChoiceChanged { squad: "acme".into(), choice: ModelChoice::Off });
        assert_eq!(app.engines.model_choice, ModelChoice::Off);
    }

    // ── the team ──

    #[test]
    fn add_brings_in_members_with_their_access_and_stays_put() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/add designer backend");
        let specs: Vec<_> = enter(&mut app)
            .iter()
            .map(|c| match c {
                Command::Start { spec, .. } => (spec.role.clone().unwrap(), spec.access),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(specs, [("designer".into(), Access::EditFiles), ("engineer".into(), Access::EditFiles)], "a backend is the software engineer");
        assert_eq!(app.selected().unwrap().label(), "pm", "the conversation stays where it was");
        assert_eq!(app.agents.len(), 4);
    }

    #[test]
    fn add_takes_an_engine_a_custom_role_and_refuses_typos() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/add qa codex");
        assert!(matches!(enter(&mut app).as_slice(), [Command::Start { spec, .. }] if spec.engine == Some(Engine::Codex)));
        type_text(&mut app, "/add custom writer");
        assert!(matches!(enter(&mut app).as_slice(), [Command::Start { spec, .. }]
            if spec.role.as_deref() == Some("writer") && spec.access == Access::ReadOnly));
        // The person decides whether a custom role changes a project's files.
        type_text(&mut app, "/add custom editor --edits");
        assert!(matches!(enter(&mut app).as_slice(), [Command::Start { spec, .. }]
            if spec.role.as_deref() == Some("editor") && spec.access == Access::EditFiles));
        assert!(app.agents.last().unwrap().edit);
        type_text(&mut app, "/add qa --edits");
        assert!(enter(&mut app).is_empty());
        assert!(app.flash.as_deref().unwrap().contains("for a custom role"), "{:?}", app.flash);
        type_text(&mut app, "/add fronend");
        assert!(enter(&mut app).is_empty());
        assert!(app.flash.as_deref().unwrap().contains("/add custom fronend"), "{:?}", app.flash);
    }

    #[test]
    fn a_mention_sends_to_that_member_without_leaving_the_pm() {
        let (mut app, _, frontend) = team();
        type_text(&mut app, "@frontend make the header sticky");
        assert_eq!(enter(&mut app), vec![Command::Submit { session: frontend, text: "make the header sticky".into(), about: Some(None) }]);
        assert_eq!(app.selected().unwrap().label(), "pm");
    }

    #[test]
    fn a_bare_mention_goes_to_talk_to_that_member() {
        let (mut app, _, _) = team();
        type_text(&mut app, "@frontend");
        assert!(enter(&mut app).is_empty());
        assert_eq!(app.selected().unwrap().label(), "frontend");
        assert_eq!(app.addressee(), Some(("frontend".into(), true)), "the PM hears about it");
    }

    #[test]
    fn a_mention_of_nobody_keeps_the_draft() {
        let (mut app, _, _) = team();
        type_text(&mut app, "@ceo hi");
        assert!(enter(&mut app).is_empty());
        assert_eq!(app.composer.text(), "@ceo hi");
        assert!(app.flash.as_deref().unwrap().contains("@ceo"));
    }

    #[test]
    fn a_message_to_a_working_member_is_left_as_a_memo() {
        let (mut app, pm, _) = team();
        app.on_event(Event::UserMessage { session: pm, text: "plan it".into(), kept: Vec::new() });
        type_text(&mut app, "also the pricing page");
        assert_eq!(enter(&mut app), vec![Command::Submit { session: pm, text: "also the pricing page".into(), about: Some(None) }]);
        assert!(app.flash.as_deref().unwrap().contains("memo"));
        app.on_event(Event::MessageQueued { session: pm, text: "also the pricing page".into(), project: None });
        assert_eq!(app.agents[0].queued, ["also the pricing page"]);
        // Delivered when the turn ends: the memo becomes the next message.
        app.on_event(Event::UserMessage { session: pm, text: "also the pricing page".into(), kept: Vec::new() });
        assert!(app.agents[0].queued.is_empty());
    }

    #[test]
    fn a_member_is_named_by_the_core() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/add frontend");
        let sent = enter(&mut app);
        let Some(Command::Start { session, .. }) = sent.first() else { panic!() };
        app.on_event(started(*session, member("frontend-2", "frontend")));
        assert_eq!(app.agents[2].label(), "frontend-2");
    }

    // ── the board ──

    #[test]
    fn the_board_follows_ticket_changes_and_ctrl_b_shows_it() {
        let (mut app, _, _) = team();
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(2, TicketStatus::Todo) });
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(1, TicketStatus::Todo) });
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(2, TicketStatus::InProgress) });
        let board: Vec<_> = app.tickets.iter().map(|t| (t.id, t.status)).collect();
        assert_eq!(board, [(1, TicketStatus::Todo), (2, TicketStatus::InProgress)]);
        app.on_key(ctrl('b'), Instant::now());
        assert_eq!(app.pane, Pane::Board);
        app.on_key(key(KeyCode::Esc), Instant::now());
        assert_eq!(app.pane, Pane::Conversation, "Esc closes the board before it stops anyone");
    }

    #[test]
    fn work_handed_in_asks_for_the_persons_review() {
        let (mut app, _, _) = team();
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(4, TicketStatus::InProgress) });
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(4, TicketStatus::Review) });
        assert!(app.flash.as_deref().unwrap().contains("/accept T-4"), "{:?}", app.flash);
        assert_eq!(app.to_review().len(), 1);
    }

    #[test]
    fn a_members_browser_counts_with_everything_it_started() {
        let ps = "\
  10     1  50000 node /x/npm exec @playwright/mcp@0.0.83 --output-dir /T/equipe-browser/acme/frontend
  11    10 100000 node /x/node_modules/.bin/mcp-server-playwright @playwright/mcp --output-dir /T/equipe-browser/acme/frontend --init-page k.ts
  12    11 409600 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless
  13    12 204800 Google Chrome Helper (Renderer)
  20     1 100000 node @playwright/mcp --output-dir /T/equipe-browser/other/pm
  30     1 999999 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let memory = browser_memory(ps, "acme");
        assert_eq!(memory.get("frontend"), Some(&((100000 + 409600 + 204800) / 1024)));
        assert_eq!(memory.len(), 1, "another squad's browser and the person's own Chrome don't count: {memory:?}");
    }

    #[test]
    fn completion_offers_commands_their_arguments_and_names() {
        let (mut app, _, _) = team();
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(8, TicketStatus::Review) });
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(10, TicketStatus::Review) });
        // A command name: Tab takes it.
        type_text(&mut app, "/acc");
        assert_eq!(app.choices()[0].label, "/accept T-n");
        app.on_key(key(KeyCode::Tab), Instant::now());
        assert_eq!(app.composer.text(), "/accept ");
        // After the space, Enter sends what's typed — nobody picked a ticket.
        assert_eq!(app.choices().len(), 2);
        assert!(enter(&mut app).is_empty());
        assert!(app.flash.as_deref().unwrap().contains("Which ticket"), "{:?}", app.flash);
        // Picked by hand, Enter takes it and runs it.
        type_text(&mut app, "/accept ");
        app.on_key(key(KeyCode::Down), Instant::now());
        assert_eq!(enter(&mut app), vec![Command::Accept { squad: "acme".into(), ticket: 10 }]);
        // A whole command runs on Enter; Esc puts the list away.
        type_text(&mut app, "/bo");
        assert!(enter(&mut app).is_empty());
        assert_eq!(app.pane, Pane::Board);
        app.pane = Pane::Conversation;
        type_text(&mut app, "@fr");
        app.on_key(key(KeyCode::Tab), Instant::now());
        assert_eq!(app.composer.text(), "@frontend ");
        app.composer.clear();
        type_text(&mut app, "/mo");
        app.on_key(key(KeyCode::Esc), Instant::now());
        assert!(app.choices().is_empty());
    }

    #[test]
    fn the_empty_composer_suggests_what_the_moment_calls_for() {
        let (mut app, _, _) = team();
        assert_eq!(app.hint(), None, "nothing waiting, nothing suggested");
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(8, TicketStatus::Review) });
        assert_eq!(app.hint().as_deref(), Some("/accept T-8"));
        app.on_key(key(KeyCode::Right), Instant::now());
        assert_eq!(app.composer.text(), "/accept T-8");
        assert_eq!(app.hint(), None, "not while typing");
    }

    #[test]
    fn a_guess_at_the_next_message_waits_greyed_and_right_takes_it() {
        let (mut app, pm, _) = team();
        app.on_event(Event::UserMessage { session: pm, text: "fix the button".into(), kept: Vec::new() });
        app.on_event(Event::TurnEnded { session: pm, outcome: TurnOutcome::Completed, usage: None });
        app.on_event(Event::Suggestion { session: pm, text: "다른 페이지도 정리해줘".into() });
        assert_eq!(app.hint().as_deref(), Some("다른 페이지도 정리해줘"));
        app.on_key(key(KeyCode::Right), Instant::now());
        assert_eq!(app.composer.text(), "다른 페이지도 정리해줘");
        // Sent, it's gone.
        app.composer.clear();
        app.on_event(Event::UserMessage { session: pm, text: "다른 페이지도 정리해줘".into(), kept: Vec::new() });
        assert_eq!(app.hint(), None);
        // One arriving after the member got back to work is too late.
        app.on_event(Event::Suggestion { session: pm, text: "late".into() });
        assert_eq!(app.hint(), None);
        app.on_event(Event::TurnEnded { session: pm, outcome: TurnOutcome::Completed, usage: None });
        app.on_event(Event::Suggestion { session: pm, text: "and the footer".into() });
        // Turned off, none shows, and the squad hears of it.
        type_text(&mut app, "/suggest off");
        assert!(matches!(enter(&mut app).as_slice(), [Command::Suggestions { on: false, .. }]));
        assert_eq!(app.hint(), None);
        type_text(&mut app, "/suggest");
        assert!(matches!(enter(&mut app).as_slice(), [Command::Suggestions { on: true, .. }]));
        assert_eq!(app.hint().as_deref(), Some("and the footer"));
    }

    #[test]
    fn accepting_a_review_on_the_board_brings_up_the_next() {
        let (mut app, _, _) = team();
        for id in [3, 4, 5] {
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(id, TicketStatus::Review) });
        }
        app.pane = Pane::Board;
        app.board_selected = Some(4);
        let commands = app.on_key(key(KeyCode::Char('a')), Instant::now());
        assert!(commands.iter().any(|c| matches!(c, Command::Accept { ticket: 4, .. })), "{commands:?}");
        assert_eq!(app.board_selected, Some(5), "the one after it");
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(4, TicketStatus::Done) });
        app.on_key(key(KeyCode::Char('a')), Instant::now());
        assert_eq!(app.board_selected, Some(3), "the last done: the one before it");
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(5, TicketStatus::Done) });
        app.on_key(key(KeyCode::Char('a')), Instant::now());
        assert_eq!(app.board_selected, Some(3), "nothing else waits: it stays");
    }

    #[test]
    fn help_opens_over_the_conversation_and_esc_closes_it() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/help");
        assert!(enter(&mut app).is_empty());
        assert!(app.help_open);
        app.on_key(key(KeyCode::Esc), Instant::now());
        assert!(!app.help_open);
    }

    #[test]
    fn a_squad_is_switched_to_by_name_and_started_on_a_folder() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/squad acme");
        enter(&mut app);
        assert!(app.flash.as_deref().unwrap().contains("Already on acme"), "{:?}", app.flash);
        assert!(app.switch_to.is_none());
        type_text(&mut app, "/squad new");
        enter(&mut app);
        assert!(app.flash.as_deref().unwrap().contains("the folder it works in if any"), "{:?}", app.flash);
        type_text(&mut app, "/squad new Bad!");
        enter(&mut app);
        assert!(app.flash.as_deref().unwrap().contains("isn't a squad name"), "{:?}", app.flash);
        type_text(&mut app, "/squad new shop /no/such/folder");
        enter(&mut app);
        assert!(app.flash.as_deref().unwrap().contains("No folder"), "{:?}", app.flash);
        assert!(app.switch_to.is_none());
    }

    /// `equipe` beside `equipe-labs-profile`, both with a subfolder.
    fn siblings(tag: &str) -> PathBuf {
        let tmp = std::env::temp_dir().join(format!("equipe-add-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        for dir in ["equipe/crates", "equipe-labs-profile/a"] {
            std::fs::create_dir_all(tmp.join(dir)).unwrap();
        }
        tmp.canonicalize().unwrap()
    }

    #[test]
    fn squad_add_asks_about_exactly_the_folder_typed() {
        let (mut app, _, _) = team();
        let tmp = siblings("exact");
        type_text(&mut app, &format!("/squad add {}/equipe", tmp.display()));
        assert!(!app.choices().is_empty(), "completion offers the neighbours too");
        assert!(enter(&mut app).is_empty());
        let adding = app.confirming.as_ref().expect("asks first");
        assert_eq!(adding.folder.path, tmp.join("equipe"));
        let prompt = app.confirm_prompt().unwrap();
        assert!(prompt.starts_with(&format!("Add {} to acme?", tmp.join("equipe").display())), "{prompt}");
        assert!(prompt.contains("y adds"), "{prompt}");
        // Anything but `y` leaves it out, and nothing is added.
        app.on_key(key(KeyCode::Char('n')), Instant::now());
        assert!(app.confirming.is_none());
        assert!(app.flash.as_deref().unwrap().starts_with("Not added"), "{:?}", app.flash);
        assert!(!app.projects.contains(&tmp.join("equipe")));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    fn offered(app: &mut App, tmp: &Path) {
        let folder = crate::onboard::resolve_folder(&tmp.join("equipe").display().to_string(), Path::new("/nowhere"), tmp).unwrap();
        app.offer(folder);
    }

    #[test]
    fn the_repository_equipe_was_run_in_is_offered_and_no_is_remembered() {
        let (mut app, _, _) = team();
        let tmp = siblings("offer");
        offered(&mut app, &tmp);
        let prompt = app.confirm_prompt().unwrap();
        assert!(prompt.starts_with(&format!("equipe isn't in a squad. Add {} to acme? y adds, n never asks again", tmp.join("equipe").display())), "{prompt}");
        app.on_key(key(KeyCode::Char('n')), Instant::now());
        assert!(app.confirming.is_none());
        assert_eq!(app.declined.as_deref(), Some(tmp.join("equipe").as_path()), "the loop remembers the no");
        assert!(!app.projects.contains(&tmp.join("equipe")));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn typing_past_an_offer_leaves_it_out_and_keeps_the_key() {
        let (mut app, _, _) = team();
        let tmp = siblings("past");
        offered(&mut app, &tmp);
        app.on_key(key(KeyCode::Char('h')), Instant::now());
        assert!(app.confirming.is_none());
        assert!(app.declined.is_none(), "only n is remembered");
        assert_eq!(app.composer.text(), "h", "the key goes on to the composer");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn enter_after_a_slash_sends_the_folder_not_its_first_subfolder() {
        let (mut app, _, _) = team();
        let tmp = siblings("slash");
        type_text(&mut app, &format!("/squad add {}/equipe-labs-profile/", tmp.display()));
        assert!(!app.choices().is_empty(), "its subfolder is offered");
        enter(&mut app);
        assert_eq!(app.confirming.as_ref().unwrap().folder.path, tmp.join("equipe-labs-profile"));
        app.on_key(key(KeyCode::Esc), Instant::now());
        assert!(app.confirming.is_none());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn squad_add_refuses_home_and_missing_folders_without_asking() {
        let (mut app, _, _) = team();
        for typed in ["/squad add ~", "/squad add ~/", "/squad add /", "/squad new shop ~", "/squad add /no/such/folder"] {
            type_text(&mut app, typed);
            enter(&mut app);
            assert!(app.confirming.is_none(), "{typed}");
            let flash = app.flash.clone().unwrap_or_default();
            assert!(flash.contains("home folder") || flash.contains("No folder"), "{typed}: {flash}");
            app.composer.clear();
        }
        assert!(app.switch_to.is_none());
    }

    #[test]
    fn the_squads_name_in_the_header_lists_the_others() {
        let (mut app, _, _) = team();
        app.set_hits(vec![(10, 20, 0, Hit::Squads)], None);
        app.on_click(12, 0);
        assert_eq!(app.composer.text(), "/squad ");
    }

    #[test]
    fn the_mode_that_only_reads_is_read_only_not_plan() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/mode read-only");
        assert_eq!(enter(&mut app), vec![Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::ReadOnly) }]);
        type_text(&mut app, "/mode plan");
        assert!(enter(&mut app).is_empty());
        assert!(app.flash.as_deref().unwrap().contains("/mode read-only"), "{:?}", app.flash);
        assert_eq!(Mode::ReadOnly.label(), "read-only");
        // A squad kept from before the rename still reads as read-only.
        assert_eq!(Mode::stored("plan"), Some(Mode::ReadOnly));
        assert_eq!(Mode::parse("plan"), None);
    }

    #[test]
    fn a_project_in_focus_narrows_the_board_and_tells_the_squad() {
        let (mut app, _, _) = team();
        app.projects = vec!["/code/site".into(), "/code/app".into()];
        let mut site = ticket(1, TicketStatus::Review);
        site.project = Some("/code/site".into());
        let mut app_ticket = ticket(2, TicketStatus::Review);
        app_ticket.project = Some("/code/app".into());
        for t in [site, app_ticket] {
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: t });
        }
        assert_eq!(app.board_order(), vec![1, 2]);
        type_text(&mut app, "/project app");
        assert_eq!(enter(&mut app), vec![Command::Focus { squad: "acme".into(), project: Some("app".into()) }]);
        assert_eq!(app.board_order(), vec![2]);
        assert_eq!(app.to_review_here().len(), 1);
        assert_eq!(app.hint().as_deref(), Some("/accept T-2"));
        // A chip click does the same, and "all" shows everything again.
        app.set_hits(vec![(0, 3, 0, Hit::Project(None))], None);
        app.on_click(1, 0);
        assert_eq!(app.outbox, vec![Command::Focus { squad: "acme".into(), project: None }]);
        assert_eq!(app.board_order(), vec![1, 2]);
    }

    /// A squad on two projects, site and app: frontend works on an app ticket;
    /// a site ticket waits for review.
    fn two_projects() -> App {
        let (mut app, _, frontend) = team();
        app.projects = vec!["/code/site".into(), "/code/app".into()];
        let mut review = ticket(1, TicketStatus::Review);
        review.project = Some("/code/site".into());
        let mut working = ticket(2, TicketStatus::InProgress);
        working.project = Some("/code/app".into());
        for t in [review, working] {
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: t });
        }
        let agent = app.agents.iter_mut().find(|a| a.id == frontend).unwrap();
        agent.ticket = Some(2);
        agent.state = AgentState::Working;
        app
    }

    #[test]
    fn the_pm_keeps_one_conversation_and_its_own_tickets_work_shows_as_their_tickets() {
        let mut app = two_projects();
        let pm = app.agents.iter().find(|a| a.is_pm()).unwrap().id;
        for event in [
            Event::UserMessage { session: pm, text: "hello".into(), kept: Vec::new() },
            Event::Thread { session: pm, project: Some("app".into()) },
            Event::UserMessage { session: pm, text: "about the app".into(), kept: Vec::new() },
            Event::Thread { session: pm, project: Some("site".into()) },
            Event::Notice { undo: None, session: pm, text: "── T-1 · Research — on branch b".into() },
            Event::UserMessage { session: pm, text: "ticket work".into(), kept: Vec::new() },
            Event::Thread { session: pm, project: None },
            Event::UserMessage { session: pm, text: "after".into(), kept: Vec::new() },
        ] {
            app.on_event(event);
        }
        let said = |app: &App| -> Vec<String> {
            app.viewed().unwrap().shown().iter().filter_map(|e| match e.as_ref() {
                Entry::User { text, .. } => Some(text.clone()),
                _ => None,
            }).collect()
        };
        // Whatever project is in view: one conversation, without the ticket's work.
        app.focus_on("app");
        assert_eq!(said(&app), ["hello", "about the app", "after"]);
        // The ticket opened: its work alone.
        let pm_at = app.agents.iter().position(|a| a.id == pm).unwrap();
        app.agents[pm_at].ticket = Some(1);
        app.open(Side::Ticket(1));
        assert_eq!(app.viewed().map(|a| a.id), Some(pm));
        assert_eq!(said(&app), ["ticket work"]);
        app.open(Side::Pm);
        assert_eq!(said(&app), ["hello", "about the app", "after"]);
    }

    #[test]
    fn with_a_project_in_focus_the_pms_conversation_shows_that_project_and_folds_the_rest() {
        let mut app = two_projects();
        let pm = app.agents.iter().find(|a| a.is_pm()).unwrap().id;
        for event in [
            Event::Thread { session: pm, project: Some("app".into()) },
            Event::UserMessage { session: pm, text: "app one".into(), kept: Vec::new() },
            Event::TextDelta { session: pm, text: "app answer".into() },
            Event::Thread { session: pm, project: Some("site".into()) },
            Event::UserMessage { session: pm, text: "site one".into(), kept: Vec::new() },
            Event::TextDelta { session: pm, text: "site answer".into() },
            Event::Thread { session: pm, project: Some("app".into()) },
            Event::UserMessage { session: pm, text: "app two".into(), kept: Vec::new() },
        ] {
            app.on_event(event);
        }
        let drawn = |app: &App| -> Vec<String> {
            app.viewed().unwrap().drawn().iter().filter_map(|e| match e.as_ref() {
                Entry::User { text, .. } => Some(text.clone()),
                Entry::Note { text, .. } if text.starts_with(FOLDED) => Some(format!("folded {}", &text[FOLDED.len_utf8()..])),
                _ => None,
            }).collect()
        };
        app.focus_on("app");
        assert_eq!(drawn(&app), ["app one", "folded 2", "app two"]);
        app.focus_on("site");
        assert_eq!(drawn(&app), ["folded 2", "site one", "folded 1"]);
        app.focus_on("all");
        assert_eq!(drawn(&app), ["app one", "site one", "app two"], "every project: all of it");
        assert_eq!(app.viewed().unwrap().shown().len(), app.viewed().unwrap().drawn().len());
    }

    #[test]
    fn the_side_list_opens_the_pm_a_tickets_work_or_the_ticket_and_the_composer_follows() {
        let mut app = two_projects();
        let pm = app.agents.iter().find(|a| a.is_pm()).unwrap().id;
        let frontend = app.agents.iter().find(|a| a.label() == "frontend").unwrap().id;
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(9, TicketStatus::Todo) });
        // The PM, the board's menu as the desktop's, the live work by project
        // (site's review is 나에게's, not live), what finished, then the team.
        let at = app.agents.iter().position(|a| a.id == frontend).unwrap();
        assert_eq!(
            app.side(),
            [
                Side::Pm,
                Side::Menu(BoardMenu::Inbox),
                Side::Menu(BoardMenu::Working),
                Side::Menu(BoardMenu::All),
                Side::Project(Some(0)),
                Side::Project(Some(1)),
                Side::Ticket(2),
                Side::Done,
                Side::Heading(Group::Team, 1),
                Side::Member(at)
            ]
        );
        assert_eq!(app.menu_count(BoardMenu::Inbox), 1, "the one review");
        assert_eq!(app.menu_count(BoardMenu::Working), 1);
        assert_eq!(app.menu_count(BoardMenu::All), 3);
        // A menu line opens the board on it.
        app.open(Side::Menu(BoardMenu::Working));
        assert_eq!((app.pane, app.board_order()), (Pane::Board, vec![2]));
        assert_eq!(app.side_open(), Side::Menu(BoardMenu::Working));
        // Tab walks the conversations: from the PM to the team.
        app.open(Side::Pm);
        app.on_key(key(KeyCode::Tab), Instant::now());
        assert_eq!(app.side_open(), Side::Member(at));
        // A ticket at work: what is written steers that work.
        app.open(Side::Ticket(2));
        assert_eq!(app.viewed().map(|a| a.id), Some(frontend));
        type_text(&mut app, "skip the footer");
        assert_eq!(enter(&mut app), vec![Command::Submit { session: frontend, text: "skip the footer".into(), about: Some(None) }]);
        // A ticket nobody is on: its board card, and the PM hears about it.
        app.open(Side::Ticket(9));
        assert!(app.viewed().is_none());
        type_text(&mut app, "who takes this?");
        assert_eq!(enter(&mut app), vec![Command::Submit { session: pm, text: "About T-9: who takes this?".into(), about: Some(None) }]);
    }

    #[test]
    fn the_side_list_shows_only_live_work_five_a_project_and_one_line_for_what_finished() {
        let mut app = two_projects();
        let frontend = app.agents.iter().position(|a| a.label() == "frontend").unwrap();
        let in_app = |id, status| Ticket { project: Some("/code/app".into()), ..ticket(id, status) };
        // Six waiting on the person in app, one done today, one done yesterday, one to do.
        for id in 10..16 {
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: in_app(id, TicketStatus::Waiting) });
        }
        let midnight = local_midnight(1_760_600_000);
        let done = |id, at| Ticket { updated_at: Some(at), ..in_app(id, TicketStatus::Done) };
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: done(20, midnight + 60) });
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: done(21, midnight - 60) });
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: in_app(22, TicketStatus::Todo) });
        let groups = app.side_groups();
        assert_eq!(groups.len(), 2, "both projects, no shared folder: nothing live there");
        assert!(groups[0].rows.is_empty(), "site's review is not live work");
        assert_eq!(groups[1].rows.len(), SIDE_CAP);
        assert_eq!((groups[1].more, groups[1].waiting, groups[1].working), (2, 6, 1));
        assert!(groups[1].rows.iter().all(|(_, l)| *l == Live::YourTurn), "the person's turn before work under way");
        assert!(!app.side().iter().any(|s| matches!(s, Side::Ticket(20..=22))), "nothing finished or to do under a project");
        assert_eq!(app.side().iter().filter(|s| **s == Side::Done).count(), 1);
        assert_eq!(app.done_since(midnight), 1, "only today's");
        assert_eq!(app.done_since(midnight + 86_400), 0, "past the next midnight, none");
        // "+2 more" puts the project in focus and opens the board.
        app.open(Side::More(Some(1)));
        assert_eq!((app.pane, app.board_menu, app.focus.clone()), (Pane::Board, BoardMenu::All, Some("/code/app".into())));
        assert_eq!(app.outbox.last(), Some(&Command::Focus { squad: "acme".into(), project: Some("app".into()) }));
        // A project's line focuses it; what finished opens the board.
        app.open(Side::Project(Some(0)));
        assert_eq!(app.focus, Some("/code/site".into()));
        app.open(Side::Done);
        assert_eq!((app.pane, app.board_menu), (Pane::Board, BoardMenu::All));
        // The team is always listed, whatever is above it.
        assert!(app.side().ends_with(&[Side::Heading(Group::Team, 1), Side::Member(frontend)]));
    }

    #[test]
    fn each_project_says_who_works_on_it_and_what_waits_for_the_person() {
        let app = two_projects();
        assert_eq!(app.project_status(std::path::Path::new("/code/site")), ProjectStatus { working: 0, for_you: 1 });
        assert_eq!(app.project_status(std::path::Path::new("/code/app")), ProjectStatus { working: 1, for_you: 0 });
        let frontend = app.agents.iter().find(|a| a.label() == "frontend").unwrap();
        assert_eq!(app.agent_project(frontend).as_deref(), Some(std::path::Path::new("/code/app")));
    }

    #[test]
    fn ctrl_p_opens_a_project_picker_with_the_next_one_picked() {
        let mut app = two_projects();
        let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
        let enter = KeyEvent::from(KeyCode::Enter);
        // The picker: every project and all, how each is doing, the next one picked.
        assert!(app.on_key(ctrl_p, Instant::now()).is_empty());
        assert_eq!(app.composer.text(), "/project ");
        let choices = app.choices();
        let texts: Vec<&str> = choices.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["/project site", "/project app", "/project all"]);
        assert!(choices[0].about.contains("⚑1"), "{:?}", choices[0].about);
        assert!(choices[1].about.contains("●1"), "{:?}", choices[1].about);
        // So Ctrl-P, Enter walks them as before.
        assert_eq!(app.on_key(enter, Instant::now()), vec![Command::Focus { squad: "acme".into(), project: Some("site".into()) }]);
        app.on_key(ctrl_p, Instant::now());
        assert_eq!(app.on_key(enter, Instant::now()), vec![Command::Focus { squad: "acme".into(), project: Some("app".into()) }]);
        app.on_key(ctrl_p, Instant::now());
        assert_eq!(app.on_key(enter, Instant::now()), vec![Command::Focus { squad: "acme".into(), project: None }]);
        // Typing narrows it — any part of the name.
        app.on_key(ctrl_p, Instant::now());
        type_text(&mut app, "pp");
        let texts: Vec<String> = app.choices().into_iter().map(|c| c.text).collect();
        assert_eq!(texts, ["/project app"]);
        app.composer.clear();
        // Alt and a number goes straight to one, where the terminal sends it.
        let alt_2 = KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT);
        assert_eq!(app.on_key(alt_2, Instant::now()), vec![Command::Focus { squad: "acme".into(), project: Some("app".into()) }]);
        // The header's "+N" opens the same picker.
        app.set_hits(vec![(0, 3, 0, Hit::Projects)], None);
        app.on_click(1, 0);
        assert_eq!(app.composer.text(), "/project ");
    }

    #[test]
    fn model_sets_a_members_model_from_its_next_turn_on_any_engine() {
        let (mut app, pm, frontend) = team();
        type_text(&mut app, "/model frontend opus");
        assert_eq!(enter(&mut app), vec![Command::SetModel { session: frontend, model: "opus".into() }]);
        // Without a name: the member selected.
        type_text(&mut app, "/model gpt-5-codex");
        assert_eq!(enter(&mut app), vec![Command::SetModel { session: pm, model: "gpt-5-codex".into() }]);
        // Completion offers members, then the models of that member's engine.
        app.composer.clear();
        app.composer.insert_str("/model frontend ");
        let models: Vec<String> = app.choices().into_iter().map(|c| c.label).collect();
        assert!(models.contains(&"opus".to_owned()) && models.contains(&"sonnet".to_owned()), "{models:?}");
        app.composer.clear();
        type_text(&mut app, "/model nobody opus");
        assert!(enter(&mut app).is_empty());
    }

    #[test]
    fn the_inbox_runs_permission_waiting_review_proposed_not_on_main_and_g_moves_between_menus() {
        let (mut app, _, _) = team();
        let mut add = |id: TicketId, status: TicketStatus, after: Vec<TicketId>| {
            let mut t = ticket(id, status);
            t.depends_on = after;
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: t });
        };
        add(1, TicketStatus::Review, vec![]);
        add(2, TicketStatus::Review, vec![]);
        add(3, TicketStatus::Todo, vec![2]);
        add(4, TicketStatus::Proposed, vec![]);
        add(5, TicketStatus::Waiting, vec![]);
        let mut merged_not = ticket(6, TicketStatus::Done);
        merged_not.branch = Some("b".into());
        merged_not.merged = Some(false);
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: merged_not });
        app.approvals.push(approval(7));
        let sections: Vec<Section> = app.needs_you().into_iter().map(|(s, _)| s).collect();
        // The review that holds work up (T-3 waits for it) comes first among the tickets; the rest keep their sections.
        assert_eq!(sections, [Section::Permission, Section::Review, Section::Waiting, Section::Review, Section::Proposed, Section::NotOnMain]);
        app.pane = Pane::Board;
        app.board_menu = BoardMenu::Inbox;
        // The review that unblocks work first.
        assert_eq!(app.board_order(), vec![2, 5, 1, 4, 6]);
        assert_eq!(app.blocked_by(&app.tickets.iter().find(|t| t.id == 3).unwrap().clone()), Some(2));
        for c in ['g', 'b'] {
            app.on_key(KeyEvent::from(KeyCode::Char(c)), Instant::now());
        }
        assert_eq!(app.board_menu, BoardMenu::All);
        assert_eq!(app.board_order(), vec![1, 2, 5, 3, 4], "by status; the finished folded");
        app.on_key(KeyEvent::from(KeyCode::Char('e')), Instant::now());
        assert_eq!(app.board_order(), vec![1, 2, 5, 3, 4, 6], "e shows the finished too, every one");
        for c in ['g', 'l'] {
            app.on_key(KeyEvent::from(KeyCode::Char(c)), Instant::now());
        }
        assert_eq!(app.board_menu, BoardMenu::Working);
        // Space folds the ticket below away.
        app.on_key(KeyEvent::from(KeyCode::Char(' ')), Instant::now());
        assert!(!app.board_detail_open);
    }

    #[test]
    fn the_line_between_the_board_list_and_the_ticket_drags_up_and_down() {
        let (mut app, _, _) = team();
        app.pane = Pane::Board;
        app.set_board_rule(Some(BoardRule { rows: (10, 11), list_top: 3 }));
        app.on_click(5, 10);
        assert!(app.is_dragging());
        assert!(app.is_dragging_board_rule() && !app.is_dragging_divider(), "the line held lights up, the other doesn't");
        app.on_drag(5, 15);
        assert_eq!(app.board_split, Some(12));
        app.on_mouse(MouseEventKind::Up(crossterm::event::MouseButton::Left), Instant::now());
        assert!(!app.is_dragging());
        assert_eq!(app.board_split, Some(12));
    }

    #[test]
    fn find_narrows_the_board_as_it_is_typed_and_reaches_done_work() {
        let (mut app, _, _) = team();
        for (id, title, status) in [(1, "Hero section", TicketStatus::Done), (2, "Pricing table", TicketStatus::Todo), (3, "Hero copy", TicketStatus::Todo)] {
            let mut t = ticket(id, status);
            t.title = title.into();
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: t });
        }
        app.pane = Pane::Board;
        // f on the board starts a search; it narrows as it is typed.
        app.on_key(KeyEvent::from(KeyCode::Char('f')), Instant::now());
        assert_eq!(app.composer.text(), "/find ");
        type_text(&mut app, "hero");
        assert_eq!(app.board_order(), vec![3, 1]);
        // Enter keeps it; Esc on the board lets it go.
        assert!(enter(&mut app).is_empty());
        assert_eq!(app.pane, Pane::Board);
        assert_eq!(app.board_order(), vec![3, 1]);
        app.on_key(KeyEvent::from(KeyCode::Esc), Instant::now());
        assert_eq!(app.pane, Pane::Board);
        assert_eq!(app.board_order(), vec![2, 3], "the finished fold away again");
    }

    #[test]
    fn a_long_section_folds_and_e_shows_it_whole() {
        let (mut app, _, _) = team();
        for id in 1..=30 {
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(id, TicketStatus::Todo) });
        }
        app.pane = Pane::Board;
        assert_eq!(app.board_order().len(), SECTION_ROWS);
        app.on_key(KeyEvent::from(KeyCode::Char('e')), Instant::now());
        assert_eq!(app.board_order().len(), 30);
    }

    #[test]
    fn tidy_asks_the_pm_to_look_the_board_over() {
        let (mut app, pm, _) = team();
        type_text(&mut app, "/tidy");
        let sent = enter(&mut app);
        assert!(matches!(&sent[..], [Command::Submit { session, text, .. }] if *session == pm && text.contains("stale") && text.contains("Don't cancel")), "{sent:?}");
    }

    #[test]
    fn a_member_that_leaves_drops_off_the_squad_and_one_by_its_name_can_join_again() {
        let (mut app, pm, frontend) = team();
        app.selected = app.agents.iter().position(|a| a.id == pm).unwrap();
        app.on_event(Event::SessionClosed { session: frontend });
        assert!(!app.agents.iter().any(|a| a.id == frontend));
        assert_eq!(app.selected().map(|a| a.id), Some(pm));
        // The one talked to leaves: the PM is talked to.
        let (mut app, pm, frontend) = team();
        app.selected = app.agents.iter().position(|a| a.id == frontend).unwrap();
        app.on_event(Event::SessionClosed { session: frontend });
        assert_eq!(app.selected().map(|a| a.id), Some(pm));
    }

    #[test]
    fn ctrl_g_names_the_pictures_the_latest_reply_shows_where_they_are() {
        let base = Path::new("/w/t2");
        let entries = [
            Entry::Reply { text: "![old](/w/old.png)".into() },
            Entry::Note { undo: None, text: "![배치도](images/site plan.png)\n![평면도](/w/T-2 갤러리/plan.png)".into() },
            Entry::Reply { text: "no pictures here".into() },
            Entry::User { text: "![mine](/w/mine.png)".into(), kept: Vec::new() },
        ];
        assert_eq!(latest_images(&entries, base), ["/w/t2/images/site plan.png", "/w/T-2 갤러리/plan.png"], "the latest that has any, relative ones from where it works");
        assert!(latest_images(&entries[2..], base).is_empty(), "the person's own pictures are theirs already");
        let (mut app, pm, _) = team();
        app.on_event(Event::TextDelta { session: pm, text: "![평면도](/w/plan.png)".into() });
        app.on_key(ctrl('g'), Instant::now());
        // Under test nothing opens: it says where they are.
        assert!(app.flash.as_deref().is_some_and(|f| f.contains("/w/plan.png")), "{:?}", app.flash);
    }

    #[test]
    fn ctrl_w_watches_the_selected_members_browser_and_follows_the_selection() {
        let (mut app, pm, frontend) = team();
        let ctrl_w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
        // Ctrl-W with an empty composer: watch (it deletes a word when there is text).
        assert_eq!(app.on_key(ctrl_w, Instant::now()), vec![Command::WatchBrowser { squad: "acme".into(), session: Some(pm) }]);
        assert_eq!(app.watch, Some(pm));
        // A picture of it arrives and is kept.
        app.on_event(Event::BrowserFrame { session: pm, image: "iVBORw0KGgo=".into(), url: Some("https://vercel.com".into()) });
        assert!(app.frame.as_ref().is_some_and(|f| f.session == pm && f.url.as_deref() == Some("https://vercel.com")));
        // Talking to someone else watches theirs.
        app.on_key(KeyEvent::from(KeyCode::Tab), Instant::now());
        assert_eq!(app.outbox, vec![Command::WatchBrowser { squad: "acme".into(), session: Some(frontend) }]);
        app.outbox.clear();
        // Again: stop.
        assert_eq!(app.on_key(ctrl_w, Instant::now()), vec![Command::WatchBrowser { squad: "acme".into(), session: None }]);
        assert_eq!(app.watch, None);
        // /browser watch does the same.
        type_text(&mut app, "/browser watch pm");
        assert_eq!(enter(&mut app), vec![Command::WatchBrowser { squad: "acme".into(), session: Some(pm) }]);
    }

    #[test]
    fn clicking_a_completion_takes_it() {
        let mut app = two_projects();
        app.composer.insert_str("/project ");
        app.set_hits(vec![(0, 40, 7, Hit::Choice(1))], None);
        app.on_click(5, 7);
        assert_eq!(app.outbox, vec![Command::Focus { squad: "acme".into(), project: Some("app".into()) }]);
    }

    #[test]
    fn clicking_a_member_in_the_squad_opens_its_conversation() {
        let (mut app, _, frontend) = team();
        app.pane = Pane::Board;
        let at = app.agents.iter().position(|a| a.id == frontend).unwrap();
        app.set_hits(vec![(0, 20, 5, Hit::Side(Side::Member(at)))], None);
        app.on_click(3, 5);
        assert_eq!(app.selected, at);
        assert_eq!(app.pane, Pane::Conversation);
    }

    #[test]
    fn a_squad_growing_past_six_projects_is_told_it_could_split() {
        assert!(many_projects_tip(6).is_none());
        assert!(many_projects_tip(7).is_some_and(|t| t.contains("/squad new")));
    }

    #[test]
    fn the_board_of_several_projects_lists_by_status_across_them_and_a_filter_narrows_it() {
        let mut app = two_projects();
        let mut more = Vec::new();
        for (id, status, project) in [(3, TicketStatus::Todo, "/code/site"), (4, TicketStatus::Waiting, "/code/app"), (5, TicketStatus::Done, "/code/site"), (6, TicketStatus::Todo, "/code/app")] {
            let mut t = ticket(id, status);
            t.project = Some(project.into());
            more.push(t);
        }
        for t in more {
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: t });
        }
        // By status across projects — no lane per project — the finished folded.
        assert_eq!(app.board_order(), vec![1, 4, 2, 3, 6]);
        app.focus = Some("/code/app".into());
        assert_eq!(app.board_order(), vec![4, 2, 6]);
    }

    #[test]
    fn adding_an_app_suggests_a_mobile_engineer() {
        let dir = std::env::temp_dir().join(format!("equipe-app-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Acme.xcodeproj")).unwrap();
        assert!(looks_like_an_app(&dir));
        std::fs::remove_dir_all(dir.join("Acme.xcodeproj")).unwrap();
        assert!(!looks_like_an_app(&dir));
        std::fs::write(dir.join("pubspec.yaml"), "name: acme").unwrap();
        assert!(looks_like_an_app(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(role_names().contains("mobile"));
    }

    #[test]
    fn on_the_board_the_wheel_walks_tickets_over_the_list_and_reads_the_ticket_below() {
        let (mut app, _, _) = team();
        for id in [1, 2] {
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(id, TicketStatus::Todo) });
        }
        app.pane = Pane::Board;
        app.set_extent(5, 0, 40);
        app.set_board_detail(Some((10, 20)));
        let t0 = Instant::now();
        // Over the open ticket: it scrolls.
        app.on_mouse_at(MouseEventKind::ScrollDown, 12, t0);
        assert_eq!(app.board_scroll, 3);
        assert_eq!(app.selected_ticket().map(|t| t.id), Some(1));
        // Over the list: the next ticket, read from its top.
        app.on_mouse_at(MouseEventKind::ScrollDown, 3, t0 + Duration::from_secs(1));
        assert_eq!(app.selected_ticket().map(|t| t.id), Some(2));
        assert_eq!(app.board_scroll, 0);
        // PgDn reads on too.
        app.on_key(KeyEvent::from(KeyCode::PageDown), t0);
        assert_eq!(app.board_scroll, 5);
    }

    #[test]
    fn compact_and_clear_start_a_members_next_conversation_afresh() {
        let (mut app, pm, frontend) = team();
        type_text(&mut app, "/compact");
        assert_eq!(enter(&mut app), vec![Command::Refresh { session: pm, summary: true }]);
        type_text(&mut app, "/clear frontend");
        assert_eq!(enter(&mut app), vec![Command::Refresh { session: frontend, summary: false }]);
        type_text(&mut app, "/clear nobody");
        assert!(enter(&mut app).is_empty());
    }

    #[test]
    fn a_dropped_image_file_is_attached_and_ctrl_v_asks_for_the_clipboards() {
        let dir = std::env::temp_dir().join(format!("equipe drop {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("Screen Shot 1.png");
        std::fs::write(&shot, b"png").unwrap();
        let (mut app, _, _) = team();
        // As iTerm2 pastes a dropped file: spaces escaped.
        app.on_paste(&shot.display().to_string().replace(' ', "\\ "));
        assert_eq!(app.composer.text(), format!("[image: {}] ", shot.display()));
        // Text that only looks like a path stays text.
        app.composer.clear();
        app.on_paste("/no/such/file.png");
        assert_eq!(app.composer.text(), "/no/such/file.png");
        app.composer.clear();
        app.on_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL), Instant::now());
        assert!(app.paste_image);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_image_typed_down_the_terminal_is_attached() {
        let (mut app, _, _) = team();
        // ⌃⇧V on the person's Mac types the screenshot as a data: URL.
        app.on_paste("data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==");
        let text = app.composer.text();
        let path = text.strip_prefix("[image: ").and_then(|t| t.strip_suffix("] ")).expect("attached");
        assert!(path.ends_with(".png"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_upload_from_iterm2_arrives_as_keystrokes_and_is_taken_whole() {
        let (mut app, _, _) = team();
        app.upload = Some(Upload::default());
        let mut send = |text: &str| {
            for c in text.chars() {
                let key = if c == '\n' { KeyEvent::from(KeyCode::Enter) } else { KeyEvent::from(KeyCode::Char(c)) };
                app.on_key(key, Instant::now());
            }
        };
        send("ok\nQUJD\nREVG\n\n");
        assert_eq!(app.uploaded.as_deref(), Some("QUJDREVG"), "the lines, joined");
        assert!(app.upload.is_none() && app.composer.is_empty(), "nothing typed into the message");
        // Cancelled in iTerm2's window: nothing comes, and the console says so.
        app.upload = Some(Upload::default());
        for c in "abort".chars() {
            app.on_key(KeyEvent::from(KeyCode::Char(c)), Instant::now());
        }
        app.on_key(KeyEvent::from(KeyCode::Enter), Instant::now());
        assert!(app.upload.is_none());
        assert!(app.flash.as_deref().unwrap().contains("No image"));
    }

    #[test]
    fn the_person_writes_a_ticket_and_retitles_one_from_the_console() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/new Release notes");
        assert_eq!(enter(&mut app), vec![Command::CreateTicket { squad: "acme".into(), draft: TicketDraft { title: "Release notes".into(), ..Default::default() } }]);
        type_text(&mut app, "/title T-3 Clearer words");
        let changes = TicketEdit { title: Some("Clearer words".into()), ..Default::default() };
        assert_eq!(enter(&mut app), vec![Command::EditTicket { squad: "acme".into(), ticket: 3, changes }]);
        type_text(&mut app, "/title T-3");
        assert!(enter(&mut app).is_empty(), "no words: nothing sent");
        assert!(app.flash.as_deref().unwrap().contains("/title"));
        // On the board, ⇧E puts the picked ticket's title in the box to change.
        app.tickets = vec![ticket(7, TicketStatus::Todo)];
        app.pane = Pane::Board;
        app.board_selected = Some(7);
        app.on_key(KeyEvent::new(KeyCode::Char('E'), KeyModifiers::SHIFT), Instant::now());
        assert!(app.composer.text().starts_with("/title T-7 "), "{}", app.composer.text());
    }

    #[test]
    fn browser_puts_the_selected_members_own_browser_on_screen() {
        let (mut app, _, _) = team();
        // The member talked to: its browser, on screen — where it keeps working.
        type_text(&mut app, "/browser");
        assert_eq!(enter(&mut app), vec![Command::ShowBrowser { squad: "acme".into(), member: Some("pm".into()), show: true }]);
        assert!(app.flash.as_deref().unwrap().contains("no need to close"), "{:?}", app.flash);
        // The separate sign-in window, still there for who wants it.
        type_text(&mut app, "/browser signin");
        assert!(enter(&mut app).is_empty());
        assert!(app.open_browser);
        type_text(&mut app, "/browser show frontend");
        assert_eq!(enter(&mut app), vec![Command::ShowBrowser { squad: "acme".into(), member: Some("frontend".into()), show: true }]);
        type_text(&mut app, "/browser hide");
        assert_eq!(enter(&mut app), vec![Command::ShowBrowser { squad: "acme".into(), member: None, show: false }]);
        assert!(app.flash.as_deref().unwrap().contains("hidden"));
    }

    #[test]
    fn desktop_stop_takes_the_screen_back_and_resume_opens_it() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/desktop stop");
        assert_eq!(enter(&mut app), vec![Command::Desktop { open: false }]);
        type_text(&mut app, "/desktop resume");
        assert_eq!(enter(&mut app), vec![Command::Desktop { open: true }]);
        type_text(&mut app, "/desktop");
        assert_eq!(enter(&mut app), vec![]);
        assert!(app.flash.as_deref().unwrap().contains("nobody on the screen"));
    }

    #[test]
    fn the_person_accepts_reopens_and_cancels_by_ticket() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/accept T-4");
        assert_eq!(enter(&mut app), vec![Command::Accept { squad: "acme".into(), ticket: 4 }]);
        type_text(&mut app, "/reopen 4 make the button blue");
        assert_eq!(enter(&mut app), vec![Command::Reopen { squad: "acme".into(), ticket: 4, note: "make the button blue".into() }]);
        // Without a word on what to change it stays in the composer, asking.
        type_text(&mut app, "/reopen T-4");
        assert!(enter(&mut app).is_empty());
        assert!(app.flash.as_deref().unwrap().contains("What should change on T-4"), "{:?}", app.flash);
        assert_eq!(app.composer.text(), "/reopen T-4 ");
        app.composer.clear();
        type_text(&mut app, "/cancel t4");
        assert_eq!(enter(&mut app), vec![Command::Cancel { squad: "acme".into(), ticket: 4, by: None, why: None }]);
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: ticket(5, TicketStatus::Review) });
        type_text(&mut app, "/accept");
        assert!(enter(&mut app).is_empty());
        assert!(app.flash.as_deref().unwrap().contains("T-5"), "{:?}", app.flash);
    }

    #[test]
    fn accepting_a_task_asks_nothing_its_work_goes_into_the_squads_folder() {
        let (mut app, _, _) = team();
        let mut task = ticket(5, TicketStatus::Review);
        task.kind = equipe_core::protocol::TicketKind::Task;
        task.branch = Some("equipe/frontend-t5".into());
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: task });
        type_text(&mut app, "/accept T-5");
        assert_eq!(enter(&mut app), vec![Command::Accept { squad: "acme".into(), ticket: 5 }]);
        assert_eq!(app.question, None);
        assert!(app.flash.as_deref().unwrap().contains("squad's folder"), "{:?}", app.flash);
    }

    #[test]
    fn accepting_asks_once_per_project_how_to_land_it_and_a_asks_again() {
        let (mut app, _, _) = team();
        for id in [6, 7, 8, 9] {
            let mut review = ticket(id, TicketStatus::Review);
            review.branch = Some(format!("equipe/frontend-t{id}"));
            app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: review });
        }
        let accept = |id: TicketId| Command::Accept { squad: "acme".into(), ticket: id };
        let merge = |id: TicketId, push: bool| Command::Merge { squad: "acme".into(), ticket: id, push };

        // The first accept in the project asks the way: nothing goes yet.
        type_text(&mut app, "/accept T-6");
        assert!(enter(&mut app).is_empty());
        assert!(app.flash.as_deref().unwrap().contains("1 merge + push · 2 merge only · 3 leave on branch"), "{:?}", app.flash);
        // Esc: nothing at all.
        assert!(app.on_key(key(KeyCode::Esc), Instant::now()).is_empty());
        assert_eq!(app.question, None);
        type_text(&mut app, "/accept T-6");
        enter(&mut app);
        assert_eq!(app.on_key(key(KeyCode::Char('3')), Instant::now()), vec![accept(6)], "left on its branch");
        assert!(app.flash.as_deref().unwrap().contains("/merge T-6"), "{:?}", app.flash);

        // Remembered for the project: the next accept lands the same way at once.
        type_text(&mut app, "/accept T-7");
        assert_eq!(enter(&mut app), vec![accept(7)]);
        app.merge_ways.clear();
        type_text(&mut app, "/accept T-8");
        enter(&mut app);
        assert_eq!(app.on_key(key(KeyCode::Char('1')), Instant::now()), vec![accept(8), merge(8, true)]);

        // On the board, A asks how, this once.
        app.pane = Pane::Board;
        app.board_selected = Some(9);
        assert!(app.on_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT), Instant::now()).is_empty());
        assert_eq!(app.on_key(key(KeyCode::Char('2')), Instant::now()), vec![accept(9), merge(9, false)]);
        type_text(&mut app, "/merge T-9");
        assert!(enter(&mut app).is_empty(), "/merge asks how");
        type_text(&mut app, "hi");
        assert_eq!((app.question, app.composer.text()), (None, "hi"));
    }

    #[test]
    fn a_stalled_run_is_brought_back_from_the_board_each_way_asked_first() {
        let snapshot = Snapshot { sessions: vec![info(1, member("pm", "pm")), info(2, member("frontend", "frontend")), info(3, member("backend", "backend"))], ..empty() };
        let (mut app, _) = App::from_snapshot("/repo".into(), snapshot, &[]);
        let mut stalled = ticket(9, TicketStatus::InProgress);
        stalled.assignee = Some("frontend".into());
        stalled.branch = Some("equipe/t-9".into());
        stalled.execution = serde_json::from_value(serde_json::json!({
            "state": "stalled", "session": 1, "operation": "start:1", "generation": 1, "heartbeat_at": 0, "lease_expires_at": 0, "reason": "lease_expired", "head": "3f9c2a1", "dirty": 2
        }))
        .ok()
        .map(Box::new);
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: stalled.clone() });
        // The same reading and words as the app: stalled, in what waits for the person.
        assert_eq!(app.run_view(&stalled), Some(RunView::Stalled));
        assert_eq!(section_of(&stalled), Some(Section::Stalled));
        assert_eq!(run_word(RunView::Stalled), Some("Stalled"));
        assert_eq!(run_word(RunView::Active), None);
        app.pane = Pane::Board;
        app.board_selected = Some(9);
        let requeue = |how: Recovery, sent: &[Command]| matches!(sent, [Command::Requeue { ticket: 9, how: h, operation, .. }] if *h == how && operation.starts_with("recover:9:"));
        // a: resume with its member — asked back, then sent; n puts it away.
        assert!(app.on_key(key(KeyCode::Char('a')), Instant::now()).is_empty());
        assert!(matches!(app.question, Some(Question::Recover(9, RecoverHow::Resume, _))), "{:?}", app.question);
        assert!(app.flash.as_deref().is_some_and(|f| f.contains("frontend")), "{:?}", app.flash);
        assert!(requeue(Recovery::Resume, &app.on_key(key(KeyCode::Char('y')), Instant::now())));
        // r: requeue for its role.
        app.board_selected = Some(9);
        assert!(app.on_key(key(KeyCode::Char('r')), Instant::now()).is_empty());
        assert!(app.on_key(key(KeyCode::Char('n')), Instant::now()).is_empty(), "n puts it away");
        app.on_key(key(KeyCode::Char('r')), Instant::now());
        assert!(requeue(Recovery::Requeue, &app.on_key(key(KeyCode::Enter), Instant::now())));
        // o: reassign, picking from the team but the PM and its own member.
        app.board_selected = Some(9);
        app.on_key(key(KeyCode::Char('o')), Instant::now());
        assert_eq!(app.reassign_to(&stalled), ["backend"]);
        assert!(requeue(Recovery::Reassign("backend".into()), &app.on_key(key(KeyCode::Char('1')), Instant::now())));
        // One question's key is one recovery; the next question, another.
        let a = recover_command("acme", &stalled, RecoverHow::Resume, None, 7);
        assert_eq!(a, recover_command("acme", &stalled, RecoverHow::Resume, None, 7));
        assert_ne!(a, recover_command("acme", &stalled, RecoverHow::Resume, None, 8));
        assert_eq!(recover_command("acme", &stalled, RecoverHow::Reassign, None, 7), None);
    }

    #[test]
    fn work_not_on_main_merges_from_the_board() {
        let (mut app, _, _) = team();
        let mut done = ticket(3, TicketStatus::Done);
        done.branch = Some("equipe/frontend-t3".into());
        done.merged = Some(false);
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: done.clone() });
        // Ctrl-B opens the board on 나에게, where it waits under 수락했지만 아직 main에 안 합쳐짐.
        app.on_key(ctrl('b'), Instant::now());
        assert_eq!((app.pane, app.board_menu), (Pane::Board, BoardMenu::Inbox));
        assert!(app.on_key(key(KeyCode::Char('m')), Instant::now()).is_empty());
        // 1 merge and push, 2 merge only, 3 leave it.
        assert_eq!(app.on_key(key(KeyCode::Char('2')), Instant::now()), vec![Command::Merge { squad: "acme".into(), ticket: 3, push: false }]);
        // 3: left on its branch for good — the daemon is told, so it stops asking.
        app.on_key(key(KeyCode::Char('m')), Instant::now());
        assert_eq!(app.on_key(key(KeyCode::Char('3')), Instant::now()), vec![Command::KeepOnBranch { squad: "acme".into(), ticket: 3 }]);
        let kept = Ticket { off_main: Some(equipe_core::protocol::OffMain::Kept), ..done.clone() };
        assert_eq!(section_of(&kept), None, "out of 나에게");
        // Once on main there is nothing to merge.
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: Ticket { merged: Some(true), ..done } });
        app.on_key(key(KeyCode::Char('m')), Instant::now());
        assert_eq!(app.question, None);
    }

    #[test]
    fn a_ticket_waiting_on_the_person_says_what_it_needs_and_resumes() {
        let (mut app, _, _) = team();
        let mut waiting = ticket(6, TicketStatus::Waiting);
        waiting.note = Some("Waiting on you:\n- [ ] GitHub token\n- [ ] PostHog secrets".into());
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: waiting });
        let flash = app.flash.clone().unwrap();
        assert_eq!(flash, "T-6 your turn — frontend asks you 2 things · /resume T-6", "how many, not every ask run together");
        type_text(&mut app, "/resume");
        assert!(enter(&mut app).is_empty());
        assert!(app.flash.as_deref().unwrap().contains("your turn: T-6"), "{:?}", app.flash);
        // A word on what was done is optional.
        type_text(&mut app, "/resume T-6");
        assert_eq!(enter(&mut app), vec![Command::Resume { squad: "acme".into(), ticket: 6, note: String::new() }]);
        type_text(&mut app, "/resume 6 both in .env.local");
        assert_eq!(enter(&mut app), vec![Command::Resume { squad: "acme".into(), ticket: 6, note: "both in .env.local".into() }]);
        // On the board, r on it opens its card, to answer item by item.
        app.pane = Pane::Board;
        assert_eq!(app.selected_ticket().map(|t| t.id), Some(6), "it sits at the top, with what waits for the person");
        app.on_key(KeyEvent::from(KeyCode::Char('r')), Instant::now());
        assert_eq!(app.turn_form.as_ref().map(|f| (f.ticket, f.asks.len())), Some((6, 2)));
        assert!(app.composer.is_empty());
        // One that asks nothing item by item: the words box, as before.
        app.on_key(KeyEvent::from(KeyCode::Esc), Instant::now());
        let plain = ticket(7, TicketStatus::Waiting);
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: plain });
        app.board_selected = Some(7);
        app.on_key(KeyEvent::from(KeyCode::Char('r')), Instant::now());
        assert!(app.turn_form.is_none());
        assert_eq!(app.composer.text(), "/resume T-7 ");
    }

    #[test]
    fn accepted_work_is_remembered_for_the_summary() {
        let (mut app, _, _) = team();
        let mut review = ticket(6, TicketStatus::Review);
        review.branch = Some("equipe/frontend-t6".into());
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: review.clone() });
        app.on_event(Event::TicketChanged { squad: "acme".into(), ticket: Ticket { status: TicketStatus::Done, ..review } });
        assert_eq!(app.accepted, [(6, "ticket 6".to_owned(), "equipe/frontend-t6".to_owned())]);
    }

    #[test]
    fn a_member_on_a_ticket_works_in_its_worktree_then_returns_to_its_desk() {
        let (mut app, _, frontend) = team();
        app.on_event(Event::WorkStarted {
            session: frontend,
            ticket: 3,
            title: "Hero".into(),
            project: "/repo".into(),
            workspace: Some(Workspace { branch: "equipe/frontend-t3".into(), base: "abc".into(), path: "/w/3".into() }),
            of: None,
        });
        let agent = &app.agents[1];
        assert_eq!((agent.ticket, agent.state, agent.base.clone()), (Some(3), AgentState::Working, PathBuf::from("/w/3")));
        app.on_event(Event::WorkEnded { session: frontend, ticket: 3, of: None });
        assert_eq!((app.agents[1].ticket, app.agents[1].base.clone()), (None, PathBuf::from("/repo")));
    }

    fn approval(id: u64) -> Approval {
        Approval {
            id,
            session: 2,
            member: "frontend".into(),
            ticket: Some(3),
            tool: "Bash".into(),
            action: "npm install".into(),
            reason: None,
            preview: None,
            ask: None,
        }
    }

    #[test]
    fn a_request_for_permission_answers_to_y_a_and_n_unless_the_person_is_typing() {
        let (mut app, _, _) = team();
        app.on_event(Event::ApprovalRequested { squad: "acme".into(), approval: approval(7) });
        // As every need: a is yes (once), A always, n no.
        assert_eq!(
            app.on_key(key(KeyCode::Char('a')), Instant::now()),
            vec![Command::Decide { squad: "acme".into(), approval: 7, decision: Decision::Allow, words: None, said: None }]
        );
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT), Instant::now()),
            vec![Command::Decide { squad: "acme".into(), approval: 7, decision: Decision::Always, words: None, said: None }]
        );
        assert_eq!(
            app.on_key(key(KeyCode::Char('n')), Instant::now()),
            vec![Command::Decide { squad: "acme".into(), approval: 7, decision: Decision::Deny, words: None, said: None }]
        );
        // Mid-sentence, letters are letters.
        type_text(&mut app, "hey");
        assert_eq!(app.composer.text(), "hey");
        app.on_event(Event::ApprovalResolved { squad: "acme".into(), approval: 7, decision: Decision::Deny });
        assert!(app.approvals.is_empty());
    }

    #[test]
    fn modes_are_set_for_the_squad_or_one_member() {
        let (mut app, _, _) = team();
        type_text(&mut app, "/mode ask");
        assert_eq!(enter(&mut app), vec![Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Ask) }]);
        type_text(&mut app, "/mode frontend full");
        assert_eq!(
            enter(&mut app),
            vec![Command::SetMode { squad: "acme".into(), member: Some("frontend".into()), mode: Some(Mode::Full) }]
        );
        type_text(&mut app, "/mode frontend squad");
        assert_eq!(enter(&mut app), vec![Command::SetMode { squad: "acme".into(), member: Some("frontend".into()), mode: None }]);
        app.on_event(Event::ModeChanged { squad: "acme".into(), member: Some("frontend".into()), mode: Some(Mode::ReadOnly) });
        app.on_event(Event::ModeChanged { squad: "acme".into(), member: None, mode: Some(Mode::Ask) });
        assert_eq!(app.mode_of(&app.agents[1]), Mode::ReadOnly);
        assert_eq!(app.mode_of(&app.agents[0]), Mode::Ask);
    }

    #[test]
    fn a_turn_leaves_how_long_it_took_and_elapsed_reads_like_a_clock() {
        assert_eq!(elapsed(Duration::from_secs(42)), "42s");
        assert_eq!(elapsed(Duration::from_secs(65)), "1m 05s");
        assert_eq!(elapsed(Duration::from_secs(3720)), "1h 02m");
        let (mut app, id) = ready();
        app.on_event(Event::UserMessage { session: id, text: "go".into(), kept: Vec::new() });
        assert!(app.agents[0].working_since.is_some());
        app.agents[0].working_since = Some(Instant::now() - Duration::from_secs(125));
        app.on_event(Event::TurnEnded { session: id, outcome: TurnOutcome::Completed, usage: None });
        assert!(app.agents[0].working_since.is_none());
        assert!(matches!(app.agents[0].transcript.entries().last(), Some(Entry::Note { text, .. }) if text.starts_with("─ worked 2m 05s")));
    }

    #[test]
    fn whoever_needs_the_person_is_listed_first_and_tab_follows_the_list() {
        let (mut app, pm, frontend) = team();
        app.on_event(Event::UserMessage { session: frontend, text: "go".into(), kept: Vec::new() });
        assert_eq!(app.display_order(), [1, 0], "working before ready");
        app.on_event(Event::ApprovalRequested { squad: "acme".into(), approval: approval(1) });
        assert_eq!(app.display_order(), [1, 0]);
        assert!(app.asks_you(&app.agents[1]));
        assert_eq!(app.selected().unwrap().id, pm);
        app.on_key(key(KeyCode::Tab), Instant::now());
        assert_eq!(app.selected().unwrap().id, frontend, "Tab wraps round the listed order");
    }

    #[test]
    fn scrolled_up_new_lines_are_counted_and_end_jumps_back() {
        let (mut app, pm, _) = team();
        app.on_mouse(MouseEventKind::ScrollUp, Instant::now());
        app.grew(pm, 4);
        assert_eq!(app.agents[0].unseen, 4);
        app.on_key(key(KeyCode::End), Instant::now());
        assert_eq!((app.agents[0].scroll_back, app.agents[0].unseen), (0, 0));
    }

    #[test]
    fn a_wheel_notch_moves_three_lines_and_a_trackpad_gesture_one_per_event() {
        let (mut app, _, _) = team();
        let t0 = Instant::now();
        app.on_mouse(MouseEventKind::ScrollUp, t0);
        assert_eq!(app.agents[0].scroll_back, 3, "a lone notch");
        for ms in [10, 20, 30, 40] {
            app.on_mouse(MouseEventKind::ScrollUp, t0 + Duration::from_millis(ms));
        }
        assert_eq!(app.agents[0].scroll_back, 7, "a gesture follows the fingers");
        app.on_mouse(MouseEventKind::ScrollDown, t0 + Duration::from_millis(45));
        assert_eq!(app.agents[0].scroll_back, 4, "turning round is a new gesture");
    }

    #[test]
    fn scrolling_stops_at_the_ends_and_pages_are_half_a_screen() {
        let (mut app, _, _) = team();
        app.set_extent(12, 30, 0);
        app.on_key(key(KeyCode::PageUp), Instant::now());
        assert_eq!(app.agents[0].scroll_back, 12);
        for _ in 0..5 {
            app.on_key(key(KeyCode::PageUp), Instant::now());
        }
        assert_eq!(app.agents[0].scroll_back, 30, "the top is the top");
        app.on_key(key(KeyCode::PageDown), Instant::now());
        assert_eq!(app.agents[0].scroll_back, 18, "and coming back moves at once");
        app.on_key(key(KeyCode::End), Instant::now());
        app.on_key(key(KeyCode::Home), Instant::now());
        assert_eq!(app.agents[0].scroll_back, 30, "Home goes to the beginning");
    }

    #[test]
    fn ctrl_o_folds_and_unfolds_tool_runs_and_o_stays_a_letter() {
        let (mut app, _, _) = team();
        app.on_key(ctrl('o'), Instant::now());
        assert!(app.agents[0].expanded);
        app.on_key(ctrl('o'), Instant::now());
        assert!(!app.agents[0].expanded);
        type_text(&mut app, "ok");
        assert_eq!(app.composer.text(), "ok", "a message may start with o");
    }

    #[test]
    fn export_asks_for_the_conversation_as_markdown() {
        let (mut app, pm, _) = team();
        app.on_event(Event::UserMessage { session: pm, text: "plan it".into(), kept: Vec::new() });
        app.on_event(Event::TextDelta { session: pm, text: "**Done.**".into() });
        app.on_event(Event::ToolUse { session: pm, tool: "Read".into(), target: Some("a.rs".into()), label: None, background: false });
        type_text(&mut app, "/export");
        enter(&mut app);
        assert!(app.export);
        let text = transcript_markdown(&app.agents[0], "acme");
        assert!(text.starts_with("# pm · acme"), "{text}");
        assert!(text.contains("**You:** plan it") && text.contains("**Done.**") && text.contains("- read a.rs"), "{text}");
    }

    #[test]
    fn the_wheel_scrolls_the_conversation_and_mouse_can_be_released() {
        let (mut app, _, _) = team();
        let t0 = Instant::now();
        app.on_mouse(MouseEventKind::ScrollUp, t0);
        assert_eq!(app.agents[0].scroll_back, 3);
        app.grew(1, 5);
        assert_eq!(app.agents[0].scroll_back, 8, "scrolled up, it keeps its place as lines arrive");
        app.on_mouse(MouseEventKind::ScrollDown, t0 + Duration::from_secs(1));
        app.on_mouse(MouseEventKind::ScrollDown, t0 + Duration::from_secs(2));
        app.on_mouse(MouseEventKind::ScrollDown, t0 + Duration::from_secs(3));
        assert_eq!(app.agents[0].scroll_back, 0);
        type_text(&mut app, "/mouse");
        enter(&mut app);
        assert!(!app.mouse);
    }
}
