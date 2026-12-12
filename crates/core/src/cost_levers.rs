//! What keeps a hosted team's model spend honest: who spent it, and a few
//! limits on what a turn drags along.
//!
//! These apply on the **credits** profile only (`EQUIPE_AI=credits`, set by
//! the hosted team's machine setup): there every model call goes through the
//! platform's gateway and is billed per call, so the platform's ledger can
//! say where the money went. A person's own Claude plan, or any other
//! provider, never gets any of it.
//!
//! - **Attribution** ([`headers`]): each Claude Code turn carries who it is
//!   for (member, role), which ticket, and what kind of turn it is
//!   ([`TurnKind`]) as `x-equipe-*` request headers, through Claude Code's
//!   own `ANTHROPIC_CUSTOM_HEADERS`. The gateway strips them before the
//!   request goes upstream and keeps them in the ledger line. Values are
//!   short names and numbers — never a prompt, a path or a person's words.
//! - **Output caps** ([`output_caps`]): Claude Code's own Bash and MCP answers
//!   go into the conversation and are re-read on every later call, like
//!   equipe's own tools' answers (`tool_cap`); its defaults are twice as
//!   long as those. Reading a file is left alone: a cut file read costs more
//!   steps than it saves.
//! - **Explicit effort** ([`lane_effort`]): a lane whose ticket kind has no
//!   tier effort doesn't fall back to Claude Code's `xhigh`.
//! - **Unused built-in tools left out** ([`UNUSED_TOOLS`]): every tool
//!   Claude Code offers is described in every call's prompt. A member's lane
//!   never used the scheduling, notebook, worktree, notification and remote
//!   tools (a paying team's 2,000 calls: zero), and leaving them out took the
//!   first call from 19.5k to 14.7k tokens; a blind A/B with the lighter
//!   prompt (2026-11-25, three tickets) found the same work.
//! - **Side work on the standard model** ([`subagent_model`]): a builder's or
//!   checker's lane on Opus hands its side work — pulling a list out of a PDF,
//!   running a suite and reading its output, surveying code — to subagents
//!   (Claude Code's Agent tool), which ran on the lane's own Opus. They run on
//!   Sonnet now, unless the lane asks for another model for one: a paying
//!   team's week, 2026-11, spent 9.5% of its ticket money in subagents, all on
//!   Opus. The lane's own model, prompt and cache are untouched: a subagent is
//!   its own conversation with its own cache either way. Where the person
//!   chose the ticket's model, or the lane is already below Opus, nothing
//!   changes.
//! - **Cache kept an hour where turns are sparse** ([`cache_ttl`]): the PM's
//!   and a member's desk conversation go on in the same engine session turn
//!   after turn, minutes apart. On an API key Claude Code caches the prompt
//!   for 5 minutes, so nearly every PM wake wrote its whole conversation
//!   (often 100k tokens) to the cache again. An hour's cache costs 1.6x per
//!   token written but is read back at the read price on the next wake: on a
//!   paying team's four days it would have cut the PM's cache writes from
//!   $8.07 to about $4. Lanes call every few seconds, so they keep 5 minutes
//!   (an hour would cost them more), and so do the PM's own subagents. A
//!   conversation that comes back after more than an hour unused has lost its
//!   cache either way and writes all of it again; it is the next wake that
//!   decides whether an hour's write pays, and after a long quiet the next
//!   wake seldom falls between five minutes and an hour (hosted teams' PM
//!   turns, 2026-11: about a third of the time; an hour pays from about two
//!   thirds), so that turn writes at the 5-minute price. An hour's request
//!   doesn't read what was written for 5 minutes (5 minutes' reads an hour's),
//!   so a wake within 5 minutes of such a turn keeps 5 minutes too, and the
//!   first wake after a longer gap goes back to the hour. Replayed on the
//!   hosted teams' PM calls this took their cache cost 11% below an hour
//!   throughout (one busy team: 10%; the busiest squad: 2%). The prompt itself
//!   is unchanged: this is the same work, cached for a different time.
//!   Each conversation goes by its own last turn ([`conversation_short_cache`]):
//!   the member's latest turn may be another conversation's, or a turn a
//!   daemon swap cut off before it was counted, and an hour's request right
//!   after a 5-minute one rewrote the whole conversation (hosted PMs, a week
//!   to 2026-12-01: four of them, all on waking into an engine update). A
//!   conversation equipe starts over (the PM's desk after an hour away), or
//!   any new one after more than an hour, keeps the hour: kept 5 minutes for
//!   the quiet or for another conversation's 5-minute turn, the next wake 6
//!   to 59 minutes on found it gone and wrote it all again. A new
//!   conversation's turn is kept as it begins ([`fresh_turn_key`]), so one a
//!   daemon swap cut off before the engine named it still counts. The
//!   ledger is told which conversation a call is on and the lifetime asked
//!   ([`cache_headers`]), so a cold call's cause can be read from it.
//! - **Claude Code's small model named** ([`small_model`]): behind the
//!   gateway (a base URL that isn't Anthropic's) Claude Code doesn't assume
//!   its small model is served, so its side calls run on the turn's own model.
//!   The dearest of them is WebFetch: every fetched page (up to ~25k tokens)
//!   goes in one call with no cache breakpoint, to be read once and summed up.
//!   On a hosted team's first eight minutes (2026-11-26, a PM researching for
//!   a medical document) that was 28 Opus calls, 450k uncached tokens: $3.43
//!   of $8.78, several pages at once as the PM fetched them in parallel. Named
//!   (Haiku, Claude Code's own small model on Anthropic's API) the same calls
//!   cost a fifth. The turn's own model and its subagents are unchanged.
use crate::roles;
use equipe_protocol::tiers::{ModelTier, TicketModel};

/// The environment variable that turns the profile on.
pub const PROFILE_ENV: &str = "EQUIPE_AI";
/// Its value on a hosted team whose model calls are paid in equipe credits.
pub const CREDITS: &str = "credits";

/// Whether this daemon runs a hosted team on equipe credits.
pub fn credits_profile() -> bool {
    is_credits(std::env::var(PROFILE_ENV).ok().as_deref())
}

fn is_credits(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case(CREDITS))
}

/// The environment variable that turns direct building off on a hosted team
/// (`EQUIPE_DIRECT=0`, written by the team machine's `start-daemon.sh` from the
/// team's own switch): lanes on the standard tier unless the work is risky or
/// broad (`tiers::direct`), the PM's own turns on the standard model, and no
/// PM turn for a machine that only woke up. On a hosted team it is on unless
/// said off: a daemon an engine update restarted before the machine's new
/// `start-daemon.sh` arrived (2026-12-04) builds directly too.
pub const DIRECT_ENV: &str = "EQUIPE_DIRECT";

/// Whether this daemon runs a hosted team that builds directly ([`DIRECT_ENV`]).
pub fn direct() -> bool {
    credits_profile() && direct_said(std::env::var(DIRECT_ENV).ok().as_deref())
}

/// Direct building, as [`DIRECT_ENV`] says it on a hosted team: on unless said off.
fn direct_said(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// The switch for "cheapest builder first" on a hosted team that builds directly ([`cheap_builder`]): `1` or `0`.
/// The fleet's default, set by the team machine's `start-daemon.sh`; a team's own file ([`CHEAP_BUILDER_FILE`]) wins.
pub const CHEAP_BUILDER_ENV: &str = "EQUIPE_CHEAP_BUILDER";
/// The same switch for one team, in the team machine's home folder (`1` or `0`): read as each lane picks its
/// tier, so it can be flipped for one team without a restart or an engine release.
pub const CHEAP_BUILDER_FILE: &str = ".equipe-cheap-builder";

/// Whether a hosted team that builds directly starts every builder's lane on the standard tier and raises it
/// only on evidence (a send-back, a self-check failed twice), whatever risk the ticket's words carry: risk then
/// decides which review the work gets, not the builder's model ([`crate::tiers::rule`]). Where the stronger model
/// is used it runs at medium effort. Off unless turned on: the team's own file, else the fleet's environment.
pub fn cheap_builder() -> bool {
    if !direct() {
        return false;
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    cheap_builder_said(home.and_then(|h| std::fs::read_to_string(h.join(CHEAP_BUILDER_FILE)).ok()).as_deref(), std::env::var(CHEAP_BUILDER_ENV).ok().as_deref())
}

/// The switch for the platform's review judgment on a hosted team that builds directly ([`review_judge`]): `1` or `0`.
pub const REVIEW_JUDGE_ENV: &str = "EQUIPE_REVIEW_JUDGE";
/// The same switch for one team, in the team machine's home folder (`1` or `0`); it wins over the environment.
pub const REVIEW_JUDGE_FILE: &str = ".equipe-review-judge";

/// Whether this team asks the platform to judge a change's review risk (`crate::review_judge`) in place of the word
/// rules on its ticket. Off unless turned on: the team's own file, else the fleet's environment. With it off nothing is
/// read of a change for it and nothing is sent. The platform keeps its own switches too: this one only decides whether
/// the engine asks.
pub fn review_judge() -> bool {
    if !direct() {
        return false;
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    cheap_builder_said(home.and_then(|h| std::fs::read_to_string(h.join(REVIEW_JUDGE_FILE)).ok()).as_deref(), std::env::var(REVIEW_JUDGE_ENV).ok().as_deref())
}

/// A cost lever behind a switch of its own, off unless turned on, on a hosted team that builds directly
/// (docs/COST-LEVERS.md "Levers behind a switch"). Each is switched like [`cheap_builder`]: `1` or `0` in the team
/// machine's file ([`Lever::file`], read at each turn, no restart), else the fleet's environment ([`Lever::env`]). A
/// call a lever shaped says so in the ledger ([`lever_header`]), so the platform's report can tell that it fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lever {
    /// A PM note that asks nothing of the PM, only of the person (the person's waits gone stale), goes with the PM's
    /// next turn instead of starting one of its own: the person is told those by equipe's own notices already.
    PmQuiet,
    /// The board tools a lane uses on nearly every ticket ([`preloaded_tools`]) come in its prompt up front instead of
    /// behind Claude Code's tool search, which spends a whole call (the conversation read again) to fetch each.
    ToolsLoaded,
    /// A builder's or checker's lane compacts its conversation at [`EARLY_COMPACT_WINDOW`] tokens instead of near the
    /// model's whole window: every later call re-reads less.
    EarlyCompact,
    /// The PM's desk conversation (a person's turn, a wake, a platform note alike) begins on a short static charter
    /// ([`crate::roles::lean_charter`]) with what changes said in its messages, instead of the ~45k-character full one
    /// ([`Profile`]).
    LeanPm,
    /// A QA evaluator's lane on an ordinary (not light design QA) ticket, the same way.
    LeanQa,
    /// One writing agent (docs/COST-LEVERS.md "One writer"): a change's independent reviews run as read-only helpers
    /// in its builder's own lanes ([`crate::helper_agents`]) instead of as the QA and security members' runs, and a
    /// builder's lane keeps Claude Code's read-only Explore and Plan agents. The review decision, its evidence rule
    /// and its rounds are the same ([`crate::review_gate`]); a review asked while it is off goes to the members.
    OneWriter,
}

impl Lever {
    pub const ALL: [Lever; 6] = [Lever::PmQuiet, Lever::ToolsLoaded, Lever::EarlyCompact, Lever::LeanPm, Lever::LeanQa, Lever::OneWriter];

    /// Its code in the ledger's `x-equipe-lever` (the gateway keeps only these).
    pub fn code(self) -> &'static str {
        match self {
            Lever::PmQuiet => "pm_quiet",
            Lever::ToolsLoaded => "tools_loaded",
            Lever::EarlyCompact => "early_compact",
            Lever::LeanPm => "lean_pm",
            Lever::LeanQa => "lean_qa",
            Lever::OneWriter => "one_writer",
        }
    }

    /// The fleet's switch, in the daemon's environment.
    pub fn env(self) -> &'static str {
        match self {
            Lever::PmQuiet => "EQUIPE_PM_QUIET",
            Lever::ToolsLoaded => "EQUIPE_TOOLS_LOADED",
            Lever::EarlyCompact => "EQUIPE_EARLY_COMPACT",
            Lever::LeanPm => "EQUIPE_LEAN_PM",
            Lever::LeanQa => "EQUIPE_LEAN_QA",
            Lever::OneWriter => "EQUIPE_ONE_WRITER",
        }
    }

    /// One team's switch, in the team machine's home folder; it wins over the environment.
    pub fn file(self) -> &'static str {
        match self {
            Lever::PmQuiet => ".equipe-pm-quiet",
            Lever::ToolsLoaded => ".equipe-tools-loaded",
            Lever::EarlyCompact => ".equipe-early-compact",
            Lever::LeanPm => ".equipe-lean-pm",
            Lever::LeanQa => ".equipe-lean-qa",
            Lever::OneWriter => ".equipe-one-writer",
        }
    }

    /// Whether it is on for this team: a hosted team that builds directly, and its switch says on.
    pub fn on(self) -> bool {
        if !direct() {
            return false;
        }
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        cheap_builder_said(home.and_then(|h| std::fs::read_to_string(h.join(self.file())).ok()).as_deref(), std::env::var(self.env()).ok().as_deref())
    }
}

