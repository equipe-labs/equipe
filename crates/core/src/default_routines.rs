//! The weekly routines equipe adds by itself (the check-in a new squad starts
//! with, and the security check, marketing check, design review and retro a
//! role brings when it joins), as opposed to the routines a person made or
//! changed. On a hosted team each of them wakes the team's machine for a paid
//! turn nobody asked for, so the host can switch them off: the team's own file
//! ([`FILE`], `off` or `on`) wins over the fleet's environment ([`ENV`]), read
//! at each routine tick, so it changes without a restart. Off, the defaults
//! still `on` are turned off once (the person sees them off and may turn one
//! on again: then it is theirs and keeps running); on again, the ones the host
//! turned off come back. A routine the person made or saved is never touched.
//!
//! Whatever the switch, a default routine whose time passed while the machine
//! slept more than [`LATE`] ago is let go instead of run late: a person coming
//! back never finds the week's defaults all running at once.

use crate::i18n;
use crate::protocol::routines::Routine;
use crate::routines::{self, Clock, Due};

/// The fleet's switch for the default routines on hosted teams: `off` or `on`.
pub const ENV: &str = "EQUIPE_DEFAULT_ROUTINES";
/// The same switch for one team, in the team machine's home folder; it wins over [`ENV`].
pub const FILE: &str = ".equipe-default-routines";
/// A default routine missed by more than this is let go, never run late.
pub const LATE: u64 = 30 * 60;

/// The title keys of the routines equipe adds by itself.
const TITLES: [&str; 5] = [
    "routine.weekly_check_in.title",
    "routine.weekly_security.title",
    "routine.weekly_marketing.title",
    "routine.design_review.title",
    "routine.retro.title",
];

/// Whether the host switched the default routines off on this daemon: only on a hosted
/// team on equipe credits, never on a person's own machine.
pub fn host_off() -> bool {
    if !crate::cost_levers::credits_profile() {
        return false;
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    said_off(home.and_then(|h| std::fs::read_to_string(h.join(FILE)).ok()).as_deref(), std::env::var(ENV).ok().as_deref())
}

/// The switch as the file and the environment say it: the file when it says on or off,
/// else the environment, else on (nothing changes).
pub fn said_off(file: Option<&str>, env: Option<&str>) -> bool {
    let word = |v: &str| match v.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => Some(true),
        "1" | "on" | "true" | "yes" => Some(false),
        _ => None,
    };
    file.and_then(word).or_else(|| env.and_then(word)).unwrap_or(false)
}

/// Whether `title` is one of equipe's own routine titles, in any language.
pub fn default_title(title: &str) -> bool {
    let title = title.trim();
    !title.is_empty() && TITLES.iter().any(|key| i18n::every(key).iter().any(|t| t.trim() == title))
}

/// Whether `routine` is one equipe added by itself: one of the ids it marked (`marked`:
/// the design review's, the retro's) or one of its titles, and not one the person made
/// or saved (`person`).
pub fn is_default(routine: &Routine, marked: &[u32], person: &[u32]) -> bool {
    !person.contains(&routine.id) && (marked.contains(&routine.id) || default_title(&routine.title))
}

/// The host's switch applied to the squad's routines. Pure. `held`: the ids the host
/// turned off before. -> the routines, the ids it holds now, and whether anything changed.
pub fn apply(mut all: Vec<Routine>, off: bool, held: &[u32], marked: &[u32], person: &[u32], now: u64, clock: &impl Clock) -> (Vec<Routine>, Vec<u32>, bool) {
    let mut keep: Vec<u32> = held.iter().copied().filter(|id| all.iter().any(|r| r.id == *id)).collect();
    let mut changed = keep.len() != held.len();
    if off {
        for r in all.iter_mut() {
            if r.on && !keep.contains(&r.id) && is_default(r, marked, person) {
                r.on = false;
                keep.push(r.id);
                changed = true;
            }
        }
    } else {
        for r in all.iter_mut().filter(|r| keep.contains(&r.id)) {
            if !r.on && !person.contains(&r.id) {
                r.on = true;
                r.next_run = Some(routines::next_run(r.when, now, clock));
            }
        }
        changed |= !keep.is_empty();
        keep.clear();
    }
    (all, keep, changed)
}

