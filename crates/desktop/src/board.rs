//! The work screens' rules, with no UI types: what Needs you, In progress, All work
//! and a saved view list, in which order, under which heading; the filter
//! words; moving through the list and on after an action; the actions held
//! back for a moment so they can be taken back; how accepting lands work.
//! The terminal board (`tui/app.rs`) follows the same order and words.

use equipe_core::t;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use equipe_core::protocol::briefs::{DocKind, ProjectDoc};
use equipe_core::protocol::decide;
use equipe_core::protocol::tiers::{RiskTag, TicketModel, TierBy, TierReason};
use equipe_core::protocol::{Command, OffMain, Priority, Recovery, Ticket, TicketId, TicketKind, TicketStatus};

use crate::state::{Model, Need, Section, status_word};

/// The menu item the work screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Menu {
    /// What waits for the person: Needs you.
    #[default]
    Inbox,
    /// Work in progress: In progress.
    Working,
    /// Every ticket: All work.
    All,
    /// A saved view, by its place in the list of views.
    View(usize),
}

/// How All work (and a saved view) groups its tickets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupBy {
    #[default]
    Status,
    Project,
    Member,
    Priority,
    /// A tree of what waits for what.
    Deps,
    None,
}

impl GroupBy {
    pub const ALL: [GroupBy; 6] = [GroupBy::Status, GroupBy::Project, GroupBy::Member, GroupBy::Priority, GroupBy::Deps, GroupBy::None];

    pub fn label(self) -> &'static str {
        match self {
            GroupBy::Status => t!("board.group_status"),
            GroupBy::Project => t!("board.group_project"),
            GroupBy::Member => t!("board.group_member"),
            GroupBy::Priority => t!("tickets.group_priority"),
            GroupBy::Deps => t!("board.group_deps"),
            GroupBy::None => t!("board.group_none"),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            GroupBy::Status => "status",
            GroupBy::Project => "project",
            GroupBy::Member => "member",
            GroupBy::Priority => "priority",
            GroupBy::Deps => "deps",
            GroupBy::None => "none",
        }
    }

    pub fn parse(code: &str) -> Self {
        GroupBy::ALL.into_iter().find(|g| g.code() == code).unwrap_or_default()
    }
}

/// How far back the finished group reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DoneWindow {
    #[default]
    Week,
    Month,
    All,
}

impl DoneWindow {
    pub fn label(self) -> &'static str {
        match self {
            DoneWindow::Week => t!("board.window_week"),
            DoneWindow::Month => t!("board.window_month"),
            DoneWindow::All => t!("board.window_all"),
        }
    }

    pub fn next(self) -> Self {
        match self {
            DoneWindow::Week => DoneWindow::Month,
            DoneWindow::Month => DoneWindow::All,
            DoneWindow::All => DoneWindow::Week,
        }
    }

    fn seconds(self) -> Option<u64> {
        match self {
            DoneWindow::Week => Some(7 * 86_400),
            DoneWindow::Month => Some(30 * 86_400),
            DoneWindow::All => None,
        }
    }
}

/// A view the person keeps: a name, its filter words, its grouping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedView {
    pub name: String,
    pub query: String,
    pub group: GroupBy,
    pub pinned: bool,
}

/// The views every squad starts with: what is blocked, what finished lately.
pub fn builtin_views() -> Vec<SavedView> {
    vec![
        SavedView { name: t!("board.view_blocked").into(), query: "is:blocked".into(), group: GroupBy::Deps, pinned: true },
        SavedView { name: t!("board.view_recent_done").into(), query: "status:done".into(), group: GroupBy::None, pinned: true },
        SavedView { name: t!("board.view_ideas").into(), query: "status:idea".into(), group: GroupBy::None, pinned: true },
    ]
}

/// What the person has done to the work screen's view.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub menu: Menu,
    pub group: GroupBy,
    /// Typed in the search box: words, and filter words (`project:web`).
    pub query: String,
    pub selected: Option<Need>,
    /// The picked item shows at the right.
    pub peek: bool,
    /// The picked ticket open as a page, on this tab.
    pub page: Option<Tab>,
    /// The finished group shown open, and how far back.
    pub done_open: bool,
    pub window: DoneWindow,
    /// Tickets chosen for one action together.
    pub chosen: BTreeSet<TicketId>,
    /// Where a ⇧↑↓ range started.
    pub anchor: Option<TicketId>,
    /// Tickets as rows or as a board.
    pub layout: crate::tickets::Layout,
    /// Tickets' triage: only the proposals, to take on (A) or drop (N).
    pub triage: bool,
    /// Needs you grouped by kind, as it was; else by importance (what holds
    /// the most up first). Remembered per Mac.
    pub by_kind: bool,
}

/// A ticket page's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Overview,
    Changes,
    Activity,
}

/// How a heading is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// The person's call: accent.
    ForYou,
    /// A project's: its dot (the project's position in the squad).
    Project(Option<usize>),
    Plain,
}

/// What a section's heading does to all of it at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllOf {
    /// Review: accept every one (and merge, as each project merges).
    Accept,
    /// Proposals: start every one.
    Start,
    /// Accepted but off main: merge every one.
    Merge,
    /// Decisions waiting for days: ask the PM, in the person's own message,
    /// to tidy them (nothing closed here).
    Tidy,
}

/// A section's tickets, done all at once from its heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct All {
    pub what: AllOf,
    pub ids: Vec<TicketId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// A section's name and size — and, for one whose name alone doesn't say
    /// what it means, a line under it that does; and what its heading does to
    /// all of it at once.
    Heading { label: String, count: usize, tone: Tone, hint: Option<String>, all: Option<All> },
    /// A thing listed, and how deep under what it waits for (the "Dependency order" grouping).
    Item { need: Need, depth: usize },
    /// The finished group's own line: `Finished · 7 days 12 ▸`.
    Done { count: usize, total: usize, open: bool, window: DoneWindow },
}

// ── filter words ──

/// The search box's words taken apart: filter words, and the rest to find.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub words: Vec<String>,
    pub project: Vec<String>,
    pub member: Vec<String>,
    pub status: Vec<TicketStatus>,
    pub kind: Vec<TicketKind>,
    pub blocked: bool,
    pub live: bool,
    pub quiet: bool,
    pub branch: bool,
    pub not_on_main: bool,
}

/// The filter words offered (F), in order.
pub const FILTER_WORDS: [&str; 6] = ["is:blocked", "is:live", "is:quiet", "has:branch", "not-on-main", "kind:code"];

fn status_of(word: &str) -> Option<TicketStatus> {
    let is = |key: &str| crate::i18n::every(key).contains(&word);
    Some(match word {
        "review" => TicketStatus::Review,
        "waiting" => TicketStatus::Waiting,
        "proposed" => TicketStatus::Proposed,
        "idea" | "ideas" => TicketStatus::Idea,
        "todo" => TicketStatus::Todo,
        "progress" | "in_progress" | "working" => TicketStatus::InProgress,
        "done" => TicketStatus::Done,
        "cancelled" => TicketStatus::Cancelled,
        _ if is("match.status_review") => TicketStatus::Review,
        _ if is("match.status_waiting") => TicketStatus::Waiting,
        _ if is("match.status_proposed") => TicketStatus::Proposed,
        _ if is("match.status_idea") => TicketStatus::Idea,
        _ if is("match.status_todo") => TicketStatus::Todo,
        _ if is("match.status_progress") => TicketStatus::InProgress,
        _ if is("match.status_done") => TicketStatus::Done,
        _ if is("match.status_cancelled") => TicketStatus::Cancelled,
        _ => return None,
    })
}

impl Filter {
    pub fn parse(text: &str) -> Self {
        let mut f = Filter::default();
        for word in text.split_whitespace() {
            let lower = word.to_lowercase();
            match lower.split_once(':') {
                Some(("project", v)) if !v.is_empty() => f.project.push(v.to_owned()),
                Some(("member", v)) if !v.is_empty() => f.member.push(v.to_owned()),
                Some(("status", v)) if status_of(v).is_some() => f.status.extend(status_of(v)),
                Some(("kind", "code")) => f.kind.push(TicketKind::Code),
                Some(("kind", "task")) => f.kind.push(TicketKind::Task),
                Some(("kind", "action")) => f.kind.push(TicketKind::Action),
                Some(("is", "blocked")) => f.blocked = true,
                Some(("is", "live")) => f.live = true,
                Some(("is", "quiet")) => f.quiet = true,
                Some(("has", "branch")) => f.branch = true,
                _ if lower == "not-on-main" => f.not_on_main = true,
                _ => f.words.push(lower),
            }
        }
        f
    }

    /// Whether it narrows anything at all.
    pub fn is_empty(&self) -> bool {
        *self == Filter::default()
    }

    /// Whether it asks for finished work (then the finished group opens).
    pub fn reaches_done(&self) -> bool {
        !self.words.is_empty() || self.status.iter().any(|s| s.is_closed()) || self.not_on_main
    }

    pub fn matches(&self, model: &Model, t: &Ticket) -> bool {
        let project = model.ticket_project_name(t).unwrap_or_default().to_lowercase();
        let who = who(t).unwrap_or_default().to_lowercase();
        let text = format!("{} {}", t.title.to_lowercase(), t.body.to_lowercase());
        let id = format!("t-{}", t.id);
        // A ticket's number finds it however it is typed: `t-3`, `#3`, `T3` or `3`.
        let names_it = |w: &str| w == id || w.trim_start_matches(['#', 't', '-']) == t.id.to_string();
        self.words.iter().all(|w| text.contains(w.as_str()) || names_it(w))
            && (self.project.is_empty() || self.project.contains(&project))
            && (self.member.is_empty() || self.member.contains(&who))
            && (self.status.is_empty() || self.status.contains(&t.status))
            && (self.kind.is_empty() || self.kind.contains(&t.kind))
            && (!self.blocked || (t.status == TicketStatus::Todo && model.blocked_by(t).is_some()))
            && (!self.live || model.is_live(t))
            && (!self.quiet || model.quiet_for(t).is_some())
            && (!self.branch || t.branch.is_some())
            && (!self.not_on_main || t.not_on_main())
    }
}

/// The filter words in `query` (not the words to find), each a chip.
pub fn chips(query: &str) -> Vec<String> {
    query.split_whitespace().filter(|w| w.contains(':') || *w == "not-on-main").map(str::to_owned).collect()
}

/// `query` with one word added (if missing) or taken out.
pub fn toggle_word(query: &str, word: &str) -> String {
    let mut words: Vec<&str> = query.split_whitespace().collect();
    match words.iter().position(|w| *w == word) {
        Some(at) => {
            words.remove(at);
        }
        None => words.push(word),
    }
    words.join(" ")
}

// ── the lists ──

/// The query and grouping a menu item lists with.
pub fn effective(view: &View, views: &[SavedView]) -> (String, GroupBy) {
    match view.menu {
        Menu::View(at) => views.get(at).map_or((view.query.clone(), view.group), |v| (format!("{} {}", v.query, view.query).trim().to_owned(), v.group)),
        _ => (view.query.clone(), view.group),
    }
}

/// The rows of the menu item on screen.
pub fn rows(model: &Model, view: &View, views: &[SavedView]) -> Vec<Row> {
    match view.menu {
        Menu::Inbox if view.by_kind => inbox(model, &Filter::parse(&view.query)),
        Menu::Inbox => inbox_ranked(model, &Filter::parse(&view.query)),
        Menu::Working => working(model, &Filter::parse(&view.query)),
        Menu::All | Menu::View(_) => {
            let (query, group) = effective(view, views);
            let filter = Filter::parse(&query);
            if view.triage { triage(model, &filter) } else { all(model, view, &filter, group) }
        }
    }
}

/// Proposals waiting to be sorted: out of Tickets' list, behind its "To sort"
/// banner, in board order.
pub fn proposals<'a>(model: &'a Model, filter: &Filter) -> Vec<&'a Ticket> {
    // One the person just took on or dropped is out at once, as in Needs you.
    let acted = |t: &Ticket| model.acted.get(&t.id).is_some_and(|look| *look == crate::state::look_of(t));
    // Where the PM runs the work, only what it put up for the person is theirs to sort.
    let theirs = |t: &Ticket| model.section_of(t).is_some();
    crate::tickets::in_board_order(model.tickets.iter().filter(|t| t.status == TicketStatus::Proposed && theirs(t) && model.in_focus(t) && filter.matches(model, t) && !acted(t)).collect())
}

/// Tickets' triage: the proposals alone, one after another.
pub fn triage(model: &Model, filter: &Filter) -> Vec<Row> {
    let list = proposals(model, filter);
    if list.is_empty() {
        return Vec::new();
    }
    let mut out = vec![Row::Heading { label: t!("tickets.triage").to_owned(), count: list.len(), tone: Tone::ForYou, hint: Some(t!("tickets.triage_hint").to_owned()), all: None }];
    out.extend(list.into_iter().map(|t| Row::Item { need: Need::Ticket(t.id), depth: 0 }));
    out
}

/// Needs you: by section, in [`Model::needs_you`]'s order.
pub fn inbox(model: &Model, filter: &Filter) -> Vec<Row> {
    let mut out = Vec::new();
    for section in Section::ALL {
        let items: Vec<Need> = model
            .needs_you()
            .into_iter()
            .filter(|(s, need)| {
                *s == section
                    && match need {
                        Need::Ticket(id) => model.tickets.iter().find(|t| t.id == *id).is_some_and(|t| filter.matches(model, t)),
                        Need::Permission(_) | Need::Questions(_) | Need::Team(_) | Need::Routine(_) | Need::Accept(_) | Need::Browser(_) | Need::Secret(_) | Need::LoginOffer(_) | Need::SignIn(_) | Need::Design(_) => filter.is_empty(),
                    }
            })
            .map(|(_, need)| need)
            .collect();
        if !items.is_empty() {
            let tickets: Vec<TicketId> = items.iter().filter_map(|n| if let Need::Ticket(id) = n { Some(*id) } else { None }).collect();
            let what = match section {
                Section::Review => Some(AllOf::Accept),
                Section::Proposed => Some(AllOf::Start),
                Section::NotOnMain => Some(AllOf::Merge),
                _ => None,
            };
            let all = what.filter(|_| !tickets.is_empty()).map(|what| All { what, ids: tickets });
            // Decisions waiting for days: their own group under the others, out of the way.
            let (older, items): (Vec<Need>, Vec<Need>) = items.into_iter().partition(|need| matches!(need, Need::Questions(id) if model.asked.get(*id).is_some_and(|s| decide::is_stale(s, model.unix))));
            if !items.is_empty() {
                out.push(Row::Heading { label: section.label().to_owned(), count: items.len(), tone: Tone::ForYou, hint: section.hint().map(str::to_owned), all });
                out.extend(items.into_iter().map(|need| Row::Item { need, depth: 0 }));
            }
            if !older.is_empty() {
                let label = t!("decide.list_older", days = decide::STALE_DAYS).to_string();
                out.push(Row::Heading { label, count: older.len(), tone: Tone::Plain, hint: None, all: Some(All { what: AllOf::Tidy, ids: Vec::new() }) });
                out.extend(older.into_iter().map(|need| Row::Item { need, depth: 0 }));
            }
        }
    }
    out
}

