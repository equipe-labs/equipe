//! How a member's turn on a ticket ends when it doesn't end the work — and
//! what equipe does then, so that no ticket sits until its lease runs out
//! and someone finds it stalled:
//!
//! - **The engine failed the turn.** The run waits and goes again by itself,
//!   longer each time ([`BACKOFF`]: 30 seconds, 2 minutes, 10 minutes, then
//!   every 30) — never at once, never in a loop. A failure within seconds with
//!   nothing done (no tool call, no token) is a *fast failure*. When several
//!   of a squad's tickets fail fast within minutes the cause is likely one for
//!   all — a full disk, a lost sign-in, a missing tool, a quota — so the
//!   squad's breaker opens: nothing new starts and nothing is retried, the
//!   person is told once with what the engine said, and one test turn now and
//!   then looks whether the engine works again. The squad goes on by itself
//!   when it does, or as soon as the person says anything to a member.
//! - **The engine reached its plan's limit.** The turn counts as limited, not
//!   completed. The run is paused for that engine, its ticket kept exactly as
//!   it is, and goes on by itself: on the other engine when its member moves
//!   there (the switching rules in `runtime/engines.rs`), or on this one once
//!   it has room again. A limit the plan doesn't show (it has room as read)
//!   is the model's own — Claude's Opus weekly cap, Codex's top model: in
//!   `auto` the run carries on at once on the engine's lighter model, the
//!   person told in a line, and goes back to its own model at its first turn
//!   after the plan's week starts over; in `suggest` a card offers it, one
//!   tap; in `off` it waits, as before.
//! - **The gateway refused the run for the team's own improvements money.**
//!   A run the team started by itself (its operating loop) spends the weekly
//!   amount the person set; when that is used up, equipe's gateway refuses
//!   the ticket's model calls (`[equipe:auto_cap resets=…]`). That is not a
//!   failure to retry: the run sleeps until the week's amount starts over —
//!   no retries and no wakes before then — and goes on by itself after, or as
//!   soon as the person says anything to a member (they may have added to the
//!   week). One improvement that reached the most it may spend on its own
//!   (`[equipe:auto_run_cap]`) is handed to the PM, as a run stopped for what
//!   it cost is (team-ch66, 2026-11-29..30: T-13 failed 30 times in a row on
//!   the weekly amount and woke the machine every 30 minutes).
//! - **The turn ended with no end to the work** — no hand-in, wait, question,
//!   hand-back or design QA verdict, nothing waiting on the person. equipe
//!   resumes the same conversation once with a short reminder of the ways to
//!   finish (cheap: its context is cached). Ended again the same way, the
//!   ticket goes to the PM with the member's last words as the reason.
//!
//! A turn the person stopped is left as it was: the lease stays the last net.
//! A turn that ended while a card it raised waits for the person (an
//! `ask_person`, a sign-in) holds its ticket until they answer; their answer
//! goes to the member as a turn of its own when the turn that asked is over
//! (Codex gives a call up after its timeout). And a run whose lease ran out
//! with nothing holding it comes back once by itself when its member is free.
//! Each of these endings is counted in the squad's journal
//! ([`turn_ending`]), so a change that brings them back shows.

use std::collections::HashSet;

use equipe_protocol::engines::Switching;
use equipe_protocol::{PauseWhy, RunPause};

use super::*;

/// The codes the squad's journal counts turn endings under.
pub mod turn_ending {
    /// A turn on a ticket ended with no end to the work.
    pub const NO_END: &str = "no_end";
    /// …and equipe resumed it once with the ways to finish.
    pub const NUDGED: &str = "nudged";
    /// …and, ended again so, equipe handed the ticket to the PM.
    pub const TO_PM: &str = "handed_to_pm";
    /// The member handed its ticket back itself (`hand_back`).
    pub const HANDED_BACK: &str = "handed_back";
    /// The engine failed the turn after it had begun.
    pub const FAILED: &str = "failed";
    /// The engine failed the turn within seconds, with nothing done.
    pub const FAILED_FAST: &str = "failed_fast";
    /// The engine reached its plan's limit: the run paused for it.
    pub const LIMITED: &str = "limited";
    /// Several fast failures at once: the squad's starts paused.
    pub const SQUAD_PAUSED: &str = "squad_paused";
    /// The turn's answer was in but its engine didn't end the turn (a
    /// command left running in the background held it): ended as completed.
    pub const ENDED_QUIET: &str = "ended_quiet";
    /// Nothing came from the turn for [`super::SILENT_AFTER`] with nothing of
    /// its own running: equipe stopped it (and reminded it how to finish).
    pub const WENT_SILENT: &str = "went_silent";
}

/// A turn that says nothing this long — no word from its engine, no command
/// of its own running, nothing asked of the person — went silent: it is
/// stopped, and a run on a ticket reminded once how to finish.
pub(super) const SILENT_AFTER: std::time::Duration = std::time::Duration::from_secs(45 * 60);

/// The context window a conversation that overflowed is taken to have had,
/// when its engine never said (Claude's standard window).
pub(super) const OVERFLOW_WINDOW: u64 = 200_000;

/// A failure within this many seconds, with nothing done, is a fast one.
pub(super) const FAST_SECS: u64 = 20;
/// How long a run waits before going again after its engine failed, by the
/// failures in a row; the last one repeats.
pub(super) const BACKOFF: [u64; 4] = [30, 2 * 60, 10 * 60, 30 * 60];
/// This many of a squad's tickets failing fast within [`BREAKER_WINDOW`]
/// seconds open its breaker.
pub(super) const BREAKER_TICKETS: usize = 3;
pub(super) const BREAKER_WINDOW: u64 = 5 * 60;
/// The first test turn of an open breaker comes this long after it opened;
/// each that fails doubles the wait, up to [`PROBE_MOST`].
pub(super) const PROBE_FIRST: u64 = 2 * 60;
pub(super) const PROBE_MOST: u64 = 30 * 60;
/// A limit with no known reset is looked at again this long after.
pub(super) const LIMIT_RECHECK: u64 = 30 * 60;
/// The improvements money refused with no reset in its words is tried again this long after.
pub(super) const ALLOWANCE_RECHECK: u64 = 24 * 3600;
/// After this many failures in a row on one ticket, the person is told (once).
pub(super) const TELL_AFTER: u32 = 3;
/// A limit message an engine ends its turn on is a short line: no longer.
const LIMIT_LINE: usize = 160;
/// What a turn said that is kept to read it: its last characters.
const TEXT_KEPT: usize = 2_000;
/// The member's last words handed to the PM, at most.
const LAST_WORDS: usize = 600;

/// What a session's turn running now has done and said, as its events
/// told it: what equipe weighs when the turn ends.
#[derive(Default)]
pub(super) struct TurnWatch {
    tools: u32,
    error: Option<(String, Option<String>)>,
    text: String,
    /// What the turn was asked — kept to ask it again when its engine
    /// failed before it did anything.
    pub(super) prompt: Option<String>,
    /// The person (or equipe) stopped it.
    pub(super) stopped: bool,
    /// equipe stopped it because it went silent ([`SILENT_AFTER`]).
    pub(super) silent: bool,
    /// How it ended, until the turn's end is acted on.
    pub(super) ended: Option<Ending>,
}

impl TurnWatch {
    /// A turn starts on `prompt`: nothing of the one before carries over.
    pub(super) fn begin(&mut self, prompt: &str) {
        *self = TurnWatch { prompt: Some(prompt.to_owned()), ..TurnWatch::default() };
    }
}

/// How a turn ended.
pub(super) struct Ending {
    pub(super) outcome: TurnOutcome,
    secs: u64,
    tools: u32,
    tokens: u64,
    error: Option<(String, Option<String>)>,
    text: String,
    prompt: Option<String>,
    /// Its engine said it reached its plan's limit.
    pub(super) limit: bool,
    /// equipe stopped it because it went silent ([`SILENT_AFTER`]).
    silent: bool,
}

impl Ending {
    /// Nothing done: no tool call, no token.
    fn did_nothing(&self) -> bool {
        self.tools == 0 && self.tokens == 0
    }

    /// Failed within seconds with nothing done: the engine never got going.
    pub(super) fn fast(&self) -> bool {
        self.outcome == TurnOutcome::Failed && self.secs <= FAST_SECS && self.did_nothing()
    }

    /// What the engine said, in a line, anything like a key blanked.
    fn cause(&self) -> String {
        match &self.error {
            Some((message, _)) if !message.trim().is_empty() => crate::signals::one_line(message),
            _ => "the engine stopped without saying why".to_owned(),
        }
    }

    /// The end of what it said: its last paragraph.
    fn last_words(&self) -> Option<String> {
        let text = self.text.trim();
        let last = text.rsplit("\n\n").find(|p| !p.trim().is_empty())?.trim();
        Some(clip_chars(last, LAST_WORDS))
    }
}

/// What a run holds about how its turns end, beside its work.
#[derive(Default)]
pub(super) struct RunEnd {
    /// Paused by equipe, to go on by itself.
    pub(super) parked: Option<Park>,
    /// Resumed once already with the ways to finish.
    pub(super) nudged: bool,
    /// Its last turn the person stopped: left as it was, never brought back
    /// by equipe on its own when its lease runs out.
    pub(super) stopped: bool,
    /// Set by `hand_back` (or by equipe): the ticket goes back when the turn ends.
    pub(super) handed_back: Option<HandBack>,
    /// Its browser is in the person's hands, or a sign-in was asked of them,
    /// this turn: its end waits on them — for [`WITH_PERSON_GRACE`].
    pub(super) with_person: Option<WithPerson>,
    /// What it last wrote on its ticket's record.
    pub(super) last_comment: Option<String>,
    /// On a lighter model since its own reached its limit: the model it goes
    /// back to, and from when (unix seconds) — at a turn's start, never mid-turn.
    pub(super) lighter: Option<(String, u64)>,
}

/// What a run put in the person's hands, and since when it waits on them.
#[derive(Debug, Clone)]
pub(super) struct WithPerson {
    /// When it was asked, or the turn that asked ended (unix seconds): the
    /// wait starts when the turn stops working.
    pub(super) since: u64,
    /// What for, in the member's words: the hand-off's why, and its site.
    pub(super) what: String,
}

/// How long a run whose turn ended waiting on the person (its browser handed
/// to them, a sign-in asked) holds its ticket for them. Past it, the run stalls
/// as `waited_on_person`, in the person's Needs-you with what it waited for, to
/// do and resume; a pending approval card holds it for as long as it is open.
pub(super) const WITH_PERSON_GRACE: u64 = 30 * 60;

