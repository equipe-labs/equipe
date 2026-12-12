//! One writing agent's read-only helpers in the runtime (`equipe_core::helper_agents`, the `one_writer` lever), on a
//! hosted team that builds directly (`EQUIPE_AI=credits`): with the switch off a change's security check goes to the
//! security member exactly as before; on, it is a read-only helper's — held by the change's builder by name,
//! labelled a check, run in a fresh conversation of the builder's lanes on a short charter that names nobody, with no
//! tool that edits files and the ledger told which check it is; and off again, the next change's check goes back to
//! the member. A builder's lane keeps Claude Code's Explore and Plan agents only while it is on. The switch is read
//! from the process's environment, so this binary holds this one test.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use equipe_core::protocol::rpc::{RunKey, ToolCall, ToolResult};
use equipe_core::protocol::title::TicketLabel;
use equipe_core::protocol::{Access, Command, Event, SessionSpec, Ticket};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-one-writer-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A stand-in `claude`, signed in. Every turn's arguments and ledger headers are kept in `dump` (one file per turn,
/// named for what it runs: a check, or the builder's lane); the builder's ticket turn changes a server file of the
/// product (`api/bookings.js`); every turn answers in a line.
fn claude(dump: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = scratch("bin").join("claude");
    let answer = r#"cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}}
{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#;
    let dump = dump.display();
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\nif [ \"$2\" = --input-format ] && IFS= read -r line; then set -- -p \"$(printf '%s' \"$line\" | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"][\"content\"], end=\"\")')\" \"$@\"; fi\nall=$(printf '%s\\n' \"$@\")\nkeep() {{ f=\"{dump}/$1-$$-$(date +%s)-$RANDOM\"; printf '%s\\n' \"$all\" > \"$f.args\"; printf '%s\\n' \"$ANTHROPIC_CUSTOM_HEADERS\" > \"$f.headers\"; env | grep '^CLAUDE_CODE_DISABLE' > \"$f.env\"; }}\ncase \"$*\" in *\"Security check\"*) keep check;; *\"Test run\"*) keep test;; *\"You're on T-\"*) keep build; sleep 1; mkdir -p api; echo 'export const list = () => [];' > api/bookings.js;; esac\n{answer}\n"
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

/// A PM, an engineer, a security reviewer and QA; the reviewers resting, so a member's review waits on the board.
async fn squad(bin: &Path, repo: &Path, home: &Path) -> (Handle, UnboundedReceiver<Event>) {
    let (handle, mut events) = runtime::start(config(bin, home));
    for (id, role) in (1..).zip(["pm", "engineer", "security", "qa"]) {
        handle.send(Command::Start { session: id, spec: member(repo, role) });
        until(&mut events, |e| matches!(e, Event::SessionStarted { session, .. } if *session == id)).await;
    }
    for resting in ["security", "qa"] {
        handle.send(Command::SetResting { squad: "acme".into(), member: resting.into(), resting: true, stop: false, why: None });
    }
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });
    (handle, events)
}

/// The PM gives the engineer `title`; the engineer hands it in.
async fn handed_in(handle: &Handle, events: &mut UnboundedReceiver<Event>, title: &str) {
    tool(handle, "pm", "create_ticket", json!({ "title": title, "body": "The bookings list members see after sign-in.", "owner": "engineer" })).await;
    let id = handle.snapshot("acme").await.tickets.iter().find(|t| t.title == title).map(|t| t.id).expect("on the board");
    until(events, |e| matches!(e, Event::WorkStarted { ticket, .. } if *ticket == id)).await;
    // Its own run's key: the engineer may have read-only helpers' runs going at the same time.
    let execution = handle.snapshot("acme").await.tickets.iter().find(|t| t.id == id).and_then(|t| t.execution.clone()).expect("its run");
    let run = RunKey { session: execution.session, ticket: id, generation: execution.generation };
    let call = ToolCall { run: Some(run), squad: "acme".into(), member: "engineer".into(), name: "submit_for_review".into(), arguments: json!({ "summary": "Bookings list done.", "changes_screens": false }) };
    let handed = handle.tool(call).await;
    assert!(!handed.is_error, "{handed:?}");
}

async fn check_of(handle: &Handle, title: &str) -> Option<Ticket> {
    let check = format!("Security check: {title}");
    handle.snapshot("acme").await.tickets.into_iter().find(|t| t.title == check)
}

/// The kept turns of `kind` (`check`, `build`), oldest first: (arguments, headers, Claude Code switches).
fn turns(dump: &Path, kind: &str) -> Vec<(String, String, String)> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dump).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "args") && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&format!("{kind}-")))).collect();
    names.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    names.iter().map(|p| (std::fs::read_to_string(p).unwrap_or_default(), std::fs::read_to_string(p.with_extension("headers")).unwrap_or_default(), std::fs::read_to_string(p.with_extension("env")).unwrap_or_default())).collect()
}

