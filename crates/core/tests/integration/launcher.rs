//! The whole runtime on an engine in memory ([`runtime::start_with`] and a
//! [`FakeLauncher`]): a member's conversation streamed, resumed and kept in
//! the squad's journal, a turn that fails and the one after it, and a routine
//! a moved clock makes due — with no engine process, stand-in script or
//! waiting. Claude Code's path is one that doesn't exist, so anything that
//! went past the launcher would fail the test.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use equipe_core::clock::FakeClock;
use equipe_core::launcher::FakeLauncher;
use equipe_core::protocol::routines::{Routine, Schedule};
use equipe_core::protocol::{Access, Command, Engine, Event, SessionSpec, TurnOutcome};
use equipe_core::runtime::{self, Config, Handle, Seams};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use equipe_providers::claude_code::{Activity, Turn};
use equipe_providers::turn::{TurnResult, TurnUsage};
use tokio::sync::mpsc::UnboundedReceiver;

fn scratch(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-launcher-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn config(home: &Path, persist: bool) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        // Never run: every Claude Code turn and sign-in check goes to the launcher.
        claude_binary: "/nonexistent/claude".into(),
        codex_binary: "/nonexistent/codex".into(),
        persist,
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

fn on(fake: &FakeLauncher) -> Seams {
    Seams { launcher: Arc::new(fake.clone()), ..Seams::default() }
}

/// A Claude Code turn that answered `text` in conversation `session`.
fn answered(text: &str, session: &str, usage: Option<TurnUsage>) -> Turn {
    Turn { result: TurnResult { text: text.into(), status: "completed".into(), usage }, session_id: Some(session.into()) }
}

fn plain(cwd: &Path) -> SessionSpec {
    SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::ReadOnly, cwd: cwd.to_owned(), role: None, squad: None }
}

fn member(cwd: &Path, role: &str) -> SessionSpec {
    SessionSpec { engine: None, role: Some(role.into()), squad: Some("acme".into()), ..plain(cwd) }
}