/// The ledger line for the levers that shaped a turn's calls: `None` when none did.
pub fn lever_header(levers: &[Lever]) -> Option<String> {
    (!levers.is_empty()).then(|| format!("x-equipe-lever: {}", levers.iter().map(|l| l.code()).collect::<Vec<_>>().join(",")))
}

/// What marks a PM note [`Lever::PmQuiet`] held for the PM's next turn, in its briefing: that turn's calls say the
/// lever fired.
pub const QUIET_MARK: &str = "Kept for your next message, no turn of its own:";

/// The board tools a lane in `role` uses on nearly every ticket, loaded up front under [`Lever::ToolsLoaded`]: its
/// checklist, the hand-in, its estimate and notes for a builder, the verdict for a reviewer. Few on purpose: every tool loaded is
/// re-read on every call, and the board's whole list is about 16k tokens. The PM's conversation is not a lane.
pub fn preloaded_tools(role: &str) -> &'static [&'static str] {
    match crate::roles::canonical(role) {
        r if r == roles::PM => &[],
        "qa" | roles::SECURITY => &["review_verdict", "comment"],
        r if roles::builds(r) => &["check_steps", "submit_for_review", "estimate", "comment"],
        _ => &[],
    }
}

/// Claude Code's mark that keeps an MCP tool out of its tool search, in the prompt from the first call.
pub const ALWAYS_LOAD: &str = "anthropic/alwaysLoad";

/// `tools` (the board's, as its server lists them) with [`preloaded_tools`] of `role` marked [`ALWAYS_LOAD`].
pub fn mark_preloaded(role: &str, tools: &mut [serde_json::Value]) {
    let names = preloaded_tools(role);
    for tool in tools.iter_mut().filter(|t| t["name"].as_str().is_some_and(|n| names.contains(&n))) {
        tool["_meta"][ALWAYS_LOAD] = serde_json::Value::Bool(true);
    }
}

/// The context size, in tokens, at which a lane compacts under [`Lever::EarlyCompact`]. Hosted lanes average 70-80k
/// tokens a call, so only long lanes reach it; Claude Code's own point is near the model's whole window.
pub const EARLY_COMPACT_WINDOW: u32 = 100_000;

/// Claude Code's environment for [`Lever::EarlyCompact`].
pub fn early_compact_env() -> (String, String) {
    ("CLAUDE_CODE_AUTO_COMPACT_WINDOW".to_owned(), EARLY_COMPACT_WINDOW.to_string())
}

/// Which levers shape a lane in `role` of `kind`, from whether each is on (`on`): [`Lever::ToolsLoaded`] for a lane
/// with tools to preload, [`Lever::EarlyCompact`] for a builder's or checker's lane. The PM, desks, a designer's lanes
/// and design QA keep everything as it is: the designer's long look at its own pictures is the work.
pub fn lane_levers(kind: TurnKind, role: &str, on: impl Fn(Lever) -> bool) -> Vec<Lever> {
    if kind != TurnKind::Ticket || role == roles::PM || role == "designer" {
        return Vec::new();
    }
    let mut levers = Vec::new();
    if !preloaded_tools(role).is_empty() && on(Lever::ToolsLoaded) {
        levers.push(Lever::ToolsLoaded);
    }
    if on(Lever::EarlyCompact) {
        levers.push(Lever::EarlyCompact);
    }
    levers
}

/// Why a PM turn nobody spoke for ran, read from the words of the wake itself: what equipe gathered for the PM since
/// its last turn (`[equipe: since your last turn — ...]`, a hand-in or a landing among it) rides along with whatever
/// woke it and is left out, so a routine with a hand-in in its briefing counts as the routine. A turn that is only its
/// briefing is `briefing`.
pub fn turn_wake_cause(prompt: &str) -> &'static str {
    const BRIEFING: &str = "[equipe: since your last turn";
    let Some(at) = prompt.find(BRIEFING) else { return wake_cause(prompt) };
    let end = prompt[at..].find("]\n\n").map_or(prompt.len(), |e| at + e + 3);
    let rest = format!("{}{}", &prompt[..at], &prompt[end..]);
    if rest.trim().is_empty() { "briefing" } else { wake_cause(&rest) }
}

/// [`cheap_builder`]'s switch (and [`review_judge`]'s): the team's file when it says on or off, else the fleet's
/// environment, else off.
fn cheap_builder_said(file: Option<&str>, env: Option<&str>) -> bool {
    let word = |v: &str| match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    };
    file.and_then(word).or_else(|| env.and_then(word)).unwrap_or(false)
}

/// The cost rules this daemon runs with, as the snapshot tells them (`CostPolicy`): to tell recorded work before and
/// after a rule changed.
pub fn policy() -> equipe_protocol::CostPolicy {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let quick = match crate::quick_edit::Switch::read(home.as_deref(), crate::quick_edit::HOSTED_DEFAULT) {
        crate::quick_edit::Switch::On => "on".to_owned(),
        crate::quick_edit::Switch::Off => "off".to_owned(),
        crate::quick_edit::Switch::Share(n) => format!("{n}%"),
    };
    equipe_protocol::CostPolicy { direct: direct(), cheap_builder: cheap_builder(), quick_edit: quick }
}

/// What a builder's lane leaves out of Claude Code's prompt on a hosted squad that builds directly: the project's
/// CLAUDE.md files loaded up front (the lane reads the part it needs, as its charter says), Claude Code's bundled
/// skills and built-in planning agents, its git instructions and its own auto-memory. The hosted engineers' first
/// call carried 62k tokens on average (3 days to 2026-12-04); a direct lane aims at about a third of that.
pub fn direct_lane_env() -> [(String, String); 5] {
    [
        "CLAUDE_CODE_DISABLE_CLAUDE_MDS",
        "CLAUDE_CODE_DISABLE_BUNDLED_SKILLS",
        "CLAUDE_CODE_DISABLE_EXPLORE_PLAN_AGENTS",
        "CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS",
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
    ]
    .map(|k| (k.to_owned(), "1".to_owned()))
}

/// Claude Code's switch that leaves its built-in Explore and Plan agents out ([`direct_lane_env`]).
pub const NO_EXPLORE_PLAN: &str = "CLAUDE_CODE_DISABLE_EXPLORE_PLAN_AGENTS";

/// [`direct_lane_env`] for a builder's lane under [`Lever::OneWriter`]: the same, except that Claude Code's read-only
/// Explore and Plan agents stay, so the one agent that writes hands reading and surveying to a fresh read-only context
/// instead of reading it all into its own.
pub fn one_writer_lane_env() -> Vec<(String, String)> {
    direct_lane_env().into_iter().filter(|(k, _)| k != NO_EXPLORE_PLAN).collect()
}

/// The `x-equipe-helper` header line of a read-only helper's run ([`crate::helper_agents`]): which check it is, as a
/// short code (`security`, `qa`), so the ledger tells a helper's calls from the builder's own.
pub fn helper_header(code: &str) -> String {
    format!("x-equipe-helper: {}", plain(code))
}

/// The PM's model on a hosted team that builds directly: the standard one, for
/// every desk turn, so its conversation keeps one model and one cache (a model
/// switched mid-conversation writes the whole of it again). `None`: keep its own —
/// off direct building, or a model the person chose for it.
pub fn direct_pm_model(direct: bool, is_pm_desk: bool, person_chose: bool) -> Option<&'static str> {
    (direct && is_pm_desk && !person_chose).then_some("sonnet")
}