/// A run paused by equipe.
pub(super) struct Park {
    why: ParkWhy,
    /// When it was paused.
    at: u64,
    /// When it goes on by itself, if it does on a clock.
    due: Option<u64>,
    /// What it is asked when it goes on.
    prompt: String,
}

/// What a run that went lighter mid-ticket is asked to go on with.
fn lighter_carry_on(ticket: TicketId, model: &str, lighter: &str) -> String {
    let (model, lighter) = (super::engines::model_word(model), super::engines::model_word(lighter));
    format!(
        "[equipe] {model} reached its own usage limit during your last turn on T-{ticket}; you carry on on {lighter} until it resets. \
Carry on where you left off — look at what is already done in your worktree first, and don't redo it."
    )
}

/// Whether a turn's end is the engine's limit: it said so, or the engine is out
/// as last read — however the turn failed, except by its sign-in.
fn limit_ending(said: bool, signed_out: bool, engine_out: bool) -> bool {
    said || (engine_out && !signed_out)
}

enum ParkWhy {
    Failed { attempt: u32, cause: String },
    Limit { engine: Engine },
    SignIn { engine: Engine },
    /// The team's own improvements money for the week is used up: it sleeps until it starts over.
    Allowance { cause: String },
}

/// How equipe's gateway refused a run's model calls for the team's own
/// improvements money (platform gateway.js `pauseMessage`, tag
/// `[equipe:<pause> resets=<unix> cap=<usd>]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Improvements {
    /// The week's amount is used up (`auto_cap`): until it starts over, if said (unix seconds).
    WeekUsed { resets: Option<u64> },
    /// This one improvement reached the most one may spend (`auto_run_cap`).
    RunUsed,
}

/// Whether what an engine said is the gateway refusing the run for the
/// team's own improvements money, and how.
pub(super) fn improvements_refused(text: &str) -> Option<Improvements> {
    let tag = |name: &str| text.find(&format!("[equipe:{name}")).map(|at| &text[at + name.len() + 8..]).filter(|rest| rest.starts_with([' ', ']']));
    if tag("auto_run_cap").is_some() {
        return Some(Improvements::RunUsed);
    }
    let rest = tag("auto_cap")?;
    let inside = &rest[..rest.find(']').unwrap_or(rest.len())];
    let resets = inside.split_whitespace().find_map(|w| w.strip_prefix("resets=")).and_then(|n| n.parse::<u64>().ok()).filter(|n| *n > 0);
    Some(Improvements::WeekUsed { resets })
}

/// A ticket handed back: why, and what goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HandBack {
    pub(super) reason: Reason,
    /// The tickets it waits on, or duplicates.
    pub(super) tickets: Vec<TicketId>,
    /// Who should take it instead, as the member suggests.
    pub(super) suggest: Option<String>,
    pub(super) note: String,
    /// What it waits on that doesn't exist yet (`crate::blocked_on`).
    pub(super) blocked_on: Option<crate::blocked_on::BlockedOn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    /// It can't go on until other tickets are done.
    WaitingOn,
    /// Another ticket does the same, or did it already.
    Duplicate,
    /// Another role's work.
    NotMyRole,
    /// It can't be done as asked.
    Cannot,
    /// equipe's: its turns kept ending with no end to the work.
    NoEnd,
    /// equipe's: its turns cost more than the squad allows a ticket, or kept
    /// repeating without a new commit (`crate::spend`); the PM decides.
    Budget,
    /// `pass_baton`: another member (`suggest`) carries it on, on the same
    /// ticket, branch and worktree (`runtime::flow`).
    Baton,
    /// Work another role or project must do first doesn't exist yet
    /// (`blocked_on`): equipe makes or finds that ticket, and this one waits
    /// on it (`runtime::blocked_on`).
    BlockedOn,
    /// equipe's: passed on again with notes saying something it needs is
    /// missing — not passed on; the PM gets one card (`crate::blocked_on`).
    Relay,
}

impl Reason {
    /// As `hand_back`'s `reason` names it.
    pub(super) fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "waiting_on" => Some(Reason::WaitingOn),
            "duplicate" => Some(Reason::Duplicate),
            "not_my_role" => Some(Reason::NotMyRole),
            "cannot" => Some(Reason::Cannot),
            "blocked_on" => Some(Reason::BlockedOn),
            _ => None,
        }
    }

    /// In the PM's words.
    pub(super) fn said(self) -> &'static str {
        match self {
            Reason::WaitingOn => "waiting on other tickets",
            Reason::Duplicate => "a duplicate",
            Reason::NotMyRole => "not its role's work",
            Reason::Cannot => "can't be done as asked",
            Reason::NoEnd => "its turns kept ending without a hand-in",
            Reason::Budget => "stopped by equipe: it cost too much for what moved",
            Reason::Baton => "passed on",
            Reason::BlockedOn => "blocked on work that doesn't exist yet",
            Reason::Relay => "passed on again on the same missing piece",
        }
    }
}

/// Squad-wide: how failing engines stand.
#[derive(Default)]
pub(super) struct TurnEnds {
    /// Failures in a row, per squad and ticket.
    failures: HashMap<(String, TicketId), u32>,
    /// Each squad's recent fast failures: when, on which ticket, why.
    fast: HashMap<String, Vec<(u64, TicketId, String)>>,
    breakers: HashMap<String, Breaker>,
    /// Runs asleep on the week's improvements money the PM was told of, and until when.
    told_allowance: HashMap<(String, TicketId), u64>,
    /// Tickets whose repeated failures the person was told of.
    told: HashSet<(String, TicketId)>,
    /// Engines out of their limit the person was told of, per squad: until when.
    told_limit: HashMap<(String, Engine), u64>,
    /// What a conversation without a ticket was asked while its engine was out
    /// of its limit: kept, not sent to fail again, and started when the engine
    /// has room or its member moved.
    pub(super) desk_held: HashMap<SessionId, Vec<String>>,
}

impl TurnEnds {
    /// Whether `squad`'s starts are paused: its breaker is open.
    pub(super) fn paused(&self, squad: &str) -> bool {
        self.breakers.contains_key(squad)
    }

    /// `squad`'s open breaker, for the status: what the engine said, and when it opened.
    pub(super) fn breaker(&self, squad: &str) -> Option<crate::status::Breaker> {
        self.breakers.get(squad).map(|b| crate::status::Breaker { cause: b.cause.clone(), since: b.since })
    }
}

struct Breaker {
    cause: String,
    /// When it opened (unix seconds).
    since: u64,
    probe_at: u64,
    gap: u64,
    /// The run whose turn is the test now.
    probing: Option<SessionId>,
}

/// How long to wait after `attempt` failures in a row.
pub(super) fn backoff(attempt: u32) -> u64 {
    BACKOFF[(attempt.max(1) as usize - 1).min(BACKOFF.len() - 1)]
}

/// Whether what an engine said means its plan's limit is reached: Codex's
/// "You've hit your usage limit", Claude Code's "Claude AI usage limit
/// reached" or "You've hit your limit · resets …".
pub(super) fn says_limit(text: &str) -> bool {
    let lower = text.to_lowercase().replace('’', "'");
    [
        "usage limit reached",
        "hit your usage limit",
        "hit your limit",
        "usage_limit_reached",
        "usagelimitexceeded",
        "weekly limit reached",
        "5-hour limit reached",
        "out of extra usage",
        "rate_limit_exceeded",
        "insufficient_quota",
    ]
    .iter()
    .any(|w| lower.contains(w))
}

/// Whether what an engine said means the conversation it was asked to go on
/// with is gone (Claude Code: "No conversation found with session ID: …").
pub(super) fn lost_conversation(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("no conversation found") || lower.contains("conversation not found")
}

/// Whether what an engine said means the conversation outgrew its model's
/// context window (Claude Code: "Prompt is too long"; the API's
/// `prompt_too_long`; OpenAI's `context_length_exceeded`). Like a lost
/// conversation it is equipe's to recover: the turn is asked again at once in
/// a fresh conversation opened with the end of the last, and the person never
/// reads the engine's line (inhwadoen, 2026-11-28: the PM's conversation grew
/// to 195k tokens and "Prompt is too long" showed in the team chat).
pub(super) fn context_overflow(text: &str) -> bool {
    let lower = text.to_lowercase();
    ["prompt is too long", "prompt_too_long", "context_length_exceeded", "maximum context length", "input is too long", "exceeds the context window", "context window exceeded"]
        .iter()
        .any(|w| lower.contains(w))
}

/// Whether a turn's failure is a conversation equipe starts afresh rather than retries as it was.
pub(super) fn needs_fresh_conversation(text: &str) -> bool {
    lost_conversation(text) || context_overflow(text)
}

