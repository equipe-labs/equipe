//! The platform's review judgment in the runtime, on a hosted team that builds
//! directly (`EQUIPE_AI=credits`), against a stand-in platform whose answers
//! the test releases one at a time: with the team's switch off nothing is
//! asked and a change whose ticket speaks of sign-in gets its security check
//! as before; on, the change waits for the judgment and the PM cannot accept
//! it meanwhile, an error adds the security check, a judgment of no risk
//! leaves it out (in place of the ticket's words), and a judgment lost to a
//! restart, even mid-way through deciding, makes what is missing of the reviews
//! an error would have (security and QA) when the PM tries to accept; and the
//! reviews a judgment asks for start as soon as it comes, on an idle squad. The switches are read from the process's environment, so this
//! binary holds this one test.

#![cfg(unix)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use equipe_core::journal::Journal;
use equipe_core::protocol::rpc::{ToolCall, ToolResult};
use equipe_core::protocol::{Access, Command, Event, SessionSpec, TicketStatus};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-review-judge-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A stand-in platform: every review judgment asked is kept and answered with the next `(status, body)` the test
/// sends; anything else is 404.
type Asked = Arc<Mutex<Vec<Value>>>;
type Answers = mpsc::Sender<(u16, String)>;

fn platform() -> (String, Asked, Answers) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (send, answers) = mpsc::channel::<(u16, String)>();
    let answers = Arc::new(Mutex::new(answers));
    let kept = seen.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { return };
            let (kept, answers) = (kept.clone(), answers.clone());
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 65536];
                let (head, body) = loop {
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
                        break (head, buf[i + 4..].to_vec());
                    }
                };
                let (status, answer) = if head.starts_with("post /v1/review/judge ") {
                    kept.lock().unwrap().push(serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null));
                    let next = answers.lock().unwrap().recv();
                    let Ok(next) = next else { return };
                    next
                } else {
                    (404, "{}".to_owned())
                };
                let _ = write!(s, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len());
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), seen, send)
}

/// A stand-in `claude`, signed in: a builder's ticket turn changes a server file of the product (`api/bookings.js`),
/// which both the security reviewer and QA review; every turn answers in a line.
fn claude() -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = scratch("bin").join("claude");
    let answer = r#"cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}}
{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#;
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\nif [ \"$2\" = --input-format ] && IFS= read -r line; then set -- -p \"$(printf '%s' \"$line\" | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"][\"content\"], end=\"\")')\" \"$@\"; fi\ncase \"$*\" in *\"Security check\"*|*\"Test run\"*) ;; *\"You're on T-\"*) sleep 1; mkdir -p api; echo 'export const list = () => [];' > api/bookings.js;; esac\n{answer}\n"
    );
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
    if tokio::time::timeout(Duration::from_secs(30), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
}

/// Waits, a little at a time, for `done` to hold.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..300 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never: {what}");
}

fn member(cwd: &Path, role: &str) -> SessionSpec {
    SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: cwd.to_owned(), role: Some(role.into()), squad: Some("acme".into()) }
}

async fn tool(handle: &Handle, member: &str, name: &str, arguments: Value) -> ToolResult {
    handle.tool(ToolCall { run: None, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await
}

/// A PM, an engineer, a security reviewer and QA; with `resting`, both reviewers rest so their reviews wait on the board.
async fn squad(bin: &Path, repo: &Path, home: &Path, resting: bool) -> (Handle, UnboundedReceiver<Event>) {
    let (handle, mut events) = runtime::start(config(bin, home));
    for (id, role) in (1..).zip(["pm", "engineer", "security", "qa"]) {
        handle.send(Command::Start { session: id, spec: member(repo, role) });
        until(&mut events, |e| matches!(e, Event::SessionStarted { session, .. } if *session == id)).await;
    }
    for reviewer in ["security", "qa"].into_iter().filter(|_| resting) {
        handle.send(Command::SetResting { squad: "acme".into(), member: reviewer.into(), resting: true, stop: false, why: None });
    }
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });
    (handle, events)
}