/// Why a PM turn nobody spoke for ran, as a short code for the ledger's
/// `x-equipe-wake` (the gateway keeps `[a-z_]{1,32}`): read from the words equipe
/// woke it with. `None` when it isn't a wake.
pub fn wake_cause(prompt: &str) -> &'static str {
    let p = prompt;
    let has = |s: &str| p.contains(s);
    if has("[equipe self-watch]") {
        "self_watch"
    } else if has("is live at") && has("first version") {
        "first_live"
    } else if has("[Waiting on the person") {
        "waiting_person"
    } else if has("is handed in and ready for you") || has("is ready for you") || has("ready for you") {
        "ready_to_accept"
    } else if has("handed in") {
        "hand_in"
    } else if has("landed") {
        "landed"
    } else if has("main is red") || has("failed") || has("came back wrong") || has("come back wrong") || has("stalled") {
        "failure"
    } else if has("sent back") || has("review") {
        "review"
    } else if has("sprint") || has("weekly") || has("retro") || has("check-in") {
        "routine"
    } else if has("since your last turn") {
        "briefing"
    } else {
        "other"
    }
}

/// The levers a Claude Code turn's calls say shaped them ([`lever_header`]), each once, in [`Lever::ALL`]'s order: the
/// lane's own (`lane`), the PM lever when its briefing carries notes it held (`quiet`), and the lean profile the turn
/// actually runs in (`profile` — never one only asked for: a full conversation resumed after the switch went on is full).
pub fn turn_levers(lane: &[Lever], quiet: bool, profile: Profile) -> Vec<Lever> {
    let lean = match profile {
        Profile::Lean(role) => Some(role.lever()),
        Profile::Full => None,
    };
    Lever::ALL.into_iter().filter(|l| lane.contains(l) || (quiet && *l == Lever::PmQuiet) || lean == Some(*l)).collect()
}

/// A role whose conversation may begin lean ([`Profile::Lean`]): each behind its own switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeanRole {
    /// The PM at its desk: a person's turn, a wake and a platform note are one conversation's three ways in.
    Pm,
    /// A QA evaluator on a ticket.
    Qa,
}

impl LeanRole {
    pub fn lever(self) -> Lever {
        match self {
            LeanRole::Pm => Lever::LeanPm,
            LeanRole::Qa => Lever::LeanQa,
        }
    }
}

/// What decides whether a turn may begin lean, as the runtime finds it before the switch is read ([`lean_role_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeanFacts<'a> {
    /// The member's role id as kept (`qa`, `pm`, `frontend`).
    pub role: &'a str,
    pub on_ticket: bool,
    /// A light design QA session.
    pub lite: bool,
    /// A hosted team that builds directly ([`direct`]).
    pub direct: bool,
    /// On Claude Code (Codex keeps its own prompt).
    pub claude: bool,
    /// Its calls go through the platform's gateway, not another provider's endpoint.
    pub gateway: bool,
    /// The board's tools and equipe's guard reach the turn: the lean charter leaves to them what they enforce.
    pub member_tools: bool,
    /// The builder's lane that already runs short ([`crate::roles::direct_builder`]): left as it is.
    pub direct_builder_lane: bool,
}

/// The lean role a turn is eligible for, switch aside: the PM at its desk (not on a ticket of its own), or QA on a
/// ticket that is no light design QA. Nobody else — a designer, design QA, a builder's lane, a desk other than the
/// PM's, a turn off direct building, on Codex, on another provider or without the board's tools and guard — ever is.
/// [`Lever::on`] says whether its switch is on; [`profile_step`] whether this conversation may take it.
pub fn lean_role_for(f: &LeanFacts<'_>) -> Option<LeanRole> {
    if !f.direct || !f.claude || !f.gateway || !f.member_tools || f.direct_builder_lane || f.lite {
        return None;
    }
    match (roles::canonical(f.role), f.on_ticket) {
        (r, false) if r == roles::PM => Some(LeanRole::Pm),
        ("qa", true) => Some(LeanRole::Qa),
        _ => None,
    }
}

/// The version of the lean charters and of what lean turns carry in their messages. A conversation begun lean on
/// another version is handed off to a fresh one ([`Step::HandOff`]) rather than resumed under rules it never heard.
pub const LEAN_VERSION: u32 = 1;

/// How an engine conversation's prompt was laid out when it began. Claude Code keeps a conversation's system prompt
/// when it is resumed (checked on 2.1.340: a new `--append-system-prompt` on `--resume` is ignored), so a
/// conversation keeps its profile for life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// The role's full charter; and what Claude Code loads by itself (the role's own `CLAUDE.md` among it).
    Full,
    /// A short static charter, Claude Code's extras left out ([`direct_lane_env`]), and what changes — the squad, its
    /// rules in force, the role's own instructions — said in the messages.
    Lean(LeanRole),
}

impl Profile {
    /// Its code as the journal keeps it beside the conversation.
    pub fn code(self) -> &'static str {
        match self {
            Profile::Full => "full",
            Profile::Lean(role) => role.lever().code(),
        }
    }

    /// A conversation's kept profile: `None` for one this release doesn't know — a lean one of another
    /// [`LEAN_VERSION`], or a code it has never heard of.
    pub fn read(code: &str, version: u32) -> Option<Profile> {
        match code {
            "full" => Some(Profile::Full),
            "lean_pm" if version == LEAN_VERSION => Some(Profile::Lean(LeanRole::Pm)),
            "lean_qa" if version == LEAN_VERSION => Some(Profile::Lean(LeanRole::Qa)),
            _ => None,
        }
    }
}

/// What is known of the conversation a turn would go on in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// None to resume: the turn begins a new one.
    Fresh,
    /// One resumed with no profile kept: begun before profiles were, so full.
    Legacy,
    /// One resumed, begun with this profile.
    Known(Profile),
    /// One resumed whose kept profile this release can't read.
    Unknown,
}

/// What a turn does with its conversation's profile ([`profile_step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Run in this profile.
    Go(Profile),
    /// The conversation began lean and lean no longer holds for it (its switch off, the turn no longer eligible, its
    /// role's instructions now need Claude Code's own loading, another version): not resumed under a full charter it
    /// would never see, but handed off once — a packet of where it was — to a fresh conversation, which then takes
    /// the profile that holds.
    HandOff,
}

/// The profile of a turn on conversation `kept` when lean is `wanted` (eligible and switched on) or not. Lean is
/// only ever begun with a new conversation: a full one resumed after the switch went on stays full (and untagged)
/// until it ends naturally — rotated, refreshed, its ticket's lane over.
pub fn profile_step(kept: Kept, wanted: Option<LeanRole>) -> Step {
    match kept {
        Kept::Fresh => Step::Go(wanted.map_or(Profile::Full, Profile::Lean)),
        Kept::Legacy | Kept::Known(Profile::Full) => Step::Go(Profile::Full),
        Kept::Known(Profile::Lean(role)) if wanted == Some(role) => Step::Go(Profile::Lean(role)),
        Kept::Known(Profile::Lean(_)) | Kept::Unknown => Step::HandOff,
    }
}

/// What a turn is for, as the ledger tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    /// The PM, woken by equipe (a notice, a hand-in, a routine) — nobody spoke.
    PmWake,
    /// The PM, answering the person or planning.
    Pm,
    /// A member's lane on a ticket.
    Ticket,
    /// A designer's lane on a design ticket.
    Design,
    /// A design QA session (the light reviewer).
    DesignQa,
    /// A member's conversation at its desk, off the board.
    Desk,
}

impl TurnKind {
    pub fn label(self) -> &'static str {
        match self {
            TurnKind::PmWake => "pm_wake",
            TurnKind::Pm => "pm",
            TurnKind::Ticket => "ticket",
            TurnKind::Design => "design",
            TurnKind::DesignQa => "design_qa",
            TurnKind::Desk => "desk",
        }
    }

    /// The `x-equipe-turn` value: [`TurnKind::label`], except a PM turn a
    /// platform note started (a monitor's notice, an operator's note, the
    /// weekly ask) reads `pm_note`, so the ledger tells it from the person
    /// talking to the PM. Only the label: the turn runs as any PM turn.
    pub fn ledger_label(self, platform_note: bool) -> &'static str {
        if self == TurnKind::Pm && platform_note { "pm_note" } else { self.label() }
    }

    /// The kind of a turn by who runs it and where.
    pub fn of(role: &str, on_ticket: bool, light_review: bool, woken: bool) -> TurnKind {
        if role == roles::PM {
            return if woken && !on_ticket { TurnKind::PmWake } else { TurnKind::Pm };
        }
        match (on_ticket, light_review, role == "designer") {
            (true, true, _) => TurnKind::DesignQa,
            (true, false, true) => TurnKind::Design,
            (true, false, false) => TurnKind::Ticket,
            (false, ..) => TurnKind::Desk,
        }
    }
}

/// A header value kept to a short, plain token: letters, digits and `-_.@`.
fn plain(value: &str) -> String {
    let kept: String = value.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@')).take(48).collect();
    if kept.is_empty() { "x".to_owned() } else { kept }
}

/// The `ANTHROPIC_CUSTOM_HEADERS` text for a turn: one `Name: Value` line per
/// header. `turn` is its [`TurnKind::ledger_label`].
pub fn headers(member: &str, role: &str, ticket: Option<u64>, turn: &str) -> String {
    let mut lines = vec![format!("x-equipe-member: {}", plain(member)), format!("x-equipe-role: {}", plain(role))];
    if let Some(ticket) = ticket {
        lines.push(format!("x-equipe-ticket: T-{ticket}"));
    }
    lines.push(format!("x-equipe-turn: {}", plain(turn)));
    lines.join("\n")
}

/// The header lines that say why a ticket's lane runs on its model, as the
/// ticket keeps it ([`TicketModel`], also logged per lane in the journal's
/// `model_choices`): its tier (`own`: its member's own model), who set it,
/// the reason shown, what the rules made of the ticket by itself, and the
/// names of its risk tags. Codes only — never the ticket's words or the
/// words that matched — so the ledger can split a tier's spend by cause.
pub fn tier_headers(m: &TicketModel) -> String {
    let word = |v: serde_json::Result<serde_json::Value>| v.ok().and_then(|v| v.as_str().map(plain)).unwrap_or_else(|| "x".to_owned());
    let mut lines = vec![
        format!("x-equipe-tier: {}", m.tier.map_or("own", ModelTier::code)),
        format!("x-equipe-tierby: {}", word(serde_json::to_value(m.by))),
        format!("x-equipe-reason: {}", word(serde_json::to_value(m.reason))),
    ];
    if let Some(c) = m.classified {
        lines.push(format!("x-equipe-classified: {}", word(serde_json::to_value(c))));
    }
    let mut risk: Vec<&str> = m.risk.iter().map(|r| r.code()).collect();
    risk.sort_unstable();
    risk.dedup();
    if !risk.is_empty() {
        lines.push(format!("x-equipe-risk: {}", risk.join(",")));
    }
    lines.join("\n")
}

