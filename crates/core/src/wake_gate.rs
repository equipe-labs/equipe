//! Status-only PM wakes that change nothing are answered in code, not by a
//! model turn.
//!
//! equipe hands its PM status notes as turns of their own — "nothing has run
//! for 30m", "these wait on the person". When the same note comes again over
//! the same board, a turn spent on it reads the board, finds what it found
//! last time and says "nothing changed" to the person: a model call, and a
//! message nobody needed. This gate keeps the second one out: it is counted,
//! and the PM reads one line about it with its next real turn.
//!
//! Only notes listed in [`Kind`] are ever held back, and only when all of
//! these hold:
//!
//! - the very same note (durations aside) woke the PM within [`DEDUPE_FOR`];
//! - the board (every ticket's status, owner and last change) and what waits
//!   on the person are as they were then;
//! - nothing else waits in the PM's briefing (an engine back, room on the
//!   disk, another finding);
//! - the PM has had no turn of another kind since (the person's message, an
//!   answer, a hand-in, a failure: [`Gate::forget`]).
//!
//! Everything else wakes the PM as before: the person's messages, answers and
//! approvals, blocked or failed work, hand-ins to accept, stops, routines,
//! errors and anything on a clock never come through here as a [`Kind`].
//!
//! What last woke the PM is kept in the squad's journal too ([`Store`],
//! `wake_gate_woke`): a hosted team's daemon restarts on an engine update or as
//! its machine wakes, and a gate kept only in memory let the first repeat after
//! every restart wake a cold PM over the same board (2026-12-07..09: 53
//! self-watch wakes, $2.52). A row that can't be read, or is older than
//! [`DEDUPE_FOR`], holds nothing back: the PM wakes, as it would have.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// How long a repeat of the same note over the same board is held back.
pub const DEDUPE_FOR: u64 = 6 * 3600;

/// The start of the line the PM reads about held-back notes.
pub const DIGEST_PREFIX: &str = "Status notes held back since your last turn";

/// The status notes the gate may hold back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    /// The squad's self-watch (`crate::health`): idle board, stalled work.
    SelfWatch,
    /// What has waited on the person for hours (`crate::importance::stale_message`).
    WaitingOnPerson,
}

impl Kind {
    /// Which held-back kind `text` is, by the tag equipe opens it with.
    pub fn of(text: &str) -> Option<Kind> {
        let t = text.trim_start();
        if t.starts_with("[equipe self-watch]") {
            Some(Kind::SelfWatch)
        } else if t.starts_with("[Waiting on the person") {
            Some(Kind::WaitingOnPerson)
        } else {
            None
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::SelfWatch => "self-watch",
            Kind::WaitingOnPerson => "waiting on the person",
        }
    }

    /// Its key in the journal's `wake_gate_woke`.
    pub fn code(self) -> &'static str {
        match self {
            Kind::SelfWatch => "self_watch",
            Kind::WaitingOnPerson => "waiting_person",
        }
    }

    fn from_code(code: &str) -> Option<Kind> {
        [Kind::SelfWatch, Kind::WaitingOnPerson].into_iter().find(|k| k.code() == code)
    }
}