/// Whether `need` passes the search words: a ticket by its own words; what
/// is not a ticket only when nothing is searched.
fn passes(model: &Model, filter: &Filter, need: &Need) -> bool {
    match need {
        Need::Ticket(id) => model.tickets.iter().find(|t| t.id == *id).is_some_and(|t| filter.matches(model, t)),
        Need::Permission(_) | Need::Questions(_) | Need::Team(_) | Need::Routine(_) | Need::Accept(_) | Need::Browser(_) | Need::Secret(_) | Need::LoginOffer(_) | Need::SignIn(_) | Need::Design(_) => filter.is_empty(),
    }
}

/// Needs you by importance: what holds the most up first — under "Most
/// blocking", what blocks another ticket, holds a deploy or holds urgent or
/// high work — then the rest, each in [`Model::needs_ranked`]'s order.
/// Decisions waiting for days keep their own group at the bottom.
pub fn inbox_ranked(model: &Model, filter: &Filter) -> Vec<Row> {
    let ranked: Vec<crate::state::Ranked> = model.needs_ranked().into_iter().filter(|r| passes(model, filter, &r.need)).collect();
    let stale = |need: &Need| matches!(need, Need::Questions(id) if model.asked.get(*id).is_some_and(|s| decide::is_stale(s, model.unix)));
    let (older, fresh): (Vec<_>, Vec<_>) = ranked.into_iter().partition(|r| stale(&r.need));
    let (top, rest): (Vec<_>, Vec<_>) = fresh.into_iter().partition(|r| r.impact.is_blocking());
    let mut out = Vec::new();
    let mut part = |label: String, tone: Tone, hint: Option<String>, items: Vec<crate::state::Ranked>| {
        if !items.is_empty() {
            out.push(Row::Heading { label, count: items.len(), tone, hint, all: None });
            out.extend(items.into_iter().map(|r| Row::Item { need: r.need, depth: 0 }));
        }
    };
    let rest_label = if top.is_empty() { t!("board.waiting_on_you").to_owned() } else { t!("board.rest_waiting").to_owned() };
    part(t!("board.most_blocking").to_owned(), Tone::ForYou, Some(t!("board.most_blocking_hint").to_owned()), top);
    part(rest_label, Tone::Plain, None, rest);
    if !older.is_empty() {
        let label = t!("decide.list_older", days = decide::STALE_DAYS).to_string();
        out.push(Row::Heading { label, count: older.len(), tone: Tone::Plain, hint: None, all: Some(All { what: AllOf::Tidy, ids: Vec::new() }) });
        out.extend(older.into_iter().map(|r| Row::Item { need: r.need, depth: 0 }));
    }
    out
}

/// What an item holds up, as the badge on its row says it: `blocks 5 ·
/// urgent`, `holds deploys`, `blocks 2 · holds deploys`. Empty: nothing.
pub fn impact_words(impact: &equipe_core::protocol::importance::Impact) -> String {
    let mut parts: Vec<String> = Vec::new();
    if impact.blocks > 0 {
        parts.push(t!("board.blocks_n", n = impact.blocks).to_string());
    }
    if let Some(p) = impact.priority.filter(|p| matches!(p, Priority::Urgent | Priority::High)) {
        parts.push(crate::tickets::priority_word(p).to_lowercase());
    }
    if impact.holds_deploy {
        parts.push(t!("board.holds_deploys").to_owned());
    }
    parts.join(" · ")
}

/// In progress: work in progress, the soonest done first.
pub fn working(model: &Model, filter: &Filter) -> Vec<Row> {
    let mut tickets: Vec<&Ticket> = model.tickets.iter().filter(|t| t.status == TicketStatus::InProgress && model.in_focus(t) && filter.matches(model, t)).collect();
    tickets.sort_by_key(|t| (model.eta(t).map_or(u64::MAX, |e| e.at), t.id));
    tickets.into_iter().map(|t| Row::Item { need: Need::Ticket(t.id), depth: 0 }).collect()
}

/// The order statuses are listed in, by what needs attention: the person's
/// turn, then their review, work under way, work ready (proposals and ideas
/// only when asked for: they wait in triage, and in their own view), and finished.
const STATUS_ORDER: [TicketStatus; 7] = [TicketStatus::Waiting, TicketStatus::Review, TicketStatus::InProgress, TicketStatus::Todo, TicketStatus::Proposed, TicketStatus::Idea, TicketStatus::Done];

fn status_rank(s: TicketStatus) -> usize {
    STATUS_ORDER.iter().position(|x| *x == s).unwrap_or(STATUS_ORDER.len() - 1)
}

/// Finished tickets within the window, the latest first.
fn finished<'a>(model: &'a Model, tickets: &[&'a Ticket], window: DoneWindow) -> Vec<&'a Ticket> {
    let mut done: Vec<&Ticket> = tickets
        .iter()
        .copied()
        .filter(|t| t.status == TicketStatus::Done)
        .filter(|t| {
            let at = crate::tickets::changed_at(model, t);
            window.seconds().is_none_or(|w| at > 0 && model.unix.saturating_sub(at) <= w)
        })
        .collect();
    done.sort_by_key(|t| (std::cmp::Reverse(crate::tickets::changed_at(model, t)), std::cmp::Reverse(t.id)));
    done
}

/// All work and the saved views: grouped as asked; finished work in one group
/// that opens on a click, or by itself when the search reaches it.
pub fn all(model: &Model, view: &View, filter: &Filter, group: GroupBy) -> Vec<Row> {
    // Proposals wait in triage and cancelled work stays out, unless the filter asks for them.
    let asked = |s: TicketStatus| filter.status.contains(&s);
    let here: Vec<&Ticket> = model
        .tickets
        .iter()
        .filter(|t| model.in_focus(t) && filter.matches(model, t))
        .filter(|t| match t.status {
            TicketStatus::Proposed => asked(TicketStatus::Proposed),
            TicketStatus::Idea => asked(TicketStatus::Idea),
            TicketStatus::Cancelled => asked(TicketStatus::Cancelled),
            _ => true,
        })
        .collect();
    let open_done = view.done_open || filter.reaches_done();
    let window = if filter.reaches_done() && !view.done_open { DoneWindow::All } else { view.window };
    let mut out = Vec::new();
    let item = |t: &Ticket, depth: usize| Row::Item { need: Need::Ticket(t.id), depth };
    // Within a status, as the person ordered the board.
    let by_status = |list: &mut Vec<&Ticket>| list.sort_by_key(|t| (status_rank(t.status), t.order_key(), t.id));
    let open: Vec<&Ticket> = here.iter().copied().filter(|t| !t.status.is_closed()).collect();
    match group {
        GroupBy::Status => {
            for status in &STATUS_ORDER[..5] {
                let list = crate::tickets::in_board_order(open.iter().copied().filter(|t| t.status == *status).collect());
                if !list.is_empty() {
                    let tone = if matches!(status, TicketStatus::Review | TicketStatus::Waiting) { Tone::ForYou } else { Tone::Plain };
                    out.push(Row::Heading { label: status_word(*status).to_owned(), count: list.len(), tone, hint: None, all: None });
                    out.extend(list.into_iter().map(|t| item(t, 0)));
                }
            }
        }
        GroupBy::Project => {
            let mut names: Vec<Option<String>> = model.project_names().into_iter().map(Some).collect();
            names.push(None);
            for name in names {
                let mut list: Vec<&Ticket> = open.iter().copied().filter(|t| model.ticket_project_name(t) == name).collect();
                if !list.is_empty() {
                    by_status(&mut list);
                    let at = name.as_ref().and_then(|n| model.project_names().iter().position(|x| x == n));
                    out.push(Row::Heading { label: name.unwrap_or_else(|| t!("board.squad_folder").into()), count: list.len(), tone: Tone::Project(at), hint: None, all: None });
                    out.extend(list.into_iter().map(|t| item(t, 0)));
                }
            }
        }
        GroupBy::Member => {
            let mut whos: Vec<String> = open.iter().map(|t| who(t).unwrap_or_default().to_owned()).collect();
            whos.sort();
            whos.dedup();
            for name in whos {
                let mut list: Vec<&Ticket> = open.iter().copied().filter(|t| who(t).unwrap_or_default() == name).collect();
                by_status(&mut list);
                let label = if name.is_empty() { t!("board.nobody").to_owned() } else { name };
                out.push(Row::Heading { label, count: list.len(), tone: Tone::Plain, hint: None, all: None });
                out.extend(list.into_iter().map(|t| item(t, 0)));
            }
        }
        GroupBy::Priority => {
            for priority in Priority::ALL {
                let mut list: Vec<&Ticket> = open.iter().copied().filter(|t| t.priority == priority).collect();
                if !list.is_empty() {
                    by_status(&mut list);
                    out.push(Row::Heading { label: crate::tickets::priority_word(priority).to_owned(), count: list.len(), tone: Tone::Plain, hint: None, all: None });
                    out.extend(list.into_iter().map(|t| item(t, 0)));
                }
            }
        }
        GroupBy::Deps => {
            let tree = dependency_tree(model, &open);
            if !tree.is_empty() {
                out.push(Row::Heading { label: t!("board.group_deps").into(), count: tree.len(), tone: Tone::Plain, hint: None, all: None });
                out.extend(tree.into_iter().map(|(id, depth)| Row::Item { need: Need::Ticket(id), depth }));
            }
        }
        GroupBy::None => {
            let mut list = open.clone();
            by_status(&mut list);
            out.extend(list.into_iter().map(|t| item(t, 0)));
        }
    }
    let done = finished(model, &here, window);
    let total = here.iter().filter(|t| t.status == TicketStatus::Done).count();
    if total > 0 {
        out.push(Row::Done { count: done.len(), total, open: open_done, window });
        if open_done {
            out.extend(done.into_iter().map(|t| item(t, 0)));
        }
    }
    // Cancelled work, when the filter asks for it.
    let cancelled: Vec<&Ticket> = here.iter().copied().filter(|t| t.status == TicketStatus::Cancelled).collect();
    if !cancelled.is_empty() {
        out.push(Row::Heading { label: status_word(TicketStatus::Cancelled).to_owned(), count: cancelled.len(), tone: Tone::Plain, hint: None, all: None });
        out.extend(cancelled.into_iter().map(|t| item(t, 0)));
    }
    out
}

/// Open work as a tree of what waits for what. A ticket waiting on nothing
/// still open is a root; one waiting on several shows under the first.
pub fn dependency_tree(model: &Model, open: &[&Ticket]) -> Vec<(TicketId, usize)> {
    let _ = model;
    let is_open = |id: TicketId| open.iter().any(|t| t.id == id);
    let mut out: Vec<(TicketId, usize)> = Vec::new();
    let mut stack: Vec<(TicketId, usize)> = open.iter().filter(|t| !t.depends_on.iter().any(|d| is_open(*d))).map(|t| (t.id, 0)).collect();
    stack.sort_by_key(|(id, _)| std::cmp::Reverse(*id));
    while let Some((id, depth)) = stack.pop() {
        if out.iter().any(|(seen, _)| *seen == id) {
            continue;
        }
        out.push((id, depth));
        let mut next: Vec<TicketId> = open.iter().filter(|t| t.depends_on.contains(&id)).map(|t| t.id).collect();
        next.sort_unstable_by(|a, b| b.cmp(a));
        stack.extend(next.into_iter().map(|c| (c, depth + 1)));
    }
    // Anything left in a loop of waiting: listed, not lost.
    for t in open {
        if !out.iter().any(|(id, _)| *id == t.id) {
            out.push((t.id, 0));
        }
    }
    out
}

// ── the sidebar ──

/// How a ticket shows in the sidebar, which lists only live work: a member
/// at it now, or the person's turn. Everything else is in Needs you (proposed,
/// handed in) or All work (to do, blocked, not started, finished).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Live {
    /// A member is in the middle of a turn on it: a spinner.
    Working,
    /// It waits on the person — "Your turn", or a member on it asks permission —
    /// and they haven't answered yet: the orange dot.
    YourTurn,
}

/// At most this many live rows under a project; the rest behind "+N more".
pub const SIDE_CAP: usize = 5;

/// Whether a ticket is live work, and how.
pub fn live(model: &Model, t: &Ticket) -> Option<Live> {
    if t.status.is_closed() {
        return None;
    }
    let asks = model.approvals.open_items().any(|a| a.ticket == Some(t.id));
    let turn = t.status == TicketStatus::Waiting && !model.is_acted(t);
    if turn || asks {
        return Some(Live::YourTurn);
    }
    model.is_live(t).then_some(Live::Working)
}

/// A project in the sidebar: its live tickets (the person's turn first, then
/// work under way, the latest first in each), capped at [`SIDE_CAP`], and
/// how many of each there are in all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideGroup {
    /// `None`: the squad's shared folder.
    pub name: Option<String>,
    /// Its place among the squad's projects, for its colour.
    pub at: Option<usize>,
    pub rows: Vec<(TicketId, Live)>,
    /// Live tickets past the cap.
    pub more: usize,
    pub working: usize,
    pub waiting: usize,
}

impl SideGroup {
    /// Nothing live in it: one muted line, no rows.
    pub fn is_quiet(&self) -> bool {
        self.working + self.waiting == 0
    }

    /// Its key among the folds: the project's name, the shared folder's "".
    pub fn key(&self) -> String {
        self.name.clone().unwrap_or_default()
    }
}

