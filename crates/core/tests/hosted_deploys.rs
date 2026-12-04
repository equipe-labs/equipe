//! The platform's site deploys on a hosted team's machine (its sandbox,
//! `EQUIPE_MACHINE=sandbox`), driven the way an engine drives them: each of
//! `deploy_site` (live and preview), `promote_version`, `rollback_site` and
//! `deploy_main` under the squad's deploy policy, a pause of all work, and a
//! ticket the person was promised to see first. Every test in this binary
//! runs as a hosted machine, so the variable is set for the whole process.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use equipe_core::protocol::autonomy::{Kind, Level};
use equipe_core::protocol::rpc::{ToolCall, ToolResult};
use equipe_core::protocol::{Access, Command, Event, SessionSpec};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// This process is a hosted team's machine, for every test in it.
fn hosted_machine() {
    // SAFETY: every test in this binary sets the same values before its runtime starts.
    unsafe {
        std::env::set_var(equipe_core::autonomy::MACHINE_ENV, "sandbox");
        std::env::set_var("EQUIPE_REQUEST_SETTLE", "0");
    }
}

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-hosted-deploys-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A stand-in `claude`, signed in: a prompt saying LONG keeps its turn going
/// a long while, a ticket's turn leaves a change; every turn answers in a line.
fn claude() -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = scratch("bin").join("claude");
    let script = "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}'; exit 0; fi\n\
if [ \"$2\" = --input-format ] && IFS= read -r line; then set -- -p \"$(printf '%s' \"$line\" | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"][\"content\"], end=\"\")')\" \"$@\"; fi\n\
case \"$*\" in *LONG*) exec sleep 30;; *\"You're on T-\"*) echo made > HERO.md;; esac\n\
cat <<EOF\n{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-test\",\"session_id\":\"sess-1\"}\n\
{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}\nEOF\n";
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

async fn until(rx: &mut UnboundedReceiver<Event>, done: impl Fn(&Event) -> bool) {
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
    if tokio::time::timeout(Duration::from_secs(60), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
}

async fn add(handle: &Handle, events: &mut UnboundedReceiver<Event>, id: u64, role: &str, repo: &Path) {
    let spec = SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: repo.to_owned(), role: Some(role.into()), squad: Some("acme".into()) };
    handle.send(Command::Start { session: id, spec });
    until(events, |e| matches!(e, Event::SessionStarted { session, .. } if *session == id)).await;
}

async fn tool(handle: &Handle, member: &str, name: &str, arguments: Value) -> ToolResult {
    handle.tool(ToolCall { run: None, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await
}

/// A squad `acme` with a PM and a frontend member, on a hosted machine.
async fn squad() -> (Handle, UnboundedReceiver<Event>, PathBuf, PathBuf) {
    hosted_machine();
    assert!(equipe_core::autonomy::sandbox_machine(), "this binary runs as a hosted team's machine");
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, "pm", &repo).await;
    add(&handle, &mut events, 2, "frontend", &repo).await;
    (handle, events, repo, home)
}

/// What the frontend member's permission request for a platform tool comes
/// to: `allow` or `deny` at once (with its message), or `asked` — a card put
/// to the person, answered no here.
async fn permission(handle: &Handle, events: &mut UnboundedReceiver<Event>, name: &str, input: &Value) -> (String, String) {
    let asker = handle.clone();
    let arguments = json!({ "tool_name": format!("mcp__equipe-platform__{name}"), "input": input, "tool_use_id": "t" });
    let mut call = tokio::spawn(async move { tool(&asker, "frontend", "approve", arguments).await });
    let said = |result: ToolResult| {
        let verdict: Value = serde_json::from_str(&result.text).unwrap();
        (verdict["behavior"].as_str().unwrap_or_default().to_owned(), verdict["message"].as_str().unwrap_or_default().to_owned())
    };
    let wait = async {
        loop {
            tokio::select! {
                done = &mut call => return said(done.unwrap()),
                Some(event) = events.recv() => if let Event::ApprovalRequested { squad, approval } = event {
                    handle.send(Command::Decide { squad, approval: approval.id, decision: equipe_core::protocol::Decision::Deny, words: None, said: None });
                    let _ = (&mut call).await;
                    return ("asked".to_owned(), String::new());
                },
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), wait).await.expect("the request was answered or put to the person")
}

/// Each site deploy call, with what it should come to.
async fn expect(handle: &Handle, events: &mut UnboundedReceiver<Event>, state: &str, want: [(&str, Value, &str); 5]) -> Vec<String> {
    let mut messages = Vec::new();
    for (name, input, behavior) in want {
        let (got, message) = permission(handle, events, name, &input).await;
        assert_eq!(got, behavior, "{state}: {name} {input}: {message}");
        messages.push(message);
    }
    messages
}

fn live() -> Value {
    json!({})
}

fn preview() -> Value {
    json!({ "preview": true })
}

#[tokio::test]
async fn the_squads_deploy_policy_lets_every_site_deploy_go_or_puts_each_to_the_person_a_preview_included() {
    let (handle, mut events, _repo, _home) = squad().await;
    // The default policy: deploys just done.
    expect(&handle, &mut events, "deploys just done", [
        ("deploy_site", live(), "allow"),
        ("deploy_site", preview(), "allow"),
        ("promote_version", json!({ "version": "v2" }), "allow"),
        ("rollback_site", live(), "allow"),
        ("deploy_main", live(), "allow"),
    ])
    .await;
    // The person keeps deploys for themselves: every one is a card — a preview too, as the platform can make a
    // never-live app's preview public.
    handle.send(Command::SetAutonomy { squad: "acme".into(), kind: Kind::Deploy, level: Level::Ask });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.policy.deploy == Level::Ask)).await;
    expect(&handle, &mut events, "deploys ask the person", [
        ("deploy_site", live(), "asked"),
        ("deploy_site", preview(), "asked"),
        ("promote_version", json!({ "version": "v2" }), "asked"),
        ("rollback_site", live(), "asked"),
        ("deploy_main", live(), "asked"),
    ])
    .await;
    // The outward floor asks whatever the policy.
    assert_eq!(permission(&handle, &mut events, "send_email", &live()).await.0, "asked");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_pause_of_all_work_refuses_what_goes_live_and_puts_a_preview_or_a_rollback_to_the_person() {
    let (handle, mut events, _repo, _home) = squad().await;
    handle.send(Command::Submit { session: 1, text: "Please pause all work right now and don't start anything new.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let paused = tool(&handle, "pm", "stop_work", json!({ "words": "pause everything", "scope": "all" })).await;
    assert!(!paused.is_error && paused.text.contains("Paused all work as S-1"), "{paused:?}");
    let messages = expect(&handle, &mut events, "paused", [
        ("deploy_site", live(), "deny"),
        ("deploy_site", preview(), "asked"),
        ("promote_version", json!({ "version": "v2" }), "deny"),
        ("rollback_site", live(), "asked"),
        ("deploy_main", live(), "deny"),
    ])
    .await;
    for message in [&messages[0], &messages[2], &messages[4]] {
        assert!(message.contains("paused all the team's work (S-1)"), "{message}");
    }
    handle.shutdown().await;
}

#[tokio::test]
async fn work_the_person_will_see_first_goes_to_its_preview_on_its_own_and_never_live() {
    let (handle, mut events, repo, home) = squad().await;
    // The product is live, so a change can be held for the person's yes.
    let deploy: equipe_core::protocol::deploys::Deploy = serde_json::from_value(json!({ "id": 1, "project": "repo", "path": repo, "to": "abc1234", "at": 1 })).unwrap();
    equipe_core::journal::Journal::for_squad(&home, "acme").unwrap().set_deploys(&[deploy]).unwrap();
    // A fix: on a hosted team the person hasn't come back to yet, nothing new of the team's own starts.
    let held = tool(&handle, "pm", "create_ticket", json!({ "title": "Fix the shop's hero", "label": "fix", "body": "Look A.", "owner": "frontend", "wait_for_person": true })).await;
    assert!(!held.is_error, "{held:?}");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let messages = expect(&handle, &mut events, "the person's look first", [
        ("deploy_site", live(), "deny"),
        ("deploy_site", preview(), "allow"),
        ("promote_version", json!({ "version": "v2" }), "deny"),
        ("rollback_site", live(), "asked"),
        ("deploy_main", live(), "deny"),
    ])
    .await;
    for message in [&messages[0], &messages[2], &messages[4]] {
        assert!(message.contains("would see this first") && message.contains("preview"), "{message}");
    }
    // The person keeps deploys for themselves: the preview asks too.
    handle.send(Command::SetAutonomy { squad: "acme".into(), kind: Kind::Deploy, level: Level::Ask });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.policy.deploy == Level::Ask)).await;
    assert_eq!(permission(&handle, &mut events, "deploy_site", &preview()).await.0, "asked");
    handle.shutdown().await;
}