/// The environment variable that names the ticket a member's run is on.
pub const TICKET_ENV: &str = "EQUIPE_TICKET";

/// [`TICKET_ENV`] for a run on `ticket`: `T-<n>`, the same token as the
/// `x-equipe-ticket` header, so tools the run starts can pass it on.
pub fn ticket_env(ticket: u64) -> (String, String) {
    (TICKET_ENV.to_owned(), format!("T-{ticket}"))
}

/// The Claude Code limits on its own tools' answers, as environment pairs.
/// Bash output in characters (Claude Code's default is 30000), MCP answers
/// in tokens (its default is 25000; equipe's own tools are cut at 10000).
pub fn output_caps() -> [(String, String); 2] {
    [("BASH_MAX_OUTPUT_LENGTH".to_owned(), "15000".to_owned()), ("MAX_MCP_OUTPUT_TOKENS".to_owned(), crate::tool_cap::MAX_TOOL_TOKENS.to_string())]
}

/// The effort of a lane that no tier or person gave one: medium for the
/// roles that build and check, where the work is routine once it is specified
/// (the ticket's tier decides whenever there is one). `None`: the engine's
/// own default stays — the PM's and the designer's thinking is the work.
pub fn lane_effort(role: &str, kind: TurnKind) -> Option<&'static str> {
    match (kind, role) {
        (TurnKind::Ticket, r) if r != roles::PM && r != "designer" => Some("medium"),
        _ => None,
    }
}

/// Claude Code's built-in tools a member's turn never uses: left out of the
/// turn (`--disallowedTools`), so their descriptions are not resent with every
/// call. A name this Claude Code doesn't have is ignored. The Artifact tools
/// come with some people's own Claude accounts, not with equipe's: on one,
/// they were 12.5k of a member's 51k-token first call.
pub const UNUSED_TOOLS: [&str; 16] = [
    "CronCreate", "CronDelete", "CronList", "DesignSync", "EnterWorktree", "ExitWorktree", "NotebookEdit", "PushNotification", "RemoteTrigger", "ReportFindings", "ScheduleWakeup", "Workflow", "McpTaskCheck",
    "Artifact", "ArtifactComments", "ArtifactData",
];

/// How long Claude Code keeps a conversation's prompt cache when it is told
/// to keep it an hour.
pub const CACHE_HOUR: u64 = 60 * 60;
/// And when told 5 minutes.
pub const CACHE_SHORT: u64 = 5 * 60;

/// Claude Code's prompt-cache lifetime for a turn of `kind`, as environment
/// pairs: an hour for the PM and a member's desk, whose turns come minutes
/// apart in one long conversation; nothing (Claude Code's 5 minutes on an API
/// key) for lanes, whose calls come seconds apart. Subagents keep 5 minutes
/// either way: they are short and done before a cache would matter.
///
/// `idle` is how long the member has been without a turn, in seconds, by the
/// wall clock, and `last_short` whether its last turn's cache was written for
/// 5 minutes (`None`/`false` when unknown). Past [`CACHE_HOUR`] the cache is
/// gone and this turn writes the whole conversation again whatever its
/// lifetime; the next wake rarely comes in the window where an hour's write
/// would pay, so that turn keeps 5 minutes. A turn within [`CACHE_SHORT`] of
/// one that kept 5 minutes keeps 5 minutes too: an hour's request would not
/// read what that one wrote. Every other PM and desk turn keeps the hour.
pub fn cache_ttl(kind: TurnKind, idle: Option<u64>, last_short: bool) -> Vec<(String, String)> {
    cache_env(short_cache(kind, idle, last_short))
}

/// Whether a turn of `kind` keeps its cache 5 minutes (`Some(true)`), an hour
/// (`Some(false)`), or Claude Code's own (`None`, lanes): [`cache_ttl`]'s choice.
pub fn short_cache(kind: TurnKind, idle: Option<u64>, last_short: bool) -> Option<bool> {
    match kind {
        TurnKind::Pm | TurnKind::PmWake | TurnKind::Desk => Some(idle.is_some_and(|s| s > CACHE_HOUR || (last_short && s <= CACHE_SHORT))),
        TurnKind::Ticket | TurnKind::Design | TurnKind::DesignQa => None,
    }
}

/// The model Claude Code's small-model work runs on, behind the gateway.
pub const SMALL_MODEL: &str = "claude-haiku-5-5";
/// Claude Code's variables for its small model: the current one, and the one
/// older versions read.
pub const SMALL_MODEL_VARS: [&str; 2] = ["ANTHROPIC_DEFAULT_HAIKU_MODEL", "ANTHROPIC_SMALL_FAST_MODEL"];

/// Claude Code's small model for a turn on the gateway, as environment pairs:
/// [`SMALL_MODEL`] for each of [`SMALL_MODEL_VARS`] that `set` says isn't set
/// already (by the turn or the machine), so a choice made elsewhere stays.
pub fn small_model(set: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    SMALL_MODEL_VARS.iter().filter(|v| !set(v)).map(|v| ((*v).to_owned(), SMALL_MODEL.to_owned())).collect()
}

/// The model a lane's subagents run on when it names none for one: the
/// standard tier's ([`crate::tiers::target`]) for a builder's or checker's
/// lane on Opus, as an environment pair; nothing for the PM and the designer
/// (their side work is judgment: research, critique), for a lane already on a
/// cheaper model, for a ticket whose model the person chose (`person`), and
/// off the board. The lane can still name a model for a subagent that needs
/// more (the Agent tool's own `model`).
pub fn subagent_model(kind: TurnKind, role: &str, lane_model: Option<&str>, person: bool) -> Vec<(String, String)> {
    let builder = kind == TurnKind::Ticket && role != roles::PM && role != "designer";
    let on_opus = lane_model.is_some_and(|m| crate::models::family(m).is_some_and(|f| f.alias == "opus"));
    if builder && on_opus && !person {
        let (standard, _) = crate::tiers::target(equipe_protocol::tiers::ModelTier::Standard, equipe_protocol::Engine::Claude);
        vec![(SUBAGENT_MODEL_ENV.to_owned(), standard.to_owned())]
    } else {
        Vec::new()
    }
}

/// Claude Code's model for subagents that name none.
pub const SUBAGENT_MODEL_ENV: &str = "CLAUDE_CODE_SUBAGENT_MODEL";

/// The engine conversation a turn goes on, as its cache lifetime is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conversation {
    /// None to resume: a new engine conversation, with nothing of it in the
    /// cache. `refreshed`: equipe started this desk's conversation over —
    /// gone cold, full or asked (`refresh_desk`), or at its context budget
    /// (`rotate_context`) — and no turn has begun on it yet, a daemon stop
    /// between included ([`fresh_turn_key`]). `cut`: a new conversation's
    /// turn begun earlier at this desk with no turn since in a conversation
    /// of its own name — one the daemon stopped before the engine named it —
    /// its cache was 5 minutes, and how long ago it began.
    Fresh { refreshed: bool, cut: Option<(bool, u64)> },
    /// One resumed, and how its own last turn kept the cache when known: its
    /// cache was 5 minutes, how long ago that turn ended — or began, if it
    /// never ended — and whether it never ended.
    Resumed(Option<(bool, u64, bool)>),
}

/// Desk `session`'s marker in the journal's cache rows, for a conversation
/// the engine hasn't named yet: written closed as equipe starts the desk over
/// (`Journal::start_desk_over`), open as a new conversation's turn begins
/// (`Journal::cache_turn_began`); dropped as that turn ends ([`FreshMarks`]
/// says whether the marker is still that turn's) or as a turn goes on in a
/// conversation of its own name.
pub fn fresh_turn_key(session: impl std::fmt::Display) -> String {
    format!("fresh:{session}")
}

/// Which turn wrote each desk's open [`fresh_turn_key`] marker, so a turn's
/// end drops the marker only while it is still that turn's: an earlier
/// turn's end, handled after a later turn began on the same desk, leaves the
/// later one's in place for a daemon stop to find.
#[derive(Debug, Default)]
pub struct FreshMarks {
    last: u64,
    owner: std::collections::HashMap<u64, u64>,
}

impl FreshMarks {
    /// A new conversation's turn began on desk `session`, writing its
    /// marker: the turn's mark, to hand back as it ends.
    pub fn began(&mut self, session: u64) -> u64 {
        self.last += 1;
        self.owner.insert(session, self.last);
        self.last
    }

    /// The turn marked `mark` on desk `session` ended: whether the marker is
    /// still its own, to drop.
    pub fn ended(&mut self, session: u64, mark: u64) -> bool {
        let own = self.owner.get(&session) == Some(&mark);
        if own {
            self.owner.remove(&session);
        }
        own
    }

    /// Desk `session` went on in a conversation of its own name: its marker
    /// is dropped, no turn's any more.
    pub fn resumed(&mut self, session: u64) {
        self.owner.remove(&session);
    }
}

