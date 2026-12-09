//! The lean prompt profile (`cost_levers::Profile`, the `lean_pm` and `lean_qa` switches) across a conversation's
//! life, on an engine in memory: a full conversation open as the switch goes on stays full and untagged; the next new
//! conversation begins lean — its static charter, Claude Code's extras off, the squad and the role's own instructions
//! in its message, `x-equipe-lever: lean_pm`; it stays lean across a daemon restart; and once the switch goes off (or
//! its role's instructions need Claude Code's own loading) it is handed off once to a fresh full conversation, never
//! resumed as if full. On equipe credits (`EQUIPE_AI=credits`, this binary's alone); each switch is a file in the
//! machine's home folder, as on a hosted team.

use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::Arc;
use std::time::Duration;

use equipe_core::cost_levers::{LeanRole, Lever};
use equipe_core::launcher::{FakeLauncher, SeenTurn};
use equipe_core::protocol::rpc::ToolCall;
use equipe_core::protocol::{Access, Command, Engine, Event, SessionSpec};
use equipe_core::role_instructions::NONE_NOW;
use equipe_core::runtime::{self, Config, Handle, Seams};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use equipe_providers::claude_code::Turn;
use equipe_providers::turn::{TurnResult, TurnUsage};
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-lean-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// The machine's home folder, where each switch's file is read at every turn.
fn machine() -> &'static Path {
    static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    HOME.get_or_init(|| scratch("machine"))
}

/// On equipe credits, with the machine's home as above, set once before any runtime starts.
fn credits() {
    static SET: std::sync::Once = std::sync::Once::new();
    // SAFETY: each test calls this before it starts a runtime, and `Once` has the first set it before any returns.
    SET.call_once(|| unsafe {
        std::env::set_var("EQUIPE_AI", "credits");
        std::env::set_var(equipe_core::autonomy::MACHINE_ENV, "own");
        std::env::set_var("HOME", machine());
    });
}

fn switch(lever: Lever, on: bool) {
    std::fs::write(machine().join(lever.file()), if on { "1" } else { "0" }).unwrap();
}

