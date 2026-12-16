//! One conversation per project for the lead (`docs/project-sessions.md`).
//!
//! Without it, a team's lead has one engine conversation for every project:
//! the screens file each line into a project's chat by the engine's marks, but
//! the model itself reads every project's history in every turn, so it can
//! always recall project B while it answers in project A. With it (a per-team
//! switch, off by default), the lead's desk keeps a separate engine
//! conversation per project and one for Home (the whole team), and everything
//! equipe puts in front of a project's conversation — its history, the blocks
//! in front of a message, its held notes, its memory, the folders it reads,
//! its tool results — is scoped to that project here, by the engine, whatever
//! the model asks for.
//!
//! This file holds the pure parts: the switch, the [`Scope`] that tells what is
//! another project's, the lines of the shared transcript a conversation may be
//! seeded from, and the hand-over note. The runtime wires them in.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use equipe_protocol::transcript::scope as marks;
use equipe_protocol::{Entry, Ticket, TicketId};

/// One team's switch, in the team machine's home folder; it wins over the environment.
pub const FILE: &str = ".equipe-project-sessions";
/// The fleet's switch, in the daemon's environment.
pub const ENV: &str = "EQUIPE_PROJECT_SESSIONS";
/// The journal's own switch for a squad (`equipe` on a machine with several squads, and tests); it wins over both.
pub const META: &str = "project_sessions";
/// The board tool a project's conversation hands another project's part over with.
pub const HAND_OVER: &str = "hand_over";
/// The argument equipe's board server pins a project conversation's calls to (`equipe mcp --project`). Never the
/// model's: the server writes it over whatever the call said, and the daemon takes it off before the tool runs.
pub const PINNED_ARG: &str = "__equipe_project";
/// The most lines of a project's own earlier conversation a fresh conversation about it opens with.
pub const SEED_LINES: usize = 24;
/// The longest one of those lines is quoted.
const SEED_CLIP: usize = 600;
/// The longest a hand-over note is kept.
pub const HAND_OVER_MAX: usize = 1200;

/// Whether the switch is on: the journal's word for the squad, else the team machine's file, else the environment.
/// Off unless one of them says on.
pub fn on(journal_said: Option<&str>) -> bool {
    if let Some(said) = journal_said.and_then(word) {
        return said;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let file = home.and_then(|h| std::fs::read_to_string(h.join(FILE)).ok());
    file.as_deref().and_then(word).or_else(|| std::env::var(ENV).ok().as_deref().and_then(word)).unwrap_or(false)
}

fn word(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// The project a ticket belongs to, as chats name it: its app, else its folder's name. `None`: the whole squad's.
pub fn ticket_project(t: &Ticket) -> Option<String> {
    t.app.clone().or_else(|| t.project.as_deref().map(crate::board::project_name))
}

/// One of the squad's projects as a scope is built from: its name (as the board and the chats say it), the app names
/// its work was filed under when they differ, and its folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub name: String,
    pub apps: Vec<String>,
    pub path: Option<PathBuf>,
}

impl Project {
    fn is(&self, key: &str) -> bool {
        self.name == key || self.apps.iter().any(|a| a == key)
    }

    fn keys(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str()).chain(self.apps.iter().map(String::as_str))
    }
}

/// The squad's projects, from their folders (`paths`, archived ones included) and the board: each folder with the app
/// names its work was filed under, then each app name the board has that no folder took.
pub fn projects_of(paths: &[PathBuf], tickets: &[Ticket]) -> Vec<Project> {
    let mut out: Vec<Project> = paths.iter().map(|p| Project { name: crate::board::project_name(p), apps: Vec::new(), path: Some(p.clone()) }).collect();
    for t in tickets {
        let Some(app) = t.app.as_deref().filter(|a| !a.is_empty()) else { continue };
        if out.iter().any(|p| p.is(app)) {
            continue;
        }
        match t.project.as_deref().and_then(|path| out.iter_mut().find(|p| p.path.as_deref() == Some(path))) {
            Some(p) => p.apps.push(app.to_owned()),
            None => out.push(Project { name: app.to_owned(), apps: Vec::new(), path: None }),
        }
    }
    out
}

