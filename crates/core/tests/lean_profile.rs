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

/// The switches (files) and `EQUIPE_DIRECT` (environment) are this whole binary's: its tests take turns.
static PM_SWITCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    let _pm = PM_SWITCH.lock().await;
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

/// Until session 1's turn is put on hold: what the person is told.
async fn held(events: &mut UnboundedReceiver<Event>) -> String {
    let wait = async {
        while let Some(event) = events.recv().await {
            match event {
                Event::Notice { session: 1, text, .. } if text.contains("is on hold") => return text,
                Event::TurnEnded { session: 1, .. } => panic!("the turn ran"),
                _ => {}
            }
        }
        panic!("no more events")
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the turn waits")
}

/// Until session 1's turn ends.
async fn ended(events: &mut UnboundedReceiver<Event>) {
    let wait = async {
        while let Some(event) = events.recv().await {
            if matches!(event, Event::TurnEnded { session: 1, .. }) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the turn ended");
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// The PM puts a question to the person: its conversation now has something open (`rotation_blocked`).
async fn ask(handle: &Handle, events: &mut UnboundedReceiver<Event>) -> u64 {
    let asked = handle
        .tool(ToolCall { run: None, squad: "acme".into(), member: "pm".into(), name: "ask_decision".into(), arguments: json!({ "questions": [{ "question": "What do your packages cost?" }] }) })
        .await;
    assert!(asked.text.starts_with("Asked"), "{}", asked.text);
    let wait = async {
        while let Some(event) = events.recv().await {
            if let Event::QuestionsAsked { questions, .. } = event {
                return questions.id;
            }
        }
        panic!("no more events")
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("asked")
}

fn meta(home: &Path, key: &str) -> String {
    squad_db(home).query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).unwrap_or_default()
}

#[tokio::test]
async fn a_turn_that_cant_carry_its_instructions_safely_or_tell_its_profile_waits_and_nothing_open_moves() {
    credits();
    let _pm = PM_SWITCH.lock().await;
    switch(Lever::LeanPm, true);
    let home = scratch("held");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    for s in ["sess-a", "sess-a", "sess-b", "sess-c", "sess-c"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    let lean = equipe_core::roles::lean_charter(LeanRole::Pm);

    // The role's instructions are a link out of its folder: the turn waits, the person told which file and why.
    let outside = home.join("outside-rules.md");
    std::fs::write(&outside, "someone else's rules").unwrap();
    let file = instructions(&home, "pm");
    std::os::unix::fs::symlink(&outside, &file).unwrap();
    handle.send(Command::Submit { session: 1, text: "one".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("CLAUDE.md") && told.contains("links out"), "{told}");
    assert!(fake.turns().is_empty(), "nothing ran, with or without them");
    // Fixed: the turn that waited runs, its instructions carried.
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, "Reply in Korean.").unwrap();
    handle.turn_ends_due_at(now()).await;
    ended(&mut events).await;
    named(&home, Some("sess-a")).await;
    let first = &fake.turns()[0];
    assert!(first.prompt.contains("one") && first.prompt.contains("<role-instructions>\nReply in Korean.\n</role-instructions>"), "{}", first.prompt);
    assert_eq!(first.charter.as_deref(), Some(lean.as_str()));

    // A question waits on the person in this conversation; the instructions now import a file only Claude Code's
    // own loading follows. Handing off would leave the question behind, going on lean would drop the instructions:
    // the turn waits, and the conversation, its question with it, stays.
    let _question = ask(&handle, &mut events).await;
    std::fs::write(&file, "Follow @docs/pm-rules.md").unwrap();
    // The person asks for a new conversation too: not while the question is open in this one.
    handle.send(Command::Refresh { session: 1, summary: false });
    handle.send(Command::Submit { session: 1, text: "two".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("import"), "{told}");
    assert_eq!(fake.turns().len(), 1);
    named(&home, Some("sess-a")).await;
    assert!(meta(&home, "questions").contains("What do your packages cost?"), "the question is still open");
    // The import taken out: the conversation goes on, lean, where its question is.
    std::fs::write(&file, "Reply in Korean.").unwrap();
    handle.turn_ends_due_at(now()).await;
    ended(&mut events).await;
    let second = &fake.turns()[1];
    assert_eq!(second.resume.as_deref(), Some("sess-a"));
    assert_eq!(lever(second).as_deref(), Some("lean_pm"));
    assert!(second.prompt.contains("two"), "{}", second.prompt);

    // Its profile can't be told (written by a later version) while the question is open: never taken for full.
    squad_db(&home).execute("UPDATE engine_profiles SET version = 99 WHERE handle = 'sess-a'", []).unwrap();
    handle.send(Command::Submit { session: 1, text: "three".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("profile can't be told"), "{told}");
    assert_eq!(fake.turns().len(), 2);
    handle.shutdown().await;

    // The question settled (as the daemon was down), the conversation is handed off — and the new one's name can't
    // be kept: it isn't taken up, and the next turn starts another, with the same packet.
    squad_db(&home).execute("UPDATE meta SET value = '[]' WHERE key = 'questions'", []).unwrap();
    squad_db(&home).execute_batch("CREATE TRIGGER no_profiles BEFORE INSERT ON engine_profiles BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    say(&handle, &mut events, "four").await;
    let packet: String = squad_db(&home).query_row("SELECT packet FROM lean_handoffs WHERE owner = 'desk:1'", [], |r| r.get(0)).unwrap();
    let third = &fake.turns()[2];
    assert_eq!(third.resume, None);
    assert!(third.prompt.contains(&packet), "opened with the packet: {}", third.prompt);
    named(&home, None).await;
    assert_eq!(kept_profile(&home, "sess-b"), None, "its profile wasn't kept");
    // The packet can't be read now: the turn waits rather than start without it.
    squad_db(&home).execute_batch("ALTER TABLE lean_handoffs RENAME TO lean_handoffs_away;").unwrap();
    handle.send(Command::Submit { session: 1, text: "five".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("couldn't be read"), "{told}");
    assert_eq!(fake.turns().len(), 3);
    // Readable again, and names kept again: the turn runs with it, and its conversation is the one taken up.
    squad_db(&home).execute_batch("ALTER TABLE lean_handoffs_away RENAME TO lean_handoffs; DROP TRIGGER no_profiles;").unwrap();
    handle.turn_ends_due_at(now()).await;
    ended(&mut events).await;
    named(&home, Some("sess-c")).await;
    let fourth = &fake.turns()[3];
    assert_eq!(fourth.resume, None);
    assert!(fourth.prompt.contains(&packet) && fourth.prompt.contains("five"), "{}", fourth.prompt);
    assert_eq!(kept_profile(&home, "sess-c").as_deref(), Some("lean_pm"));
    let pending: i64 = squad_db(&home).query_row("SELECT COUNT(*) FROM lean_handoffs", [], |r| r.get(0)).unwrap();
    assert_eq!(pending, 0, "carried and kept: the hand-off is over");
    say(&handle, &mut events, "six").await;
    assert_eq!(fake.turns()[4].resume.as_deref(), Some("sess-c"));
    switch(Lever::LeanPm, false);
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_lean_conversation_that_lost_its_skills_never_runs_without_them_and_is_handed_off_after_a_restart() {
    credits();
    let _pm = PM_SWITCH.lock().await;
    switch(Lever::LeanPm, true);
    let home = scratch("skills");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    for s in ["sess-p", "sess-q", "sess-q", "sess-r"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    say(&handle, &mut events, "one").await;
    named(&home, Some("sess-p")).await;
    assert_eq!(lever(&fake.turns()[0]).as_deref(), Some("lean_pm"));
    // A question is open, and the skills can't be written any more: the turn waits, the conversation marked.
    let question = ask(&handle, &mut events).await;
    let skills = home.join("skills");
    std::fs::remove_dir_all(&skills).unwrap();
    std::fs::write(&skills, "not a folder").unwrap();
    handle.send(Command::Submit { session: 1, text: "two".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("skills couldn't be written"), "{told}");
    assert_eq!(fake.turns().len(), 1, "never resumed without them");
    let unfit: i64 = squad_db(&home).query_row("SELECT unfit FROM engine_profiles WHERE handle = 'sess-p'", [], |r| r.get(0)).unwrap();
    assert_eq!(unfit, 1);

    // The daemon restarts and the skills can be written again. The mark outlived the restart: while the question is
    // open the conversation still goes on no further, though its skills could be written now.
    handle.shutdown().await;
    std::fs::remove_file(&skills).unwrap();
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    // A request to start over doesn't skip the hand-off to full either.
    handle.send(Command::Refresh { session: 1, summary: false });
    handle.send(Command::Submit { session: 1, text: "two again".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("goes on no further"), "{told}");
    assert_eq!(fake.turns().len(), 1, "never resumed lean again");
    // The person answers: handed off — to a full conversation, though lean is on and the skills are back.
    let answer = equipe_core::protocol::decide::Answer { other: Some("Single review $49".into()), ..Default::default() };
    handle.send(Command::AnswerQuestions { squad: "acme".into(), id: question, answers: vec![answer], about: None });
    ended(&mut events).await;
    named(&home, Some("sess-q")).await;
    let turns = fake.turns();
    assert_eq!(turns[1].resume, None, "handed off after the restart");
    assert_ne!(turns[1].charter.as_deref(), Some(equipe_core::roles::lean_charter(LeanRole::Pm).as_str()), "begins full");
    assert!(lever(&turns[1]).is_none() && !extras_off(&turns[1]), "{:?}", headers(&turns[1]));
    assert!(turns[1].prompt.contains("two again"), "what waited goes with it");
    assert_eq!(kept_profile(&home, "sess-p"), None);
    assert_eq!(kept_profile(&home, "sess-q").as_deref(), Some("full"));
    let pending: i64 = squad_db(&home).query_row("SELECT COUNT(*) FROM lean_handoffs", [], |r| r.get(0)).unwrap();
    assert_eq!(pending, 0, "over once the full conversation is kept");
    say(&handle, &mut events, "three").await;
    assert_eq!(fake.turns()[2].resume.as_deref(), Some("sess-q"), "and it goes on in it, full");
    assert!(lever(&fake.turns()[2]).is_none());
    // The mark was the old conversation's alone: the next new one begins lean.
    handle.send(Command::Refresh { session: 1, summary: false });
    say(&handle, &mut events, "four").await;
    assert_eq!(fake.turns()[3].resume, None);
    assert_eq!(lever(&fake.turns()[3]).as_deref(), Some("lean_pm"));
    switch(Lever::LeanPm, false);
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// A fresh lean conversation for desk 1, named `session`: switch on, the PM's turn, kept.
async fn lean_desk(handle: &Handle, events: &mut UnboundedReceiver<Event>, home: &Path, session: &str) {
    switch(Lever::LeanPm, true);
    say(handle, events, "begin").await;
    named(home, Some(session)).await;
    assert_eq!(kept_profile(home, session).as_deref(), Some("lean_pm"));
}

#[tokio::test]
async fn switched_off_with_instructions_that_cant_be_trusted_a_lean_conversation_waits_before_it_moves_to_full() {
    credits();
    let _pm = PM_SWITCH.lock().await;
    let home = scratch("off-rejected");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    for s in ["sess-r", "sess-s", "sess-s"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    lean_desk(&handle, &mut events, &home, "sess-r").await;
    // Not UTF-8, then switched off: the full conversation it would move to would load the file itself.
    let file = instructions(&home, "pm");
    std::fs::write(&file, [0xff, 0xfe, b'x']).unwrap();
    switch(Lever::LeanPm, false);
    // The person asks for a new conversation too: it would be full, and load the file itself.
    handle.send(Command::Refresh { session: 1, summary: false });
    handle.send(Command::Submit { session: 1, text: "one".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("UTF-8") && told.contains("CLAUDE.md"), "{told}");
    assert_eq!(fake.turns().len(), 1);
    named(&home, Some("sess-r")).await;
    // Fixed: handed off to full.
    std::fs::write(&file, "Reply in Korean.").unwrap();
    handle.turn_ends_due_at(now()).await;
    ended(&mut events).await;
    let turn = &fake.turns()[1];
    assert_eq!(turn.resume, None);
    assert!(lever(turn).is_none() && !extras_off(turn) && turn.prompt.contains("one"));
    named(&home, Some("sess-s")).await;
    // The hand-off met the request to start over: the next turn goes on in it.
    say(&handle, &mut events, "two").await;
    assert_eq!(fake.turns()[2].resume.as_deref(), Some("sess-s"));
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_team_that_no_longer_builds_directly_hands_its_lean_conversations_off_never_resumes_them_as_full() {
    credits();
    let _pm = PM_SWITCH.lock().await;
    let home = scratch("not-direct");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    for s in ["sess-d", "sess-e", "sess-e", "sess-e"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    lean_desk(&handle, &mut events, &home, "sess-d").await;
    let question = ask(&handle, &mut events).await;
    switch(Lever::LeanPm, false);
    handle.shutdown().await;
    // SAFETY: this binary's tests hold `PM_SWITCH` while they run; only they read it.
    unsafe { std::env::set_var(equipe_core::cost_levers::DIRECT_ENV, "0") };
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    // A question is open in it: it can't move, and lean doesn't go on where the team no longer builds directly.
    handle.send(Command::Submit { session: 1, text: "one".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("no longer builds directly"), "{told}");
    assert_eq!(fake.turns().len(), 1, "not resumed lean, nor as full");
    // Answered: handed off to full.
    let answer = equipe_core::protocol::decide::Answer { other: Some("Single review $49".into()), ..Default::default() };
    handle.send(Command::AnswerQuestions { squad: "acme".into(), id: question, answers: vec![answer], about: None });
    ended(&mut events).await;
    named(&home, Some("sess-e")).await;
    say(&handle, &mut events, "two").await;
    // Its profile can't be read: not taken for full on this team either — the turn waits.
    squad_db(&home).execute_batch("ALTER TABLE engine_profiles RENAME TO engine_profiles_away;").unwrap();
    handle.send(Command::Submit { session: 1, text: "three".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("profile couldn't be read"), "{told}");
    assert_eq!(fake.turns().len(), 3);
    squad_db(&home).execute_batch("ALTER TABLE engine_profiles_away RENAME TO engine_profiles;").unwrap();
    handle.turn_ends_due_at(now()).await;
    ended(&mut events).await;
    // SAFETY: as above.
    unsafe { std::env::remove_var(equipe_core::cost_levers::DIRECT_ENV) };
    let turns = fake.turns();
    assert_eq!(turns[1].resume, None, "handed off, not resumed under a full charter");
    assert_ne!(turns[1].charter.as_deref(), Some(equipe_core::roles::lean_charter(LeanRole::Pm).as_str()));
    assert!(lever(&turns[1]).is_none() && !extras_off(&turns[1]));
    assert_eq!(kept_profile(&home, "sess-d"), None);
    assert_eq!(turns[2].resume.as_deref(), Some("sess-e"), "then the full one goes on");
    assert_eq!(turns[3].resume.as_deref(), Some("sess-e"), "and once its profile reads again (none: full)");
    assert!(turns[3].prompt.contains("three"));
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_profile_row_that_cant_be_read_holds_the_turn_where_it_is_on_a_team_that_no_longer_builds_directly() {
    credits();
    let _pm = PM_SWITCH.lock().await;
    let home = scratch("unreadable");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    for s in ["sess-v", "sess-w"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    lean_desk(&handle, &mut events, &home, "sess-v").await;
    switch(Lever::LeanPm, false);
    handle.shutdown().await;
    // SAFETY: this binary's tests hold `PM_SWITCH` while they run; only they read it.
    unsafe { std::env::set_var(equipe_core::cost_levers::DIRECT_ENV, "0") };
    // Its version no longer reads as a number; every table stays writable, and nothing is open in the conversation.
    squad_db(&home).execute("UPDATE engine_profiles SET version = 'one' WHERE handle = 'sess-v'", []).unwrap();
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    handle.send(Command::Submit { session: 1, text: "one".into(), about: None });
    let told = held(&mut events).await;
    assert!(told.contains("profile couldn't be read"), "{told}");
    assert_eq!(fake.turns().len(), 1, "nothing launched, fresh or resumed");
    named(&home, Some("sess-v")).await;
    let pending: i64 = squad_db(&home).query_row("SELECT COUNT(*) FROM lean_handoffs", [], |r| r.get(0)).unwrap();
    assert_eq!(pending, 0, "not handed off");
    // Repaired: the lean conversation is handed off to full, as on any team that no longer builds directly.
    squad_db(&home).execute("UPDATE engine_profiles SET version = 1 WHERE handle = 'sess-v'", []).unwrap();
    handle.turn_ends_due_at(now()).await;
    ended(&mut events).await;
    named(&home, Some("sess-w")).await;
    // SAFETY: as above.
    unsafe { std::env::remove_var(equipe_core::cost_levers::DIRECT_ENV) };
    let turn = &fake.turns()[1];
    assert_eq!(turn.resume, None);
    assert!(lever(turn).is_none() && !extras_off(turn) && turn.prompt.contains("one"), "{:?}", headers(turn));
    assert_eq!(kept_profile(&home, "sess-v"), None);
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_plain_conversation_on_credits_resumes_its_first_turns_conversation() {
    credits();
    let _pm = PM_SWITCH.lock().await;
    let home = scratch("plain");
    let fake = FakeLauncher::new();
    for s in ["sess-x", "sess-x"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    let spec = SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::ReadOnly, cwd: home.clone(), role: None, squad: None };
    handle.send(Command::Start { session: 1, spec });
    assert!(equipe_core::cost_levers::direct(), "on a hosted team that builds directly");
    say(&handle, &mut events, "what is here?").await;
    say(&handle, &mut events, "and now?").await;
    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, Some("sess-x")], "no journal to keep it in: taken up as before");
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_resumed_conversation_is_taken_up_only_once_kept_and_its_profile_follows_a_new_name() {
    credits();
    let _pm = PM_SWITCH.lock().await;
    let home = scratch("resume-kept");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    // The engine renames the conversation as it resumes it.
    for s in ["sess-a", "sess-a2", "sess-a3", "sess-a3"] {
        fake.answer(vec![], Ok(answered(s)));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    handle.send(Command::Start { session: 1, spec: pm_spec(&home) });
    lean_desk(&handle, &mut events, &home, "sess-a").await;
    // What a resumed turn keeps can't be written: its new name isn't taken up.
    squad_db(&home).execute_batch("CREATE TRIGGER no_touch BEFORE UPDATE ON engine_profiles BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
    say(&handle, &mut events, "one").await;
    named(&home, Some("sess-a")).await;
    assert_eq!(kept_profile(&home, "sess-a2"), None, "rolled back whole");
    squad_db(&home).execute_batch("DROP TRIGGER no_touch;").unwrap();
    say(&handle, &mut events, "two").await;
    named(&home, Some("sess-a3")).await;
    say(&handle, &mut events, "three").await;
    switch(Lever::LeanPm, false);
    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, Some("sess-a"), Some("sess-a"), Some("sess-a3")]);
    assert_eq!(kept_profile(&home, "sess-a3").as_deref(), Some("lean_pm"), "the profile went with the new name");
    assert_eq!(kept_profile(&home, "sess-a"), None);
    assert_eq!(lever(&turns[3]).as_deref(), Some("lean_pm"), "resumed lean under its new name, never as full");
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
    let _levers = PM_SWITCH.lock().await;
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
