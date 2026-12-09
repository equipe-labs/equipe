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
//! self-watch wakes, $2.52). A kept row holds nothing back — the PM wakes, as it
//! would have — when it can't be read, is older than [`DEDUPE_FOR`], or the
//! PM's last turn of another kind began at or after it — kept apart from these
//! rows as that turn begins ([`Store::note_real_turn`]) and again as it ends
//! ([`Store::last_real_turn`]) — or that can't be told: clearing the rows as
//! that turn began may have failed, and the daemon may have stopped before it
//! ended.

use std::collections::{BTreeMap, HashMap, HashSet};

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

/// A fingerprint of what the PM acts on, FNV-1a over bytes laid out here, field by field — never by `Hash`, whose
/// bytes std may change — so a print kept in the journal still matches after an engine update: a `u64` as its 8
/// little-endian bytes, a string as its length (a `u64`) and its UTF-8, a list as its length and then its items, an
/// absent value as `0` and a present one as `1` and then it. Any change makes the next note news.
#[derive(Debug, Clone, Copy)]
pub struct Print(u64);

impl Default for Print {
    fn default() -> Self {
        Print(0xcbf2_9ce4_8422_2325)
    }
}

impl Print {
    fn bytes(mut self, bytes: &[u8]) -> Self {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
        self
    }

    pub fn u64(self, v: u64) -> Self {
        self.bytes(&v.to_le_bytes())
    }

    pub fn str(self, s: &str) -> Self {
        self.u64(s.len() as u64).bytes(s.as_bytes())
    }

    pub fn opt_str(self, s: Option<&str>) -> Self {
        match s {
            None => self.bytes(&[0]),
            Some(s) => self.bytes(&[1]).str(s),
        }
    }

    pub fn opt_u64(self, v: Option<u64>) -> Self {
        match v {
            None => self.bytes(&[0]),
            Some(v) => self.bytes(&[1]).u64(v),
        }
    }

    /// A list's length, before its items.
    pub fn len(self, n: usize) -> Self {
        self.u64(n as u64)
    }

    pub fn finish(self) -> u64 {
        self.0
    }
}