/// Collect events until one matches, failing after a timeout.
async fn until(rx: &mut UnboundedReceiver<Event>, done: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut seen = Vec::new();
    let wait = async {
        while let Some(event) = rx.recv().await {
            let stop = done(&event);
            seen.push(event);
            if stop {
                return;
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(10), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
    seen
}

async fn add(handle: &Handle, events: &mut UnboundedReceiver<Event>, id: u64, spec: SessionSpec) {
    handle.send(Command::Start { session: id, spec });
    until(events, |e| matches!(e, Event::SessionStarted { session, .. } if *session == id)).await;
}

/// Say `text` to session `id`; the events up to its turn's end.
async fn say(handle: &Handle, events: &mut UnboundedReceiver<Event>, id: u64, text: &str) -> Vec<Event> {
    handle.send(Command::Submit { session: id, text: text.into(), about: None });
    until(events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == id)).await
}

fn deltas(seen: &[Event], id: u64) -> Vec<&str> {
    seen.iter().filter_map(|e| if let Event::TextDelta { session, text } = e { (*session == id).then_some(text.as_str()) } else { None }).collect()
}

fn ended(seen: &[Event]) -> (&TurnOutcome, Option<&equipe_core::protocol::Usage>) {
    seen.iter().rev().find_map(|e| if let Event::TurnEnded { outcome, usage, .. } = e { Some((outcome, usage.as_ref())) } else { None }).expect("the turn ended")
}

#[tokio::test]
async fn a_members_conversation_streams_resumes_and_is_kept_with_its_usage() {
    let home = scratch("home");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    let usage = TurnUsage { input_tokens: Some(1_200), output_tokens: Some(34), cache_read_tokens: Some(800), ..TurnUsage::default() };
    fake.answer(vec![Activity::Text("Hel".into()), Activity::Text("lo".into())], Ok(answered("Hello", "sess-a", Some(usage))));
    fake.answer(vec![Activity::Text("Still here".into())], Ok(answered("Still here", "sess-a", Some(TurnUsage { input_tokens: Some(1_500), output_tokens: Some(5), ..TurnUsage::default() }))));
    let (handle, mut events) = runtime::start_with(config(&home, true), on(&fake));
    add(&handle, &mut events, 1, member(&home, "engineer")).await;

    // The first turn: streamed to the screens as Claude Code said it, its usage at its end.
    let first = say(&handle, &mut events, 1, "What's on the board?").await;
    assert_eq!(deltas(&first, 1), ["Hel", "lo"]);
    let (outcome, used) = ended(&first);
    assert_eq!(*outcome, TurnOutcome::Completed);
    assert_eq!(used.map(|u| (u.input_tokens, u.output_tokens, u.cache_read_tokens)), Some((Some(1_200), Some(34), Some(800))));

    // The second goes on in the same Claude Code conversation.
    let second = say(&handle, &mut events, 1, "Anything else?").await;
    assert_eq!(deltas(&second, 1), ["Still here"]);
    let turns = fake.turns();
    assert_eq!(turns.len(), 2, "{turns:#?}");
    assert_eq!((turns[0].resume.as_deref(), turns[1].resume.as_deref()), (None, Some("sess-a")));
    assert!(turns[0].prompt.contains("What's on the board?") && turns[1].prompt.contains("Anything else?"), "{turns:#?}");
    assert!(turns.iter().all(|t| t.binary == "/nonexistent/claude" && t.cwd.starts_with(&home)), "{turns:#?}");

    // Both kept in the squad's journal, each with what it used (its total, input and output).
    handle.shutdown().await;
    let db = rusqlite::Connection::open(equipe_core::journal::squad_dir(&home, "acme").join("squad.db")).unwrap();
    let mut rows = db.prepare("SELECT role, outcome, engine, input, output, cache_read, tokens FROM turns ORDER BY rowid").unwrap();
    let kept: Vec<String> = rows
        .query_map([], |r| {
            let (role, outcome, engine): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let (input, output, cache_read, tokens): (Option<i64>, Option<i64>, Option<i64>, i64) = (r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?);
            Ok(format!("{role} {outcome} {engine} input={input:?} output={output:?} cache_read={cache_read:?} tokens={tokens}"))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        kept,
        [
            "engineer completed claude input=Some(1200) output=Some(34) cache_read=Some(800) tokens=1234",
            "engineer completed claude input=Some(1500) output=Some(5) cache_read=Some(0) tokens=1505",
        ]
    );
}

#[tokio::test]
async fn a_failed_turn_is_told_and_the_next_carries_on_the_same_conversation() {
    let home = scratch("home");
    let cwd = scratch("work");
    let fake = FakeLauncher::new();
    fake.answer(vec![], Ok(answered("Sure.", "sess-b", None)));
    fake.answer(vec![Activity::Text("Let me".into())], Err(equipe_providers::Error::Backend { message: "Overloaded".into(), code: None }));
    fake.answer(vec![], Ok(answered("Done now.", "sess-c", None)));
    let (handle, mut events) = runtime::start_with(config(&home, false), on(&fake));
    add(&handle, &mut events, 1, plain(&cwd)).await;

    // A turn that streams nothing is sent whole.
    let first = say(&handle, &mut events, 1, "Look at the logs").await;
    assert_eq!(deltas(&first, 1), ["Sure."]);

    // The engine fails mid-turn: the screens hear why, and the turn ends as failed.
    let failed = say(&handle, &mut events, 1, "And the tests?").await;
    assert!(failed.iter().any(|e| matches!(e, Event::Error { session: Some(1), message, .. } if message.contains("Overloaded"))), "{failed:#?}");
    assert_eq!(ended(&failed), (&TurnOutcome::Failed, None));

    // The session is free again, and its conversation is the one before the failure.
    let after = say(&handle, &mut events, 1, "Try again").await;
    assert_eq!((deltas(&after, 1), ended(&after).0), (vec!["Done now."], &TurnOutcome::Completed));
    let resumed: Vec<Option<String>> = fake.turns().into_iter().map(|t| t.resume).collect();
    assert_eq!(resumed, [None, Some("sess-b".into()), Some("sess-b".into())]);
    handle.shutdown().await;
}

/// Monday 2026-10-19, 08:07 UTC (as `tests/clock.rs` says why).
const MONDAY: u64 = 1_792_396_800 + 7 * 60;

#[tokio::test]
async fn a_routine_a_moved_clock_makes_due_runs_its_turn_in_memory() {
    let home = scratch("home");
    squads::create_without_project(&home, "acme").unwrap();
    let clock = FakeClock::at(MONDAY);
    let fake = FakeLauncher::new();
    let seams = Seams { clock: Arc::new(clock.clone()), launcher: Arc::new(fake.clone()) };
    let (handle, mut events) = runtime::start_with(config(&home, false), seams);
    add(&handle, &mut events, 1, member(&home, "pm")).await;

    let routine = Routine { id: 0, title: "Morning check".into(), prompt: "Look at last night's errors".into(), when: Schedule::Daily { hour: 9, minute: 0 }, on: true, last_run: None, next_run: None };
    handle.send(Command::SaveRoutine { squad: "acme".into(), routine });
    let saved = until(&mut events, |e| matches!(e, Event::RoutinesChanged { .. })).await;
    let Some(Event::RoutinesChanged { routines, .. }) = saved.last() else { unreachable!() };
    let due = routines.iter().find(|r| r.title == "Morning check").and_then(|r| r.next_run).expect("a next run");
    assert!(fake.turns().is_empty(), "nothing due yet: {:#?}", fake.turns());

    // Hours on, by hand: the routine is due, and the PM's turn on it runs on the engine in memory.
    fake.answer(vec![Activity::Text("Nothing failed overnight.".into())], Ok(answered("Nothing failed overnight.", "sess-pm", None)));
    clock.set(due);
    handle.minute_now().await;
    let ran = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert_eq!((deltas(&ran, 1), ended(&ran).0), (vec!["Nothing failed overnight."], &TurnOutcome::Completed));
    let turns = fake.turns();
    assert_eq!(turns.len(), 1, "{turns:#?}");
    assert!(turns[0].prompt.contains("Look at last night's errors"), "{}", turns[0].prompt);

    // Run once, and on to the next day's.
    let kept = handle.snapshot("acme").await.routines.into_iter().find(|r| r.title == "Morning check").unwrap();
    assert_eq!(kept.last_run, Some(due));
    assert!(kept.next_run.is_some_and(|next| next > due), "{kept:?}");
    handle.shutdown().await;
}
