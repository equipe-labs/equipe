//! `equipe design critique`: the designer's pictures go to a fresh reviewer
//! for a sceptical critique — eyes that saw none of the work being made. The
//! other engine when it can take it, else a fresh session of the member's
//! own, as the squad sets it (`reviewer`). The critic only reads: Codex in
//! its read-only sandbox, Claude with its reading tools alone.

use std::path::{Path, PathBuf};

use equipe_protocol::Engine;

use crate::roles::other_engine;

/// The engine the caller runs on, from what each engine sets in the shells it
/// opens: Codex its thread, Claude Code `CLAUDECODE`. None from a person's
/// own terminal.
pub fn caller_engine(env: impl Fn(&str) -> Option<String>) -> Option<Engine> {
    let set = |name: &str| env(name).is_some_and(|v| !v.is_empty());
    if set("CODEX_THREAD_ID") || set("CODEX_SANDBOX") {
        Some(Engine::Codex)
    } else if set("CLAUDECODE") {
        Some(Engine::Claude)
    } else {
        // A member's command run outside its engine's sandbox loses the
        // engine's own variables; equipe's, set for every member, stays.
        match env(MEMBER_ENGINE_ENV).as_deref().map(str::trim) {
            Some("codex") => Some(Engine::Codex),
            Some("claude") => Some(Engine::Claude),
            _ => None,
        }
    }
}

/// Set in a member's commands' environment: the engine the member runs on.
pub const MEMBER_ENGINE_ENV: &str = "EQUIPE_MEMBER_ENGINE";

/// The value [`MEMBER_ENGINE_ENV`] holds for `engine`.
pub fn member_engine_value(engine: Engine) -> &'static str {
    match engine {
        Engine::Claude => "claude",
        Engine::Codex => "codex",
    }
}

/// What's said when nobody knows who is calling and `engine` was taken for
/// `what`: it is never chosen unsaid.
pub fn unknown_caller(engine: Engine, what: &str) -> String {
    format!(
        "No engine was named and none is known for whoever runs this, so the {what} runs on {}. Name one with `--engine claude` or `--engine codex`.",
        engine.label()
    )
}

/// When an engine couldn't be reached because the caller's sandbox has no
/// network (`said` is what it printed): what the member does next.
pub fn no_network(said: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let sandboxed = ["CODEX_SANDBOX", "CODEX_SANDBOX_NETWORK_DISABLED"].iter().any(|n| env(n).is_some_and(|v| !v.is_empty()));
    let lower = said.to_lowercase();
    let unreachable = ["enotfound", "can't reach the api", "could not resolve host", "network error", "error sending request", "connection refused", "dns"].iter().any(|w| lower.contains(w));
    (sandboxed && unreachable).then(|| {
        "It couldn't reach its engine: your sandbox has no network. Run the same command again outside the sandbox — ask for it, and the person allows or refuses. If that isn't allowed, don't try again: go on, and say in your hand-in that this check couldn't run and why.".to_owned()
    })
}

/// The engine the caller isn't on — a brief's second opinion
/// (`equipe brief critique`); a design review asks [`super::reviewer`]. From
/// a person's terminal, Codex — the designer works on Claude unless moved.
pub fn critic_engine(caller: Option<Engine>) -> Engine {
    caller.map_or(Engine::Codex, other_engine)
}

/// How many critiques one piece of work (a ticket) gets. The first always
/// runs — fresh eyes on the work are the point — and a second and third
/// check what the revisions did; past that, more critique rounds were only
/// cost: a logo ticket at o1path (2026-11-26) ran nine Opus critiques in 35
/// minutes, each answered by another generation round.
pub const ROUNDS_PER_TICKET: u32 = 3;

/// Where a ticket's critiques are counted: in the repository's git folder,
/// shared by every worktree (and lane) of the ticket, never committed.
pub fn rounds_file(git_common: &Path, ticket: &str) -> PathBuf {
    let name: String = ticket.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    git_common.join("equipe-rounds").join(format!("critique-{name}"))
}