/// A note's print: its text with durations taken out ([`normalized`]).
pub fn note_print(text: &str) -> u64 {
    Print::default().str(&normalized(text)).finish()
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
    /// The PM's turn of another kind begins at `at`: kept before [`Self::clear`] is tried, in a write of its own.
    fn note_real_turn(&self, at: u64) -> Result<(), String>;
    /// When the PM's last turn of another kind than these notes began, as kept apart from these rows: a row from
    /// before it no longer holds, whether or not [`Self::clear`] went through.
    fn last_real_turn(&self) -> Result<Option<u64>, String>;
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

    fn note_real_turn(&self, at: u64) -> Result<(), String> {
        self.note_real_pm_turn(at).map_err(|e| e.to_string())
    }

    fn last_real_turn(&self) -> Result<Option<u64>, String> {
        self.last_real_pm_turn().map_err(|e| e.to_string())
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
        let note = note_print(text);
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
    /// already in memory (newer) stays; a row that doesn't read, or that the PM's
    /// last turn of another kind began at or after, is left out — all of them when
    /// that turn can't be told.
    fn hydrate(&mut self, squad: &str, now: u64, store: Option<&dyn Store>) {
        let Some(store) = store else { return };
        if !self.hydrated.insert(squad.to_owned()) {
            return;
        }
        let rows = match store.load() {
            Ok(rows) => rows,
            Err(err) => return crate::daemon_log!("equipe: {squad}: the PM's kept wakes weren't read, so the next note wakes it: {err}"),
        };
        let real = match store.last_real_turn() {
            Ok(real) => real,
            Err(err) => return crate::daemon_log!("equipe: {squad}: the PM's last turn couldn't be told, so its kept wakes hold nothing back: {err}"),
        };
        for (kind, woke) in rows.iter().filter_map(|row| read_row(row, now)) {
            if real.is_some_and(|r| r >= woke.at) {
                continue;
            }
            self.woke.entry((squad.to_owned(), kind)).or_insert(woke);
        }
    }

    /// The PM took a turn: what was held back was read with it.
    pub fn read(&mut self, squad: &str) {
        self.held.remove(squad);
    }

    /// The PM took a turn of another kind (the person, an answer, a hand-in) at
    /// `now`: the next note wakes it whatever it says — after a restart too, so
    /// the turn is kept as it begins and the squad's kept rows go with it.
    pub fn forget(&mut self, squad: &str, now: u64, store: Option<&dyn Store>) {
        self.woke.retain(|(s, _), _| s != squad);
        // Nothing kept is read back over this: what it said no longer holds.
        self.hydrated.insert(squad.to_owned());
        if let Some(store) = store {
            if let Err(err) = store.note_real_turn(now) {
                crate::daemon_log!("equipe: {squad}: the PM's turn wasn't kept as it began: {err}");
            }
            if let Err(err) = store.clear() {
                crate::daemon_log!("equipe: {squad}: the PM's kept wakes weren't cleared: {err}");
            }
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
        g.forget("s", 0, None);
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
        g.forget("s", t0 + 30, Some(&j));
        assert!(j.wake_gate_woke().unwrap().is_empty(), "cleared in the journal");
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 60, Some(&j)), Decision::Wake, "no kept row after forget");
        // Past the window the kept row holds nothing back.
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 60 + DEDUPE_FOR, Some(&j)), Decision::Wake, "expired");
        // A row that doesn't read (or claims a later time) wakes the PM.
        j.set_wake_gate_woke("self_watch", "not-hex", &hex(7), t0, 0).unwrap();
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 60, Some(&j)), Decision::Wake, "unreadable");
        j.set_wake_gate_woke("self_watch", &hex(note_print(IDLE)), &hex(7), t0 + 10_000, 0).unwrap();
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
        fn note_real_turn(&self, _: u64) -> Result<(), String> {
            Err("disk I/O error".into())
        }
        fn last_real_turn(&self) -> Result<Option<u64>, String> {
            Err("disk I/O error".into())
        }
    }

    /// The squad's journal, but clearing the gate's rows fails — as it may, apart from the turn's own record.
    struct ClearFails<'a>(&'a crate::journal::Journal);

    impl Store for ClearFails<'_> {
        fn load(&self) -> Result<Vec<(String, String, String, u64)>, String> {
            self.0.load()
        }
        fn save(&self, kind: Kind, woke: Woke) -> Result<(), String> {
            self.0.save(kind, woke)
        }
        fn clear(&self) -> Result<(), String> {
            Err("database is locked".into())
        }
        fn note_real_turn(&self, at: u64) -> Result<(), String> {
            self.0.note_real_turn(at)
        }
        fn last_real_turn(&self) -> Result<Option<u64>, String> {
            self.0.last_real_turn()
        }
    }

    fn pm_turn(j: &crate::journal::Journal, began: u64, status_notes: bool) {
        let turn = crate::retro::Turn { member: "pm".into(), role: crate::roles::PM.into(), ticket: None, began, ended: began + 30, outcome: "completed".into(), tokens: 1 };
        let row = j.record_turn_use(&turn, None).unwrap();
        if status_notes {
            j.mark_status_notes_turn(row).unwrap();
        }
    }

    #[test]
    fn after_a_restart_a_real_pm_turn_since_the_wake_lets_the_note_wake_even_when_clearing_failed() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let t0 = now - 3600;
        let (j, dir) = journal();
        let mut g = Gate::default();
        assert_eq!(g.check("s", IDLE, 7, false, t0, Some(&ClearFails(&j))), Decision::Wake);
        // The wake's own turn read only the note: it doesn't count.
        pm_turn(&j, t0 + 5, true);
        assert!(matches!(Gate::default().check("s", IDLE, 7, false, t0 + 60, Some(&j)), Decision::Skip { .. }), "control: the wake's own turn holds");
        // The person spoke to the PM; clearing the kept rows failed.
        g.forget("s", t0 + 120, Some(&ClearFails(&j)));
        assert_eq!(j.wake_gate_woke().unwrap().len(), 1, "the row is still there");
        pm_turn(&j, t0 + 120, false);
        // The daemon restarts: the kept row is older than the PM's real turn, so the note wakes it.
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 180, Some(&ClearFails(&j))), Decision::Wake);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_daemon_stopped_mid_turn_after_a_failed_clear_still_wakes_the_pm_on_the_next_note() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let t0 = now - 3600;
        let (j, dir) = journal();
        let mut g = Gate::default();
        assert_eq!(g.check("s", IDLE, 7, false, t0, Some(&ClearFails(&j))), Decision::Wake);
        // The person's turn begins; clearing fails; the daemon stops before the turn ends (no `turns` row).
        g.forget("s", t0 + 120, Some(&ClearFails(&j)));
        assert_eq!(j.wake_gate_woke().unwrap().len(), 1, "the row is still there");
        drop(g);
        // The journal opened again, as after a restart.
        let reopened = crate::journal::Journal::open(&dir.join("squad.db")).unwrap();
        assert_eq!(Gate::default().check("s", IDLE, 7, false, t0 + 150, Some(&reopened)), Decision::Wake, "the turn's start was kept");
        let _ = std::fs::remove_dir_all(dir);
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
        // Golden prints, worked out apart from this code (FNV-1a 64 over the bytes laid out as `Print` says): a print
        // kept in the journal must match after an engine update.
        assert_eq!(Print::default().str("abc").finish(), 0xc11a_b6d2_519b_c2b2);
        let board = Print::default()
            .len(2)
            .u64(62)
            .str("in progress")
            .opt_str(Some("kai"))
            .opt_u64(Some(1_765_000_000))
            .u64(63)
            .str("todo")
            .opt_str(None)
            .opt_u64(None)
            .len(1)
            .str("Domain")
            .len(1)
            .u64(5)
            .u64(1_764_990_000)
            .finish();
        assert_eq!(board, 0x9e19_1100_60ad_2f43, "a representative board");
        assert_eq!(read_row(&("self_watch".into(), hex(u64::MAX), hex(1), 5), 5), Some((Kind::SelfWatch, Woke { note: u64::MAX, board: 1, at: 5 })), "every bit of the print survives");
    }
}
