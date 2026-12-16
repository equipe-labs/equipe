//! What equipe puts in front of a message to a member — where each project
//! stands, what waits on the person, its open cards, the person's requests,
//! the stops in force — said once per conversation, and after that only what
//! changed.
//!
//! Every block a message carries stays in the conversation, and every later
//! model call reads the whole conversation again. A PM woken every half hour
//! with the same 12k characters of overview, waiting list and cards in front
//! of each message filled its 200k window in a handful of turns. So each
//! block is remembered per conversation ([`Told`]): the same block again is
//! left out (or, where the count is what matters, reduced to a line saying it
//! still stands), a changed one is sent as its changed lines and those that no
//! longer hold, and one that is gone is said to be gone. A fresh conversation
//! — a new engine session, a compaction, a daemon restart — hears every block
//! whole again.
//!
//! [`compose`] is pure: blocks and memory in, the prompt and what each block
//! weighed out, so the rules are tested without an engine. What each block
//! weighed is kept per PM turn (`equipe usage --pm-context`).

use std::collections::HashMap;

use equipe_protocol::{Ticket, TicketStatus};

/// The longest a line that no longer holds is quoted.
const GONE_QUOTE: usize = 100;
/// The most lines that no longer hold that are quoted; the rest are counted.
const GONE_SHOWN: usize = 10;

/// One block in front of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// What it is, as it is remembered and measured: `overview`, `waiting`, …
    pub key: &'static str,
    /// Its text: its first line says what it is, each further line one item.
    /// `None`: nothing to say now (no cards open, nothing waits).
    pub body: Option<String>,
    /// Said again every time, never remembered: a line that frames the
    /// message (which project it is about, that it is read on a phone).
    pub every_time: bool,
    /// The line sent in its place when it is as last said — where what it
    /// counts matters at every turn (how many things wait on the person).
    /// `None`: left out then.
    pub still: Option<String>,
    /// What is said when it was said before and now has nothing — none of
    /// it holds any more. `None`: nothing (absent doesn't mean empty).
    pub gone: Option<&'static str>,
}

impl Part {
    /// A block remembered per conversation.
    pub fn told(key: &'static str, body: Option<String>) -> Self {
        Part { key, body, every_time: false, still: None, gone: None }
    }

    /// A framing line said with every message.
    pub fn every_time(key: &'static str, body: String) -> Self {
        Part { key, body: Some(body), every_time: true, still: None, gone: None }
    }

    pub fn still(mut self, line: impl Into<String>) -> Self {
        self.still = Some(line.into());
        self
    }

    pub fn gone(mut self, line: &'static str) -> Self {
        self.gone = Some(line);
        self
    }
}

/// What one block weighed in a turn: in full, and as sent (characters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measure {
    pub key: &'static str,
    pub full: usize,
    pub sent: usize,
}

/// What a conversation has been told of each block, as last sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Told {
    /// The engine session it was told in; `None` before the first turn of a
    /// fresh one names it (or on an engine that names none).
    conversation: Option<String>,
    parts: HashMap<&'static str, Vec<String>>,
}

impl Told {
    /// As a turn begins in the conversation `handle` names: `fresh` when it
    /// starts with nothing of before in it (no engine session to resume, no
    /// history carried), and every block is said whole again. A conversation
    /// told before under another name — a thread switched — is not this one.
    pub fn begin(&mut self, handle: Option<&str>, fresh: bool) {
        if fresh {
            self.forget();
            return;
        }
        match (&self.conversation, handle) {
            // Its first turn named it: what was told, was told there.
            (None, Some(h)) => self.conversation = Some(h.to_owned()),
            (Some(was), Some(h)) if was != h => {
                self.parts.clear();
                self.conversation = Some(h.to_owned());
            }
            _ => {}
        }
    }

    /// Nothing of before stands: compacted, or started over.
    pub fn forget(&mut self) {
        self.parts.clear();
        self.conversation = None;
    }
}

/// The text of `parts` in front of `body`, each block whole: for a prompt
/// that waits to be sent (its conversation may have moved on by then).
pub fn full(parts: &[Part], body: &str) -> String {
    let mut out: Vec<String> = parts.iter().filter_map(|p| p.body.as_deref().map(bracket)).collect();
    out.push(body.to_owned());
    out.retain(|s| !s.is_empty());
    out.join("\n\n")
}

/// The prompt: `parts` in front of `body`, each as `told` makes it — whole
/// the first time in a conversation, then only what changed — and what each
/// weighed. `told` is brought up to what this prompt says.
pub fn compose(told: &mut Told, parts: &[Part], body: &str) -> (String, Vec<Measure>) {
    let mut out: Vec<String> = Vec::new();
    let mut measures = Vec::new();
    for part in parts {
        let full_text = part.body.as_deref().map(bracket).unwrap_or_default();
        let sent = match (&part.body, part.every_time) {
            (Some(_), true) => Some(full_text.clone()),
            (Some(body), false) => {
                let lines: Vec<String> = body.lines().map(str::to_owned).collect();
                let said = match told.parts.get(part.key) {
                    None => Some(full_text.clone()),
                    Some(before) if *before == lines => part.still.as_deref().map(bracket),
                    Some(before) => Some(changes(before, &lines).filter(|d| d.len() < full_text.len()).unwrap_or_else(|| full_text.clone())),
                };
                told.parts.insert(part.key, lines);
                said
            }
            (None, _) => match told.parts.remove(part.key) {
                Some(_) => part.gone.map(bracket),
                None => None,
            },
        };
        measures.push(Measure { key: part.key, full: full_text.len(), sent: sent.as_ref().map_or(0, String::len) });
        if let Some(text) = sent.filter(|s| !s.is_empty()) {
            out.push(text);
        }
    }
    if !body.is_empty() {
        out.push(body.to_owned());
    }
    (out.join("\n\n"), measures)
}

