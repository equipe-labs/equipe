//! What a hosted team's turns tell the platform's ledger about themselves, through Claude Code's
//! `ANTHROPIC_CUSTOM_HEADERS` (the gateway strips them before the request goes upstream): a PM turn a
//! platform note started reads `pm_note`, one the person started `pm`; a ticket's lane carries its tier,
//! who set it, why and its risk tags as codes. On equipe credits (`EQUIPE_AI=credits`, this binary's
//! alone), on an engine in memory.

use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::Arc;
use std::time::Duration;

use equipe_core::launcher::{FakeLauncher, SeenTurn};
use equipe_core::protocol::rpc::ToolCall;
use equipe_core::protocol::{Access, Command, Engine, Event, SessionSpec};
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
    let dir = std::env::temp_dir().join(format!("equipe-ledger-tags-{name}-{}-{n}", std::process::id()));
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

/// On equipe credits, set once for every test here before any runtime starts. On the person's own machine: credits on
/// Linux would otherwise read as a hosted sandbox, which turns away the PM's unrequested ticket these tests open.
fn credits() {
    static SET: std::sync::Once = std::sync::Once::new();
    // SAFETY: each test calls this before it starts a runtime, and `Once` has the first set it before any returns.
    SET.call_once(|| unsafe {
        std::env::set_var("EQUIPE_AI", "credits");
        std::env::set_var(equipe_core::autonomy::MACHINE_ENV, "own");
    });
}

fn answered(session: &str) -> Turn {
    let usage = TurnUsage { input_tokens: Some(10), output_tokens: Some(1), ..TurnUsage::default() };
    Turn { result: TurnResult { text: "ok".into(), status: "completed".into(), usage: Some(usage) }, session_id: Some(session.to_owned()) }
}