/// What one project's conversation may see: its own project, and what of the others' it must never be shown — their
/// names, their pieces of work and their folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub project: String,
    /// The project's own folder, when it has one.
    pub path: Option<PathBuf>,
    /// The project's own pieces of work.
    pub own: BTreeSet<TicketId>,
    /// Every other project's pieces of work.
    pub foreign: BTreeSet<TicketId>,
    /// Every other project's names (name and app), lowercased, at least three characters.
    pub foreign_names: Vec<String>,
    /// Every other project's folder.
    pub foreign_paths: Vec<PathBuf>,
}

impl Scope {
    /// The scope of `project`'s conversation, among the squad's `projects` (archived and deleted ones included: they
    /// are another project's too) and its `tickets`.
    pub fn new(project: &str, projects: &[Project], tickets: &[Ticket]) -> Scope {
        let mine = projects.iter().find(|p| p.is(project));
        let own_keys: Vec<&str> = mine.map_or_else(|| vec![project], |p| p.keys().collect());
        let mut own = BTreeSet::new();
        let mut foreign = BTreeSet::new();
        for t in tickets {
            match ticket_project(t) {
                Some(p) if own_keys.contains(&p.as_str()) => {
                    own.insert(t.id);
                }
                // A ticket whose folder is this project's, filed under another app name: this project's.
                Some(_) if t.project.is_some() && t.project.as_deref() == mine.and_then(|m| m.path.as_deref()) => {
                    own.insert(t.id);
                }
                Some(_) => {
                    foreign.insert(t.id);
                }
                None => {}
            }
        }
        let mut foreign_names: Vec<String> = Vec::new();
        let mut foreign_paths = Vec::new();
        for p in projects.iter().filter(|p| !p.is(project)) {
            for n in p.keys() {
                let n = n.trim().to_lowercase();
                if n.chars().count() >= 3 && !GENERIC.contains(&n.as_str()) && !own_keys.iter().any(|k| k.to_lowercase() == n) && !foreign_names.contains(&n) {
                    foreign_names.push(n);
                }
            }
            if let Some(path) = &p.path
                && mine.and_then(|m| m.path.as_ref()) != Some(path)
            {
                foreign_paths.push(path.clone());
            }
        }
        Scope { project: project.to_owned(), path: mine.and_then(|m| m.path.clone()), own, foreign, foreign_names, foreign_paths }
    }

    /// Whether `text` says anything of another project's: one of its pieces of work (`T-12`), its name or app name as
    /// a word of its own, or a path in its folder.
    pub fn foreign_in(&self, text: &str) -> bool {
        if crate::requests::mentioned(text).iter().any(|t| self.foreign.contains(t)) {
            return true;
        }
        if self.foreign_paths.iter().any(|p| text.contains(&*p.to_string_lossy())) {
            return true;
        }
        let lower = text.to_lowercase();
        self.foreign_names.iter().any(|name| has_word(&lower, name))
    }

    /// `text` with every line that says something of another project's left out, and one line saying how many were.
    /// Nothing changes when nothing does.
    pub fn scrub(&self, text: &str) -> String {
        let mut out: Vec<&str> = Vec::new();
        let mut cut = 0;
        for line in text.lines() {
            if self.foreign_in(line) {
                cut += 1;
            } else {
                out.push(line);
            }
        }
        if cut == 0 {
            return text.to_owned();
        }
        let mut kept = out.join("\n");
        if !kept.trim().is_empty() {
            kept.push('\n');
        }
        kept.push_str(&left_out(cut));
        kept
    }

    /// `text` without the lines that say something of another project's, nothing said about them: for what equipe
    /// puts in front of a message, where a note that something was left out would only be noise.
    pub fn strip(&self, text: &str) -> String {
        text.lines().filter(|l| !self.foreign_in(l)).collect::<Vec<_>>().join("\n")
    }

