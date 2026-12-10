//! The quick-edit lane in the runtime, on a hosted team (`EQUIPE_AI=credits`)
//! whose machine says nothing of the lane (it is on by default since
//! 2026-12-06: `quick_edit::HOSTED_DEFAULT`), against a stand-in gateway
//! that answers the Messages API from a script: the router's calls
//! (`x-equipe-turn: quick_edit_route`) from one, the builder's from another.
//! A message the router passes is taken by the lane, shown in the PM's
//! conversation with the builder's steps and reply, lands on main and is
//! recorded; a message the router turns away, or can't answer in time, goes
//! to the PM; a request the builder hands over goes to the PM too. The
//! person's message is shown once, whichever way it goes.
//! Every test in this binary runs as that machine, so the variables are set
//! for the whole process, and the tests run one at a time.

#![cfg(unix)]

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use equipe_core::protocol::{Access, Command, Event, SessionSpec};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The machine's settings are the process's (the gateway's address, the router's setting), read as each call
/// is made: one test at a time.
static MACHINE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-quick-edit-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// One answer of the stand-in gateway.
#[derive(Clone)]
struct Reply {
    status: u16,
    body: Value,
    delay: Duration,
}

fn ok(body: Value) -> Reply {
    Reply { status: 200, body, delay: Duration::ZERO }
}

/// The router's answer, `verdict` its text.
fn routes(verdict: &str) -> Reply {
    ok(json!({"id": "r", "type": "message", "role": "assistant", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
        "content": [{"type": "text", "text": verdict}], "usage": {"input_tokens": 60, "cache_read_input_tokens": 700, "output_tokens": 14}}))
}

fn answer(stop: &str, content: Value) -> Reply {
    ok(json!({"id": "m", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5", "stop_reason": stop, "content": content,
        "usage": {"input_tokens": 12, "cache_creation_input_tokens": 3000, "cache_read_input_tokens": 5000, "output_tokens": 80}}))
}

/// The builder's edit of `old` to `new` in the page, deployed, then said.
fn builds(old: &str, new: &str, said: &str) -> Vec<Reply> {
    vec![
        answer("tool_use", json!([{"type": "tool_use", "id": "a", "name": "edit_file", "input": {"path": "public/index.html", "old": old, "new": new}}])),
        answer("tool_use", json!([{"type": "tool_use", "id": "b", "name": "deploy", "input": {"summary": "New heading"}}])),
        answer("end_turn", json!([{"type": "text", "text": said}])),
    ]
}

const ROUTER_TURN: &str = "x-equipe-turn: quick_edit_route";
const LANE_TURN: &str = "x-equipe-turn: quick_edit";

/// A call as the gateway got it: its head (lower case) and body.
#[derive(Clone, Debug)]
struct Call {
    head: String,
    body: Value,
}

impl Call {
    fn has(&self, line: &str) -> bool {
        self.head.lines().any(|l| l.trim() == line)
    }

    fn routed(&self) -> bool {
        self.has(ROUTER_TURN)
    }

    /// What the router was shown: the user turn's JSON.
    fn shown(&self) -> Value {
        serde_json::from_str(self.body["messages"][0]["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

/// A gateway that answers the router's calls with `router` and the builder's
/// with `lane`, each in order (a call past the end gets a 500), and keeps
/// every call in the order it came.
fn gateway(router: Vec<Reply>, lane: Vec<Reply>) -> (String, Arc<Mutex<Vec<Call>>>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    let queues = Arc::new(Mutex::new((VecDeque::from(router), VecDeque::from(lane))));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { return };
            let (kept, queues) = (kept.clone(), queues.clone());
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 65536];
                let call = loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                        while buf.len() < i + 4 + len {
                            let n = s.read(&mut chunk).unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        break Call { head, body: serde_json::from_slice::<Value>(&buf[i + 4..]).unwrap_or(Value::Null) };
                    }
                };
                let routed = call.routed();
                kept.lock().unwrap().push(call);
                let reply = {
                    let mut q = queues.lock().unwrap();
                    if routed { q.0.pop_front() } else { q.1.pop_front() }
                };
                let reply = reply.unwrap_or(Reply { status: 500, body: json!({"type": "error", "error": {"type": "api_error", "message": "no answer scripted"}}), delay: Duration::ZERO });
                std::thread::sleep(reply.delay);
                let body = reply.body.to_string();
                let _ = write!(s, "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", reply.status, body.len());
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), seen)
}