/// `[equipe: …]` around a block's text, unless it carries its own brackets.
fn bracket(text: &str) -> String {
    if text.starts_with('[') { text.to_owned() } else { format!("[equipe: {text}]") }
}

/// A block's text without the `[equipe: …]` around it, for one built with it.
pub fn inner(text: &str) -> String {
    let text = text.trim();
    let text = text.strip_prefix("[equipe: ").unwrap_or(text);
    text.strip_suffix(']').unwrap_or(text).to_owned()
}

/// What changed from `before` to `now`: the first line (what the block is)
/// when anything did, the lines new or changed, and those that no longer
/// hold. `None` when nothing did.
fn changes(before: &[String], now: &[String]) -> Option<String> {
    let head = now.first().cloned().unwrap_or_default();
    let new: Vec<&String> = now.iter().skip(1).filter(|l| !l.trim().is_empty() && !before.contains(l)).collect();
    let gone: Vec<&String> = before.iter().skip(1).filter(|l| !l.trim().is_empty() && !now.contains(l)).collect();
    if new.is_empty() && gone.is_empty() && before.first() == now.first() {
        return None;
    }
    let mut out = format!("[equipe: what changed since you were told this earlier in this conversation — {head}");
    for line in &new {
        out.push('\n');
        out.push_str(line);
    }
    if !gone.is_empty() {
        let quoted: Vec<String> = gone.iter().take(GONE_SHOWN).map(|l| clip(l.trim().trim_start_matches("- "), GONE_QUOTE)).collect();
        out.push_str(&format!("\nNo longer so: {}", quoted.join(" | ")));
        if gone.len() > GONE_SHOWN {
            out.push_str(&format!(" (and {} more)", gone.len() - GONE_SHOWN));
        }
    }
    out.push_str("\nThe rest stands as told.]");
    Some(out)
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_owned() } else { format!("{}…", text.chars().take(max).collect::<String>()) }
}

/// The total characters `measures` sent.
pub fn sent(measures: &[Measure]) -> usize {
    measures.iter().map(|m| m.sent).sum()
}

/// How a message to the PM sent looking at the whole squad opens, every
/// time: what it is about (the conversation reads it back) and what to answer
/// for; where each project stands follows as a block of its own.
pub const WHOLE_SQUAD_FRAMING: &str = "[equipe: the person is looking at the whole squad — you oversee every project. Answer for the whole: priorities, \
what waits on the person, what goes next across projects. Work for one project goes to it as tickets for its owners, with that \
project — and you say where it went.]";

/// How equipe's own note to the PM opens when it is about several projects:
/// the screens put it, and the PM's answer, in the team chat
/// (`[equipe: team chat` is the mark they file by). Without it the first
/// project note or piece of work in it chose a project's chat, and a
/// round-up of three products showed in one product's chat (Team Aman,
/// 2026-11-28).
pub const TEAM_CHAT_NOTE: &str = "[equipe: team chat. This note is about several projects, so your answer shows in the team chat, not in \
one project's: answer for the whole team and say which project each part is about.]";

/// How equipe's note names the project of a line of its own: `(project shop)`.
pub fn project_tag(app: &str) -> String {
    format!("(project {app})")
}

/// The projects `text` names: those of the pieces of work it names
/// (`ticket_project` says whose each is) and those it tags with
/// [`project_tag`] or a screen's `[equipe: project <app>.` note.
pub fn projects_named(text: &str, ticket_project: impl Fn(equipe_protocol::TicketId) -> Option<String>) -> std::collections::BTreeSet<String> {
    let mut out: std::collections::BTreeSet<String> = crate::requests::mentioned(text).into_iter().filter_map(ticket_project).collect();
    for mark in ["(project ", "[equipe: project "] {
        let mut rest = text;
        while let Some(at) = rest.find(mark) {
            rest = &rest[at + mark.len()..];
            let name: String = rest.chars().take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-').collect();
            if let Some(app) = crate::requests::app_name(&name) {
                out.insert(app);
            }
        }
    }
    out
}

/// The one project `text` is about ([`projects_named`]): `None` when it
/// names none, or several.
pub fn one_project(text: &str, ticket_project: impl Fn(equipe_protocol::TicketId) -> Option<String>) -> Option<String> {
    let named = projects_named(text, ticket_project);
    if named.len() == 1 { named.into_iter().next() } else { None }
}