    /// `lines` without those that say something of another project's.
    pub fn keep_lines(&self, lines: Vec<String>) -> Vec<String> {
        lines.into_iter().filter(|l| !self.foreign_in(l)).collect()
    }

    /// Whether a piece of work is another project's.
    pub fn is_foreign(&self, t: TicketId) -> bool {
        self.foreign.contains(&t)
    }

    /// Whether `name` (a project or app name an argument gives) names another project.
    pub fn names_another(&self, name: &str) -> bool {
        let n = name.trim().to_lowercase();
        !n.is_empty() && n != self.project.to_lowercase() && self.foreign_names.contains(&n)
    }

    /// Whether `path` is inside another project's folder.
    pub fn in_another(&self, path: &str) -> bool {
        self.foreign_paths.iter().any(|p| {
            let p = p.to_string_lossy();
            path == p || path.contains(&format!("{p}/"))
        })
    }
}

/// Project names that are everyday words: never matched as a name in text (their work and folders still are), or
/// every line saying "the app" or "the site" would be taken for theirs.
const GENERIC: [&str; 24] = [
    "app", "apps", "api", "web", "site", "website", "shop", "store", "blog", "home", "main", "test", "demo", "docs", "admin",
    "mobile", "landing", "project", "product", "new", "next", "team", "plan", "page",
];

/// The line a scrubbed text ends with.
pub fn left_out(n: usize) -> String {
    format!("({n} line{} about other projects left out: this conversation is about this project only.)", if n == 1 { "" } else { "s" })
}