/// The sidebar's groups: every project in the squad's order (a quiet one too,
/// as one line to switch to), then the squad's shared folder when something
/// in it is live. Finished work is never here: one line at the list's foot
/// says how much finished today.
pub fn side_groups(model: &Model) -> Vec<SideGroup> {
    let names = model.project_names();
    let since = |t: &Ticket| model.since.get(&t.id).copied().unwrap_or(0);
    let mut out = Vec::new();
    for (at, name) in names.iter().cloned().enumerate().map(|(i, n)| (Some(i), Some(n))).chain([(None, None)]) {
        let mut here: Vec<(&Ticket, Live)> = model.tickets.iter().filter(|t| model.ticket_project_name(t) == name).filter_map(|t| live(model, t).map(|l| (t, l))).collect();
        if name.is_none() && here.is_empty() {
            continue;
        }
        here.sort_by_key(|(t, l)| (*l != Live::YourTurn, std::cmp::Reverse(since(t)), std::cmp::Reverse(t.id)));
        let waiting = here.iter().filter(|(_, l)| *l == Live::YourTurn).count();
        let working = here.len() - waiting;
        let more = here.len().saturating_sub(SIDE_CAP);
        let rows = here.into_iter().take(SIDE_CAP).map(|(t, l)| (t.id, l)).collect();
        out.push(SideGroup { name, at, rows, more, working, waiting });
    }
    out
}

/// The built-in view of what finished lately, by its place in the views:
/// where the sidebar's "Recently done" line goes.
pub fn recent_done_view() -> usize {
    builtin_views().iter().position(|v| v.query == "status:done").unwrap_or(0)
}

/// The person's ideas, kept for later: a view of their own.
pub fn ideas_view() -> usize {
    builtin_views().iter().position(|v| v.query == "status:idea").unwrap_or(0)
}

/// Where a click on a project's header in the sidebar lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadClick {
    /// Its name: the project's page (its conversations and its work).
    Name,
    /// Its chevron: fold or unfold its conversations.
    Chevron,
}

/// What a click on a project's header does: `Some` project whose page opens,
/// or a fold toggled in `folded` (by [`SideGroup::key`]). The squad's own
/// group has no page: its name folds it.
pub fn head_click(click: HeadClick, project: Option<&str>, folded: &mut BTreeSet<String>) -> Option<String> {
    match (click, project) {
        (HeadClick::Name, Some(name)) => Some(name.to_owned()),
        (_, project) => {
            let key = project.unwrap_or_default().to_owned();
            if !folded.remove(&key) {
                folded.insert(key);
            }
            None
        }
    }
}

/// A project page's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectTab {
    /// Its conversations with the PM.
    #[default]
    Talks,
    /// Its tickets.
    Work,
    /// Its briefs and plans: what was thought through before it was built.
    Docs,
    /// What went live in it, and what each deploy brought (`live.rs`).
    Live,
}

/// A project's briefs and plans, newest first — a brief before the plan of
/// the same day.
pub fn project_docs<'a>(docs: &'a [ProjectDoc], project: &str) -> Vec<&'a ProjectDoc> {
    let mut out: Vec<&ProjectDoc> = docs.iter().filter(|d| d.project.as_deref() == Some(project)).collect();
    out.sort_by(|a, b| b.date.cmp(&a.date).then(a.kind.cmp(&b.kind)).then_with(|| a.title.cmp(&b.title)));
    out
}

/// How a brief's or plan's status chip looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocTone {
    /// Still being written: a draft, or a word equipe doesn't know.
    Draft,
    /// Being reviewed (a plan).
    Review,
    /// Settled: what the work follows.
    Settled,
    /// Let go.
    Dropped,
}

/// A status as its chip says it, in the person's words — an unknown one as
/// it is written.
pub fn doc_status(status: &str) -> (String, DocTone) {
    match status.trim().to_ascii_lowercase().replace([' ', '-'], "_").as_str() {
        "draft" | "" => (t!("project.doc_draft").to_owned(), DocTone::Draft),
        "in_review" | "review" => (t!("project.doc_in_review").to_owned(), DocTone::Review),
        "settled" => (t!("project.doc_settled").to_owned(), DocTone::Settled),
        "dropped" => (t!("project.doc_dropped").to_owned(), DocTone::Dropped),
        _ => (status.trim().to_owned(), DocTone::Draft),
    }
}

/// What a brief or plan is, in a word.
pub fn doc_kind(kind: DocKind) -> &'static str {
    match kind {
        DocKind::Brief => t!("project.doc_brief"),
        DocKind::Plan => t!("project.doc_plan"),
    }
}

/// The toast when an idea is started: with a PM, it thinks it through with
/// the person first (`OFFICE_HOURS_FIRST`); without one, it is simply ready.
pub fn idea_start_toast(id: TicketId, pm: bool) -> String {
    if pm { t!("board.toast_idea_office_hours", id = id) } else { t!("board.toast_idea_start", id = id) }
}

/// What the person asks the PM, in their words, to start office hours on `project`.
pub fn office_hours_ask(project: &str) -> String {
    t!("project.office_hours_ask", project = project)
}

/// A project's conversations with the PM, by whose turn it is: the person's
/// (the PM answered), then those the PM is still answering. Most lately used
/// first in each.
pub fn project_talks<'a>(model: &'a Model, project: &str) -> (Vec<&'a crate::state::Lane>, Vec<&'a crate::state::Lane>) {
    model.conversations().into_iter().filter(|l| l.project.as_deref() == Some(project)).partition(|l| l.presence != crate::state::Presence::Working)
}

/// How long work may go unheard from before it counts as stuck, not quiet.
pub const STUCK_AFTER: u64 = 30 * 60;

/// Why work under way needs a look: what Progress puts first, in red.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    /// Its member's last turn failed, or said something went wrong.
    Failed,
    /// Nothing heard from its member for this long (seconds).
    Stuck(u64),
    /// Past the time it was expected done by this much (seconds), and by
    /// more than a fifth of the time it was given.
    Late(u64),
}

/// Whether work under way needs a look, and why — the worst reason.
pub fn risk(model: &Model, t: &Ticket) -> Option<Risk> {
    if t.status != TicketStatus::InProgress {
        return None;
    }
    if model.failed(t) {
        return Some(Risk::Failed);
    }
    if let Some(quiet) = model.quiet_for(t).filter(|q| *q >= STUCK_AFTER) {
        return Some(Risk::Stuck(quiet));
    }
    let eta = model.eta(t)?;
    let over = model.unix.checked_sub(eta.at).filter(|o| *o > 0)?;
    // A fifth of what it was given, from when it started — five minutes at least.
    let given = model.since.get(&t.id).filter(|s| **s > 0 && **s < eta.at).map_or(0, |s| eta.at - s);
    (over > (given / 5).max(5 * 60)).then_some(Risk::Late(over))
}

/// The step work is at, in a few words: what its member said it is doing,
/// else what its last tool touched — a file by its name, not its path.
pub fn step_words(what: Option<&str>, target: Option<&str>) -> Option<String> {
    if let Some(what) = what.map(str::trim).filter(|w| !w.is_empty()) {
        return Some(what.to_owned());
    }
    let target = target.map(str::trim).filter(|t| !t.is_empty())?;
    // A path, alone: its last part. A command keeps its words.
    if !target.contains(' ') && target.contains('/') {
        return target.trim_end_matches('/').rsplit('/').next().map(str::to_owned);
    }
    Some(target.to_owned())
}

/// What Progress shows: work that needs a look first, then the rest under
/// way by project, then what finished since `since`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// The worst first: failed, then the longest stuck, then the latest.
    pub risks: Vec<(TicketId, Risk)>,
    /// Under way and fine, by project in the sidebar's order (None: no
    /// project), the soonest expected first.
    pub working: Vec<(Option<String>, Vec<TicketId>)>,
    /// Finished since then, the latest first.
    pub done: Vec<TicketId>,
}

pub fn progress(model: &Model, since: u64) -> Progress {
    let under_way: Vec<&Ticket> = model.tickets.iter().filter(|t| t.status == TicketStatus::InProgress).collect();
    let mut risks: Vec<(TicketId, Risk)> = under_way.iter().filter_map(|t| risk(model, t).map(|r| (t.id, r))).collect();
    let rank = |r: &Risk| match *r {
        Risk::Failed => (0, 0),
        Risk::Stuck(s) => (1, u64::MAX - s),
        Risk::Late(s) => (2, u64::MAX - s),
    };
    risks.sort_by_key(|(id, r)| (rank(r), *id));
    let mut working: Vec<(Option<String>, Vec<TicketId>)> = Vec::new();
    let mut names: Vec<Option<String>> = model.project_names().into_iter().map(Some).collect();
    names.push(None);
    for name in names {
        let mut here: Vec<&&Ticket> = under_way.iter().filter(|t| !risks.iter().any(|(id, _)| *id == t.id) && model.ticket_project_name(t) == name).collect();
        if here.is_empty() {
            continue;
        }
        here.sort_by_key(|t| (model.eta(t).map_or(u64::MAX, |e| e.at), t.id));
        working.push((name, here.into_iter().map(|t| t.id).collect()));
    }
    let mut done: Vec<&Ticket> = model.tickets.iter().filter(|t| t.status == TicketStatus::Done && crate::tickets::changed_at(model, t) >= since.max(1)).collect();
    done.sort_by_key(|t| (std::cmp::Reverse(crate::tickets::changed_at(model, t)), std::cmp::Reverse(t.id)));
    Progress { risks, working, done: done.into_iter().map(|t| t.id).collect() }
}

/// A project's conversations put away, the latest first: its page's "Ended".
pub fn project_put_away<'a>(model: &'a Model, project: &str) -> Vec<&'a equipe_core::protocol::PutAway> {
    model.put_away.iter().filter(|c| c.project.as_deref() == Some(project)).collect()
}

/// A part of a project's work on its page, in its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkPart {
    /// Waiting on the person: their turn, a request, a hand-in, a proposal.
    NeedsYou,
    /// Under way, or the PM's to accept.
    Working,
    /// Ready to start, or waiting on other work.
    Next,
    /// Finished lately, the latest first.
    Done,
}

/// At most this many finished tickets on a project's page.
pub const PAGE_DONE: usize = 10;

/// A project's work, part by part (empty parts left out): what waits on the
/// person first, then what is under way, what is next, and what finished
/// lately. Ideas and what was cancelled are kept elsewhere.
pub fn project_work(model: &Model, project: &str) -> Vec<(WorkPart, Vec<TicketId>)> {
    let since = |t: &Ticket| model.since.get(&t.id).copied().unwrap_or(0);
    let mut parts: Vec<(WorkPart, Vec<&Ticket>)> = [WorkPart::NeedsYou, WorkPart::Working, WorkPart::Next, WorkPart::Done].into_iter().map(|w| (w, Vec::new())).collect();
    for t in model.tickets.iter().filter(|t| model.ticket_project_name(t).as_deref() == Some(project)) {
        let needs = live(model, t) == Some(Live::YourTurn) || (model.section_of(t).is_some() && !model.is_acted(t));
        let part = match t.status {
            TicketStatus::Idea | TicketStatus::Cancelled => continue,
            _ if needs => WorkPart::NeedsYou,
            TicketStatus::Done => WorkPart::Done,
            TicketStatus::Todo | TicketStatus::Proposed => WorkPart::Next,
            TicketStatus::InProgress | TicketStatus::Waiting | TicketStatus::Review => WorkPart::Working,
        };
        if let Some((_, list)) = parts.iter_mut().find(|(w, _)| *w == part) {
            list.push(t);
        }
    }
    parts
        .into_iter()
        .filter(|(_, list)| !list.is_empty())
        .map(|(part, mut list)| {
            match part {
                WorkPart::Next => list.sort_by_key(|t| t.id),
                _ => list.sort_by_key(|t| (std::cmp::Reverse(since(t)), std::cmp::Reverse(t.id))),
            }
            if part == WorkPart::Done {
                list.truncate(PAGE_DONE);
            }
            (part, list.into_iter().map(|t| t.id).collect())
        })
        .collect()
}

/// The things listed, in order.
pub fn items(rows: &[Row]) -> Vec<Need> {
    rows.iter().filter_map(|r| if let Row::Item { need, .. } = r { Some(*need) } else { None }).collect()
}

/// The pick: the one chosen if it still shows, else the first listed.
pub fn selected(rows: &[Row], view: &View) -> Option<Need> {
    let list = items(rows);
    view.selected.filter(|n| list.contains(n)).or_else(|| list.first().copied())
}

/// Move the pick by `by` through what is listed, stopping at the ends.
pub fn step(rows: &[Row], view: &mut View, by: isize) {
    let list = items(rows);
    if list.is_empty() {
        return;
    }
    let at = selected(rows, view).and_then(|n| list.iter().position(|x| *x == n)).unwrap_or(0) as isize;
    view.selected = Some(list[(at + by).clamp(0, list.len() as isize - 1) as usize]);
}

/// After acting on `done`, what comes up: the next thing after it as the list
/// was — the rest of its section, then the next section — or, at the end, the
/// one before it. Only what still shows.
pub fn advance(before: &[Need], after: &[Need], done: Need) -> Option<Need> {
    let at = before.iter().position(|n| *n == done)?;
    before[at + 1..].iter().chain(before[..at].iter().rev()).copied().find(|n| *n != done && after.contains(n))
}

/// The ticket a thing listed is about.
pub fn ticket_of(model: &Model, need: Need) -> Option<&Ticket> {
    match need {
        Need::Ticket(id) | Need::Design(id) => model.tickets.iter().find(|t| t.id == id),
        Need::Permission(id) => {
            let ticket = model.approvals.get(id)?.ticket?;
            model.tickets.iter().find(|t| t.id == ticket)
        }
        Need::Questions(id) => {
            let ticket = model.asked.get(id)?.ticket?;
            model.tickets.iter().find(|t| t.id == ticket)
        }
        Need::SignIn(id) => {
            let ticket = model.cli_sign_ins.iter().find(|c| c.id == id)?.ticket?;
            model.tickets.iter().find(|t| t.id == ticket)
        }
        Need::Team(_) | Need::Routine(_) | Need::Accept(_) | Need::Browser(_) | Need::Secret(_) | Need::LoginOffer(_) => None,
    }
}

// ── a ticket's model ──

