//! Guards on one turn's tool loop, so a member doesn't burn a turn guessing.
//!
//! gogaegi's T-3 (2026-11-28/29): a header 10px too wide at large text took
//! seven rounds of edit → rebuild → a look in the browser, 76 model calls and
//! $3.55, each call re-reading ~125K of context. The same fix, measured once
//! and made from the list, took 11 calls.
//!
//! - The loop guard counts rounds of edit → build → visual check. At
//!   [`LOOP_NUDGE`] rounds the member is told to stop guessing: measure every
//!   width and text size at once (`equipe design layout-check`), fix the
//!   whole list, check once more; at [`LOOP_STOP`], to hand in with what is
//!   left noted as minor, or hand back.
//! - The efficiency guard counts tool calls (about one model call each) since
//!   the turn last showed progress — a commit, a hand-in, a passing check. At
//!   [`IDLE_NUDGE`] the member is told to checkpoint: commit what works and
//!   write down what is left; at [`IDLE_STOP`], to wrap up — hand in or hand
//!   back with a summary, so the next lane starts lean from it.
//!
//! Nothing here stops a turn: approved work is never cut off. Each nudge is
//! said into the turn once, like the person steering it, and recorded.
//!
//! No runtime types here: the counting and the words.

/// Rounds of edit → build → visual check before the member is told to measure once instead.
pub const LOOP_NUDGE: u32 = 3;
/// Rounds before it is told to hand in with what's left noted as minor.
pub const LOOP_STOP: u32 = 6;
/// Tool calls without progress before the member is told to checkpoint.
pub const IDLE_NUDGE: u32 = 45;
/// Tool calls without progress before it is told to wrap up.
pub const IDLE_STOP: u32 = 90;

/// What a nudge is about, as recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Rounds of edit → build → look: measure once instead.
    Loop,
    /// Rounds again: hand in with what's left noted as minor.
    LoopStop,
    /// Many calls, no progress: checkpoint.
    Idle,
    /// Many more: wrap up.
    IdleStop,
}

impl Kind {
    pub fn code(self) -> &'static str {
        match self {
            Kind::Loop => "loop",
            Kind::LoopStop => "loop-stop",
            Kind::Idle => "idle",
            Kind::IdleStop => "idle-stop",
        }
    }
}

/// One thing said into the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nudge {
    pub kind: Kind,
    /// Rounds (loop) or calls (idle) when it was said.
    pub count: u32,
    pub text: String,
}

/// One turn's guard.
#[derive(Debug, Default)]
pub struct Guard {
    edited: bool,
    built: bool,
    rounds: u32,
    since_progress: u32,
    calls: u32,
    said: Vec<Kind>,
}

/// What a tool call is, for the guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Edit,
    Build,
    Look,
    /// A measure of every condition at once: the rounds start again.
    Measure,
    /// A commit, a hand-in, a passing check of the whole: progress.
    Progress,
    Other,
}

fn step(tool: &str, target: &str) -> Step {
    let t = target.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if tool.ends_with("submit_for_review") || tool.ends_with("hand_back") || tool.ends_with("check_steps") || tool.ends_with("qa_check") {
        return Step::Progress;
    }
    if tool == "Bash" && has(&["git commit"]) {
        return Step::Progress;
    }
    if tool == "Bash" && has(&["equipe design layout-check", "equipe design precheck", "npm run i18n -- mobile"]) {
        return Step::Measure;
    }
    if matches!(tool, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
        return Step::Edit;
    }
    let edits = tool == "Bash" && has(&["sed -i", "perl -pi", "cat >", "tee ", "> src/", "python3 -", "python -", "node -e"]) && !has(&["git commit"]);
    let builds = tool == "Bash" && has(&["npm run build", "vite build", "tsc -b", "next build", "pnpm build", "yarn build", "bun run build", "cargo build", "npm run dev"]);
    // An edit and a rebuild in one command: both.
    if edits && builds {
        return Step::Build;
    }
    if edits {
        return Step::Edit;
    }
    if builds {
        return Step::Build;
    }
    let browser = tool.starts_with("mcp__browser") || tool.contains("playwright") || tool.contains("chrome");
    let looks = browser && has_any(tool, &["screenshot", "evaluate", "snapshot", "navigate", "run_code"]);
    let shoots = tool == "Bash" && has(&["equipe design shoot", "playwright", "screenshot"]);
    let reads_picture = tool == "Read" && (t.ends_with(".png") || t.ends_with(".jpg") || t.ends_with(".jpeg") || t.ends_with(".webp"));
    if looks || shoots || reads_picture || (browser && target.is_empty()) {
        return Step::Look;
    }
    Step::Other
}

fn has_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| text.contains(w))
}