/// The PM gives the engineer `title`; the engineer hands it in. Its ticket's id.
async fn handed_in(handle: &Handle, events: &mut UnboundedReceiver<Event>, title: &str) -> u32 {
    tool(handle, "pm", "create_ticket", json!({ "title": title, "body": "The bookings list members see after sign-in.", "owner": "engineer" })).await;
    let id = handle.snapshot("acme").await.tickets.iter().find(|t| t.title == title).map(|t| t.id).expect("on the board");
    until(events, |e| matches!(e, Event::WorkStarted { ticket, .. } if *ticket == id)).await;
    let handed = tool(handle, "engineer", "submit_for_review", json!({ "summary": "Bookings list done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    id
}

async fn checks_of(handle: &Handle, title: &str) -> usize {
    let check = format!("Security check: {title}");
    handle.snapshot("acme").await.tickets.iter().filter(|t| t.title == check).count()
}

/// The review tickets made for the change `title`, by kind, sorted.
async fn reviews_of(handle: &Handle, title: &str) -> Vec<String> {
    let mut kinds: Vec<String> = handle.snapshot("acme").await.tickets.iter().filter_map(|t| t.title.strip_suffix(&format!(": {title}")).map(str::to_owned)).collect();
    kinds.sort();
    kinds
}

fn kinds(home: &Path, id: u32) -> Vec<String> {
    Journal::for_squad(home, "acme").unwrap().ticket_history(id).unwrap().into_iter().map(|(_, kind, _)| kind).collect()
}

const NO_RISK: &str = r#"{"state":"judged","risk":[],"personal":false,"broad":false,"by":{"backend":"fixture","model":"fixture","prompt":"rj-v1"},"input":"0123456789abcdef"}"#;

#[tokio::test]
async fn a_change_waits_for_its_review_judgment_and_only_a_judgment_of_no_risk_leaves_its_security_check_out() {
    let (url, asked, answer) = platform();
    let person = scratch("person-home");
    let settings = person.join("platform.env");
    std::fs::write(&settings, format!("PLATFORM_URL={url}\nPLATFORM_KEY=eqk_team_test\n")).unwrap();
    // SAFETY: the only test in this binary; set before its runtime starts, and the switch flipped between phases.
    unsafe {
        std::env::set_var("HOME", &person);
        std::env::set_var("EQUIPE_AI", "credits");
        // Not a hosted sandbox (on Linux the credits profile would make it one): the PM's tickets are not held back
        // until the person engages, which is not what this looks at.
        std::env::set_var("EQUIPE_MACHINE", "own");
        std::env::set_var("EQUIPE_PLATFORM_ENV", &settings);
        std::env::set_var("EQUIPE_CHEAP_BUILDER", "0");
        std::env::set_var("EQUIPE_REVIEW_JUDGE", "0");
        std::env::set_var("ANTHROPIC_BASE_URL", "http://127.0.0.1:9");
        std::env::set_var("ANTHROPIC_API_KEY", "eqk_test");
        std::env::set_var("EQUIPE_LOGIN_SESSION", "inside");
        std::env::set_var("EQUIPE_KEYCHAIN", "unlocked");
    }
    let (untouched, repo, home, bin) = (repo(), repo(), scratch("home"), claude());
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = squad(&bin, &repo, &home, true).await;

    // Off: nothing is asked; the server change gets its security check as before.
    handed_in(&handle, &mut events, "Bookings A").await;
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.title == "Security check: Bookings A")).await;
    assert_eq!(asked.lock().unwrap().len(), 0, "nothing asked with the switch off");

    // On: the change waits; the PM cannot accept it meanwhile; the platform failing adds the security check.
    unsafe { std::env::set_var("EQUIPE_REVIEW_JUDGE", "1") };
    let b = handed_in(&handle, &mut events, "Bookings B").await;
    eventually("B's judgment asked", || asked.lock().unwrap().len() == 1).await;
    let request = asked.lock().unwrap()[0].clone();
    assert_eq!(request["ticket"]["title"], "Bookings B");
    assert!(request["change"]["diff"].as_str().is_some_and(|d| d.contains("api/bookings.js")), "{request}");
    let held = tool(&handle, "pm", "accept_work", json!({ "tickets": [b], "checked": "Diff read." })).await;
    assert!(held.text.contains("waits for the judgment"), "{held:?}");
    assert_eq!(checks_of(&handle, "Bookings B").await, 0, "no check before the judgment");
    answer.send((500, "{}".into())).unwrap();
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.title == "Security check: Bookings B")).await;
    assert!(kinds(&home, b).iter().any(|k| k == "review unjudged"), "{:?}", kinds(&home, b));
    assert_eq!(checks_of(&handle, "Bookings B").await, 1);
    let with_error = reviews_of(&handle, "Bookings B").await;
    assert_eq!(with_error, ["Security check", "Test run"], "no judgment: every review the change's files call for");

    // A judgment of no risk: no security check, and the PM can accept it.
    let c = handed_in(&handle, &mut events, "Bookings C").await;
    eventually("C's judgment asked", || asked.lock().unwrap().len() == 2).await;
    let held = tool(&handle, "pm", "accept_work", json!({ "tickets": [c], "checked": "Diff read." })).await;
    assert!(held.text.contains("waits for the judgment"), "{held:?}");
    answer.send((200, NO_RISK.into())).unwrap();
    eventually("C judged", || kinds(&home, c).iter().any(|k| k == "review judged")).await;
    eventually("C's checks skipped", || kinds(&home, c).iter().any(|k| k == "reviews skipped")).await;
    assert_eq!(checks_of(&handle, "Bookings C").await, 0, "a judgment of no risk leaves the check out");
    let ok = tool(&handle, "pm", "accept_work", json!({ "tickets": [c], "checked": "Diff read: the list renders." })).await;
    assert!(!ok.is_error && ok.text.contains(&format!("Accepted T-{c}")), "{ok:?}");

    // Lost to a restart while it waited, and stopped as a daemon stopped mid-way through deciding would leave it: its
    // security check made but not its QA run, and QA recorded as skipped (written here while the daemon is down).
    // The PM's acceptance makes what is missing of the reviews an error gives, once, and waits for them.
    let d = handed_in(&handle, &mut events, "Bookings D").await;
    eventually("D's judgment asked", || asked.lock().unwrap().len() == 3).await;
    handle.shutdown().await;
    drop(events);
    {
        let journal = Journal::for_squad(&home, "acme").unwrap();
        let mut check = journal.ticket(d).unwrap().unwrap();
        check.title = "Security check: Bookings D".into();
        (check.owner, check.assignee, check.status, check.branch, check.worktree) = (Some("security".into()), None, TicketStatus::Todo, None, None);
        let made = journal.create_ticket(&check).unwrap();
        journal.start_independent_review(made, d, "security", 1).unwrap();
        journal.ticket_event(d, "equipe", "reviews skipped", "no separate QA run").unwrap();
    }
    // The members come back with the daemon (kept for a restart).
    let (handle, _events) = runtime::start(config(&bin, &home));
    let status = handle.snapshot("acme").await.tickets.iter().find(|t| t.id == d).map(|t| t.status);
    assert_eq!(status, Some(TicketStatus::Review));
    assert_eq!(reviews_of(&handle, "Bookings D").await, ["Security check"]);
    let held = tool(&handle, "pm", "accept_work", json!({ "tickets": [d], "checked": "Diff read." })).await;
    assert!(held.text.contains("lost on a restart"), "{held:?}");
    assert_eq!(reviews_of(&handle, "Bookings D").await, with_error, "a restart gives it the reviews an error would");
    let again = tool(&handle, "pm", "accept_work", json!({ "tickets": [d], "checked": "Diff read." })).await;
    assert!(again.text.contains("independent review is still running"), "{again:?}");
    assert_eq!(reviews_of(&handle, "Bookings D").await, with_error, "made once");
    handle.shutdown().await;

    // Reviewers free, nobody else at work: the reviews start on the judgment itself. No turn's end follows it to hand
    // them out, so they sat on the board until the self-watch found an idle squad, 30 to 40 minutes later.
    // A project of its own: C's landing put the same file on the other's main, so the change would be none there.
    let home = scratch("home-free");
    squads::create(&home, "acme", &untouched).unwrap();
    let (handle, mut events) = squad(&bin, &untouched, &home, false).await;
    handed_in(&handle, &mut events, "Bookings E").await;
    eventually("E's judgment asked", || asked.lock().unwrap().len() == 4).await;
    // The first answer goes to D's ask, still open at the stand-in platform; the second is E's.
    answer.send((500, "{}".into())).unwrap();
    answer.send((500, "{}".into())).unwrap();
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.title == "Security check: Bookings E")).await;
    let security = handle.snapshot("acme").await.tickets.iter().find(|t| t.title == "Security check: Bookings E").map(|t| t.id).expect("on the board");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket, .. } if *ticket == security)).await;
    drop(answer);
    handle.shutdown().await;
}