/// A model as the person reads it: `claude-opus-5-5` → `Opus 5.5`, `opus` →
/// `Opus`; another engine's id as it is.
pub fn model_name(model: &str) -> String {
    equipe_core::models::name(model).or_else(|| equipe_core::models::family(model).map(|f| f.name.to_owned())).unwrap_or_else(|| model.to_owned())
}

/// Why a ticket runs where it does, in the person's words.
pub fn tier_reason(m: &TicketModel) -> String {
    let risk = || {
        let tags: Vec<&str> = m
            .risk
            .iter()
            .map(|tag| match tag {
                RiskTag::Auth => t!("tier.risk_auth"),
                RiskTag::Payments => t!("tier.risk_payments"),
                RiskTag::Migration => t!("tier.risk_migration"),
                RiskTag::Security => t!("tier.risk_security"),
                RiskTag::Concurrency => t!("tier.risk_concurrency"),
                RiskTag::Release => t!("tier.risk_release"),
                RiskTag::Other => t!("tier.risk_other"),
            })
            .collect();
        if tags.is_empty() { t!("tier.risk_other").to_owned() } else { tags.join(", ") }
    };
    let reason = match m.reason {
        TierReason::Code => t!("tier.why_code").to_owned(),
        TierReason::Risk => risk(),
        TierReason::Broad => t!("tier.why_broad").to_owned(),
        TierReason::Design => t!("tier.why_design").to_owned(),
        TierReason::DesignQa => t!("tier.why_design_qa").to_owned(),
        TierReason::Review => t!("tier.why_review").to_owned(),
        TierReason::Pm => t!("tier.why_pm").to_owned(),
        TierReason::Task => t!("tier.why_task").to_owned(),
        TierReason::Action => t!("tier.why_action").to_owned(),
        TierReason::Docs => t!("tier.why_docs").to_owned(),
        TierReason::Small => t!("tier.why_small").to_owned(),
        TierReason::ReadOnly => t!("tier.why_read_only").to_owned(),
        TierReason::MemberFloor => t!("tier.why_member_floor").to_owned(),
        TierReason::MemberOwn => t!("tier.why_member_own").to_owned(),
        TierReason::Escalated => t!("tier.why_escalated", count = m.escalations.max(1)),
        TierReason::Person => t!("tier.why_person").to_owned(),
        TierReason::Other => t!("tier.why_other").to_owned(),
    };
    if m.pinned { t!("tier.pinned", reason = reason) } else { reason }
}

/// A ticket's model on its card and page: "Opus · high — auth". `None` for
/// a ticket that runs on its member's own model with nothing said.
pub fn model_line(t: &Ticket) -> Option<String> {
    let m = t.model.as_ref()?;
    let model = m.model.as_deref().map_or_else(|| t!("tier.model_default").to_owned(), model_name);
    let effort = m.effort.clone().unwrap_or_else(|| t!("tier.effort_default").to_owned());
    Some(t!("tier.line", model = model, effort = effort, reason = tier_reason(m)))
}

/// What the person does to a ticket's tier from its page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierAct {
    Raise,
    Lower,
    /// Pin it where it is, or let a pin go.
    Pin,
    /// Give it back to equipe's choice.
    Auto,
}

/// The command a tier act sends for `t`, if it changes anything: raising or
/// lowering by a step from where it is (keeping a pin), pinning it there,
/// or giving it back.
pub fn tier_command(squad: &str, t: &Ticket, act: TierAct) -> Option<Command> {
    let m = t.model.clone().unwrap_or_default();
    let now = m.tier.unwrap_or_default();
    let mine = m.by == TierBy::Person;
    let (tier, pinned) = match act {
        TierAct::Raise => (Some(now.up()), m.pinned),
        TierAct::Lower => (Some(now.down()), m.pinned),
        TierAct::Pin => (Some(now), !m.pinned),
        TierAct::Auto => (None, false),
    };
    let same = match tier {
        Some(tier) => mine && tier == now && pinned == m.pinned,
        None => !mine && !m.pinned,
    };
    (!same).then(|| Command::SetTicketTier { squad: squad.to_owned(), ticket: t.id, tier, pinned })
}

/// The models a ticket's own menu offers, strongest first: Claude's families.
pub const PICKABLE: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

/// Whether `alias` is the premium family: costly, so said as such on its row.
pub fn is_premium_alias(alias: &str) -> bool {
    alias == equipe_core::tiers::PREMIUM_FAMILY
}

/// What a family's row in the ticket model menu says of it.
pub fn pick_hint(alias: &str) -> String {
    match alias {
        "fable" => t!("tier.pick_fable").to_owned(),
        "opus" => t!("tier.pick_opus").to_owned(),
        "sonnet" => t!("tier.pick_sonnet").to_owned(),
        _ => t!("tier.pick_haiku").to_owned(),
    }
}

/// The command a pick from a ticket's model menu sends for `t`, if it
/// changes anything: `pick` for this ticket alone, or none to give it back.
pub fn model_pick_command(squad: &str, t: &Ticket, pick: Option<&str>) -> Option<Command> {
    let now = t.model.as_ref().and_then(|m| m.pick.as_ref()).map(|p| p.model.as_str());
    (now != pick).then(|| Command::SetTicketModel { squad: squad.to_owned(), ticket: t.id, model: pick.map(str::to_owned) })
}

/// The person who does a ticket's work: whom C talks to.
pub fn who(t: &Ticket) -> Option<&str> {
    t.assignee.as_deref().or(t.owner.as_deref())
}

/// The steps a waiting ticket's note lists for the person: its checklist
/// lines (`- [ ] …`, `- …`, `1. …`), else nothing.
pub fn checklist(note: &str) -> Vec<String> {
    let strip = |line: &str| -> Option<String> {
        let line = line.trim();
        let line = line.strip_prefix(['-', '*', '•']).map(str::trim_start).or_else(|| {
            let digits = line.chars().take_while(char::is_ascii_digit).count();
            line[digits..].strip_prefix(['.', ')']).filter(|_| digits > 0).map(str::trim_start)
        })?;
        let line = line.strip_prefix("[ ]").or_else(|| line.strip_prefix("[x]")).or_else(|| line.strip_prefix("[X]")).unwrap_or(line).trim();
        (!line.is_empty()).then(|| line.to_owned())
    };
    note.lines().filter_map(strip).collect()
}

/// What a waiting ticket asks first, in a few words.
/// A ticket waiting on the person, as Needs you says it: whose it is, what
/// it asks first, how long it has waited, and whether that is long enough
/// to ask whether it is still needed ([`equipe_core::heartbeat::STALE_WAIT_AFTER`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitNote {
    pub who: Option<String>,
    pub what: Option<String>,
    pub waited: Option<u64>,
    pub stale: bool,
}

impl WaitNote {
    /// Its detail column: "mobile · Create the store account".
    pub fn line(&self) -> Option<String> {
        match (&self.who, &self.what) {
            (Some(who), Some(what)) => Some(format!("{who} · {what}")),
            (who, what) => who.clone().or_else(|| what.clone()),
        }
    }
}

/// [`WaitNote`] for a ticket waiting on the person; none for any other.
pub fn wait_note(model: &Model, t: &Ticket) -> Option<WaitNote> {
    if t.status != TicketStatus::Waiting {
        return None;
    }
    let waited = model.in_state_for(t);
    let stale = waited.is_some_and(|w| w >= equipe_core::heartbeat::STALE_WAIT_AFTER);
    Some(WaitNote { who: t.assignee.clone().or_else(|| t.owner.clone()), what: if t.ask_headline().is_some() { None } else { first_need(t) }, waited, stale })
}

pub fn first_need(t: &Ticket) -> Option<String> {
    let note = t.note.as_deref()?;
    equipe_core::board::waiting_needs(note).first().map(|s| equipe_core::protocol::links::words(s)).or_else(|| checklist(note).into_iter().next().map(|s| equipe_core::protocol::links::words(&s)))
}

// ── what accepting does ──

/// What accepting lands, per project: merge and push, merge only, or leave
/// the work on its branch.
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
            MergeWay::Push => t!("board.way_push"),
            MergeWay::Merge => t!("board.way_merge"),
            MergeWay::Branch => t!("board.way_branch"),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            MergeWay::Push => "push",
            MergeWay::Merge => "merge",
            MergeWay::Branch => "branch",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        MergeWay::ALL.into_iter().find(|w| w.code() == code)
    }
}

/// The commands A sends for a ticket that waits for the person: accept (and
/// land its branch `way`), resume, take on a proposal, merge what is not on
/// main — or, the way being "leave on branch", keep it there and stop asking.
pub fn yes_commands(squad: &str, t: &Ticket, way: Option<MergeWay>, note: &str) -> Vec<Command> {
    let squad = squad.to_owned();
    let merge = |way: Option<MergeWay>| match way {
        Some(MergeWay::Push) => Some(Command::Merge { squad: squad.clone(), ticket: t.id, push: true }),
        Some(MergeWay::Merge) => Some(Command::Merge { squad: squad.clone(), ticket: t.id, push: false }),
        Some(MergeWay::Branch) | None => None,
    };
    match t.status {
        TicketStatus::Waiting => vec![Command::Resume { squad, ticket: t.id, note: note.to_owned() }],
        // An idea started: ready for its owner, as a proposal taken on.
        TicketStatus::Idea => vec![Command::MoveTicket { squad, ticket: t.id, status: Some(TicketStatus::Todo), before: None }],
        TicketStatus::Done if t.waits_to_merge() && way == Some(MergeWay::Branch) => vec![Command::KeepOnBranch { squad, ticket: t.id }],
        TicketStatus::Done if t.not_on_main() => merge(way).into_iter().collect(),
        TicketStatus::Review if Model::merges(t) => std::iter::once(Command::Accept { squad: squad.clone(), ticket: t.id }).chain(merge(way)).collect(),
        TicketStatus::Done | TicketStatus::Cancelled => Vec::new(),
        _ => vec![Command::Accept { squad, ticket: t.id }],
    }
}

// ── bringing back a stalled run ──

/// The person's three ways back for a stalled ticket, each on the same
/// ticket, branch and worktree — never a new ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverHow {
    /// Its member goes on, in a fresh session.
    Resume,
    /// The next free member of its role starts a fresh run.
    Requeue,
    /// A member the person picks takes it over.
    Reassign,
}

impl RecoverHow {
    pub const ALL: [RecoverHow; 3] = [RecoverHow::Resume, RecoverHow::Requeue, RecoverHow::Reassign];

    pub fn label(self) -> &'static str {
        match self {
            RecoverHow::Resume => t!("recover.resume"),
            RecoverHow::Requeue => t!("recover.requeue"),
            RecoverHow::Reassign => t!("recover.reassign"),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            RecoverHow::Resume => "resume",
            RecoverHow::Requeue => "requeue",
            RecoverHow::Reassign => "reassign",
        }
    }
}

/// The member a stalled ticket's run was its member's: who resumes it.
pub fn stalled_member(t: &Ticket) -> Option<&str> {
    t.assignee.as_deref().or(t.owner.as_deref())
}

/// The role a requeue hands a stalled ticket to: its member's, as the team
/// says it; else the owner's name read as a role (`frontend-2` → `frontend`).
pub fn requeue_role(model: &Model, t: &Ticket) -> String {
    let who = stalled_member(t).unwrap_or_default();
    if let Some(m) = model.members.iter().find(|m| m.name == who) {
        return m.role.clone();
    }
    match who.rsplit_once('-') {
        Some((role, n)) if !role.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => role.to_owned(),
        _ => who.to_owned(),
    }
}

/// Who a stalled ticket can be reassigned to: the team but the PM and the
/// member it was with, in the team's order.
pub fn reassign_to(model: &Model, t: &Ticket) -> Vec<String> {
    let now = stalled_member(t);
    model
        .ordered()
        .into_iter()
        .filter(|m| m.presence != crate::state::Presence::Closed && !Model::is_pm(m) && Some(m.name.as_str()) != now)
        .map(|m| m.name.clone())
        .collect()
}

/// What a recovery keeps, as its card says it: the branch, the worktree,
/// the commit, how many files are uncommitted, and the latest blocker —
/// the first thing the person left open, else the latest send-back or
/// design QA reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub branch: Option<String>,
    pub worktree: Option<String>,
    pub head: Option<String>,
    pub dirty: Option<u32>,
    pub blocker: Option<String>,
}

pub fn kept(t: &Ticket) -> Kept {
    let run = t.execution.as_deref();
    let reopened = t.note.as_deref().map(str::trim).filter(|n| n.starts_with("Reopened") || n.starts_with("Design QA by ")).map(str::to_owned);
    Kept {
        branch: t.branch.clone(),
        worktree: t.worktree.as_ref().map(|w| w.display().to_string()),
        head: run.and_then(|r| r.head.clone()),
        dirty: run.and_then(|r| r.dirty),
        blocker: t.remaining.first().cloned().or(reopened),
    }
}

/// The command a recovery's confirmation sends: `key` is the card's own,
/// made when it opened, so a second click is the same recovery. `None` for
/// a reassignment with nobody picked.
pub fn recover_command(squad: &str, t: &Ticket, how: RecoverHow, to: Option<&str>, key: u64) -> Option<Command> {
    let how = match how {
        RecoverHow::Resume => Recovery::Resume,
        RecoverHow::Requeue => Recovery::Requeue,
        RecoverHow::Reassign => Recovery::Reassign(to.filter(|m| !m.is_empty())?.to_owned()),
    };
    Some(Command::Requeue { squad: squad.to_owned(), ticket: t.id, operation: format!("recover:{}:{key:x}", t.id), how })
}

/// Whether A on this ticket lands code, so the project's way is asked for.
pub fn needs_way(t: &Ticket) -> bool {
    (t.status == TicketStatus::Review && Model::merges(t)) || t.not_on_main()
}

/// Why accepted work isn't in main, in the person's words: what equipe
/// recorded (kept by choice, a conflict, a failed merge), else what the
/// project's way (`way`, this app's setting) says. `None` when it is on main.
pub fn off_main_why(t: &Ticket, way: Option<MergeWay>) -> Option<String> {
    if !t.not_on_main() {
        return None;
    }
    if t.landing_now() {
        return Some(t!("peek.why_landing").to_owned());
    }
    Some(match (&t.off_main, way) {
        (Some(OffMain::Kept), _) => t!("peek.why_kept").to_owned(),
        (Some(OffMain::Conflict { detail }), _) => t!("peek.why_conflict", detail = detail),
        (Some(OffMain::Failed { detail }), _) => t!("peek.why_failed", detail = detail),
        (None, Some(MergeWay::Branch)) => t!("peek.why_way_branch").to_owned(),
        (None, None) => t!("peek.why_way_ask").to_owned(),
        (None, Some(_)) => t!("peek.why_accepted_only").to_owned(),
    })
}