/// What to do with `routine` at `now`: a default one missed by more than [`LATE`] is let go.
pub fn due(routine: &Routine, now: u64, default: bool) -> Due {
    match routines::due(routine, now) {
        Due::Run if default && routine.next_run.is_some_and(|at| now.saturating_sub(at) > LATE) => Due::Skip,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;
    use crate::protocol::routines::Schedule;
    use crate::routines::Utc;

    /// Monday 2026-10-19 08:00 UTC.
    const MON_8: u64 = 1_792_396_800;

    fn mine(id: u32, title: &str) -> Routine {
        Routine { id, title: title.into(), prompt: "Look at the shop's reviews".into(), when: Schedule::Weekly { weekday: 1, hour: 9, minute: 0 }, on: true, last_run: None, next_run: Some(MON_8 + 3600) }
    }

    fn squad() -> Vec<Routine> {
        let mut check_in = crate::heartbeat::weekly_check_in(Lang::Ko);
        check_in.next_run = Some(MON_8 + 3600);
        let mut security = crate::heartbeat::weekly_security_check(Lang::En, 2);
        security.next_run = Some(MON_8 + 3 * 86_400);
        let mut review = crate::design::review::routine(Lang::En, 3);
        review.title = "Design review (renamed)".into(); // marked by id, whatever its title
        vec![check_in, security, review, mine(4, "Monday reviews"), crate::retro::routine(Lang::Ja, 5)]
    }

    #[test]
    fn the_switch_reads_the_teams_file_over_the_fleets_environment_and_is_on_by_default() {
        assert!(!said_off(None, None));
        assert!(said_off(None, Some("off")));
        assert!(said_off(Some("off\n"), Some("on")));
        assert!(!said_off(Some("on"), Some("off")));
        assert!(said_off(Some("garbage"), Some("0")), "a file that says nothing leaves the fleet's word");
    }

    #[test]
    fn equipes_own_routines_are_known_in_every_language_and_the_persons_never_are() {
        assert!(default_title(&crate::heartbeat::weekly_check_in(Lang::En).title));
        assert!(default_title(&crate::heartbeat::weekly_check_in(Lang::Ko).title));
        assert!(default_title(&crate::retro::routine(Lang::De, 9).title));
        assert!(!default_title("Monday reviews"));
        let check_in = crate::heartbeat::weekly_check_in(Lang::En);
        assert!(is_default(&check_in, &[], &[]));
        assert!(!is_default(&check_in, &[], &[1]), "the person saved it: theirs");
        assert!(is_default(&mine(7, "Anything"), &[7], &[]), "marked by id");
    }

    #[test]
    fn off_turns_the_defaults_off_once_and_keeps_the_persons_routines() {
        let (all, held, changed) = apply(squad(), true, &[], &[3, 5], &[], MON_8, &Utc);
        assert!(changed);
        assert_eq!(held, vec![1, 2, 3, 5]);
        assert_eq!(all.iter().map(|r| (r.id, r.on)).collect::<Vec<_>>(), vec![(1, false), (2, false), (3, false), (4, true), (5, false)]);
        // Again: nothing more to do.
        let (again, held2, changed2) = apply(all.clone(), true, &held, &[3, 5], &[], MON_8, &Utc);
        assert!(!changed2);
        assert_eq!((again, held2), (all.clone(), held.clone()));
        // The person turns the check-in on again (they saved it): it stays on.
        let mut theirs = all.clone();
        theirs[0].on = true;
        let (kept, _, _) = apply(theirs, true, &held, &[3, 5], &[1], MON_8, &Utc);
        assert!(kept[0].on);
    }

    #[test]
    fn on_again_brings_back_only_what_the_host_turned_off() {
        let (off, held, _) = apply(squad(), true, &[], &[3, 5], &[], MON_8, &Utc);
        let mut off = off;
        off[3].on = false; // the person turned their own routine off meanwhile
        let (back, held2, changed) = apply(off, false, &held, &[3, 5], &[], MON_8, &Utc);
        assert!(changed);
        assert!(held2.is_empty());
        assert_eq!(back.iter().map(|r| (r.id, r.on)).collect::<Vec<_>>(), vec![(1, true), (2, true), (3, true), (4, false), (5, true)]);
        assert!(back[0].next_run.is_some_and(|at| at > MON_8), "its next run worked out again, never in the past");
        // Never switched: nothing changes.
        let (_, _, none) = apply(squad(), false, &[], &[3, 5], &[], MON_8, &Utc);
        assert!(!none);
    }

    #[test]
    fn a_default_missed_while_the_machine_slept_is_let_go_and_the_persons_runs_as_before() {
        let check_in = crate::heartbeat::weekly_check_in(Lang::En);
        let at = |next| Routine { next_run: Some(next), ..check_in.clone() };
        assert_eq!(due(&at(MON_8), MON_8 + 60, true), Due::Run, "on time (the machine was woken for it)");
        assert_eq!(due(&at(MON_8), MON_8 + LATE + 60, true), Due::Skip, "the person came back an hour later");
        assert_eq!(due(&at(MON_8), MON_8 + LATE + 60, false), Due::Run, "a person's routine keeps the usual six hours");
        assert_eq!(due(&at(MON_8 + 60), MON_8, true), Due::Wait);
    }
}