/// `text`, equipe's own note to the PM of a squad with `projects` projects,
/// with [`TEAM_CHAT_NOTE`] in front when it is about two of them or more.
pub fn for_its_chat(text: String, projects: usize, ticket_project: impl Fn(equipe_protocol::TicketId) -> Option<String>) -> String {
    if projects < 2 || text.contains("[equipe: team chat") || projects_named(&text, ticket_project).len() < 2 {
        return text;
    }
    format!("{TEAM_CHAT_NOTE}\n\n{text}")
}

/// The lead's held notes (`briefing`) split for a turn about project
/// `about`: the lines it reads now, and the lines kept for a later turn. A
/// line about another project's work only (every project it names, by its
/// pieces of work or its tag, is another) waits: read in this project's turn
/// it was reported in this project's chat (a customer's team, 2026-12-15: a
/// card's answer came back as a round-up of three products). A line that
/// names no project, or this one, is read now. A turn about the whole squad
/// (`None`) reads them all.
pub fn briefing_for(lines: Vec<String>, about: Option<&str>, ticket_project: impl Fn(equipe_protocol::TicketId) -> Option<String>) -> (Vec<String>, Vec<String>) {
    let Some(about) = about.filter(|a| !a.is_empty()) else { return (lines, Vec::new()) };
    lines.into_iter().partition(|line| {
        let named = projects_named(line, &ticket_project);
        named.is_empty() || named.contains(about)
    })
}

/// What a member said it expects (`e`), as its part of a project's line in
/// the PM's overview says it at `now`: `, done in ~12m by its word, the site
/// live in ~30m`.
/// The time left is said by [`steady_left`]'s steps, so the line reads the
/// same turn after turn until the estimate moves a step.
pub fn expects(e: &equipe_protocol::Estimate, now: u64) -> String {
    let left = |at: u64| steady_left(at.saturating_sub(now));
    let mut out = String::new();
    if let Some(at) = e.done_at {
        let whose = if e.guessed { "as such work usually takes" } else { "by its word" };
        out.push_str(&format!(", done in {} {whose}", left(at)));
    }
    if let Some(at) = e.live_at {
        out.push_str(&format!(", {} live in {}", e.live_what.as_deref().unwrap_or("what it ships"), left(at)));
    }
    out
}

// A block said again each turn is compared line by line with what was told
// ([`compose`]): a clock or an amount in it that moves by the minute or the
// cent sends it as changed every turn over a board where nothing happened.
// Said by the steps below, a line changes only when what it says moves a step.

/// Time left (`secs`), as a block said each turn says it: `~5m`, `~10m`,
/// `~15m`, then by quarter hours to `~45m`, `~1h`, then to the nearest hour.
/// Rounded up below the hour, so nothing reads as nearer than it is; `~0m`
/// once it is due.
pub fn steady_left(secs: u64) -> String {
    match secs.div_ceil(60) {
        0 => "~0m".to_owned(),
        m @ 1..=15 => format!("~{}m", m.div_ceil(5) * 5),
        m @ 16..=45 => format!("~{}m", m.div_ceil(15) * 15),
        46..=90 => "~1h".to_owned(),
        m => format!("~{}h", (m + 30) / 60),
    }
}

/// How long something has gone on (`secs`), as a block said each turn says
/// it: `under 15m`, then by quarter hours (`15m`, `30m`, `45m`), whole hours
/// (`2h`) and whole days (`3d`) — each the step it has reached.
pub fn steady_age(secs: u64) -> String {
    match secs {
        s if s >= 86_400 => format!("{}d", s / 86_400),
        s if s >= 3_600 => format!("{}h", s / 3_600),
        s if s >= 15 * 60 => format!("{}m", s / (15 * 60) * 15),
        _ => "under 15m".to_owned(),
    }
}

/// An amount still growing (`usd`), as a block said each turn says it: the
/// step of $1, $2, $5, $10, $20, $50, … it has passed (`over $2`), or
/// `under $1`.
pub fn steady_usd(usd: f64) -> String {
    if usd < 1.0 {
        return "under $1".to_owned();
    }
    let decade = 10_f64.powi(usd.log10().floor() as i32);
    let step = match usd / decade {
        k if k >= 5.0 => 5.0,
        k if k >= 2.0 => 2.0,
        _ => 1.0,
    } * decade;
    format!("over ${step:.0}")
}

/// The most tickets of a kind a project's line in the PM's overview names.
pub const OVERVIEW_NAMED: usize = 5;
/// The longest a ticket's title is quoted there.
const OVERVIEW_TITLE: usize = 50;

/// What a project's line in the PM's overview says of its tickets, and the
/// lines under it: those in
/// review and those waiting on the person — a few named, the rest counted —
/// and how many are to do or in progress. What each waiting one needs is in
/// the list of what waits on the person, and the board has every note: not
/// here again.
/// Whether a ticket of project `app` (its app name; `None`: not known) is
/// kept in a context about `about` (`None`: the whole squad) with the
/// projects `aside` (archived or deleted) left out. A ticket whose project
/// is not known is kept: nothing says it is another's.
pub fn keeps(app: Option<&str>, about: Option<&str>, aside: &std::collections::BTreeSet<String>) -> bool {
    match app.map(str::trim).filter(|a| !a.is_empty()) {
        None => true,
        Some(a) if aside.contains(a) => false,
        Some(a) => about.is_none_or(|p| p == a),
    }
}

