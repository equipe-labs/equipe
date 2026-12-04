//! A conversation's prompt cache keeps one lifetime from its first turn on: the first turn ends before
//! its engine conversation has a name, and what it asked for is kept on that conversation all the same —
//! so the second turn asks for what the first wrote, whatever the member's other turns did. A desk
//! started over keeps the hour, and a new conversation's turn a daemon stop cut off still counts. On
//! equipe credits (`EQUIPE_AI=credits`, this binary's alone), on an engine in memory.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use equipe_core::launcher::FakeLauncher;
use equipe_core::protocol::{Access, Command, Engine, Event, SessionSpec};
use equipe_core::runtime::{self, Config, Handle, Seams};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use equipe_providers::claude_code::Turn;
use equipe_providers::turn::{TurnResult, TurnUsage};
use tokio::sync::mpsc::UnboundedReceiver;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("equipe-cache-ttl-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn config(home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        // Never run: every Claude Code turn goes to the launcher.
        claude_binary: "/nonexistent/claude".into(),
        codex_binary: "/nonexistent/codex".into(),
        persist: true,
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

/// A turn that answered, in conversation `session` if the engine named one, having written `write`
/// tokens to the cache, `long` of them for an hour.
fn answered(session: Option<&str>, write: u64, long: u64) -> Turn {
    let usage = TurnUsage { input_tokens: Some(10), output_tokens: Some(1), cache_write_tokens: Some(write), cache_write_long_tokens: Some(long), ..TurnUsage::default() };
    Turn { result: TurnResult { text: "ok".into(), status: "completed".into(), usage: Some(usage) }, session_id: session.map(str::to_owned) }
}

/// [`answered`], its conversation's context at `used` of a `window`-token window.
fn answered_at(session: &str, write: u64, long: u64, used: u64, window: u64) -> Turn {
    let mut turn = answered(Some(session), write, long);
    if let Some(u) = turn.result.usage.as_mut() {
        u.context_tokens = Some(used);
        u.context_window = Some(window);
    }
    turn
}

async fn say(handle: &Handle, events: &mut UnboundedReceiver<Event>, text: &str) {
    handle.send(Command::Submit { session: 1, text: text.into(), about: None });
    let wait = async {
        while let Some(event) = events.recv().await {
            if matches!(event, Event::TurnEnded { session: 1, .. }) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the turn ended");
}

/// On equipe credits, set once for every test here before any runtime starts.
fn credits() {
    static SET: std::sync::Once = std::sync::Once::new();
    // SAFETY: each test calls this before it starts a runtime, and `Once` has the first set it before any returns.
    SET.call_once(|| unsafe { std::env::set_var("EQUIPE_AI", "credits") });
}

fn spec(home: &Path) -> SessionSpec {
    SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: home.to_owned(), role: Some("engineer".into()), squad: Some("acme".into()) }
}

fn squad_db(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(equipe_core::journal::squad_dir(home, "acme").join("squad.db")).unwrap()
}

/// How conversation `session`'s cache is kept: its lifetime and whether its turn is still open.
fn kept(home: &Path, session: &str) -> Option<(String, i64)> {
    use rusqlite::OptionalExtension as _;
    squad_db(home).query_row("SELECT ttl, open FROM cache_ttl WHERE session = ?1", [session], |r| Ok((r.get(0)?, r.get(1)?))).optional().unwrap()
}

/// Until desk 1's resume handle is `session`: `TurnEnded` is published as the turn task ends, before the
/// runtime keeps what the turn named, so a command sent on that event alone could land before it.
async fn named(home: &Path, session: &str) {
    let kept = || squad_db(home).query_row("SELECT engine_session FROM sessions WHERE id = 1", [], |r| r.get::<_, Option<String>>(0)).ok().flatten();
    let wait = async {
        while kept().as_deref() != Some(session) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the turn's conversation was kept");
}

fn ttl(turn: &equipe_core::launcher::SeenTurn) -> Option<&str> {
    turn.env.iter().find(|(k, _)| k == "CLAUDE_CODE_PROMPT_CACHE_TTL").map(|(_, v)| v.as_str())
}

#[tokio::test]
async fn a_conversations_second_turn_asks_for_the_cache_lifetime_its_first_turn_kept() {
    credits();
    let home = scratch("home");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    // A turn that names no conversation and wrote for 5 minutes: the member's next turn, right after, keeps 5 minutes.
    fake.answer(vec![], Ok(answered(None, 100, 0)));
    // The conversation's first turn: asks for 5 minutes — while the engine reports an hour's write, so the
    // member's last turn (the fallback for a conversation with nothing kept) would say an hour.
    fake.answer(vec![], Ok(answered(Some("sess-a"), 100, 100)));
    fake.answer(vec![], Ok(answered(Some("sess-a"), 0, 0)));
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    let spec = SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::ReadOnly, cwd: home.clone(), role: Some("engineer".into()), squad: Some("acme".into()) };
    handle.send(Command::Start { session: 1, spec: SessionSpec { engine: None, ..spec } });
    for text in ["one", "two", "three"] {
        say(&handle, &mut events, text).await;
    }
    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, None, Some("sess-a")]);
    assert_eq!(turns.iter().map(ttl).collect::<Vec<_>>(), [Some("1h"), Some("5m"), Some("5m")], "the second turn of sess-a reads what its first wrote");

    // Kept on the conversation as its first turn ended, though it had no name until after; and that turn is named too.
    handle.shutdown().await;
    let db = rusqlite::Connection::open(equipe_core::journal::squad_dir(&home, "acme").join("squad.db")).unwrap();
    let kept: (String, i64) = db.query_row("SELECT ttl, open FROM cache_ttl WHERE session = 'sess-a'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(kept, ("5m".to_owned(), 0));
    let named: Vec<Option<String>> = db.prepare("SELECT session FROM turns ORDER BY rowid").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(named, [None, Some("sess-a".to_owned()), Some("sess-a".to_owned())]);
}

/// The member's turn just wrote for 5 minutes; then its desk is started over (as after an hour away, or
/// asked). The new conversation keeps the hour: on 5 minutes, its next wake 6 to 59 minutes on would find
/// it gone and write it all again at the hour's price.
#[tokio::test]
async fn a_desk_started_over_keeps_the_hour_whatever_the_members_last_turn_wrote() {
    credits();
    let home = scratch("refresh");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    fake.answer(vec![], Ok(answered(Some("sess-a"), 100, 0)));
    fake.answer(vec![], Ok(answered(Some("sess-b"), 100, 100)));
    fake.answer(vec![], Ok(answered(Some("sess-b"), 0, 0)));
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: spec(&home) });
    say(&handle, &mut events, "one").await;
    named(&home, "sess-a").await;
    handle.send(Command::Refresh { session: 1, summary: false });
    say(&handle, &mut events, "two").await;
    assert_eq!(kept(&home, "fresh:1"), None, "over with the turn that wrote it");
    say(&handle, &mut events, "three").await;
    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, None, Some("sess-b")], "started over at the second");
    assert_eq!(turns.iter().map(ttl).collect::<Vec<_>>(), [Some("1h"), Some("1h"), Some("1h")], "the conversation started over keeps the hour, and its next turn reads it");
    handle.shutdown().await;
    assert_eq!(kept(&home, "fresh:1"), None, "nothing left");
}