/// [`short_cache`] for a turn on `conversation`. A conversation's cache is
/// its own: the member's other conversations (the PM has one per project and
/// one for the team) say nothing of it, so the member's last turn (`idle`,
/// `last_short`) is only the fallback for a resumed conversation with no turn
/// kept yet, and for a new one within the hour that equipe didn't just start
/// over. A conversation equipe started over keeps the hour.
///
/// An hour's request doesn't read what was written for 5 minutes, so while a
/// 5-minute write may still be there the turn keeps 5 minutes. A turn that
/// began and never ended (its daemon swapped mid-turn, as an engine update on
/// waking does) may have called the model until moments ago: after it, 5
/// minutes too, up to an hour — a 5-minute write that turns out to be gone
/// costs less than an hour's, so nothing is lost either way.
pub fn conversation_short_cache(kind: TurnKind, conversation: Conversation, idle: Option<u64>, last_short: bool) -> Option<bool> {
    match conversation {
        Conversation::Resumed(Some((short, since, open))) => {
            if short && (since <= CACHE_SHORT || (open && since <= CACHE_HOUR)) && short_cache(kind, Some(since), true).is_some() {
                return Some(true);
            }
            short_cache(kind, Some(since), short)
        }
        Conversation::Resumed(None) => short_cache(kind, idle, last_short),
        // A turn at this desk cut off within the hour: what it asked for, as after any turn that never ended.
        Conversation::Fresh { cut: Some((short, since)), .. } if since <= CACHE_HOUR => conversation_short_cache(kind, Conversation::Resumed(Some((short, since, true))), idle, last_short),
        // Started over: whatever the member's other conversations wrote moments ago, this one is
        // written whole now, and its next turn reads it within the hour. On 5 minutes, a wake 6 to
        // 59 minutes on found it gone and wrote it all again.
        Conversation::Fresh { refreshed: true, .. } => short_cache(kind, None, false),
        // Right after the member's 5-minute turn, 5 minutes still: an hour's request wouldn't
        // read what that turn left. Past the hour nothing is left to read, and how long the
        // member was away says nothing of when this conversation's next turn comes: the hour.
        Conversation::Fresh { .. } => short_cache(kind, idle.filter(|&s| s <= CACHE_HOUR), last_short),
    }
}

/// The environment for a [`short_cache`] choice.
pub fn cache_env(short: Option<bool>) -> Vec<(String, String)> {
    match short {
        Some(short) => vec![
            ("CLAUDE_CODE_PROMPT_CACHE_TTL".to_owned(), if short { "5m" } else { "1h" }.to_owned()),
            ("CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL".to_owned(), "5m".to_owned()),
        ],
        None => Vec::new(),
    }
}

/// The `ANTHROPIC_CUSTOM_HEADERS` lines that let the ledger tell a cold call's
/// cause: which engine conversation it is (a short hash of its id, never the
/// id; `new` for one not started yet) and the cache lifetime asked for.
pub fn cache_headers(conversation: Option<&str>, short: Option<bool>) -> String {
    let conv = conversation.map_or_else(|| "new".to_owned(), |c| format!("{:08x}", fnv(c) as u32));
    let mut lines = vec![format!("x-equipe-conv: {conv}")];
    if let Some(short) = short {
        lines.push(format!("x-equipe-ttl: {}", if short { "5m" } else { "1h" }));
    }
    lines.join("\n")
}