fn config(home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        claude_binary: "/nonexistent/claude".into(),
        codex_binary: "/nonexistent/codex".into(),
        persist: true,
        retention_days: 90,
        // The board's tools and the guard: never run here, but given to every member's turn.
        equipe_binary: Some("/opt/equipe".into()),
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

fn answered(session: &str) -> Turn {
    let usage = TurnUsage { input_tokens: Some(10), output_tokens: Some(1), ..TurnUsage::default() };
    Turn { result: TurnResult { text: "ok".into(), status: "completed".into(), usage: Some(usage) }, session_id: Some(session.to_owned()) }
}

fn headers(turn: &SeenTurn) -> std::collections::BTreeMap<String, String> {
    let text = turn.env.iter().find(|(k, _)| k == "ANTHROPIC_CUSTOM_HEADERS").map(|(_, v)| v.clone()).unwrap_or_default();
    text.lines().filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

fn lever(turn: &SeenTurn) -> Option<String> {
    headers(turn).get("x-equipe-lever").cloned()
}

/// Whether the turn runs with Claude Code's extras off — its own CLAUDE.md loading among them.
fn extras_off(turn: &SeenTurn) -> bool {
    turn.env.iter().any(|(k, v)| k == "CLAUDE_CODE_DISABLE_CLAUDE_MDS" && v == "1")
}

fn squad_db(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(equipe_core::journal::squad_dir(home, "acme").join("squad.db")).unwrap()
}

fn kept_profile(home: &Path, handle: &str) -> Option<String> {
    use rusqlite::OptionalExtension as _;
    squad_db(home).query_row("SELECT profile FROM engine_profiles WHERE handle = ?1", [handle], |r| r.get(0)).optional().unwrap()
}

/// Until desk 1's resume handle is `session`: the turn's end is published before what it named is kept.
async fn named(home: &Path, session: Option<&str>) {
    let kept = || squad_db(home).query_row("SELECT engine_session FROM sessions WHERE id = 1", [], |r| r.get::<_, Option<String>>(0)).ok().flatten();
    let wait = async {
        while kept().as_deref() != session {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the turn's conversation was kept");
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

fn pm_spec(home: &Path) -> SessionSpec {
    SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::ReadOnly, cwd: home.to_owned(), role: Some("pm".into()), squad: Some("acme".into()) }
}

fn instructions(home: &Path, role: &str) -> PathBuf {
    let dir = equipe_core::journal::member_instructions_dir(home, "acme", role);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("CLAUDE.md")
}

#[tokio::test]
async fn the_pms_conversation_begins_lean_only_when_new_keeps_it_across_a_restart_and_hands_off_once_when_switched_off() {
    credits();
    switch(Lever::LeanPm, false);
    let home = scratch("pm");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    for s in ["sess-a", "sess-a", "sess-b", "sess-b"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    let lean = equipe_core::roles::lean_charter(LeanRole::Pm);

    // Off: the full prompt, as before.
    say(&handle, &mut events, "one").await;
    named(&home, Some("sess-a")).await;
    // Switched on while that conversation is open: it stays full and untagged.
    switch(Lever::LeanPm, true);
    say(&handle, &mut events, "two").await;
    // A new conversation (the desk started over): lean.
    handle.send(Command::Refresh { session: 1, summary: false });
    let text = "  항상 한국어로 답한다.\n- Ship on Fridays only.\t(tab kept)\n";
    std::fs::write(instructions(&home, "pm"), text).unwrap();
    say(&handle, &mut events, "three").await;
    named(&home, Some("sess-b")).await;
    // The person deletes the role's instructions: the conversation hears they no longer apply.
    std::fs::remove_file(instructions(&home, "pm")).unwrap();
    say(&handle, &mut events, "four").await;

    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, Some("sess-a"), None, Some("sess-b")]);
    for (i, t) in turns[..2].iter().enumerate() {
        assert_ne!(t.charter.as_deref(), Some(lean.as_str()), "turn {i}: full");
        assert!(lever(t).is_none() && !extras_off(t), "turn {i}: untagged, nothing left out: {:?}", headers(t));
        assert!(!t.prompt.contains(equipe_core::roles::LEAN_CONTEXT_HEAD), "turn {i}");
    }
    let (fresh, resumed) = (&turns[2], &turns[3]);
    assert_eq!(fresh.charter.as_deref(), Some(lean.as_str()), "a new conversation begins on the static lean charter");
    assert_eq!(lever(fresh).as_deref(), Some("lean_pm"), "{:?}", headers(fresh));
    assert!(extras_off(fresh));
    assert!(fresh.prompt.contains(equipe_core::roles::LEAN_CONTEXT_HEAD) && fresh.prompt.contains("You are pm, the squad's PM"), "{}", fresh.prompt);
    assert!(fresh.prompt.contains(&format!("<role-instructions>\n{text}\n</role-instructions>")), "the person's words, exactly: {}", fresh.prompt);
    assert!(fresh.prompt.contains("three"));
    assert_eq!(resumed.charter.as_deref(), Some(lean.as_str()));
    assert_eq!(lever(resumed).as_deref(), Some("lean_pm"));
    assert!(resumed.prompt.contains(NONE_NOW), "{}", resumed.prompt);
    assert!(!resumed.prompt.contains(equipe_core::roles::LEAN_CONTEXT_HEAD), "the squad as told, unchanged: not again");
    assert_eq!(kept_profile(&home, "sess-b").as_deref(), Some("lean_pm"));
    assert_eq!(kept_profile(&home, "sess-a").as_deref(), Some("full"), "begun before the switch went on: full for life");

    // A daemon restart: the lean conversation goes on lean.
    handle.shutdown().await;
    let fake = FakeLauncher::new();
    fake.answer(vec![], Ok(answered("sess-b")));
    // The hand-off's first fresh turn fails before the engine names a conversation.
    fake.answer(vec![], Err(equipe_providers::Error::Protocol("the engine stopped".into())));
    for s in ["sess-c", "sess-c", "sess-d", "sess-e"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    say(&handle, &mut events, "five").await;
    // Switched off: one hand-off to a fresh full conversation, then full. Its first start fails: nothing is kept of a
    // conversation, and the next turn starts fresh again, opened with the same packet.
    switch(Lever::LeanPm, false);
    say(&handle, &mut events, "six").await;
    named(&home, None).await;
    let pending: String = squad_db(&home).query_row("SELECT packet FROM lean_handoffs WHERE owner = 'desk:1'", [], |r| r.get(0)).unwrap();
    say(&handle, &mut events, "six again").await;
    named(&home, Some("sess-c")).await;
    say(&handle, &mut events, "seven").await;
    let mut turns = fake.turns();
    let failed = turns.remove(1);
    assert_eq!(failed.resume, None);
    assert!(failed.prompt.contains(&pending) && turns[1].prompt.contains(&pending), "the retry opens with the same packet");
    assert!(lever(&failed).is_none() && !extras_off(&failed));
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [Some("sess-b"), None, Some("sess-c")]);
    assert_eq!(turns[0].charter.as_deref(), Some(lean.as_str()), "kept lean across the restart");
    assert_eq!(lever(&turns[0]).as_deref(), Some("lean_pm"));
    assert!(turns[0].prompt.contains(equipe_core::roles::LEAN_CONTEXT_HEAD), "a restart forgets what was told: the squad said again");
    for (i, t) in turns[1..].iter().enumerate() {
        assert_ne!(t.charter.as_deref(), Some(lean.as_str()), "turn {i}: full after the hand-off");
        assert!(lever(t).is_none() && !extras_off(t), "turn {i}: untagged: {:?}", headers(t));
    }
    assert!(turns[1].prompt.contains("six again"), "the hand-off's turn answers the message");
    assert_eq!(kept_profile(&home, "sess-b"), None, "the lean conversation's row went with it");
    assert_eq!(kept_profile(&home, "sess-c").as_deref(), Some("full"));
    let pending: i64 = squad_db(&home).query_row("SELECT COUNT(*) FROM lean_handoffs", [], |r| r.get(0)).unwrap();
    assert_eq!(pending, 0, "the hand-off is over once its conversation is named");

    // On again, a new lean conversation; then the role's instructions import another file, which only Claude Code's
    // own loading follows: no longer lean — handed off to a full one, where Claude Code reads them itself.
    switch(Lever::LeanPm, true);
    handle.send(Command::Refresh { session: 1, summary: false });
    say(&handle, &mut events, "eight").await;
    named(&home, Some("sess-d")).await;
    std::fs::write(instructions(&home, "pm"), "Follow @docs/pm-rules.md").unwrap();
    say(&handle, &mut events, "nine").await;
    named(&home, Some("sess-e")).await;
    let turns = fake.turns();
    let turns = &turns[1..];
    assert_eq!(turns[3..].iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, None]);
    assert_eq!(lever(&turns[3]).as_deref(), Some("lean_pm"));
    assert!(lever(&turns[4]).is_none() && !extras_off(&turns[4]), "{:?}", headers(&turns[4]));
    assert_eq!(kept_profile(&home, "sess-e").as_deref(), Some("full"));
    switch(Lever::LeanPm, false);
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
}

fn git(dir: &Path, args: &[&str]) {
    let out = Process::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

#[tokio::test]
async fn a_qa_lane_on_an_ordinary_ticket_runs_lean_and_is_told_to_hand_in_not_to_give_a_verdict() {
    credits();
    switch(Lever::LeanQa, true);
    let repo = scratch("repo");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let home = scratch("qa");
    squads::create(&home, "acme", &repo).unwrap();
    let fake = FakeLauncher::new();
    fake.hold();
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    let member = |role: &str| SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::EditFiles, cwd: repo.clone(), role: Some(role.into()), squad: Some("acme".into()) };
    for (id, role) in [(1, "pm"), (2, "qa")] {
        handle.send(Command::Start { session: id, spec: member(role) });
        let wait = async {
            while let Some(e) = events.recv().await {
                if matches!(e, Event::SessionStarted { session, .. } if session == id) {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.expect("started");
    }
    let done = handle
        .tool(ToolCall {
            run: None,
            squad: "acme".into(),
            member: "pm".into(),
            name: "create_ticket".into(),
            arguments: json!({ "title": "Check the sign-up form", "body": "Try the sign-up form with good and bad input.", "owner": "qa", "kind": "task" }),
        })
        .await;
    assert!(!done.is_error, "{done:?}");
    let wait = async {
        loop {
            if !fake.turns().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait).await.expect("the QA lane's first turn");
    let turn = &fake.turns()[0];
    assert_eq!(headers(turn).get("x-equipe-turn").map(String::as_str), Some("ticket"), "{:?}", headers(turn));
    assert_eq!(turn.charter.as_deref(), Some(equipe_core::roles::lean_charter(LeanRole::Qa).as_str()));
    assert!(lever(turn).is_some_and(|l| l.split(',').any(|c| c == "lean_qa")), "{:?}", headers(turn));
    assert!(extras_off(turn));
    assert!(turn.prompt.contains("ordinary ticket") && turn.prompt.contains("`submit_for_review`"), "{}", turn.prompt);
    assert!(!turn.prompt.contains("finish it with `review_verdict`"));
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&repo);
}