/// Count one more critique of a ticket in `file`: its number, or — past
/// [`ROUNDS_PER_TICKET`] — why not, and what to do instead. A file that
/// can't be read or written counts nothing: the critique goes on.
pub fn take_round(file: &Path, ticket: &str) -> Result<u32, String> {
    let done: u32 = std::fs::read_to_string(file).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
    if done >= ROUNDS_PER_TICKET {
        return Err(over_cap(ticket, done));
    }
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(file, (done + 1).to_string());
    Ok(done + 1)
}

/// What a member asking for one critique too many is told.
pub fn over_cap(ticket: &str, done: u32) -> String {
    format!(
        "No more critiques: {ticket} has had {done}, the most one piece of work gets. Stop revising and reviewing. If what is left is a \
choice between options, pick the two strongest and ask the person with ONE `ask_decision` card whose two options each carry their \
`images`; otherwise finish with what you have. Then hand in what is done (what is left in one line each) and end your turn."
    )
}

/// What the critic is given.
#[derive(Debug, Default, Clone)]
pub struct Ask {
    /// The pictures to critique.
    pub pictures: Vec<PathBuf>,
    /// The reference it should stand beside.
    pub references: Vec<PathBuf>,
    /// The round before, to say whether the revision lost the whole.
    pub before: Vec<PathBuf>,
    /// The brief (`brand.md`): reference, locked and free, the thesis.
    pub brief: Option<String>,
    /// What the work is for, in the designer's words.
    pub goal: Option<String>,
}

impl Ask {
    /// Every picture the critic opens, in the order the prompt names them.
    pub fn images(&self) -> Vec<&Path> {
        self.pictures.iter().chain(&self.references).chain(&self.before).map(PathBuf::as_path).collect()
    }
}

/// Where a screen falls short of its references' tier, said concretely: what
/// every judgment of a screen names (the critic, the second look, the
/// `design-references` skill, which says it word for word).
pub const TIER_GAPS: &str = "density, type scale, spacing rhythm, how many borders and surfaces, information said twice, \
how clear the primary action is, alignment";

/// The taste checklist every judgment of a screen holds it to (the
/// `design-references` skill says it word for word).
pub const TASTE_CHECKLIST: &str = "one primary action per view; no card inside a card; at most two levels of borders or \
surfaces; no information said twice; two or three type sizes per block; one spacing scale, kept; tabular figures \
wherever numbers line up; the content using the width sensibly — no thin column lost in a wide window, no line of text \
across all of it";

/// The bar of the screen's product kind — landing, web product, mobile app —
/// that every judgment of a screen holds it to as well (the `ui-review` skill
/// says it word for word; `ui-product-kinds` has each kind in full).
pub const KIND_CHECKLIST: &str = "First name the product kind from the brief and the pictures — a landing page, a web \
product or a mobile app — and hold the screen to that kind's bar. Every kind: the first thing the eye lands on is what \
matters most; every state shown is designed, with real copy and a next step; focus is visible; text contrast is at \
least 4.5:1 and meaningful UI parts 3:1; nothing is told by colour alone; targets are at least 24px, and 44pt or 48dp \
on touch. A landing page: the first screenful says what it is, for whom and what to do next, with one call to action \
and real evidence of the product; each section makes one point; motion never holds up reading. A web product: density \
fit for daily use, numbers right-aligned in tabular figures, filters and their results in view together, no marketing \
devices (display type, gradient panels, illustrations) inside the tool. A mobile app: the platform's navigation and \
controls, the primary action within thumb reach, safe areas and the keyboard respected, the platform's text sizes.";

/// The rubric: the whole first, then the quality tier against the
/// references, then the details, each finding on a region.
const RUBRIC_WHOLE: &str = "You are a sceptical senior product designer critiquing another designer's work. Find faults; do not \
praise, and do not soften. You did not make this, and you are not grading effort.\n\
\n\
First the whole. At a three-second glance, and again squinting: where does the eye go first, second, third — and is \
that the right order? Does it breathe — whitespace, rhythm, a clear grid — or is it cramped or scattered? Next to the \
reference, does it look finished and expensive, or like a template? Hide the logo: could this be another company?";

