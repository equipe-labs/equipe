//! The quick-edit lane in the runtime, on a hosted team (`EQUIPE_AI=credits`)
//! whose machine says nothing of the lane (it is on by default since
//! 2026-12-06: `quick_edit::HOSTED_DEFAULT`), against a stand-in gateway
//! that answers the Messages API from a script: the person's small visible
//! edit is taken by the lane, shown in the PM's conversation with the
//! builder's steps and reply, lands on main and is recorded; a request the
//! builder hands over goes to the PM, the person's message shown once.
//! Every test in this binary runs as that machine, so the variables are set
//! for the whole process.

#![cfg(unix)]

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

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-quick-edit-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A gateway that answers the calls with `answers`, in order, and keeps what it was sent.
fn gateway(answers: Vec<Value>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    std::thread::spawn(move || {
        for answer in answers {
            let Ok((mut s, _)) = listener.accept() else { return };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 65536];
            loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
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
                    kept.lock().unwrap().push(json!({"head": head, "body": serde_json::from_slice::<Value>(&buf[i + 4..]).unwrap_or(Value::Null)}));
                    break;
                }
            }
            let body = answer.to_string();
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    (format!("http://127.0.0.1:{port}"), seen)
}

fn answer(stop: &str, content: Value) -> Value {
    json!({"id": "m", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5", "stop_reason": stop, "content": content,
        "usage": {"input_tokens": 12, "cache_creation_input_tokens": 3000, "cache_read_input_tokens": 5000, "output_tokens": 80}})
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

/// A hosted squad `acme` on the studio site, the lane's switch left at its default, the gateway at `base`: the PM is session 1.
async fn squad(base: &str) -> (Handle, UnboundedReceiver<Event>, PathBuf, PathBuf) {
    // SAFETY: every test in this binary sets the same values before its runtime starts.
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
    let repo = scratch("studio");
    equipe_core::quick_edit::scenarios::setup(&repo).unwrap();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    let spec = SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: repo.clone(), role: Some("pm".into()), squad: Some("acme".into()) };
    handle.send(Command::Start { session: 1, spec });
    let mut seen = Vec::new();
    until(&mut events, &mut seen, |e| matches!(e, Event::SessionStarted { session: 1, .. })).await;
    (handle, events, repo, home)
}

const ASK: &str = "Could the big heading say \"Find your class\" instead of the studio name?";

#[tokio::test]
async fn a_small_visible_edit_is_made_by_the_lane_shown_in_the_pms_conversation_landed_and_recorded_then_a_hand_off_goes_to_the_pm() {
    let (base, sent) = gateway(vec![
        answer("tool_use", json!([{"type": "tool_use", "id": "a", "name": "edit_file", "input": {"path": "public/index.html", "old": "<h1>Willow Yoga Studio</h1>", "new": "<h1>Find your class</h1>"}}])),
        answer("tool_use", json!([{"type": "tool_use", "id": "b", "name": "deploy", "input": {"summary": "New heading"}}])),
        answer("end_turn", json!([{"type": "text", "text": "Done: the big heading now says Find your class."}])),
        // The second request: handed over.
        answer("tool_use", json!([{"type": "tool_use", "id": "c", "name": "hand_off", "input": {"note": "The footer is built by the server.", "reason": "server"}}])),
    ]);
    let (handle, mut events, repo, home) = squad(&base).await;
    handle.send(Command::Submit { session: 1, text: ASK.into(), about: None });
    let mut seen = Vec::new();
    until(&mut events, &mut seen, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let said: String = seen.iter().filter_map(|e| if let Event::TextDelta { session: 1, text } = e { Some(text.as_str()) } else { None }).collect();
    assert!(said.starts_with("Done: the big heading now says Find your class."), "{said}");
    assert_eq!(seen.iter().filter(|e| matches!(e, Event::UserMessage { session: 1, .. })).count(), 1, "the person's message, once");
    assert!(seen.iter().any(|e| matches!(e, Event::ToolUse { session: 1, tool, .. } if tool == "Edit")), "the builder's steps show: {seen:#?}");
    let main = Process::new("git").arg("-C").arg(&repo).args(["show", "main:public/index.html"]).output().unwrap();
    assert!(String::from_utf8_lossy(&main.stdout).contains("<h1>Find your class</h1>"), "landed on main");
    // Each call was the lane's, tagged for the ledger, on the lane's model.
    let calls = sent.lock().unwrap().clone();
    assert_eq!(calls.len(), 3);
    for c in &calls {
        let head = c["head"].as_str().unwrap();
        assert!(head.contains("x-equipe-turn: quick_edit") && head.contains("x-api-key: eqk_test"), "{head}");
        assert_eq!(c["body"]["model"], "claude-sonnet-5-5");
    }
    let records = equipe_core::quick_edit::record::read(&home);
    assert_eq!(records.len(), 1);
    assert_eq!((records[0].lane.as_str(), records[0].ending.as_str(), records[0].calls), ("quick", "deployed", 3));
    assert_eq!(records[0].tokens.cache_read, 15000);

    // A request the builder hands over: to the PM, the person's words shown once, the PM's turn answers.
    let footer = "Please add a small footer at the bottom of the page that says \"Questions? Email us\".";
    handle.send(Command::Submit { session: 1, text: footer.into(), about: None });
    let mut seen = Vec::new();
    until(&mut events, &mut seen, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert_eq!(seen.iter().filter(|e| matches!(e, Event::UserMessage { session: 1, text, .. } if text == footer)).count(), 1, "{seen:#?}");
    let said: String = seen.iter().filter_map(|e| if let Event::TextDelta { session: 1, text } = e { Some(text.as_str()) } else { None }).collect();
    assert!(said.contains("PM here"), "the PM answered: {said}");
    let records = equipe_core::quick_edit::record::read(&home);
    assert_eq!(records.last().map(|r| r.ending.as_str()), Some("handed_off"));
    drop(handle);
}