fn clip_chars(text: &str, most: usize) -> String {
    if text.chars().count() <= most {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(most).collect();
    cut.push('…');
    cut
}

impl Runtime {
    /// Follow a session's turn through its events: what it did and said,
    /// and how it ended. Whether a turn that just ended reached its
    /// engine's limit — the turn is kept as limited, not completed.
    pub(super) fn watch_turn(&mut self, event: &Event) -> bool {
        let Some(id) = event.session() else { return false };
        let Some(session) = self.sessions.get_mut(&id) else { return false };
        let watch = &mut session.watch;
        match event {
            Event::ToolUse { .. } => watch.tools += 1,
            Event::TextDelta { text, .. } => {
                watch.text.push_str(text);
                if watch.text.len() > TEXT_KEPT * 2 {
                    let mut cut = watch.text.len() - TEXT_KEPT;
                    while !watch.text.is_char_boundary(cut) {
                        cut += 1;
                    }
                    watch.text.drain(..cut);
                }
            }
            Event::Error { message, next, .. } if session.turn.is_some() => watch.error = Some((message.clone(), next.clone())),
            Event::TurnEnded { outcome, usage, .. } => {
                let outcome = if watch.stopped { TurnOutcome::Interrupted } else { *outcome };
                let error = watch.error.take();
                let text = std::mem::take(&mut watch.text);
                // The engine's own words on its limit: its error, or a short
                // last line it ended on (Claude Code's limit message).
                let short_end = text.trim().rsplit("\n\n").next().is_some_and(|last| last.chars().count() <= LIMIT_LINE && says_limit(last));
                let limit = outcome != TurnOutcome::Interrupted && (error.as_ref().is_some_and(|(m, _)| says_limit(m)) || short_end);
                let ending = Ending {
                    outcome,
                    secs: session.turn_began.map_or(0, |began| now_secs().saturating_sub(began)),
                    tools: std::mem::take(&mut watch.tools),
                    tokens: usage.as_ref().map_or(0, Usage::total),
                    error,
                    text,
                    prompt: watch.prompt.clone(),
                    limit,
                    silent: watch.silent,
                };
                watch.ended = Some(ending);
                return limit;
            }
            _ => {}
        }
        false
    }

    /// Count a turn ending in `squad`'s journal, and in the daemon's log.
    fn count_ending(&mut self, squad: &str, kind: &str, ticket: Option<TicketId>, member: &str) {
        crate::daemon_log!("equipe: {squad}: turn ending {kind}{} ({member})", ticket.map(|t| format!(" on T-{t}")).unwrap_or_default());
        if let Some(journal) = self.journal(squad) {
            let _ = journal.count_turn_ending(kind, ticket, member);
        }
    }

    /// A turn of run `id` ended well (it didn't fail, and its engine had
    /// room): its ticket's failures in a row are over, and a test turn of
    /// its squad's breaker passed. A PM told the ticket kept failing hears
    /// it is over, so it never tells the person of a failure that has
    /// passed (credits that ran out and came back, a provider down a while).
    pub(super) fn ended_well(&mut self, id: SessionId) {
        let Some(s) = self.sessions.get(&id) else { return };
        let (Some(squad), Some(ticket)) = (s.squad.clone(), s.work.as_ref().map(|w| w.ticket)) else { return };
        let name = s.name().unwrap_or_default().to_owned();
        self.turn_ends.failures.remove(&(squad.clone(), ticket));
        if self.turn_ends.told.remove(&(squad.clone(), ticket)) {
            self.brief_pm(
                &squad,
                format!(
                    "T-{ticket}: {name}'s engine works again — its last turn ended well. The failure you were told about is over: \
don't tell the person this work is failing or stopped for it."
                ),
                None,
            );
        }
        if self.turn_ends.breakers.get(&squad).is_some_and(|b| b.probing == Some(id)) {
            self.close_breaker(&squad);
        }
    }

    /// After a turn: when it ended other than as it should on a ticket — the
    /// engine failed or ran out, or the work has no end — pause the run to go
    /// on by itself, remind it how to finish, or hand its ticket to the PM.
    /// Whether it did any of that (what waits for the run then waits too).
    pub(super) fn unfinished_turn(&mut self, id: SessionId, ending: Option<Ending>) -> bool {
        let Some(ending) = ending else { return false };
        let Some(s) = self.sessions.get(&id) else { return false };
        // A conversation off any ticket (the person's with the PM, a member's
        // own) whose engine can't resume it — gone, or one kept from another
        // engine before a move: asked again at once in a fresh one, opened
        // with the end of the last, instead of failing every message after.
        if s.work.is_none()
            // Only a conversation it was asked to resume: a fresh one can't be lost again.
            && s.claude_session.is_some()
            && ending.outcome == TurnOutcome::Failed
            && ending.error.as_ref().is_some_and(|(m, _)| needs_fresh_conversation(m))
            && let Some(prompt) = ending.prompt.clone()
        {
            let overflow = ending.error.as_ref().is_some_and(|(m, _)| context_overflow(m));
            if let Some(s) = self.sessions.get_mut(&id) {
                s.refresh = Some(true);
                // Outgrown: the hand-off says so, whatever equipe last read of its size.
                if overflow {
                    let window = s.desk_context.map_or(OVERFLOW_WINDOW, |(_, w)| w.max(1));
                    s.desk_context = Some((window, window));
                }
            }
            if overflow
                && let Some(squad) = self.sessions.get(&id).and_then(|s| s.squad.clone())
            {
                crate::daemon_log!("equipe: {squad}: session {id}'s conversation outgrew its context; asked again in a fresh one");
            }
            self.start_turn(id, prompt);
            return true;
        }
        let Some(work) = s.work.as_ref().filter(|w| !w.preparing) else {
            self.model_refused_turns.remove(&id);
            return false;
        };
        let (Some(squad), Some(name)) = (s.squad.clone(), s.name().map(str::to_owned)) else { return false };
        // Stopped by the person, it is left as it was; stopped by equipe for
        // going silent, it has no end to its work, and is carried on below.
        if ending.outcome == TurnOutcome::Interrupted && !ending.silent {
            if let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()) {
                work.end.stopped = true;
            }
            // A test turn stopped tells nothing: the next one comes later.
            self.probe_over(&squad, id);
            return false;
        }
        let (ticket, engine) = (work.ticket, s.engine);
        let failed = ending.outcome == TurnOutcome::Failed;
        // An engine out of its limit fails every turn: that is the limit, not a
        // failure to retry — unless the failure is its sign-in.
        let signed_out = failed && ending.error.as_ref().is_some_and(|(_, next)| crate::engine_auth::lost_by(next.as_deref()).is_some());
        // A model the account refused isn't the engine's limit either: another
        // model does the turn when it goes on.
        let refused = self.model_refused_turns.remove(&id) && failed;
        // The team's own improvements money, refused by the gateway: never a failure to retry.
        let said_api_error = ending.last_words().filter(|w| w.contains("API Error"));
        let improvements = ending.error.as_ref().filter(|_| failed).and_then(|(m, _)| improvements_refused(m)).or_else(|| said_api_error.as_deref().and_then(improvements_refused));
        if let Some(how) = improvements.filter(|_| !signed_out) {
            self.improvements_used(id, &squad, &name, ticket, how, &ending);
            return true;
        }
        let out = self.engine_out(&squad, engine).is_some();
        if limit_ending(ending.limit && !refused, signed_out || refused, out) {
            self.park_for_limit(id, &squad, &name, ticket, engine, &ending);
            return true;
        }
        if failed {
            if let Some(engine) = ending.error.as_ref().and_then(|(_, next)| crate::engine_auth::lost_by(next.as_deref())) {
                // Its sign-in: carried on by `engine_auth` once it works again.
                self.park(id, Park { why: ParkWhy::SignIn { engine }, at: now_secs(), due: None, prompt: String::new() });
                return true;
            }
            self.park_after_failure(id, &squad, &name, ticket, &ending);
            return true;
        }
        // No end to the work. Only a member with the board's tools can end
        // it; without them it says so in words, and the person accepts.
        let Some(s) = self.sessions.get(&id) else { return false };
        let board_tools = has_tools(s) && self.config.equipe_binary.is_some();
        let waits_on_person = self.run_waits_on_person(id, s, now_secs());
        // What the person said meanwhile goes to it first: that is its next turn.
        let said_meanwhile = !s.queued.is_empty() || !s.steering.is_empty();
        if !board_tools || waits_on_person || said_meanwhile {
            return false;
        }
        let nudged = s.work.as_ref().is_some_and(|w| w.end.nudged);
        let last = s.work.as_ref().and_then(|w| w.end.last_comment.clone()).or_else(|| ending.last_words()).unwrap_or_else(|| "(it said nothing)".to_owned());
        // equipe would carry it on by itself from here: not when it cost too
        // much already — no more turns on it, and the PM decides (`guards`).
        if self.budget_stop(id, &squad, &name, ticket) {
            return true;
        }
        // All work paused by the person: the run is left as it is, carried on when they say go.
        if self.pause_holding(&squad, ticket).is_some() {
            crate::daemon_log!("equipe: {squad}: T-{ticket}'s run waits: all work is paused until the person says go");
            return false;
        }
        self.count_ending(&squad, if ending.silent { turn_ending::WENT_SILENT } else { turn_ending::NO_END }, Some(ticket), &name);
        if !nudged {
            self.nudge(id, &squad, &name, ticket, ending.silent);
            return true;
        }
        if let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()) {
            work.end.handed_back = Some(HandBack { reason: Reason::NoEnd, tickets: Vec::new(), suggest: None, note: last, blocked_on: None });
        }
        self.end_work(id, WorkEnd::HandedBack);
        true
    }

    /// A turn's provider ended it, settled: its answer was in but its engine
    /// kept running ([`Activity::Settled`]). It ends as completed, as usual;
    /// counted, so the hourly watch sees how often engines hang on.
    pub(super) fn turn_settled(&mut self, id: SessionId, why: &str) {
        let Some(s) = self.sessions.get(&id) else { return };
        let (squad, name, ticket) = (s.squad.clone(), s.name().unwrap_or("agent").to_owned(), s.work.as_ref().map(|w| w.ticket));
        let at = ticket.map(|t| format!(" on T-{t}")).unwrap_or_default();
        match squad {
            Some(squad) => {
                crate::daemon_log!("equipe: {squad}: {name}'s turn{at} ended here, completed: {why}");
                self.count_ending(&squad, turn_ending::ENDED_QUIET, ticket, &name);
            }
            None => crate::daemon_log!("equipe: {name}'s turn ended here, completed: {why}"),
        }
    }

    /// Whether run `id`'s ticket work is over by the workflow's account — handed
    /// in, waiting, handed back, or a question to the person left open — so its
    /// turn is only winding down.
    fn work_is_over(&mut self, id: SessionId) -> bool {
        let Some(work) = self.sessions.get(&id).and_then(|s| s.work.as_ref()) else { return false };
        if work.handed_in.is_some() || work.waiting.is_some() || work.end.handed_back.is_some() {
            return true;
        }
        self.asked_waiting_note(id).is_some()
    }

    /// Tell the turn running on session `id` that its work is over, once it is:
    /// its engine isn't kept running then for commands left in the background.
    pub(super) fn tell_work_over(&mut self, id: SessionId) {
        let Some(over) = self.sessions.get(&id).and_then(|s| s.work_over.clone()) else { return };
        if !over.load(std::sync::atomic::Ordering::Relaxed) && self.work_is_over(id) {
            over.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// A hand-in that reached run `id` after its last turn's end was already
    /// handled (a call that came in late, or one made outside any turn): no
    /// turn end is coming to take it, so it is taken now, as that turn's end
    /// would have. Left alone, the ticket would sit in progress with its
    /// hand-in unread until its lease ran out. A wait or a question stays as
    /// it is: it is the person's to answer, and a move carries it on.
    pub(super) async fn take_late_hand_in(&mut self, id: SessionId) {
        let Some(s) = self.sessions.get(&id) else { return };
        // A turn still on its way (or its end not yet handled) takes it itself.
        // A baton passed late is taken the same way: the next holder shouldn't wait for a turn end.
        let over = s.work.as_ref().is_some_and(|w| w.handed_in.is_some() || w.end.handed_back.as_ref().is_some_and(|h| h.reason == Reason::Baton));
        if s.turn.is_some() || s.last_turn.is_none() || !over {
            return;
        }
        Box::pin(self.after_turn(id)).await;
    }

    /// The minute's look at turns running: each one's work told if it is over,
    /// and each that went silent ([`SILENT_AFTER`]) stopped — on a ticket, carried
    /// on with a reminder of how to finish ([`Self::unfinished_turn`]).
    pub(super) async fn look_at_turns(&mut self, now: std::time::Instant) {
        let running: Vec<SessionId> = self.sessions.iter().filter(|(_, s)| s.turn.as_ref().is_some_and(|t| !t.is_finished())).map(|(&id, _)| id).collect();
        for &id in &running {
            self.tell_work_over(id);
        }
        let silent: Vec<SessionId> = running
            .into_iter()
            .filter(|&id| {
                self.engine_quiet_for(id, now).is_some_and(|quiet| quiet >= SILENT_AFTER)
                    && !self.command_running(id)
                    && !self.pending.values().any(|p| p.approval.session == id)
                    && self.sessions.get(&id).is_some_and(|s| s.compacting.is_none())
            })
            .collect();
        for id in silent {
            self.went_silent(id).await;
        }
    }

    /// Session `id`'s turn went silent: ended, its end acted on as one with
    /// no end to the work. Its provider ends it, keeping its conversation;
    /// one that can't, or that is still running a minute on, is stopped.
    async fn went_silent(&mut self, id: SessionId) {
        let Some(s) = self.sessions.get_mut(&id) else { return };
        if !s.watch.silent {
            s.watch.silent = true;
            let (squad, name) = (s.squad.clone().unwrap_or_default(), s.name().unwrap_or("agent").to_owned());
            let at = s.work.as_ref().map(|w| format!(" on T-{}", w.ticket)).unwrap_or_default();
            let off_ticket = s.work.is_none();
            crate::daemon_log!("equipe: {squad}: {name}'s turn{at} went silent ({} minutes, nothing of its own running): ended", SILENT_AFTER.as_secs() / 60);
            // Off a ticket there is nothing to carry on: only counted.
            if off_ticket && !squad.is_empty() {
                self.count_ending(&squad, turn_ending::WENT_SILENT, None, &name);
            }
        }
        if let Some(s) = self.sessions.get_mut(&id)
            && let Some(wind) = s.wind_down.take()
            && wind.send(()).is_ok()
        {
            return;
        }
        if self.stop_turn(id) {
            self.after_turn(id).await;
        }
    }

    /// Resume run `id`'s conversation once with the ways to finish its
    /// ticket — after a turn that went silent ([`SILENT_AFTER`]), saying so.
    pub(super) fn nudge(&mut self, id: SessionId, squad: &str, name: &str, ticket: TicketId, silent: bool) {
        self.count_ending(squad, turn_ending::NUDGED, Some(ticket), name);
        let designer = self.sessions.get(&id).and_then(|s| s.member.as_ref()).is_some_and(|m| m.role == design_qa::DESIGNER);
        let qa = if designer { "\n- a design QA ticket checked: `design_qa` with your verdict;" } else { "" };
        let opening = if silent {
            format!(
                "[equipe] Your turn on T-{ticket} went silent: nothing came from it for {} minutes and nothing of yours was \
running, so equipe stopped it. A command you left running in the background may have stopped with it — look at where \
things stand first, and run what you still need again, waiting for it within the turn.",
                SILENT_AFTER.as_secs() / 60
            )
        } else {
            format!("[equipe] Your turn on T-{ticket} ended without ending the work, so the ticket would sit unfinished.")
        };
        let prompt = format!(
            "{opening} Every turn on \
a ticket ends in exactly one of these ways:\n- done: `submit_for_review` with a short summary;\n- you need the person: \
`block_on_person` with what they must do (or `ask_decision`, then end your turn, when only their answer is missing);\n- you \
shouldn't or can't do it: `hand_back` — `waiting_on` the tickets it waits for (named in `tickets`), `duplicate`, \
`not_my_role` (with `suggest`), or `cannot` — with a note;{qa}\n- otherwise, keep working on it now, in this turn.\nA command \
you started in the background doesn't wake you once your turn has ended: wait for it within the turn. Don't repeat work \
already done — look at where you are, then end the turn in one of the ways above."
        );
        let text = if silent { say!(self, "notice.went_silent", id = ticket) } else { say!(self, "notice.nudged", id = ticket) };
        self.publish(Event::Notice { undo: None, session: id, text });
        self.start_turn(id, prompt);
        if let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()) {
            work.end.nudged = true;
        }
    }

    /// Run `id`'s engine failed its turn: it goes again after a wait, longer
    /// each failure in a row; a fast one counts toward its squad's breaker.
    fn park_after_failure(&mut self, id: SessionId, squad: &str, name: &str, ticket: TicketId, ending: &Ending) {
        // Its conversation can't be resumed (gone, or one from another engine
        // after a move): the next try starts a fresh one at once. That is
        // equipe's own bookkeeping, not an engine failing, so it never counts
        // toward the squad's breaker nor waits out a backoff.
        let lost = ending.error.as_ref().is_some_and(|(m, _)| needs_fresh_conversation(m));
        let fast = ending.fast() && !lost;
        let cause = ending.cause();
        let key = (squad.to_owned(), ticket);
        let attempt = {
            let n = self.turn_ends.failures.entry(key.clone()).or_default();
            *n += 1;
            *n
        };
        self.count_ending(squad, if fast { turn_ending::FAILED_FAST } else { turn_ending::FAILED }, Some(ticket), name);
        let now = now_secs();
        let fresh = lost.then(|| self.fresh_conversation(id, squad, ticket)).flatten();
        let started_fresh = fresh.is_some();
        let prompt = match (fresh, ending.prompt.as_deref().filter(|_| ending.did_nothing())) {
            (Some(fresh), _) => fresh,
            (None, Some(asked)) => format!("{asked}\n\n[equipe: your engine failed this turn before it began ({cause}); this is try {}. Go on as asked above.]", attempt + 1),
            (None, None) => format!(
                "[equipe] Your last turn on T-{ticket} stopped when your engine failed ({cause}). Carry on where you left off — \
look at what is already done in your worktree first, and don't redo it."
            ),
        };
        let due = if started_fresh { now } else { now + backoff(attempt) };
        self.park(id, Park { why: ParkWhy::Failed { attempt, cause: cause.clone() }, at: now, due: Some(due), prompt });
        if fast {
            let recent = self.turn_ends.fast.entry(squad.to_owned()).or_default();
            recent.retain(|(at, _, _)| now.saturating_sub(*at) <= BREAKER_WINDOW);
            recent.retain(|(_, t, _)| *t != ticket);
            recent.push((now, ticket, cause.clone()));
            if recent.len() >= BREAKER_TICKETS && !self.turn_ends.paused(squad) {
                self.open_breaker(squad, &cause);
            }
        }
        // A probe that failed again: the breaker waits longer for the next.
        let probe = self.turn_ends.breakers.get_mut(squad).filter(|b| b.probing == Some(id));
        if let Some(b) = probe {
            b.probing = None;
            b.gap = (b.gap * 2).min(PROBE_MOST);
            b.probe_at = now + b.gap;
            let at = b.probe_at;
            self.wake_at(at);
        }
        if attempt >= TELL_AFTER && !self.turn_ends.paused(squad) && self.turn_ends.told.insert(key) {
            let title = self.find_ticket(squad, ticket).map(|t| t.title).unwrap_or_default();
            let shown = say!(self, "news.ticket_failing", id = ticket, cause = cause, title = title);
            let line = format!(
                "T-{ticket}: {name}'s engine failed {attempt} turns in a row ({cause}). equipe keeps trying on its own, waiting longer \
each time; nothing to requeue. If the cause is something the person can fix, tell them."
            );
            self.brief_pm(squad, line, Some(shown));
        }
    }

    /// Run `id`'s engine can't resume the ticket's conversation (it is gone
    /// from where the engine keeps them): it is forgotten, and the next turn
    /// starts a fresh one with the ticket's brief. What that turn is asked.
    fn fresh_conversation(&mut self, id: SessionId, squad: &str, ticket: TicketId) -> Option<String> {
        let found = self.find_ticket(squad, ticket)?;
        let language = self.journals.get(squad).and_then(Journal::language);
        let s = self.sessions.get_mut(&id)?;
        let board_tools = has_tools(s) && self.config.equipe_binary.is_some();
        let work = s.work.as_mut()?;
        work.claude_session = None;
        work.history.clear();
        let mut prompt = work_prompt(&found, &work.project, work.sandbox.as_ref(), None, false, board_tools, language.as_deref());
        prompt.push_str(
            "\n[equipe] Your earlier conversation on this ticket couldn't be resumed, so this is a fresh one on the same branch \
and worktree, nothing reset: look at `git status`, its log and what is already done before you go on, and don't redo it.",
        );
        if let Some(journal) = self.journal(squad) {
            let mut saved = journal.ticket_work(ticket).unwrap_or_default();
            saved.engine_session = None;
            let _ = journal.set_ticket_work(ticket, &saved);
        }
        Some(prompt)
    }

    /// Several of `squad`'s tickets failed fast at once: nothing new starts
    /// and nothing retries until a test turn works; the person is told once.
    fn open_breaker(&mut self, squad: &str, cause: &str) {
        let now = now_secs();
        self.turn_ends.breakers.insert(squad.to_owned(), Breaker { cause: cause.to_owned(), since: now, probe_at: now + PROBE_FIRST, gap: PROBE_FIRST, probing: None });
        self.count_ending(squad, turn_ending::SQUAD_PAUSED, None, "equipe");
        self.status_changed(squad);
        self.wake_at(now + PROBE_FIRST);
        let shown = say!(self, "news.squad_paused", cause = cause);
        let line = format!(
            "equipe: several members' engines failed at once ({cause}) — likely one cause for all, such as a full disk, an expired \
sign-in, a missing tool or a quota. equipe starts nothing new and retries nothing until a test turn works; it tries one by \
itself now and then, and at once when the person says anything to a member. Tell the person plainly what the engine said; \
don't requeue or reassign the paused tickets."
        );
        self.brief_pm(squad, line, Some(shown));
        // Every paused run of the squad says so on its card.
        let parked: Vec<SessionId> = self.parked_runs(squad, |w| matches!(w, ParkWhy::Failed { .. }));
        for run in parked {
            self.show_pause(run);
        }
    }

    /// `squad`'s engines work again: it goes on, every paused run first.
    fn close_breaker(&mut self, squad: &str) {
        if self.turn_ends.breakers.remove(squad).is_none() {
            return;
        }
        self.turn_ends.fast.remove(squad);
        self.status_changed(squad);
        let now = now_secs();
        // The others go again now, a few seconds apart.
        let parked: Vec<SessionId> = self.parked_runs(squad, |w| matches!(w, ParkWhy::Failed { .. }));
        for (n, run) in parked.into_iter().enumerate() {
            if let Some(park) = self.sessions.get_mut(&run).and_then(|s| s.work.as_mut()).and_then(|w| w.end.parked.as_mut()) {
                park.due = Some(now + 5 * n as u64);
            }
            self.show_pause(run);
        }
        self.wake_at(now);
        let shown = say!(self, "news.squad_resumed");
        self.brief_pm(squad, "equipe: the engines work again — a test turn passed; the paused tickets go on by themselves.".into(), Some(shown));
        let _ = self.internal.send(Internal::Dispatch);
    }

    /// `squad`'s test turn on run `id` is over without saying whether the
    /// engines work: the next comes after the breaker's wait.
    fn probe_over(&mut self, squad: &str, id: SessionId) {
        let now = now_secs();
        if let Some(b) = self.turn_ends.breakers.get_mut(squad).filter(|b| b.probing == Some(id)) {
            b.probing = None;
            b.probe_at = now + b.gap;
            let at = b.probe_at;
            self.wake_at(at);
        }
    }

    /// The person acted in `squad` — said something to a member: an open
    /// breaker tries a test turn now, rather than at its next time.
    /// Runs asleep on the week's improvements money try once now: the person
    /// may have added to the week. Refused again, they sleep on to its reset.
    pub(super) fn person_acted(&mut self, squad: &str) {
        self.probe_now(squad);
        let now = now_secs();
        let asleep = self.parked_runs(squad, |w| matches!(w, ParkWhy::Allowance { .. }));
        for id in &asleep {
            if let Some(park) = self.sessions.get_mut(id).and_then(|s| s.work.as_mut()).and_then(|w| w.end.parked.as_mut()) {
                park.due = Some(now);
            }
        }
        if !asleep.is_empty() {
            let _ = self.internal.send(Internal::TurnEndsDue);
        }
    }

    /// `squad`'s open breaker tries a test turn now.
    fn probe_now(&mut self, squad: &str) {
        if let Some(b) = self.turn_ends.breakers.get_mut(squad).filter(|b| b.probing.is_none()) {
            b.probe_at = now_secs();
            let _ = self.internal.send(Internal::TurnEndsDue);
        }
    }

    /// Something every squad shares changed for the better (the disk has
    /// room, an engine is signed in again): open breakers test now.
    pub(super) fn try_breakers_now(&mut self) {
        let squads: Vec<String> = self.turn_ends.breakers.keys().cloned().collect();
        for squad in squads {
            self.probe_now(&squad);
        }
    }

    /// equipe's gateway refused run `id`'s model calls for the team's own
    /// improvements money. The week's amount used up: the run sleeps, its
    /// ticket, branch and conversation kept, until the amount starts over —
    /// nothing retried and nothing woken before — then goes on by itself.
    /// One improvement at the most it may spend: handed to the PM, as a run
    /// stopped for what it cost is; going on would only be refused again.
    fn improvements_used(&mut self, id: SessionId, squad: &str, name: &str, ticket: TicketId, how: Improvements, ending: &Ending) {
        // Not an engine failing: its count of failures in a row starts over.
        self.turn_ends.failures.remove(&(squad.to_owned(), ticket));
        self.count_ending(squad, turn_ending::LIMITED, Some(ticket), name);
        let now = now_secs();
        match how {
            Improvements::WeekUsed { resets } => {
                let due = resets.filter(|at| *at > now).unwrap_or(now + ALLOWANCE_RECHECK);
                crate::daemon_log!("equipe: {squad}: T-{ticket} sleeps until this week's improvements amount starts over (unix {due})");
                let prompt = match ending.prompt.as_deref().filter(|_| ending.did_nothing()) {
                    Some(asked) => format!("{asked}\n\n[equipe: this improvement waited for the week's improvements amount to start over; it has. Go on as asked above.]"),
                    None => format!(
                        "[equipe] Your last turn on T-{ticket} stopped when this week's improvements amount was used up; it has started over. \
Carry on where you left off — look at what is already done in your worktree first, and don't redo it."
                    ),
                };
                // Told to the PM once per sleep, not at every refusal (the person sees the weekly bar).
                let told = self.turn_ends.told_allowance.insert((squad.to_owned(), ticket), due).is_some_and(|before| before == due);
                self.park(id, Park { why: ParkWhy::Allowance { cause: ending.cause() }, at: now, due: Some(due), prompt });
                if !told {
                    let line = format!(
                        "T-{ticket} sleeps: this week's improvements amount (what the person set for the team's own work) is used up. Its branch, \
worktree and conversation are kept; it goes on by itself when the week starts over. Don't requeue, reassign or restart it, and \
start no other improvement this week; what the person asks for goes ahead as usual."
                    );
                    self.brief_pm(squad, line, None);
                }
            }
            Improvements::RunUsed => {
                crate::daemon_log!("equipe: {squad}: T-{ticket} reached the most one improvement may spend: to the PM");
                if let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()) {
                    work.end.parked = None;
                    work.end.handed_back = Some(HandBack {
                        reason: Reason::Budget,
                        tickets: Vec::new(),
                        suggest: None,
                        note: "it reached the most one improvement may spend of the week's improvements amount; its branch keeps what is done. \
Land what is worth keeping as it is, or cancel it — don't put it back to run as an improvement again"
                            .to_owned(),
                        blocked_on: None,
                    });
                }
                self.end_work(id, WorkEnd::HandedBack);
            }
        }
    }

    /// Run `id`'s engine reached its plan's limit: the run pauses for it,
    /// to go on on the other engine if its member moves there, or here
    /// once there is room.
    fn park_for_limit(&mut self, id: SessionId, squad: &str, name: &str, ticket: TicketId, engine: Engine, ending: &Ending) {
        self.count_ending(squad, turn_ending::LIMITED, Some(ticket), name);
        if self.carry_on_lighter(id, squad, name, ticket, engine, ending) {
            return;
        }
        let now = now_secs();
        let resets = self.engine_out(squad, engine).map(|at| at.max(0) as u64).filter(|at| *at > now);
        let due = resets.unwrap_or(now + LIMIT_RECHECK);
        let prompt = match ending.prompt.as_deref().filter(|_| ending.did_nothing()) {
            Some(asked) => format!("{asked}\n\n[equipe: your engine was out of its usage limit when this was first asked; it has room again. Go on as asked above.]"),
            None => format!(
                "[equipe] Your engine reached its usage limit during your last turn on T-{ticket}, and it has room again. Carry on \
where you left off — look at what is already done in your worktree first, and don't redo it."
            ),
        };
        self.park(id, Park { why: ParkWhy::Limit { engine }, at: now, due: Some(due), prompt });
        let line = format!(
            "T-{ticket} paused: {name}'s engine ({}) reached its usage limit during the turn. Its branch, worktree and conversation are \
kept; it goes on by itself — on the other engine if {name} moves there, or once this one has room. Don't requeue or reassign it.",
            engine_name(engine)
        );
        // The person hears of an engine's limit once, not of every ticket it cut short.
        let told = self.turn_ends.told_limit.get(&(squad.to_owned(), engine)).is_some_and(|until| *until > now);
        let shown = (!told).then(|| say!(self, "news.limit_paused", engine = engine_name(engine), id = ticket));
        self.turn_ends.told_limit.insert((squad.to_owned(), engine), due);
        self.brief_pm(squad, line, shown);
        // The rules weigh it now: a member may move to the other engine, its
        // ticket handed over; the plan is read again for when it resets.
        self.read_engine_usage(engine);
        self.consider_engines(squad);
        self.show_pause(id);
    }

    /// Run `id`'s turn hit a limit its engine's plan doesn't show — no reading
    /// says the plan is out, and a fresh one says it has room, or the engine
    /// named the model — so the cap was its model's own (Claude's Opus weekly
    /// cap, Codex's top model). With a lighter model on the same engine to go
    /// to: in `auto` the run carries on on it now, the person told in a line;
    /// in `suggest` a card offers it and the run waits; in `off` it waits.
    /// Whether it carried on.
    fn carry_on_lighter(&mut self, id: SessionId, squad: &str, name: &str, ticket: TicketId, engine: Engine, ending: &Ending) -> bool {
        // Limited on the lighter model too: the plan's limit after all — back
        // on its own model, to wait for the plan (or move) as any limit does.
        if self.sessions.get(&id).and_then(|s| s.work.as_ref()).is_some_and(|w| w.end.lighter.is_some()) {
            self.back_from_lighter_at(id, u64::MAX);
            return false;
        }
        let Some(model) = self.sessions.get(&id).and_then(|s| s.model.clone()) else { return false };
        let Some(lighter) = crate::switching::lighter_model(engine, Some(&model)) else { return false };
        if self.engine_out(squad, engine).is_some() {
            return false;
        }
        let family = if model.contains("opus") { "opus" } else { "astra" };
        let said = |t: &str| t.to_ascii_lowercase().contains(family);
        let named = said(&ending.text) || ending.error.as_ref().is_some_and(|(m, _)| said(m));
        // A plan nearly out as read says the limit is likely the plan's: every model shares it.
        match self.engine_clear(squad, engine) {
            Some(false) => return false,
            None if !named => return false,
            _ => {}
        }
        let now = now_secs();
        // Back on its own model once the plan's week starts over (its model's cap with it), else in five hours.
        let until = self.week_window(engine).map(|(w, _)| w.resets_at.max(0) as u64).filter(|at| *at > now).unwrap_or(now + 5 * 3600);
        match self.switching_mode(squad) {
            Switching::Off => false,
            Switching::Suggest => {
                self.offer_lighter(squad, name, engine, (&model, lighter), ticket, until as i64);
                false
            }
            Switching::Auto => {
                self.lighten_run(squad, id, lighter, until);
                let prompt = self.lighter_prompt(id, ticket, &model, lighter, ending);
                self.park(id, Park { why: ParkWhy::Limit { engine }, at: now, due: None, prompt });
                self.go_on(id);
                true
            }
        }
    }

    /// What a run that just went lighter is asked: what it was asked, when
    /// its turn did nothing, else to carry on where it left off.
    fn lighter_prompt(&self, _id: SessionId, ticket: TicketId, model: &str, lighter: &str, ending: &Ending) -> String {
        match ending.prompt.as_deref().filter(|_| ending.did_nothing()) {
            Some(asked) => {
                let (model, lighter) = (super::engines::model_word(model), super::engines::model_word(lighter));
                format!("{asked}\n\n[equipe: {model} was out of its own usage limit when this was first asked; you are on {lighter} now. Go on as asked above.]")
            }
            None => lighter_carry_on(ticket, model, lighter),
        }
    }

    /// Run `id` on `lighter` from its next turn, back on the model it had at
    /// its first turn from `until`: logged, and told in one line.
    fn lighten_run(&mut self, squad: &str, id: SessionId, lighter: &str, until: u64) {
        let Some(s) = self.sessions.get_mut(&id) else { return };
        let Some(was) = s.model.clone() else { return };
        s.model = Some(lighter.to_owned());
        s.ran = None;
        let name = s.name().unwrap_or("agent").to_owned();
        let ticket = s.work.as_ref().map(|w| w.ticket);
        if let Some(work) = s.work.as_mut() {
            work.end.lighter.get_or_insert((was.clone(), until));
        }
        if let Some(journal) = self.journal(squad) {
            let _ = journal.set_model(id, lighter);
        }
        self.publish(Event::ModelKnown { session: id, model: lighter.to_owned(), asked: Some(lighter.to_owned()) });
        let (shown, lighter_shown) = (super::engines::model_word(&was), super::engines::model_word(lighter));
        let at = ticket.map(|t| format!(" for T-{t}")).unwrap_or_default();
        self.log_engines(squad, format!("{name} moved to {lighter_shown}{at} ({shown}'s own limit reached; back after the reset)"));
        let text = say!(self, "news.model_limit_lighter", name = name, lighter = lighter_shown, model = shown, id = ticket.unwrap_or_default());
        self.brief_pm(squad, format!("equipe: {text}"), Some(text.clone()));
        self.publish(Event::Notice { undo: None, session: id, text });
    }

    /// The person's yes to a lighter model for member `member`: each of its
    /// runs paused for `engine`'s limit carries on on `lighter` now.
    pub(super) fn lighten_parked(&mut self, squad: &str, member: SessionId, engine: Engine, lighter: &str) {
        let now = now_secs();
        let until = self.week_window(engine).map(|(w, _)| w.resets_at.max(0) as u64).filter(|at| *at > now).unwrap_or(now + 5 * 3600);
        let mut runs = self.runs_of(member);
        runs.push(member);
        for run in runs {
            let Some(s) = self.sessions.get(&run) else { continue };
            let limited = s.work.as_ref().and_then(|w| w.end.parked.as_ref()).is_some_and(|p| matches!(p.why, ParkWhy::Limit { engine: e } if e == engine));
            if !limited || crate::switching::lighter_model(engine, s.model.as_deref()) != Some(lighter) {
                continue;
            }
            let (was, ticket) = (s.model.clone().unwrap_or_default(), s.work.as_ref().map(|w| w.ticket).unwrap_or_default());
            self.lighten_run(squad, run, lighter, until);
            // What it is asked when it goes on: on the lighter model now, not "room again".
            if let Some(park) = self.sessions.get_mut(&run).and_then(|s| s.work.as_mut()).and_then(|w| w.end.parked.as_mut())
                && park.prompt.starts_with("[equipe] Your engine reached")
            {
                park.prompt = lighter_carry_on(ticket, &was, lighter);
            }
            self.go_on(run);
        }
    }

    /// At a turn's start: a run on a lighter model since its own reached its
    /// limit goes back to its own once that limit has started over.
    pub(super) fn back_from_lighter(&mut self, id: SessionId) {
        self.back_from_lighter_at(id, now_secs());
    }

    /// Run `id` back on its own model if it went lighter until `now` or before.
    fn back_from_lighter_at(&mut self, id: SessionId, now: u64) {
        let Some(s) = self.sessions.get_mut(&id) else { return };
        let Some((was, _)) = s.work.as_mut().and_then(|w| w.end.lighter.take_if(|(_, until)| *until <= now)) else { return };
        let ticket = s.work.as_ref().map(|w| w.ticket).unwrap_or_default();
        s.model = Some(was.clone());
        s.ran = None;
        let (name, squad) = (s.name().unwrap_or("agent").to_owned(), s.squad.clone());
        let Some(squad) = squad else { return };
        if let Some(journal) = self.journal(&squad) {
            let _ = journal.set_model(id, &was);
        }
        self.publish(Event::ModelKnown { session: id, model: was.clone(), asked: Some(was.clone()) });
        self.log_engines(&squad, format!("{name} back on {} for T-{ticket}", super::engines::model_word(&was)));
    }

    /// `engine`'s plan read again (no more often than each reader allows).
    fn read_engine_usage(&mut self, engine: Engine) {
        match engine {
            Engine::Claude => {
                self.read_claude_usage();
            }
            Engine::Codex => {
                self.read_codex_usage(true);
            }
        }
    }

    /// Pause run `id` as `park` says, its card saying why.
    fn park(&mut self, id: SessionId, park: Park) {
        let due = park.due;
        let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()) else { return };
        work.end.parked = Some(park);
        if let Some(at) = due {
            self.wake_at(at);
        }
        self.show_pause(id);
    }

    /// Wake the loop at unix time `at` to see what paused run goes on.
    fn wake_at(&self, at: u64) {
        let internal = self.internal.clone();
        let wait = at.saturating_sub(now_secs());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let _ = internal.send(Internal::TurnEndsDue);
        });
    }

    /// What run `id`'s card says of its pause, as it stands now — kept on
    /// the ticket's run and told to the screens.
    fn show_pause(&mut self, id: SessionId) {
        let Some(s) = self.sessions.get(&id) else { return };
        let (Some(squad), Some(work)) = (s.squad.clone(), s.work.as_ref()) else { return };
        let (ticket, generation) = (work.ticket, work.execution_generation);
        let name = s.name().map(str::to_owned).unwrap_or_default();
        let pause = work.end.parked.as_ref().map(|park| match &park.why {
            _ if self.turn_ends.paused(&squad) && matches!(park.why, ParkWhy::Failed { .. }) => RunPause {
                why: PauseWhy::SquadPaused,
                engine: Some(s.engine),
                resumes_at: None,
                moves_to: None,
                cause: self.turn_ends.breakers.get(&squad).map(|b| b.cause.clone()),
                attempt: 0,
            },
            ParkWhy::Failed { attempt, cause, .. } => {
                RunPause { why: PauseWhy::Retrying, engine: Some(s.engine), resumes_at: park.due, moves_to: None, cause: Some(cause.clone()), attempt: *attempt }
            }
            ParkWhy::Limit { engine } => RunPause {
                why: PauseWhy::EngineLimit,
                engine: Some(*engine),
                resumes_at: park.due,
                moves_to: self.moving_to(&squad, &name),
                cause: None,
                attempt: 0,
            },
            ParkWhy::SignIn { engine } => RunPause { why: PauseWhy::SignIn, engine: Some(*engine), resumes_at: None, moves_to: None, cause: None, attempt: 0 },
            ParkWhy::Allowance { cause } => RunPause { why: PauseWhy::Allowance, engine: None, resumes_at: park.due, moves_to: None, cause: Some(cause.clone()), attempt: 0 },
        });
        let Some(journal) = self.journal(&squad) else { return };
        // Told again only when it says something new.
        let shown = journal.execution(ticket).ok().flatten().filter(|e| e.generation == generation).map(|e| e.pause);
        if shown.as_ref() == Some(&pause) {
            return;
        }
        if journal.set_execution_pause(ticket, generation, pause.as_ref()).unwrap_or(false)
            && let Some(ticket) = journal.ticket(ticket).ok().flatten()
        {
            self.publish(Event::TicketChanged { squad: squad.clone(), ticket });
            self.status_changed(&squad);
        }
    }

    /// `squad`'s runs paused for a reason `which` picks, oldest pause first.
    fn parked_runs(&self, squad: &str, which: impl Fn(&ParkWhy) -> bool) -> Vec<SessionId> {
        let mut runs: Vec<(u64, SessionId)> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.squad.as_deref() == Some(squad))
            .filter_map(|(&id, s)| {
                let park = s.work.as_ref()?.end.parked.as_ref()?;
                which(&park.why).then_some((park.due.unwrap_or(u64::MAX), id))
            })
            .collect();
        runs.sort();
        runs.into_iter().map(|(_, id)| id).collect()
    }

    /// Whether run `id` is paused by equipe: it holds its ticket and its
    /// lease meanwhile.
    /// When the runs paused now go on by themselves on a clock: a retry its
    /// squad's breaker doesn't hold, an engine's limit at its reset (for
    /// [`crate::next_wake`]).
    pub(super) fn parked_dues(&self) -> Vec<u64> {
        self.sessions
            .values()
            .filter(|s| !s.is_working())
            .filter_map(|s| {
                let park = s.work.as_ref()?.end.parked.as_ref()?;
                match park.why {
                    ParkWhy::Failed { .. } if s.squad.as_deref().is_some_and(|q| self.turn_ends.paused(q)) => None,
                    ParkWhy::Failed { .. } | ParkWhy::Limit { .. } | ParkWhy::Allowance { .. } => park.due,
                    ParkWhy::SignIn { .. } => None,
                }
            })
            .collect()
    }

    pub(super) fn is_parked(session: &Session) -> bool {
        session.work.as_ref().is_some_and(|w| w.end.parked.is_some())
    }

    /// Whether `session`'s run sleeps until the week's improvements money starts over: it holds no slot meanwhile.
    pub(super) fn asleep_on_allowance(session: &Session) -> bool {
        session.work.as_ref().and_then(|w| w.end.parked.as_ref()).is_some_and(|p| matches!(p.why, ParkWhy::Allowance { .. }))
    }

    /// As of unix time `now`: every paused run whose time has come goes on —
    /// a retry, unless its squad's breaker holds it; an engine's limit, once
    /// that engine has room and its member isn't moving off it — and each
    /// open breaker's test turn, when due.
    pub(super) fn turn_ends_due(&mut self, now: u64) {
        self.release_desks();
        self.release_lean_held();
        let parked: Vec<(SessionId, String)> = self
            .sessions
            .iter()
            .filter(|(_, s)| Self::is_parked(s) && !s.is_working())
            .filter_map(|(&id, s)| Some((id, s.squad.clone()?)))
            .collect();
        for (id, squad) in parked {
            let Some(s) = self.sessions.get(&id) else { continue };
            let name = s.name().map(str::to_owned).unwrap_or_default();
            let Some(park) = s.work.as_ref().and_then(|w| w.end.parked.as_ref()) else { continue };
            let due = park.due.is_some_and(|at| at <= now);
            let at = park.at;
            match park.why {
                ParkWhy::Failed { .. } if due && !self.turn_ends.paused(&squad) => self.go_on(id),
                ParkWhy::Allowance { .. } if due => self.go_on(id),
                ParkWhy::Limit { engine } => {
                    // Moving to the other engine: the move takes the ticket there;
                    // a lighter model offered: the person's answer does.
                    if self.moving_to(&squad, &name).is_some() || self.lighter_offered(&squad, &name) {
                        self.show_pause(id);
                        continue;
                    }
                    match self.engine_out(&squad, engine).map(|at| at.max(0) as u64) {
                        // Still out, as last read: until it starts over.
                        Some(resets) if resets > now => {
                            if let Some(park) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()).and_then(|w| w.end.parked.as_mut())
                                && park.due != Some(resets)
                            {
                                park.due = Some(resets);
                                self.wake_at(resets);
                            }
                            self.show_pause(id);
                        }
                        // Room again — read so, or its time has come and nothing says otherwise.
                        Some(_) => self.go_on(id),
                        None if due || self.engine_room_since(&squad, engine, at) => self.go_on(id),
                        None => {}
                    }
                }
                _ => {}
            }
        }
        // A test turn whose run is gone, or idle and not paused again, is over.
        let lost: Vec<(String, SessionId)> = self
            .turn_ends
            .breakers
            .iter()
            .filter_map(|(squad, b)| b.probing.map(|p| (squad.clone(), p)))
            .filter(|(_, p)| self.sessions.get(p).is_none_or(|s| !s.is_working() && !Self::is_parked(s)))
            .collect();
        for (squad, probe) in lost {
            self.probe_over(&squad, probe);
        }
        // Each open breaker's test turn: the run paused longest goes first.
        let due: Vec<String> = self.turn_ends.breakers.iter().filter(|(_, b)| b.probing.is_none() && b.probe_at <= now).map(|(s, _)| s.clone()).collect();
        for squad in due {
            let probe = self.parked_runs(&squad, |w| matches!(w, ParkWhy::Failed { .. })).into_iter().find(|id| self.sessions.get(id).is_some_and(|s| !s.is_working()));
            match probe {
                Some(id) => {
                    if let Some(b) = self.turn_ends.breakers.get_mut(&squad) {
                        b.probing = Some(id);
                    }
                    self.go_on(id);
                }
                // Nothing left to test with: the squad goes on, and the next failure tells.
                None => self.close_breaker(&squad),
            }
        }
    }

    /// A turn about to start on an engine that is out of its limit isn't
    /// started: it would only fail again. A run pauses for the limit, to go on
    /// where its member moves or once there is room; a conversation without a
    /// ticket keeps what it was asked ([`TurnEnds::desk_held`]). Whether the
    /// turn was held.
    pub(super) fn hold_for_limit(&mut self, id: SessionId, prompt: &str) -> bool {
        let Some(s) = self.sessions.get(&id) else { return false };
        let (Some(squad), true) = (s.squad.clone(), s.member.is_some()) else { return false };
        let engine = s.engine;
        let Some(resets) = self.engine_out(&squad, engine) else { return false };
        // Held on a reading: Codex's plan (read without a turn) is read again,
        // so the hold lasts no longer than it is true.
        if engine == Engine::Codex {
            self.read_codex_usage(true);
        }
        let Some(s) = self.sessions.get(&id) else { return false };
        let now = now_secs();
        let due = (resets.max(0) as u64).max(now + 1);
        if s.work.is_some() {
            let prompt = prompt.to_owned();
            self.park(id, Park { why: ParkWhy::Limit { engine }, at: now, due: Some(due), prompt });
            self.show_pause(id);
            self.consider_engines(&squad);
            return true;
        }
        let name = s.name().unwrap_or_default().to_owned();
        self.turn_ends.desk_held.entry(id).or_default().push(prompt.to_owned());
        self.wake_at(due);
        self.log_engines(&squad, format!("{name}: a turn waits — {} is out of its usage limit", engine_name(engine)));
        true
    }

    /// Conversations that waited for an engine's limit start now where it has
    /// room (or their member moved to another engine), with all they were asked.
    fn release_desks(&mut self) {
        let ids: Vec<SessionId> = self.turn_ends.desk_held.keys().copied().collect();
        for id in ids {
            let Some(s) = self.sessions.get(&id) else {
                self.turn_ends.desk_held.remove(&id);
                continue;
            };
            let squad = s.squad.clone().unwrap_or_default();
            if s.is_working() || self.engine_out(&squad, s.engine).is_some() {
                continue;
            }
            if let Some(asked) = self.turn_ends.desk_held.remove(&id) {
                self.start_turn(id, asked.join("\n\n"));
            }
        }
    }

    /// Run `id`, paused, goes on now: its pause off its card, and its turn.
    fn go_on(&mut self, id: SessionId) {
        let Some(park) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()).and_then(|w| w.end.parked.take()) else { return };
        self.show_pause(id);
        let asked = self.sessions.get(&id).and_then(|s| s.watch.prompt.clone());
        self.start_turn(id, park.prompt.clone());
        // What it was asked first stays what a retry asks again.
        if let (Some(asked), Some(s)) = (asked, self.sessions.get_mut(&id))
            && matches!(park.why, ParkWhy::Failed { .. } | ParkWhy::Limit { .. } | ParkWhy::Allowance { .. })
            && park.prompt.starts_with(asked.as_str())
        {
            s.watch.prompt = Some(asked);
        }
    }

    /// A paused run whose engine's sign-in works again goes on through
    /// `engine_auth`'s carry-on, which starts its turn: its pause is over.
    pub(super) fn unpark_on_turn(&mut self, id: SessionId) {
        if let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut())
            && work.end.parked.take().is_some()
        {
            self.show_pause(id);
        }
    }

    // ── handing a ticket back ──

    /// `hand_back`: the member on a ticket says it can't or shouldn't carry
    /// it — it waits on other tickets, duplicates one, is another role's, or
    /// can't be done. The ticket goes back when the turn ends.
    pub(super) fn hand_back_tool(&mut self, squad: &str, id: SessionId, args: &Value) -> Result<String, String> {
        let blocked_on = crate::blocked_on::parse(args)?;
        // Naming the missing piece is the reason, whatever else it says.
        let reason = match &blocked_on {
            Some(_) => Reason::BlockedOn,
            None => board::arg_str(args, "reason").and_then(Reason::parse).ok_or("Say `reason`: waiting_on, duplicate, not_my_role, cannot or blocked_on.")?,
        };
        if reason == Reason::BlockedOn && blocked_on.is_none() {
            return Err("Name the missing piece in `blocked_on`: { role, what }.".into());
        }
        let note = board::arg_str(args, "note").map(str::trim).filter(|n| !n.is_empty()).ok_or("Say why in `note`, in a line or two — the PM reads it.")?.to_owned();
        let tickets = board::arg_ids(args, "tickets").unwrap_or_default();
        let suggest = board::arg_str(args, "suggest").map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let Some(work) = self.sessions.get(&id).and_then(|s| s.work.as_ref()) else {
            return Err("You're not on a ticket — there is nothing to hand back.".into());
        };
        let on = work.ticket;
        if work.handed_in.is_some() || work.waiting.is_some() {
            return Err(format!("T-{on} is already handed in or waiting for the person."));
        }
        let board = self.tickets(squad);
        if let Some(missing) = tickets.iter().find(|t| !board.iter().any(|b| b.id == **t)) {
            return Err(format!("There is no T-{missing}."));
        }
        if tickets.contains(&on) {
            return Err(format!("T-{on} is the ticket you are on — name the other tickets."));
        }
        if reason == Reason::WaitingOn {
            if tickets.is_empty() {
                return Err("Name the tickets it waits on in `tickets`.".into());
            }
            let open: Vec<TicketId> = tickets.iter().copied().filter(|t| board.iter().any(|b| b.id == *t && !b.status.is_closed())).collect();
            if open.is_empty() {
                let done: Vec<String> = tickets.iter().map(|t| format!("T-{t}")).collect();
                return Err(format!("{} {} done already — nothing to wait for: carry on.", done.join(", "), if done.len() == 1 { "is" } else { "are" }));
            }
            self.no_wait_on_main_red(squad, &open)?;
            if let Some(cycle) = board::dependency_loop(&board, on, &open) {
                let path: Vec<String> = cycle.iter().map(|t| format!("T-{t}")).collect();
                return Err(format!("That would wait in a loop: {}. Hand it back as `cannot` and say why instead.", path.join(" → ")));
            }
        }
        if let Some(missing) = &blocked_on {
            self.check_blocked_on(squad, missing)?;
        }
        let missing_line = blocked_on.as_ref().map(|m| format!("{} ({})", m.what, m.role)).unwrap_or_default();
        let hand = HandBack { reason, tickets: tickets.clone(), suggest, note, blocked_on };
        if let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()) {
            work.end.handed_back = Some(hand);
        }
        let named = tickets.iter().map(|t| format!("T-{t}")).collect::<Vec<_>>().join(", ");
        Ok(match reason {
            Reason::BlockedOn => format!(
                "T-{on} waits on what is missing when this turn ends — {missing_line}: equipe makes that ticket for its role, or finds the \
one on the board, under the same request. Your changes are kept on its branch, and it comes back to you, in the same worktree, \
once that lands. Nobody passes it meanwhile. End your turn now with a short line."
            ),
            Reason::WaitingOn => format!(
                "T-{on} goes back on the board when this turn ends, waiting on {named}; your changes are kept on its branch, and it comes \
back to you, in the same worktree, once those are done. End your turn now with a short line."
            ),
            _ => format!(
                "T-{on} goes to the PM when this turn ends, with your note, to cancel, give to someone else or reshape; your changes are kept \
on its branch. End your turn now with a short line."
            ),
        })
    }

    /// What a ticket handed back becomes, as its run puts it down: waiting on
    /// other tickets, back to its member once they are done; otherwise among
    /// the proposals, for the PM. Returns the record's word, the line for
    /// the PM and the news key.
    pub(super) fn handed_back(&mut self, squad: &str, ticket: &mut Ticket, name: &str, hand: &HandBack) -> (&'static str, String, &'static str) {
        let named = hand.tickets.iter().map(|t| format!("T-{t}")).collect::<Vec<_>>().join(", ");
        let id = ticket.id;
        // What it waits on doesn't exist yet: that ticket made or found, and this one waits on it.
        if let (Reason::BlockedOn, Some(missing)) = (hand.reason, &hand.blocked_on) {
            match self.prerequisite_for(squad, ticket, missing, name, &hand.note) {
                Ok((prerequisite, made)) => {
                    self.count_ending(squad, turn_ending::HANDED_BACK, Some(id), name);
                    let what = Self::wait_on_prerequisite(ticket, prerequisite, name, missing, &hand.note);
                    let how = if made { "equipe made" } else { "it is on the board as" };
                    let line = format!("{name} put T-{id} down: it is blocked on work that didn't exist — {what}; {how} T-{prerequisite}, under the same request, and T-{id} goes back to {name} once it lands: {}", hand.note);
                    return (crate::blocked_on::BLOCKED_ON, line, "news.handed_back_blocked");
                }
                Err(why) => {
                    crate::daemon_log!("equipe: {squad}: T-{id}'s missing piece wasn't put on the board: {why}");
                }
            }
        }
        // Passed on again on the same missing piece: not passed — the PM gets one card.
        let relay = match hand.reason {
            Reason::Relay => self.relay_caught(squad, id, &hand.note).or(Some(crate::blocked_on::RELAY_AT)),
            Reason::Baton | Reason::NotMyRole | Reason::Cannot => self.relay_caught(squad, id, &hand.note),
            _ => None,
        };
        if let Some(passes) = relay {
            self.count_ending(squad, turn_ending::TO_PM, Some(id), name);
            let roles: Vec<String> = self.team(squad).into_iter().map(|(_, _, role)| role).collect();
            let role = crate::blocked_on::likely_role(&roles);
            ticket.status = TicketStatus::Proposed;
            ticket.assignee = None;
            ticket.note = Some(format!("{}{} — {}", crate::protocol::HANDED_BACK, Reason::Relay.said(), hand.note));
            crate::daemon_log!("equipe: {squad}: T-{id} passed on again on missing work ({passes} passes): to the PM, not passed");
            return (crate::blocked_on::SUSPECTED, crate::blocked_on::pm_card(ticket, passes, &hand.note, role.as_deref()), "news.blocked_suspected");
        }
        // The baton: the next member carries it on where it is, with the note — no PM step.
        if hand.reason == Reason::Baton {
            let to = hand.suggest.clone().unwrap_or_default();
            ticket.status = TicketStatus::Todo;
            ticket.assignee = None;
            ticket.owner = Some(to.clone());
            ticket.note = Some(crate::flow::baton_note(name, &hand.note));
            let line = format!("{name} passed T-{id} to {to} on the same ticket and branch: {}", hand.note);
            return (crate::lead_time::BATON, line, "news.baton");
        }
        // Stopped for what it cost: the PM gets its card (`guards`).
        if hand.reason == Reason::Budget {
            self.count_ending(squad, turn_ending::TO_PM, Some(id), name);
            ticket.status = TicketStatus::Proposed;
            ticket.assignee = None;
            ticket.note = Some(format!("{}{} — {}", crate::protocol::HANDED_BACK, hand.reason.said(), hand.note));
            let line = self.take_budget_card(squad, id).map_or_else(|| format!("T-{id} was stopped before another turn: {}.", hand.note), |card| card.pm_line());
            return (crate::spend::STOP, line, "news.budget_stop");
        }
        self.count_ending(squad, if hand.reason == Reason::NoEnd { turn_ending::TO_PM } else { turn_ending::HANDED_BACK }, Some(id), name);
        if hand.reason == Reason::WaitingOn {
            for t in &hand.tickets {
                if !ticket.depends_on.contains(t) {
                    ticket.depends_on.push(*t);
                }
            }
            ticket.status = TicketStatus::Todo;
            ticket.assignee = None;
            ticket.owner = Some(name.to_owned());
            ticket.note = Some(format!("{}{named}, which {} closed now. {}", board::WAITED_ON, if hand.tickets.len() == 1 { "is" } else { "are" }, hand.note));
            let line = format!("{name} put T-{id} down to wait on {named}; it goes back to {name} once those are done: {}", hand.note);
            return ("waiting on", line, "news.handed_back_waiting");
        }
        ticket.status = TicketStatus::Proposed;
        ticket.assignee = None;
        let mut why = format!("{} — {}", hand.reason.said(), hand.note);
        if !named.is_empty() {
            why.push_str(&format!(" ({named})"));
        }
        if let Some(who) = &hand.suggest {
            why.push_str(&format!(" Suggests: {who}."));
        }
        ticket.note = Some(format!("{}{why}", crate::protocol::HANDED_BACK));
        let next = match hand.reason {
            Reason::Duplicate => "If it truly duplicates finished or ongoing work, cancel it (`update_ticket`, status cancelled); \
if its branch holds work worth keeping, ask the person first.",
            Reason::NotMyRole => "Give it to the right role or member (`update_ticket` with `owner` and status todo), or propose \
one with `propose_team_change` if nobody on the team fits.",
            Reason::Cannot => "Reshape it so it can be done (`update_ticket`, then status todo), split it, or put it to the person if \
only they can unblock it.",
            Reason::NoEnd => "Look at its record and branch: put it back (`update_ticket`, status todo — the same owner or another) \
with what to do next in `body`, cancel it, or ask the person.",
            Reason::WaitingOn | Reason::Baton | Reason::Budget | Reason::Relay => "",
            Reason::BlockedOn => "Its missing piece couldn't be put on the board: make that ticket for its role and put this one to wait on it \
(`update_ticket` with `blocked_on`), or reshape it.",
        };
        let line = format!("{name} handed T-{id} back — {why}. It is a proposal again, its branch kept. {next}");
        let news = match hand.reason {
            Reason::Duplicate => "news.handed_back_duplicate",
            Reason::NotMyRole => "news.handed_back_role",
            Reason::NoEnd => "news.handed_back_unfinished",
            _ => "news.handed_back_cannot",
        };
        ("handed back", line, news)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gateways_refusals_for_the_improvements_money_are_known() {
        let week = r#"API Error: 402 {"type":"error","error":{"type":"billing_error","message":"This week's improvement money (the amount the person set) is used up, so this run stops here. [equipe:auto_cap resets=1765152000 cap=5.00]: https://app.equipe.im/t/x/#/goal"}}"#;
        assert_eq!(improvements_refused(week), Some(Improvements::WeekUsed { resets: Some(1_765_152_000) }));
        assert_eq!(improvements_refused("… [equipe:auto_cap cap=5.00]: https://x"), Some(Improvements::WeekUsed { resets: None }));
        assert_eq!(improvements_refused("… [equipe:auto_cap]: https://x"), Some(Improvements::WeekUsed { resets: None }));
        assert_eq!(improvements_refused("… [equipe:auto_run_cap cap=1.50]: https://x"), Some(Improvements::RunUsed));
        // Other pauses, and other words, are not.
        for other in ["[equipe:no_credits]: https://x", "[equipe:daily_stop resets=1]: x", "[equipe:auto_capped]", "API Error: 500 Internal server error", "auto_cap"] {
            assert_eq!(improvements_refused(other), None, "{other}");
        }
    }

    #[test]
    fn a_conversation_that_outgrew_its_context_is_started_afresh_like_a_lost_one() {
        for said in ["Prompt is too long", "API Error: 400 {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 201234 tokens > 200000 maximum\"}}", "context_length_exceeded"] {
            assert!(context_overflow(said) && needs_fresh_conversation(said), "{said}");
        }
        assert!(needs_fresh_conversation("No conversation found with session ID: abc"));
        assert!(!context_overflow("No conversation found with session ID: abc"));
        assert!(!needs_fresh_conversation("You've hit your usage limit") && !needs_fresh_conversation("Connection reset by peer"));
    }

    #[test]
    fn a_failed_turn_on_an_engine_out_of_its_limit_is_limited_not_a_fast_failure() {
        assert!(limit_ending(false, false, true), "failed on an exhausted engine: the limit");
        assert!(limit_ending(true, false, false), "it said so");
        assert!(!limit_ending(false, false, false), "failed with room: a failure to retry");
        assert!(!limit_ending(false, true, true), "its sign-in lost: carried on by the sign-in");
        // As `unfinished_turn` asks it of a model the account refused: never the limit.
        let refused = true;
        assert!(!limit_ending(false && !refused, refused, true), "a refused model on an engine read as out: another model, not a wait");
    }

    #[test]
    fn a_failing_engine_waits_longer_each_time_up_to_half_an_hour() {
        let waits: Vec<u64> = (1..=6).map(backoff).collect();
        assert_eq!(waits, [30, 120, 600, 1800, 1800, 1800]);
        assert_eq!(backoff(0), 30, "never at once");
    }

    #[test]
    fn an_engines_own_words_on_its_limit_are_known() {
        for said in [
            "You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 16th, 2026 8:18 AM.",
            "Claude AI usage limit reached|1900000000",
            "You've hit your limit · resets 3pm (Europe/Paris)",
            "Weekly limit reached ∙ resets Nov 15",
        ] {
            assert!(says_limit(said), "{said}");
        }
        for said in ["Claude Code reported error_during_execution: ENOSPC: no space left on device", "The rate limiter now shows a banner.", "ok"] {
            assert!(!says_limit(said), "{said}");
        }
    }

    #[test]
    fn hand_back_takes_its_five_reasons_and_nothing_else() {
        assert_eq!(Reason::parse("waiting_on"), Some(Reason::WaitingOn));
        assert_eq!(Reason::parse(" duplicate "), Some(Reason::Duplicate));
        assert_eq!(Reason::parse("not_my_role"), Some(Reason::NotMyRole));
        assert_eq!(Reason::parse("cannot"), Some(Reason::Cannot));
        assert_eq!(Reason::parse("blocked_on"), Some(Reason::BlockedOn));
        assert_eq!(Reason::parse("no_end"), None, "equipe's own, not a member's");
        assert_eq!(Reason::parse("relay"), None, "equipe's own, not a member's");
    }

    #[test]
    fn a_fast_failure_did_nothing_within_seconds() {
        let ending = |outcome, secs, tools, tokens| Ending { outcome, secs, tools, tokens, error: None, text: String::new(), prompt: None, limit: false, silent: false };
        assert!(ending(TurnOutcome::Failed, 2, 0, 0).fast());
        assert!(!ending(TurnOutcome::Failed, 2, 1, 0).fast(), "it used a tool");
        assert!(!ending(TurnOutcome::Failed, 300, 0, 0).fast(), "it ran for minutes");
        assert!(!ending(TurnOutcome::Completed, 2, 0, 0).fast());
        assert_eq!(ending(TurnOutcome::Failed, 2, 0, 0).cause(), "the engine stopped without saying why");
        let said = Ending { error: Some(("token ghp_abcdefghijklmnopqrstuvwxyz0123 refused".into(), None)), ..ending(TurnOutcome::Failed, 2, 0, 0) };
        assert!(!said.cause().contains("ghp_abc"), "a key is never told: {}", said.cause());
    }
}