const RUBRIC_DETAILS: &str = "Then the details: hierarchy and density; alignment and spacing on one scale; type (scale, line length, set for \
the product's language — a family with its script, its line breaking, right to left where it reads so, no orphans — \
numbers in tabular figures); colour roles and contrast (text under WCAG AA \
is a blocker); brand fidelity against the brief; states and real copy (placeholder text, missing empty or error \
states); the stock looks (cream page with a serif, Inter with an indigo gradient, three equal cards, emoji as icons). \
Where the choice is about behaviour — hover, pressed, focus, loading, motion, input, responsiveness — and it comes as \
stills only, that is a blocker: each option goes to the person as a live prototype they can try.\n\
\n\
When a round before is given: is the revision better as a whole? A fix that loses the whole is worse than the flaw \
it fixed — say so plainly.\n\
\n\
Answer in this shape, in the language of the brief:\n\
## Whole\n\
Two or three sentences on the impression, against the reference.\n\
## Tier\n\
`same` or `below` the references' tier, and the differences that decide it — or `no references` when none was given.\n\
## Findings\n\
One line each, worst first: `[blocker|polish] <picture> · <region> — what is wrong — what to do`. A blocker must \
be fixed before the person sees it; polish should be. Name the region (top bar, hero headline, second card, \
footer…), never just \"the page\".\n\
## Verdict\n\
`revise` or `show` — show only when no blocker is left — and the one change that would help most.";

/// The quality tier: the work beside its references at the same size, and
/// the taste checklist.
fn tier() -> String {
    format!(
        "Then the quality tier. Beside the references — the best products' screens for the patterns this uses, drawn at the \
same size — is it in the same quality tier? Where it isn't, name each concrete difference: {TIER_GAPS}. Below their tier \
is a blocker. With no reference given, judge it against the best products you know of its kind. Hold it to this \
checklist too, each failure a finding: {TASTE_CHECKLIST}.\n\
\n\
Then the product kind. {KIND_CHECKLIST} Each failure is a finding: a blocker where it costs the person the task or \
fails WCAG AA, else polish.\n\
\n\
When the pictures are options for one choice, compare them first: each should grow from a different reference family \
and differ in concept — layout model, density, hierarchy. A set where two options share all three and differ only in \
small tweaks is a blocker: name the near-duplicates; two strong options beat three similar ones."
    )
}

/// The prompt for the critic: the rubric, the brief, and what each picture is.
pub fn prompt(ask: &Ask) -> String {
    let mut out = format!("{RUBRIC_WHOLE}\n\n{}\n\n{RUBRIC_DETAILS}", tier());
    let list = |title: &str, paths: &[PathBuf], out: &mut String| {
        if paths.is_empty() {
            return;
        }
        out.push_str(&format!("\n\n{title}:"));
        for p in paths {
            out.push_str(&format!("\n- {}", p.display()));
        }
    };
    list("The work to critique", &ask.pictures, &mut out);
    list("The reference it should stand beside", &ask.references, &mut out);
    list("The round before this one", &ask.before, &mut out);
    if let Some(goal) = ask.goal.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        out.push_str(&format!("\n\nWhat it is for: {goal}"));
    }
    if let Some(brief) = ask.brief.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
        out.push_str(&format!("\n\nThe brief (brand.md):\n<brief>\n{brief}\n</brief>"));
    }
    out
}

/// The program and its arguments, to run the critic once and read its answer
/// from `answer` (Codex writes its last message there; Claude prints it).
pub fn command(engine: Engine, ask: &Ask, answer: &Path) -> (String, Vec<String>) {
    let text = prompt(ask);
    match engine {
        Engine::Codex => {
            let mut args: Vec<String> = ["exec", "--sandbox", "read-only", "--skip-git-repo-check", "--ephemeral", "--color", "never"].map(String::from).into();
            for image in ask.images() {
                args.extend(["--image".into(), image.display().to_string()]);
            }
            args.extend(["--output-last-message".into(), answer.display().to_string(), text]);
            (crate::engines::codex_binary(), args)
        }
        Engine::Claude => {
            // Claude opens the pictures itself with Read; it may do nothing else.
            let args = ["-p", &text, "--allowedTools", "Read", "--disallowedTools", "Bash,Edit,Write,NotebookEdit,WebFetch,WebSearch"].map(String::from).into_iter().chain(equipe_providers::claude_code::without_host_setup_args()).collect();
            (equipe_providers::claude_code::DEFAULT_BINARY.to_owned(), args)
        }
    }
}