// ── taking an action back ──

/// An action held back for a moment: sent when its time comes, unless taken back.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub ticket: TicketId,
    /// What the toast says: `T-42 accepted · merge + push into web`.
    pub text: String,
    pub commands: Vec<Command>,
    pub due: Instant,
    /// Tickets as they were before an edit shown at once: put back if taken back.
    pub restore: Vec<Ticket>,
}

/// Actions held back, latest last.
#[derive(Debug, Clone, Default)]
pub struct Undo {
    pub pending: Vec<Pending>,
}

impl Undo {
    /// How long an action waits before it is sent.
    pub const DELAY: Duration = Duration::from_secs(5);

    pub fn push(&mut self, ticket: TicketId, text: String, commands: Vec<Command>, now: Instant) {
        self.pending.push(Pending { ticket, text, commands, due: now + Self::DELAY, restore: Vec::new() });
    }

    /// An edit already shown: `restore` is how the tickets were, put back if
    /// it is taken back.
    pub fn push_edit(&mut self, ticket: TicketId, text: String, commands: Vec<Command>, restore: Vec<Ticket>, now: Instant) {
        self.pending.push(Pending { ticket, text, commands, due: now + Self::DELAY, restore });
    }

    /// The actions whose time has come, to send now.
    pub fn take_due(&mut self, now: Instant) -> Vec<Pending> {
        let (due, keep): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut self.pending).into_iter().partition(|p| p.due <= now);
        self.pending = keep;
        due
    }

    /// Take back the latest action.
    pub fn undo(&mut self) -> Option<Pending> {
        self.pending.pop()
    }

    pub fn latest(&self) -> Option<&Pending> {
        self.pending.last()
    }

    /// Whole seconds left before `p` is sent, rounded up.
    pub fn seconds_left(p: &Pending, now: Instant) -> u64 {
        let left = p.due.saturating_duration_since(now);
        left.as_millis().div_ceil(1000) as u64
    }

    /// When [`Undo::seconds_left`] counts down next: its toast is drawn again then.
    pub fn next_count(p: &Pending, now: Instant) -> Instant {
        let left = Self::seconds_left(p, now);
        p.due.checked_sub(Duration::from_secs(left.saturating_sub(1))).unwrap_or(p.due)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Update;
    use crate::state::Clock;
    use equipe_core::protocol::rpc::Hello;
    use equipe_core::protocol::{Approval, Snapshot};
    use std::path::PathBuf;

    #[test]
    fn each_way_back_sends_its_own_recovery_under_the_cards_key() {
        let mut t = ticket(90, "in_progress", "web", &[]);
        t.assignee = Some("frontend-2".into());
        t.owner = Some("frontend".into());
        t.branch = Some("equipe/t-90".into());
        t.worktree = Some("/w/t90".into());
        t.note = Some("Reopened by the PM: the field overlaps.".into());
        t.execution = serde_json::from_value(serde_json::json!({
            "state": "stalled", "session": 1, "operation": "start:1", "generation": 1, "heartbeat_at": 0, "lease_expires_at": 0, "head": "3f9c2a1", "dirty": 3
        }))
        .ok()
        .map(Box::new);
        let sent = |how, to| recover_command("acme", &t, how, to, 0xab);
        let requeue = |how| Command::Requeue { squad: "acme".into(), ticket: 90, operation: "recover:90:ab".into(), how };
        assert_eq!(sent(RecoverHow::Resume, None), Some(requeue(Recovery::Resume)));
        assert_eq!(sent(RecoverHow::Requeue, None), Some(requeue(Recovery::Requeue)));
        assert_eq!(sent(RecoverHow::Reassign, Some("backend")), Some(requeue(Recovery::Reassign("backend".into()))));
        assert_eq!(sent(RecoverHow::Reassign, None), None, "a reassignment names its member");
        // The same card confirmed twice is one key; another card, another.
        assert_eq!(sent(RecoverHow::Resume, None), sent(RecoverHow::Resume, None));
        assert_ne!(recover_command("acme", &t, RecoverHow::Resume, None, 1), sent(RecoverHow::Resume, None));
        // What the card says is kept: the send-back is the latest blocker, until the person left one open.
        let k = kept(&t);
        assert_eq!((k.branch.as_deref(), k.worktree.as_deref(), k.head.as_deref(), k.dirty), (Some("equipe/t-90"), Some("/w/t90"), Some("3f9c2a1"), Some(3)));
        assert_eq!(k.blocker.as_deref(), Some("Reopened by the PM: the field overlaps."));
        t.remaining = vec!["The staging key".into()];
        assert_eq!(kept(&t).blocker.as_deref(), Some("The staging key"));
        t.note = Some("Handed in: done.".into());
        t.remaining.clear();
        assert_eq!(kept(&t).blocker, None, "an old hand-in is no blocker");
        // Requeue goes to its member's role; reassigning, to anyone else but the PM.
        let m = model(vec![t.clone()], &["web"]);
        assert_eq!(requeue_role(&m, &t), "frontend");
        assert_eq!(stalled_member(&t), Some("frontend-2"));
    }

    #[test]
    fn a_tickets_card_line_says_its_model_effort_and_why() {
        use equipe_core::protocol::tiers::{ModelTier, RiskTag, TicketModel, TierBy, TierReason};
        let mut t = ticket(7, "in_progress", "web", &[]);
        assert_eq!(model_line(&t), None, "an older daemon's ticket: nothing said");
        // The tests' screens speak Korean.
        t.model = Some(TicketModel { tier: Some(ModelTier::Deep), reason: TierReason::Risk, risk: vec![RiskTag::Auth, RiskTag::Payments], model: Some("opus".into()), effort: Some("high".into()), ..TicketModel::default() });
        assert_eq!(model_line(&t).as_deref(), Some("Opus · high — 인증·권한, 결제"));
        t.model = Some(TicketModel { tier: Some(ModelTier::Max), reason: TierReason::MemberFloor, model: Some("claude-opus-5-5".into()), ..TicketModel::default() });
        assert_eq!(model_line(&t).as_deref(), Some("Opus 5.5 · 기본 effort — 멤버 설정이 이미 더 강해요"), "the engine's own effort said so");
        t.model = Some(TicketModel { tier: Some(ModelTier::Deep), by: TierBy::Escalation, reason: TierReason::Escalated, escalations: 1, model: Some("gpt-6.1-sol".into()), effort: Some("high".into()), ..TicketModel::default() });
        assert_eq!(model_line(&t).as_deref(), Some("gpt-6.1-sol · high — 잘못 돌아와서 올렸어요 (1번)"), "another engine's id as it is");
        t.model = Some(TicketModel { tier: Some(ModelTier::Standard), by: TierBy::Person, reason: TierReason::Person, pinned: true, model: Some("sonnet".into()), effort: Some("medium".into()), ..TicketModel::default() });
        assert_eq!(model_line(&t).as_deref(), Some("Sonnet · medium — 직접 고름 · 고정"));
    }

    #[test]
    fn the_person_raises_lowers_pins_and_gives_back_a_tickets_tier() {
        use equipe_core::protocol::tiers::{ModelTier, TicketModel, TierBy};
        let mut t = ticket(7, "todo", "web", &[]);
        t.model = Some(TicketModel { tier: Some(ModelTier::Strong), ..TicketModel::default() });
        let set = |tier, pinned| Some(Command::SetTicketTier { squad: "acme".into(), ticket: 7, tier, pinned });
        assert_eq!(tier_command("acme", &t, TierAct::Raise), set(Some(ModelTier::Deep), false));
        assert_eq!(tier_command("acme", &t, TierAct::Lower), set(Some(ModelTier::Standard), false), "lower: the person's call");
        assert_eq!(tier_command("acme", &t, TierAct::Pin), set(Some(ModelTier::Strong), true));
        assert_eq!(tier_command("acme", &t, TierAct::Auto), None, "equipe's choice already");
        // Theirs, pinned at the top: raising changes nothing; a pin keeps through a step down; back to equipe.
        t.model = Some(TicketModel { tier: Some(ModelTier::Max), by: TierBy::Person, pinned: true, ..TicketModel::default() });
        assert_eq!(tier_command("acme", &t, TierAct::Raise), None);
        assert_eq!(tier_command("acme", &t, TierAct::Lower), set(Some(ModelTier::Deep), true));
        assert_eq!(tier_command("acme", &t, TierAct::Pin), set(Some(ModelTier::Max), false), "a pin let go");
        assert_eq!(tier_command("acme", &t, TierAct::Auto), set(None, false));
    }

    #[test]
    fn the_ticket_model_menu_offers_fable_marked_with_its_cost_and_sends_one_pick_per_change() {
        use equipe_core::protocol::tiers::{ModelPick, TicketModel};
        assert_eq!(PICKABLE[0], "fable");
        assert!(is_premium_alias("fable") && !is_premium_alias("opus"));
        assert!(pick_hint("fable").to_lowercase().contains("opus"), "{}", pick_hint("fable"));
        let mut t = ticket(7, "todo", "web", &[]);
        assert_eq!(model_pick_command("acme", &t, Some("fable")), Some(Command::SetTicketModel { squad: "acme".into(), ticket: 7, model: Some("fable".into()) }));
        assert_eq!(model_pick_command("acme", &t, None), None, "nothing picked: nothing to let go");
        t.model = Some(TicketModel { pick: Some(ModelPick { model: "fable".into(), by: "you".into(), at: 1 }), ..TicketModel::default() });
        assert_eq!(model_pick_command("acme", &t, Some("fable")), None, "already so");
        assert_eq!(model_pick_command("acme", &t, None), Some(Command::SetTicketModel { squad: "acme".into(), ticket: 7, model: None }));
    }

    fn ticket(id: u32, status: &str, project: &str, deps: &[u32]) -> Ticket {
        serde_json::from_value(serde_json::json!({
            "id": id, "title": format!("title {id}"), "body": "", "status": status, "owner": "backend", "assignee": null,
            "project": project, "depends_on": deps, "branch": null, "created_by": "pm", "note": null
        }))
        .unwrap()
    }

    fn model(tickets: Vec<Ticket>, projects: &[&str]) -> Model {
        let mut m = Model::new("acme");
        m.apply(
            Update::Attached(Hello {
                version: "x".into(),
                snapshot: Snapshot { squad: "acme".into(), tickets, projects: projects.iter().map(PathBuf::from).collect(), ..Default::default() },
                features: Vec::new(),
            }),
            Clock { hour: 9, minute: 0, second: 0 },
        );
        m
    }

    fn ids(rows: &[Row]) -> Vec<u32> {
        items(rows).into_iter().filter_map(|n| if let Need::Ticket(id) = n { Some(id) } else { None }).collect()
    }

    fn headings(rows: &[Row]) -> Vec<String> {
        rows.iter().filter_map(|r| if let Row::Heading { label, .. } = r { Some(label.clone()) } else { None }).collect()
    }

    #[test]
    fn needs_you_lists_what_waits_on_the_person_with_who_asks_what_and_how_long() {
        const DAY: u64 = 24 * 60 * 60;
        let mut old = ticket(4, "waiting", "/p", &[]);
        old.note = Some("Waiting on you:\n- [ ] Create the App Store account\n- [ ] Check it on a real phone".into());
        old.owner = Some("mobile".into());
        let mut fresh = ticket(7, "waiting", "/p", &[]);
        fresh.note = Some("Waiting on you:\n- [ ] Approve the copy".into());
        let mut m = model(vec![old, fresh, ticket(5, "review", "/p", &[]), ticket(6, "in_progress", "/p", &[])], &["/p"]);
        m.unix = 2_000_000_000;
        m.since.insert(4, m.unix - 9 * DAY);
        m.since.insert(7, m.unix - 2 * 60 * 60);
        let ask: Approval = serde_json::from_value(serde_json::json!({"id": 3, "session": 2, "member": "backend", "ticket": 6, "tool": "Bash", "action": "git push", "reason": null})).unwrap();
        m.approvals.push(ask);
        let rows = inbox(&m, &Filter::default());
        // Everything that waits: the request first, then the tickets put down for the person, the longest waiting first, then the review.
        assert_eq!(items(&rows), vec![Need::Permission(3), Need::Ticket(4), Need::Ticket(7), Need::Ticket(5)]);
        // A wait says whose it is, what it asks first, how long — and that it went stale.
        let t = |id: u32| m.tickets.iter().find(|t| t.id == id).unwrap();
        let note = wait_note(&m, t(4)).unwrap();
        assert_eq!(note, WaitNote { who: Some("mobile".into()), what: Some("Create the App Store account".into()), waited: Some(9 * DAY), stale: true });
        assert_eq!(note.line().as_deref(), Some("mobile · Create the App Store account"));
        let fresh = wait_note(&m, t(7)).unwrap();
        assert_eq!((fresh.who.as_deref(), fresh.stale), (Some("backend"), false), "two hours: not stale");
        assert_eq!(wait_note(&m, t(5)), None, "handed in: not a wait");
    }

    #[test]
    fn all_work_groups_by_status_with_the_finished_folded_in_one_line() {
        let mut tickets = vec![ticket(1, "proposed", "/p", &[]), ticket(2, "todo", "/p", &[]), ticket(3, "in_progress", "/p", &[]), ticket(4, "waiting", "/p", &[]), ticket(5, "review", "/p", &[])];
        tickets.extend((10..18).map(|i| ticket(i, "done", "/p", &[])));
        let m = model(tickets, &["/p"]);
        let view = View { menu: Menu::All, ..Default::default() };
        let rows = all(&m, &view, &Filter::default(), GroupBy::Status);
        assert_eq!(ids(&rows), vec![4, 5, 3, 2], "by what needs attention; the proposal waits in triage");
        assert_eq!(headings(&rows), vec!["내 차례", "검토", "작업 중", "할 일"]);
        // Nothing finished within the week is known: the line says so and opens to the window.
        assert_eq!(rows.last(), Some(&Row::Done { count: 0, total: 8, open: false, window: DoneWindow::Week }));
        let open = View { done_open: true, window: DoneWindow::All, ..view.clone() };
        assert_eq!(ids(&all(&m, &open, &Filter::default(), GroupBy::Status)).len(), 12);
        // Triage: the proposals alone, its heading saying what to do.
        let triage_view = View { triage: true, ..view };
        let sorted = super::rows(&m, &triage_view, &[]);
        assert_eq!((ids(&sorted), headings(&sorted)), (vec![1], vec!["분류 필요".to_string()]));
        assert_eq!(proposals(&m, &Filter::default()).len(), 1);
        // Asked for by the filter, they show in the list too.
        assert_eq!(ids(&all(&m, &View::default(), &Filter::parse("status:proposed"), GroupBy::Status)), vec![1]);
    }

    #[test]
    fn the_finished_window_reaches_back_as_far_as_asked() {
        let mut m = model(vec![ticket(1, "done", "/p", &[]), ticket(2, "done", "/p", &[]), ticket(3, "done", "/p", &[])], &["/p"]);
        m.unix = 100 * 86_400;
        m.since.insert(1, m.unix - 86_400);
        m.since.insert(2, m.unix - 20 * 86_400);
        let view = |window| View { menu: Menu::All, done_open: true, window, ..Default::default() };
        assert_eq!(ids(&all(&m, &view(DoneWindow::Week), &Filter::default(), GroupBy::Status)), vec![1]);
        assert_eq!(ids(&all(&m, &view(DoneWindow::Month), &Filter::default(), GroupBy::Status)), vec![1, 2]);
        assert_eq!(ids(&all(&m, &view(DoneWindow::All), &Filter::default(), GroupBy::Status)), vec![1, 2, 3]);
    }

    #[test]
    fn grouping_by_project_member_and_dependency_order() {
        let tickets = vec![ticket(1, "todo", "/a", &[]), ticket(2, "todo", "/b", &[1]), ticket(3, "in_progress", "/a", &[]), ticket(4, "todo", "/b", &[2])];
        let m = model(tickets, &["/a", "/b"]);
        let view = View { menu: Menu::All, ..Default::default() };
        let rows = all(&m, &view, &Filter::default(), GroupBy::Project);
        assert_eq!(headings(&rows), vec!["a", "b"]);
        assert_eq!(ids(&rows), vec![3, 1, 2, 4], "in progress before to do, within a project");
        let rows = all(&m, &view, &Filter::default(), GroupBy::Deps);
        assert!(rows.contains(&Row::Item { need: Need::Ticket(4), depth: 2 }));
        assert_eq!(headings(&all(&m, &view, &Filter::default(), GroupBy::Member)), vec!["backend"]);
        assert!(headings(&all(&m, &view, &Filter::default(), GroupBy::None)).is_empty());
    }

    #[test]
    fn filter_words_narrow_and_finding_reaches_finished_work() {
        let mut a = ticket(1, "todo", "/a", &[9]);
        a.title = "Login page".into();
        let mut b = ticket(2, "done", "/a", &[]);
        b.body = "fix the login redirect".into();
        let c = ticket(3, "todo", "/b", &[]);
        let m = model(vec![a, b, c, ticket(9, "in_progress", "/a", &[])], &["/a", "/b"]);
        let view = View { menu: Menu::All, ..Default::default() };
        let find = |q: &str| ids(&all(&m, &view, &Filter::parse(q), GroupBy::Status));
        assert_eq!(find("LOGIN"), vec![1, 2], "open first, then the finished, opened");
        assert_eq!(find("t-3"), vec![3]);
        assert_eq!(find("3"), vec![3], "a bare number finds its ticket");
        assert_eq!(find("#2"), vec![2], "finished work too");
        assert_eq!(find("is:blocked"), vec![1]);
        assert_eq!(find("project:b"), vec![3]);
        assert_eq!(find("status:todo project:a"), vec![1]);
        assert_eq!(find("nothing"), Vec::<u32>::new());
        let f = Filter::parse("project:web is:quiet words here not-on-main");
        assert_eq!((f.project, f.quiet, f.not_on_main, f.words.len()), (vec!["web".to_string()], true, true, 2));
        assert_eq!(chips("project:web hello is:live"), vec!["project:web", "is:live"]);
        assert_eq!(toggle_word("project:web", "is:live"), "project:web is:live");
        assert_eq!(toggle_word("project:web is:live", "project:web"), "is:live");
    }

    #[test]
    fn where_the_pm_accepts_the_inbox_keeps_only_what_is_the_persons() {
        let mut from_member = ticket(3, "proposed", "/p", &[]);
        from_member.created_by = "backend".into();
        let mut conflicted = ticket(7, "done", "/p", &[]);
        conflicted.branch = Some("b".into());
        conflicted.merged = Some(false);
        conflicted.off_main = Some(equipe_core::protocol::OffMain::Conflict { detail: "x".into() });
        let mut stuck = ticket(8, "proposed", "/p", &[]);
        stuck.note = Some("Couldn't start: b conflicts with the work before it".into());
        let tickets = vec![ticket(5, "review", "/p", &[]), from_member, ticket(4, "proposed", "/p", &[]), ticket(6, "waiting", "/p", &[]), conflicted, stuck];
        let mut m = model(tickets, &["/p"]);
        m.pm_accepts = true;
        // Handed-in work, a member's proposal, a conflict its owner resolves and a ticket that
        // couldn't start are the PM's; the PM's own proposal and the person's part stay.
        assert_eq!(ids(&inbox(&m, &Filter::default())), vec![6, 4]);
        assert_eq!(proposals(&m, &Filter::default()).iter().map(|t| t.id).collect::<Vec<_>>(), vec![4], "nothing else to sort");
        m.pm_accepts = false;
        assert_eq!(ids(&inbox(&m, &Filter::default())), vec![6, 5, 3, 4, 8, 7], "the person accepting: all of it, as before");
    }

    #[test]
    fn code_the_pm_changed_itself_waits_for_the_person_even_where_the_pm_accepts() {
        let mut own = ticket(2, "review", "/p", &[]);
        own.assignee = Some("pm".into());
        let mut teams = ticket(3, "review", "/p", &[]);
        teams.assignee = Some("frontend".into());
        let mut m = model(vec![own, teams], &["/p"]);
        m.pm_accepts = true;
        assert_eq!(ids(&inbox(&m, &Filter::default())), vec![2], "the PM's own work is the person's to accept; the team's is the PM's");
    }

    #[test]
    fn ideas_wait_quietly_in_their_own_view_until_the_pm_brings_one_back_and_a_starts_it() {
        let mut brought = ticket(2, "proposed", "/p", &[]);
        brought.note = Some(format!("{}지금 출시 직후라 맞아요", equipe_core::protocol::WHY_NOW));
        brought.created_by = "frontend".into();
        let mut m = model(vec![ticket(1, "idea", "/p", &[]), brought.clone(), ticket(3, "todo", "/p", &[])], &["/p"]);
        m.pm_accepts = true;
        let inbox_ids: Vec<Need> = items(&inbox(&m, &Filter::default()));
        assert_eq!(inbox_ids, vec![Need::Ticket(2)], "the idea brought back asks, even where the PM accepts; a kept one doesn't");
        assert_eq!(brought.why_now(), Some("지금 출시 직후라 맞아요"));
        let everything = all(&m, &View::default(), &Filter::default(), GroupBy::None);
        assert!(!items(&everything).contains(&Need::Ticket(1)), "not among all the work");
        let ideas = all(&m, &View::default(), &Filter::parse("status:idea"), GroupBy::None);
        assert_eq!(items(&ideas), vec![Need::Ticket(1)], "but in their view");
        assert_eq!(builtin_views()[ideas_view()].query, "status:idea");
        let idea = &m.tickets[0];
        assert_eq!(yes_commands("acme", idea, None, ""), vec![Command::MoveTicket { squad: "acme".into(), ticket: 1, status: Some(TicketStatus::Todo), before: None }]);
    }

    #[test]
    fn the_inbox_runs_permission_waiting_review_proposed_not_on_main() {
        let mut merged_not = ticket(7, "done", "/p", &[]);
        merged_not.branch = Some("b".into());
        merged_not.merged = Some(false);
        let mut m = model(vec![ticket(5, "review", "/p", &[]), ticket(6, "review", "/p", &[]), ticket(8, "todo", "/p", &[6]), ticket(3, "proposed", "/p", &[]), ticket(4, "waiting", "/p", &[]), merged_not], &["/p"]);
        let ask: Approval = serde_json::from_value(serde_json::json!({"id": 1, "session": 2, "member": "m", "ticket": 9, "tool": "Bash", "action": "ls", "reason": null})).unwrap();
        m.approvals.push(ask);
        let rows = inbox(&m, &Filter::default());
        assert_eq!(headings(&rows), vec!["허락 요청", "내 차례", "검토", "제안", "수락했지만 아직 main에 안 합쳐짐"]);
        let hints: Vec<Option<String>> = rows.iter().filter_map(|r| if let Row::Heading { hint, .. } = r { Some(hint.clone()) } else { None }).collect();
        assert_eq!(hints.iter().filter(|h| h.is_some()).count(), 1, "only the not-merged heading explains itself");
        assert_eq!(hints.last().cloned().flatten().as_deref(), Some("수락한 작업이 멤버 브랜치에만 있어요. 합치면 main에 들어가요."));
        assert_eq!(items(&rows)[0], Need::Permission(1));
        // The review that unblocks something comes first.
        assert_eq!(ids(&rows), vec![4, 6, 5, 3, 7]);
        assert_eq!(m.needs_you_count(), 6);
        // Each section of work to accept, start or merge is done all at once from its heading.
        let all: Vec<Option<All>> = rows.iter().filter_map(|r| if let Row::Heading { all, .. } = r { Some(all.clone()) } else { None }).collect();
        assert_eq!(all[0], None, "a permission is answered one by one");
        assert_eq!(all[1], None, "the person's own part is theirs to do");
        assert_eq!(all[2], Some(All { what: AllOf::Accept, ids: vec![6, 5] }));
        assert_eq!(all[3], Some(All { what: AllOf::Start, ids: vec![3] }));
        assert_eq!(all[4], Some(All { what: AllOf::Merge, ids: vec![7] }));
    }

    #[test]
    fn decisions_waiting_for_days_get_their_own_group_with_one_ask_to_the_pm_and_none_is_closed() {
        use equipe_core::protocol::decide::{Choice, Question, QuestionSet};
        let mut m = model(vec![ticket(5, "in_progress", "/p", &[])], &["/p"]);
        let day = 86_400;
        m.unix = 20 * day;
        let q = Question { question: "Which?".into(), options: vec![Choice { label: "a".into(), ..Choice::default() }, Choice { label: "b".into(), ..Choice::default() }], ..Question::default() };
        let set = |id: u64, ticket: Option<u32>, ago: u64| QuestionSet { id, session: 1, member: "pm".into(), ticket, questions: vec![q.clone()], asked_at: 20 * day - ago, review: false, retro: None };
        m.asked.load(vec![set(1, None, 9 * day), set(2, Some(5), 5 * day), set(3, None, day), set(4, None, 3600)]);
        let rows = inbox(&m, &Filter::default());
        assert_eq!(headings(&rows), vec!["결정 필요", "3일 넘은 질문"]);
        assert_eq!(items(&rows), [4, 3, 2, 1].map(Need::Questions), "the newest first; of the older, the one holding work up first");
        let all: Vec<Option<All>> = rows.iter().filter_map(|r| if let Row::Heading { all, .. } = r { Some(all.clone()) } else { None }).collect();
        assert_eq!(all, [None, Some(All { what: AllOf::Tidy, ids: Vec::new() })]);
        assert_eq!(m.needs_you_count(), 4, "every one still counts: nothing is closed for its age");
    }

    #[test]
    fn after_an_action_the_next_in_the_section_then_the_next_section_comes_up() {
        let list = [Need::Ticket(1), Need::Ticket(2), Need::Ticket(3)];
        assert_eq!(advance(&list, &[Need::Ticket(1), Need::Ticket(3)], Need::Ticket(2)), Some(Need::Ticket(3)));
        assert_eq!(advance(&list, &[Need::Ticket(1), Need::Ticket(2)], Need::Ticket(3)), Some(Need::Ticket(2)), "the last: the one before");
        assert_eq!(advance(&list, &[], Need::Ticket(1)), None);
        // Acting hides it from the inbox until the daemon says it changed.
        let mut m = model(vec![ticket(1, "review", "/p", &[]), ticket(2, "review", "/p", &[])], &["/p"]);
        let before = items(&inbox(&m, &Filter::default()));
        m.act_on(1);
        let after = items(&inbox(&m, &Filter::default()));
        assert_eq!(advance(&before, &after, Need::Ticket(1)), Some(Need::Ticket(2)));
        m.unact(1);
        assert_eq!(items(&inbox(&m, &Filter::default())).len(), 2, "taken back: it waits again");
    }

    #[test]
    fn the_pick_stays_while_it_shows_and_moves_with_the_arrows() {
        let m = model((1..=3).map(|i| ticket(i, "todo", "/p", &[])).collect(), &["/p"]);
        let mut view = View { menu: Menu::All, ..Default::default() };
        let rows = rows(&m, &view, &[]);
        assert_eq!(selected(&rows, &view), Some(Need::Ticket(1)));
        for _ in 0..3 {
            step(&rows, &mut view, 1);
        }
        assert_eq!(selected(&rows, &view), Some(Need::Ticket(3)), "stops at the end");
        view.selected = Some(Need::Ticket(99));
        assert_eq!(selected(&rows, &view), Some(Need::Ticket(1)), "one that went away falls back to the first");
    }

    #[test]
    fn yes_lands_work_the_projects_way() {
        let mut review = ticket(1, "review", "/p", &[]);
        review.branch = Some("b".into());
        let accept = Command::Accept { squad: "s".into(), ticket: 1 };
        assert_eq!(yes_commands("s", &review, Some(MergeWay::Push), ""), vec![accept.clone(), Command::Merge { squad: "s".into(), ticket: 1, push: true }]);
        assert_eq!(yes_commands("s", &review, Some(MergeWay::Merge), ""), vec![accept.clone(), Command::Merge { squad: "s".into(), ticket: 1, push: false }]);
        assert_eq!(yes_commands("s", &review, Some(MergeWay::Branch), ""), vec![accept]);
        assert!(needs_way(&review));
        let waiting = ticket(2, "waiting", "/p", &[]);
        assert_eq!(yes_commands("s", &waiting, None, "did it"), vec![Command::Resume { squad: "s".into(), ticket: 2, note: "did it".into() }]);
        assert!(!needs_way(&waiting));
        let mut task = ticket(3, "review", "/p", &[]);
        task.kind = TicketKind::Task;
        task.branch = Some("b".into());
        assert!(!needs_way(&task), "a task's work goes into the squad's folder unasked");
        assert_eq!(MergeWay::parse("merge"), Some(MergeWay::Merge));
    }

    #[test]
    fn work_not_in_main_merges_the_projects_way_or_stays_on_its_branch_for_good() {
        let mut done = ticket(4, "done", "/p", &[]);
        done.branch = Some("equipe/t-4".into());
        done.merged = Some(false);
        assert_eq!(yes_commands("s", &done, Some(MergeWay::Push), ""), vec![Command::Merge { squad: "s".into(), ticket: 4, push: true }]);
        assert_eq!(yes_commands("s", &done, Some(MergeWay::Merge), ""), vec![Command::Merge { squad: "s".into(), ticket: 4, push: false }]);
        assert_eq!(yes_commands("s", &done, Some(MergeWay::Branch), ""), vec![Command::KeepOnBranch { squad: "s".into(), ticket: 4 }], "kept: it stops asking");
        assert!(yes_commands("s", &done, None, "").is_empty(), "no way yet: ask first");
        let kept = Ticket { off_main: Some(OffMain::Kept), ..done.clone() };
        assert!(yes_commands("s", &kept, Some(MergeWay::Branch), "").is_empty(), "kept already");
        assert_eq!(yes_commands("s", &kept, Some(MergeWay::Merge), "").len(), 1, "and it can still be merged");
    }

    #[test]
    fn why_work_isnt_in_main_says_what_is_known() {
        let mut done = ticket(4, "done", "/p", &[]);
        done.branch = Some("equipe/t-4".into());
        done.merged = Some(false);
        assert_eq!(off_main_why(&done, None).as_deref(), Some(t!("peek.why_way_ask")));
        assert_eq!(off_main_why(&done, Some(MergeWay::Branch)).as_deref(), Some(t!("peek.why_way_branch")));
        assert_eq!(off_main_why(&done, Some(MergeWay::Push)).as_deref(), Some(t!("peek.why_accepted_only")));
        let clash = Ticket { off_main: Some(OffMain::Conflict { detail: "README.md".into() }), ..done.clone() };
        let why = off_main_why(&clash, Some(MergeWay::Merge)).unwrap();
        assert!(why.contains("충돌") && why.contains("README.md"), "{why}");
        let failed = Ticket { off_main: Some(OffMain::Failed { detail: "main is checked out".into() }), ..done.clone() };
        assert!(off_main_why(&failed, None).unwrap().contains("main is checked out"));
        let kept = Ticket { off_main: Some(OffMain::Kept), ..done.clone() };
        assert_eq!(off_main_why(&kept, Some(MergeWay::Push)).as_deref(), Some(t!("peek.why_kept")));
        assert_eq!(off_main_why(&Ticket { merged: Some(true), ..done }, None), None, "on main: nothing to explain");
    }

    #[test]
    fn an_action_waits_five_seconds_and_can_be_taken_back() {
        let t0 = Instant::now();
        let mut undo = Undo::default();
        undo.push(1, "T-1".into(), vec![Command::Cancel { squad: "s".into(), ticket: 1, by: None, why: None }], t0);
        undo.push(2, "T-2".into(), vec![Command::Cancel { squad: "s".into(), ticket: 2, by: None, why: None }], t0 + Duration::from_secs(2));
        assert_eq!(Undo::seconds_left(undo.latest().unwrap(), t0 + Duration::from_secs(2)), 5);
        assert_eq!(Undo::seconds_left(undo.latest().unwrap(), t0 + Duration::from_millis(2500)), 5, "rounded up");
        // The toast counts down at each whole second, and only then.
        let p = undo.latest().unwrap();
        let next = Undo::next_count(p, t0 + Duration::from_millis(2500));
        assert_eq!(Undo::seconds_left(p, next), 4);
        assert_eq!(Undo::seconds_left(p, next - Duration::from_millis(1)), 5);
        assert_eq!(Undo::next_count(p, p.due), p.due, "sent then");
        assert!(undo.take_due(t0 + Duration::from_secs(4)).is_empty());
        let due = undo.take_due(t0 + Duration::from_secs(5));
        assert_eq!(due.iter().map(|p| p.ticket).collect::<Vec<_>>(), vec![1]);
        assert_eq!(undo.undo().map(|p| p.ticket), Some(2), "U takes back the latest");
        assert!(undo.take_due(t0 + Duration::from_secs(60)).is_empty(), "taken back: never sent");
    }

    #[test]
    fn a_waiting_note_becomes_a_checklist_and_its_first_need() {
        let note = "Needs your part:\n- [ ] Create the API key\n- add it to .env.local\n2. restart\n\nthanks";
        assert_eq!(checklist(note), vec!["Create the API key", "add it to .env.local", "restart"]);
        assert!(checklist("nothing listed").is_empty());
        let mut t = ticket(1, "waiting", "/p", &[]);
        t.note = Some(note.into());
        assert_eq!(first_need(&t).as_deref(), Some("Create the API key"));
        // A long link in the need is not what the one-line summary says.
        t.note = Some(equipe_core::board::waiting_note(&["Sign in at https://ap-northeast-2.signin.aws.amazon.com/v1/authorize?client_id=arn%3Aaws&state=abc and type the code".to_owned()], None));
        assert_eq!(first_need(&t).as_deref(), Some("Sign in at and type the code"));
    }

    /// A member on `ticket`, in the middle of a turn (`working`) or between turns.
    fn on(m: &mut Model, session: u64, ticket: u32, working: bool) {
        m.members.push(crate::state::Member {
            session,
            name: format!("m{session}"),
            role: "frontend".into(),
            presence: if working { crate::state::Presence::Working } else { crate::state::Presence::Ready },
            verb: crate::state::Verb::Working,
            ticket: Some(ticket),
            memos: 0,
            context: None,
            model: None,
            asked: None,
            engine: None,
            estimate: None,
            target: None,
            last_seen: 0,
            failed: false,
        });
    }

    fn rows_of(g: &SideGroup) -> Vec<(u32, Live)> {
        g.rows.clone()
    }

    #[test]
    fn the_sidebar_lists_only_live_work_the_persons_turn_first() {
        let mut task = ticket(20, "in_progress", "/a", &[]);
        task.kind = TicketKind::Task;
        task.project = None;
        let tickets = vec![
            ticket(1, "todo", "/a", &[]),
            ticket(2, "review", "/a", &[]),
            ticket(3, "in_progress", "/a", &[]),
            ticket(4, "in_progress", "/a", &[]),
            ticket(5, "proposed", "/a", &[]),
            ticket(6, "done", "/a", &[]),
            ticket(7, "waiting", "/a", &[]),
            ticket(8, "cancelled", "/a", &[]),
            ticket(9, "todo", "/b", &[]),
            task,
        ];
        let mut m = model(tickets, &["/a", "/b"]);
        on(&mut m, 2, 3, true);
        on(&mut m, 3, 4, false);
        let groups = side_groups(&m);
        let names: Vec<Option<String>> = groups.iter().map(|g| g.name.clone()).collect();
        assert_eq!(names, [Some("a".to_string()), Some("b".to_string())], "the shared folder only while something in it is live");
        assert_eq!(rows_of(&groups[0]), [(7, Live::YourTurn), (3, Live::Working)], "no review, proposal, to do, idle work or finished");
        assert_eq!((groups[0].working, groups[0].waiting, groups[0].more), (1, 1, 0));
        assert!(groups[1].is_quiet() && groups[1].rows.is_empty(), "a project with nothing live is one line");
        assert_eq!(groups[0].at, Some(0));
        // The member on the shared folder's task gets to work: the folder shows, last.
        on(&mut m, 4, 20, true);
        let groups = side_groups(&m);
        assert_eq!((groups[2].name.clone(), rows_of(&groups[2])), (None, vec![(20, Live::Working)]));
        // A member asking permission on its ticket: the person's turn.
        let ask: Approval = serde_json::from_value(serde_json::json!({"id": 1, "session": 3, "member": "m3", "ticket": 4, "tool": "Bash", "action": "ls", "reason": null})).unwrap();
        m.approvals.push(ask);
        assert_eq!(rows_of(&side_groups(&m)[0]), [(7, Live::YourTurn), (4, Live::YourTurn), (3, Live::Working)]);
        // Answered here: it leaves until the daemon moves it.
        m.act_on(7);
        assert_eq!(rows_of(&side_groups(&m)[0]).first(), Some(&(4, Live::YourTurn)));
        assert_eq!(live(&m, &m.tickets[5]), None, "done is never live");
    }

    #[test]
    fn a_project_shows_five_live_rows_and_says_how_many_more() {
        let mut tickets: Vec<Ticket> = (1..=7).map(|i| ticket(i, "in_progress", "/a", &[])).collect();
        tickets.push(ticket(8, "waiting", "/a", &[]));
        let mut m = model(tickets, &["/a"]);
        for i in 1..=7 {
            on(&mut m, u64::from(i) + 10, i, true);
        }
        m.since.insert(2, 500);
        let g = &side_groups(&m)[0];
        assert_eq!(g.rows.len(), SIDE_CAP);
        assert_eq!((g.more, g.working, g.waiting), (3, 7, 1));
        assert_eq!(g.rows[0], (8, Live::YourTurn), "the person's turn is never behind the cap");
        assert_eq!(g.rows[1], (2, Live::Working), "then the latest to start");
        assert_eq!(&g.rows[2..], [(7, Live::Working), (6, Live::Working), (5, Live::Working)]);
    }

    #[test]
    fn what_finished_today_counts_from_local_midnight() {
        let now = 1_760_600_000;
        let midnight = crate::state::local_midnight(now);
        assert!(midnight <= now && now - midnight < 86_400 + 3_600);
        assert_eq!(crate::state::local_hm(midnight), "00:00");
        assert_eq!(crate::state::local_midnight(midnight), midnight, "midnight is the day's own start");
        assert!(crate::state::local_midnight(midnight - 1) < midnight, "a second before it is yesterday");
        let mut m = model(vec![ticket(1, "done", "/a", &[]), ticket(2, "done", "/a", &[]), ticket(3, "cancelled", "/a", &[]), ticket(4, "done", "/a", &[]), ticket(5, "in_progress", "/a", &[])], &["/a"]);
        m.since.insert(1, midnight - 60);
        m.since.insert(2, midnight + 60);
        m.since.insert(3, midnight + 60);
        m.since.insert(5, midnight + 60);
        m.unix = midnight + 3_600;
        assert_eq!(m.done_today(), 1, "yesterday's, cancelled, unknown and open don't count");
        // Past the next midnight, today's became yesterday's.
        m.unix = midnight + 86_400 + 3_600;
        assert_eq!(m.done_today(), 0);
        // Finished before the window attached: the journal's time says when.
        let mut early = ticket(9, "done", "/a", &[]);
        early.updated_at = Some(midnight + 120);
        let mut m = model(vec![early, ticket(10, "done", "/a", &[])], &["/a"]);
        m.unix = midnight + 3_600;
        assert_eq!(m.done_today(), 1);
        assert_eq!(recent_done_view(), 1);
        assert_eq!(builtin_views()[recent_done_view()].query, "status:done");
    }

    #[test]
    fn a_headers_name_opens_the_projects_page_its_chevron_folds() {
        let mut folded = BTreeSet::new();
        assert_eq!(head_click(HeadClick::Name, Some("web"), &mut folded), Some("web".into()));
        assert!(folded.is_empty(), "the name doesn't fold");
        assert_eq!(head_click(HeadClick::Name, Some("web"), &mut folded), Some("web".into()), "again: the same page, never every project");
        assert_eq!(head_click(HeadClick::Chevron, Some("web"), &mut folded), None, "the chevron opens nothing");
        assert!(folded.contains("web"));
        head_click(HeadClick::Chevron, Some("web"), &mut folded);
        assert!(folded.is_empty(), "and unfolds");
        assert_eq!(head_click(HeadClick::Name, None, &mut folded), None, "the squad's group has no page: it folds");
        assert!(folded.contains(""));
    }

    #[test]
    fn a_projects_page_holds_its_own_work_what_waits_on_the_person_first() {
        let mut tickets = vec![ticket(1, "todo", "/web", &[]), ticket(2, "in_progress", "/web", &[]), ticket(3, "waiting", "/web", &[]), ticket(4, "idea", "/web", &[]), ticket(5, "cancelled", "/web", &[]), ticket(6, "in_progress", "/api", &[])];
        tickets.extend((10..23).map(|i| ticket(i, "done", "/web", &[])));
        let mut m = model(tickets, &["/web", "/api"]);
        m.since.insert(10, 500);
        let work = project_work(&m, "web");
        assert_eq!(work.iter().map(|(w, _)| *w).collect::<Vec<_>>(), [WorkPart::NeedsYou, WorkPart::Working, WorkPart::Next, WorkPart::Done]);
        assert_eq!(work[0].1, [3], "its turn: the person's");
        assert_eq!(work[1].1, [2], "another project's work is never here");
        assert_eq!(work[2].1, [1]);
        assert_eq!(work[3].1.len(), PAGE_DONE, "the latest finished only");
        assert_eq!(work[3].1[0], 10, "the latest first");
        assert!(!work.iter().any(|(_, ids)| ids.contains(&4) || ids.contains(&5)), "ideas and what was cancelled are kept elsewhere");
        assert_eq!(project_work(&m, "api").iter().map(|(w, _)| *w).collect::<Vec<_>>(), [WorkPart::Working], "the empty parts left out");
    }

    fn at_work(session: u64, ticket: u32, last_seen: u64, failed: bool, done_at: Option<u64>) -> crate::state::Member {
        crate::state::Member {
            session,
            name: format!("m{session}"),
            role: "backend".into(),
            presence: crate::state::Presence::Working,
            verb: crate::state::Verb::Working,
            ticket: Some(ticket),
            memos: 0,
            context: None,
            model: None,
            asked: None,
            engine: None,
            estimate: done_at.map(|at| equipe_core::protocol::Estimate { done_at: Some(at), ..Default::default() }),
            target: None,
            last_seen,
            failed,
        }
    }

    #[test]
    fn work_under_way_needs_a_look_when_it_failed_went_quiet_or_ran_late() {
        let now = 100_000;
        let mut m = model((1..=6).map(|i| ticket(i, "in_progress", "/web", &[])).collect(), &["/web"]);
        m.unix = now;
        m.members = vec![
            at_work(11, 1, now, true, None),                      // failed
            at_work(12, 2, now - 31 * 60, false, None),           // stuck
            at_work(13, 3, now - 12 * 60, false, None),           // quiet, not stuck
            at_work(14, 4, now, false, Some(now - 20 * 60)),      // late: 20 minutes past an hour given
            at_work(15, 5, now, false, Some(now - 6 * 60)),       // past, but within a fifth of the hour
            at_work(16, 6, now, false, Some(now + 600)),          // on time
        ];
        for id in [4, 5] {
            m.since.insert(id, now - 80 * 60);
        }
        let r = |id| risk(&m, m.tickets.iter().find(|t| t.id == id).unwrap());
        assert_eq!(r(1), Some(Risk::Failed));
        assert_eq!(r(2), Some(Risk::Stuck(31 * 60)));
        assert_eq!(r(3), None, "ten minutes' quiet is a member thinking");
        assert_eq!(r(4), Some(Risk::Late(20 * 60)));
        assert_eq!(r(5), None, "a little over, on work given an hour");
        assert_eq!(r(6), None);
        let p = progress(&m, 0);
        assert_eq!(p.risks.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [1, 2, 4], "the worst first");
        assert_eq!(p.working, [(Some("web".to_owned()), vec![5, 6, 3])], "the rest, the soonest expected first, the unknown last");
    }

    #[test]
    fn the_step_is_said_in_a_few_words_a_file_by_its_name() {
        assert_eq!(step_words(Some("비교표 반응형"), Some("/a/b.tsx")).as_deref(), Some("비교표 반응형"), "the member's own words first");
        assert_eq!(step_words(None, Some("/var/folders/x/equipe-fake/web/src/gallery.tsx")).as_deref(), Some("gallery.tsx"));
        assert_eq!(step_words(Some("  "), Some("cargo test -p api")).as_deref(), Some("cargo test -p api"), "a command keeps its words");
        assert_eq!(step_words(None, None), None);
    }

    #[test]
    fn progress_lists_what_finished_since_the_person_last_looked() {
        let mut m = model(vec![ticket(1, "done", "/web", &[]), ticket(2, "done", "/web", &[]), ticket(3, "done", "/api", &[]), ticket(4, "in_progress", "/api", &[]), ticket(5, "cancelled", "/web", &[])], &["/web", "/api"]);
        m.unix = 10_000;
        for (id, at) in [(1, 9_000), (2, 5_000), (3, 9_500), (5, 9_900)] {
            m.since.insert(id, at);
        }
        let p = progress(&m, 8_000);
        assert_eq!(p.done, [3, 1], "since then, the latest first; never what was cancelled");
        assert_eq!(p.working, [(Some("api".to_owned()), vec![4])]);
        assert_eq!(progress(&m, 0).done, [3, 1, 2]);
    }

    #[test]
    fn a_projects_conversations_put_away_are_its_ended_ones() {
        let mut m = Model::new("acme");
        let away = |session, project: Option<&str>| equipe_core::protocol::PutAway { session, project: project.map(str::to_owned), title: None, at: 0, auto: false };
        m.put_away = vec![away(9, Some("web")), away(8, None), away(7, Some("app")), away(6, Some("web"))];
        assert_eq!(project_put_away(&m, "web").iter().map(|c| c.session).collect::<Vec<_>>(), [9, 6], "its own, the latest first");
        assert!(project_put_away(&m, "api").is_empty());
    }

    #[test]
    fn a_projects_conversations_split_by_whose_turn_it_is() {
        let mut m = model(vec![], &["/web", "/api"]);
        let lane = |session, project: Option<&str>, presence, active| crate::state::Lane {
            session,
            of: 1,
            project: project.map(str::to_owned),
            presence,
            verb: crate::state::Verb::Thinking,
            kept: true,
            title: None,
            active,
            pinned: false,
            pinned_at: 0,
        };
        use crate::state::Presence;
        m.lanes = vec![lane(10, Some("web"), Presence::Ready, 5), lane(11, Some("web"), Presence::Working, 9), lane(12, Some("web"), Presence::Ready, 7), lane(13, Some("api"), Presence::Ready, 8), lane(14, None, Presence::Ready, 9)];
        let (yours, answering) = project_talks(&m, "web");
        assert_eq!(yours.iter().map(|l| l.session).collect::<Vec<_>>(), [12, 10], "the PM answered: the person's turn, latest first");
        assert_eq!(answering.iter().map(|l| l.session).collect::<Vec<_>>(), [11]);
    }

    #[test]
    fn saved_views_list_with_their_words_and_grouping() {
        let mut m = model(vec![ticket(1, "todo", "/p", &[2]), ticket(2, "in_progress", "/p", &[]), ticket(3, "todo", "/p", &[])], &["/p"]);
        m.unix = 1000;
        let views = builtin_views();
        let view = View { menu: Menu::View(0), ..Default::default() };
        assert_eq!(ids(&rows(&m, &view, &views)), vec![1], "막힌 일");
        assert_eq!(effective(&view, &views).1, GroupBy::Deps);
        assert_eq!(GroupBy::parse("member"), GroupBy::Member);
    }

    fn doc(kind: DocKind, project: Option<&str>, date: &str, title: &str, status: &str) -> ProjectDoc {
        ProjectDoc { kind, project: project.map(str::to_owned), path: format!("/r/{}/{date}-{title}.md", kind.dir()), title: title.into(), date: date.into(), status: status.into(), ticket: None, mode: None, tickets: Vec::new() }
    }

    #[test]
    fn a_projects_briefs_and_plans_list_newest_first_a_brief_before_its_plan() {
        let docs = [
            doc(DocKind::Plan, Some("web"), "2026-11-04", "checkout", "in_review"),
            doc(DocKind::Brief, Some("web"), "2026-11-01", "search", "dropped"),
            doc(DocKind::Brief, Some("web"), "2026-11-04", "checkout", "settled"),
            doc(DocKind::Brief, Some("api"), "2026-11-09", "rate-limits", "draft"),
            doc(DocKind::Brief, None, "2026-11-10", "taxes", "draft"),
        ];
        let listed: Vec<(DocKind, &str)> = project_docs(&docs, "web").iter().map(|d| (d.kind, d.title.as_str())).collect();
        assert_eq!(listed, [(DocKind::Brief, "checkout"), (DocKind::Plan, "checkout"), (DocKind::Brief, "search")]);
        assert!(project_docs(&docs, "shop").is_empty());
    }

    #[test]
    fn a_docs_status_reads_in_the_persons_words_and_an_unknown_one_as_written() {
        assert_eq!(doc_status("draft"), ("초안".into(), DocTone::Draft));
        assert_eq!(doc_status("in_review"), ("검토 중".into(), DocTone::Review));
        assert_eq!(doc_status("In review"), ("검토 중".into(), DocTone::Review));
        assert_eq!(doc_status("settled"), ("확정".into(), DocTone::Settled));
        assert_eq!(doc_status("dropped"), ("접음".into(), DocTone::Dropped));
        assert_eq!(doc_status(""), ("초안".into(), DocTone::Draft));
        assert_eq!(doc_status("parked"), ("parked".into(), DocTone::Draft));
        assert_eq!((doc_kind(DocKind::Brief), doc_kind(DocKind::Plan)), ("브리프", "계획"));
    }

    #[test]
    fn office_hours_are_asked_for_in_the_persons_words_about_the_project() {
        let ask = office_hours_ask("web");
        assert!(ask.contains("web") && ask.contains("오피스 아워") && ask.contains("브리프"), "{ask}");
    }

    #[test]
    fn a_started_idea_held_for_office_hours_says_so() {
        assert_eq!(idea_start_toast(7, true), "아이디어 T-7 시작 → PM이 먼저 오피스 아워");
        assert_eq!(idea_start_toast(7, false), "아이디어 T-7 시작 → 할 일");
    }

    /// A squad like the person's: a sign-in that blocks five, a production
    /// migration that blocks four and holds every deploy, design picks that
    /// block one each, a sign-off and an approval that block nothing.
    fn crowded() -> Model {
        let waiting = |id: u32| {
            let mut t = ticket(id, "waiting", "/p", &[]);
            t.note = Some("Waiting on you:\n- [ ] your part".into());
            t
        };
        let mut tickets = vec![waiting(1), waiting(2), waiting(3), waiting(4), waiting(5)];
        tickets.extend((10..15).map(|id| ticket(id, "todo", "/p", &[1])));
        tickets.extend((20..23).map(|id| ticket(id, "todo", "/p", &[2])));
        let mut deploy = ticket(23, "todo", "/p", &[2]);
        deploy.title = "Deploy the API servers".into();
        tickets.push(deploy);
        tickets.push(ticket(30, "todo", "/p", &[3]));
        let mut high = ticket(31, "todo", "/p", &[4]);
        high.priority = Priority::High;
        tickets.push(high);
        tickets.push(ticket(6, "in_progress", "/p", &[]));
        let mut m = model(tickets, &["/p"]);
        m.unix = 2_000_000_000;
        for (id, hours) in [(1, 3), (2, 5), (3, 8), (4, 2), (5, 70)] {
            m.since.insert(id, m.unix - hours * 3600);
        }
        let ask: Approval = serde_json::from_value(serde_json::json!({"id": 9, "session": 2, "member": "backend", "ticket": 6, "tool": "Bash", "action": "git push", "reason": null})).unwrap();
        m.approvals.push(ask);
        m
    }

    #[test]
    fn needs_you_by_importance_puts_what_blocks_most_first_and_the_rest_after() {
        let m = crowded();
        let rows = inbox_ranked(&m, &Filter::default());
        assert_eq!(headings(&rows), vec!["가장 많이 막는 것", "나머지"]);
        // Migration (4 blocked + a deploy held), the sign-in (5), the high-priority pick, the plain pick —
        // then the approval that parks a member, and the sign-off that blocks nothing.
        assert_eq!(items(&rows), vec![Need::Ticket(2), Need::Ticket(1), Need::Ticket(4), Need::Ticket(3), Need::Permission(9), Need::Ticket(5)]);
        let top = rows.iter().position(|r| matches!(r, Row::Heading { label, .. } if label == "나머지")).unwrap();
        assert_eq!(items(&rows[..top]).len(), 4, "only what blocks another ticket is in the top part");
        // The by-kind list is still there, as it was.
        assert_eq!(headings(&inbox(&m, &Filter::default())), vec!["허락 요청", "내 차례"]);
        // The person's choice picks which one the screen lists.
        let view = |by_kind| View { menu: Menu::Inbox, by_kind, ..Default::default() };
        assert_eq!(headings(&super::rows(&m, &view(false), &[])), vec!["가장 많이 막는 것", "나머지"]);
        assert_eq!(headings(&super::rows(&m, &view(true), &[])), vec!["허락 요청", "내 차례"]);
    }

    #[test]
    fn each_item_says_what_it_holds_up_in_a_badge_and_a_parked_member_outranks_a_sign_off() {
        let m = crowded();
        let ranked = m.needs_ranked();
        let impact = |need: Need| ranked.iter().find(|r| r.need == need).unwrap().impact.clone();
        assert_eq!(impact_words(&impact(Need::Ticket(1))), "5개 막음");
        assert_eq!(impact_words(&impact(Need::Ticket(2))), "4개 막음 · 배포 막음");
        assert_eq!(impact_words(&impact(Need::Ticket(4))), "1개 막음 · 높음");
        assert_eq!(impact_words(&impact(Need::Ticket(5))), "", "a sign-off that blocks nothing says nothing");
        assert_eq!(impact_words(&impact(Need::Permission(9))), "");
        let order: Vec<Need> = ranked.into_iter().map(|r| r.need).collect();
        assert!(order.iter().position(|n| *n == Need::Permission(9)) < order.iter().position(|n| *n == Need::Ticket(5)), "{order:?}");
    }

    #[test]
    fn equal_waits_go_to_the_one_waiting_longest() {
        let waiting = |id: u32| {
            let mut t = ticket(id, "waiting", "/p", &[]);
            t.note = Some("Waiting on you:\n- [ ] a look".into());
            t
        };
        let mut m = model(vec![waiting(1), waiting(2), waiting(3)], &["/p"]);
        m.unix = 2_000_000_000;
        m.since.insert(1, m.unix - 3600);
        m.since.insert(2, m.unix - 9 * 3600);
        m.since.insert(3, m.unix - 5 * 3600);
        assert_eq!(ids(&inbox_ranked(&m, &Filter::default())), vec![2, 3, 1]);
    }

    #[test]
    fn the_sidebars_count_turns_to_attention_only_when_urgent_or_high_work_is_held() {
        let mut m = crowded();
        assert!(m.needs_pressing(), "ticket 31 is high and waits on 4");
        for t in m.tickets.iter_mut().filter(|t| t.id == 31) {
            t.priority = Priority::Normal;
        }
        assert!(!m.needs_pressing());
        for t in m.tickets.iter_mut().filter(|t| t.id == 5) {
            t.priority = Priority::Urgent;
        }
        assert!(m.needs_pressing(), "an urgent ticket waiting on the person is itself pressing");
    }

    #[test]
    fn with_nothing_holding_work_up_needs_you_is_one_plain_list_and_search_words_narrow_it() {
        let mut waiting = ticket(1, "waiting", "/p", &[]);
        waiting.note = Some("Waiting on you:\n- [ ] a look".into());
        let m = model(vec![waiting, ticket(2, "review", "/p", &[])], &["/p"]);
        let rows = inbox_ranked(&m, &Filter::default());
        assert_eq!(headings(&rows), vec!["내 차례"]);
        assert_eq!(ids(&rows).len(), 2);
        assert_eq!(ids(&inbox_ranked(&m, &Filter::parse("status:review"))), vec![2]);
        assert!(inbox_ranked(&model(Vec::new(), &["/p"]), &Filter::default()).is_empty());
    }
}
