//! The checklist verdict a live `deploy_site` carries for the version it put
//! up, as a builder's run reports it: a pass on the live build lets the work
//! be handed in without a second `qa_check`, a failure holds the hand-in and
//! the PM's acceptance with what failed, and a later deploy without a verdict
//! needs `qa_check` again. Driven the way an engine and the board server
//! drive it, on a squad with the platform's tools.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use equipe_core::journal::Journal;
use equipe_core::protocol::rpc::{ToolCall, ToolResult};
use equipe_core::protocol::{Access, Command, Event, SessionSpec, TicketStatus};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

const DEPLOY: &str = "mcp__equipe-platform__deploy_site";
const QA_CHECK: &str = "mcp__equipe-platform__qa_check";

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-deploy-qa-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A live deploy's answer, with `qa` as its bound verdict when there is one.
fn deployed(qa: Option<Value>) -> String {
    let mut answer = json!({ "url": "https://hero.example.app", "version_id": "v7", "live_check": { "ok": true } });
    if let Some(qa) = qa {
        answer["qa"] = qa;
    }
    answer.to_string()
}

/// A live deploy's answer as the platform pretty-prints it, well over the
/// screens' 200 lines: the checks it ran beside its bound verdict `qa`.
fn deployed_long(qa: Value) -> String {
    let look: Vec<Value> = (0..40).map(|n| json!({ "key": format!("look_{n}"), "ok": true, "detail": "as designed" })).collect();
    let components: Vec<Value> = (0..30).map(|n| json!(format!("Component{n}"))).collect();
    let answer = json!({
        "url": "https://hero.example.app", "version_id": "v7", "live_check": { "ok": true },
        "design_check": { "ok": true, "findings": [] }, "look_check": { "ok": true, "checks": look }, "components": components, "qa": qa,
    });
    let text = serde_json::to_string_pretty(&answer).unwrap();
    assert!(text.lines().count() > 250, "{} lines", text.lines().count());
    text
}

