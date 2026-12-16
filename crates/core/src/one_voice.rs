//! One voice: the person talks to equipe, never to named AI teammates with
//! role titles (the hosted platform's `no_names` switch). The team machine
//! writes `~/.equipe-no-names` (`1` or `0`) from the platform's setting, and
//! its web reads the same file; the engine reads it too, so the words it
//! writes for the person ([`crate::i18n::Catalog::fill`]) take their one-voice
//! wording: a key's `<key>_1v` form, when it has one, says what happened
//! with no member's name or role ("A check found something to fix" for
//! "qa found something to fix and sent it back to frontend"). Ticket numbers
//! stay in those lines: the screens file each line in its project's chat by
//! them and say the work's name in their place.
//!
//! Off unless the file (else `EQUIPE_NO_NAMES` in the daemon's environment)
//! says on, so a desktop install and every test speak as before. Read at most
//! every few seconds: turning it off is the rollback, with nothing to restart.

use std::cell::Cell;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The switch's file in the machine's home folder (the team machine's
/// `runtime/agent/one-voice.mjs` reads and the platform writes the same).
pub const FILE: &str = ".equipe-no-names";
/// The fleet's switch, in the daemon's environment; the file wins.
pub const ENV: &str = "EQUIPE_NO_NAMES";
/// The suffix of a key's one-voice wording in the locale files.
pub const SUFFIX: &str = "_1v";

const READ_EVERY: Duration = Duration::from_secs(5);
static KEPT: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

thread_local! {
    /// A test's own setting, on its thread only (tests run side by side).
    static FORCED: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Whether the person hears one voice now.
pub fn on() -> bool {
    if let Some(forced) = FORCED.with(Cell::get) {
        return forced;
    }
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, on)) = *kept
        && at.elapsed() < READ_EVERY
    {
        return on;
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let file = home.and_then(|h| std::fs::read_to_string(h.join(FILE)).ok());
    let now = said(file.as_deref(), std::env::var(ENV).ok().as_deref());
    *kept = Some((Instant::now(), now));
    now
}

/// The switch as the file and the environment say it: an explicit on only.
pub fn said(file: Option<&str>, env: Option<&str>) -> bool {
    let word = |v: &str| match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    };
    file.and_then(word).or_else(|| env.and_then(word)).unwrap_or(false)
}

/// Sets one voice for the calling thread only, `None` to read the file again (tests).
pub fn force(on: Option<bool>) {
    FORCED.with(|f| f.set(on));
}

/// `key`'s one-voice form: `news.review_changes_1v`, `news.decision_1v` for
/// the plural `news.decision`, `news.stale_1v.one` for its form `news.stale.one`.
pub fn key(key: &str) -> String {
    for form in [".one", ".other"] {
        if let Some(base) = key.strip_suffix(form) {
            return format!("{base}{SUFFIX}{form}");
        }
    }
    format!("{key}{SUFFIX}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_on_turns_it_on_and_the_file_wins() {
        assert!(!said(None, None));
        assert!(said(Some("1\n"), None));
        assert!(said(None, Some("on")));
        assert!(!said(Some("0"), Some("1")), "the team's file wins over the fleet's");
        assert!(!said(Some("maybe"), None));
        assert_eq!(key("news.review_changes"), "news.review_changes_1v");
        assert_eq!(key("news.stale.one"), "news.stale_1v.one");
    }

    /// Under one voice the engine's words for the person name no teammate
    /// and no role; every one-voice form exists in every language with the
    /// same placeholders (the locale check), and says none of the role words.
    #[test]
    fn under_one_voice_the_notices_name_no_teammate_and_no_role() {
        use crate::i18n::{Lang, core};
        let en = core(Lang::En);
        let review = [("name", "qa".to_owned()), ("to", "frontend".to_owned()), ("title", "Keep one sign-in page".to_owned())];
        force(Some(false));
        assert_eq!(en.fill("news.review_changes", &review), "qa found something to fix and sent it back to frontend · Keep one sign-in page.");
        force(Some(true));
        assert_eq!(en.fill("news.review_changes", &review), "A check found something to fix; it went back for another pass · Keep one sign-in page.");
        let handed = [("name", "backend".to_owned()), ("id", "279".to_owned()), ("title", "Keep one sign-in page".to_owned())];
        assert_eq!(en.fill("news.handed_in", &handed), "T-279 is built and ready for your review · Keep one sign-in page.", "the number stays: the screens file the line by it and say the work's name instead");
        assert_eq!(en.fill("news.decision", &[("name", "pm".to_owned()), ("count", "2".to_owned()), ("question", "Colours?".to_owned())]), "equipe asks you to decide 2 things · Colours?");
        assert_eq!(en.fill("news.accepted", &[("id", "3".to_owned()), ("title", "Menu".to_owned())]), "You accepted T-3 · Menu.", "a line with no teammate in it stays as it is");
        // Every one-voice wording, in every language, is free of role words.
        let roles = ["qa", "frontend", "backend", "designer", "the pm", "engineer", "teammate", "member"];
        for lang in Lang::ALL {
            let words = core(lang);
            for key in ["news.review_changes", "news.handed_in", "news.design_qa_passed", "news.handed_back_cannot", "notice.pm_accepted", "request.phase.working"] {
                let said = words.fill(key, &[("name", "backend".to_owned()), ("to", "frontend".to_owned()), ("who", "qa".to_owned()), ("id", "7".to_owned()), ("title", "T".to_owned()), ("ids", "T-7".to_owned()), ("checked", "ok".to_owned())]);
                let low = said.to_lowercase();
                assert!(!roles.iter().any(|r| low.contains(r)), "{}: {key}: {said}", lang.code());
            }
        }
        force(None);
    }
}