/// A desk started over, and its daemon stopped mid-turn — before the engine named the new conversation,
/// so no conversation of its own was kept. What that turn asked for is kept as it began, and the desk's
/// next turn (a new conversation again, on the next daemon) asks for the same while it may still be there.
#[test]
fn a_new_conversations_turn_cut_off_by_a_daemon_stop_still_counts() {
    credits();
    let home = scratch("cut");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    fake.answer(vec![], Ok(answered(Some("sess-a"), 100, 0)));
    fake.hold();
    fake.answer(vec![], Ok(answered(Some("sess-c"), 100, 100)));
    fake.answer(vec![], Ok(answered(Some("sess-c"), 0, 0)));
    let daemon = || tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    // The first daemon, gone mid-turn: none of the turn's end is seen.
    let first = daemon();
    first.block_on(async {
        let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
        handle.send(Command::Start { session: 1, spec: spec(&home) });
        say(&handle, &mut events, "one").await;
        named(&home, "sess-a").await;
        handle.send(Command::Refresh { session: 1, summary: false });
        handle.send(Command::Submit { session: 1, text: "two".into(), about: None });
        let started = async {
            while fake.turns().len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), started).await.expect("the second turn started");
    });
    first.shutdown_background();
    assert_eq!(kept(&home, "fresh:1"), Some(("1h".to_owned(), 1)), "kept as it began, though the engine never named it");
    // The next daemon.
    let next = daemon();
    next.block_on(async {
        let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
        handle.send(Command::Start { session: 1, spec: spec(&home) });
        say(&handle, &mut events, "three").await;
        // The engine's name for that conversation is kept as its turn ends; the next turn resumes it only after.
        named(&home, "sess-c").await;
        say(&handle, &mut events, "four").await;
        handle.shutdown().await;
    });
    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, None, None, Some("sess-c")]);
    assert_eq!(turns.iter().map(ttl).collect::<Vec<_>>(), [Some("1h"), Some("1h"), Some("1h"), Some("1h")], "after the cut turn, what it asked for — not the member's 5-minute turn before it");
    assert_eq!(kept(&home, "fresh:1"), None, "dropped once the desk went on in a conversation of its own name");
    assert_eq!(kept(&home, "sess-c"), Some(("1h".to_owned(), 0)));
}