/// Where a critique is kept: `design/critiques/<stamp>.md`, beside the work.
pub fn kept_at(design: &Path, stamp: &str) -> PathBuf {
    design.join("critiques").join(format!("{stamp}.md"))
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_ticket_gets_three_critiques_then_is_told_to_ask_the_person() {
        let dir = std::env::temp_dir().join(format!("equipe-rounds-{}", std::process::id()));
        let file = rounds_file(&dir, "T-16");
        let _ = std::fs::remove_file(&file);
        assert_eq!(take_round(&file, "T-16"), Ok(1), "the first critique always runs");
        assert_eq!(take_round(&file, "T-16"), Ok(2));
        assert_eq!(take_round(&file, "T-16"), Ok(3));
        let refused = take_round(&file, "T-16").unwrap_err();
        assert!(refused.contains("ask_decision") && refused.contains("images") && refused.contains("T-16"), "{refused}");
        assert_eq!(take_round(&rounds_file(&dir, "T-17"), "T-17"), Ok(1), "another ticket counts its own");
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_owned())
    }

    #[test]
    fn the_other_engine_critiques_what_one_engine_drew() {
        assert_eq!(caller_engine(env(&[("CLAUDECODE", "1")])), Some(Engine::Claude));
        assert_eq!(caller_engine(env(&[("CODEX_THREAD_ID", "t-1")])), Some(Engine::Codex));
        assert_eq!(caller_engine(env(&[("CLAUDECODE", "1"), ("CODEX_SANDBOX", "seatbelt")])), Some(Engine::Codex), "a Codex shell started from Claude Code is Codex's");
        assert_eq!(caller_engine(env(&[("CLAUDECODE", "")])), None);
        assert_eq!(critic_engine(Some(Engine::Claude)), Engine::Codex);
        assert_eq!(critic_engine(Some(Engine::Codex)), Engine::Claude);
        assert_eq!(critic_engine(None), Engine::Codex, "from a person's terminal, the designer is on Claude");
    }

    #[test]
    fn a_members_command_outside_its_engines_sandbox_still_knows_its_engine() {
        // A Codex member's command run outside the sandbox has none of Codex's
        // own variables; equipe's says whose it is.
        assert_eq!(caller_engine(env(&[(MEMBER_ENGINE_ENV, "codex")])), Some(Engine::Codex));
        assert_eq!(caller_engine(env(&[(MEMBER_ENGINE_ENV, "claude")])), Some(Engine::Claude));
        assert_eq!(caller_engine(env(&[(MEMBER_ENGINE_ENV, "codex"), ("CLAUDECODE", "1")])), Some(Engine::Claude), "the engine's own word first");
        assert_eq!(caller_engine(env(&[(MEMBER_ENGINE_ENV, "other")])), None);
        assert_eq!(member_engine_value(Engine::Codex), "codex");
        assert_eq!(member_engine_value(Engine::Claude), "claude");
        assert!(unknown_caller(Engine::Claude, "second look").contains("--engine"), "never Claude unsaid");
    }

    #[test]
    fn a_critic_the_sandbox_cuts_off_from_the_network_says_what_to_do() {
        let said = "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)";
        let sandboxed = env(&[("CODEX_SANDBOX", "seatbelt")]);
        let told = no_network(said, &sandboxed).expect("the sandbox has no network");
        assert!(told.contains("outside the sandbox") && told.contains("hand-in"), "{told}");
        assert!(no_network("stream error: network error: error sending request", &env(&[("CODEX_SANDBOX_NETWORK_DISABLED", "1")])).is_some());
        assert!(no_network(said, &env(&[])).is_none(), "not in a sandbox: the network itself is down");
        assert!(no_network("Invalid API key", &sandboxed).is_none(), "another failure is said as it is");
    }

    fn ask() -> Ask {
        Ask {
            pictures: vec!["shots/home-1280.png".into(), "shots/home-390-dark.png".into()],
            references: vec!["design/references/linear/home.png".into()],
            before: vec!["shots/round1/home-1280.png".into()],
            brief: Some("Reference: Linear's home — its calm density.\n## Locked\nnavy #0B1F3A".into()),
            goal: Some("A clinic marketing site's home".into()),
        }
    }

    #[test]
    fn the_critic_judges_the_whole_first_then_each_region_against_the_brief() {
        let p = prompt(&ask());
        let whole = p.find("three-second glance").expect("the whole first");
        assert!(p.find("Then the details").unwrap() > whole);
        for part in ["squinting", "breathe", "expensive", "Hide the logo", "loses the whole", "[blocker|polish]", "region", "`revise` or `show`"] {
            assert!(p.contains(part), "{part}");
        }
        let tier = p.find("Then the quality tier").expect("the tier against the references");
        assert!(tier > whole && p.find("Then the details").unwrap() > tier);
        for part in ["same quality tier", TIER_GAPS, "Below their tier is a blocker", TASTE_CHECKLIST, "## Tier", "`no references`", "options for one choice", "is a blocker: name the near-duplicates"] {
            assert!(p.contains(part), "{part}");
        }
        // The product kind's bar, after the tier and before the details.
        let kind = p.find(KIND_CHECKLIST).expect("the kind checklist");
        assert!(kind > tier && p.find("Then the details").unwrap() > kind);
        for path in ["shots/home-1280.png", "design/references/linear/home.png", "shots/round1/home-1280.png"] {
            assert!(p.contains(path), "{path} named");
        }
        assert!(p.contains("<brief>\nReference: Linear's home"));
        assert!(p.contains("A clinic marketing site's home"));
        let bare = prompt(&Ask { pictures: vec!["a.png".into()], ..Ask::default() });
        assert!(!bare.contains("reference it should stand beside") && !bare.contains("<brief>") && !bare.contains("round before this one"));
    }

    #[test]
    fn codex_critiques_read_only_with_every_picture_attached() {
        let (bin, args) = command(Engine::Codex, &ask(), Path::new("/tmp/answer.md"));
        assert!(bin.ends_with("codex"));
        assert_eq!(&args[..3], ["exec", "--sandbox", "read-only"]);
        let images: Vec<&str> = args.windows(2).filter(|w| w[0] == "--image").map(|w| w[1].as_str()).collect();
        assert_eq!(images, ["shots/home-1280.png", "shots/home-390-dark.png", "design/references/linear/home.png", "shots/round1/home-1280.png"]);
        let at = args.iter().position(|a| a == "--output-last-message").unwrap();
        assert_eq!(args[at + 1], "/tmp/answer.md");
        assert!(args.last().unwrap().starts_with("You are a sceptical"), "the prompt last");
        assert!(!args.iter().any(|a| a.contains("danger") || a.contains("bypass")));
    }

    #[test]
    fn claude_critiques_with_its_reading_tools_alone() {
        let (bin, args) = command(Engine::Claude, &ask(), Path::new("/tmp/answer.md"));
        assert_eq!(bin, "claude");
        assert_eq!(args[0], "-p");
        assert!(args[1].contains("shots/home-1280.png"), "it opens the pictures by path");
        let allowed = args.iter().position(|a| a == "--allowedTools").unwrap();
        assert_eq!(args[allowed + 1], "Read");
        let denied = args.iter().position(|a| a == "--disallowedTools").unwrap();
        for tool in ["Bash", "Edit", "Write"] {
            assert!(args[denied + 1].contains(tool));
        }
        assert!(!args.iter().any(|a| a == "--bare" || a.contains("dangerously")), "never --bare, never past permissions");
    }

    #[test]
    fn a_critique_is_kept_beside_the_work() {
        assert_eq!(kept_at(Path::new("design"), "20261103-0912"), PathBuf::from("design/critiques/20261103-0912.md"));
    }
}