/// `text` with its durations taken out ("for 31m", "waited 2h", "3d"):
/// the same note an hour on is the same note.
pub fn normalized(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() && (i == 0 || !chars[i - 1].is_alphanumeric()) {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            // A duration: digits, one unit letter, then no more letters ("31m", "2h", "3d", "45s").
            let unit = chars.get(j).is_some_and(|c| matches!(c, 'm' | 'h' | 'd' | 's'));
            let ends = chars.get(j + 1).is_none_or(|c| !c.is_alphanumeric());
            if unit && ends {
                out.push('#');
                i = j + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// A fingerprint of what the PM acts on: any change makes the next note news.
/// FNV-1a, the same from build to build (std's hasher may change with the
/// compiler), so a print kept in the journal still matches after an engine update.
pub fn fingerprint<T: Hash>(parts: &T) -> u64 {
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    parts.hash(&mut h);
    h.finish()
}

struct Fnv(u64);

impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// What last woke a squad's PM for one [`Kind`]: the note's print, the
/// board's, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Woke {
    pub note: u64,
    pub board: u64,
    pub at: u64,
}

/// Where a squad's [`Woke`] rows outlive the daemon: its journal. Every call
/// may fail; the gate then goes by what it has in memory, and a row it
/// couldn't read holds nothing back.
pub trait Store {
    fn load(&self) -> Result<Vec<(String, String, String, u64)>, String>;
    fn save(&self, kind: Kind, woke: Woke) -> Result<(), String>;
    fn clear(&self) -> Result<(), String>;
}

impl Store for crate::journal::Journal {
    fn load(&self) -> Result<Vec<(String, String, String, u64)>, String> {
        self.wake_gate_woke().map_err(|e| e.to_string())
    }

    fn save(&self, kind: Kind, woke: Woke) -> Result<(), String> {
        self.set_wake_gate_woke(kind.code(), &hex(woke.note), &hex(woke.board), woke.at, woke.at.saturating_sub(DEDUPE_FOR)).map_err(|e| e.to_string())
    }

    fn clear(&self) -> Result<(), String> {
        self.clear_wake_gate_woke().map_err(|e| e.to_string())
    }
}

/// A print as the journal keeps it: 16 hex digits, every bit of the `u64` (SQLite's integers are signed).
fn hex(print: u64) -> String {
    format!("{print:016x}")
}

/// A kept row read back, or `None` for one that doesn't read whole — or claims a time after `now`.
fn read_row((kind, note, board, at): &(String, String, String, u64), now: u64) -> Option<(Kind, Woke)> {
    let kind = Kind::from_code(kind)?;
    let print = |t: &str| (t.len() == 16).then(|| u64::from_str_radix(t, 16).ok()).flatten();
    Some((kind, Woke { note: print(note)?, board: print(board)?, at: Some(*at).filter(|at| *at <= now)? }))
}

/// What the gate decided about one note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Wake the PM, as before.
    Wake,
    /// Held back: the PM's briefing line now reads `digest`.
    Skip { digest: String },
}

/// The gate's memory, per squad: what last woke the PM, by kind, and what
/// was held back since its last turn. What woke it is also kept in the
/// squad's [`Store`] and read back once per squad after a restart; what was
/// held back lives in the PM's briefing, which the daemon keeps itself.
#[derive(Debug, Default)]
pub struct Gate {
    woke: HashMap<(String, Kind), Woke>,
    held: HashMap<String, BTreeMap<Kind, u32>>,
    /// The squads whose kept rows were read back (or found unreadable) since this gate began.
    hydrated: HashSet<String>,
}

impl Gate {
    /// Whether `text`, about to wake `squad`'s PM over a board fingerprinted
    /// `board`, wakes it. `news`: something else waits for the PM to read
    /// (its briefing) — it wakes, whatever the note. `store`: the squad's
    /// journal, read once for what woke the PM before a restart and told of
    /// every wake. A store that fails only costs the hold: the PM wakes.
    pub fn check(&mut self, squad: &str, text: &str, board: u64, news: bool, now: u64, store: Option<&dyn Store>) -> Decision {
        let Some(kind) = Kind::of(text) else { return Decision::Wake };
        self.hydrate(squad, now, store);
        let note = fingerprint(&normalized(text));
        let key = (squad.to_owned(), kind);
        let repeat = !news && self.woke.get(&key).is_some_and(|w| w.note == note && w.board == board && now.saturating_sub(w.at) < DEDUPE_FOR);
        if !repeat {
            let woke = Woke { note, board, at: now };
            self.woke.insert(key, woke);
            if let Some(Err(err)) = store.map(|s| s.save(kind, woke)) {
                crate::daemon_log!("equipe: {squad}: the PM's {} wake wasn't kept: {err}", kind.label());
            }
            return Decision::Wake;
        }
        let held = self.held.entry(squad.to_owned()).or_default();
        *held.entry(kind).or_default() += 1;
        Decision::Skip { digest: digest(held) }
    }

    /// What woke `squad`'s PM before this gate began, from its store, once: a row
    /// already in memory (newer) stays, a row that doesn't read is left out.
    fn hydrate(&mut self, squad: &str, now: u64, store: Option<&dyn Store>) {
        let Some(store) = store else { return };
        if !self.hydrated.insert(squad.to_owned()) {
            return;
        }
        match store.load() {
            Ok(rows) => {
                for (kind, woke) in rows.iter().filter_map(|row| read_row(row, now)) {
                    self.woke.entry((squad.to_owned(), kind)).or_insert(woke);
                }
            }
            Err(err) => crate::daemon_log!("equipe: {squad}: the PM's kept wakes weren't read, so the next note wakes it: {err}"),
        }
    }

    /// The PM took a turn: what was held back was read with it.
    pub fn read(&mut self, squad: &str) {
        self.held.remove(squad);
    }

    /// The PM took a turn of another kind (the person, an answer, a hand-in):
    /// the next note wakes it whatever it says — after a restart too, so the
    /// squad's kept rows go with it.
    pub fn forget(&mut self, squad: &str, store: Option<&dyn Store>) {
        self.woke.retain(|(s, _), _| s != squad);
        // Nothing kept is read back over this: what it said no longer holds.
        self.hydrated.insert(squad.to_owned());
        if let Some(Err(err)) = store.map(Store::clear) {
            crate::daemon_log!("equipe: {squad}: the PM's kept wakes weren't cleared: {err}");
        }
        self.read(squad);
    }
}

/// The one line the PM reads about what was held back.
pub fn digest(held: &BTreeMap<Kind, u32>) -> String {
    let parts: Vec<String> = held.iter().map(|(k, n)| format!("{} ×{n}", k.label())).collect();
    format!(
        "{DIGEST_PREFIX}, the board and the waits unchanged: {}. You already saw these; act only on what changed.",
        parts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: &str = "[equipe self-watch] Nothing has run for 31m while 4 tickets wait to be done. They wait on: T-62 \"Gallery\" (in progress, holds 2).";

    #[test]
    fn kinds_by_tag() {
        assert_eq!(Kind::of(IDLE), Some(Kind::SelfWatch));
        assert_eq!(Kind::of("[Waiting on the person · 3h+] These have waited"), Some(Kind::WaitingOnPerson));
        for never in [
            "[Stopped by the person] T-3",
            "[equipe: handed-in work still waits for your review: T-4]",
            "[Stale waits · 21]",
            "[Routine · Weekly report]",
            "[equipe: T-9 couldn't start for kai: build failed. Settle it now]",
            "Can you change the headline?",
        ] {
            assert_eq!(Kind::of(never), None, "{never}");
        }
    }

    #[test]
    fn durations_are_not_news() {
        let later = IDLE.replace("31m", "2h");
        assert_eq!(normalized(IDLE), normalized(&later));
        // Ticket numbers and counts are.
        assert_ne!(normalized(IDLE), normalized(&IDLE.replace("T-62", "T-63")));
        assert_ne!(normalized(IDLE), normalized(&IDLE.replace("4 tickets", "5 tickets")));
        assert_ne!(normalized(IDLE), normalized(&IDLE.replace("holds 2", "holds 3")));
    }

    #[test]
    fn a_repeat_over_the_same_board_is_held_once_then_counted() {
        let mut g = Gate::default();
        assert_eq!(g.check("s", IDLE, 1, false, 0, None), Decision::Wake);
        let Decision::Skip { digest } = g.check("s", &IDLE.replace("31m", "1h"), 1, false, 1800, None) else { panic!() };
        assert!(digest.contains("self-watch ×1"), "{digest}");
        let Decision::Skip { digest } = g.check("s", IDLE, 1, false, 3600, None) else { panic!() };
        assert!(digest.contains("self-watch ×2"), "{digest}");
        // Another squad is its own.
        assert_eq!(g.check("t", IDLE, 1, false, 3600, None), Decision::Wake);
    }

    #[test]
    fn anything_changed_wakes() {
        let mut g = Gate::default();
        assert_eq!(g.check("s", IDLE, 1, false, 0, None), Decision::Wake);
        assert_eq!(g.check("s", IDLE, 2, false, 60, None), Decision::Wake, "the board moved");
        assert_eq!(g.check("s", &IDLE.replace("T-62", "T-70"), 2, false, 120, None), Decision::Wake, "the note says something new");
        assert_eq!(g.check("s", &IDLE.replace("T-62", "T-70"), 2, false, 120 + DEDUPE_FOR, None), Decision::Wake, "long enough ago");
        assert_eq!(g.check("s", &IDLE.replace("T-62", "T-70"), 2, true, 125 + DEDUPE_FOR, None), Decision::Wake, "news waits for the PM");
        g.forget("s", None);
        assert_eq!(g.check("s", &IDLE.replace("T-62", "T-70"), 2, false, 130 + DEDUPE_FOR, None), Decision::Wake, "the PM had another turn");
    }

    #[test]
    fn notes_outside_the_kinds_always_wake() {
        let mut g = Gate::default();
        let hand_in = "[equipe: handed-in work still waits for your review: T-4 \"Hero\"]";
        for at in 0..5 {
            assert_eq!(g.check("s", hand_in, 1, false, at * 60, None), Decision::Wake);
        }
    }

    #[test]
    fn digest_counts_by_kind_and_clears_when_read() {
        let mut g = Gate::default();
        let waits = "[Waiting on the person · 3h+] These have waited on the person 3h or more:\n- T-5 Domain";
        g.check("s", IDLE, 1, false, 0, None);
        g.check("s", waits, 1, false, 0, None);
        g.check("s", IDLE, 1, false, 10, None);
        let Decision::Skip { digest } = g.check("s", waits, 1, false, 20, None) else { panic!() };
        assert!(digest.starts_with(DIGEST_PREFIX));
        assert!(digest.contains("self-watch ×1, waiting on the person ×1"), "{digest}");
        g.read("s");
        let Decision::Skip { digest } = g.check("s", IDLE, 1, false, 30, None) else { panic!() };
        assert!(digest.contains("self-watch ×1") && !digest.contains("waiting"), "{digest}");
    }

    fn journal() -> (crate::journal::Journal, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("equipe-wake-gate-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (crate::journal::Journal::open(&dir.join("squad.db")).unwrap(), dir)
    }

    const WAITS: &str = "[Waiting on the person · 3h+] These have waited on the person 3h or more:\n- T-5 Domain";

    #[test]
    fn a_daemon_restart_within_the_window_still_holds_back_a_repeat_over_the_same_board() {
        let (j, dir) = journal();
        let t0 = 1_000_000;
        let mut before = Gate::default();
        assert_eq!(before.check("s", IDLE, 7, false, t0, Some(&j)), Decision::Wake);
        assert_eq!(before.check("s", WAITS, 7, false, t0, Some(&j)), Decision::Wake);
        drop(before);
        // The daemon restarts: a new gate, the same journal.
        let mut after = Gate::default();
        assert!(matches!(after.check("s", &IDLE.replace("31m", "3h"), 7, false, t0 + 3 * 3600, Some(&j)), Decision::Skip { .. }), "self-watch held after the restart");
        assert!(matches!(after.check("s", WAITS, 7, false, t0 + 3 * 3600, Some(&j)), Decision::Skip { .. }), "waiting-on-the-person held after the restart");
        // The board moved: news, after a restart too.
        let mut moved = Gate::default();
        assert_eq!(moved.check("s", IDLE, 8, false, t0 + 3 * 3600, Some(&j)), Decision::Wake, "the board changed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_turn_of_another_kind_clears_what_was_kept_and_old_or_unreadable_rows_hold_nothing() {
        let (j, dir) = journal();
        let t0 = 1_000_000;
        let mut g = Gate::default();
        assert_eq!(g.check("s", IDLE, 7, false, t0, Some(&j)), Decision::Wake);
        // The person spoke to the PM: the next note wakes it, after a restart too.
        g.forget("s", Some(&j));
        assert!(j.wake_gate_woke().unwrap().is_empty(), "cleared in the journal");
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 60, Some(&j)), Decision::Wake, "no kept row after forget");
        // Past the window the kept row holds nothing back.
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 60 + DEDUPE_FOR, Some(&j)), Decision::Wake, "expired");
        // A row that doesn't read (or claims a later time) wakes the PM.
        j.set_wake_gate_woke("self_watch", "not-hex", &hex(7), t0, 0).unwrap();
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 60, Some(&j)), Decision::Wake, "unreadable");
        j.set_wake_gate_woke("self_watch", &hex(fingerprint(&normalized(IDLE))), &hex(7), t0 + 10_000, 0).unwrap();
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 60, Some(&j)), Decision::Wake, "from the future");
        let _ = std::fs::remove_dir_all(dir);
    }

    struct Broken;

    impl Store for Broken {
        fn load(&self) -> Result<Vec<(String, String, String, u64)>, String> {
            Err("disk I/O error".into())
        }
        fn save(&self, _: Kind, _: Woke) -> Result<(), String> {
            Err("disk I/O error".into())
        }
        fn clear(&self) -> Result<(), String> {
            Err("disk I/O error".into())
        }
    }

    #[test]
    fn a_store_that_fails_wakes_the_pm_and_the_gate_goes_by_memory() {
        let mut g = Gate::default();
        assert_eq!(g.check("s", IDLE, 1, false, 0, Some(&Broken)), Decision::Wake);
        assert!(matches!(g.check("s", IDLE, 1, false, 60, Some(&Broken)), Decision::Skip { .. }), "memory still holds the repeat");
        assert_eq!(Gate::default().check("s", IDLE, 1, false, 60, Some(&Broken)), Decision::Wake, "nothing read back: it wakes");
    }

    #[test]
    fn prints_are_the_same_from_build_to_build() {
        // FNV-1a of `abc` and the 0xff that ends a hashed str (worked out apart from this code): a print kept in
        // the journal must match after an engine update.
        assert_eq!(fingerprint(&"abc"), 0xfc18_2483_ee08_06dc);
        assert_eq!(read_row(&("self_watch".into(), hex(u64::MAX), hex(1), 5), 5), Some((Kind::SelfWatch, Woke { note: u64::MAX, board: 1, at: 5 })), "every bit of the print survives");
    }
}
