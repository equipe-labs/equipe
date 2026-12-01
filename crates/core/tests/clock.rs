//! The runtime on a clock a test moves by hand ([`runtime::start_with_clock`]):
//! a day of a routine's life — saved, the machine's wake named for it, due,
//! missed for hours and let go to its next run — in milliseconds, without
//! sleeping, back-dating what the squad keeps, or any engine running.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use equipe_core::clock::FakeClock;
use equipe_core::next_wake::MARGIN;
use equipe_core::protocol::routines::{Routine, Schedule};
use equipe_core::protocol::{Command, Event};
use equipe_core::routines::LATE;
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use tokio::sync::mpsc::UnboundedReceiver;

/// Monday 2026-10-19, 08:07 UTC: seven minutes past a quarter hour, so a
/// 9:00 in any time zone (all are whole quarter hours off UTC) is more than
/// [`MARGIN`] away.
const MONDAY: u64 = 1_792_396_800 + 7 * 60;
const DAY: u64 = 24 * 60 * 60;

fn scratch(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-clock-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn config(home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        // No member is started: no engine is ever run.
        claude_binary: "/nonexistent/claude".into(),
        codex_binary: "/nonexistent/codex".into(),
        persist: false,
        retention_days: 90,
        equipe_binary: None,
        npx: None,
        design_path: None,
        mac: Box::new(equipe_core::desktop::ThisMac),
        suggest: false,
        browser_host: false,
        person_home: Some(home.join("person")),
        lang: equipe_core::i18n::Lang::En,
        nemotron: None,
        watch_disk: false,
    }
}

const TITLE: &str = "Morning check";

/// The test's routine, among any the squad has of its own.
fn ours(routines: &[Routine]) -> &Routine {
    routines.iter().find(|r| r.title == TITLE).expect("the routine saved")
}

async fn routines_changed(events: &mut UnboundedReceiver<Event>) -> Routine {
    let wait = async {
        while let Some(event) = events.recv().await {
            if let Event::RoutinesChanged { routines, .. } = event {
                return ours(&routines).clone();
            }
        }
        panic!("the runtime stopped");
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the routines were told")
}

async fn next_run(handle: &Handle) -> u64 {
    ours(&handle.snapshot("acme").await.routines).next_run.expect("a routine on has a next run")
}

#[tokio::test]
async fn a_routines_day_passes_on_a_clock_moved_by_hand() {
    let home = scratch("home");
    squads::create_without_project(&home, "acme").unwrap();
    let clock = FakeClock::at(MONDAY);
    let (handle, mut events) = runtime::start_with_clock(config(&home), Arc::new(clock.clone()));

    // Saved: its next run is the next 9:00 after the clock's now, not the system's.
    let routine = Routine { id: 0, title: TITLE.into(), prompt: "Look at last night's errors".into(), when: Schedule::Daily { hour: 9, minute: 0 }, on: true, last_run: None, next_run: None };
    handle.send(Command::SaveRoutine { squad: "acme".into(), routine });
    let saved = routines_changed(&mut events).await;
    let first = saved.next_run.unwrap();
    assert!((MONDAY + MARGIN..=MONDAY + DAY).contains(&first), "the next 9:00 after the clock's Monday: {first}");
    // The machine is asked to be up for it, a few minutes early, by the same clock.
    assert_eq!(handle.snapshot("acme").await.next_wake_at, Some(first - MARGIN));

    // A minute before it, the minute tick leaves it be.
    clock.set(first - 60);
    handle.minute_now().await;
    assert_eq!(next_run(&handle).await, first, "not due yet");

    // Due, with no PM to hand it to: it stays due, to be run once there is one.
    clock.set(first);
    handle.minute_now().await;
    assert_eq!(next_run(&handle).await, first, "due, kept for a PM");

    // Missed for longer than a run may be late: let go, on to its next 9:00.
    clock.set(first + LATE + 1);
    handle.minute_now().await;
    let let_go = routines_changed(&mut events).await;
    let second = let_go.next_run.unwrap();
    assert!(second > first + LATE + 1 && second <= first + LATE + 1 + DAY, "the next 9:00 after the clock's now: {second}");
    assert_eq!(let_go.last_run, None, "skipped, not run");
    assert_eq!(handle.snapshot("acme").await.next_wake_at, Some(second - MARGIN));
    handle.shutdown().await;
}