impl Guard {
    /// A tool call of the turn (its name and what it was called on, the
    /// command for Bash); what to say into the turn, if anything.
    pub fn heard(&mut self, tool: &str, target: &str) -> Option<Nudge> {
        self.calls += 1;
        self.since_progress += 1;
        match step(tool, target) {
            Step::Edit => self.edited = true,
            Step::Build => {
                // One command that edits and rebuilds counts as both.
                self.edited = self.edited || target.contains("sed -i") || target.contains("python3 -");
                self.built = true;
            }
            Step::Look => {
                if self.edited && self.built {
                    self.rounds += 1;
                    self.edited = false;
                    self.built = false;
                }
            }
            Step::Measure => {
                self.edited = false;
                self.built = false;
            }
            Step::Progress => {
                self.since_progress = 0;
            }
            Step::Other => {}
        }
        if self.rounds >= LOOP_STOP {
            return self.say(Kind::LoopStop, self.rounds);
        }
        if self.rounds >= LOOP_NUDGE {
            return self.say(Kind::Loop, self.rounds);
        }
        if self.since_progress >= IDLE_STOP {
            return self.say(Kind::IdleStop, self.since_progress);
        }
        if self.since_progress >= IDLE_NUDGE {
            return self.say(Kind::Idle, self.since_progress);
        }
        None
    }

    /// Tool calls heard in all.
    pub fn calls(&self) -> u32 {
        self.calls
    }

    /// Rounds of edit → build → look heard.
    pub fn rounds(&self) -> u32 {
        self.rounds
    }

    fn say(&mut self, kind: Kind, count: u32) -> Option<Nudge> {
        if self.said.contains(&kind) {
            return None;
        }
        self.said.push(kind);
        Some(Nudge { kind, count, text: words(kind, count) })
    }
}

/// What the member is told: as equipe, in English, never as an order to stop approved work.
pub fn words(kind: Kind, count: u32) -> String {
    match kind {
        Kind::Loop => format!(
            "[equipe] That's {count} rounds of edit → rebuild → look on this. Stop guessing one tweak at a time: build once and measure \
every width and text size in one run (`equipe design layout-check --url <your preview>` for layout; for other work, the one check \
that covers it all), fix everything it lists in one pass, then run it once more."
        ),
        Kind::LoopStop => format!(
            "[equipe] {count} rounds on the same thing now. If what's left is minor (a few px at an extreme text size), hand in with it \
noted as minor in your hand-in line; if it is really stuck, hand it back saying what you tried. Don't keep tweaking."
        ),
        Kind::Idle => format!(
            "[equipe] {count} steps since your last commit or passing check. Checkpoint now: commit what works, and write down in one \
line what is left and your plan for it — then go on, the shortest way."
        ),
        Kind::IdleStop => format!(
            "[equipe] {count} steps without a commit or a passing check. Wrap up: commit what works and hand in (with what's left in \
the hand-in line), or hand it back with a short summary of where it stands. The next turn starts fresh from that summary."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gogaegi's T-3, as its turn went: sed and rebuild in one command, then a look in the browser, seven times.
    #[test]
    fn seven_rounds_of_tweak_rebuild_look_are_told_to_measure_once_then_to_hand_in() {
        let mut g = Guard::default();
        let mut said = Vec::new();
        g.heard("Read", "/w/design-qa/T-3/report.md");
        for i in 0..7 {
            said.extend(g.heard("Bash", &format!("sed -i 's|a{i}|b{i}|' src/components/ui/site-header.tsx && npm run build 2>&1 | tail -2")));
            said.extend(g.heard("mcp__browser__browser_evaluate", ""));
        }
        let kinds: Vec<Kind> = said.iter().map(|n| n.kind).collect();
        assert_eq!(kinds, vec![Kind::Loop, Kind::LoopStop], "{said:?}");
        assert_eq!((said[0].count, said[1].count), (3, 6));
        assert!(said[0].text.contains("equipe design layout-check"));
        assert_eq!(g.rounds(), 7);
    }

    #[test]
    fn measuring_everything_at_once_is_not_a_round_and_progress_resets_the_idle_count() {
        let mut g = Guard::default();
        for _ in 0..5 {
            assert_eq!(g.heard("Edit", "src/a.tsx"), None);
            assert_eq!(g.heard("Bash", "npm run build"), None);
            assert_eq!(g.heard("Bash", "equipe design layout-check --url http://localhost:5173"), None);
        }
        assert_eq!(g.rounds(), 0);
        // Many plain steps with a commit among them: no nudge.
        let mut g = Guard::default();
        for i in 0..200 {
            let said = if i % 30 == 29 { g.heard("Bash", "git add -A && git commit -qm wip") } else { g.heard("Read", "src/x.ts") };
            assert_eq!(said, None, "step {i}");
        }
    }

    #[test]
    fn a_long_turn_without_progress_is_told_to_checkpoint_then_to_wrap_up_once_each() {
        let mut g = Guard::default();
        let said: Vec<Nudge> = (0..120).filter_map(|_| g.heard("Grep", "useI18n")).collect();
        assert_eq!(said.iter().map(|n| (n.kind, n.count)).collect::<Vec<_>>(), vec![(Kind::Idle, IDLE_NUDGE), (Kind::IdleStop, IDLE_STOP)]);
        assert!(said[1].text.contains("hand in") && said[1].text.contains("starts fresh"));
    }
}