/// The turn's ledger headers, as name -> value.
fn headers(turn: &SeenTurn) -> std::collections::BTreeMap<String, String> {
    let text = turn.env.iter().find(|(k, _)| k == "ANTHROPIC_CUSTOM_HEADERS").map(|(_, v)| v.clone()).unwrap_or_default();
    text.lines().filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

async fn turn_ended(events: &mut UnboundedReceiver<Event>, id: u64) {
    let wait = async {
        while let Some(event) = events.recv().await {
            if matches!(event, Event::TurnEnded { session, .. } if session == id) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the turn ended");
}

fn system_note(text: &str) -> Command {
    Command::Say {
        squad: "acme".into(),
        session: 1,
        text: text.into(),
        via: Default::default(),
        all: false,
        later: false,
        pasted: false,
        about: None,
        device: None,
        nonce: None,
        attachments: Vec::new(),
        system: true,
    }
}

#[tokio::test]
async fn a_pm_turn_a_platform_note_started_reads_pm_note_and_the_persons_reads_pm() {
    credits();
    let home = scratch("pm");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    for _ in 0..3 {
        fake.answer(vec![], Ok(answered("sess-pm")));
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    let spec = SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::ReadOnly, cwd: home.clone(), role: Some("pm".into()), squad: Some("acme".into()) };
    handle.send(Command::Start { session: 1, spec });

    // A monitor's note to a PM at rest: a turn of its own, the platform's.
    handle.send(system_note("[equipe monitor] The site answered slowly for ten minutes."));
    turn_ended(&mut events, 1).await;
    // The person talking to the PM.
    handle.send(Command::Submit { session: 1, text: "What's next?".into(), about: None });
    turn_ended(&mut events, 1).await;
    // A note again: a turn of the platform's again.
    handle.send(system_note("[equipe operator] Check the weekly numbers."));
    turn_ended(&mut events, 1).await;

    let turns = fake.turns();
    assert_eq!(turns.len(), 3, "{turns:#?}");
    let turn = |i: usize| headers(&turns[i]).get("x-equipe-turn").cloned();
    assert_eq!(turn(0).as_deref(), Some("pm_note"), "{:?}", headers(&turns[0]));
    assert_eq!(turn(1).as_deref(), Some("pm"), "{:?}", headers(&turns[1]));
    assert_eq!(turn(2).as_deref(), Some("pm_note"));
    // Only the label differs: the same model, effort, cache lifetime and tools.
    let same = |t: &SeenTurn| (t.model.clone(), t.effort.clone(), t.tools.clone(), t.disallowed_tools.clone());
    assert_eq!(same(&turns[0]), same(&turns[1]));
    let ttl = |t: &SeenTurn| t.env.iter().find(|(k, _)| k == "CLAUDE_CODE_PROMPT_CACHE_TTL").map(|(_, v)| v.clone());
    assert_eq!(ttl(&turns[1]), ttl(&turns[2]), "a note's turn keeps the cache lifetime the person's turn had");
    // A desk turn has no ticket, so no tier lines.
    assert!(!headers(&turns[0]).contains_key("x-equipe-tier"));
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
}

fn git(dir: &Path, args: &[&str]) {
    let out = Process::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

async fn tool(handle: &Handle, member: &str, name: &str, arguments: serde_json::Value) {
    let done = handle.tool(ToolCall { run: None, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await;
    assert!(!done.is_error, "{done:?}");
}

#[tokio::test]
async fn a_tickets_lane_carries_its_tier_who_set_it_why_and_its_risk_tags_as_codes() {
    credits();
    let repo = scratch("repo");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let fake = FakeLauncher::new();
    fake.hold();
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    let member = |role: &str| SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::EditFiles, cwd: repo.clone(), role: Some(role.into()), squad: Some("acme".into()) };
    for (id, role) in [(1, "pm"), (2, "engineer")] {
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
    let body = "People sign in with a magic link and see their own bookings. Customer note: Jane at jane@example.com asked for it.";
    tool(&handle, "pm", "create_ticket", json!({ "title": "Add sign-in with email", "body": body, "owner": "engineer", "kind": "code" })).await;
    let wait = async {
        loop {
            if !fake.turns().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait).await.expect("the lane's first turn");

    let turns = fake.turns();
    let h = headers(&turns[0]);
    assert_eq!(h.get("x-equipe-turn").map(String::as_str), Some("ticket"), "{h:?}");
    assert_eq!(h.get("x-equipe-ticket").map(String::as_str), Some("T-1"));
    // Hosted, building directly: a sign-in ticket keeps the deep tier, by the rules, for its risk.
    assert_eq!(h.get("x-equipe-tier").map(String::as_str), Some("deep"), "{h:?}");
    assert_eq!(h.get("x-equipe-tierby").map(String::as_str), Some("rule"));
    assert_eq!(h.get("x-equipe-reason").map(String::as_str), Some("risk"));
    assert_eq!(h.get("x-equipe-classified").map(String::as_str), Some("risk"));
    assert_eq!(h.get("x-equipe-risk").map(String::as_str), Some("auth"));
    // Codes only: nothing the ticket says, nor the words that matched.
    let all = turns[0].env.iter().find(|(k, _)| k == "ANTHROPIC_CUSTOM_HEADERS").map(|(_, v)| v.clone()).unwrap();
    for word in ["sign", "magic", "booking", "jane", "example.com"] {
        assert!(!all.to_lowercase().contains(word), "{all}");
    }
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&repo);
}

#[tokio::test]
async fn a_tier_set_while_a_lane_runs_is_for_the_next_lane_and_this_lanes_turns_keep_the_tier_it_opened_on() {
    credits();
    let repo = scratch("repo2");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let home = scratch("home2");
    squads::create(&home, "acme", &repo).unwrap();
    let fake = FakeLauncher::new();
    fake.answer(vec![], Ok(answered("sess-lane")));
    for _ in 0..4 {
        fake.hold();
    }
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    let member = |role: &str| SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::EditFiles, cwd: repo.clone(), role: Some(role.into()), squad: Some("acme".into()) };
    for (id, role) in [(1, "pm"), (2, "engineer")] {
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
    tool(&handle, "pm", "create_ticket", json!({ "title": "Add sign-in with email", "body": "A magic link.", "owner": "engineer", "kind": "code" })).await;
    let run = {
        let wait = async {
            while let Some(e) = events.recv().await {
                if let Event::RunOpened { session, of: 2, .. } = e {
                    return session;
                }
            }
            unreachable!()
        };
        tokio::time::timeout(Duration::from_secs(20), wait).await.expect("the lane opened")
    };
    turn_ended(&mut events, run).await;
    let first = fake.turns().len();
    // The person sets the ticket's tier while its lane is open: for its next lane.
    handle.send(Command::SetTicketTier { squad: "acme".into(), ticket: 1, tier: Some(equipe_core::protocol::tiers::ModelTier::Light), pinned: false });
    // And speaks to the lane: another turn of the same lane, on the model it opened with.
    handle.send(Command::Submit { session: run, text: "Keep going.".into(), about: None });
    let wait = async {
        while fake.turns().len() <= first {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait).await.expect("the lane's next turn");

    let turns = fake.turns();
    let (a, b) = (headers(&turns[0]), headers(turns.last().unwrap()));
    assert_eq!(a.get("x-equipe-tier").map(String::as_str), Some("deep"), "{a:?}");
    assert_eq!(turns.last().unwrap().model, turns[0].model, "the lane keeps its model");
    // The same lane's turn, not another session's.
    assert_eq!((b.get("x-equipe-turn"), b.get("x-equipe-ticket"), b.get("x-equipe-member")), (a.get("x-equipe-turn"), a.get("x-equipe-ticket"), a.get("x-equipe-member")), "{b:?}");
    assert_eq!(b.get("x-equipe-turn").map(String::as_str), Some("ticket"));
    for k in ["x-equipe-tier", "x-equipe-tierby", "x-equipe-reason", "x-equipe-classified", "x-equipe-risk"] {
        assert_eq!(b.get(k), a.get(k), "{k}: {b:?}");
    }
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&repo);
}