/// A stand-in `claude`, signed in, that answers every turn with a line.
fn claude() -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = scratch("bin").join("claude");
    let script = "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}'; exit 0; fi\n\
cat <<EOF\n{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-test\",\"session_id\":\"sess-1\"}\n\
{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"PM here\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}\nEOF\n";
    let draft = bin.with_extension("draft");
    std::fs::write(&draft, script).unwrap();
    assert!(Process::new("cp").arg(&draft).arg(&bin).status().unwrap().success());
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn config(claude: &Path, home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        claude_binary: claude.to_string_lossy().into_owned(),
        codex_binary: scratch("missing").join("codex-does-not-exist").to_string_lossy().into_owned(),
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

async fn until(rx: &mut UnboundedReceiver<Event>, seen: &mut Vec<Event>, done: impl Fn(&Event) -> bool) {
    let wait = async {
        while let Some(event) = rx.recv().await {
            let stop = done(&event);
            seen.push(event);
            if stop {
                return;
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(90), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
}

/// The events until the conversation's turn ends: the lane's reply, or the PM's.
async fn turn(rx: &mut UnboundedReceiver<Event>) -> Vec<Event> {
    let mut seen = Vec::new();
    until(rx, &mut seen, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    seen
}

fn shown(seen: &[Event], text: &str) -> usize {
    seen.iter().filter(|e| matches!(e, Event::UserMessage { session: 1, text: t, .. } if t == text)).count()
}

fn said(seen: &[Event]) -> String {
    seen.iter().filter_map(|e| if let Event::TextDelta { session: 1, text } = e { Some(text.as_str()) } else { None }).collect()
}

fn on_main(repo: &Path) -> String {
    let main = Process::new("git").arg("-C").arg(repo).args(["show", "main:public/index.html"]).output().unwrap();
    String::from_utf8_lossy(&main.stdout).into_owned()
}

/// The machine's settings, as a hosted team's: the gateway at `base`.
fn hosted(base: &str) {
    // SAFETY: every test in this binary sets the same values before its runtime starts (the gateway's address
    // is read when a call is made, each test's own until it is set again: one test at a time, `MACHINE`).
    unsafe {
        std::env::set_var("EQUIPE_AI", "credits");
        // Nothing said: the hosted default takes the request (a machine's own `~/.equipe-quick-edit` would win).
        std::env::remove_var("EQUIPE_QUICK_EDIT");
        std::env::set_var("ANTHROPIC_BASE_URL", base);
        std::env::set_var("ANTHROPIC_API_KEY", "eqk_test");
        std::env::set_var("EQUIPE_LOGIN_SESSION", "inside");
        std::env::set_var("EQUIPE_KEYCHAIN", "unlocked");
        std::env::set_var("EQUIPE_REQUEST_SETTLE", "0");
    }
}

/// A hosted squad `acme` on `projects` (the studio site in each), the lane's switch left at its default, the
/// gateway at `base`: the PM is session 1.
async fn squad_on(base: &str, projects: &[PathBuf]) -> (Handle, UnboundedReceiver<Event>, PathBuf) {
    squad_with(base, projects, None).await
}

/// [`squad_on`], the PM's turns answered by `fake` in memory (and kept, with what each was asked) when given.
async fn squad_with(base: &str, projects: &[PathBuf], fake: Option<&equipe_core::launcher::FakeLauncher>) -> (Handle, UnboundedReceiver<Event>, PathBuf) {
    hosted(base);
    for p in projects {
        equipe_core::quick_edit::scenarios::setup(p).unwrap();
    }
    let home = scratch("home");
    squads::create(&home, "acme", &projects[0]).unwrap();
    for p in &projects[1..] {
        squads::add_project(&home, "acme", p).unwrap();
    }
    let (handle, mut events) = match fake {
        Some(fake) => runtime::start_with(config(&claude(), &home), runtime::Seams { launcher: Arc::new(fake.clone()), ..runtime::Seams::default() }),
        None => runtime::start(config(&claude(), &home)),
    };
    handle.send(Command::Start { session: 1, spec: pm(&projects[0]) });
    let mut seen = Vec::new();
    until(&mut events, &mut seen, |e| matches!(e, Event::SessionStarted { session: 1, .. })).await;
    (handle, events, home)
}

/// The PM's conversation, at `project`.
fn pm(project: &Path) -> SessionSpec {
    SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: project.to_owned(), role: Some("pm".into()), squad: Some("acme".into()) }
}

async fn squad(base: &str) -> (Handle, UnboundedReceiver<Event>, PathBuf, PathBuf) {
    let repo = scratch("studio");
    let (handle, events, home) = squad_on(base, std::slice::from_ref(&repo)).await;
    (handle, events, repo, home)
}

/// Two projects, `bakery` and `cafe`, each the studio site.
fn two_projects() -> (PathBuf, PathBuf) {
    let dir = scratch("multi");
    (dir.join("bakery"), dir.join("cafe"))
}

fn say(handle: &Handle, text: &str, about: Option<Option<String>>) {
    handle.send(Command::Submit { session: 1, text: text.into(), about });
}

const ASK: &str = "Could the big heading say \"Find your class\" instead of the studio name?";
const HEADING: &str = "<h1>Willow Yoga Studio</h1>";

#[tokio::test]
async fn a_small_visible_edit_is_made_by_the_lane_shown_in_the_pms_conversation_landed_and_recorded_then_a_hand_off_goes_to_the_pm() {
    let _env = MACHINE.lock().await;
    let mut lane = builds(HEADING, "<h1>Find your class</h1>", "Done: the big heading now says Find your class.");
    // The second request: handed over.
    lane.push(answer("tool_use", json!([{"type": "tool_use", "id": "c", "name": "hand_off", "input": {"note": "The footer is built by the server.", "reason": "server"}}])));
    let (base, sent) = gateway(vec![routes(r#"{"quick": true, "project": null, "why": "copy"}"#), routes(r#"{"quick": true, "project": null, "why": "copy"}"#)], lane);
    let (handle, mut events, repo, home) = squad(&base).await;
    say(&handle, ASK, None);
    let seen = turn(&mut events).await;
    assert!(said(&seen).starts_with("Done: the big heading now says Find your class."), "{}", said(&seen));
    assert_eq!(shown(&seen, ASK), 1, "the person's message, once");
    assert!(seen.iter().any(|e| matches!(e, Event::ToolUse { session: 1, tool, .. } if tool == "Edit")), "the builder's steps show: {seen:#?}");
    assert!(on_main(&repo).contains("<h1>Find your class</h1>"), "landed on main");
    // The router's call first, then the lane's, each tagged for the ledger.
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls.len(), 4);
    assert!(calls[0].routed() && calls[0].body["model"] == "claude-haiku-5-5", "{:?}", calls[0]);
    for c in &calls[1..] {
        assert!(c.has(LANE_TURN) && c.has("x-api-key: eqk_test"), "{}", c.head);
        assert_eq!(c.body["model"], "claude-sonnet-5-5");
    }
    let records = equipe_core::quick_edit::record::read(&home);
    assert_eq!(records.len(), 1);
    assert_eq!((records[0].lane.as_str(), records[0].ending.as_str(), records[0].calls), ("quick", "deployed", 3));
    assert_eq!(records[0].tokens.cache_read, 15000);

    // A request the builder hands over: to the PM, the person's words shown once, the PM's turn answers.
    let footer = "Please add a small footer at the bottom of the page that says \"Questions? Email us\".";
    say(&handle, footer, None);
    let seen = turn(&mut events).await;
    assert_eq!(shown(&seen, footer), 1, "{seen:#?}");
    assert!(said(&seen).contains("PM here"), "the PM answered: {}", said(&seen));
    let records = equipe_core::quick_edit::record::read(&home);
    assert_eq!(records.last().map(|r| r.ending.as_str()), Some("handed_off"));
    drop(handle);
}

#[tokio::test]
async fn an_everyday_request_the_word_router_missed_is_routed_by_the_model_to_the_lane() {
    let _env = MACHINE.lock().await;
    let ask = "영업시간을 평일 10시~8시로 바꾸고 전화번호 02-1234-5678로 수정해줘";
    let (base, sent) = gateway(vec![routes(r#"{"quick": true, "project": null, "why": "hours and phone"}"#)], builds(HEADING, "<h1>Willow Yoga · 02-1234-5678</h1>", "영업시간과 전화번호를 바꿨어요."));
    assert_ne!(equipe_core::quick_edit::route::route(ask, 0), equipe_core::quick_edit::route::Route::Quick, "the words alone turned it away");
    let (handle, mut events, repo, _home) = squad(&base).await;
    say(&handle, ask, None);
    let seen = turn(&mut events).await;
    assert_eq!(shown(&seen, ask), 1, "{seen:#?}");
    assert!(said(&seen).contains("영업시간과 전화번호를 바꿨어요."), "{}", said(&seen));
    assert!(on_main(&repo).contains("02-1234-5678"));
    // Shown before the builder's first step: the message, then the work.
    let first_user = seen.iter().position(|e| matches!(e, Event::UserMessage { .. })).unwrap();
    let first_step = seen.iter().position(|e| matches!(e, Event::ToolUse { .. })).unwrap();
    assert!(first_user < first_step);
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls.iter().map(Call::routed).collect::<Vec<_>>(), [true, false, false, false], "the router, then the lane");
    let project = equipe_core::board::project_name(&repo);
    assert_eq!(calls[0].shown(), json!({"projects": [project], "looking_at": null, "message": ask}));
    assert!(calls[0].has("x-equipe-work: asked") && calls[0].has("x-equipe-role: engineer"), "{}", calls[0].head);
    assert!(!calls[0].head.contains("1234"), "never the person's words in a header");
    assert!(calls[1..].iter().all(|c| c.has(LANE_TURN)));
    drop(handle);
}

#[tokio::test]
async fn in_a_squad_of_two_projects_the_router_picks_the_one_the_message_names_and_an_unclear_one_goes_to_the_pm() {
    let _env = MACHINE.lock().await;
    let (bakery, cafe) = two_projects();
    let (base, sent) = gateway(
        vec![routes(r#"{"quick": true, "project": "cafe", "why": "hours"}"#), routes(r#"{"quick": false, "project": null, "why": "which site"}"#)],
        builds(HEADING, "<h1>Open Saturdays from 9am</h1>", "The cafe site now says you open at 9am on Saturdays."),
    );
    let (handle, mut events, _home) = squad_on(&base, &[bakery.clone(), cafe.clone()]).await;
    // Said to the whole squad (no project on the screen).
    let ask = "On the cafe site, update Saturday hours to 9am";
    say(&handle, ask, Some(None));
    let seen = turn(&mut events).await;
    assert_eq!(shown(&seen, ask), 1, "{seen:#?}");
    assert!(said(&seen).contains("9am"), "{}", said(&seen));
    assert!(on_main(&cafe).contains("Open Saturdays from 9am"), "made on the cafe");
    assert!(!on_main(&bakery).contains("Open Saturdays"), "not on the bakery");
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls[0].shown(), json!({"projects": ["bakery", "cafe"], "looking_at": null, "message": ask}));
    assert!(calls[1].has("x-equipe-app: cafe"), "{}", calls[1].head);

    // Which site, it doesn't say: the PM's, shown once.
    let unclear = "Update the Saturday hours to 9am";
    say(&handle, unclear, Some(None));
    let seen = turn(&mut events).await;
    assert_eq!(shown(&seen, unclear), 1, "{seen:#?}");
    assert!(said(&seen).contains("PM here"), "{}", said(&seen));
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls.iter().filter(|c| c.routed()).count(), 2);
    assert_eq!(calls.iter().filter(|c| !c.routed()).count(), 3, "no builder for the unclear one");
    drop(handle);
}

/// A pause of `project` (its app name) in force, as `stop_work` keeps it.
fn pause(home: &Path, project: &str) {
    let pause: equipe_core::protocol::requests::Stop =
        serde_json::from_value(json!({"id": 0, "words": format!("hold the {project}"), "by": "you", "since": 1, "all": true, "app": project})).unwrap();
    equipe_core::journal::Journal::for_squad(home, "acme").unwrap().stops().create(&pause).unwrap();
}

#[tokio::test]
async fn a_request_about_a_paused_project_never_lands_on_another_one() {
    let _env = MACHINE.lock().await;
    let (bakery, cafe) = two_projects();
    // The router says yes without a name, then names the paused bakery.
    let (base, sent) = gateway(vec![routes(r#"{"quick": true, "project": null, "why": "hours"}"#), routes(r#"{"quick": true, "project": "bakery", "why": "hours"}"#)], Vec::new());
    let (handle, mut events, home) = squad_on(&base, &[bakery.clone(), cafe.clone()]).await;
    pause(&home, "bakery");
    for ask in ["Change the bakery's opening hours to 7am", "Please make the bakery open at 7am on weekdays"] {
        say(&handle, ask, Some(None));
        let seen = turn(&mut events).await;
        assert_eq!(shown(&seen, ask), 1, "{seen:#?}");
        assert!(said(&seen).contains("PM here"), "the PM's: {}", said(&seen));
    }
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "no builder: {calls:?}");
    for c in &calls {
        assert_eq!(c.shown()["projects"], json!(["bakery", "cafe"]), "every project shown: the paused one is not left out to make another the only one");
    }
    assert!(!on_main(&cafe).contains("7am") && !on_main(&bakery).contains("7am"));
    drop(handle);
}

#[tokio::test]
async fn two_projects_that_go_by_one_name_leave_the_message_to_the_pm() {
    let _env = MACHINE.lock().await;
    let (a, b) = (scratch("one").join("cafe"), scratch("two").join("Cafe"));
    let (base, sent) = gateway(vec![routes(r#"{"quick": true, "project": "cafe"}"#)], Vec::new());
    let (handle, mut events, _home) = squad_on(&base, &[a, b]).await;
    let ask = "On the cafe site, update Saturday hours to 9am";
    say(&handle, ask, Some(None));
    let seen = turn(&mut events).await;
    assert_eq!(shown(&seen, ask), 1, "{seen:#?}");
    assert!(said(&seen).contains("PM here"));
    assert!(sent.lock().unwrap().is_empty(), "the router never asked");
    drop(handle);
}

#[tokio::test]
async fn a_pause_made_while_the_builder_works_keeps_its_change_off_main() {
    let _env = MACHINE.lock().await;
    let mut lane = builds(HEADING, "<h1>Find your class</h1>", "Done.");
    // The deploy is asked for a while after the edit: the person pauses the project meanwhile.
    lane[1].delay = Duration::from_millis(1500);
    let (base, sent) = gateway(vec![routes(r#"{"quick": true}"#)], lane);
    let (handle, mut events, repo, home) = squad(&base).await;
    say(&handle, ASK, None);
    let mut seen = Vec::new();
    until(&mut events, &mut seen, |e| matches!(e, Event::ToolUse { session: 1, tool, .. } if tool == "Edit")).await;
    pause(&home, &equipe_core::board::project_name(&repo));
    let rest = turn(&mut events).await;
    seen.extend(rest);
    assert_eq!(shown(&seen, ASK), 1, "{seen:#?}");
    assert!(said(&seen).contains("PM here"), "handed to the PM: {}", said(&seen));
    assert!(!on_main(&repo).contains("Find your class"), "not landed on main");
    let records = equipe_core::quick_edit::record::read(&home);
    assert_eq!((records[0].ending.as_str(), records[0].reason.as_deref()), ("handed_off", Some("held")));
    assert_eq!(sent.lock().unwrap().iter().filter(|c| !c.routed()).count(), 2, "the edit and the deploy asked for; nothing after");
    drop(handle);
}

#[tokio::test]
async fn a_router_error_hands_the_message_to_the_pm_and_what_was_said_meanwhile_follows_in_order_each_shown_once() {
    let _env = MACHINE.lock().await;
    let error = Reply { status: 500, body: json!({"type": "error", "error": {"type": "api_error", "message": "boom"}}), delay: Duration::from_millis(1200) };
    let (base, sent) = gateway(vec![error], Vec::new());
    let (handle, mut events, _repo, _home) = squad(&base).await;
    let (first, second, third) = ("Change the heading colour to navy", "Actually make it dark green", "And the button too, please");
    say(&handle, first, None);
    // Said while the router reads the first.
    say(&handle, second, None);
    say(&handle, third, None);
    let mut seen = Vec::new();
    let all_said = |seen: &[Event]| [first, second, third].iter().all(|t| seen.iter().any(|e| person_said(e).is_some_and(|s| s.contains(t))));
    let wait = async {
        while !all_said(&seen) {
            match events.recv().await {
                Some(e) => seen.push(e),
                None => break,
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(60), wait).await.is_err() {
        panic!("not all said; events so far: {seen:#?}");
    }
    let said_in_order: Vec<String> = seen.iter().filter_map(person_said).collect();
    for t in [first, second, third] {
        assert_eq!(said_in_order.iter().filter(|s| s.contains(t)).count(), 1, "{t} once: {said_in_order:#?}");
    }
    let at = |t: &str| said_in_order.iter().position(|s| s.contains(t)).unwrap();
    assert!(at(first) <= at(second) && at(second) <= at(third), "in order: {said_in_order:#?}");
    let joined = said_in_order.join("\n");
    assert!(joined.find(first) < joined.find(second) && joined.find(second) < joined.find(third), "in order: {joined}");
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "one router call; the rest went to the PM at work: {calls:?}");
    drop(handle);
}

/// The person's words as a conversation shows them: said, or read mid-turn.
fn person_said(e: &Event) -> Option<String> {
    match e {
        Event::UserMessage { session: 1, text, .. } | Event::Steered { session: 1, text, .. } => Some(text.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn a_router_that_doesnt_answer_in_time_leaves_the_message_to_the_pm() {
    let _env = MACHINE.lock().await;
    let late = Reply { delay: Duration::from_secs(8), ..routes(r#"{"quick": true}"#) };
    let (base, sent) = gateway(vec![late], Vec::new());
    let (handle, mut events, _repo, _home) = squad(&base).await;
    let started = std::time::Instant::now();
    say(&handle, ASK, None);
    let seen = turn(&mut events).await;
    assert_eq!(shown(&seen, ASK), 1, "{seen:#?}");
    assert!(said(&seen).contains("PM here"));
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(5) && waited < Duration::from_secs(8), "given up at five seconds: {waited:?}");
    assert_eq!(sent.lock().unwrap().iter().filter(|c| !c.routed()).count(), 0, "no builder");
    drop(handle);
}

/// A code ticket in progress, on `project` (`None`: none named, the squad's first).
fn building(home: &Path, project: Option<&Path>) {
    let ticket: equipe_core::protocol::Ticket = serde_json::from_value(json!({
        "id": 0, "title": "New booking flow", "body": "-", "status": "in_progress", "kind": "code", "owner": "frontend", "assignee": "frontend",
        "project": project, "depends_on": [], "branch": "equipe/frontend-t1", "created_by": "pm", "asks": [], "extra": false,
    }))
    .unwrap();
    let journal = equipe_core::journal::Journal::for_squad(home, "acme").unwrap();
    let id = journal.create_ticket(&ticket).unwrap();
    let mut made = journal.ticket(id).unwrap().unwrap();
    made.status = equipe_core::protocol::TicketStatus::InProgress;
    journal.save_ticket(&made).unwrap();
}

#[tokio::test]
async fn a_project_an_engineer_is_building_on_goes_to_the_pm_without_asking_the_router() {
    let _env = MACHINE.lock().await;
    for named in [true, false] {
        let (base, sent) = gateway(vec![routes(r#"{"quick": true}"#)], builds(HEADING, "<h1>Find your class</h1>", "Done."));
        let (handle, mut events, repo, home) = squad(&base).await;
        // Named, or naming no project: then on the squad's first, as its run would be.
        building(&home, named.then_some(repo.as_path()));
        say(&handle, ASK, None);
        let seen = turn(&mut events).await;
        assert_eq!(shown(&seen, ASK), 1, "{seen:#?}");
        assert!(said(&seen).contains("PM here"));
        assert!(sent.lock().unwrap().is_empty(), "neither the router nor the builder asked (project named: {named})");
        assert!(!on_main(&repo).contains("Find your class"));
        drop(handle);
    }
}

#[tokio::test]
async fn said_later_or_now_while_the_router_reads_everything_follows_in_order_taken_in_once() {
    let _env = MACHINE.lock().await;
    let error = Reply { status: 500, body: json!({"type": "error", "error": {"type": "api_error", "message": "boom"}}), delay: Duration::from_millis(500) };
    let (base, sent) = gateway(vec![error], Vec::new());
    let (handle, mut events, _repo, home) = squad(&base).await;
    let first = "Change the heading colour to navy";
    let second = "Also, when you get to it, the class schedule section should list the Sunday sessions as well";
    let third = "We would like the footer to show our new studio address at 12 Garden Lane, Springfield";
    assert!(second.chars().count() > 60 && third.chars().count() > 60);
    say(&handle, first, None);
    handle.send(Command::SubmitLater { session: 1, text: second.into(), about: None });
    say(&handle, third, None);
    let mut seen = Vec::new();
    let delivered = |seen: &[Event]| [first, second, third].iter().all(|t| seen.iter().any(|e| person_said(e).is_some_and(|s| s.contains(t))));
    let wait = async {
        while !delivered(&seen) {
            match events.recv().await {
                Some(e) => seen.push(e),
                None => break,
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(60), wait).await.is_err() {
        panic!("not all said; events so far: {seen:#?}");
    }
    // In the order said, wherever each first shows: said, steered in, or waiting as a memo.
    let order: Vec<&str> = seen.iter().filter_map(|e| match e {
        Event::UserMessage { session: 1, text, .. } | Event::Steered { session: 1, text, .. } | Event::MessageQueued { session: 1, text, .. } | Event::SteerQueued { session: 1, text, .. } => Some(text.as_str()),
        _ => None,
    }).collect();
    let at = |t: &str| order.iter().position(|s| s.contains(t)).unwrap_or_else(|| panic!("{t}: {order:#?}"));
    assert!(at(first) < at(second) && at(second) < at(third), "{order:#?}");
    let said_out: Vec<String> = seen.iter().filter_map(person_said).collect();
    for t in [first, second, third] {
        assert_eq!(said_out.iter().filter(|s| s.contains(t)).count(), 1, "{t} said once: {said_out:#?}");
    }
    assert_eq!(sent.lock().unwrap().len(), 1, "one router call");
    // Each taken in once: one request each, never two of the same words.
    let rows = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap().requests().open();
    for t in [second, third] {
        assert!(rows.iter().filter(|r| r.words.contains(t)).count() <= 1, "{t}: {:#?}", rows.iter().map(|r| &r.words).collect::<Vec<_>>());
    }
    assert!(rows.iter().any(|r| r.words.contains(third)), "the long request was kept: {:#?}", rows.iter().map(|r| &r.words).collect::<Vec<_>>());
    drop(handle);
}

#[tokio::test]
async fn a_router_answer_for_a_conversation_closed_since_is_dropped_even_when_one_opens_under_its_number() {
    let _env = MACHINE.lock().await;
    let late_yes = Reply { delay: Duration::from_millis(1500), ..routes(r#"{"quick": true}"#) };
    let (base, sent) = gateway(vec![late_yes], builds(HEADING, "<h1>Find your class</h1>", "Done."));
    let (handle, mut events, repo, _home) = squad(&base).await;
    say(&handle, ASK, None);
    // Closed while the router reads it, and opened again under the same number.
    handle.send(Command::Close { session: 1 });
    let mut seen = Vec::new();
    until(&mut events, &mut seen, |e| matches!(e, Event::SessionClosed { session: 1 })).await;
    handle.send(Command::Start { session: 1, spec: pm(&repo) });
    until(&mut events, &mut seen, |e| matches!(e, Event::SessionStarted { session: 1, .. })).await;
    // Past the router's answer, with room to spare.
    let _ = tokio::time::timeout(Duration::from_millis(3000), async {
        while let Some(e) = events.recv().await {
            seen.push(e);
        }
    })
    .await;
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls.iter().filter(|c| c.routed()).count(), 1, "the router was asked");
    assert_eq!(calls.iter().filter(|c| !c.routed()).count(), 0, "no builder for the closed conversation's message");
    assert!(!on_main(&repo).contains("Find your class"), "main unchanged");
    assert_eq!(shown(&seen, ASK), 0, "not shown in the new conversation: {seen:#?}");
    assert!(!seen.iter().any(|e| matches!(e, Event::Error { .. })), "{seen:#?}");
    drop(handle);
}

#[tokio::test]
async fn a_change_refused_for_touching_security_files_reaches_the_pm_as_needing_a_security_review() {
    let _env = MACHINE.lock().await;
    // A file near the top, and one so deep its note runs past what a free-text note keeps.
    let deep = format!("src/{}useradmin.ts", "nested-folder-level/".repeat(32));
    assert!(deep.len() > 600);
    for path in ["src/useradmin.ts".to_owned(), deep] {
        let fake = equipe_core::launcher::FakeLauncher::new();
        for _ in 0..4 {
            let turn = equipe_providers::claude_code::Turn {
                result: equipe_providers::turn::TurnResult { text: "PM here".into(), status: "completed".into(), usage: None },
                session_id: Some("sess-pm".into()),
            };
            fake.answer(Vec::new(), Ok(turn));
        }
        let lane = vec![
            answer("tool_use", json!([{"type": "tool_use", "id": "a", "name": "write_file", "input": {"path": path, "content": "export const label = 'Admins';\n"}}])),
            answer("tool_use", json!([{"type": "tool_use", "id": "b", "name": "deploy", "input": {"summary": "Admin label"}}])),
        ];
        let (base, sent) = gateway(vec![routes(r#"{"quick": true}"#)], lane);
        let repo = scratch("studio");
        let (handle, mut events, home) = squad_with(&base, std::slice::from_ref(&repo), Some(&fake)).await;
        let ask = "Change the label on the admins list to say Team leads";
        say(&handle, ask, None);
        let seen = turn(&mut events).await;
        assert_eq!(shown(&seen, ask), 1, "{seen:#?}");
        assert!(!on_main(&repo).contains("Admins"), "not landed");
        let records = equipe_core::quick_edit::record::read(&home);
        assert_eq!((records[0].ending.as_str(), records[0].reason.as_deref()), ("handed_off", Some("security")));
        assert_eq!(sent.lock().unwrap().len(), 3, "the router, the write and the deploy");
        let prompts: Vec<String> = fake.turns().into_iter().map(|t| t.prompt).collect();
        let told = prompts.iter().find(|p| p.contains(ask)).unwrap_or_else(|| panic!("the PM got the request: {prompts:#?}"));
        assert!(told.contains("independent security review"), "{told}");
        assert!(told.contains(&format!("Changed: {path}.")), "the file's whole path, to its name ({} chars): {told}", path.len());
        drop(handle);
    }
}

/// Sets the router's variable while it lives; unsets it when dropped, a failed test too.
struct WordRouter;

impl WordRouter {
    fn on() -> WordRouter {
        // SAFETY: the other tests of this binary wait on `MACHINE` while this one runs.
        unsafe { std::env::set_var("EQUIPE_QUICK_EDIT_ROUTER", "keywords") };
        WordRouter
    }
}

impl Drop for WordRouter {
    fn drop(&mut self) {
        // SAFETY: as in `WordRouter::on`.
        unsafe { std::env::remove_var("EQUIPE_QUICK_EDIT_ROUTER") };
    }
}

#[tokio::test]
async fn a_machine_that_asks_for_the_word_router_routes_by_words_and_never_calls_the_model_router() {
    let _env = MACHINE.lock().await;
    let _words = WordRouter::on();
    let (base, sent) = gateway(Vec::new(), builds(HEADING, "<h1>Find your class</h1>", "Done."));
    let (handle, mut events, repo, _home) = squad(&base).await;
    say(&handle, ASK, None);
    let seen = turn(&mut events).await;
    assert_eq!(shown(&seen, ASK), 1);
    assert!(on_main(&repo).contains("<h1>Find your class</h1>"));
    // Words it has no list for: the PM's.
    let phone = "Update our phone number to 555-0100";
    say(&handle, phone, None);
    let seen = turn(&mut events).await;
    assert_eq!(shown(&seen, phone), 1);
    assert!(said(&seen).contains("PM here"));
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|c| c.has(LANE_TURN)), "no router call");
    drop(handle);
}