/// Whether the project folder `path` (named `name`) is set aside: named
/// like a project in `aside`, or every ticket filed under it is of one.
pub fn project_aside(name: &str, path: &std::path::Path, tickets: &[Ticket], aside: &std::collections::BTreeSet<String>) -> bool {
    if aside.is_empty() {
        return false;
    }
    if aside.contains(name) {
        return true;
    }
    let mine: Vec<&Ticket> = tickets.iter().filter(|t| t.project.as_deref() == Some(path)).collect();
    !mine.is_empty() && mine.iter().all(|t| t.app.as_deref().is_some_and(|a| aside.contains(a)))
}

pub fn project_tickets(here: &[&Ticket]) -> String {
    let named = |status: TicketStatus| -> Option<String> {
        let of: Vec<&&Ticket> = here.iter().filter(|t| t.status == status).collect();
        if of.is_empty() {
            return None;
        }
        let mut names: Vec<String> = of.iter().take(OVERVIEW_NAMED).map(|t| format!("T-{} ({})", t.id, clip(t.title.trim(), OVERVIEW_TITLE))).collect();
        if of.len() > OVERVIEW_NAMED {
            names.push(format!("and {} more", of.len() - OVERVIEW_NAMED));
        }
        Some(names.join(", "))
    };
    let mut out = String::new();
    let open = here.iter().filter(|t| matches!(t.status, TicketStatus::Todo | TicketStatus::InProgress)).count();
    if open > 0 {
        out.push_str(&format!("; {open} to do or in progress"));
    }
    // Each list on a line of its own under the project's: one that changes is said again alone.
    if let Some(review) = named(TicketStatus::Review) {
        out.push_str(&format!("\n  waiting for the person's review: {review}"));
    }
    if let Some(waiting) = named(TicketStatus::Waiting) {
        out.push_str(&format!("\n  waiting on the person: {waiting}"));
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_project_turn_reads_its_own_held_notes_and_keeps_the_others_for_later() {
        let app = |id: equipe_protocol::TicketId| match id {
            279 => Some("kick-club".to_owned()),
            280 => Some("bloom-market".to_owned()),
            283 => Some("meet-planner".to_owned()),
            _ => None,
        };
        let lines = vec![
            "qa found something to fix in T-279 and sent it back".to_owned(),
            "designer passed the screens of T-280".to_owned(),
            "T-283 is live".to_owned(),
            "Kept for your next message, no turn of its own: 2 things wait on the person".to_owned(),
            "T-279 and T-283 both changed".to_owned(),
            "the site alert (project kick-club) cleared".to_owned(),
        ];
        let (now, later) = super::briefing_for(lines.clone(), Some("meet-planner"), app);
        assert_eq!(now, vec![lines[2].clone(), lines[3].clone(), lines[4].clone()]);
        assert_eq!(later, vec![lines[0].clone(), lines[1].clone(), lines[5].clone()]);
        let (all, none) = super::briefing_for(lines.clone(), None, app);
        assert_eq!((all, none.len()), (lines, 0), "a turn about the whole squad reads every note");
    }

    use super::*;

    /// A hosted team, 2026-12-11: the self-watch's note that a ticket of one
    /// product didn't start named no project, so it and the PM's turn went to
    /// the team chat. A note about one project's work is that project's.
    #[test]
    fn a_note_about_one_projects_work_is_about_that_project() {
        let app = |id: equipe_protocol::TicketId| match id {
            88 => Some("pricing-app".to_owned()),
            12 => Some("corner-cafe".to_owned()),
            _ => None,
        };
        let idle = "[equipe self-watch] Nothing has run for 1h while 1 tickets wait to be done. 1 are ready but didn't start (T-88 \"Pricing research\" (project pricing-app)): check their owners and the engines.";
        assert_eq!(one_project(idle, app).as_deref(), Some("pricing-app"));
        assert_eq!(one_project("T-88 and T-12 wait", app), None, "two projects: the team chat");
        assert_eq!(one_project("Nothing has run for 1h.", app), None);
        assert_eq!(one_project("T-5 waits", app), None, "a ticket of no known project");
    }

    /// A customer's team, 2026-12-11: a message in one project's chat was read
    /// as about the whole squad, and the PM's answer there reported an archived
    /// project. A project's chat keeps its own work only; a
    /// project set aside is nowhere.
    #[test]
    fn a_chat_about_one_project_keeps_its_work_and_a_project_set_aside_is_left_out() {
        let aside: std::collections::BTreeSet<String> = ["lotus-yoga".to_owned()].into();
        let none = std::collections::BTreeSet::new();
        assert!(keeps(Some("corner-cafe"), Some("corner-cafe"), &aside));
        assert!(!keeps(Some("trail-maps"), Some("corner-cafe"), &aside), "another project's work is not this chat's");
        assert!(!keeps(Some("lotus-yoga"), None, &aside), "set aside: not even in the team chat");
        assert!(!keeps(Some("lotus-yoga"), Some("lotus-yoga"), &aside));
        assert!(keeps(None, Some("corner-cafe"), &aside), "work of no known project stays");
        assert!(keeps(Some("trail-maps"), None, &none), "the team chat sees every live project");
        let ticket = |id: u32, status: &str, project: &str, app: &str| -> Ticket {
            let mut t: Ticket = serde_json::from_value(serde_json::json!({ "id": id, "title": format!("Work {id}"), "body": "", "status": status, "depends_on": [], "created_by": "pm" })).unwrap();
            t.project = Some(std::path::PathBuf::from(project));
            t.app = Some(app.into());
            t
        };
        let t = ticket(80, "review", "/work/yoga", "lotus-yoga");
        let live = ticket(81, "todo", "/work/site", "corner-cafe");
        let all = vec![t, live];
        assert!(project_aside("yoga", std::path::Path::new("/work/yoga"), &all, &aside), "every ticket of the folder is set aside");
        assert!(!project_aside("site", std::path::Path::new("/work/site"), &all, &aside));
        assert!(project_aside("lotus-yoga", std::path::Path::new("/x"), &all, &aside));
        assert!(!project_aside("yoga", std::path::Path::new("/work/yoga"), &all, &none));
    }

    /// Team Aman, 2026-11-28: equipe's note to the PM quoted one request with
    /// the screen's hidden `[equipe: project when2meet-evolved-spec. …]` note
    /// and another about Golden Fingers, over work in three projects. The
    /// screens filed it by that note, and the PM's round-up of asap, Golden
    /// Fingers and Free Football showed in asap's chat.
    #[test]
    fn a_note_about_several_projects_goes_to_the_team_chat_and_one_about_one_stays_in_its_chat() {
        let words = "change the url to asap.page\n\n[equipe: project when2meet-evolved-spec. The person wrote this while looking at the project \"asap\" (app name when2meet-evolved-spec).]";
        let quoted = crate::requests::words_line(words);
        assert_eq!(quoted, "change the url to asap.page", "the screen's note is never quoted");
        let apps = |id: equipe_protocol::TicketId| match id {
            77 => Some("product".to_owned()),
            83 | 84 => Some("stupendous-halva-241cce-netlify-app".to_owned()),
            76 => Some("when2meet-evolved-spec".to_owned()),
            _ => None,
        };
        let note = format!(
            "- backend picked up T-83 (Main is red).\n- frontend picked up T-84.\n\n[Uncovered requests] No ticket serves these:\n- R-40 — asked of pm at 18:05 {}: “{quoted}”\n- R-41 — asked of pm at 18:06: “Repurpose all of this and call it Golden Fingers Academy”",
            project_tag("when2meet-evolved-spec")
        );
        let sent = for_its_chat(note.clone(), 3, apps);
        assert!(sent.starts_with("[equipe: team chat"), "{sent}");
        assert!(!sent.contains("[equipe: project "), "no project note left to file it by: {sent}");
        assert_eq!(for_its_chat(sent.clone(), 3, apps), sent, "marked once");

        // One project's news stays in that project's chat.
        let one = "- frontend picked up T-84.\n- backend picked up T-83.".to_owned();
        assert_eq!(for_its_chat(one.clone(), 3, apps), one);
        let tagged = format!("- R-40 — asked of pm at 18:05 {}: “x”\n- frontend is on T-76.", project_tag("when2meet-evolved-spec"));
        assert_eq!(for_its_chat(tagged.clone(), 3, apps), tagged);
        // A team with one project has one chat.
        assert_eq!(for_its_chat(note.clone(), 1, apps), note);
    }

    fn waiting(n: usize) -> Part {
        let mut body = format!("Waiting on the person ({n} in all), the most blocking first:");
        for i in 0..n {
            body.push_str(&format!("\n- T-{i} a thing to do — waiting 2d"));
        }
        Part::told("waiting", Some(body)).still(format!("{n} things wait on the person — as listed earlier")).gone("Nothing waits on the person now.")
    }

    #[test]
    fn a_block_is_said_whole_once_then_left_out_or_counted_while_it_stands() {
        let mut told = Told::default();
        told.begin(None, true);
        let parts = [Part::every_time("scope", "[equipe: the person is looking at the whole squad]".into()), Part::told("overview", Some("Where each stands now:\n- site: no one on it".into())), waiting(3)];
        let (first, m1) = compose(&mut told, &parts, "hello");
        assert!(first.starts_with("[equipe: the person is looking at the whole squad]") && first.contains("- site: no one on it") && first.contains("T-2 a thing") && first.ends_with("hello"), "{first}");
        assert_eq!(m1.iter().map(|m| m.full).collect::<Vec<_>>(), m1.iter().map(|m| m.sent).collect::<Vec<_>>());
        told.begin(Some("sess-1"), false);
        let (second, m2) = compose(&mut told, &parts, "again");
        assert!(second.starts_with("[equipe: the person is looking at the whole squad]"), "the framing every time: {second}");
        assert!(!second.contains("site: no one") && !second.contains("T-2 a thing"), "{second}");
        assert!(second.contains("3 things wait on the person"), "the count still said: {second}");
        assert!(sent(&m2) < sent(&m1) / 2, "{m2:?}");
    }

    #[test]
    fn a_changed_block_sends_what_changed_and_what_no_longer_holds() {
        let mut told = Told::default();
        compose(&mut told, &[waiting(10)], "");
        let mut now = waiting(10);
        now.body = Some(now.body.unwrap().replace("- T-1 a thing to do — waiting 2d", "- T-9 a new thing — waiting 1m"));
        let (said, _) = compose(&mut told, &[now], "");
        assert!(said.contains("- T-9 a new thing") && said.contains("No longer so: T-1 a thing to do"), "{said}");
        assert!(!said.contains("T-0 a thing"), "what stands isn't said again: {said}");
        // Gone altogether: said once, then nothing.
        let empty = Part { body: None, ..waiting(0) };
        let (said, _) = compose(&mut told, std::slice::from_ref(&empty), "");
        assert_eq!(said, "[equipe: Nothing waits on the person now.]");
        assert_eq!(compose(&mut told, &[empty], "").0, "");
    }

    #[test]
    fn a_fresh_conversation_another_one_or_a_compaction_hears_everything_again() {
        let parts = [waiting(2)];
        let mut told = Told::default();
        told.begin(None, true);
        compose(&mut told, &parts, "");
        told.begin(Some("a"), false);
        assert!(compose(&mut told, &parts, "").0.contains("as listed earlier"));
        // Another conversation (a thread switched): whole.
        told.begin(Some("b"), false);
        assert!(compose(&mut told, &parts, "").0.contains("T-1 a thing"));
        // Started over: whole.
        told.begin(None, true);
        assert!(compose(&mut told, &parts, "").0.contains("T-1 a thing"));
        told.forget();
        assert!(compose(&mut told, &parts, "").0.contains("T-1 a thing"));
        // An engine that names no session and carries its history: the same conversation.
        let mut told = Told::default();
        compose(&mut told, &parts, "");
        told.begin(None, false);
        assert!(!compose(&mut told, &parts, "").0.contains("T-1 a thing"));
    }

    #[test]
    fn a_block_with_its_own_brackets_keeps_them_and_full_says_everything() {
        let parts = [Part::told("requests", Some(inner("[equipe: what the person asked:\n- R-1 a page]")))];
        assert_eq!(full(&parts, "hi"), "[equipe: what the person asked:\n- R-1 a page]\n\nhi");
        let mut told = Told::default();
        assert_eq!(compose(&mut told, &parts, "hi").0, full(&parts, "hi"));
    }

    /// A typical busy squad: three projects, each with handed-in work, tickets
    /// put down for the person with long checklists, and plenty to do; cards
    /// and requests open. What a PM turn carries in front of the message is
    /// pinned: the first turn of a conversation, one where nothing changed,
    /// and one where one thing did.
    #[test]
    fn what_a_pm_turn_carries_for_a_typical_squad_stays_within_its_bounds() {
        let ticket = |id: u32, status: &str, project: &str, note: Option<String>| -> Ticket {
            let mut t: Ticket = serde_json::from_value(serde_json::json!({ "id": id, "title": format!("Make the {project} checkout keep the cart across sessions ({id})"), "body": "", "status": status, "depends_on": [], "created_by": "pm" })).unwrap();
            t.project = Some(std::path::PathBuf::from(project));
            t.note = note;
            t.updated_at = Some(1_000 + u64::from(id));
            t
        };
        let ask = "Open the provider's dashboard, create a deploy token scoped to this one repository only, and paste it into the card equipe shows; then confirm the preview deploy went green.";
        let mut tickets = Vec::new();
        let projects = ["site", "app", "api"];
        for (p, project) in projects.iter().enumerate() {
            let base = (p as u32 + 1) * 100;
            for i in 0..6 {
                tickets.push(ticket(base + i, "review", project, None));
            }
            for i in 10..22 {
                let asks: Vec<String> = (0..3).map(|n| format!("{ask} ({n})")).collect();
                tickets.push(ticket(base + i, "waiting", project, Some(equipe_protocol::asks::waiting_note(&asks, Some("for the deploy")))));
            }
            for i in 30..60 {
                tickets.push(ticket(base + i, "todo", project, None));
            }
        }
        let overview = |tickets: &[Ticket]| -> String {
            projects.iter().map(|p| {
                let here: Vec<&Ticket> = tickets.iter().filter(|t| t.project.as_deref() == Some(std::path::Path::new(p))).collect();
                format!("- {p}: no one on it now{}", project_tickets(&here))
            }).collect::<Vec<_>>().join("\n")
        };
        let now = 100_000;
        let parts = |tickets: &[Ticket]| -> Vec<Part> {
            let waiting = crate::importance::pm_note(&crate::importance::waiting_list(tickets, &[], true), crate::importance::PM_SHOWN, now);
            let cards = (0..6).map(|i| format!("#{i}: \"Which provider should the T-{i} preview deploy use, given the costs we discussed and the team's account?\"")).collect::<Vec<_>>().join("; ");
            let requests = (1..=4).map(|r| format!("- R-{r} \"Make checkout faster on phones\" — T-{r}01 in review, T-{r}10 waits on you")).collect::<Vec<_>>().join("\n");
            vec![
                Part::every_time("scope", WHOLE_SQUAD_FRAMING.into()),
                Part::told("overview", Some(format!("Where each project stands now:\n{}", overview(tickets)))).still("Where each project stands: as told earlier in this conversation, unchanged."),
                Part::told("cards", Some(format!("your decision cards still open for the person: {cards}. When their message settles one, withdraw it."))),
                Part::told("requests", Some(format!("what the person asked for in this conversation, and where each stands now:\n{requests}"))),
                Part::told("waiting", waiting.clone()).still(waiting.as_deref().map(|_| "36 things wait on the person — as listed earlier".to_owned()).unwrap_or_default()),
            ]
        };
        let mut told = Told::default();
        told.begin(None, true);
        let (_, first) = compose(&mut told, &parts(&tickets), "how is everything?");
        told.begin(Some("sess"), false);
        let (_, again) = compose(&mut told, &parts(&tickets), "and now?");
        // One waiting ticket done.
        let mut later = tickets.clone();
        if let Some(t) = later.iter_mut().find(|t| t.id == 110) {
            t.status = TicketStatus::Done;
        }
        let (_, changed) = compose(&mut told, &parts(&later), "and now?");
        // As every message carried it before: each block whole, each waiting ticket's needs in the overview.
        let needs_before: usize = tickets.iter().filter(|t| t.status == TicketStatus::Waiting).map(|t| t.note.as_deref().map_or(0, |n| crate::board::waiting_needs(n).join("; ").len() + t.title.len() + 40)).sum();
        let whole: usize = first.iter().map(|m| m.full).sum::<usize>() + needs_before;
        eprintln!("before, every turn: {whole} chars; now: first {} · unchanged {} · one change {}", sent(&first), sent(&again), sent(&changed));
        for m in first.iter().chain(&again).chain(&changed) {
            eprintln!("  {}: {} of {}", m.key, m.sent, m.full);
        }
        assert!(sent(&first) <= FIRST_TURN_MOST, "the first turn carries {} chars: {first:?}", sent(&first));
        assert!(sent(&again) <= UNCHANGED_TURN_MOST, "a turn where nothing changed carries {} chars: {again:?}", sent(&again));
        assert!(sent(&changed) <= CHANGED_TURN_MOST, "a turn where one thing changed carries {} chars: {changed:?}", sent(&changed));
        assert!(whole > 4 * sent(&first), "{whole}");
    }

    /// A PM woken every few minutes over a board where nothing happened. Its
    /// overview counted a member's estimate down by the minute, its list of
    /// what waits on the person counted each wait up by the minute, and the
    /// cost of a request under way moved by the cent: every turn sent each of
    /// those blocks as changed, and the conversation grew toward its refresh
    /// with nothing new in it.
    #[test]
    fn an_unchanged_board_tells_the_pm_nothing_new_as_the_minutes_and_cents_tick() {
        // Local noon, so the turns below share a day wherever the test runs: a request's clock says its day only past midnight.
        let start = {
            let base = 1_000_000;
            let tm = equipe_providers::platform::local_time(base).unwrap();
            base - u64::from(tm.hour * 3600 + tm.minute * 60 + tm.second) + 12 * 3600
        };
        let ticket = |id: u32, title: &str, status: &str| -> Ticket {
            serde_json::from_value(serde_json::json!({ "id": id, "title": title, "body": "", "status": status, "depends_on": [], "created_by": "pm" })).unwrap()
        };
        let tickets = vec![ticket(3, "Checkout keeps the cart", "in_progress"), ticket(7, "Sign in to the store console", "waiting")];
        let mut waiting_list = crate::importance::waiting_list(&tickets, &[], true);
        waiting_list[0].since = Some(start - 17 * 60);
        let estimate = equipe_protocol::Estimate { done_at: Some(start + 40 * 60), live_at: Some(start + 3 * 3600), live_what: Some("the site".into()), ..Default::default() };
        // An active sprint, its review 40 minutes off.
        let sprint = crate::sprint::Store {
            sprints: vec![equipe_protocol::sprint::Sprint {
                id: 3,
                goal: "More sign-ups".into(),
                done_when: "Short form live".into(),
                phase: equipe_protocol::sprint::Phase::Active,
                proposed_at: start - 86_400,
                started_at: Some(start - 86_400),
                ends_at: Some(start + 40 * 60),
                closed_at: None,
                items: vec![],
                tickets: vec![3, 7],
                experiments: vec![],
                budget_tokens: 12_000_000,
                spent_tokens: 4_000_000,
                set: 0,
                retro: None,
                facts: None,
            }],
            ..Default::default()
        };
        let per_dollar = 1_000_000.0 / crate::scope_gate::usd(1_000_000);
        let parts = |now: u64, usd: f64| -> Vec<Part> {
            let here: Vec<&Ticket> = tickets.iter().collect();
            let overview = format!("Where each project stands now:\n- site: frontend on T-3 (Checkout keeps the cart), at work{}{}", expects(&estimate, now), project_tickets(&here));
            let tokens = |usd: f64| (usd * per_dollar) as u64;
            // R-2 was closed by hand while its T-3 works on: its cost still grows by the cent.
            let settled = crate::requests::cost_settled(true, [Some(TicketStatus::InProgress)]);
            let costs = format!("{}; {}", crate::requests::cost_line(1, "Checkout", tokens(usd), false), crate::requests::cost_line(2, "Cart", tokens(usd / 2.0), settled));
            let asked = crate::requests::clock(start - 3600, now);
            let requests = format!("[equipe: what the person asked for in this conversation:\n- R-1 “Checkout” (T-3) · asked {asked}: T-3 in progress]\n[equipe: what the team's work on each request has cost: {costs}]");
            vec![
                Part::every_time("scope", WHOLE_SQUAD_FRAMING.into()),
                Part::told("overview", Some(overview)).still("Where each project stands: as told earlier in this conversation, unchanged."),
                Part::told("requests", Some(inner(&requests))),
                Part::told("waiting", crate::importance::pm_note(&waiting_list, crate::importance::PM_SHOWN, now)).still("1 thing waits on the person — as listed earlier"),
                Part::told("sprint", crate::sprint::context(&sprint, 0, now)),
            ]
        };
        let mut told = Told::default();
        told.begin(None, true);
        let (first, _) = compose(&mut told, &parts(start, 2.10), "wake");
        assert!(first.contains("done in ~") && first.contains("the site live in ~") && first.contains("waiting ") && first.contains("so far") && first.contains("S-3 (review in ~45m)"), "{first}");
        told.begin(Some("sess"), false);
        let unchanged = format!(
            "{WHOLE_SQUAD_FRAMING}\n\n[equipe: Where each project stands: as told earlier in this conversation, unchanged.]\n\n[equipe: 1 thing waits on the person — as listed earlier]\n\nwake"
        );
        for (minutes, usd) in [(1, 2.15), (2, 2.31), (4, 2.48), (6, 2.70), (9, 2.95)] {
            let (said, measures) = compose(&mut told, &parts(start + minutes * 60, usd), "wake");
            assert_eq!(said, unchanged, "{minutes}m on, ${usd} spent: nothing on the board changed, nothing is said as changed");
            assert_eq!(measures.iter().find(|m| m.key == "requests").map(|m| m.sent), Some(0));
            assert_eq!(measures.iter().find(|m| m.key == "sprint").map(|m| m.sent), Some(0), "{minutes}m on: the sprint's countdown moved no step");
        }
        // A wait gone on a step longer, an estimate a step nearer: news, said again.
        let (said, _) = compose(&mut told, &parts(start + 13 * 60, 2.95), "wake");
        assert!(said.contains("waiting 30m") && said.contains("done in ~30m") && said.contains("S-3 (review in ~30m)"), "{said}");
        assert!(!said.contains("so far"), "the cost moved by cents only: {said}");
    }

    #[test]
    fn times_and_amounts_told_each_turn_read_plainly_by_steps() {
        let left: Vec<String> = [0, 1, 4 * 60, 5 * 60 + 1, 15 * 60, 16 * 60, 40 * 60, 45 * 60, 46 * 60, 90 * 60, 91 * 60, 5 * 3600].map(steady_left).to_vec();
        assert_eq!(left, ["~0m", "~5m", "~5m", "~10m", "~15m", "~30m", "~45m", "~45m", "~1h", "~1h", "~2h", "~5h"]);
        let age: Vec<String> = [0, 14 * 60 + 59, 15 * 60, 44 * 60, 59 * 60, 3600, 3 * 3600 + 59 * 60, 3 * 86_400].map(steady_age).to_vec();
        assert_eq!(age, ["under 15m", "under 15m", "15m", "30m", "45m", "1h", "3h", "3d"]);
        let usd: Vec<String> = [0.0, 0.99, 1.0, 1.99, 2.0, 4.99, 5.0, 9.99, 10.0, 12.0, 49.0, 50.0, 100.0, 250.0].map(steady_usd).to_vec();
        assert_eq!(usd, ["under $1", "under $1", "over $1", "over $1", "over $2", "over $2", "over $5", "over $5", "over $10", "over $10", "over $20", "over $50", "over $100", "over $200"]);
        // Once a request is closed and its work is over its cost no longer moves: said as it was.
        let closed = crate::requests::cost_line(4, "Shop", 1_000_000, true);
        assert!(closed.starts_with("R-4 “Shop”: about $") && !closed.contains("so far"), "{closed}");
        use crate::requests::cost_settled;
        assert!(cost_settled(true, [Some(TicketStatus::Done), Some(TicketStatus::Cancelled), None]));
        assert!(!cost_settled(true, [Some(TicketStatus::Done), Some(TicketStatus::InProgress)]), "closed by hand, its work goes on");
        assert!(!cost_settled(true, [Some(TicketStatus::Waiting)]) && !cost_settled(false, [Some(TicketStatus::Done)]));
    }

    /// The most characters a typical squad's first PM turn carries in front of the message.
    const FIRST_TURN_MOST: usize = 7_000;
    /// … a turn after it where nothing changed: the framing and the counts.
    const UNCHANGED_TURN_MOST: usize = 600;
    /// … a turn where one waiting ticket was done.
    const CHANGED_TURN_MOST: usize = 2_500;
}