/// Whether `word` (lowercase) is in `lower` as a word of its own: not part of a longer name (letters, digits, `-` and
/// `_` join a name).
fn has_word(lower: &str, word: &str) -> bool {
    let joins = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    let mut from = 0;
    while let Some(at) = lower[from..].find(word) {
        let start = from + at;
        let end = start + word.len();
        let before = lower[..start].chars().next_back();
        let after = lower[end..].chars().next();
        if !before.is_some_and(joins) && !after.is_some_and(joins) {
            return true;
        }
        from = start + lower[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// The lines of the lead's shared transcript that belong to the conversation about `about` (`None`: Home), by the
/// engine's marks. Lines before any mark are Home's.
pub fn entries_for(entries: &[Entry], about: Option<&str>) -> Vec<Entry> {
    let of = marks::of(entries);
    entries
        .iter()
        .zip(of)
        .filter(|(e, p)| !matches!(e, Entry::Thread { .. }) && p.as_deref() == about)
        .map(|(e, _)| e.clone())
        .collect()
}

/// What a fresh conversation about `about` opens with, when the lead's earlier talk about it is in the shared
/// transcript: its latest exchanges, latest last — a team that turns the switch on keeps each project's recent
/// context, and no other project's. `None` when nothing was said about it.
pub fn seed(entries: &[Entry], about: Option<&str>) -> Option<String> {
    let lines: Vec<String> = entries_for(entries, about)
        .iter()
        .filter_map(|e| match e {
            Entry::User { text, .. } => equipe_protocol::harness::words(text).map(|t| format!("- the person: {}", clip(&t, SEED_CLIP))),
            Entry::Reply { text } => Some(format!("- you: {}", clip(text, SEED_CLIP))),
            _ => None,
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    let tail = lines[lines.len().saturating_sub(SEED_LINES)..].join("\n");
    let what = match about {
        Some(p) => format!("this conversation is about the project {p} only"),
        None => "this is the team's Home conversation".to_owned(),
    };
    Some(format!("[equipe: {what}. Where your earlier talk here left off, latest last:\n{tail}\nYour memory and the board hold the rest.]"))
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max { text.to_owned() } else { format!("{}…", text.chars().take(max).collect::<String>()) }
}

/// The held note a hand-over leaves for project `to`'s conversation: tagged with its project, so it is read there
/// only ([`crate::turn_context::briefing_for`]), and never naming the chat it came from.
pub fn hand_over_line(to: &str, note: &str) -> String {
    format!("{} Handed over from another chat, for this project: {}", crate::turn_context::project_tag(to), clip(note, HAND_OVER_MAX))
}

/// How a message in a project's own conversation opens, every time: what it is about, and what to do with another
/// project's part. Begins like the shared conversation's note (`scope::LOOKING_AT`), so history reads the same.
pub fn framing(project: &str) -> String {
    format!(
        "{}{project} — this conversation is about {project} only: you see and change its work alone. When the person asks for \
something in another project, use `{HAND_OVER}` with a short note for it and say in one line where it went; never do it or report it here]",
        marks::LOOKING_AT
    )
}

/// The folder a project's conversation keeps its engine's own memory in: beside the member's, one per project, so
/// what the lead noted about one project is never loaded in another's.
pub fn memory_dir(member_memory: &Path, project: &str) -> PathBuf {
    let safe: String = project.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    member_memory.join("projects").join(safe)
}

/// The journal meta key that says the lead session `id`'s shared conversation was retired when the switch came on.
pub fn split_key(id: equipe_protocol::SessionId) -> String {
    format!("project_sessions_split:{id}")
}

/// The description of [`HAND_OVER`], for a project's conversation.
pub fn hand_over_tool() -> serde_json::Value {
    serde_json::json!({
        "name": HAND_OVER,
        "description": "Hand a part of the person's request that belongs to another project over to that project's own \
conversation, instead of answering or doing it here. Write the note for that project alone (what to do, in the person's \
words where you can; do not name this project). It is read there the next time that project's chat is used; say one short \
line here, like \"The other part is in <project>.\" This chat sees only its own project: you cannot read or change another \
project's work from here.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "project": { "type": "string", "description": "The other project's name." },
                "note": { "type": "string", "description": "What that project's conversation should do, short." }
            },
            "required": ["project", "note"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use equipe_protocol::{TicketKind, TicketStatus};

    fn ticket(id: TicketId, app: Option<&str>) -> Ticket {
        Ticket {
            extra: false,
            summary: None,
            id,
            title: format!("work {id}"),
            body: String::new(),
            status: TicketStatus::Todo,
            owner: Some("frontend".into()),
            assignee: None,
            project: None,
            depends_on: vec![],
            branch: None,
            worktree: None,
            execution: None,
            merged: None,
            off_main: None,
            design_qa: None,
            landing: false,
            plan: None,
            model: None,
            flow: None,
            created_by: "pm".into(),
            note: None,
            asks: vec![],
            label: None,
            remaining: Vec::new(),
            images: Vec::new(),
            updated_at: None,
            started_at: None,
            app: app.map(str::to_owned),
            priority: Default::default(),
            rank: 0,
            kind: TicketKind::Code,
        }
    }

    fn projects() -> Vec<Project> {
        vec![
            Project { name: "bloom-market".into(), apps: Vec::new(), path: Some("/w/bloom-market".into()) },
            Project { name: "kick-club".into(), apps: Vec::new(), path: Some("/w/kick-club".into()) },
            Project { name: "meet".into(), apps: vec!["meet-planner".into()], path: Some("/w/meet".into()) },
        ]
    }

    #[test]
    fn a_scope_knows_whose_work_names_and_folders_are() {
        let tickets = vec![ticket(1, Some("bloom-market")), ticket(2, Some("kick-club")), ticket(3, Some("meet-planner")), ticket(4, None)];
        let s = Scope::new("bloom-market", &projects(), &tickets);
        assert_eq!(s.own, BTreeSet::from([1]));
        assert_eq!(s.foreign, BTreeSet::from([2, 3]));
        assert!(s.foreign_in("T-2 is live") && !s.foreign_in("T-1 is live") && !s.foreign_in("T-4 is live"));
        assert!(s.foreign_in("Kick-Club's hero changed"), "a name in any case");
        assert!(s.foreign_in("the meet-planner page"), "an app name");
        assert!(s.foreign_in("open /w/kick-club/src/app.tsx"));
        assert!(s.foreign_in("the meet project") && !s.foreign_in("a meeting tomorrow"), "a name as a word of its own, never inside another");
        assert!(!s.foreign_in("bloom-market-kick-club-theme"), "part of a longer name is not the name");
        assert!(s.names_another("Kick-Club") && !s.names_another("bloom-market") && !s.names_another("nothing"));
        assert!(s.in_another("/w/kick-club/a") && !s.in_another("/w/bloom-market/a") && !s.in_another("/w/kick-clubhouse"));
    }

    #[test]
    fn projects_come_from_folders_and_the_apps_their_work_was_filed_under() {
        let mut t1 = ticket(1, Some("meet-planner"));
        t1.project = Some("/w/meet".into());
        let t2 = ticket(2, Some("pending-idea"));
        let found = projects_of(&["/w/meet".into(), "/w/site".into()], &[t1, t2]);
        assert_eq!(found[0].apps, vec!["meet-planner".to_owned()]);
        assert_eq!(found[2].name, "pending-idea");
        let s = Scope::new("meet-planner", &found, &[]);
        assert_eq!(s.path.as_deref(), Some(Path::new("/w/meet")), "the chat's app name finds its folder");
        assert!(!s.foreign_in("the site is live"), "an everyday word is no project's name");
        assert!(s.in_another("/w/site/index.html"));
    }

    #[test]
    fn scrubbing_leaves_out_other_projects_lines_and_says_so() {
        let tickets = vec![ticket(1, Some("bloom-market")), ticket(2, Some("kick-club"))];
        let s = Scope::new("bloom-market", &projects(), &tickets);
        assert_eq!(s.scrub("T-1 ready\nnothing else"), "T-1 ready\nnothing else");
        assert_eq!(s.scrub("T-1 ready\nT-2 ready"), format!("T-1 ready\n{}", left_out(1)));
        assert_eq!(s.scrub("T-2 ready"), left_out(1));
    }

    #[test]
    fn a_conversation_is_seeded_from_its_own_projects_lines_only() {
        let entries = vec![
            Entry::User { text: "hello team".into(), kept: Vec::new() },
            Entry::Reply { text: "hi".into() },
            Entry::Thread { project: Some("kick-club".into()) },
            Entry::User { text: "kick-club: change the crest".into(), kept: Vec::new() },
            Entry::Reply { text: "crest on its way".into() },
            Entry::Thread { project: Some("bloom-market".into()) },
            Entry::User { text: "bloom: add tulips".into(), kept: Vec::new() },
            Entry::Reply { text: "tulips added".into() },
            Entry::Thread { project: None },
            Entry::Reply { text: "weekly round-up".into() },
        ];
        let bloom = seed(&entries, Some("bloom-market")).unwrap();
        assert!(bloom.contains("add tulips") && bloom.contains("tulips added"));
        assert!(!bloom.contains("crest") && !bloom.contains("round-up") && !bloom.contains("hello team"));
        let home = seed(&entries, None).unwrap();
        assert!(home.contains("hello team") && home.contains("round-up") && !home.contains("tulips") && !home.contains("crest"));
        assert_eq!(seed(&entries, Some("meet")), None);
    }

    #[test]
    fn the_switch_is_off_unless_said_and_the_journal_wins() {
        assert!(on(Some("on")));
        assert!(!on(Some("off")));
    }

    #[test]
    fn a_hand_over_note_is_tagged_with_its_project() {
        let line = hand_over_line("kick-club", "Add the fixtures page");
        let named = crate::turn_context::projects_named(&line, |_| None);
        assert_eq!(named, BTreeSet::from(["kick-club".to_owned()]));
        assert_eq!(memory_dir(Path::new("/m"), "kick club"), PathBuf::from("/m/projects/kick-club"));
    }
}