/// A PM desk on a 1M window reaches its context budget (250k tokens: rotated, not refreshed) right after
/// the member's turn wrote for 5 minutes. Its new conversation keeps the hour, as one refreshed does.
#[tokio::test]
async fn a_desk_rotated_at_its_context_budget_keeps_the_hour_whatever_the_members_last_turn_wrote() {
    credits();
    let home = scratch("rotate");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    fake.answer(vec![], Ok(answered_at("sess-a", 100, 0, 250_000, 1_000_000)));
    fake.answer(vec![], Ok(answered(Some("sess-b"), 100, 100)));
    fake.answer(vec![], Ok(answered(Some("sess-b"), 0, 0)));
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: spec(&home) });
    for text in ["one", "two", "three"] {
        say(&handle, &mut events, text).await;
    }
    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, None, Some("sess-b")], "rotated at the second");
    assert_eq!(turns.iter().map(ttl).collect::<Vec<_>>(), [Some("1h"), Some("1h"), Some("1h")]);
    handle.shutdown().await;
}

/// The desk was started over, and its daemon stopped before its next turn began: the journal says it was
/// started over in the same write that forgot its conversation, and the next daemon's first turn on it
/// keeps the hour, whatever the member's last turn wrote.
#[tokio::test]
async fn a_desk_started_over_just_before_a_daemon_stop_keeps_the_hour_on_the_next() {
    credits();
    let home = scratch("over-stop");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    fake.answer(vec![], Ok(answered(Some("sess-a"), 100, 0)));
    fake.answer(vec![], Ok(answered(Some("sess-b"), 100, 100)));
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: spec(&home) });
    say(&handle, &mut events, "one").await;
    handle.shutdown().await;
    // What `refresh_desk` and `rotate_context` write as they start the desk over, the daemon gone right after.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let journal = equipe_core::journal::Journal::open(&equipe_core::journal::squad_dir(&home, "acme").join("squad.db")).unwrap();
    journal.start_desk_over(1, Some(("fresh:1", now))).unwrap();
    drop(journal);
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: spec(&home) });
    say(&handle, &mut events, "two").await;
    handle.shutdown().await;
    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, None]);
    assert_eq!(turns.iter().map(ttl).collect::<Vec<_>>(), [Some("1h"), Some("1h")], "started over before the stop: the hour, not the member's 5 minutes");
}

/// A desk started over: its turn's end keeps the conversation the engine named — its cache row and the
/// desk's resume handle — before it drops the desk's new-conversation marker, so a daemon stop between the
/// writes leaves one of them to go by, never neither. A trigger refuses the marker's drop while either is
/// still missing: dropped out of order, the marker would stay.
#[tokio::test]
async fn a_new_conversations_marker_is_dropped_only_once_the_conversation_it_named_is_kept() {
    credits();
    let home = scratch("named-first");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    fake.answer(vec![], Ok(answered(Some("sess-a"), 100, 0)));
    fake.answer(vec![], Ok(answered(Some("sess-b"), 100, 100)));
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: spec(&home) });
    say(&handle, &mut events, "one").await;
    named(&home, "sess-a").await;
    squad_db(&home)
        .execute_batch(
            "CREATE TRIGGER marker_after_named BEFORE DELETE ON cache_ttl
             WHEN old.session = 'fresh:1' AND (
                 NOT EXISTS (SELECT 1 FROM cache_ttl WHERE session = 'sess-b')
                 OR NOT EXISTS (SELECT 1 FROM sessions WHERE id = 1 AND engine_session = 'sess-b'))
             BEGIN SELECT RAISE(ABORT, 'marker dropped before the conversation it named was kept'); END;",
        )
        .unwrap();
    handle.send(Command::Refresh { session: 1, summary: false });
    say(&handle, &mut events, "two").await;
    named(&home, "sess-b").await;
    handle.shutdown().await;
    assert_eq!(kept(&home, "fresh:1"), None, "dropped, and only after what it named was kept");
    assert_eq!(kept(&home, "sess-b"), Some(("1h".to_owned(), 0)));
}