/// FNV-1a: a stable hash across builds (std's isn't).
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// `existing` custom headers with `added` after them: nothing the person or
/// the machine already set is dropped.
pub fn merged(existing: Option<&str>, added: &str) -> String {
    match existing.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => format!("{e}\n{added}"),
        None => added.to_owned(),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn direct_building_is_a_switch_on_a_hosted_team_and_wakes_say_why() {
        assert!(direct_said(Some("1")) && direct_said(None) && direct_said(Some("")), "on unless said off");
        assert!(!direct_said(Some("0")) && !direct_said(Some(" off ")));
        assert_eq!(direct_pm_model(true, true, false), Some("sonnet"));
        assert_eq!(direct_pm_model(true, true, true), None, "the person's choice stands");
        assert_eq!(direct_pm_model(false, true, false), None);
        assert_eq!(wake_cause("[equipe self-watch] nothing moved"), "self_watch");
        assert_eq!(wake_cause("[equipe: T-4 is handed in and ready for you. Check it]"), "ready_to_accept");
        assert_eq!(wake_cause("[equipe: main is red: the build fails]"), "failure");
        assert_eq!(wake_cause("[Routine · Weekly check-in] look at the week"), "routine");
        assert_eq!(wake_cause("[equipe: the first version of what the person asked for (T-3) is live at https://a.example, and its checks passed]"), "first_live");
        for c in ["self_watch", "first_live", "waiting_person", "ready_to_accept", "hand_in", "landed", "failure", "review", "routine", "briefing", "other"] {
            assert!(c.len() <= 32 && c.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_'), "the gateway keeps [a-z_]{{1,32}}: {c}");
        }
    }
    use super::*;

    #[test]
    fn the_cheap_builder_is_off_unless_said_on_and_a_teams_file_wins_over_the_fleet() {
        assert!(!cheap_builder_said(None, None), "today's behaviour unless turned on");
        assert!(!cheap_builder_said(Some("nonsense"), Some("")));
        assert!(cheap_builder_said(None, Some("1")), "the fleet's default");
        assert!(cheap_builder_said(Some("on\n"), Some("0")), "one team turned on under a fleet that is off");
        assert!(!cheap_builder_said(Some("0"), Some("1")), "one team kept off under a fleet that is on");
        assert!(cheap_builder_said(Some("?"), Some("yes")), "a file that says neither leaves it to the fleet");
    }

    #[test]
    fn levers_are_off_unless_switched_and_say_so_in_the_ledger() {
        // The same switch as the cheap builder's: a team's file wins over the fleet, off when neither says.
        assert!(!cheap_builder_said(None, None));
        for l in Lever::ALL {
            assert!(l.code().len() <= 24 && l.code().chars().all(|c| c.is_ascii_lowercase() || c == '_'), "the gateway keeps its own list: {}", l.code());
            assert!(l.env().starts_with("EQUIPE_") && l.file().starts_with(".equipe-"));
        }
        assert_eq!(lever_header(&[]), None);
        assert_eq!(lever_header(&[Lever::ToolsLoaded, Lever::EarlyCompact]).as_deref(), Some("x-equipe-lever: tools_loaded,early_compact"));
        assert_eq!(lever_header(&[Lever::PmQuiet]).as_deref(), Some("x-equipe-lever: pm_quiet"));
    }

    #[test]
    fn one_writer_is_its_own_switch_tags_its_helpers_and_keeps_explore_and_plan_on_a_builders_lane() {
        assert_eq!((Lever::OneWriter.code(), Lever::OneWriter.env(), Lever::OneWriter.file()), ("one_writer", "EQUIPE_ONE_WRITER", ".equipe-one-writer"));
        assert_eq!(helper_header("security"), "x-equipe-helper: security");
        assert_eq!(helper_header("qa; rm"), "x-equipe-helper: qarm", "a plain token only");
        let lane = one_writer_lane_env();
        assert!(!lane.iter().any(|(k, _)| k == NO_EXPLORE_PLAN), "{lane:?}");
        assert_eq!(lane.len(), direct_lane_env().len() - 1, "everything else of a direct lane stays");
        assert!(direct_lane_env().iter().any(|(k, _)| k == NO_EXPLORE_PLAN), "off: as it always was");
        assert_eq!(lever_header(&[Lever::OneWriter]).as_deref(), Some("x-equipe-lever: one_writer"));
    }

    #[test]
    fn lean_is_its_own_switch_per_role_and_only_the_pm_desk_and_qa_tickets_are_eligible() {
        assert_eq!((Lever::LeanPm.code(), Lever::LeanPm.env(), Lever::LeanPm.file()), ("lean_pm", "EQUIPE_LEAN_PM", ".equipe-lean-pm"));
        assert_eq!((Lever::LeanQa.code(), Lever::LeanQa.env(), Lever::LeanQa.file()), ("lean_qa", "EQUIPE_LEAN_QA", ".equipe-lean-qa"));
        let base = LeanFacts { role: "pm", on_ticket: false, lite: false, direct: true, claude: true, gateway: true, member_tools: true, direct_builder_lane: false };
        assert_eq!(lean_role_for(&base), Some(LeanRole::Pm), "the PM's desk: a person's turn, a wake and a note alike");
        assert_eq!(lean_role_for(&LeanFacts { on_ticket: true, ..base }), None, "the PM's own ticket");
        let qa = LeanFacts { role: "qa", on_ticket: true, ..base };
        assert_eq!(lean_role_for(&qa), Some(LeanRole::Qa));
        assert_eq!(lean_role_for(&LeanFacts { on_ticket: false, ..qa }), None, "QA's desk");
        assert_eq!(lean_role_for(&LeanFacts { lite: true, ..qa }), None, "light design QA");
        for role in ["designer", "engineer", "frontend", "backend", "mobile", "security", "marketing", "data", "custom-x"] {
            for on_ticket in [false, true] {
                assert_eq!(lean_role_for(&LeanFacts { role, on_ticket, ..base }), None, "{role} on ticket {on_ticket}");
            }
        }
        for not in [
            LeanFacts { direct: false, ..base },
            LeanFacts { claude: false, ..base },
            LeanFacts { gateway: false, ..base },
            LeanFacts { member_tools: false, ..base },
            LeanFacts { direct_builder_lane: true, ..qa },
            LeanFacts { direct: false, ..qa },
            LeanFacts { claude: false, ..qa },
            LeanFacts { gateway: false, ..qa },
            LeanFacts { member_tools: false, ..qa },
        ] {
            assert_eq!(lean_role_for(&not), None, "{not:?}");
        }
    }

    #[test]
    fn lean_begins_only_with_a_new_conversation_and_ends_with_one_hand_off() {
        let pm = Some(LeanRole::Pm);
        let lean = Profile::Lean(LeanRole::Pm);
        // A new conversation takes what holds.
        assert_eq!(profile_step(Kept::Fresh, pm), Step::Go(lean));
        assert_eq!(profile_step(Kept::Fresh, None), Step::Go(Profile::Full));
        // Switched on while a full conversation is open: it stays full, untagged, until it ends by itself.
        assert_eq!(profile_step(Kept::Legacy, pm), Step::Go(Profile::Full), "begun before profiles were kept");
        assert_eq!(profile_step(Kept::Known(Profile::Full), pm), Step::Go(Profile::Full));
        // A lean one goes on lean while lean holds for it.
        assert_eq!(profile_step(Kept::Known(lean), pm), Step::Go(lean));
        // Switched off, or no longer eligible: never resumed as if full — one hand-off to a fresh conversation.
        assert_eq!(profile_step(Kept::Known(lean), None), Step::HandOff);
        assert_eq!(profile_step(Kept::Known(lean), Some(LeanRole::Qa)), Step::HandOff, "another role's lean");
        assert_eq!(profile_step(Kept::Unknown, pm), Step::HandOff, "a version this release doesn't know");
        assert_eq!(profile_step(Kept::Unknown, None), Step::HandOff);
        // Kept codes read back; another version or code doesn't.
        assert_eq!(Profile::read("full", 0), Some(Profile::Full));
        assert_eq!(Profile::read(lean.code(), LEAN_VERSION), Some(lean));
        assert_eq!(Profile::read("lean_qa", LEAN_VERSION), Some(Profile::Lean(LeanRole::Qa)));
        assert_eq!(Profile::read("lean_pm", LEAN_VERSION + 1), None);
        assert_eq!(Profile::read("lean_security", LEAN_VERSION), None);
    }

    #[test]
    fn a_turn_says_each_lever_once_and_lean_only_when_it_runs_lean() {
        let lean_qa = Profile::Lean(LeanRole::Qa);
        assert_eq!(turn_levers(&[Lever::ToolsLoaded, Lever::EarlyCompact], false, lean_qa), vec![Lever::ToolsLoaded, Lever::EarlyCompact, Lever::LeanQa]);
        assert_eq!(turn_levers(&[], true, Profile::Lean(LeanRole::Pm)), vec![Lever::PmQuiet, Lever::LeanPm]);
        assert_eq!(turn_levers(&[], true, Profile::Full), vec![Lever::PmQuiet], "lean asked for but not run: untagged");
        assert_eq!(turn_levers(&[Lever::EarlyCompact, Lever::EarlyCompact], false, Profile::Full), vec![Lever::EarlyCompact], "each once");
        assert!(turn_levers(&[], false, Profile::Full).is_empty());
        assert_eq!(lever_header(&turn_levers(&[Lever::ToolsLoaded], false, lean_qa)).as_deref(), Some("x-equipe-lever: tools_loaded,lean_qa"));
    }

    #[test]
    fn a_lane_preloads_only_the_board_tools_it_uses_on_nearly_every_ticket() {
        for role in ["engineer", "frontend", "backend", "mobile", "qa", "security"] {
            let names = preloaded_tools(role);
            assert!(!names.is_empty(), "{role}");
            let mut tools = crate::board::tools_for(role);
            for name in names {
                assert!(tools.iter().any(|t| t["name"] == *name), "{role} has no {name}");
            }
            mark_preloaded(role, &mut tools);
            let marked: Vec<&str> = tools.iter().filter(|t| t["_meta"][ALWAYS_LOAD] == true).filter_map(|t| t["name"].as_str()).collect();
            assert_eq!(marked.len(), names.len(), "{role}: {marked:?}");
            // Few on purpose: a small part of the board's list, which is re-read on every call.
            let all = serde_json::to_string(&tools).unwrap().len();
            let kept: usize = tools.iter().filter(|t| t["_meta"][ALWAYS_LOAD] == true).map(|t| serde_json::to_string(t).unwrap().len()).sum();
            assert!(kept * 4 < all, "{role}: {kept} of {all} characters loaded up front");
        }
        assert!(preloaded_tools("pm").is_empty(), "the PM's conversation is not a lane");
        assert!(preloaded_tools("designer").is_empty(), "a designer's lane is its own kind (design), left as it is");
    }

    #[test]
    fn lane_levers_shape_builders_and_checkers_lanes_only() {
        let all = |_| true;
        assert_eq!(lane_levers(TurnKind::Ticket, "engineer", all), vec![Lever::ToolsLoaded, Lever::EarlyCompact]);
        assert_eq!(lane_levers(TurnKind::Ticket, "qa", all), vec![Lever::ToolsLoaded, Lever::EarlyCompact]);
        assert_eq!(lane_levers(TurnKind::Ticket, "engineer", |l| l == Lever::EarlyCompact), vec![Lever::EarlyCompact]);
        assert!(lane_levers(TurnKind::Ticket, "engineer", |_| false).is_empty(), "off: nothing changes");
        for kind in [TurnKind::Pm, TurnKind::PmWake, TurnKind::Desk, TurnKind::Design, TurnKind::DesignQa] {
            assert!(lane_levers(kind, "engineer", all).is_empty(), "{kind:?}");
        }
        assert_eq!(early_compact_env(), ("CLAUDE_CODE_AUTO_COMPACT_WINDOW".to_owned(), "100000".to_owned()));
    }

    #[test]
    fn a_wake_is_told_by_its_own_words_not_the_briefing_riding_with_it() {
        let briefing = "[equipe: since your last turn —\n- T-3 handed in: the booking form\n- T-4 landed]\n\n";
        assert_eq!(turn_wake_cause(&format!("{briefing}[Routine · Weekly check-in] look at the week")), "routine");
        assert_eq!(turn_wake_cause(&format!("{briefing}[equipe: main is red: the build fails]")), "failure");
        assert_eq!(turn_wake_cause(briefing), "briefing");
        assert_eq!(turn_wake_cause("[equipe: T-4 is handed in and ready for you. Check it]"), "ready_to_accept");
        assert_eq!(turn_wake_cause(&format!("[equipe: previewing x]\n\n{briefing}[equipe self-watch] stalled")), "self_watch");
        // Before: the hand-in in the briefing was taken as the cause.
        assert_eq!(wake_cause(&format!("{briefing}[Routine · Weekly check-in]")), "hand_in");
    }

    #[test]
    fn the_ticket_env_matches_the_header() {
        assert_eq!(ticket_env(30), ("EQUIPE_TICKET".to_owned(), "T-30".to_owned()));
        assert!(headers("m", "frontend", Some(30), TurnKind::Ticket.label()).contains(&format!("x-equipe-ticket: {}", ticket_env(30).1)));
    }

    #[test]
    fn side_work_of_an_opus_builder_runs_on_the_standard_model() {
        let on = |kind, role, model: Option<&str>, person| subagent_model(kind, role, model, person);
        let sonnet = vec![(SUBAGENT_MODEL_ENV.to_owned(), "sonnet".to_owned())];
        assert_eq!(on(TurnKind::Ticket, "engineer", Some("opus"), false), sonnet);
        assert_eq!(on(TurnKind::Ticket, "qa", Some("claude-opus-5-5"), false), sonnet);
        assert_eq!(on(TurnKind::Ticket, "frontend", Some("opus[1m]"), false), sonnet);
        // A lane below Opus keeps its own; the person's choice is theirs.
        assert!(on(TurnKind::Ticket, "engineer", Some("sonnet"), false).is_empty());
        assert!(on(TurnKind::Ticket, "engineer", Some("haiku"), false).is_empty());
        assert!(on(TurnKind::Ticket, "engineer", None, false).is_empty());
        assert!(on(TurnKind::Ticket, "engineer", Some("opus"), true).is_empty());
        // The PM's and the designer's side work is judgment, and desks are off the board.
        assert!(on(TurnKind::Pm, "pm", Some("opus"), false).is_empty());
        assert!(on(TurnKind::Design, "designer", Some("opus"), false).is_empty());
        assert!(on(TurnKind::Ticket, "designer", Some("opus"), false).is_empty());
        assert!(on(TurnKind::Desk, "engineer", Some("opus"), false).is_empty());
        assert!(on(TurnKind::DesignQa, "designer", Some("opus"), false).is_empty());
    }

    #[test]
    fn the_profile_is_credits_only() {
        assert!(is_credits(Some("credits")));
        assert!(is_credits(Some(" Credits ")));
        assert!(!is_credits(Some("own")));
        assert!(!is_credits(None));
    }

    #[test]
    fn turn_kinds_by_who_and_where() {
        assert_eq!(TurnKind::of("pm", false, false, true), TurnKind::PmWake);
        assert_eq!(TurnKind::of("pm", false, false, false), TurnKind::Pm);
        assert_eq!(TurnKind::of("frontend", true, false, false), TurnKind::Ticket);
        assert_eq!(TurnKind::of("designer", true, false, false), TurnKind::Design);
        assert_eq!(TurnKind::of("designer", true, true, false), TurnKind::DesignQa);
        assert_eq!(TurnKind::of("backend", false, false, false), TurnKind::Desk);
    }

    #[test]
    fn headers_are_plain_tokens() {
        let h = headers("front end\nx-evil: 1", "frontend", Some(7), TurnKind::Ticket.label());
        assert_eq!(h, "x-equipe-member: frontendx-evil1\nx-equipe-role: frontend\nx-equipe-ticket: T-7\nx-equipe-turn: ticket");
        assert_eq!(h.lines().count(), 4, "no value can add a header");
        let desk = headers("pm", "pm", None, TurnKind::PmWake.label());
        assert!(!desk.contains("ticket"));
        assert!(desk.ends_with("x-equipe-turn: pm_wake"));
        assert!(plain("").starts_with('x'));
    }

    #[test]
    fn a_pm_turn_a_platform_note_started_is_told_from_the_persons_in_the_ledger_only() {
        // The person talking to the PM, and a monitor's or operator's note setting it going: the same kind of turn
        // (the same cache lifetime, effort and tools), two values in the ledger.
        assert_eq!(TurnKind::Pm.ledger_label(false), "pm");
        assert_eq!(TurnKind::Pm.ledger_label(true), "pm_note");
        let person = headers("pm", "pm", None, TurnKind::Pm.ledger_label(false));
        let note = headers("pm", "pm", None, TurnKind::Pm.ledger_label(true));
        assert!(person.ends_with("x-equipe-turn: pm") && note.ends_with("x-equipe-turn: pm_note"), "{person} / {note}");
        assert_ne!(person, note);
        // Every other kind keeps its own label: a wake stays a wake, a lane a lane.
        for kind in [TurnKind::PmWake, TurnKind::Ticket, TurnKind::Design, TurnKind::DesignQa, TurnKind::Desk] {
            assert_eq!(kind.ledger_label(true), kind.label());
        }
        // The gateway keeps a turn tag of [a-z_]{1,24}.
        assert!("pm_note".len() <= 24 && "pm_note".chars().all(|c| c.is_ascii_lowercase() || c == '_'));
    }

    /// The header lines as name -> value.
    fn tier_lines(m: &TicketModel) -> std::collections::BTreeMap<String, String> {
        tier_headers(m).lines().map(|l| l.split_once(": ").map(|(k, v)| (k.to_owned(), v.to_owned())).expect(l)).collect()
    }

    #[test]
    fn a_lanes_tier_and_why_go_to_the_ledger_as_codes_on_a_new_lane_and_a_reclassified_one() {
        use crate::tiers::{self as rules, Member, Work};
        use equipe_protocol::tiers::ModelChoice;
        let member = Member { engine: equipe_protocol::Engine::Claude, model: Some("sonnet"), effort: None, catalog: &[], person: false };
        let work = |title: &'static str, body: &'static str| Work {
            role: "engineer",
            kind: equipe_protocol::TicketKind::Code,
            title,
            body,
            label: None,
            design_qa: false,
            qa_tier: None,
            edits: true,
            hosted: true,
            direct: true,
            cheap: false,
        };
        // A new lane: its words carry the sign-in risk, so the rules put it on the deep tier.
        let body = "People sign in with a magic link and see their own bookings.";
        let first = rules::choose(None, rules::rule(&work("Add sign-in with email", body)).as_ref(), &member, ModelChoice::QualityFirst).ticket;
        let h = tier_lines(&first);
        assert_eq!(h["x-equipe-tier"], "deep");
        assert_eq!(h["x-equipe-tierby"], "rule");
        assert_eq!(h["x-equipe-reason"], "risk");
        assert_eq!(h["x-equipe-classified"], "risk");
        assert_eq!(h["x-equipe-risk"], "auth");
        // Never the ticket's words or the words that matched.
        let all = tier_headers(&first);
        for word in ["sign", "magic", "booking", "email"] {
            assert!(!all.contains(word), "{all}");
        }
        // Its next lane, read again from the words as they are now (the body was rewritten): the ledger gets the new
        // reading, not the first one's.
        let again = work("Update the README", "Say how to run the tests.");
        let next = rules::choose(Some(&first), rules::rule(&again).as_ref(), &member, ModelChoice::QualityFirst).ticket;
        let h = tier_lines(&next);
        assert_eq!(h["x-equipe-tier"], next.tier.unwrap().code());
        assert_ne!(h["x-equipe-tier"], "deep", "{next:?}");
        assert_eq!(h["x-equipe-classified"], "docs");
        assert!(!h.contains_key("x-equipe-risk"), "no risk tag on the new reading");
        // Raised after it came back wrong: who and why change, what the rules made of it stays.
        let up = rules::step_up(&next).expect("one step up");
        let h = tier_lines(&up);
        assert_eq!(h["x-equipe-tierby"], "escalation");
        assert_eq!(h["x-equipe-reason"], "escalated");
        assert_eq!(h["x-equipe-classified"], "docs");
        // The member's own model, whose strength equipe can't tell.
        let own = TicketModel { tier: None, reason: equipe_protocol::tiers::TierReason::MemberOwn, ..TicketModel::default() };
        let h = tier_lines(&own);
        assert_eq!((h["x-equipe-tier"].as_str(), h["x-equipe-reason"].as_str()), ("own", "member_own"));
        assert!(!h.contains_key("x-equipe-classified") && !h.contains_key("x-equipe-risk"));
    }

    #[test]
    fn tier_headers_are_lines_the_gateway_keeps() {
        use equipe_protocol::tiers::{RiskTag, TierReason};
        let m = TicketModel {
            tier: Some(ModelTier::Deep),
            reason: TierReason::Risk,
            classified: Some(TierReason::ReadOnly),
            risk: vec![RiskTag::Release, RiskTag::Auth, RiskTag::Auth, RiskTag::Concurrency],
            ..TicketModel::default()
        };
        let h = tier_headers(&m);
        assert_eq!(h.lines().count(), 5, "{h}");
        assert!(h.contains("x-equipe-risk: auth,concurrency,release"), "sorted, once each: {h}");
        assert!(h.contains("x-equipe-classified: read_only"));
        for line in h.lines() {
            let (name, value) = line.split_once(": ").unwrap();
            assert!(name.starts_with("x-equipe-") && name.chars().all(|c| c.is_ascii_lowercase() || c == '-'), "{name}");
            // The gateway's patterns (platform/src/gateway.js TAG_RE): [a-z_]{1,24}, or tag names joined by commas.
            assert!(!value.is_empty() && value.len() <= 64 && value.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c == ','), "{line}");
        }
    }

    /// The gateway keeps a tier tag only when it is one of these words (platform/src/gateway.js TIERS, TIER_BY,
    /// TIER_REASONS, RISK_TAGS): a new tier, cause, reason or risk tag fails here until both lists have it.
    #[test]
    fn every_tier_tag_this_build_can_send_is_a_word_the_gateway_keeps() {
        use equipe_protocol::tiers::{RiskTag, TierBy, TierReason};
        let word = |v: serde_json::Value| v.as_str().unwrap().to_owned();
        let tiers: Vec<_> = ModelTier::ALL.iter().map(|t| t.code().to_owned()).chain(["own".to_owned()]).collect();
        assert_eq!(tiers, ["light", "standard", "strong", "deep", "max", "own"]);
        // Every variant, by a match the compiler checks is whole.
        let by = |b: TierBy| match b {
            TierBy::Rule | TierBy::Person | TierBy::Escalation => word(serde_json::to_value(b).unwrap()),
        };
        assert_eq!([TierBy::Rule, TierBy::Person, TierBy::Escalation].map(by), ["rule", "person", "escalation"]);
        let reason = |r: TierReason| match r {
            TierReason::Code
            | TierReason::Risk
            | TierReason::Broad
            | TierReason::Design
            | TierReason::DesignQa
            | TierReason::Review
            | TierReason::Pm
            | TierReason::Task
            | TierReason::Action
            | TierReason::Docs
            | TierReason::Small
            | TierReason::ReadOnly
            | TierReason::MemberFloor
            | TierReason::MemberOwn
            | TierReason::Escalated
            | TierReason::Person
            | TierReason::Other => word(serde_json::to_value(r).unwrap()),
        };
        let reasons = [
            TierReason::Code,
            TierReason::Risk,
            TierReason::Broad,
            TierReason::Design,
            TierReason::DesignQa,
            TierReason::Review,
            TierReason::Pm,
            TierReason::Task,
            TierReason::Action,
            TierReason::Docs,
            TierReason::Small,
            TierReason::ReadOnly,
            TierReason::MemberFloor,
            TierReason::MemberOwn,
            TierReason::Escalated,
            TierReason::Person,
            TierReason::Other,
        ];
        let gateway = ["code", "risk", "broad", "design", "design_qa", "review", "pm", "task", "action", "docs", "small", "read_only", "member_floor", "member_own", "escalated", "person", "other"];
        assert_eq!(reasons.map(reason), gateway);
        let risk = |r: RiskTag| match r {
            RiskTag::Auth | RiskTag::Payments | RiskTag::Migration | RiskTag::Security | RiskTag::Concurrency | RiskTag::Release | RiskTag::Other => r.code(),
        };
        let risks: Vec<_> = RiskTag::ALL.into_iter().chain([RiskTag::Other]).map(risk).collect();
        assert_eq!(risks, ["auth", "payments", "migration", "security", "concurrency", "release", "other"]);
    }

    #[test]
    fn headers_keep_what_was_already_set() {
        assert_eq!(merged(None, "a: 1"), "a: 1");
        assert_eq!(merged(Some("  "), "a: 1"), "a: 1");
        assert_eq!(merged(Some("b: 2"), "a: 1"), "b: 2\na: 1");
    }

    #[test]
    fn only_building_lanes_get_an_explicit_effort() {
        assert_eq!(lane_effort("frontend", TurnKind::Ticket), Some("medium"));
        assert_eq!(lane_effort("qa", TurnKind::Ticket), Some("medium"));
        assert_eq!(lane_effort("designer", TurnKind::Design), None);
        assert_eq!(lane_effort("designer", TurnKind::Ticket), None);
        assert_eq!(lane_effort("pm", TurnKind::Pm), None);
        assert_eq!(lane_effort("pm", TurnKind::PmWake), None);
    }

    #[test]
    fn only_sparse_conversations_keep_the_cache_an_hour() {
        for kind in [TurnKind::Pm, TurnKind::PmWake, TurnKind::Desk] {
            for (idle, last_short) in [(None, false), (None, true), (Some(0), false), (Some(20 * 60), false), (Some(CACHE_HOUR), false), (Some(CACHE_SHORT + 1), true), (Some(CACHE_HOUR), true)] {
                let env = cache_ttl(kind, idle, last_short);
                assert_eq!(ttl(&env).as_deref(), Some("1h"), "{kind:?} after {idle:?}, last short: {last_short}");
                assert!(env.contains(&("CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL".to_owned(), "5m".to_owned())), "{kind:?}: subagents stay on 5 minutes");
            }
        }
        for kind in [TurnKind::Ticket, TurnKind::Design, TurnKind::DesignQa] {
            assert!(cache_ttl(kind, None, false).is_empty(), "{kind:?}: lanes call every few seconds and keep Claude Code's 5 minutes");
            assert!(cache_ttl(kind, Some(10 * CACHE_HOUR), true).is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn a_conversation_keeps_the_lifetime_its_own_cache_was_written_for() {
        let short = |conv, idle, last_short| conversation_short_cache(TurnKind::PmWake, Conversation::Resumed(conv), idle, last_short);
        // Seconds after its own 5-minute turn: 5 minutes, whatever the member's other conversation did last.
        assert_eq!(short(Some((true, 25, false)), Some(5), false), Some(true));
        // A turn cut by a daemon swap 20 minutes after it began, 5 minutes: it may have called until just now.
        assert_eq!(short(Some((true, 20 * 60, true)), Some(5), false), Some(true));
        // Its 5-minute turn ended long enough ago that the cache is gone: back to the hour.
        assert_eq!(short(Some((true, 20 * 60, false)), Some(5), true), Some(false));
        // Its last turn kept the hour: the hour, within it; past it, a fresh write at the 5-minute price.
        assert_eq!(short(Some((false, 30, false)), Some(5), true), Some(false));
        assert_eq!(short(Some((false, 2 * CACHE_HOUR, false)), Some(5), false), Some(true));
        assert_eq!(short(Some((true, 2 * CACHE_HOUR, true)), Some(5), false), Some(true));
        // Nothing kept of it yet: the member's last turn, as before.
        assert_eq!(short(None, Some(30), true), Some(true));
        assert_eq!(short(None, Some(30), false), Some(false));
        // Lanes keep Claude Code's own, whatever is known.
        assert_eq!(conversation_short_cache(TurnKind::Ticket, Conversation::Resumed(Some((true, 25, true))), Some(5), true), None);
    }

    /// Whether a turn `gap` seconds after one that kept `before` (5 minutes:
    /// `true`) and asking `now` writes the whole conversation again: the
    /// earlier write is gone, or an hour's request can't read a 5-minute one.
    fn cold(before: bool, gap: u64, now: bool) -> bool {
        gap > if before { CACHE_SHORT } else { CACHE_HOUR } || (before && !now)
    }

    /// A PM back after more than an hour away has its desk conversation
    /// started over (`refresh_desk`): nothing of it is cached, and its turn
    /// writes it all whatever lifetime it asks. Kept 5 minutes because the
    /// member's last turn was long ago, the next wake 6 to 59 minutes later
    /// found it gone and wrote it all again, at the hour's price.
    #[test]
    fn a_fresh_conversation_after_a_long_quiet_is_written_once_not_twice() {
        for kind in [TurnKind::Pm, TurnKind::PmWake, TurnKind::Desk] {
            for (idle, last_short) in [(Some(CACHE_HOUR + 1), false), (Some(3 * CACHE_HOUR), true), (Some(30 * CACHE_HOUR), false)] {
                let first = conversation_short_cache(kind, FRESH, idle, last_short).unwrap();
                assert!(!first, "{kind:?} after {idle:?}: a new conversation keeps the hour, so the next wake reads it");
                for gap in [6 * 60, 20 * 60, 59 * 60] {
                    // The next wake goes by what the fresh turn kept, as the runtime records it at its end.
                    let next = conversation_short_cache(kind, Conversation::Resumed(Some((first, gap, false))), Some(gap), false).unwrap();
                    assert!(!cold(first, gap, next), "{kind:?}: the wake {gap}s after a fresh turn reads its cache");
                }
            }
            // Within the hour it goes by the member's last turn, as before: right after a 5-minute
            // write, 5 minutes, so as to read it; otherwise the hour.
            assert_eq!(conversation_short_cache(kind, FRESH, Some(30), true), Some(true), "{kind:?}");
            assert_eq!(conversation_short_cache(kind, FRESH, Some(20 * 60), true), Some(false), "{kind:?}");
            assert_eq!(conversation_short_cache(kind, FRESH, None, false), Some(false), "{kind:?}");
        }
        // A resumed conversation back after its own cache is gone still writes at the 5-minute price,
        // and one with nothing kept yet still goes by the member's last turn.
        assert_eq!(conversation_short_cache(TurnKind::PmWake, Conversation::Resumed(Some((false, 2 * CACHE_HOUR, false))), None, false), Some(true));
        assert_eq!(conversation_short_cache(TurnKind::PmWake, Conversation::Resumed(None), Some(2 * CACHE_HOUR), false), Some(true));
        // Lanes keep Claude Code's own.
        assert_eq!(conversation_short_cache(TurnKind::Ticket, FRESH, Some(2 * CACHE_HOUR), false), None);
        assert_eq!(conversation_short_cache(TurnKind::Ticket, Conversation::Fresh { refreshed: true, cut: Some((true, 30)) }, Some(30), true), None);
    }

    /// A new conversation that equipe didn't start over and no turn of it was cut.
    const FRESH: Conversation = Conversation::Fresh { refreshed: false, cut: None };

    /// The PM's desk A, two hours quiet, is started over as it wakes; its
    /// conversation B with the person wrote for 5 minutes 30 seconds before.
    /// Going by the PM's latest turn — B's — A's new conversation kept 5
    /// minutes, and its next wake ten minutes on found it gone and wrote it
    /// all again at the hour's price.
    #[test]
    fn a_desk_started_over_keeps_the_hour_whatever_another_conversation_just_wrote() {
        for kind in [TurnKind::Pm, TurnKind::PmWake, TurnKind::Desk] {
            let refreshed = Conversation::Fresh { refreshed: true, cut: None };
            let first = conversation_short_cache(kind, refreshed, Some(30), true).unwrap();
            assert!(!first, "{kind:?}: started over, the hour");
            let next = conversation_short_cache(kind, Conversation::Resumed(Some((first, 10 * 60, false))), Some(10 * 60), false).unwrap();
            assert!(!cold(first, 10 * 60, next), "{kind:?}: the wake ten minutes on reads it");
            assert_eq!(conversation_short_cache(kind, refreshed, Some(2 * CACHE_HOUR), false), Some(false), "{kind:?}");
            // A desk opened anew, not started over, still reads what the member's 5-minute turn just left.
            assert_eq!(conversation_short_cache(kind, FRESH, Some(30), true), Some(true), "{kind:?}");
        }
    }

    /// A new conversation's turn that began and never ended — the daemon
    /// stopped before the engine named the conversation — is kept as it began
    /// ([`fresh_turn_key`]): the desk's next turn, a new conversation again,
    /// asks for what that one wrote while it may still be there.
    #[test]
    fn a_new_conversations_turn_cut_off_before_it_was_named_still_counts() {
        let after_cut = |cut, idle, last_short| conversation_short_cache(TurnKind::PmWake, Conversation::Fresh { refreshed: false, cut: Some(cut) }, idle, last_short);
        // It kept the hour (started over): the hour, though another conversation just wrote for 5 minutes.
        assert_eq!(after_cut((false, 90), Some(30), true), Some(false));
        assert_eq!(after_cut((false, 50 * 60), Some(30), true), Some(false));
        // It kept 5 minutes: 5 minutes, up to an hour on, as after any turn cut off.
        assert_eq!(after_cut((true, 20 * 60), Some(20 * 60), false), Some(true));
        // Over an hour ago: nothing of it is left, and the turn goes as any new conversation's.
        assert_eq!(after_cut((true, 2 * CACHE_HOUR), Some(2 * CACHE_HOUR), true), Some(false));
        assert_eq!(after_cut((false, 2 * CACHE_HOUR), Some(30), true), Some(true));
        assert_eq!(fresh_turn_key(7), "fresh:7");
    }

    /// Turn A on desk 7 ends; before its end is handled, turn B begins there,
    /// a new conversation's again, writing the desk's marker. A's end must
    /// leave B's marker: a daemon stop while B runs would find nothing of it.
    #[test]
    fn a_turns_end_drops_the_desks_marker_only_while_it_is_its_own() {
        let mut marks = FreshMarks::default();
        let a = marks.began(7);
        let b = marks.began(7);
        let other = marks.began(8);
        assert!(!marks.ended(7, a), "B's now");
        assert!(marks.ended(7, b));
        assert!(!marks.ended(7, b), "dropped once");
        assert!(marks.ended(8, other), "each desk its own");
        let c = marks.began(7);
        marks.resumed(7);
        assert!(!marks.ended(7, c), "dropped as the desk went on in a named conversation");
    }

    #[test]
    fn the_cache_headers_name_the_conversation_by_a_short_hash_only() {
        let h = cache_headers(Some("4b1c2a7e-1111-2222-3333-444455556666"), Some(true));
        assert_eq!(h, cache_headers(Some("4b1c2a7e-1111-2222-3333-444455556666"), Some(true)), "stable");
        assert!(!h.contains("4b1c2a7e-1111"), "{h}");
        assert!(h.starts_with("x-equipe-conv: ") && h.ends_with("\nx-equipe-ttl: 5m"), "{h}");
        assert_eq!(cache_headers(None, None), "x-equipe-conv: new");
        assert_eq!(cache_headers(None, Some(false)), "x-equipe-conv: new\nx-equipe-ttl: 1h");
    }

    fn ttl(env: &[(String, String)]) -> Option<String> {
        env.iter().find(|(k, _)| k == "CLAUDE_CODE_PROMPT_CACHE_TTL").map(|(_, v)| v.clone())
    }

    #[test]
    fn a_conversation_back_after_its_cache_is_gone_writes_it_at_the_5_minute_price() {
        for kind in [TurnKind::Pm, TurnKind::PmWake, TurnKind::Desk] {
            for (idle, last_short) in [(CACHE_HOUR + 1, false), (3 * CACHE_HOUR, true), (30 * CACHE_HOUR, false)] {
                let env = cache_ttl(kind, Some(idle), last_short);
                assert_eq!(ttl(&env).as_deref(), Some("5m"), "{kind:?} after {idle}s");
                assert!(env.contains(&("CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL".to_owned(), "5m".to_owned())), "{kind:?}");
            }
        }
    }

    #[test]
    fn a_wake_soon_after_a_5_minute_turn_stays_on_5_minutes_to_read_it() {
        for idle in [0, 90, CACHE_SHORT] {
            assert_eq!(ttl(&cache_ttl(TurnKind::PmWake, Some(idle), true)).as_deref(), Some("5m"), "{idle}s after a 5-minute turn");
            assert_eq!(ttl(&cache_ttl(TurnKind::PmWake, Some(idle), false)).as_deref(), Some("1h"), "{idle}s after an hour's turn");
        }
    }

    #[test]
    fn the_tools_a_member_works_with_stay() {
        for kept in ["Bash", "Read", "Edit", "Write", "Glob", "Grep", "Task", "Agent", "Monitor", "TaskStop", "SendMessage", "ToolSearch", "Skill", "WebSearch", "WebFetch"] {
            assert!(!UNUSED_TOOLS.contains(&kept), "{kept}");
        }
    }

    #[test]
    fn the_small_model_is_named_unless_already_chosen() {
        let named = small_model(|_| false);
        assert_eq!(named, [("ANTHROPIC_DEFAULT_HAIKU_MODEL".to_owned(), SMALL_MODEL.to_owned()), ("ANTHROPIC_SMALL_FAST_MODEL".to_owned(), SMALL_MODEL.to_owned())]);
        assert!(crate::models::CLAUDE_MODELS.iter().any(|m| m.id == SMALL_MODEL && m.family == "haiku"), "a Haiku the engine knows");
        let kept = small_model(|v| v == "ANTHROPIC_DEFAULT_HAIKU_MODEL");
        assert_eq!(kept, [("ANTHROPIC_SMALL_FAST_MODEL".to_owned(), SMALL_MODEL.to_owned())], "a choice made elsewhere stays");
        assert!(small_model(|_| true).is_empty());
    }

    #[test]
    fn output_caps_are_below_claude_codes_defaults() {
        let caps = output_caps();
        assert!(caps[0].1.parse::<u32>().unwrap() < 30_000);
        assert!(caps[1].1.parse::<u32>().unwrap() < 25_000);
    }
}