#[tokio::test]
async fn a_changes_checks_run_as_read_only_helpers_only_while_one_writer_is_on() {
    let person = scratch("person-home");
    let dump = scratch("turns");
    // SAFETY: the only test in this binary; set before its runtime starts, and the switch flipped between phases.
    unsafe {
        std::env::set_var("HOME", &person);
        std::env::set_var("EQUIPE_AI", "credits");
        std::env::set_var("EQUIPE_MACHINE", "own");
        std::env::set_var("EQUIPE_CHEAP_BUILDER", "0");
        std::env::set_var("EQUIPE_REVIEW_JUDGE", "0");
        std::env::set_var("EQUIPE_ONE_WRITER", "0");
        std::env::set_var("ANTHROPIC_BASE_URL", "http://127.0.0.1:9");
        std::env::set_var("ANTHROPIC_API_KEY", "eqk_test");
        std::env::set_var("EQUIPE_LOGIN_SESSION", "inside");
        std::env::set_var("EQUIPE_KEYCHAIN", "unlocked");
    }
    let (repo, home, bin) = (repo(), scratch("home"), claude(&dump));
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = squad(&bin, &repo, &home).await;

    // Off: the security member's review, as it always was; the builder's lane without Explore and Plan.
    handed_in(&handle, &mut events, "Bookings A").await;
    eventually("A's lane ran", || turns(&dump, "build").len() == 1).await;
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.title == "Security check: Bookings A")).await;
    let a = check_of(&handle, "Bookings A").await.expect("its check");
    assert_eq!((a.owner.as_deref(), a.label), (Some("security"), None), "the member's, unlabelled");
    let built = turns(&dump, "build");
    assert!(built.last().is_some_and(|(_, _, env)| env.contains("CLAUDE_CODE_DISABLE_EXPLORE_PLAN_AGENTS=1")), "{built:?}");
    assert!(built.last().is_some_and(|(_, h, _)| !h.contains("one_writer")), "{built:?}");

    // On: a read-only helper's, in the builder's own lanes; its run carries the helper's charter, no writing tool, and
    // says which check it is in the ledger. The resting security member is not asked.
    unsafe { std::env::set_var("EQUIPE_ONE_WRITER", "1") };
    handed_in(&handle, &mut events, "Bookings B").await;
    eventually("B's lane ran", || turns(&dump, "build").len() == 2).await;
    let built = turns(&dump, "build");
    assert!(built.last().is_some_and(|(_, _, env)| !env.contains("EXPLORE_PLAN")), "the builder keeps Explore and Plan: {built:?}");
    assert!(built.last().is_some_and(|(_, h, _)| h.contains("x-equipe-lever: one_writer")), "{built:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.title == "Security check: Bookings B")).await;
    let b = check_of(&handle, "Bookings B").await.expect("its check");
    assert_eq!((b.owner.as_deref(), b.label), (Some("engineer"), Some(TicketLabel::Check)), "held by its builder, labelled a check");
    eventually("the helper ran", || !turns(&dump, "check").is_empty()).await;
    let (args, headers, _) = turns(&dump, "check").remove(0);
    assert!(!args.contains("--resume"), "a fresh conversation: {args}");
    assert!(args.contains("You are a read-only check that equipe runs"), "the helper's charter: {args}");
    assert!(!args.contains("You are engineer") && !args.contains("Your teammates"), "no member's charter: {args}");
    let disallowed: Vec<&str> = args.lines().skip_while(|l| *l != "--disallowedTools").skip(1).take_while(|l| !l.starts_with("--")).collect();
    for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
        assert!(disallowed.contains(&tool), "{tool} left out: {disallowed:?}");
    }
    assert!(headers.contains("x-equipe-helper: security") && headers.contains("x-equipe-role: security") && headers.contains("x-equipe-member: engineer"), "{headers}");
    assert!(headers.contains("x-equipe-lever: one_writer") && headers.contains("x-equipe-turn: ticket"), "{headers}");

    // Off again: the next change's check goes back to the member.
    unsafe { std::env::set_var("EQUIPE_ONE_WRITER", "0") };
    handed_in(&handle, &mut events, "Bookings C").await;
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.title == "Security check: Bookings C")).await;
    let c = check_of(&handle, "Bookings C").await.expect("its check");
    assert_eq!((c.owner.as_deref(), c.label), (Some("security"), None), "the member's again");
    handle.shutdown().await;
}