/// A stand-in `claude`, signed in: a ticket's turn writes `HERO.md` where it
/// runs and makes each platform call in `calls` (its tool, and the answer it
/// gets), in order; every other turn answers in a line.
fn claude(calls: &[(&str, String)]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = scratch("bin");
    let mut lines = vec![json!({ "type": "system", "subtype": "init", "model": "claude-test", "session_id": "sess-1" })];
    for (n, (tool, answer)) in calls.iter().enumerate() {
        let id = format!("toolu_{n}");
        lines.push(json!({ "type": "assistant", "message": { "content": [{ "type": "tool_use", "id": id, "name": tool, "input": { "app": "hero" } }] } }));
        lines.push(json!({ "type": "user", "message": { "content": [{ "type": "tool_result", "tool_use_id": id, "content": [{ "type": "text", "text": answer }] }] } }));
    }
    lines.push(json!({ "type": "result", "subtype": "success", "is_error": false, "result": "ok", "usage": { "input_tokens": 3, "output_tokens": 1 } }));
    let turn = dir.join("turn.jsonl");
    std::fs::write(&turn, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
    let answer = dir.join("answer.jsonl");
    std::fs::write(&answer, [&lines[0], lines.last().unwrap()].map(Value::to_string).join("\n") + "\n").unwrap();
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\nif [ \"$2\" = --input-format ] && IFS= read -r line; then set -- -p \"$(printf '%s' \"$line\" | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"][\"content\"], end=\"\")')\" \"$@\"; fi\ncase \"$*\" in *\"You're on T-\"*) echo \"made by the squad\" > HERO.md; cat '{}'; exit 0;; esac\ncat '{}'\n",
        turn.display(),
        answer.display()
    );
    let bin = dir.join("claude");
    let draft = bin.with_extension("draft");
    std::fs::write(&draft, script).unwrap();
    assert!(Process::new("cp").arg(&draft).arg(&bin).status().unwrap().success());
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn git(dir: &Path, args: &[&str]) {
    let out = Process::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn repo() -> PathBuf {
    let dir = scratch("repo");
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["config", "user.name", "Test"]);
    git(&dir, &["config", "user.email", "test@example.com"]);
    std::fs::write(dir.join("README.md"), "hello\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "init"]);
    dir
}

fn config(claude: &Path, home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        claude_binary: claude.to_string_lossy().into_owned(),
        codex_binary: scratch("missing").join("codex-does-not-exist").to_string_lossy().into_owned(),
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
    if tokio::time::timeout(Duration::from_secs(20), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
    seen
}

fn member(cwd: &Path, role: &str) -> SessionSpec {
    SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: cwd.to_owned(), role: Some(role.into()), squad: Some("acme".into()) }
}

async fn add(handle: &Handle, events: &mut UnboundedReceiver<Event>, id: u64, spec: SessionSpec) {
    handle.send(Command::Start { session: id, spec });
    until(events, |e| matches!(e, Event::SessionStarted { session, .. } if *session == id)).await;
}

async fn tool(handle: &Handle, member: &str, name: &str, arguments: Value) -> ToolResult {
    handle.tool(ToolCall { run: None, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await
}

async fn status(handle: &Handle, id: u32) -> TicketStatus {
    handle.snapshot("acme").await.tickets.iter().find(|t| t.id == id).map(|t| t.status).expect("on the board")
}

/// A squad of a PM and a frontend with the platform's tools, T-1 a code
/// ticket whose run deployed once per answer in `deploys` — each deploy
/// already seen by the runtime. Then the frontend hands it in.
async fn deployed_then_handed_in(deploys: &[String]) -> (Handle, UnboundedReceiver<Event>, PathBuf, ToolResult) {
    let calls: Vec<(&str, String)> = deploys.iter().map(|a| (DEPLOY, a.clone())).collect();
    let run = called_then_handed_in(&calls).await;
    (run.handle, run.events, run.home, run.handed)
}

/// A run's platform calls seen and its work handed in, with how many lines
/// of each call's answer the screens' copy left out.
struct HandedIn {
    handle: Handle,
    events: UnboundedReceiver<Event>,
    home: PathBuf,
    handed: ToolResult,
    cut: Vec<u32>,
}

/// As [`deployed_then_handed_in`], the run making the platform calls in `calls`.
async fn called_then_handed_in(calls: &[(&str, String)]) -> HandedIn {
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(calls), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });
    let platform = equipe_core::squad_mcp::stdio_server("equipe-platform", &["node".to_owned(), "/nonexistent/platform-mcp/server.mjs".to_owned()], None).unwrap();
    handle.send(Command::AddMcpServer { squad: "acme".into(), server: platform, sign_in: false });
    let made = tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend", "kind": "code" })).await;
    assert!(!made.is_error, "{made:?}");
    // Each call's answer is published once the runtime has read it.
    let wanted = calls.len();
    let seen = std::sync::atomic::AtomicUsize::new(0);
    let platform = |tool: &str| tool == DEPLOY || tool == QA_CHECK;
    let shown = until(&mut events, |e| matches!(e, Event::ToolResult { tool, .. } if platform(tool)) && seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 == wanted).await;
    let cut = shown
        .iter()
        .filter_map(|e| match e {
            Event::ToolResult { tool, outcome, .. } if platform(tool) => Some(outcome.skipped),
            _ => None,
        })
        .collect();
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Hero done and live.", "changes_screens": false })).await;
    HandedIn { handle, events, home, handed, cut }
}

fn last_qa_check(home: &Path) -> Option<(bool, String)> {
    Journal::for_squad(home, "acme").unwrap().last_qa_check(1)
}

#[tokio::test]
async fn a_live_deploy_whose_bound_checklist_passed_hands_in_without_a_second_qa_check() {
    let pass = deployed(Some(json!({ "ok": true, "live": true, "url": "https://hero.example.app", "version_id": "v7", "checks": [{ "key": "legal_pages", "ok": true, "detail": "found" }] })));
    let (handle, mut events, home, handed) = deployed_then_handed_in(&[pass]).await;
    assert!(!handed.is_error, "no qa_check asked for: {handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    assert_eq!(last_qa_check(&home), Some((true, String::new())), "kept as a passing check");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_live_deploy_whose_bound_checklist_failed_holds_the_hand_in_and_the_acceptance() {
    let fail = deployed(Some(json!({ "ok": false, "live": true, "checks": [{ "key": "legal_pages", "ok": false, "detail": "no /privacy" }, { "key": "copy_numbers", "ok": false, "review": true }] })));
    let (handle, _events, home, handed) = deployed_then_handed_in(&[fail]).await;
    assert!(handed.is_error && handed.text.contains("last `qa_check` failed") && handed.text.contains("legal_pages: no /privacy"), "{handed:?}");
    assert!(!handed.text.contains("copy_numbers"), "a review finding fails nothing: {handed:?}");
    assert_ne!(status(&handle, 1).await, TicketStatus::Review);
    assert_eq!(last_qa_check(&home), Some((false, "legal_pages: no /privacy".to_owned())));
    let refused = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Looked at it." })).await;
    assert!(refused.is_error && refused.text.contains("last qa_check failed (legal_pages: no /privacy)"), "{refused:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_later_deploy_without_a_verdict_needs_qa_check_again() {
    let pass = deployed(Some(json!({ "ok": true, "live": true, "checks": [] })));
    let files_only = deployed(Some(json!({ "ok": true, "live": false, "checks": [] })));
    let (handle, _events, _home, handed) = deployed_then_handed_in(&[pass, files_only, deployed(None)]).await;
    assert!(handed.is_error && handed.text.contains("Run `qa_check`"), "the earlier pass was of another version: {handed:?}");
    assert_ne!(status(&handle, 1).await, TicketStatus::Review);
    handle.shutdown().await;
}

/// A preview deploy's answer, as the platform gives it: the build on the
/// product's private copy, no live address checked and no bound verdict.
fn previewed() -> String {
    json!({ "app": "hero", "preview": true, "version_id": null, "preview_url": "https://review--hero.example.app", "production_url": "https://hero.example.app" }).to_string()
}

#[tokio::test]
async fn a_preview_after_a_live_pass_needs_qa_check_on_the_preview_and_says_so() {
    let pass = deployed(Some(json!({ "ok": true, "live": true, "checks": [] })));
    let (handle, _events, _home, handed) = deployed_then_handed_in(&[pass, previewed()]).await;
    assert!(handed.is_error && handed.text.contains("Run `qa_check`") && handed.text.contains("`where: \"preview\"`"), "the live pass was of the build before: {handed:?}");
    assert_ne!(status(&handle, 1).await, TicketStatus::Review);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_preview_whose_qa_check_passed_hands_in() {
    let checked = json!({ "ok": true, "url": "https://review--hero.example.app", "checks": [{ "key": "legal_pages", "ok": true, "detail": "found" }] }).to_string();
    let run = called_then_handed_in(&[(DEPLOY, previewed()), (QA_CHECK, checked)]).await;
    let mut events = run.events;
    assert!(!run.handed.is_error, "{:?}", run.handed);
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    run.handle.shutdown().await;
}

#[tokio::test]
async fn a_long_pretty_printed_deploy_is_read_whole_not_as_the_screens_cut_copy() {
    // Passing: handed in on the deploy's own verdict, though the screens show only its tail.
    let pass = deployed_long(json!({ "ok": true, "live": true, "url": "https://hero.example.app", "version_id": "v7", "checks": [{ "key": "legal_pages", "ok": true, "detail": "found" }] }));
    let run = called_then_handed_in(&[(DEPLOY, pass)]).await;
    assert!(run.cut[0] > 0, "the screens' copy was cut: {:?}", run.cut);
    assert!(!run.handed.is_error, "no qa_check asked for: {:?}", run.handed);
    assert_eq!(last_qa_check(&run.home), Some((true, String::new())));
    run.handle.shutdown().await;

    // Failing: held with what failed, and the PM can't accept it.
    let fail = deployed_long(json!({ "ok": false, "live": true, "checks": [{ "key": "legal_pages", "ok": false, "detail": "no /privacy" }, { "key": "copy_numbers", "ok": false, "review": true }] }));
    let run = called_then_handed_in(&[(DEPLOY, fail)]).await;
    assert!(run.cut[0] > 0, "the screens' copy was cut: {:?}", run.cut);
    assert!(run.handed.is_error && run.handed.text.contains("legal_pages: no /privacy"), "{:?}", run.handed);
    assert_eq!(last_qa_check(&run.home), Some((false, "legal_pages: no /privacy".to_owned())));
    let refused = tool(&run.handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Looked at it." })).await;
    assert!(refused.is_error && refused.text.contains("last qa_check failed (legal_pages: no /privacy)"), "{refused:?}");
    run.handle.shutdown().await;
}

#[tokio::test]
async fn a_long_pretty_printed_failing_qa_check_holds_the_hand_in() {
    // Read from the screens' tail it would parse as nothing — "could not run", which lets the hand-in through.
    let mut checks = vec![json!({ "key": "legal_pages", "ok": false, "detail": "no /privacy" })];
    checks.extend((0..60).map(|n| json!({ "key": format!("check_{n}"), "ok": true, "detail": "fine" })));
    let failed = serde_json::to_string_pretty(&json!({ "ok": false, "checks": checks, "next": "Fix every failed check, deploy again and run qa_check again." })).unwrap();
    assert!(failed.lines().count() > 250, "{} lines", failed.lines().count());
    let run = called_then_handed_in(&[(DEPLOY, deployed(None)), (QA_CHECK, failed)]).await;
    assert!(run.cut[1] > 0, "the screens' copy was cut: {:?}", run.cut);
    assert!(run.handed.is_error && run.handed.text.contains("last `qa_check` failed") && run.handed.text.contains("legal_pages: no /privacy"), "{:?}", run.handed);
    assert_ne!(status(&run.handle, 1).await, TicketStatus::Review);
    assert_eq!(last_qa_check(&run.home), Some((false, "legal_pages: no /privacy".to_owned())));
    run.handle.shutdown().await;
}
