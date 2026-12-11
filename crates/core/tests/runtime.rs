//! The runtime, driven the way a screen drives it: commands in, events out.
//! A stand-in `claude` plays the engine, so no network or login is needed.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use equipe_core::journal::{self, Journal};
use equipe_core::protocol::rpc::{RunKey, ToolCall, ToolResult};
use equipe_core::protocol::{
    Access, Command, CompactTrigger, Engine, Entry, Event, OffMain, Priority, RoleModel, SessionSpec, SessionState, Ticket, TicketDraft, TicketEdit, TicketStatus, TurnOutcome,
};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::{squad_home, squads};
use equipe_providers::CredentialStore;
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Now, in unix seconds.
fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// A fresh directory. A counter, not the clock: two tests in the same
/// microsecond (macOS clock resolution) must never share one.
fn scratch(name: &str) -> PathBuf {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    equipe_core::scratch::sweep_once(&SWEPT, "equipe-rt-");
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-rt-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A fresh project directory called `name`, as the board names projects.
fn named(name: &str) -> PathBuf {
    let dir = scratch(name).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A stand-in `claude`: answers `auth status`, and runs `turn` for a turn.
fn fake_claude(logged_in: bool, turn: &str) -> PathBuf {
    let bin = scratch("bin").join("claude");
    // A turn's prompt comes in on stdin, as Claude Code's stream-json; put in
    // front of the arguments as `-p <prompt>`, where a test looks for it.
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":{logged_in},\"authMethod\":\"claude.ai\"}}'; exit 0; fi\nif [ \"$2\" = --input-format ] && IFS= read -r line; then set -- -p \"$(printf '%s' \"$line\" | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"][\"content\"], end=\"\")')\" \"$@\"; fi\n{turn}\n"
    );
    write_script(&bin, &script);
    bin
}

/// A turn that answers `text` the way Claude Code streams it.
fn answering(text: &str) -> String {
    format!(
        r#"cat <<EOF
{{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}}
{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"{text}"}}}}}}
{{"type":"result","subtype":"success","is_error":false,"result":"{text}","usage":{{"input_tokens":3,"output_tokens":1}}}}
EOF"#
    )
}

/// A stand-in `claude` that also writes down the arguments of every turn, one
/// file per call, in order.
fn recording_claude(turn: &str) -> (PathBuf, PathBuf) {
    let calls = scratch("calls");
    let record = format!("{}{turn}", RECORD_CALL.replace("{dir}", &calls.display().to_string()));
    (fake_claude(true, &record), calls)
}

/// Shell that writes down a call's arguments in `{dir}`, as [`calls`] reads them.
/// Each call takes its number by making a directory of it, which only one call can
/// do, so two that start at once never share one; and its file is written aside and
/// moved into place whole, so a test never reads a call half written down.
const RECORD_CALL: &str = "n=0\nwhile ! mkdir '{dir}/.n-'$n 2>/dev/null; do n=$((n+1)); done\n\
for a in \"$@\"; do printf '%s\\n<<arg>>\\n' \"$a\"; done > '{dir}/.call-'$$\n\
mv '{dir}/.call-'$$ '{dir}/call-'$(printf %03d $n)-$$\n";

/// Each recorded turn's arguments, oldest first.
fn calls(dir: &Path) -> Vec<Vec<String>> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("call-"))
        .map(|e| e.path())
        .collect();
    files.sort();
    files
        .iter()
        .map(|f| {
            let text = std::fs::read_to_string(f).unwrap();
            text.split("\n<<arg>>\n").filter(|a| !a.is_empty()).map(str::to_owned).collect()
        })
        .collect()
}

/// How many times a test looks again, 50 ms apart, for something a turn does a
/// moment after the event that asks for it: thirty seconds, for a busy CI runner.
const LOOKS: usize = 600;

/// The latest turn's arguments once its prompt is what `wanted` looks for: a
/// turn starts a moment after the event that asks for it — longer on a busy
/// machine. After thirty seconds, the latest anyway, for the test to show.
async fn latest_call(dir: &Path, wanted: impl Fn(&str) -> bool) -> Vec<String> {
    for _ in 0..LOOKS {
        // Two turns that start at once number their calls in the order they
        // started, and the later may be written down first: the latest two are
        // looked at.
        if let Some(call) = calls(dir).into_iter().rev().take(2).find(|call| arg(call, "-p").is_some_and(&wanted)) {
            return call;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    calls(dir).pop().unwrap()
}

/// The newest of all the calls so far that `wanted`, waited for: for a call
/// that other turns, running beside it, may have followed with several more.
async fn any_call(dir: &Path, wanted: impl Fn(&str) -> bool) -> Vec<String> {
    for _ in 0..LOOKS {
        if let Some(call) = calls(dir).into_iter().rev().find(|call| arg(call, "-p").is_some_and(&wanted)) {
            return call;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    calls(dir).pop().unwrap()
}

/// The value following `flag` in one call's arguments.
fn arg<'a>(call: &'a [String], flag: &str) -> Option<&'a str> {
    call.iter().position(|a| a == flag).and_then(|i| call.get(i + 1)).map(String::as_str)
}

fn config(claude: &Path, home: &Path, persist: bool) -> Config {
    Config {
        // No Codex login here, so Claude Code is the engine that's ready.
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        claude_binary: claude.to_string_lossy().into_owned(),
        // No Codex CLI either: the person's own must never run in a test.
        codex_binary: "/nonexistent/codex".into(),
        persist,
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

fn start(claude: &Path) -> (Handle, UnboundedReceiver<Event>) {
    runtime::start(config(claude, &scratch("home"), false))
}

/// Collect events until one matches, failing after a timeout.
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
    if tokio::time::timeout(Duration::from_secs(45), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
    seen
}

/// The run member `of` opened last among the events seen: where its ticket's
/// turns run, beside its own conversation.
fn run_in(seen: &[Event], of: u64) -> u64 {
    seen.iter().rev().find_map(|e| match e {
        Event::RunOpened { session, of: o, .. } if *o == of => Some(*session),
        _ => None,
    })
    .unwrap_or_else(|| panic!("no run of {of}: {seen:#?}"))
}

/// Every event in the next `ms` milliseconds.
async fn within(rx: &mut UnboundedReceiver<Event>, ms: u64) -> Vec<Event> {
    let mut seen = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(ms), async {
        while let Some(event) = rx.recv().await {
            seen.push(event);
        }
    })
    .await;
    seen
}

fn spec(cwd: &Path, access: Access) -> SessionSpec {
    SessionSpec { engine: None, model: None, access, cwd: cwd.to_owned(), role: None, squad: None }
}

/// A member of the squad `acme`, joining from `cwd`.
fn member(cwd: &Path, role: &str) -> SessionSpec {
    SessionSpec { role: Some(role.into()), squad: Some("acme".into()), ..spec(cwd, Access::ReadOnly) }
}

fn text_of(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            Event::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Process::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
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

/// A home where the squad `acme` works on `projects`.
fn squad_home(projects: &[&Path]) -> PathBuf {
    let home = scratch("home");
    squads::create(&home, "acme", projects[0]).unwrap();
    for project in &projects[1..] {
        squads::add_project(&home, "acme", project).unwrap();
    }
    home
}

/// Add a member and wait until it has started.
async fn add(handle: &Handle, events: &mut UnboundedReceiver<Event>, id: u64, spec: SessionSpec) {
    handle.send(Command::Start { session: id, spec });
    until(events, |e| matches!(e, Event::SessionStarted { session, .. } if *session == id)).await;
}

async fn tool(handle: &Handle, member: &str, name: &str, arguments: serde_json::Value) -> ToolResult {
    handle.tool(ToolCall { run: None, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await
}

/// A tool call from the run of `ticket`, as its board server makes it.
async fn tool_on(handle: &Handle, member: &str, ticket: u32, name: &str, arguments: serde_json::Value) -> ToolResult {
    let snapshot = handle.snapshot("acme").await;
    let run = snapshot.sessions.iter().find_map(|s| s.run.filter(|r| r.ticket == ticket).map(|r| RunKey { session: s.session, ticket, generation: r.generation }));
    assert!(run.is_some(), "T-{ticket} runs: {:#?}", snapshot.sessions);
    handle.tool(ToolCall { run, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await
}

fn ticket_changed(events: &[Event]) -> Vec<Ticket> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::TicketChanged { ticket, .. } => Some(ticket.clone()),
            _ => None,
        })
        .collect()
}

// ── plain sessions (`equipe try`) ──

#[tokio::test]
async fn a_turn_streams_text_and_ends() {
    let claude = fake_claude(true, &answering("pong"));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    let started = until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    assert!(matches!(started.last(), Some(Event::SessionStarted { engine: Engine::Claude, workspace: None, .. })));

    handle.send(Command::Submit { session: 1, text: "ping".into(), about: None });
    let turn = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert_eq!(text_of(&turn), "pong");
    assert!(turn.iter().any(|e| matches!(e, Event::ModelKnown { model, .. } if model == "claude-test")));
    assert!(matches!(turn.last(), Some(Event::TurnEnded { outcome: TurnOutcome::Completed, usage: Some(_), .. })));
}

#[tokio::test]
async fn the_second_turn_continues_the_conversation() {
    // The stand-in answers "resumed" only when asked to continue sess-1.
    let claude = fake_claude(
        true,
        &format!("case \"$*\" in *\"--resume sess-1\"*) T=resumed;; *) T=fresh;; esac\n{}", answering("$T")),
    );
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;

    handle.send(Command::Submit { session: 1, text: "one".into(), about: None });
    let first = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.send(Command::Submit { session: 1, text: "two".into(), about: None });
    let second = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert_eq!(text_of(&first), "fresh");
    assert_eq!(text_of(&second), "resumed");
}

#[tokio::test]
async fn an_editing_session_lands_its_changes_on_a_branch() {
    let repo = repo();
    let claude = fake_claude(true, &format!("echo 'agent was here' > NOTE.md\n{}", answering("done")));
    let (handle, mut events) = start(&claude);

    handle.send(Command::Start { session: 1, spec: spec(&repo, Access::EditFiles) });
    let started = until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    let Some(Event::SessionStarted { workspace: Some(workspace), .. }) = started.last() else {
        panic!("no workspace: {started:#?}");
    };
    assert!(workspace.branch.starts_with("equipe/try-"));

    handle.send(Command::Submit { session: 1, text: "leave a note".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.send(Command::Close { session: 1 });
    let closed = until(&mut events, |e| matches!(e, Event::SessionClosed { .. })).await;

    let landed = closed.iter().find_map(|e| match e {
        Event::BranchLanded { branch, stat, .. } => Some((branch.clone(), stat.clone())),
        _ => None,
    });
    let (branch, stat) = landed.unwrap_or_else(|| panic!("no branch landed; events: {closed:#?}"));
    assert!(stat.contains("NOTE.md"), "{stat}");
    assert_eq!(git(&repo, &["show", &format!("{branch}:NOTE.md")]), "agent was here");
    // The user's checkout never saw the change.
    assert!(!repo.join("NOTE.md").exists());
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    assert!(!workspace.path.exists(), "the worktree is cleaned up");
}

#[tokio::test]
async fn an_editing_session_that_changes_nothing_keeps_no_branch() {
    let repo = repo();
    let claude = fake_claude(true, &answering("nothing to do"));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&repo, Access::EditFiles) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "look around".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.send(Command::Close { session: 1 });
    let closed = until(&mut events, |e| matches!(e, Event::SessionClosed { .. })).await;
    assert!(closed.iter().any(|e| matches!(e, Event::NothingChanged { .. })));
    assert_eq!(git(&repo, &["branch", "--list", "equipe/*"]), "");
}

#[tokio::test]
async fn esc_stops_a_running_turn_right_away() {
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;

    handle.send(Command::Submit { session: 1, text: "take forever".into(), about: None });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let asked = std::time::Instant::now();
    handle.send(Command::Interrupt { session: 1 });
    let ended = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(matches!(ended.last(), Some(Event::TurnEnded { outcome: TurnOutcome::Interrupted, .. })));
    assert!(asked.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_message_sent_mid_turn_waits_as_a_memo() {
    // Each turn takes a moment, long enough to leave a memo during the first.
    let claude = fake_claude(true, &format!("sleep 1\n{}", answering("ok")));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "first".into(), about: None });
    // For after this turn: they don't steer it.
    handle.send(Command::SubmitLater { session: 1, text: "also this".into(), about: None });
    handle.send(Command::SubmitLater { session: 1, text: "and this".into(), about: None });

    let first = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let memos: Vec<_> = first
        .iter()
        .filter_map(|e| match e {
            Event::MessageQueued { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(memos, ["also this", "and this"]);
    assert!(!first.iter().any(|e| matches!(e, Event::Error { .. })), "a memo is not an error: {first:#?}");

    // When the turn ends, the memos arrive together as the next message.
    let second = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(matches!(&second[0], Event::UserMessage { text, .. } if text == "also this\n\nand this"), "{second:#?}");
}

#[tokio::test]
async fn a_memo_taken_back_is_never_delivered() {
    let claude = fake_claude(true, &format!("sleep 1\n{}", answering("ok")));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "first".into(), about: None });
    handle.send(Command::SubmitLater { session: 1, text: "keep this".into(), about: None });
    handle.send(Command::SubmitLater { session: 1, text: "never mind".into(), about: None });
    handle.send(Command::Unqueue { session: 1, text: "never mind".into() });
    // A memo nobody left: nothing happens.
    handle.send(Command::Unqueue { session: 1, text: "not a memo".into() });

    let first = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let withdrawn: Vec<_> = first.iter().filter_map(|e| if let Event::MemoWithdrawn { text, .. } = e { Some(text.as_str()) } else { None }).collect();
    assert_eq!(withdrawn, ["never mind"]);
    let second = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(matches!(&second[0], Event::UserMessage { text, .. } if text == "keep this"), "{second:#?}");
}

#[tokio::test]
async fn the_effort_asked_for_reaches_claude_code() {
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::SetEffort { session: 1, effort: Some(" XHigh ".into()) });
    handle.send(Command::Submit { session: 1, text: "think".into(), about: None });
    let turn = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(turn.iter().any(|e| matches!(e, Event::Notice { text, .. } if text.contains("effort xhigh"))), "{turn:#?}");
    let args = calls(&recorded).pop().expect("a turn ran");
    assert!(args.windows(2).any(|w| w[0] == "--effort" && w[1] == "xhigh"), "{args:?}");
}

#[tokio::test]
async fn a_screen_attaching_sees_the_effort_each_member_thinks_at() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::SetEffort { session: 1, effort: Some("High".into()) });
    until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("effort"))).await;
    let effort = |snapshot: equipe_core::protocol::Snapshot| snapshot.sessions.iter().find(|s| s.session == 1).and_then(|s| s.effort.clone());
    assert_eq!(effort(handle.snapshot("acme").await).as_deref(), Some("high"));
    handle.send(Command::SetEffort { session: 1, effort: None });
    until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("default effort"))).await;
    assert_eq!(effort(handle.snapshot("acme").await), None, "back on the engine's default");
    handle.shutdown().await;
}

/// A reply in Claude Code's stream that holds one fenced block: `body` its
/// lines, `\n` between them (fences as ```: the stand-in's heredoc reads backticks).
fn answering_block(info: &str, body: &str) -> String {
    answering(&format!("The flow:\\n\\u0060\\u0060\\u0060{info}\\n{body}\\n\\u0060\\u0060\\u0060\\nThat is all."))
}

#[tokio::test]
async fn a_replys_mermaid_goes_to_the_screens_drawn_light_and_dark() {
    let repo = repo();
    let claude = fake_claude(true, &answering_block("mermaid", "flowchart LR\\n  A[Ask] --> B[Show]"));
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "how does it go?".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::VisualsRendered { .. })).await;
    assert!(text_of(&seen).contains("```mermaid\nflowchart LR"), "the source goes as it was: {}", text_of(&seen));
    let Some(Event::VisualsRendered { session: 1, visuals }) = seen.last() else { panic!("{seen:#?}") };
    assert_eq!(visuals.len(), 1);
    let drawn = &visuals[0];
    assert_eq!((drawn.kind.as_str(), drawn.key.clone()), ("mermaid", equipe_core::visuals::diagram::key("flowchart LR\n  A[Ask] --> B[Show]")));
    for image in [&drawn.light, &drawn.dark] {
        assert!(image.path.starts_with(&*home.join("squads/acme/visuals").to_string_lossy()), "{}", image.path);
        assert!(std::fs::read(&image.path).unwrap().starts_with(b"\x89PNG"));
        // A phone reads it as any picture, no bigger than it asks.
        let ask = equipe_core::protocol::rpc::ReadImage { squad: "acme".into(), path: image.path.clone(), max: Some(320) };
        let read = equipe_core::visuals::serve(&home, &ask, Some(equipe_core::visuals::PHONE_SIDE)).unwrap();
        assert_eq!(read.mime, "image/png");
        let other = equipe_core::protocol::rpc::ReadImage { squad: "zeta".into(), ..ask };
        assert!(equipe_core::visuals::serve(&home, &other, None).is_err(), "another squad's diagram isn't given");
    }
    // A screen attaching later has it too.
    let snapshot = handle.snapshot("acme").await;
    assert_eq!(snapshot.sessions.iter().find(|s| s.session == 1).unwrap().visuals, *visuals);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_mermaid_block_that_wont_draw_goes_as_its_source_only() {
    let repo = repo();
    let claude = fake_claude(true, &answering_block("mermaid", "this is {{{ not --> a diagram"));
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "draw it".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(text_of(&seen).contains("```mermaid\nthis is {{{ not --> a diagram\n```"), "{}", text_of(&seen));
    let later = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(event) = events.recv().await {
            if matches!(event, Event::VisualsRendered { .. }) {
                return event;
            }
        }
        unreachable!()
    })
    .await;
    assert!(later.is_err(), "nothing drawn is told: {later:?}");
    assert!(handle.snapshot("acme").await.sessions.iter().all(|s| s.visuals.is_empty()));
    handle.shutdown().await;
}

#[tokio::test]
async fn said_while_it_works_it_reads_at_its_next_step_without_stopping() {
    // Claude Code reads a second message mid-turn, echoes it as it does, and carries on.
    let turn = r#"IFS= read -r more
text=$(printf '%s' "$more" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["message"]["content"]))')
cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"user","isReplay":true,"message":{"role":"user","content":"fix the page"}}
{"type":"user","isReplay":true,"message":{"role":"user","content":$text}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"skipping the footer"}}}
{"type":"result","subtype":"success","is_error":false,"result":"skipping the footer","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#;
    let claude = fake_claude(true, turn);
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "fix the page".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    handle.send(Command::Submit { session: 1, text: "skip the footer".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::SteerQueued { text, .. } if text == "skip the footer")), "{seen:#?}");
    let read = seen.iter().position(|e| matches!(e, Event::Steered { text, .. } if text == "skip the footer")).expect("read");
    let answer = seen.iter().position(|e| matches!(e, Event::TextDelta { .. })).unwrap();
    assert!(read < answer, "read mid-turn, before the rest of the answer");
    assert!(!seen.iter().any(|e| matches!(e, Event::TurnEnded { outcome: TurnOutcome::Interrupted, .. })), "nothing stopped");
    // Read: not delivered again as a memo.
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(e) = events.try_recv() {
        assert!(!matches!(e, Event::MessageQueued { .. } | Event::UserMessage { .. }), "{e:?}");
    }
}

#[tokio::test]
async fn said_while_it_waits_on_a_background_command_it_reads_at_once() {
    // The turn's answer is in, but a command it started runs on in the background
    // (watching for a deploy): Claude Code is still there and reads what is said —
    // its input must not have closed with the first result.
    let turn = r#"cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"user","isReplay":true,"message":{"role":"user","content":"tell me when it's live"}}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_bg","name":"Bash","input":{"command":"until false; do sleep 30; done","description":"Wait for a new deploy","run_in_background":true}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_bg","content":"Command running in background with ID: b1"}]}}
{"type":"result","subtype":"success","is_error":false,"result":"watching the deploy","usage":{"input_tokens":3,"output_tokens":1}}
EOF
if IFS= read -r more; then
text=$(printf '%s' "$more" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["message"]["content"]))')
cat <<EOF
{"type":"user","isReplay":true,"message":{"role":"user","content":$text}}
{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"toolu_bg","status":"killed"}
{"type":"result","subtype":"success","is_error":false,"result":"answered","usage":{"input_tokens":3,"output_tokens":1}}
EOF
else sleep 5; fi"#;
    let claude = fake_claude(true, turn);
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "tell me when it's live".into(), about: None });
    until(&mut events, |e| matches!(e, Event::ToolUse { background: true, .. })).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle.send(Command::Submit { session: 1, text: "what did we build so far?".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::Steered { .. } | Event::TurnEnded { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::Steered { text, .. } if text.contains("what did we build so far?"))), "read while the command runs on: {seen:#?}");
}

#[tokio::test]
async fn a_command_under_the_engine_is_watched_and_stopping_it_lets_the_turn_carry_on() {
    // The engine runs a command that would take half a minute; the screens
    // hear what runs under it, and stopping the command (not the turn) hands
    // the engine an error it goes on from.
    let turn = r#"cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"sleep 30; echo watched-by-equipe"}}]}}
EOF
sh -c 'sleep 30; echo watched-by-equipe' > /dev/null
cat <<EOF
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","is_error":true,"content":"Exit code 143"}]}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"carried on"}}}
{"type":"result","subtype":"success","is_error":false,"result":"carried on","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#;
    let claude = fake_claude(true, turn);
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "count the rows".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::CommandWatch { watch: Some(w), .. } if w.process.as_ref().is_some_and(|p| p.name == "sleep"))).await;
    let Some(Event::CommandWatch { watch: Some(watch), .. }) = seen.last() else { unreachable!() };
    assert_eq!(watch.engine, Engine::Claude);
    assert!(!watch.state.is_stuck(), "seconds in: {watch:?}");

    let asked = std::time::Instant::now();
    handle.send(Command::StopCommand { session: 1 });
    let after = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(asked.elapsed() < Duration::from_secs(10), "stopped, not waited out");
    assert!(after.iter().any(|e| matches!(e, Event::ToolResult { outcome, .. } if !outcome.ok)), "the engine heard it failed: {after:#?}");
    assert!(after.iter().any(|e| matches!(e, Event::CommandWatch { watch: None, .. })), "and the screens that nothing runs any more");
    assert!(after.iter().any(|e| matches!(e, Event::TextDelta { text, .. } if text == "carried on")), "the turn went on");
    assert!(matches!(after.last(), Some(Event::TurnEnded { outcome: TurnOutcome::Completed, .. })), "{after:#?}");
}

#[tokio::test]
async fn esc_delivers_waiting_memos_at_once() {
    let claude = fake_claude(true, "case \"$*\" in *\"take forever\"*) exec sleep 30;; esac\necho");
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "take forever".into(), about: None });
    // Sent while it works: it would read it at its next step; Esc stops it first.
    handle.send(Command::Submit { session: 1, text: "stop, do this instead".into(), about: None });
    until(&mut events, |e| matches!(e, Event::SteerQueued { .. })).await;

    let asked = std::time::Instant::now();
    handle.send(Command::Interrupt { session: 1 });
    let seen = until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::TurnEnded { outcome: TurnOutcome::Interrupted, .. })));
    assert!(matches!(seen.last(), Some(Event::UserMessage { text, .. }) if text == "stop, do this instead"));
    assert!(asked.elapsed() < Duration::from_secs(2));
}

/// A turn that waits for two messages more, writes down what came in on
/// stdin, and echoes both as read at its next step — together, or (`merged`)
/// as one — before it answers.
fn reading_two(dir: &Path, merged: bool) -> String {
    let echo = if merged {
        r#"{"type":"user","isReplay":true,"message":{"role":"user","content":$both}}"#.to_owned()
    } else {
        "{\"type\":\"user\",\"isReplay\":true,\"message\":{\"role\":\"user\",\"content\":$ta}}\n{\"type\":\"user\",\"isReplay\":true,\"message\":{\"role\":\"user\",\"content\":$tb}}".to_owned()
    };
    format!(
        r#"IFS= read -r a; IFS= read -r b
printf '%s\n%s\n' "$a" "$b" > '{dir}/stdin'
ta=$(printf '%s' "$a" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["message"]["content"]))')
tb=$(printf '%s' "$b" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["message"]["content"]))')
both=$(printf '%s\n%s' "$a" "$b" | python3 -c 'import json,sys; print(json.dumps("\n\n".join(json.loads(l)["message"]["content"] for l in sys.stdin)))')
cat <<EOF
{{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}}
{{"type":"user","isReplay":true,"message":{{"role":"user","content":"the prompt"}}}}
{echo}
{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"ok"}}}}}}
{{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{{"input_tokens":3,"output_tokens":1}}}}
EOF"#,
        dir = dir.display()
    )
}

fn steered(events: &[Event]) -> Vec<&str> {
    events.iter().filter_map(|e| if let Event::Steered { text, .. } = e { Some(text.as_str()) } else { None }).collect()
}

#[tokio::test]
async fn several_steers_faster_than_its_steps_are_each_read_in_order_with_their_project() {
    use equipe_core::protocol::transcript::scope;
    let site = named("site");
    let app = named("app");
    let dir = scratch("stdin");
    let claude = fake_claude(true, &reading_two(&dir, false));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    handle.send(Command::Focus { squad: "acme".into(), project: Some("site".into()) });
    handle.send(Command::Submit { session: 1, text: "work on the site".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    // Said looking at another project, then at all of them: two steers before its next step.
    handle.send(Command::Focus { squad: "acme".into(), project: Some("app".into()) });
    handle.send(Command::Submit { session: 1, text: "mobile 한 명 더 추가하는거 승인할게.".into(), about: None });
    handle.send(Command::Focus { squad: "acme".into(), project: None });
    handle.send(Command::Submit { session: 1, text: "and how is everything?".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let queued: Vec<(&str, Option<&str>)> =
        seen.iter().filter_map(|e| if let Event::SteerQueued { text, project, .. } = e { Some((text.as_str(), project.as_deref())) } else { None }).collect();
    assert_eq!(queued, [("mobile 한 명 더 추가하는거 승인할게.", Some("app")), ("and how is everything?", None)]);
    assert_eq!(steered(&seen), ["mobile 한 명 더 추가하는거 승인할게.", "and how is everything?"], "each, in order, as said: {seen:#?}");
    // Each went in with the project it is about.
    let stdin = std::fs::read_to_string(dir.join("stdin")).unwrap();
    let lines: Vec<&str> = stdin.lines().collect();
    assert!(lines[0].contains("looking at the project app") && lines[0].contains("mobile"), "{stdin}");
    assert!(lines[1].contains("looking at the whole squad") && lines[1].contains("how is everything"), "{stdin}");
    // In the conversation, each where it was said about; the turn stays the site's.
    let recent = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 1).unwrap().recent;
    let about: Vec<(String, Option<String>)> = recent.iter().zip(scope::of(&recent)).filter_map(|(e, about)| match e {
        Entry::User { text, .. } => Some((text.clone(), about)),
        Entry::Reply { text } => Some((format!("reply: {text}"), about)),
        _ => None,
    }).collect();
    assert_eq!(about, [
        ("work on the site".to_owned(), Some("site".to_owned())),
        ("mobile 한 명 더 추가하는거 승인할게.".to_owned(), Some("app".to_owned())),
        ("and how is everything?".to_owned(), None),
        ("reply: ok".to_owned(), Some("site".to_owned())),
    ]);
    // Read: nothing waits, nothing comes again as a memo.
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(e) = events.try_recv() {
        assert!(!matches!(e, Event::MessageQueued { .. } | Event::UserMessage { .. }), "{e:?}");
    }
    handle.shutdown().await;
}

#[tokio::test]
async fn each_screen_s_message_is_about_the_project_that_screen_shows() {
    let site = named("site");
    let app = named("app");
    let (claude, recorded) = recording_claude(&answering_per_call("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    // The phone looks at the app last; the desktop shows the site, then every project.
    handle.send(Command::Focus { squad: "acme".into(), project: Some("app".into()) });
    let mut seen = Vec::new();
    for (about, text) in [(Some(Some("site")), "from the desktop on site"), (Some(None), "from the desktop on all"), (None, "from an older screen")] {
        handle.send(Command::Submit { session: 1, text: text.into(), about: about.map(|a| a.map(str::to_owned)) });
        seen.extend(until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await);
    }
    let all = calls(&recorded);
    assert!(arg(&all[0], "-p").unwrap().contains("looking at the project site"), "{:?}", arg(&all[0], "-p"));
    assert!(arg(&all[1], "-p").unwrap().contains("looking at the whole squad"));
    assert!(arg(&all[2], "-p").unwrap().contains("looking at the project app"), "no word from the screen: the focus");
    let marked: Vec<Option<&str>> = seen.iter().filter_map(|e| if let Event::Thread { session: 1, project } = e { Some(project.as_deref()) } else { None }).collect();
    assert_eq!(marked, [Some("site"), None, Some("app")], "{seen:#?}");
    // On the wire: left out, said as null, or named.
    let json = |about: Option<Option<&str>>| serde_json::to_value(Command::Submit { session: 1, text: "x".into(), about: about.map(|a| a.map(str::to_owned)) }).unwrap();
    assert!(json(None).get("about").is_none());
    assert_eq!(json(Some(None))["about"], serde_json::Value::Null);
    let back: Command = serde_json::from_value(json(Some(None))).unwrap();
    assert!(matches!(back, Command::Submit { about: Some(None), .. }));
    let old: Command = serde_json::from_value(serde_json::json!({ "type": "submit", "session": 1, "text": "x" })).unwrap();
    assert!(matches!(old, Command::Submit { about: None, .. }));
    handle.shutdown().await;
}

#[tokio::test]
async fn a_steer_and_a_memo_are_about_what_their_screen_shows() {
    let site = named("site");
    let app = named("app");
    let dir = scratch("stdin");
    let claude = fake_claude(true, &reading_two(&dir, false));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    handle.send(Command::Focus { squad: "acme".into(), project: Some("app".into()) });
    handle.send(Command::Submit { session: 1, text: "work".into(), about: Some(Some("site".into())) });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    handle.send(Command::SubmitLater { session: 1, text: "memo on site".into(), about: Some(Some("site".into())) });
    handle.send(Command::Submit { session: 1, text: "steer on all".into(), about: Some(None) });
    handle.send(Command::Submit { session: 1, text: "steer on site".into(), about: Some(Some("site".into())) });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::MessageQueued { text, project: Some(p), .. } if text == "memo on site" && p == "site")), "{seen:#?}");
    let steers: Vec<(&str, Option<&str>)> = seen.iter().filter_map(|e| if let Event::SteerQueued { text, project, .. } = e { Some((text.as_str(), project.as_deref())) } else { None }).collect();
    assert_eq!(steers, [("steer on all", None), ("steer on site", Some("site"))]);
    handle.shutdown().await;
}

#[tokio::test]
async fn steers_read_as_one_are_still_each_their_own() {
    let dir = scratch("stdin");
    let claude = fake_claude(true, &reading_two(&dir, true));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "fix the page".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    handle.send(Command::Submit { session: 1, text: "skip the footer".into(), about: None });
    handle.send(Command::Submit { session: 1, text: "and the nav".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert_eq!(steered(&seen), ["skip the footer", "and the nav"], "{seen:#?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(e) = events.try_recv() {
        assert!(!matches!(e, Event::MessageQueued { .. } | Event::UserMessage { .. }), "none lost, none twice: {e:?}");
    }
}

#[tokio::test]
async fn send_now_never_stops_the_turn_a_memo_waiting_is_read_at_the_next_step() {
    // A message sent mid-work is never the end of the work: "Send now" has
    // the member read what waits at its next step — a memo too — and it
    // decides for itself what to do about it.
    let dir = scratch("stdin");
    let claude = fake_claude(true, &reading_two(&dir, false));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "fix the page".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    handle.send(Command::Submit { session: 1, text: "steer one".into(), about: None });
    handle.send(Command::SubmitLater { session: 1, text: "a memo".into(), about: None });
    until(&mut events, |e| matches!(e, Event::MessageQueued { text, .. } if text == "a memo")).await;
    handle.send(Command::SendNow { session: 1, texts: vec!["steer one".into(), "a memo".into()] });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let withdrawn = seen.iter().position(|e| matches!(e, Event::MemoWithdrawn { text, .. } if text == "a memo")).expect("no longer a memo");
    let steering = seen.iter().position(|e| matches!(e, Event::SteerQueued { text, .. } if text == "a memo")).expect("read at the next step instead");
    assert!(withdrawn < steering);
    assert_eq!(steered(&seen), ["steer one", "a memo"], "both read, in order, by the turn under way: {seen:#?}");
    assert!(matches!(seen.last(), Some(Event::TurnEnded { outcome: TurnOutcome::Completed, .. })), "never stopped: {seen:#?}");
    assert!(!seen.iter().any(|e| matches!(e, Event::QueueSent { .. })), "{seen:#?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(e) = events.try_recv() {
        assert!(!matches!(e, Event::MessageQueued { .. } | Event::UserMessage { .. }), "none delivered again: {e:?}");
    }
}

/// A turn that waits for one message more on stdin and echoes it as read at
/// its next step before it answers: a turn held until something is said.
fn reading_one() -> String {
    r#"IFS= read -r said
text=$(printf '%s' "$said" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["message"]["content"]))')
cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"user","isReplay":true,"message":{"role":"user","content":"connect the domain"}}
{"type":"user","isReplay":true,"message":{"role":"user","content":$text}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"read it"}}}
{"type":"result","subtype":"success","is_error":false,"result":"read it","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#
        .to_owned()
}

#[tokio::test]
async fn a_message_sent_while_the_member_waits_on_its_permission_is_read_at_once_and_never_a_yes() {
    // Production, 2026-12-09: the PM's turn sat on a permission card; three
    // messages the person wrote meanwhile said "read at the next step", and
    // no next step came. A message is read now; the request is not allowed by it.
    let repo = repo();
    let claude = fake_claude(true, &reading_one());
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "connect the domain".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    let asker = handle.clone();
    let code = serde_json::json!({ "tool_name": "mcp__browser__browser_run_code_unsafe", "input": { "code": "async (page) => page.click('#buy')" }, "tool_use_id": "t" });
    let waiting = tokio::spawn(async move { tool(&asker, "pm", "approve", code).await });
    until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;

    handle.send(Command::Submit { session: 1, text: "use a subdomain, book.example.com".into(), about: None });
    let verdict = tokio::time::timeout(Duration::from_secs(10), waiting).await.expect("answered at once, not after 30 minutes").unwrap();
    let verdict: serde_json::Value = serde_json::from_str(&verdict.text).unwrap();
    assert_eq!(verdict["behavior"], "deny", "a message is never a yes: {verdict}");
    let message = verdict["message"].as_str().unwrap();
    assert!(message.contains("wrote to you instead") && message.contains("did not say no"), "{message}");
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::ApprovalResolved { decision: Decision::Deny, .. })), "the card goes: {seen:#?}");
    assert_eq!(steered(&seen), ["use a subdomain, book.example.com"], "{seen:#?}");
    assert!(matches!(seen.last(), Some(Event::TurnEnded { outcome: TurnOutcome::Completed, .. })), "{seen:#?}");
    assert!(handle.snapshot("acme").await.approvals.is_empty());
}

#[tokio::test]
async fn a_message_sent_while_the_member_waits_on_its_own_question_is_read_at_once_and_the_card_stays() {
    let repo = repo();
    let claude = fake_claude(true, &reading_one());
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "connect the domain".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    let asker = handle.clone();
    let ask = serde_json::json!({ "action": "Connect book.example.com to the site", "why": "It goes live under your name" });
    let waiting = tokio::spawn(async move { tool(&asker, "pm", "ask_person", ask).await });
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    let id = approval.id;

    // Send now on a message that waited: the same, at once.
    handle.send(Command::SubmitLater { session: 1, text: "how do I bring the domain?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::MessageQueued { .. })).await;
    handle.send(Command::SendNow { session: 1, texts: vec!["how do I bring the domain?".into()] });
    let said = tokio::time::timeout(Duration::from_secs(10), waiting).await.expect("let go at once").unwrap().text;
    assert!(said.contains("stays on their card") && said.contains("don't do it yet"), "{said}");
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert_eq!(steered(&seen), ["how do I bring the domain?"], "{seen:#?}");
    assert!(!seen.iter().any(|e| matches!(e, Event::ApprovalResolved { .. })), "the card stays: {seen:#?}");
    let open = handle.snapshot("acme").await.approvals;
    assert!(open.iter().any(|a| a.id == id && a.ask.as_ref().is_some_and(|k| k.later)), "still answerable: {open:#?}");
}

#[tokio::test]
async fn send_now_with_only_steers_waiting_stops_nothing() {
    let claude = fake_claude(true, &format!("case \"$*\" in *\"take forever\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "take forever".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    handle.send(Command::Submit { session: 1, text: "steer".into(), about: None });
    until(&mut events, |e| matches!(e, Event::SteerQueued { .. })).await;
    handle.send(Command::SendNow { session: 1, texts: vec![] });
    tokio::time::sleep(Duration::from_millis(800)).await;
    while let Ok(e) = events.try_recv() {
        assert!(!matches!(e, Event::TurnEnded { .. } | Event::QueueSent { .. } | Event::UserMessage { .. }), "the work goes on: {e:?}");
    }
    handle.send(Command::Interrupt { session: 1 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { outcome: TurnOutcome::Interrupted, .. })).await;
}

#[tokio::test]
async fn send_now_while_a_command_runs_stops_only_the_command_and_the_message_is_read_next() {
    // The step the message waits for never comes while the command hangs:
    // the command ends, the engine hears it failed, and reads the message.
    let turn = r#"cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"sleep 30; echo hangs-for-equipe"}}]}}
EOF
sh -c 'sleep 30; echo hangs-for-equipe' > /dev/null
cat <<EOF
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","is_error":true,"content":"Exit code 143"}]}}
EOF
IFS= read -r said
text=$(printf '%s' "$said" | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["message"]["content"]))')
cat <<EOF
{"type":"user","isReplay":true,"message":{"role":"user","content":"count the rows"}}
{"type":"user","isReplay":true,"message":{"role":"user","content":$text}}
{"type":"result","subtype":"success","is_error":false,"result":"read it","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#;
    let claude = fake_claude(true, turn);
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "count the rows".into(), about: None });
    until(&mut events, |e| matches!(e, Event::ToolUse { .. })).await;
    handle.send(Command::Submit { session: 1, text: "is 28 minutes right?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::SteerQueued { .. })).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let asked = std::time::Instant::now();
    handle.send(Command::SendNow { session: 1, texts: vec![] });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(asked.elapsed() < Duration::from_secs(10), "not waited out");
    assert!(seen.iter().any(|e| matches!(e, Event::ToolResult { outcome, .. } if !outcome.ok)), "the command failed, as the engine heard: {seen:#?}");
    assert_eq!(steered(&seen), ["is 28 minutes right?"]);
    assert!(matches!(seen.last(), Some(Event::TurnEnded { outcome: TurnOutcome::Completed, .. })), "the turn went on: {seen:#?}");
}

#[tokio::test]
async fn a_steer_taken_back_before_it_is_read_is_never_delivered() {
    let claude = fake_claude(true, &format!("case \"$*\" in *\"take forever\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "take forever".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    handle.send(Command::Submit { session: 1, text: "oops".into(), about: None });
    handle.send(Command::Submit { session: 1, text: "keep".into(), about: None });
    until(&mut events, |e| matches!(e, Event::SteerQueued { text, .. } if text == "keep")).await;
    handle.send(Command::Unqueue { session: 1, text: "oops".into() });
    until(&mut events, |e| matches!(e, Event::MemoWithdrawn { text, .. } if text == "oops")).await;
    // Stopped: what is still unread is delivered, what was taken back isn't.
    handle.send(Command::Interrupt { session: 1 });
    let seen = until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    assert!(matches!(seen.last(), Some(Event::UserMessage { text, .. }) if text == "keep"), "{seen:#?}");
}

#[tokio::test]
async fn no_engine_ready_says_how_to_fix_it() {
    let claude = fake_claude(false, &answering("never"));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    let failed = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(failed.last(), Some(Event::Error { next: Some(next), .. }) if next == "equipe login"));
}

#[tokio::test]
async fn codex_cannot_edit_yet() {
    let claude = fake_claude(true, &answering("x"));
    let (handle, mut events) = start(&claude);
    let mut edit = spec(&repo(), Access::EditFiles);
    edit.engine = Some(Engine::Codex);
    handle.send(Command::Start { session: 1, spec: edit });
    let failed = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    let Some(Event::Error { message, .. }) = failed.last() else { unreachable!() };
    assert!(message.contains("Claude Code"), "{message}");
}

// ── members ──

#[tokio::test]
async fn a_member_needs_a_squad_that_exists() {
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: member(&scratch("cwd"), "pm") });
    let failed = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(failed.last(), Some(Event::Error { message, .. }) if message.contains("no squad called acme")));
}

#[tokio::test]
async fn equipe_speaks_to_the_person_in_their_screens_language() {
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Language { lang: "ko_KR.UTF-8".into() });
    handle.send(Command::Start { session: 1, spec: member(&scratch("cwd"), "pm") });
    let failed = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(failed.last(), Some(Event::Error { message, .. }) if message == "acme라는 스쿼드가 없어요."), "{failed:#?}");
    // A language equipe doesn't speak changes nothing.
    handle.send(Command::Language { lang: "pt-BR".into() });
    handle.send(Command::Start { session: 2, spec: member(&scratch("cwd"), "pm") });
    let failed = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(failed.last(), Some(Event::Error { message, .. }) if message.contains("스쿼드가 없어요")), "{failed:#?}");
}

#[tokio::test]
async fn a_squad_with_no_project_yet_gets_its_pm_and_the_pm_answers() {
    let claude = fake_claude(true, &answering("hello"));
    let home = scratch("home");
    squads::create_without_project(&home, "acme").unwrap();
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    // Opened from a folder that is no project of it — a repository elsewhere, say.
    add(&handle, &mut events, 1, member(&scratch("elsewhere"), "pm")).await;
    let pm = handle.snapshot("acme").await.sessions.into_iter().next().expect("the PM joined");
    assert_eq!(pm.member.map(|m| m.name).as_deref(), Some("pm"));
    assert_eq!(pm.project, squad_home::path(&home, "acme"), "its desk is the squad's home");

    handle.send(Command::Submit { session: 1, text: "hi".into(), about: None });
    let turn = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(text_of(&turn).contains("hello"));
}

#[tokio::test]
async fn a_member_gets_its_charter_a_recommended_model_and_its_own_memory() {
    let (claude, recorded) = recording_claude(&answering("on it"));
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    handle.send(Command::Start { session: 1, spec: member(&cwd, "pm") });
    let started = until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    assert!(matches!(started.last(), Some(Event::SessionStarted { member: Some(m), squad: Some(s), .. })
        if m.name == "pm" && s == "acme"));

    handle.send(Command::Submit { session: 1, text: "plan the site".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let call = &calls(&recorded)[0];
    let charter = arg(call, "--append-system-prompt").expect("a charter");
    assert!(charter.starts_with("You are pm, the product manager (PM)"), "{charter}");
    assert_eq!(arg(call, "--model"), Some("opus"), "the PM plans: the top tier");
    // What it learns stays with this member of this squad — not in the person's
    // own Claude Code memory.
    let settings = arg(call, "--settings").expect("settings");
    let memory = journal::member_memory_dir(&home, "acme", "pm");
    assert!(settings.contains(&*memory.to_string_lossy()), "{settings}");
    // Without equipe's binary, no board tools are offered.
    assert_eq!(arg(call, "--mcp-config"), None);
}

#[tokio::test]
async fn a_claude_member_runs_the_squads_number_of_subagents_at_once_and_is_told_that_number() {
    let seen = scratch("subagents-env");
    let (claude, recorded) = recording_claude(&format!("printf '%s' \"$CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS\" > '{}/at-once'\n{}", seen.display(), answering("ok")));
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&cwd, "backend")).await;
    assert_eq!(handle.snapshot("acme").await.subagents_at_once, None, "unset: each engine's own");
    let turn = async |events: &mut UnboundedReceiver<Event>, n: usize| {
        handle.send(Command::Submit { session: 1, text: format!("survey it {n}"), about: None });
        until(events, |e| matches!(e, Event::TurnEnded { .. })).await;
        let charter = arg(&calls(&recorded)[n], "--append-system-prompt").unwrap().split_whitespace().collect::<Vec<_>>().join(" ");
        (std::fs::read_to_string(seen.join("at-once")).unwrap(), charter)
    };

    // Unset: Claude Code is given nothing and runs its own 20 — the number its charter says.
    let (env, charter) = turn(&mut events, 0).await;
    assert_eq!(env, "", "nothing given");
    assert!(charter.contains("Your engine runs at most 20 subagents at once") && charter.contains("(your Agent tool)"), "{charter}");

    // The person sets it: every screen hears, and the next turn runs and is told the new number.
    handle.send(Command::SetSubagentsAtOnce { squad: "acme".into(), at_once: Some(4) });
    until(&mut events, |e| matches!(e, Event::SubagentsAtOnceChanged { at_once: Some(4), .. })).await;
    assert_eq!(handle.snapshot("acme").await.subagents_at_once, Some(4));
    let (env, charter) = turn(&mut events, 1).await;
    assert_eq!(env, "4");
    assert!(charter.contains("Your engine runs at most 4 subagents at once: for more, start up to 4"), "{charter}");

    // Back to the engine's own: nothing given again.
    handle.send(Command::SetSubagentsAtOnce { squad: "acme".into(), at_once: None });
    until(&mut events, |e| matches!(e, Event::SubagentsAtOnceChanged { at_once: None, .. })).await;
    let (env, charter) = turn(&mut events, 2).await;
    assert_eq!(env, "");
    assert!(charter.contains("at most 20 subagents at once"), "{charter}");
}

#[tokio::test]
async fn a_members_design_work_is_reviewed_by_the_other_engine_when_it_is_here_or_as_the_squad_sets_it() {
    use equipe_core::protocol::engines::{ReviewWhy, Reviewed, Reviewer};
    let seen = scratch("reviewer-env");
    let (claude, _recorded) = recording_claude(&format!("printf '%s' \"$EQUIPE_DESIGN_REVIEWER\" > '{}/reviewer'\n{}", seen.display(), answering("ok")));
    // Codex's program is here; nobody runs on it and its sign-in wasn't looked at.
    let codex = seen.join("codex");
    std::fs::write(&codex, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&codex, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(Config { codex_binary: codex.to_string_lossy().into_owned(), ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&cwd, "designer")).await;
    assert_eq!(handle.snapshot("acme").await.design_reviewer, Reviewer::Auto, "auto until set");
    let turn = async |events: &mut UnboundedReceiver<Event>, n: usize| -> Reviewed {
        handle.send(Command::Submit { session: 1, text: format!("draw it {n}"), about: None });
        until(events, |e| matches!(e, Event::TurnEnded { .. })).await;
        serde_json::from_str(&std::fs::read_to_string(seen.join("reviewer")).unwrap()).unwrap()
    };
    // Auto: the other engine, its plan not read yet.
    assert_eq!(turn(&mut events, 0).await, Reviewed { engine: Engine::Codex, member: Some(Engine::Claude), why: ReviewWhy::Room { used: None } });
    // The person keeps reviews on the member's own engine: every screen hears, the next turn gets it.
    handle.send(Command::SetDesignReviewer { squad: "acme".into(), reviewer: Reviewer::Same });
    until(&mut events, |e| matches!(e, Event::DesignReviewerChanged { reviewer: Reviewer::Same, .. })).await;
    assert_eq!(handle.snapshot("acme").await.design_reviewer, Reviewer::Same);
    assert_eq!(turn(&mut events, 1).await, Reviewed { engine: Engine::Claude, member: Some(Engine::Claude), why: ReviewWhy::Setting });
}

#[tokio::test]
async fn a_members_skills_load_as_a_plugin_and_its_charter_keeps_only_their_index() {
    let (claude, recorded) = recording_claude(&answering("on it"));
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "plan the site".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;

    let call = &calls(&recorded)[0];
    let dir = PathBuf::from(arg(call, "--plugin-dir").expect("its skills as a plugin"));
    assert!(dir.starts_with(home.join("skills").join("test")), "under equipe's home, by version: {}", dir.display());
    let manifest: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".claude-plugin/plugin.json")).unwrap()).unwrap();
    assert_eq!(manifest["name"], "equipe");
    let office = std::fs::read_to_string(dir.join("skills/office-hours/SKILL.md")).unwrap();
    assert!(office.starts_with("---\nname: office-hours\ndescription: Use when") && office.contains("`equipe brief critique <its path>` (`/opt/equipe` if"), "{office}");
    // Opened, and its files read, without asking.
    let allowed: Vec<&String> = call.iter().skip_while(|a| *a != "--allowedTools").skip(1).take_while(|a| !a.starts_with("--")).collect();
    assert!(allowed.iter().any(|a| *a == "Skill(equipe:office-hours)"), "{allowed:?}");
    assert!(allowed.iter().any(|a| **a == format!("Read(/{}/**)", dir.display())), "{allowed:?}");
    // The charter names each skill and when; the body stays in the skill.
    let charter = arg(call, "--append-system-prompt").unwrap();
    assert!(charter.contains("- `office-hours`: Use when the person brings a new feature"), "{charter}");
    assert!(!charter.contains("six forcing questions"), "{charter}");

    // The next turn: the same folder, untouched.
    let written = std::fs::metadata(dir.join("skills/office-hours/SKILL.md")).unwrap().modified().unwrap();
    handle.send(Command::Submit { session: 1, text: "and the app?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let again = calls(&recorded).pop().unwrap();
    assert_eq!(arg(&again, "--plugin-dir"), Some(&*dir.to_string_lossy()));
    assert_eq!(arg(&again, "--append-system-prompt"), Some(charter), "the same prompt, turn after turn");
    assert_eq!(std::fs::metadata(dir.join("skills/office-hours/SKILL.md")).unwrap().modified().unwrap(), written);
}

#[tokio::test]
async fn the_machines_credentials_are_told_in_the_briefing_once_and_the_charter_stays_the_same() {
    // The machine's credentials are probed in the background and often not known yet at a wake's first turn, and
    // Claude Code keeps the system prompt a conversation began with: in the charter, a conversation begun before the
    // probe answered never heard of them. They are a block in front of the message instead, the charter unchanged.
    let (claude, recorded) = recording_claude(&answering("ok"));
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    std::fs::create_dir_all(home.join("person/.aws")).unwrap();
    std::fs::write(home.join("person/.aws/config"), "[profile example-read]\ncredential_process = /usr/local/bin/fake-helper --role read\n").unwrap();
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "plan the site".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let first = calls(&recorded).remove(0);
    let charter = arg(&first, "--append-system-prompt").unwrap().to_owned();
    assert!(!charter.contains("Credentials already on this machine"), "{charter}");
    let prompt = arg(&first, "-p").unwrap();
    assert!(prompt.contains("[equipe: Credentials already on this machine (names only, checked by equipe): AWS: example-read (read, non-interactive)"), "{prompt}");
    assert!(!prompt.contains("fake-helper"), "a profile's command is never repeated: {prompt}");

    // The same conversation goes on: the same charter, and the credentials as told.
    handle.send(Command::Submit { session: 1, text: "and the app?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let again = calls(&recorded).pop().unwrap();
    assert_eq!(arg(&again, "--resume"), Some("sess-1"));
    assert_eq!(arg(&again, "--append-system-prompt"), Some(charter.as_str()), "the same system prompt, turn after turn");
    assert!(!arg(&again, "-p").unwrap().contains("Credentials already"), "{again:?}");
    // The rules in force: told whole in the conversation's first turn, after the charter it keeps, then not again.
    assert!(prompt.contains("[equipe: Rules in force now (rules v") && prompt.contains("[equipe operator]"), "{prompt}");
    assert!(!arg(&again, "-p").unwrap().contains("Rules in force now"), "{again:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn members_are_named_by_role_and_told_who_else_is_on_the_team() {
    let (claude, recorded) = recording_claude(&answering("ok"));
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    for (id, role) in [(1, "pm"), (2, "qa"), (3, "qa")] {
        add(&handle, &mut events, id, member(&cwd, role)).await;
    }
    let names: Vec<_> = handle.snapshot("acme").await.sessions.into_iter().map(|s| s.member.unwrap().name).collect();
    assert_eq!(names, ["pm", "qa", "qa-2"]);

    handle.send(Command::Submit { session: 3, text: "hi".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 3, .. })).await;
    let charter = arg(&calls(&recorded)[0], "--append-system-prompt").unwrap().to_owned();
    assert!(charter.starts_with("You are qa-2, the QA engineer"), "{charter}");
    assert!(charter.contains("Your teammates: pm, qa."), "{charter}");
    // What qa-2 learns is the role's: it outlasts qa-2, and qa reads it too.
    let settings = arg(&calls(&recorded)[0], "--settings").unwrap().to_owned();
    let memory = journal::member_memory_dir(&home, "acme", "qa");
    assert!(settings.contains(&format!("\"{}\"", memory.display())), "{settings}");
}

#[tokio::test]
async fn at_its_desk_a_member_reads_every_project_and_gets_only_equipes_tools() {
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (site, app) = (named("site"), named("app"));
    let home = squad_home(&[&site, &app]);
    let mut config = config(&claude, &home, false);
    config.equipe_binary = Some("/opt/equipe".into());
    let (handle, mut events) = runtime::start(config);
    add(&handle, &mut events, 1, member(&site, "frontend")).await;
    handle.send(Command::Submit { session: 1, text: "what's in app?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;

    let call = &calls(&recorded)[0];
    // At its desk it reads on its own and writes only the squad's home; anything
    // more — a fetch, a write elsewhere — asks the person rather than being refused unseen.
    assert_eq!(arg(call, "--permission-mode"), Some("acceptEdits"));
    assert_eq!(arg(call, "--permission-prompt-tool"), Some("mcp__equipe__approve"));
    assert_eq!(arg(call, "--add-dir"), Some(&*site.to_string_lossy()));
    let mcp: serde_json::Value = serde_json::from_str(arg(call, "--mcp-config").unwrap()).unwrap();
    let server = &mcp["mcpServers"]["equipe"];
    assert_eq!(server["command"], "/opt/equipe");
    let args: Vec<&str> = server["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
    assert_eq!(&args[..5], ["mcp", "--squad", "acme", "--member", "frontend"]);
    assert!(call.iter().any(|a| a == "--strict-mcp-config"), "the person's own MCP servers stay out");
    assert_eq!(arg(call, "--allowedTools"), Some("mcp__equipe"));
    let charter = arg(call, "--append-system-prompt").unwrap();
    assert!(charter.contains("several projects: site, app") && charter.contains("`submit_for_review`"), "{charter}");
}

/// The folders a call was given to read (`--add-dir`).
fn added_dirs(call: &[String]) -> Vec<&str> {
    call.windows(2).filter(|w| w[0] == "--add-dir").map(|w| w[1].as_str()).collect()
}

#[tokio::test]
async fn a_roles_instructions_are_read_by_that_roles_turns_alone_and_never_written() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let instructions = journal::member_instructions_dir(&home, "acme", "pm");
    std::fs::create_dir_all(&instructions).unwrap();
    std::fs::write(instructions.join("CLAUDE.md"), "Plan in small tickets.\n").unwrap();
    let dir = instructions.to_str().unwrap();
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;

    // The PM's desk reads them, and only reads them: the sandbox and equipe's guard both keep writes out…
    handle.send(Command::Submit { session: 1, text: "what's next?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let call = &calls(&recorded)[0];
    assert!(added_dirs(call).contains(&dir), "{call:?}");
    let settings = settings_of(call);
    let deny_write = &settings["sandbox"]["filesystem"]["denyWrite"];
    assert!(deny_write.as_array().unwrap().contains(&serde_json::json!(dir)), "{deny_write}");
    let guard = settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
    assert!(guard.contains(&format!("--read-only {dir}")) || guard.contains(&format!("--read-only '{dir}'")), "{guard}");
    // …while its memory, beside them, stays its own to write.
    let memory = journal::member_memory_dir(&home, "acme", "pm");
    assert!(!deny_write.to_string().contains(memory.to_str().unwrap()) && !guard.contains(memory.to_str().unwrap()), "{deny_write} {guard}");

    // Another role never gets them: not at its desk, not on a ticket.
    handle.send(Command::Submit { session: 2, text: "look around".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let members = home.join("squads/acme/members");
    let reads_none = |call: &[String]| added_dirs(call).iter().all(|a| !Path::new(a).starts_with(&members));
    let desk = calls(&recorded)[1].clone();
    assert!(reads_none(&desk), "{:?}", added_dirs(&desk));
    let on_ticket = first_ticket_turn(&handle, &mut events, &recorded, "frontend").await;
    assert!(arg(&on_ticket, "-p").unwrap().contains("You're on T-1"), "{on_ticket:?}");
    assert!(reads_none(&on_ticket), "{:?}", added_dirs(&on_ticket));
    // Nor is the PM's memory ever passed along to it.
    assert!(!desk.iter().chain(&on_ticket).any(|a| a.contains(memory.to_str().unwrap())), "{desk:?} {on_ticket:?}");

    // And no member writes any role's: asked through equipe it is refused, never put to the person.
    for (member, input) in [
        ("frontend", serde_json::json!({ "tool_name": "Edit", "input": { "file_path": instructions.join("CLAUDE.md") }, "tool_use_id": "t" })),
        ("pm", serde_json::json!({ "tool_name": "Bash", "input": { "command": format!("echo x >> {dir}/CLAUDE.md") }, "tool_use_id": "t" })),
    ] {
        let answer: serde_json::Value = serde_json::from_str(&tool(&handle, member, "approve", input).await.text).unwrap();
        assert_eq!(answer["behavior"], "deny", "{answer}");
        assert!(answer["message"].as_str().unwrap().contains("only read"), "{answer}");
    }
    assert!(handle.snapshot("acme").await.approvals.is_empty(), "nothing was put to the person");
    handle.shutdown().await;
}

/// The guard's command line as the turn's settings carry it.
fn guard_command(call: &[String]) -> String {
    settings_of(call)["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn in_full_mode_no_member_writes_another_roles_instructions_nor_reads_them() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let pm = journal::member_instructions_dir(&home, "acme", "pm");
    std::fs::create_dir_all(&pm).unwrap();
    std::fs::write(pm.join("CLAUDE.md"), "Plan in small tickets.\n").unwrap();
    let memory = journal::member_memory_dir(&home, "acme", "pm");
    std::fs::create_dir_all(&memory).unwrap();
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    // Full mode: nothing is asked, so nothing equipe answers can refuse it — the turn's own rules must.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Full) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;

    handle.send(Command::Submit { session: 2, text: "look around".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let call = calls(&recorded)[0].clone();
    let dir = pm.to_str().unwrap();
    // Not read by the frontend…
    assert!(!added_dirs(&call).contains(&dir), "{:?}", added_dirs(&call));
    // …and never written by it: Claude Code's deny rules, which outrank the bypass, and the guard's read-only list.
    let deny = settings_of(&call)["permissions"]["deny"].clone();
    for rule in [format!("Edit(/{dir}/**)"), format!("Write(/{dir}/**)")] {
        assert!(deny.as_array().unwrap().contains(&serde_json::json!(rule)), "{rule} in {deny}");
    }
    assert!(guard_command(&call).contains(&format!(" --read-only {dir}")), "{}", guard_command(&call));
    // The PM's memory is in none of it.
    assert!(!call.iter().any(|a| a.contains(memory.to_str().unwrap())), "{call:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn no_member_writes_a_roles_instructions_however_its_command_spells_the_folder() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let real = squad_home(&[&repo]);
    // equipe's home as a link onto it, as on a hosted team's machine.
    let home = scratch("linked").join("equipe");
    std::os::unix::fs::symlink(&real, &home).unwrap();
    for role in ["pm", "qa"] {
        std::fs::create_dir_all(journal::member_memory_dir(&real, "acme", role)).unwrap();
    }
    let pm = journal::member_instructions_dir(&real, "acme", "pm");
    std::fs::create_dir_all(&pm).unwrap();
    std::fs::write(pm.join("CLAUDE.md"), "Plan in small tickets.\n").unwrap();
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let (spelled, real) = (home.join("squads/acme/members"), real.join("squads/acme/members"));
    let bash = |command: String| serde_json::json!({ "tool_name": "Bash", "input": { "command": command }, "tool_use_id": "t" });
    for (member, input) in [
        // Onto the folder itself, no slash after it.
        ("frontend", bash(format!("cp /tmp/CLAUDE.md {}", spelled.join("pm/instructions").display()))),
        // A relative path after a `cd`.
        ("pm", bash(format!("cd {} && echo x > instructions/CLAUDE.md", spelled.join("pm").display()))),
        // A folder above it.
        ("frontend", bash(format!("mv {} /tmp/elsewhere", spelled.display()))),
        // Its real path, behind the link.
        ("frontend", bash(format!("echo x >> {}", real.join("pm/instructions/CLAUDE.md").display()))),
        ("frontend", serde_json::json!({ "tool_name": "Edit", "input": { "file_path": real.join("pm/instructions/CLAUDE.md") }, "tool_use_id": "t" })),
        // A role with none yet: made by the person, not by a member.
        ("frontend", bash(format!("mkdir -p {0} && echo x > {0}/CLAUDE.md", spelled.join("qa/instructions").display()))),
    ] {
        let answer: serde_json::Value = serde_json::from_str(&tool(&handle, member, "approve", input.clone()).await.text).unwrap();
        assert_eq!(answer["behavior"], "deny", "{input} → {answer}");
        assert!(answer["message"].as_str().unwrap().contains("only read"), "{input} → {answer}");
    }
    assert!(handle.snapshot("acme").await.approvals.is_empty(), "nothing was put to the person");

    // Its memory beside them stays its own to write.
    let note = bash(format!("cd {} && echo x > memory/note.md", spelled.join("pm").display()));
    let answer: serde_json::Value = serde_json::from_str(&tool(&handle, "pm", "approve", note).await.text).unwrap();
    assert_eq!(answer["behavior"], "allow", "{answer}");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_roles_instructions_folder_is_added_only_once_it_holds_a_claude_md() {
    let seen = scratch("instructions-env");
    let script = format!("printf '%s' \"$CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD\" > '{}/claude-md'\n{}", seen.display(), answering("ok"));
    let (claude, recorded) = recording_claude(&script);
    // A squad with no project: nothing else is added to its PM's desk.
    let home = scratch("home");
    squads::create_without_project(&home, "acme").unwrap();
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&scratch("elsewhere"), "pm")).await;
    let turn = async |events: &mut UnboundedReceiver<Event>, n: usize| {
        handle.send(Command::Submit { session: 1, text: format!("hi {n}"), about: None });
        until(events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
        (calls(&recorded)[n].clone(), std::fs::read_to_string(seen.join("claude-md")).unwrap())
    };
    let instructions = journal::member_instructions_dir(&home, "acme", "pm");

    // No folder at all: as before.
    let (call, env) = turn(&mut events, 0).await;
    assert_eq!((added_dirs(&call), env.as_str()), (vec![], ""));
    // The folder alone, or with other files in it: still nothing to read as instructions.
    std::fs::create_dir_all(&instructions).unwrap();
    std::fs::write(instructions.join("notes.md"), "-").unwrap();
    let (call, env) = turn(&mut events, 1).await;
    assert_eq!((added_dirs(&call), env.as_str()), (vec![], ""));
    // With its CLAUDE.md: added, and Claude Code is told to read an added folder's CLAUDE.md.
    std::fs::write(instructions.join("CLAUDE.md"), "Plan in small tickets.\n").unwrap();
    let (call, env) = turn(&mut events, 2).await;
    assert_eq!((added_dirs(&call), env.as_str()), (vec![instructions.to_str().unwrap()], "1"));
    handle.shutdown().await;
}

#[tokio::test]
async fn what_the_person_sends_from_their_phone_says_so_and_only_that() {
    let (claude, recorded) = recording_claude(&answering("ok"));
    let cwd = scratch("cwd");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;

    // From the phone: the member is told it is read there…
    let from_phone = Command::Submit { session: 1, text: "how is the site?".into(), about: None };
    handle.send(Command::OnPhone { command: Box::new(from_phone) });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    // …the person sees only their words,
    assert!(seen.iter().any(|e| matches!(e, Event::UserMessage { text, .. } if text == "how is the site?")), "{seen:#?}");
    let prompt = arg(&calls(&recorded)[0], "-p").unwrap().to_owned();
    assert!(prompt.starts_with(equipe_core::roles::PHONE_MARK), "{prompt}");
    assert!(prompt.ends_with("how is the site?"), "{prompt}");

    // …and from the computer again, no mark: the screen that last spoke wins.
    handle.send(Command::Submit { session: 1, text: "and the app?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let prompt = arg(&calls(&recorded)[1], "-p").unwrap().to_owned();
    assert!(!prompt.contains(equipe_core::roles::PHONE_MARK), "{prompt}");
    // The charter says what the mark asks of every member.
    let first = &calls(&recorded)[0];
    let charter = arg(first, "--append-system-prompt").unwrap();
    assert!(charter.contains("When a message comes marked as sent from the person's phone"), "{charter}");
}

#[tokio::test]
async fn talking_to_a_member_directly_keeps_the_pm_in_the_loop() {
    let (claude, recorded) = recording_claude(&answering("Switching to Postgres."));
    let cwd = scratch("cwd");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    add(&handle, &mut events, 2, member(&cwd, "backend")).await;

    // The person goes straight to backend…
    handle.send(Command::Submit { session: 2, text: "use Postgres".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    // …and every screen on the PM sees it happen,
    assert!(
        seen.iter().any(|e| matches!(e, Event::Notice { undo: None, session: 1, text } if text == "↪ You → backend: use Postgres")),
        "{seen:#?}"
    );
    // without the PM spending a turn on it.
    assert_eq!(calls(&recorded).len(), 1);

    // The PM's next message carries what it missed; the person sees only theirs.
    handle.send(Command::Submit { session: 1, text: "where are we?".into(), about: None });
    let pm_turn = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(matches!(&pm_turn[0], Event::UserMessage { text, .. } if text == "where are we?"));
    let prompt = arg(&calls(&recorded)[1], "-p").unwrap().to_owned();
    assert!(prompt.contains("The person told backend: use Postgres"), "{prompt}");
    assert!(prompt.contains("backend answered: Switching to Postgres."), "{prompt}");
    assert!(prompt.ends_with("where are we?"), "{prompt}");

    // Told once: the turn after that carries no briefing.
    handle.send(Command::Submit { session: 1, text: "thanks".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let prompt = arg(&calls(&recorded)[2], "-p").unwrap().to_owned();
    assert!(prompt.ends_with("thanks") && !prompt.contains("The person told backend"), "{prompt}");
}

#[tokio::test]
async fn the_squad_writes_for_the_person_in_their_language() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    handle.send(Command::Submit { session: 1, text: "랜딩 페이지 만들자".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().language().as_deref(), Some("Korean"));
    // The PM's own turn already knows, and so does a member handed a ticket.
    let pm = arg(&calls(&recorded)[0], "--append-system-prompt").unwrap().to_owned();
    assert!(pm.contains("The person writes in Korean"), "{pm}");
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "히어로", "body": "-", "owner": "frontend" })).await;
    let run = run_in(&until(&mut events, |e| matches!(e, Event::RunOpened { of: 2, .. })).await, 2);
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    let work = calls(&recorded).pop().unwrap();
    assert!(arg(&work, "-p").unwrap().ends_with("Write your summary and anything else for the person in Korean."));
}

// ── the board ──

/// A turn that takes a moment and writes `file` where it runs.
fn working_turn(file: &str) -> String {
    format!(
        "case \"$*\" in *\"You're on T-\"*) sleep 1; echo \"made by the squad\" > {file};; esac\n{}",
        answering("working on it")
    )
}

#[tokio::test]
async fn a_ticket_goes_to_its_owner_who_hands_it_in_and_the_person_accepts_it() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&working_turn("HERO.md"));
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;

    // The PM puts work on the board; equipe's rules hand it to the free frontend.
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({
        "title": "Landing hero", "body": "A headline and one button.", "owner": "frontend",
    }))
    .await;
    assert_eq!(made, ToolResult { text: "Created T-1.".into(), is_error: false, image: None });
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    let Some(Event::WorkStarted { of: Some(2), ticket: 1, workspace: Some(ws), .. }) = started.last() else {
        panic!("{started:#?}")
    };
    assert!(ws.branch.starts_with("equipe/frontend-t1-"), "{}", ws.branch);
    let assigned = ticket_changed(&started);
    assert_eq!(
        assigned.last().map(|t| (t.status, t.assignee.clone())),
        Some((TicketStatus::InProgress, Some("frontend".into())))
    );

    // Its first turn is the ticket, in its worktree, allowed to edit.
    let call = latest_call(&recorded, |p| p.starts_with("[equipe] You're on T-1")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.starts_with("[equipe] You're on T-1: Landing hero"), "{prompt}");
    assert!(prompt.contains("A headline and one button."), "{prompt}");
    assert_eq!(arg(&call, "--permission-mode"), Some("acceptEdits"));

    // It hands the work in mid-turn; at the turn's end the work is committed.
    let handed = tool(&handle, "frontend", "submit_for_review", serde_json::json!({ "summary": "Hero done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    let review =
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    let ticket = ticket_changed(&review).pop().unwrap();
    assert_eq!(ticket.note.as_deref(), Some("Hero done."));
    let branch = ticket.branch.clone().unwrap();
    assert_eq!(git(&repo, &["show", &format!("{branch}:HERO.md")]), "made by the squad");
    assert!(ws.path.exists(), "the worktree stays while the work is reviewed");
    assert!(!repo.join("HERO.md").exists(), "the person's checkout is untouched");

    // Only the person accepts: done, the branch stays to merge, the worktree goes.
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    let done =
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Done)).await;
    assert_eq!(ticket_changed(&done).pop().unwrap().branch.as_deref(), Some(branch.as_str()));
    assert!(!ws.path.exists());
    let notices = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(matches!(notices.last(), Some(Event::Notice { text, .. }) if text.starts_with("You accepted T-1")), "{notices:#?}");
}

/// The deny rules a recorded turn passed to Claude Code.
fn denied(call: &[String]) -> Vec<String> {
    settings_of(call)["permissions"]["deny"].as_array().map(|a| a.iter().filter_map(|r| r.as_str().map(str::to_owned)).collect()).unwrap_or_default()
}

#[tokio::test]
async fn the_pm_changes_code_only_on_a_ticket_of_its_own_in_its_worktree_and_never_accepts_it_itself() {
    let repo = repo();
    let turn = format!("case \"$*\" in *\"You're on T-\"*) sleep 3; echo fixed > FIX.md;; esac\n{}", answering_per_call("ok"));
    let (claude, recorded) = recording_claude(&turn);
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let only_read = format!("Edit(/{}/**)", repo.display());

    // In conversation the PM only reads the project, as every member does.
    handle.send(Command::Submit { session: 1, text: "fix the typo in the README".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let desk = latest_call(&recorded, |p| p.contains("fix the typo in the README")).await;
    assert!(denied(&desk).contains(&only_read), "{:?}", denied(&desk));
    let edit = tool(&handle, "pm", "approve", serde_json::json!({ "tool_name": "Edit", "input": { "file_path": repo.join("README.md") }, "tool_use_id": "t" })).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&edit.text).unwrap()["behavior"], "deny", "{edit:?}");

    // A one-line fix it does itself is a code ticket it owns: its own worktree and branch.
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "README typo", "body": "teh → the", "owner": "pm" })).await;
    // (It serves the person's request, made by these words: said after.)
    assert!(made.text.starts_with("Created T-1. It serves the person's request R-1"), "{made:?}");
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { of: Some(1), workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    assert!(ws.branch.starts_with("equipe/pm-t1-"), "{}", ws.branch);
    assert!(!ws.path.starts_with(&repo), "{}", ws.path.display());
    // Its ticket's turn edits there, as an engineer's does.
    let call = latest_call(&recorded, |p| p.starts_with("[equipe] You're on T-1")).await;
    assert_eq!(arg(&call, "--permission-mode"), Some("acceptEdits"));
    assert!(!denied(&call).contains(&only_read), "its worktree is its to write: {:?}", denied(&call));

    // Its own conversation goes on beside the ticket's run, and still only reads the project.
    handle.send(Command::Submit { session: 1, text: "how is it going?".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::LaneOpened { .. })), "no lane needed: {seen:#?}");
    let beside = latest_call(&recorded, |p| p.contains("how is it going?")).await;
    assert!(denied(&beside).contains(&only_read), "{:?}", denied(&beside));

    // Handed in: on its branch, the person's checkout untouched.
    let handed = tool(&handle, "pm", "submit_for_review", serde_json::json!({ "summary": "Fixed the typo.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    let review = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    let branch = ticket_changed(&review).pop().unwrap().branch.unwrap();
    assert_eq!(git(&repo, &["show", &format!("{branch}:FIX.md")]), "fixed");
    assert!(!repo.join("FIX.md").exists());

    // Where the PM accepts its team's work, its own still goes to the person.
    assert!(handle.snapshot("acme").await.pm_accepts);
    let own = tool(&handle, "pm", "accept_work", serde_json::json!({ "tickets": [1], "checked": "Read my diff." })).await;
    assert!(!own.is_error && own.text.starts_with("Nothing accepted.") && own.text.contains("your own") && own.text.contains("propose_accept"), "{own:?}");
    let status = |t: Vec<Ticket>| t.into_iter().find(|t| t.id == 1).map(|t| t.status);
    assert_eq!(status(handle.snapshot("acme").await.tickets), Some(TicketStatus::Review));
    // On the person's click it is accepted and merged, as anyone's.
    tool(&handle, "pm", "propose_accept", serde_json::json!({ "verdict": "merge", "tickets": [1] })).await;
    let up = until(&mut events, |e| matches!(e, Event::AcceptProposed { .. })).await;
    let Some(Event::AcceptProposed { proposal, .. }) = up.last() else { panic!("{up:#?}") };
    let pick = equipe_core::protocol::accept::Confirmed { ticket: 1, merge: Some(equipe_core::protocol::accept::Land::Merge) };
    handle.send(Command::ConfirmAccept { squad: "acme".into(), id: proposal.id, tickets: vec![pick], said: None });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert_eq!(git(&repo, &["show", "main:FIX.md"]), "fixed");
    handle.shutdown().await;
}

#[tokio::test]
async fn accepted_work_is_where_the_next_ticket_starts_and_lands_on_main_only_when_the_person_merges() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&working_turn("HERO.md"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&repo]), false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    tool(&handle, "frontend", "submit_for_review", serde_json::json!({ "summary": "Hero done.", "changes_screens": false })).await;
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;

    // Merging waits for acceptance.
    handle.send(Command::Merge { squad: "acme".into(), ticket: 1, push: false });
    let refused = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(refused.last(), Some(Event::Error { message, .. }) if message.contains("isn't accepted yet")), "{refused:#?}");

    // Accepting alone merges nothing, and the board says so.
    let main_before = git(&repo, &["rev-parse", "main"]);
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    let done =
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Done)).await;
    assert_eq!(ticket_changed(&done).pop().unwrap().merged, Some(false));
    assert_eq!(git(&repo, &["rev-parse", "main"]), main_before);
    assert!(!repo.join("HERO.md").exists());

    // The next ticket starts with it, though it isn't on main.
    tool(&handle, "pm", "create_ticket", serde_json::json!({
        "title": "Pricing", "body": "-", "owner": "frontend", "depends_on": [1],
    }))
    .await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    assert_eq!(std::fs::read_to_string(ws.path.join("HERO.md")).unwrap().trim(), "made by the squad");
    let prompt = arg(&latest_call(&recorded, |p| p.contains("T-2")).await, "-p").unwrap().to_owned();
    assert!(prompt.contains("starts from the accepted work of T-1"), "{prompt}");

    // The person merges: main has it, and the board knows.
    handle.send(Command::Merge { squad: "acme".into(), ticket: 1, push: false });
    let merged = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.merged == Some(true))).await;
    assert_eq!(ticket_changed(&merged).pop().unwrap().id, 1);
    assert_eq!(std::fs::read_to_string(repo.join("HERO.md")).unwrap().trim(), "made by the squad");
}

#[tokio::test]
async fn work_not_on_main_says_why_can_be_kept_on_its_branch_and_settles_when_nothing_is_left_to_merge() {
    let repo = repo();
    let claude = fake_claude(true, &answering("ok"));
    let home = squad_home(&[&repo]);
    // T-1 changed a file and changed it back (+0 −0); T-2 rewrote the README
    // that main rewrites too; T-3 is real work.
    let on_branch = |id: u32, steps: &[(&str, Option<&str>)]| {
        let branch = format!("equipe/dev-t{id}");
        git(&repo, &["branch", &branch, "main"]);
        let path = scratch("wt").join("w");
        git(&repo, &["worktree", "add", "-q", &path.to_string_lossy(), &branch]);
        for (file, text) in steps {
            match text {
                Some(text) => std::fs::write(path.join(file), text).unwrap(),
                None => std::fs::remove_file(path.join(file)).unwrap(),
            }
            git(&path, &["add", "-A"]);
            git(&path, &["commit", "-qm", file]);
        }
        git(&repo, &["worktree", "remove", "--force", &path.to_string_lossy()]);
    };
    on_branch(1, &[("NOTE.md", Some("x\n")), ("NOTE.md", None)]);
    on_branch(2, &[("README.md", Some("theirs\n"))]);
    on_branch(3, &[("PAGE.md", Some("page\n"))]);
    std::fs::write(repo.join("README.md"), "ours\n").unwrap();
    git(&repo, &["commit", "-qam", "ours"]);
    {
        let journal = Journal::for_squad(&home, "acme").unwrap();
        for id in [1, 2, 3] {
            let made = journal
                .create_ticket(&Ticket { extra: false, summary: None,
                    id: 0,
                    title: format!("Piece {id}"),
                    body: "-".into(),
                    status: TicketStatus::Done,
                    owner: Some("frontend".into()),
                    assignee: None,
                    project: Some(repo.clone()),
                    depends_on: Vec::new(),
                    branch: Some(format!("equipe/dev-t{id}")),
                    worktree: None,
                    execution: None,
                    merged: None,
                    off_main: None,
                    design_qa: None, landing: false, plan: None, model: None,
                    flow: None,
                    kind: equipe_core::protocol::TicketKind::Code,
                    created_by: "pm".into(),
                    note: None,
                    asks: vec![],
                    label: None, remaining: Vec::new(), images: Vec::new(),
                    updated_at: None,
                    started_at: None,
                    app: None,
                    priority: Default::default(), rank: 0,
                })
                .unwrap();
            let mut t = journal.ticket(made).unwrap().unwrap();
            t.merged = Some(false);
            journal.save_ticket(&t).unwrap();
        }
    }
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;

    // A merge that conflicts merges nothing, and the ticket says why.
    handle.send(Command::Merge { squad: "acme".into(), ticket: 2, push: false });
    let failed = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    let two = ticket_changed(&failed).pop().unwrap();
    assert!(matches!(&two.off_main, Some(OffMain::Conflict { detail }) if detail.contains("README.md")), "{two:?}");
    assert!(two.waits_to_merge(), "still the person's call");
    // Its owner is asked to resolve it, and the person told so.
    assert!(failed.iter().any(|e| matches!(e, Event::Error { message, .. } if message.contains("frontend"))), "{failed:?}");

    // Kept on its branch: it stops asking, and is still not on main.
    handle.send(Command::KeepOnBranch { squad: "acme".into(), ticket: 3 });
    let kept = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 3)).await;
    let three = ticket_changed(&kept).pop().unwrap();
    assert_eq!((three.off_main.clone(), three.merged), (Some(OffMain::Kept), Some(false)));
    assert!(three.not_on_main() && !three.waits_to_merge());
    // Only work accepted and off main can be kept.
    handle.send(Command::KeepOnBranch { squad: "acme".into(), ticket: 9 });
    until(&mut events, |e| matches!(e, Event::Error { .. })).await;

    // Merged after all: on main, its reason gone.
    handle.send(Command::Merge { squad: "acme".into(), ticket: 3, push: false });
    let merged = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 3 && ticket.merged == Some(true))).await;
    assert_eq!(ticket_changed(&merged).pop().unwrap().off_main, None);
    assert!(repo.join("PAGE.md").exists() && !repo.join("NOTE.md").exists());
    // T-1 had nothing left to bring: settled as merged — by the sweep off the
    // daemon's loop, at its start or after a merge — and no longer asks.
    let mut board = handle.snapshot("acme").await.tickets;
    for _ in 0..100 {
        if board.iter().any(|t| t.id == 1 && t.merged == Some(true)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        board = handle.snapshot("acme").await.tickets;
    }
    let off: Vec<(u32, Option<bool>, Option<OffMain>)> = board.iter().map(|t| (t.id, t.merged, t.off_main.clone())).collect();
    assert_eq!(off, [(1, Some(true), None), (2, Some(false), two.off_main.clone()), (3, Some(true), None)]);
}

#[tokio::test]
async fn dependencies_that_conflict_hold_the_ticket_and_say_why() {
    let repo = repo();
    let claude = fake_claude(true, &answering("ok"));
    let home = squad_home(&[&repo]);
    // Two accepted tickets whose branches both rewrote the README.
    for (id, text) in [(1, "one"), (2, "two")] {
        let branch = format!("equipe/dev-t{id}");
        git(&repo, &["branch", &branch, "main"]);
        let path = scratch("wt");
        git(&repo, &["worktree", "add", "-q", &path.join("w").to_string_lossy(), &branch]);
        std::fs::write(path.join("w/README.md"), text).unwrap();
        git(&path.join("w"), &["commit", "-qam", text]);
    }
    {
        let journal = Journal::for_squad(&home, "acme").unwrap();
        for id in [1, 2] {
            let made = journal
                .create_ticket(&Ticket { extra: false, summary: None,
                    id: 0,
                    title: format!("Piece {id}"),
                    body: "-".into(),
                    status: TicketStatus::Done,
                    owner: Some("frontend".into()),
                    assignee: None,
                    project: Some(repo.clone()),
                    depends_on: Vec::new(),
                    branch: Some(format!("equipe/dev-t{id}")),
                    worktree: None,
                    execution: None,
                    merged: Some(false),
                    off_main: None,
                    design_qa: None, landing: false, plan: None, model: None,
                    flow: None,
                    kind: equipe_core::protocol::TicketKind::Code,
                    created_by: "pm".into(),
                    note: None,
                    asks: vec![],
                    label: None, remaining: Vec::new(), images: Vec::new(),
                    updated_at: None,
                    started_at: None,
                    app: None,
                    priority: Default::default(), rank: 0,
                })
                .unwrap();
            assert_eq!(made, id);
        }
    }
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({
        "title": "Both", "body": "-", "owner": "frontend", "depends_on": [1, 2],
    }))
    .await;
    let held = until(&mut events, |e| {
        matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 3 && ticket.status == TicketStatus::Proposed)
    })
    .await;
    let note = ticket_changed(&held).pop().unwrap().note.unwrap();
    assert!(note.starts_with("Couldn't start") && note.contains("T-2") && note.contains("README.md"), "{note}");
}

#[tokio::test]
async fn dependencies_hold_a_ticket_until_the_one_before_is_done() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    add(&handle, &mut events, 2, member(&cwd, "qa")).await;
    add(&handle, &mut events, 3, member(&cwd, "data")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Test plan", "body": "-", "owner": "qa" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({
        "title": "Metrics", "body": "-", "owner": "data", "depends_on": [1],
    }))
    .await;
    // data is free, but T-2 waits for T-1.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let board = handle.snapshot("acme").await.tickets;
    assert_eq!(board[1].status, TicketStatus::Todo);

    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    let next = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    assert!(matches!(next.last(), Some(Event::WorkStarted { of: Some(3), .. })));
}

#[tokio::test]
async fn work_sent_back_returns_to_its_member_on_the_same_branch_and_conversation() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&working_turn("PAGE.md"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&repo]), false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Page", "body": "-", "owner": "frontend" })).await;
    let run = run_in(&until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await, 2);
    tool(&handle, "frontend", "submit_for_review", serde_json::json!({ "summary": "Page done.", "changes_screens": false })).await;
    let review =
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    let branch = ticket_changed(&review).pop().unwrap().branch;
    // Its turn ends (and its conversation is kept) before the person sends it
    // back: else the reopen can come first and find nothing yet to resume.
    if !review.iter().any(|e| matches!(e, Event::TurnEnded { session, .. } if *session == run)) {
        until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    }

    handle.send(Command::Reopen { squad: "acme".into(), ticket: 1, note: "make the button blue".into() });
    let again = until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    assert!(matches!(again.last(), Some(Event::WorkStarted { of: Some(2), workspace: Some(ws), .. }) if Some(&ws.branch) == branch.as_ref()));
    let call = latest_call(&recorded, |p| p.contains("The person sent it back")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("The person sent it back. Reopened: make the button blue"), "{prompt}");
    assert!(prompt.contains("save that lesson in your memory"), "a reopen is a lesson to keep: {prompt}");
    assert_eq!(arg(&call, "--resume"), Some("sess-1"), "it continues the ticket's conversation");
}

#[tokio::test]
async fn a_members_ticket_is_a_proposal_until_the_pm_accepts_it() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    add(&handle, &mut events, 2, member(&cwd, "qa")).await;
    // The person accepting everything themselves: a member's ticket waits as a proposal.
    handle.send(Command::SetPmAccepts { squad: "acme".into(), on: false });
    until(&mut events, |e| matches!(e, Event::PmAcceptsChanged { on: false, .. })).await;

    let proposed =
        tool(&handle, "qa", "create_ticket", serde_json::json!({ "title": "Flaky login test", "body": "-", "owner": "qa" })).await;
    assert!(proposed.text.starts_with("Proposed T-1"), "{proposed:?}");
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(matches!(seen.last(), Some(Event::Notice { text, .. }) if text == "qa proposed T-1: Flaky login test"));
    // Only the PM changes tickets.
    let refused = tool(&handle, "qa", "update_ticket", serde_json::json!({ "id": 1, "status": "todo" })).await;
    assert!(refused.is_error);
    // The PM accepts it, and it goes to work.
    assert!(!tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 1, "status": "todo" })).await.is_error);
    until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(2), ticket: 1, .. })).await;
    // Work in progress is the person's to change, not the PM's.
    let late = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 1, "title": "x" })).await;
    assert!(late.is_error && late.text.contains("in progress"), "{late:?}");
}

#[tokio::test]
async fn tools_refuse_what_does_not_make_sense() {
    let (site, app) = (named("site"), named("app"));
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&site, &app]), false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    let nowhere = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "x", "body": "-", "kind": "code" })).await;
    assert!(nowhere.is_error && nowhere.text.contains("several: site, app"), "{nowhere:?}");
    let odd = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "x", "kind": "chore" })).await;
    assert!(odd.is_error && odd.text.contains("code, task or action"), "{odd:?}");
    let unknown = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "x", "project": "web" })).await;
    assert!(unknown.is_error && unknown.text.contains("No project called web"), "{unknown:?}");
    let nothing = tool(&handle, "pm", "submit_for_review", serde_json::json!({ "summary": "?" })).await;
    assert!(nothing.is_error && nothing.text.contains("not on a ticket"), "{nothing:?}");
    let unstaffed =
        tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "x", "project": "app", "owner": "designer" })).await;
    assert!(!unstaffed.is_error && unstaffed.text.contains("propose_team_change (role designer)"), "{unstaffed:?}");
    let board = tool(&handle, "pm", "board", serde_json::json!({})).await;
    assert_eq!(board.text, "T-1 [todo] x — code, owner designer, project app\n");
    // Without a kind or a project, with several projects, it is a task for the squad's folder.
    let research = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Research", "owner": "designer" })).await;
    assert!(research.text.starts_with("Created T-2 (task)."), "{research:?}");
    let recast = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 2, "kind": "code" })).await;
    assert!(recast.is_error && recast.text.contains("several: site, app"), "{recast:?}");
    let recast = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 2, "kind": "action" })).await;
    assert!(!recast.is_error, "{recast:?}");
    let board = tool(&handle, "pm", "board", serde_json::json!({})).await;
    assert!(board.text.contains("T-2 [todo] Research — action, owner designer\n"), "{}", board.text);
    // Shaping what the person wrote in a line, the PM puts it up for them to take on.
    let shaped = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Shaped", "owner": "designer", "proposal": true })).await;
    assert!(shaped.text.starts_with("Proposed T-3 — it waits for the person"), "{shaped:?}");
    let board = tool(&handle, "pm", "board", serde_json::json!({})).await;
    assert!(board.text.contains("T-3 [proposed] Shaped"), "{}", board.text);
}

#[tokio::test]
async fn a_member_who_leaves_puts_its_ticket_back_for_someone_else() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    add(&handle, &mut events, 2, member(&cwd, "qa")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Review", "body": "-", "owner": "qa" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(2), .. })).await;
    add(&handle, &mut events, 3, member(&cwd, "qa")).await;

    handle.send(Command::Close { session: 2 });
    let moved = until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(3), .. })).await;
    assert!(
        ticket_changed(&moved).iter().any(|t| t.status == TicketStatus::Todo && t.note.as_deref() == Some("qa left the squad.")),
        "{moved:#?}"
    );
    handle.shutdown().await;
}

/// `ticket` has gone to `waiting`.
fn is_waiting(e: &Event, id: u32) -> bool {
    matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == id && ticket.status == TicketStatus::Waiting)
}

/// Build ahead (`build_ahead`): on a hosted team's squad, whose members have equipe's platform tools, connecting an outside
/// business account never puts a ticket down — one Connect card and the rest built now — while a real gate still can.
#[tokio::test]
async fn on_a_hosted_team_connecting_an_outside_account_never_puts_the_ticket_down() {
    let repo = repo();
    let (claude, _recorded) = recording_claude(&working_turn("WIP.md"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&repo]), false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Let players pay when they book", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let stripe = serde_json::json!({ "ask": "Connect your Stripe", "effort_minutes": 1, "needs": ["Connect your Stripe in Growth > Payments so customers can pay"] });
    // The hosted team's platform tools (they carry ask_to_connect).
    let platform = equipe_core::squad_mcp::stdio_server("equipe-platform", &["node".to_owned(), "/nonexistent/platform-mcp/server.mjs".to_owned()], None).unwrap();
    handle.send(Command::AddMcpServer { squad: "acme".into(), server: platform, sign_in: false });
    let refused = tool_on(&handle, "frontend", 1, "block_on_person", stripe).await;
    assert!(refused.is_error && refused.text.contains("ask_to_connect") && refused.text.contains("enable_payments") && refused.text.contains("opens soon"), "{refused:?}");
    let still = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == 1).unwrap();
    assert_eq!(still.status, TicketStatus::InProgress, "the ticket stays with its member, being built");
    // A token only the person can issue still gates the work.
    let token = tool_on(&handle, "frontend", 1, "block_on_person", serde_json::json!({ "ask": "Issue a GitHub token", "effort_minutes": 2, "needs": ["Issue a GitHub token with repo scope"] })).await;
    assert!(!token.is_error, "{token:?}");
    handle.shutdown().await;
}

/// Build ahead: the person's answers to the PM's fact card come back to the PM with the members working on placeholders,
/// once, so each swaps them at once.
#[tokio::test]
async fn answers_to_the_pms_fact_card_name_the_members_on_placeholders_once() {
    use equipe_core::protocol::autonomy::Autonomy;
    let repo = repo();
    let (claude, recorded) = recording_claude(&working_turn("WIP.md"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&repo]), false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Show the packages with prices", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;
    let fact = tool_on(&handle, "frontend", 1, "ask_decision", serde_json::json!({ "questions": [{ "question": "What are the real package prices?" }] })).await;
    assert!(!fact.is_error && fact.text.contains("placeholder"), "{fact:?}");
    // The PM asks the person once; the person answers.
    let asked = tool(&handle, "pm", "ask_decision", serde_json::json!({ "questions": [{ "question": "What do your packages cost?" }] })).await;
    assert!(asked.text.starts_with("Asked"), "{}", asked.text);
    let seen = until(&mut events, |e| matches!(e, Event::QuestionsAsked { .. })).await;
    let set = seen.iter().find_map(|e| if let Event::QuestionsAsked { questions, .. } = e { Some(questions.clone()) } else { None }).unwrap();
    let answer = equipe_core::protocol::decide::Answer { other: Some("Single review $49, monthly $149".into()), ..Default::default() };
    handle.send(Command::AnswerQuestions { squad: "acme".into(), id: set.id, answers: vec![answer], about: None });
    let call = latest_call(&recorded, |p| p.contains("placeholders for facts")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("T-1 · Show the packages with prices (frontend)") && prompt.contains("What are the real package prices?") && prompt.contains("`comment`"), "{prompt}");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_member_waiting_on_the_person_takes_its_next_ticket_and_comes_back_to_the_same_worktree() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&working_turn("WIP.md"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&repo]), false));
    // One backend, so the next ticket waits for this one.
    handle.send(Command::Scale { squad: "acme".into(), extra: 0 });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Analytics", "body": "-", "owner": "backend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(first), .. }) = started.last() else { panic!("{started:#?}") };
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Webhooks", "body": "-", "owner": "backend" })).await;

    // The next ticket runs beside it, in a worktree of its own.
    until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(2), ticket: 2, .. })).await;
    // Said from the member's own conversation, with two runs: neither is picked.
    let which = tool(&handle, "backend", "block_on_person", serde_json::json!({ "ask": "Do the one thing", "effort_minutes": 1, "needs": ["GitHub token"] })).await;
    assert!(which.is_error && which.text.contains("not on a ticket"), "{which:?}");
    // It can't go on without the person: the ticket waits, with their checklist.
    let empty = tool_on(&handle, "backend", 1, "block_on_person", serde_json::json!({ "needs": [] })).await;
    assert!(empty.is_error, "{empty:?}");
    // What the person must do, in one line with how long it takes, is required.
    let headless = tool_on(&handle, "backend", 1, "block_on_person", serde_json::json!({ "needs": ["GitHub token"] })).await;
    assert!(headless.is_error && headless.text.contains("`ask`"), "{headless:?}");
    let no_effort = tool_on(&handle, "backend", 1, "block_on_person", serde_json::json!({ "ask": "Issue two tokens", "needs": ["GitHub token"] })).await;
    assert!(no_effort.is_error && no_effort.text.contains("effort_minutes"), "{no_effort:?}");
    let coded = tool_on(&handle, "backend", 1, "block_on_person", serde_json::json!({ "ask": "Do T-1 TP-3 → done", "effort_minutes": 1, "needs": ["GitHub token"] })).await;
    assert!(coded.is_error && coded.text.contains("T-1"), "{coded:?}");
    let blocked = tool_on(&handle, "backend", 1, "block_on_person", serde_json::json!({
        "ask": "Issue the GitHub and PostHog keys", "effort_minutes": 5, "needs": ["GitHub token", "PostHog secrets"], "why": "to deploy",
    }))
    .await;
    assert!(!blocked.is_error, "{blocked:?}");
    let waiting = until(&mut events, |e| is_waiting(e, 1)).await;
    let ticket = ticket_changed(&waiting).pop().unwrap();
    assert_eq!(ticket.note.as_deref(), Some("Waiting on you:\n> Issue the GitHub and PostHog keys · 5 min\n- [ ] GitHub token\n- [ ] PostHog secrets\n(to deploy)"));
    assert_eq!(ticket.ask_headline().as_deref(), Some("Issue the GitHub and PostHog keys · 5 min"), "what a list reads in place of the title");
    assert_eq!(ticket.asks, ["GitHub token", "PostHog secrets"], "the asks travel as a list");
    assert_eq!(ticket.assignee.as_deref(), Some("backend"));
    assert!(first.path.exists(), "the worktree stays while the ticket waits");
    let branch = ticket.branch.clone().unwrap();
    assert_eq!(git(&repo, &["show", &format!("{branch}:WIP.md")]), "made by the squad", "the work so far is kept");

    // Its other run goes on, untouched by the wait.
    let t2 = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == 2).unwrap();
    assert_eq!((t2.status, t2.execution.map(|e| e.state)), (TicketStatus::InProgress, Some(equipe_core::protocol::ExecutionState::Active)));

    // Only a waiting ticket resumes; the person says it's done, and it comes back where it was.
    handle.send(Command::Resume { squad: "acme".into(), ticket: 2, note: String::new() });
    let refused = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(refused.last(), Some(Event::Error { message, .. }) if message.contains("isn't waiting")), "{refused:#?}");
    handle.send(Command::Resume { squad: "acme".into(), ticket: 1, note: "both are in .env.local".into() });
    let again = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    assert!(
        matches!(again.last(), Some(Event::WorkStarted { of: Some(2), workspace: Some(ws), .. }) if ws.path == first.path && ws.branch == branch),
        "{again:#?}"
    );
    let call = latest_call(&recorded, |p| p.contains("it is back")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("it is back. both are in .env.local"), "{prompt}");
    assert_eq!(arg(&call, "--resume"), Some("sess-1"), "it continues the ticket's conversation");
}

#[tokio::test]
async fn what_the_person_leaves_open_stays_on_the_ticket_and_is_asked_again_next_time() {
    use equipe_core::protocol::asks::{self, Answers, Reply};
    let repo = repo();
    let (claude, recorded) = recording_claude(&working_turn("WIP.md"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&repo]), false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "App Store", "body": "-", "owner": "backend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let needs = ["App Review 연락처를 알려 주세요.", "EU DSA 상태를 trader로 바꿔 주세요.", "가격을 정해 주세요."];
    tool(&handle, "backend", "block_on_person", serde_json::json!({ "ask": "Do the one thing", "effort_minutes": 1, "needs": needs })).await;
    until(&mut events, |e| is_waiting(e, 1)).await;

    // Answered in part: one in words, one put off, one handed back.
    let asked: Vec<String> = needs.iter().map(|n| (*n).to_owned()).collect();
    let answers = Answers { replies: vec![Reply::Text("+82 10 1234 5678".into()), Reply::Later, Reply::Yours], notes: vec![], free: "급하지 않아요".into() };
    handle.send(Command::Resume { squad: "acme".into(), ticket: 1, note: asks::answer_message(&asked, &answers) });
    let back = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let resumed = ticket_changed(&back).into_iter().rfind(|t| t.id == 1).unwrap();
    assert_eq!(resumed.remaining, [needs[1]], "what was put off stays open on the ticket");
    assert!(resumed.asks.is_empty(), "not waiting: nothing asked now");
    let call = latest_call(&recorded, |p| p.contains("→ do it yourself")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("→ do it yourself") && prompt.contains("From the person: 급하지 않아요"), "{prompt}");
    assert!(prompt.contains(equipe_core::roles::ANSWERS_GUIDE), "what each answer means: {prompt}");

    // Put down again: what was left is asked again, after the new asks.
    let blocked = tool(&handle, "backend", "block_on_person", serde_json::json!({ "ask": "Do the one thing", "effort_minutes": 1, "needs": ["빌드 번호를 알려 주세요."] })).await;
    assert!(blocked.text.contains("left 1 thing(s) open last time"), "{blocked:?}");
    handle.send(Command::Submit { session: 2, text: "end your turn".into(), about: None });
    let waiting = until(&mut events, |e| is_waiting(e, 1)).await;
    let again = ticket_changed(&waiting).pop().unwrap();
    assert_eq!(again.asks, ["빌드 번호를 알려 주세요.", needs[1]]);
    assert!(again.remaining.is_empty(), "asked again, not left open twice");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_waiting_ticket_stays_put_through_a_restart_until_the_pm_resumes_it() {
    let repo = repo();
    let claude = fake_claude(true, &answering("ok"));
    let home = squad_home(&[&repo]);
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&repo, "pm")).await;
        add(&handle, &mut events, 2, member(&repo, "backend")).await;
        tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Deploy", "body": "-", "owner": "backend" })).await;
        until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
        tool(&handle, "backend", "block_on_person", serde_json::json!({ "ask": "Do the one thing", "effort_minutes": 1, "needs": "a Vercel token" })).await;
        // The turn may already be over: a new message makes sure one ends after the tool call.
        handle.send(Command::Submit { session: 2, text: "end your turn".into(), about: None });
        until(&mut events, |e| is_waiting(e, 1)).await;
        handle.shutdown().await;
    }
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    let snapshot = handle.snapshot("acme").await;
    assert!(!snapshot.sessions.iter().any(|s| s.run.is_some_and(|r| r.of == 2)), "a waiting ticket isn't picked up again");
    assert_eq!(snapshot.tickets[0].status, TicketStatus::Waiting);
    assert_eq!(snapshot.tickets[0].asks, ["a Vercel token"], "read back from the note it is kept in");
    let worktree = snapshot.tickets[0].worktree.clone().unwrap();
    assert!(worktree.exists());

    // The PM opens it again: back to the same member, in the same worktree.
    let resumed = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 1, "status": "todo" })).await;
    assert!(!resumed.is_error, "{resumed:?}");
    let again = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    assert!(matches!(again.last(), Some(Event::WorkStarted { of: Some(2), workspace: Some(ws), .. }) if ws.path == worktree), "{again:#?}");
}

// ── persistence: the daemon's runtime ──

fn text_entries(entries: &[Entry]) -> Vec<String> {
    entries
        .iter()
        .map(|e| match e {
            Entry::User { text, .. } => format!("user: {text}"),
            Entry::Reply { text } => format!("reply: {text}"),
            other => format!("{other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn a_restarted_runtime_brings_the_squad_back_pm_first() {
    let claude = fake_claude(
        true,
        &format!("case \"$*\" in *\"--resume sess-1\"*) T=resumed;; *) T=fresh;; esac\n{}", answering("$T")),
    );
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let sent = now();
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        // Session ids are random; the PM need not have the smallest.
        add(&handle, &mut events, 9, member(&cwd, "designer")).await;
        add(&handle, &mut events, 5, member(&cwd, "pm")).await;
        handle.send(Command::Submit { session: 5, text: "remember me".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
        // Each line of what a screen attaching gets says when it was said.
        let live = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 5).unwrap();
        let said: Vec<Option<u64>> = live.recent.iter().zip(&live.recent_at).filter(|(e, _)| matches!(e, Entry::User { .. } | Entry::Reply { .. })).map(|(_, at)| *at).collect();
        assert_eq!(said.len(), 2, "{:?} {:?}", live.recent, live.recent_at);
        assert!(said.iter().all(|at| at.is_some_and(|at| at >= sent && at <= now())), "{said:?}");
        handle.shutdown().await;
    }

    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    let snapshot = handle.snapshot("acme").await;
    let names: Vec<_> = snapshot.sessions.iter().map(|s| s.member.clone().unwrap().name).collect();
    assert_eq!(names, ["pm", "designer"]);
    let pm = &snapshot.sessions[0];
    assert_eq!(pm.title.as_deref(), Some("remember me"));
    assert_eq!(text_entries(&pm.recent), ["user: remember me", "reply: fresh"]);
    // Brought back from the journal with the times they were kept at, not now's.
    assert_eq!(pm.recent_at.len(), pm.recent.len());
    let kept: Vec<u64> = pm.recent.iter().zip(&pm.recent_at).filter(|(e, _)| matches!(e, Entry::User { .. } | Entry::Reply { .. })).filter_map(|(_, at)| *at).collect();
    assert_eq!(kept.len(), 2, "{:?}", pm.recent_at);
    assert!(kept.iter().all(|&at| at >= sent && at <= now()), "{kept:?}");
    assert_eq!(snapshot.projects, [cwd]);

    // The next turn continues Claude Code's conversation.
    handle.send(Command::Submit { session: 5, text: "again".into(), about: None });
    let turn = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert_eq!(text_of(&turn), "resumed");
}

#[tokio::test]
async fn a_restarted_runtime_resumes_a_member_on_its_ticket() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let home = squad_home(&[&repo]);
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&repo, "pm")).await;
        add(&handle, &mut events, 2, member(&repo, "frontend")).await;
        tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
        until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
        handle.shutdown().await;
    }
    let (handle, _events) = runtime::start(config(&claude, &home, true));
    let snapshot = handle.snapshot("acme").await;
    let frontend = snapshot.sessions.iter().find(|s| s.run.is_some_and(|r| r.of == 2)).expect("its run carried on");
    let work = frontend.work.as_ref().expect("still on its ticket");
    assert_eq!(work.ticket, 1);
    assert!(work.workspace.as_ref().is_some_and(|ws| ws.path.exists()));
    assert_eq!(snapshot.tickets[0].status, TicketStatus::InProgress);
    // It picks the ticket up again by itself: the squad keeps working through a restart.
    assert_eq!(frontend.state, SessionState::Working);
    assert!(frontend.recent.iter().any(|e| matches!(e, Entry::Note { text, .. } if text.contains("picking T-1 up again"))), "{:?}", frontend.recent);
}

#[tokio::test]
async fn memos_and_the_pms_briefing_survive_a_restart() {
    // The PM says whether it was briefed; the designer's work runs long.
    let claude = fake_claude(
        true,
        &format!(
            "case \"$*\" in *\"since your last turn\"*) T=briefed;; *\"long job\"*|*footer*) exec sleep 30;; *) T=plain;; esac\n{}",
            answering("$T")
        ),
    );
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&cwd, "pm")).await;
        add(&handle, &mut events, 2, member(&cwd, "designer")).await;
        handle.send(Command::Submit { session: 2, text: "long job".into(), about: None });
        until(&mut events, |e| matches!(e, Event::UserMessage { session: 2, .. })).await;
        handle.send(Command::SubmitLater { session: 2, text: "and the footer".into(), about: None });
        until(&mut events, |e| matches!(e, Event::MessageQueued { .. })).await;
        handle.shutdown().await;
    }

    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    // The memo waited for a turn that the restart ended: it goes in now.
    let snapshot = handle.snapshot("acme").await;
    let designer = snapshot.sessions.iter().find(|s| s.session == 2).unwrap();
    assert!(designer.queued.is_empty(), "{:?}", designer.queued);
    assert!(text_entries(&designer.recent).contains(&"user: and the footer".to_owned()), "{:?}", designer.recent);
    // And the PM still hears what the person told the designer.
    handle.send(Command::Submit { session: 1, text: "status?".into(), about: None });
    let turn = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert_eq!(text_of(&turn), "briefed");
}

#[tokio::test]
async fn a_reply_showing_a_picture_that_is_gone_is_told_to_show_it_again_once() {
    // The PM shows a logo whose file isn't there; told so, it shows it again — the same gone file, so it is
    // not told twice in a row.
    let claude = fake_claude(
        true,
        &format!(
            "case \"$*\" in *\"can't see\"*) T='Again: ![Logo](/nonexistent/equipe-test/logo.png)';; *) T='Here it is: ![Logo](/nonexistent/equipe-test/logo.png)';; esac\n{}",
            answering("$T")
        ),
    );
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "Can I see the logo?".into(), about: None });
    let first = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(text_of(&first).starts_with("Here it is"), "{first:#?}");
    // Told at once, in a turn of its own the person never sees as their message.
    let second = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(text_of(&second).starts_with("Again"), "{}", text_of(&second));
    assert!(!second.iter().any(|e| matches!(e, Event::UserMessage { .. })), "{second:?}");
    // The same gone picture again: no third turn.
    let third = tokio::time::timeout(Duration::from_millis(1500), until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. }))).await;
    assert!(third.is_err(), "told only once for the same pictures");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_journal_keeps_finished_replies_not_streaming_fragments() {
    // Three fragments stream; one reply is kept.
    let claude = fake_claude(
        true,
        r#"cat <<EOF
{"type":"system","subtype":"init","model":"m","session_id":"s"}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"one "}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"two "}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"three"}}}
{"type":"result","subtype":"success","is_error":false,"result":"one two three","usage":{"input_tokens":3,"output_tokens":3}}
EOF"#,
    );
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    add(&handle, &mut events, 7, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 7, text: "count".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.shutdown().await;

    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert_eq!(text_entries(&journal.conversation(7).unwrap()), ["user: count", "reply: one two three"]);
    assert_eq!(journal.open_sessions().unwrap()[0].tokens, 6);
}

#[tokio::test]
async fn a_screen_attaching_mid_turn_sees_the_member_working() {
    let claude = fake_claude(true, "exec sleep 30");
    let cwd = scratch("cwd");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), true));
    add(&handle, &mut events, 3, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 3, text: "long job".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;

    let snapshot = handle.snapshot("acme").await;
    assert_eq!(snapshot.sessions[0].state, SessionState::Working);
    assert_eq!(text_entries(&snapshot.sessions[0].recent), ["user: long job"]);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_screen_attaching_mid_turn_sees_the_subagents_at_work_and_none_once_the_turn_ends() {
    // Two subagents handed work; one hands back, the other takes a step and keeps at it.
    let turn = r#"cat <<'EOF'
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Task","input":{"description":"Read the logs","prompt":"…"}},{"type":"tool_use","id":"toolu_2","name":"Agent","input":{"description":"Run the iOS tests","prompt":"…"}}]}}
{"type":"assistant","parent_tool_use_id":"toolu_2","message":{"content":[{"type":"tool_use","id":"toolu_9","name":"Bash","input":{"command":"xcodebuild test"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"nothing odd"}]}}
EOF
exec sleep 30"#;
    let claude = fake_claude(true, turn);
    let cwd = scratch("cwd");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), true));
    add(&handle, &mut events, 3, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 3, text: "long job".into(), about: None });
    until(&mut events, |e| matches!(e, Event::SubagentEnded { .. })).await;

    let snapshot = handle.snapshot("acme").await;
    let subs: Vec<(&str, &str, Option<&str>)> = snapshot.sessions[0].subagents.iter().map(|s| (s.id.as_str(), s.what.as_str(), s.step.as_deref())).collect();
    assert_eq!(subs, [("toolu_2", "Run the iOS tests", Some("Bash xcodebuild test"))]);

    handle.send(Command::Interrupt { session: 3 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(handle.snapshot("acme").await.sessions[0].subagents.is_empty(), "the turn's end takes them with it");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_look_inside_a_subagent_shows_its_brief_steps_words_and_what_it_handed_back() {
    let turn = r#"cat <<'EOF'
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Agent","input":{"description":"Capture 3 landings","prompt":"Open linear.app and capture its hero."}}]}}
{"type":"assistant","parent_tool_use_id":"toolu_1","message":{"content":[{"type":"text","text":"Starting with linear.app."},{"type":"tool_use","id":"toolu_9","name":"Bash","input":{"command":"ls shots"}}]}}
{"type":"user","parent_tool_use_id":"toolu_1","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_9","content":"linear.png"}]}}
EOF
exec sleep 30"#;
    let claude = fake_claude(true, turn);
    let cwd = scratch("cwd");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), true));
    add(&handle, &mut events, 3, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 3, text: "look around".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::SubagentEntry { entry: Entry::Tool { .. }, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::SubagentStarted { brief, .. } if brief == "Open linear.app and capture its hero.")), "its brief whole");
    assert!(seen.iter().any(|e| matches!(e, Event::SubagentEntry { id, entry: Entry::Reply { text }, .. } if id == "toolu_1" && text == "Starting with linear.app.")));
    // A screen attaching now gets what it has done so far.
    let snapshot = handle.snapshot("acme").await;
    let sub = &snapshot.sessions[0].subagents[0];
    assert_eq!(sub.brief, "Open linear.app and capture its hero.");
    assert!(matches!(&sub.entries[..], [Entry::Reply { .. }, Entry::Tool { tool, outcome: Some(o), .. }] if tool == "Bash" && o.output == "linear.png"), "{:?}", sub.entries);
    // Never the member's own conversation.
    assert!(!text_entries(&snapshot.sessions[0].recent).iter().any(|l| l.contains("Starting with linear.app")));
    handle.send(Command::Interrupt { session: 3 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn a_member_who_left_is_not_resumed() {
    let claude = fake_claude(true, &answering("ok"));
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 5, member(&cwd, "pm")).await;
        handle.send(Command::Close { session: 5 });
        until(&mut events, |e| matches!(e, Event::SessionClosed { .. })).await;
        handle.shutdown().await;
    }
    let (handle, _events) = runtime::start(config(&claude, &home, true));
    assert!(handle.snapshot("acme").await.sessions.is_empty());
}

#[tokio::test]
async fn every_screen_sees_what_was_typed() {
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = start(&claude);
    handle.send(Command::Start { session: 1, spec: spec(&scratch("cwd"), Access::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::SessionStarted { .. })).await;
    handle.send(Command::Submit { session: 1, text: "hello team".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::UserMessage { text, .. } if text == "hello team")));
}

// ── modes and permission ──

use equipe_core::protocol::{Decision, Mode};

/// A config whose members get equipe's tools — and so its permission prompts.
fn with_tools(claude: &Path, home: &Path) -> Config {
    Config { equipe_binary: Some("/opt/equipe".into()), ..config(claude, home, false) }
}

/// Put T-1 on the board for `owner` and wait until its first turn has run.
async fn first_ticket_turn(handle: &Handle, events: &mut UnboundedReceiver<Event>, recorded: &Path, owner: &str) -> Vec<String> {
    let before = calls(recorded).len();
    tool(handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": owner })).await;
    let run = run_in(&until(events, |e| matches!(e, Event::WorkStarted { .. })).await, 2);
    until(events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    let all = calls(recorded);
    assert_eq!(all.len(), before + 1);
    all.last().unwrap().clone()
}

/// A stand-in for `npx`: writes down each launch's arguments, then listens on
/// the port it was given, as Playwright's MCP server would.
fn fake_npx() -> (PathBuf, PathBuf) {
    let dir = scratch("npx");
    let launches = dir.join("launches");
    std::fs::create_dir_all(&launches).unwrap();
    let bin = dir.join("npx");
    write_script(
        &bin,
        &format!(
            r#"#!/bin/sh
n=$(ls '{launches}' | wc -l | tr -d ' ')
for a in "$@"; do printf '%s\n' "$a"; done > '{launches}'/launch-$(printf %03d $n)-$$
port=""
while [ $# -gt 0 ]; do [ "$1" = "--port" ] && port="$2"; shift; done
exec python3 -c 'import socket,sys,time
s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", int(sys.argv[1]))); s.listen(); time.sleep(600)' "$port"
"#,
            launches = launches.display()
        ),
    );
    (bin, launches)
}

/// Each browser launch's arguments, oldest first.
fn launches(dir: &Path) -> Vec<Vec<String>> {
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
    files.sort();
    files.iter().map(|f| std::fs::read_to_string(f).unwrap().lines().map(str::to_owned).collect()).collect()
}

fn browser_of(call: &[String]) -> serde_json::Value {
    let mcp: serde_json::Value = serde_json::from_str(arg(call, "--mcp-config").unwrap()).unwrap();
    mcp["mcpServers"]["browser"].clone()
}

#[tokio::test]
async fn members_browse_from_the_start_and_as_the_person_once_signed_in() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let (npx, launched) = fake_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let turn = async |handle: &Handle, events: &mut UnboundedReceiver<Event>| {
        handle.send(Command::Submit { session: 1, text: "go".into(), about: None });
        until(events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
        calls(&recorded).pop().unwrap()
    };

    // Signed in nowhere yet: a browser all the same — public pages need no
    // account — starting from an empty set of sign-ins only the person can read.
    let call = turn(&handle, &mut events).await;
    let browser = browser_of(&call);
    assert_eq!(browser["type"], "http", "{browser}");
    let url = browser["url"].as_str().unwrap().to_owned();
    let state = equipe_core::browser::state_file(&home);
    assert_eq!(std::fs::read_to_string(&state).unwrap(), r#"{"cookies":[],"origins":[]}"#);
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(std::fs::metadata(&state).unwrap().permissions().mode() & 0o777, 0o600);

    // The browser outlives the turn: the next one finds the same, with whatever
    // the person signed in to meanwhile.
    std::fs::write(&state, "{}").unwrap();
    let call = turn(&handle, &mut events).await;
    assert_eq!(browser_of(&call)["url"], url.as_str(), "the same browser, kept between turns");
    let all = launches(&launched);
    assert_eq!(all.len(), 1, "launched once: {all:?}");
    let args = &all[0];
    let has = |flag: &str| args.iter().any(|a| a == flag);
    assert!(has(equipe_core::browser::MCP_PACKAGE), "{args:?}");
    let profile = equipe_core::browser::profile(&home, "acme", "pm");
    assert!(args.windows(2).any(|w| w[0] == "--user-data-dir" && w[1] == *profile.to_string_lossy()), "a profile of its own: {args:?}");
    assert!(has("--headless") && has("--shared-browser-context") && !has("--isolated"), "{args:?}");
    assert!(url.ends_with(&format!(":{}/mcp", args.windows(2).find(|w| w[0] == "--port").unwrap()[1])), "{url} {args:?}");
    assert!(call.iter().any(|a| a == "mcp__browser"), "in auto it browses without asking");
    let settings: serde_json::Value = serde_json::from_str(arg(&call, "--settings").unwrap()).unwrap();
    assert!(
        settings["permissions"]["ask"].as_array().unwrap().iter().any(|r| r == "mcp__browser__browser_run_code_unsafe"),
        "but code outside the sandbox asks first: {settings}"
    );
    let output = &args.windows(2).find(|w| w[0] == "--output-dir").unwrap()[1];
    assert!(output.starts_with(&*std::env::temp_dir().to_string_lossy()), "pages it saves stay out of the project: {output}");
    let charter = arg(&call, "--append-system-prompt").unwrap();
    assert!(charter.contains("`ask_person`") && charter.contains("CAPTCHA"), "what it asks the person first: {charter}");

    // Read-only changes nothing anywhere — not on a website either.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { member: None, .. })).await;
    let call = turn(&handle, &mut events).await;
    assert!(browser_of(&call).is_null(), "{call:?}");
}

/// The security reviewer reads diffs and runs static checks, never a page:
/// no browser on its turns, while QA, the engineer and the PM keep theirs.
#[tokio::test]
async fn the_security_reviewer_never_gets_a_browser_and_the_others_still_do() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let (npx, launched) = fake_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), ..with_tools(&claude, &home) });
    let roles = ["security", "qa", "engineer", "pm"];
    for (id, role) in (1..).zip(roles) {
        add(&handle, &mut events, id, member(&repo, role)).await;
    }
    for (id, role) in (1..).zip(roles) {
        handle.send(Command::Submit { session: id, text: "go".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == id)).await;
        let call = calls(&recorded).pop().unwrap();
        let browses = !browser_of(&call).is_null();
        let allowed = call.iter().skip_while(|a| *a != "--allowedTools").skip(1).take_while(|a| !a.starts_with("--")).any(|a| a == "mcp__browser");
        assert_eq!((browses, allowed), (role != "security", role != "security"), "{role} in auto: {call:?}");
    }
    assert_eq!(launches(&launched).len(), 3, "no browser was ever started for the security reviewer");
}

#[tokio::test]
async fn the_browser_shows_on_screen_when_asked_and_its_code_tool_follows_the_mode() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let (npx, launched) = fake_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    // A turn, and the arguments of the browser that turn used.
    let turn = async |handle: &Handle, events: &mut UnboundedReceiver<Event>, session: u64| {
        handle.send(Command::Submit { session, text: "go".into(), about: None });
        until(events, |e| matches!(e, Event::TurnEnded { session: s, .. } if *s == session)).await;
        let call = calls(&recorded).pop().unwrap();
        let port = browser_of(&call)["url"].as_str().unwrap().rsplit(':').next().unwrap().trim_end_matches("/mcp").to_owned();
        let args = launches(&launched).into_iter().rfind(|a| a.windows(2).any(|w| w[0] == "--port" && w[1] == port)).unwrap();
        let settings: serde_json::Value = arg(&call, "--settings").map_or(serde_json::Value::Null, |s| serde_json::from_str(s).unwrap());
        (call, args, settings)
    };
    let asks_for_code = |settings: &serde_json::Value| {
        settings["permissions"]["ask"].as_array().is_some_and(|a| a.iter().any(|r| r == "mcp__browser__browser_run_code_unsafe"))
    };

    // Headless by default; in auto, running code in the browser asks first.
    let (call, args, settings) = turn(&handle, &mut events, 1).await;
    assert!(args.iter().any(|a| a == "--headless"), "{args:?}");
    assert!(asks_for_code(&settings), "{settings}");
    assert!(!call.iter().any(|a| a == "mcp__browser__browser_run_code_unsafe"), "not blocked: {call:?}");

    // On screen for one member — a browser of its own, opened anew — the rest stay hidden.
    handle.send(Command::ShowBrowser { squad: "acme".into(), member: Some("pm".into()), show: true });
    let (_, args, _) = turn(&handle, &mut events, 1).await;
    assert!(!args.iter().any(|a| a == "--headless"), "{args:?}");
    let (_, args, _) = turn(&handle, &mut events, 2).await;
    assert!(args.iter().any(|a| a == "--headless"), "frontend's stays hidden: {args:?}");
    // For everyone, then hidden again — and kept in the squad's journal.
    handle.send(Command::ShowBrowser { squad: "acme".into(), member: None, show: true });
    let (_, args, _) = turn(&handle, &mut events, 2).await;
    assert!(!args.iter().any(|a| a == "--headless"), "{args:?}");
    handle.send(Command::ShowBrowser { squad: "acme".into(), member: Some("frontend".into()), show: false });
    let (_, args, _) = turn(&handle, &mut events, 2).await;
    assert!(args.iter().any(|a| a == "--headless"), "{args:?}");
    let (_, args, _) = turn(&handle, &mut events, 1).await;
    assert!(!args.iter().any(|a| a == "--headless"), "pm still shows: {args:?}");
    assert!(Journal::for_squad(&home, "acme").unwrap().browser_shown("pm"));

    // In full, the code runs without asking.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Full) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;
    let (_, _, settings) = turn(&handle, &mut events, 1).await;
    assert!(!asks_for_code(&settings), "{settings}");
}

#[tokio::test]
async fn the_pm_changes_what_the_person_asks_and_only_their_tap_widens_what_the_squad_does() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;

    // What only narrows the squad: done at once.
    let done = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "idle_wake_hours", "value": "6" })).await;
    assert!(!done.is_error && done.text.starts_with("Done:"), "{}", done.text);
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().idle_wake_hours(), 6);
    let narrowed = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "mode", "member": "frontend", "value": "ask" })).await;
    assert!(!narrowed.is_error, "{}", narrowed.text);
    until(&mut events, |e| matches!(e, Event::ModeChanged { mode: Some(Mode::Ask), .. })).await;
    let read = tool(&handle, "pm", "settings", serde_json::json!({})).await;
    assert!(read.text.contains("idle_wake_hours): 6 h") && read.text.contains("frontend: engine") && read.text.contains("mode ask"), "{}", read.text);

    // A member changes nothing, and reads nothing of it.
    let refused = tool(&handle, "frontend", "change_setting", serde_json::json!({ "setting": "mode", "value": "full" })).await;
    assert!(refused.is_error && refused.text.contains("Only the PM"), "{}", refused.text);
    assert!(tool(&handle, "frontend", "settings", serde_json::json!({})).await.is_error);

    // What widens it: a card the daemon writes, and nothing until the person's tap.
    let handle2 = handle.clone();
    let asking = tokio::spawn(async move {
        tool(&handle2, "pm", "change_setting", serde_json::json!({ "setting": "mode", "member": "frontend", "value": "full", "why": "they said go faster" })).await
    });
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(approval.tool, "Change setting");
    assert!(approval.action.contains("frontend"), "the card says whose: {}", approval.action);
    assert!(!asked.iter().any(|e| matches!(e, Event::ModeChanged { mode: Some(Mode::Full), .. })), "not before the tap");
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Allow, words: None, said: None });
    until(&mut events, |e| matches!(e, Event::ModeChanged { member: Some(m), mode: Some(Mode::Full), .. } if m == "frontend")).await;
    assert!(asking.await.unwrap().text.starts_with("The person said yes"));

    // Said no: as it was.
    let handle3 = handle.clone();
    let asking = tokio::spawn(async move { tool(&handle3, "pm", "change_setting", serde_json::json!({ "setting": "pm_accepts", "value": "on" })).await });
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Deny, words: None, said: None });
    assert!(asking.await.unwrap().text.starts_with("The person said no"));
}

#[tokio::test]
async fn the_pm_reads_and_changes_subagents_at_once_with_a_card_only_for_an_increase() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;

    let read = tool(&handle, "pm", "settings", serde_json::json!({})).await;
    assert!(read.text.contains("subagents_at_once): default — Claude 20, Codex 6"), "{}", read.text);

    let refused = tool(&handle, "frontend", "change_setting", serde_json::json!({ "setting": "subagents_at_once", "value": "5" })).await;
    assert!(refused.is_error && refused.text.contains("Only the PM"), "{}", refused.text);
    let out_of_range = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "subagents_at_once", "value": "51" })).await;
    assert!(out_of_range.is_error && out_of_range.text.contains("1 through 50"), "{}", out_of_range.text);

    // Five narrows both engine defaults, so it applies immediately and emits
    // the same event as the desktop setting.
    let narrowed = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "subagents_at_once", "value": "5" })).await;
    assert!(!narrowed.is_error && narrowed.text.starts_with("Done:"), "{}", narrowed.text);
    until(&mut events, |e| matches!(e, Event::SubagentsAtOnceChanged { at_once: Some(5), .. })).await;
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().subagents_at_once(), Some(5));
    let read = tool(&handle, "pm", "settings", serde_json::json!({})).await;
    assert!(read.text.contains("subagents_at_once): 5"), "{}", read.text);

    // Raising it waits on the person's card; the command is only applied on yes.
    let handle2 = handle.clone();
    let asking = tokio::spawn(async move {
        tool(&handle2, "pm", "change_setting", serde_json::json!({ "setting": "subagents_at_once", "value": "50", "why": "run more work in parallel" })).await
    });
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(approval.tool, "Change setting");
    assert!(approval.action.contains("50 subagents"), "{}", approval.action);
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().subagents_at_once(), Some(5), "not before the tap");
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Allow, words: None, said: None });
    until(&mut events, |e| matches!(e, Event::SubagentsAtOnceChanged { at_once: Some(50), .. })).await;
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().subagents_at_once(), Some(50));
    assert!(asking.await.unwrap().text.starts_with("The person said yes"));
}

#[tokio::test]
async fn the_pm_sets_parallel_work_to_max_only_on_the_persons_tap_and_back_to_auto_at_once() {
    use equipe_core::protocol::lanes::{Parallel, ParallelMode};
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;

    let read = tool(&handle, "pm", "settings", serde_json::json!({})).await;
    assert!(read.text.contains("Speed (parallel): balanced"), "{}", read.text);
    let out_of_range = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "parallel", "value": "max", "per_member": 40 })).await;
    assert!(out_of_range.is_error && out_of_range.text.contains("1 through 12"), "{}", out_of_range.text);

    // Max spends the plan faster: the person's card, applied on their yes alone.
    let handle2 = handle.clone();
    let asking = tokio::spawn(async move {
        tool(&handle2, "pm", "change_setting", serde_json::json!({ "setting": "parallel", "value": "max", "per_member": 8, "why": "run flat out" })).await
    });
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(approval.tool, "Change setting");
    assert!(approval.action.contains("8 tickets per member and 16 per engine"), "{}", approval.action);
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().parallel(), Parallel::default(), "not before the tap");
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Allow, words: None, said: None });
    until(&mut events, |e| matches!(e, Event::ParallelChanged { parallel, .. } if *parallel == Parallel::max(8, 16))).await;
    assert!(asking.await.unwrap().text.starts_with("The person said yes"));
    let read = tool(&handle, "pm", "settings", serde_json::json!({})).await;
    assert!(read.text.contains("Speed (parallel): full — up to 8 tickets per member and 16 per engine"), "{}", read.text);

    // Auto only narrows: at once, max's caps kept.
    let narrowed = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "parallel", "value": "auto" })).await;
    assert!(!narrowed.is_error && narrowed.text.starts_with("Done:"), "{}", narrowed.text);
    until(&mut events, |e| matches!(e, Event::ParallelChanged { parallel, .. } if parallel.mode == ParallelMode::Auto)).await;
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().parallel(), Parallel { mode: ParallelMode::Auto, ..Parallel::max(8, 16) });
    handle.shutdown().await;
}

#[tokio::test]
async fn the_pm_moves_members_to_another_engine_only_on_the_persons_tap_and_never_through_their_model() {
    use equipe_core::protocol::Engine;
    use equipe_core::protocol::engines::Why;
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "designer")).await;
    add(&handle, &mut events, 3, member(&repo, "mobile")).await;
    add(&handle, &mut events, 4, member(&repo, "mobile")).await;
    let change = |args: serde_json::Value| {
        let handle = handle.clone();
        tokio::spawn(async move { tool(&handle, "pm", "change_setting", args).await })
    };

    // What went wrong: a Codex model put in a Claude member's model. Refused, pointing at `engine`; nothing changes.
    let refused = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "model", "member": "designer", "value": "gpt-6.1-sol" })).await;
    assert!(refused.is_error && refused.text.contains("setting `engine`") && refused.text.contains("Nothing changed"), "{}", refused.text);
    let unknown = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "model", "member": "designer", "value": "llama-4" })).await;
    assert!(unknown.is_error && unknown.text.contains("claude-opus-5-5"), "Claude's models listed: {}", unknown.text);
    let effort = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "effort", "member": "designer", "value": "minimal" })).await;
    assert!(effort.is_error && effort.text.contains("low | medium | high | xhigh | max"), "{}", effort.text);
    assert!(!within(&mut events, 300).await.iter().any(|e| matches!(e, Event::ModelKnown { .. } | Event::ApprovalRequested { .. })));
    // Within its own engine: at once, as before.
    let own = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "model", "member": "designer", "value": "sonnet" })).await;
    assert!(!own.is_error && own.text.starts_with("Done:"), "{}", own.text);

    // A move names a model of the engine it goes to, and only members not there yet.
    let wrong = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "engine", "members": ["designer"], "value": "codex", "model": "opus" })).await;
    assert!(wrong.is_error && wrong.text.contains("Claude model") && wrong.text.contains("Nothing was asked"), "{}", wrong.text);
    let there = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "engine", "members": ["designer"], "value": "claude" })).await;
    assert!(there.is_error && there.text.contains("already on Claude"), "{}", there.text);
    let nobody = tool(&handle, "pm", "change_setting", serde_json::json!({ "setting": "engine", "members": ["designer", "android"], "value": "codex" })).await;
    assert!(nobody.is_error && nobody.text.contains("No member called android"), "{}", nobody.text);
    // A member moves nobody.
    let member = tool(&handle, "designer", "change_setting", serde_json::json!({ "setting": "engine", "members": ["designer"], "value": "codex" })).await;
    assert!(member.is_error && member.text.contains("Only the PM"), "{}", member.text);

    // Three members, one card the daemon writes: who moves where, and when each one does. Said no: nothing moves.
    let args = serde_json::json!({ "setting": "engine", "members": ["designer", "mobile", "mobile-2"], "value": "codex", "why": "they said to go with Codex" });
    let asking = change(args.clone());
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(approval.tool, "Move engine");
    let lines: Vec<&str> = approval.action.lines().collect();
    assert_eq!(lines[0], "Move designer, mobile, mobile-2 to Codex");
    for name in ["designer", "mobile", "mobile-2"] {
        assert!(lines.contains(&format!("{name} switches to Codex as soon as it's free, its conversation handed over.").as_str()), "{lines:#?}");
    }
    assert_eq!(approval.reason.as_deref(), Some("they said to go with Codex"));
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Deny, words: None, said: None });
    assert!(asking.await.unwrap().text.starts_with("The person said no"));
    assert!(!within(&mut events, 300).await.iter().any(|e| matches!(e, Event::EngineProposed { .. })), "nothing moves on a no");

    // Said yes: the person's own move, as their model picker makes it.
    let asking = change(args);
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    assert!(!asked.iter().any(|e| matches!(e, Event::EngineProposed { .. })), "not before the tap");
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Allow, words: None, said: None });
    let moved = until(&mut events, |e| matches!(e, Event::EngineProposed { .. })).await;
    let Some(Event::EngineProposed { proposal, .. }) = moved.last() else { unreachable!() };
    assert_eq!((proposal.why, proposal.applied), (Why::Person, true));
    let names: Vec<(&str, Engine, Engine)> = proposal.moves.iter().map(|m| (m.member.as_str(), m.from, m.to)).collect();
    assert_eq!(names, [("designer", Engine::Claude, Engine::Codex), ("mobile", Engine::Claude, Engine::Codex), ("mobile-2", Engine::Claude, Engine::Codex)]);
    let said = asking.await.unwrap();
    assert!(said.text.starts_with("The person said yes: Move designer, mobile, mobile-2 to Codex."), "{}", said.text);
}

#[tokio::test]
async fn running_code_in_the_browser_shows_the_code_to_the_person() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let code = "async (page) => {\n  await page.goto('https://vercel.com');\n  return page.title();\n}";
    let handle2 = handle.clone();
    let arguments = serde_json::json!({ "tool_name": "mcp__browser__browser_run_code_unsafe", "input": { "code": code } });
    let waiting = tokio::spawn(async move { tool(&handle2, "frontend", "approve", arguments).await });
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(approval.action, code, "the person sees the code itself");
    assert!(approval.reason.as_deref().is_some_and(|r| r.contains("outside the sandbox")), "{:?}", approval.reason);
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Allow, words: None, said: None });
    let verdict: serde_json::Value = serde_json::from_str(&waiting.await.unwrap().text).unwrap();
    assert_eq!(verdict["behavior"], "allow");
}

/// A permission request that is put to the person: its card's kind, answered no.
async fn asked_and_refused(handle: &Handle, events: &mut UnboundedReceiver<Event>, tool_name: &str, input: serde_json::Value) -> equipe_core::protocol::autonomy::Kind {
    let handle2 = handle.clone();
    let arguments = serde_json::json!({ "tool_name": tool_name, "input": input, "tool_use_id": "t" });
    let waiting = tokio::spawn(async move { tool(&handle2, "frontend", "approve", arguments).await });
    let asked = until(events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    let kind = approval.ask.as_ref().expect("a kind").kind;
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Deny, words: None, said: None });
    let verdict: serde_json::Value = serde_json::from_str(&waiting.await.unwrap().text).unwrap();
    assert_eq!(verdict["behavior"], "deny");
    kind
}

async fn verdict_of(handle: &Handle, tool_name: &str, input: serde_json::Value) -> String {
    let said = tool(handle, "frontend", "approve", serde_json::json!({ "tool_name": tool_name, "input": input, "tool_use_id": "t" })).await;
    serde_json::from_str::<serde_json::Value>(&said.text).unwrap()["behavior"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn the_squads_own_scratch_under_dot_equipe_is_not_a_secret_while_keys_and_other_squads_still_ask() {
    use equipe_core::protocol::autonomy::Kind;
    let site = named("site");
    // Where a real install keeps it: under a folder called `.equipe`.
    let home = scratch("dot").join(".equipe");
    std::fs::create_dir_all(&home).unwrap();
    squads::create(&home, "acme", &site).unwrap();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;

    // Its ticket's scratch folder is part of the work: written without asking.
    let shoot = home.join("tmp/acme/t1/shoot.mjs");
    assert_eq!(verdict_of(&handle, "Write", serde_json::json!({ "file_path": shoot })).await, "allow");
    assert_eq!(verdict_of(&handle, "Bash", serde_json::json!({ "command": format!("node {}", shoot.display()) })).await, "allow", "running what it wrote is no more");
    // Reading what it made there is no secret either.
    assert_eq!(verdict_of(&handle, "Read", serde_json::json!({ "file_path": home.join("tmp/acme/t1/shot.png") })).await, "allow");
    // Everything else under `.equipe` keeps asking: config, another squad's scratch, a way out with `..`.
    for path in [home.join("config.json"), home.join("tmp/other/t1/x.mjs"), home.join("tmp/acme/t1/../../../keys/token"), home.join("tmp/acme/t1/.env")] {
        let kind = asked_and_refused(&handle, &mut events, "Write", serde_json::json!({ "file_path": path })).await;
        assert_eq!(kind, Kind::SignIn, "{}", path.display());
    }
    handle.shutdown().await;
}

#[tokio::test]
async fn a_file_the_person_sent_is_read_without_asking_them_while_the_rest_of_dot_equipe_still_asks() {
    use equipe_core::protocol::autonomy::Kind;
    let site = named("site");
    let home = scratch("uploads").join(".equipe");
    std::fs::create_dir_all(home.join("uploads")).unwrap();
    squads::create(&home, "acme", &site).unwrap();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    // Asked about everything: still, what the person sent isn't put back to them.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Ask) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;
    let sent = home.join("uploads/1795000000000-attach-test.png");
    std::fs::write(&sent, b"png").unwrap();
    assert_eq!(verdict_of(&handle, "Read", serde_json::json!({ "file_path": sent })).await, "allow");
    assert_eq!(verdict_of(&handle, "Bash", serde_json::json!({ "command": format!("file {}", sent.display()) })).await, "allow");
    // Writing there, climbing out of it, and the rest of equipe's folder keep asking.
    assert_eq!(asked_and_refused(&handle, &mut events, "Write", serde_json::json!({ "file_path": sent })).await, Kind::SignIn);
    assert_eq!(asked_and_refused(&handle, &mut events, "Read", serde_json::json!({ "file_path": home.join("uploads/../config.json") })).await, Kind::SignIn);
    assert_eq!(asked_and_refused(&handle, &mut events, "Read", serde_json::json!({ "file_path": home.join("config.json") })).await, Kind::SignIn);
    handle.shutdown().await;
}

#[tokio::test]
async fn on_full_autonomy_internal_work_goes_ahead_and_outward_or_irreversible_things_still_ask() {
    use equipe_core::protocol::autonomy::{Autonomy, Kind};
    let site = named("site");
    let home = scratch("full").join(".equipe");
    std::fs::create_dir_all(&home).unwrap();
    squads::create(&home, "acme", &site).unwrap();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    // Asked about everything, as on the desktop by default.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Ask) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;
    let notes = squads_home(&home).join("notes/plan.md");
    assert_eq!(asked_and_refused(&handle, &mut events, "Bash", serde_json::json!({ "command": "npm install" })).await, Kind::Other);
    assert_eq!(asked_and_refused(&handle, &mut events, "Write", serde_json::json!({ "file_path": notes })).await, Kind::Other);

    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;
    for command in ["npm install", "npm run build && npm test", "npm run dev &", "git commit -am 'fix' && git merge main", "node shoot.mjs", "rm -rf node_modules dist", "pip install -r requirements.txt"] {
        assert_eq!(verdict_of(&handle, "Bash", serde_json::json!({ "command": command })).await, "allow", "{command}");
    }
    assert_eq!(verdict_of(&handle, "Write", serde_json::json!({ "file_path": notes })).await, "allow");
    assert_eq!(verdict_of(&handle, "Edit", serde_json::json!({ "file_path": home.join("tmp/acme/t1/a.mjs") })).await, "allow");
    // Outward, spending, deleting what isn't the workspace's, credentials, the system, the browser's code: asked.
    let asks: [(&str, serde_json::Value, Kind); 9] = [
        ("Bash", serde_json::json!({ "command": "git push origin main" }), Kind::Outside),
        ("Bash", serde_json::json!({ "command": "vercel deploy --prod" }), Kind::Outside),
        ("Bash", serde_json::json!({ "command": "curl -X POST https://api.example.com/send -d 'hi'" }), Kind::Other),
        ("Bash", serde_json::json!({ "command": "npx wrangler deploy" }), Kind::Other),
        ("Bash", serde_json::json!({ "command": "rm -rf ../../Documents" }), Kind::Deletion),
        ("Bash", serde_json::json!({ "command": "cat ~/.aws/credentials" }), Kind::SignIn),
        ("Write", serde_json::json!({ "file_path": home.join("config.json") }), Kind::SignIn),
        ("Write", serde_json::json!({ "file_path": "/etc/hosts" }), Kind::Other),
        ("mcp__browser__browser_run_code_unsafe", serde_json::json!({ "code": "async (page) => page.click('#buy')" }), Kind::Other),
    ];
    for (tool_name, input, kind) in asks {
        assert_eq!(asked_and_refused(&handle, &mut events, tool_name, input.clone()).await, kind, "{input}");
    }
    // The person's setting, not a member's: a member can't send it.
    assert!(equipe_core::permissions::person_only(&Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full }));
    handle.shutdown().await;
}

#[tokio::test]
async fn the_persons_words_on_a_request_reach_the_member_with_their_answer() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    let ask = |handle: &Handle, name: &'static str, arguments: serde_json::Value| {
        let handle = handle.clone();
        tokio::spawn(async move { tool(&handle, "backend", name, arguments).await })
    };
    let requested = |events: &[Event]| match events.last() {
        Some(Event::ApprovalRequested { approval, .. }) => approval.id,
        _ => unreachable!(),
    };

    // No, and why: the member reads the person's words as their no.
    let code = |c: &str| serde_json::json!({ "tool_name": "mcp__browser__browser_run_code_unsafe", "input": { "code": c } });
    let waiting = ask(&handle, "approve", code("async (page) => page.click('#delete')"));
    let id = requested(&until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await);
    handle.send(Command::Decide { squad: "acme".into(), approval: id, decision: Decision::Deny, words: Some("삭제 말고 보관으로 옮겨".into()), said: None });
    let verdict: serde_json::Value = serde_json::from_str(&waiting.await.unwrap().text).unwrap();
    assert_eq!(verdict["behavior"], "deny");
    assert!(verdict["message"].as_str().unwrap().contains("삭제 말고 보관으로 옮겨"), "{verdict}");

    // A question the member asked: the yes carries the words.
    let waiting = ask(&handle, "ask_person", serde_json::json!({ "action": "CSR에 삭제 요청 등록", "why": "-" }));
    let id = requested(&until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await);
    handle.send(Command::Decide { squad: "acme".into(), approval: id, decision: Decision::Allow, words: Some("제목에 [긴급] 붙여".into()), said: None });
    let said = waiting.await.unwrap().text;
    assert!(said.contains("said yes") && said.contains("제목에 [긴급] 붙여"), "{said}");

    // Allowed: the permission can't carry words, so they go to the member as the person's own.
    let waiting = ask(&handle, "approve", code("async (page) => page.title()"));
    let id = requested(&until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await);
    handle.send(Command::Decide { squad: "acme".into(), approval: id, decision: Decision::Allow, words: Some("끝나면 결과 요약해 줘".into()), said: None });
    let verdict: serde_json::Value = serde_json::from_str(&waiting.await.unwrap().text).unwrap();
    assert_eq!(verdict["behavior"], "allow");
    let seen = until(&mut events, |e| matches!(e, Event::UserMessage { session: 2, .. } | Event::SteerQueued { session: 2, .. } | Event::MessageQueued { session: 2, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::UserMessage { text, .. } | Event::SteerQueued { text, .. } | Event::MessageQueued { text, .. } if text.contains("끝나면 결과 요약해 줘"))), "{seen:#?}");
}

#[tokio::test]
async fn the_project_in_focus_travels_with_the_persons_message() {
    let (site, app) = (named("site"), named("app"));
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&site, &app]), false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    handle.send(Command::Focus { squad: "acme".into(), project: Some("app".into()) });
    handle.send(Command::Submit { session: 1, text: "add an onboarding screen".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let prompt = arg(&calls(&recorded)[0], "-p").unwrap().to_owned();
    assert!(prompt.contains("looking at the project app") && prompt.ends_with("add an onboarding screen"), "{prompt}");
    // Back to all: about the whole squad, in the same conversation.
    handle.send(Command::Focus { squad: "acme".into(), project: None });
    handle.send(Command::Submit { session: 1, text: "and the site?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let last = calls(&recorded).last().unwrap().clone();
    let prompt = arg(&last, "-p").unwrap().to_owned();
    assert!(!prompt.contains("the project app") && prompt.contains("looking at the whole squad"), "{prompt}");
    assert_eq!(arg(&last, "--resume"), Some("sess-1"));
}

/// A turn that reports how full its context got: `used` of a 200k window.
fn answering_with_context(text: &str, used: u64) -> String {
    format!(
        r#"cat <<EOF
{{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}}
{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}}],"usage":{{"input_tokens":5,"cache_read_input_tokens":{used},"cache_creation_input_tokens":0,"output_tokens":0}}}}}}
{{"type":"result","subtype":"success","is_error":false,"result":"{text}","usage":{{"input_tokens":5,"cache_read_input_tokens":{used},"output_tokens":2}},"modelUsage":{{"claude-test":{{"contextWindow":200000}}}}}}
EOF"#
    )
}

#[tokio::test]
async fn a_desk_conversation_grown_too_full_starts_afresh_from_a_summary() {
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (claude, recorded) = recording_claude(&answering_with_context("noted", 150_000));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    let turn = async |handle: &Handle, events: &mut UnboundedReceiver<Event>, text: &str| {
        handle.send(Command::Submit { session: 1, text: text.into(), about: None });
        until(events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await
    };

    // The turn says it filled 150k of 200k: counted with its cache, and seen.
    let ended = turn(&handle, &mut events, "plan the launch").await;
    let Some(Event::TurnEnded { usage: Some(usage), .. }) = ended.last() else { panic!("{ended:?}") };
    assert_eq!((usage.context_tokens, usage.context_window), (Some(150_005), Some(200_000)));
    assert_eq!(usage.total(), 5 + 150_000 + 2, "cached input counts");
    let pm = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 1).unwrap();
    assert_eq!(pm.context, Some((150_005, 200_000)));

    // 75% full: the next turn starts a fresh conversation, handed where the last left off.
    let ended = turn(&handle, &mut events, "and the pricing?").await;
    assert!(ended.iter().any(|e| matches!(e, Event::Notice { text, .. } if text.contains("a fresh conversation: the last one had filled 150k of 200k"))), "{ended:?}");
    // equipe's own compaction, for room: said as it begins and ends, before the turn runs.
    let began = ended.iter().position(|e| matches!(e, Event::Compacting { session: 1, trigger: CompactTrigger::Auto, member: Some(m), .. } if m == "pm")).expect("compacting");
    let done = ended.iter().position(|e| matches!(e, Event::Compacted { session: 1, trigger: CompactTrigger::Auto, .. })).expect("compacted");
    assert!(began < done, "{ended:?}");
    let call = calls(&recorded).pop().unwrap();
    assert_eq!(arg(&call, "--resume"), None, "not the old conversation");
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("this is a fresh conversation") && prompt.contains("- the person: plan the launch") && prompt.contains("- you: noted"), "{prompt}");
    assert!(prompt.ends_with("and the pricing?"), "{prompt}");
}

#[tokio::test]
async fn compact_asked_for_is_a_manual_compaction_and_clear_is_none() {
    let cwd = scratch("cwd");
    let (claude, _) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&cwd])));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "first".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.send(Command::Refresh { session: 1, summary: true });
    handle.send(Command::Submit { session: 1, text: "second".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let estimate = seen.iter().find_map(|e| match e {
        Event::Compacting { trigger: CompactTrigger::Manual, estimate_ms, started_at, .. } => Some((*estimate_ms, *started_at)),
        _ => None,
    });
    let (estimate_ms, started_at) = estimate.expect("manual compacting");
    assert!(estimate_ms > 0 && started_at > 1_700_000_000_000, "a guess, in ms; unix ms");
    assert!(seen.iter().any(|e| matches!(e, Event::Compacted { trigger: CompactTrigger::Manual, .. })), "{seen:#?}");
    // Starting clean hands nothing on: no compaction.
    handle.send(Command::Refresh { session: 1, summary: false });
    handle.send(Command::Submit { session: 1, text: "third".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::Compacting { .. })), "{seen:#?}");
}

/// A turn in which Claude Code compacts its conversation for a moment, as
/// it says it does, before it answers. `ends`: it says the compaction ended.
fn compacting_then_answering(ends: bool) -> String {
    let end = if ends { r#"{"type":"system","subtype":"status","status":null,"compact_result":"success"}"# } else { "" };
    format!(
        r#"cat <<EOF
{{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}}
{{"type":"system","subtype":"status","status":"compacting","compact_output_chars":0}}
EOF
sleep 1
cat <<EOF
{end}
{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"done"}}}}}}
{{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{{"input_tokens":3,"output_tokens":1}}}}
EOF"#
    )
}

#[tokio::test]
async fn while_claude_code_compacts_every_screen_knows_and_nothing_said_meanwhile_is_lost() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, &compacting_then_answering(true));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&cwd])));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "plan the launch".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::Compacting { .. })).await;
    let Some(Event::Compacting { trigger, estimate_ms, member, .. }) = seen.last() else { unreachable!() };
    assert_eq!((*trigger, *estimate_ms, member.as_deref()), (CompactTrigger::Auto, 120_000, Some("pm")), "none before: the cautious guess");
    // A screen attaching now sees it.
    let pm = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 1).unwrap();
    assert_eq!(pm.compacting.map(|c| (c.trigger, c.estimate_ms)), Some((CompactTrigger::Auto, 120_000)));

    // Said while it compacts: not read this turn, it waits, and is delivered after.
    handle.send(Command::Submit { session: 1, text: "and the pricing?".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let took = seen.iter().find_map(|e| if let Event::Compacted { took_ms, .. } = e { Some(*took_ms) } else { None }).expect("compacted");
    assert!(took >= 900, "{took}");
    assert!(seen.iter().any(|e| matches!(e, Event::SteerQueued { text, .. } if text == "and the pricing?")), "{seen:#?}");
    let pm = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 1).unwrap();
    assert!(pm.compacting.is_none());
    let next = until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    assert!(matches!(next.last(), Some(Event::UserMessage { text, .. }) if text == "and the pricing?"), "{next:#?}");
    // The next one's guess is how long that one took.
    let seen = until(&mut events, |e| matches!(e, Event::Compacting { .. })).await;
    assert!(matches!(seen.last(), Some(Event::Compacting { estimate_ms, .. }) if *estimate_ms == took), "{seen:#?}");
}

#[tokio::test]
async fn a_turn_that_ends_mid_compaction_says_it_failed() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, &compacting_then_answering(false));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&cwd])));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "go".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let failed = seen.iter().position(|e| matches!(e, Event::CompactFailed { message, .. } if message.contains("ended before"))).expect("failed");
    assert_eq!(failed, seen.len() - 2, "just before the turn's end: {seen:#?}");
    let pm = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 1).unwrap();
    assert!(pm.compacting.is_none());
}

#[tokio::test]
async fn the_person_can_start_a_members_conversation_clean() {
    let cwd = scratch("cwd");
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&cwd])));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "first".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.send(Command::Refresh { session: 1, summary: false });
    until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("starts clean"))).await;
    handle.send(Command::Submit { session: 1, text: "second".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let call = calls(&recorded).pop().unwrap();
    assert_eq!(arg(&call, "--resume"), None);
    let prompt = arg(&call, "-p").unwrap();
    // What was said before isn't carried — only what the board holds: the request it was.
    assert!(prompt.starts_with("[equipe: this is a fresh conversation. Your memory") && !prompt.replace("R-1 “first”", "").contains("first"), "{prompt}");
}

#[tokio::test]
async fn work_that_waits_waits_for_its_role_and_a_rush_member_takes_nothing_new() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    // backend-2, brought in for a rush by an older equipe: it finishes what it holds and takes nothing new.
    add(&handle, &mut events, 3, member(&repo, "backend")).await;
    Journal::for_squad(&home, "acme").unwrap().set_helpers(&[3]).unwrap();
    for (title, owner) in [("API", "backend"), ("Webhooks", "backend-2"), ("Exports", "backend")] {
        tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": title, "body": "-", "owner": owner })).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let snapshot = handle.snapshot("acme").await;
    assert_eq!(snapshot.sessions.iter().filter(|s| s.run.is_none()).count(), 3, "nobody is brought in, whatever waits");
    // backend runs its role's two tickets side by side; backend-2's waits for it.
    let working: Vec<_> = snapshot.tickets.iter().filter(|t| t.status == TicketStatus::InProgress).collect();
    assert_eq!(working.iter().map(|t| (t.title.as_str(), t.assignee.as_deref())).collect::<Vec<_>>(), [("API", Some("backend")), ("Exports", Some("backend"))], "{working:?}");
}

#[tokio::test]
async fn a_member_asks_the_person_before_doing_something_on_their_behalf() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    // Even in full access: this is the person's call, not the mode's.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Full) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;

    let ask = |action: &str| {
        let handle = handle.clone();
        let arguments = serde_json::json!({ "action": action, "why": "T-10 needs a project key" });
        tokio::spawn(async move { tool(&handle, "backend", "ask_person", arguments).await })
    };
    let waiting = ask("Sign up for PostHog with GitHub (EU region)");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!((approval.member.as_str(), approval.tool.as_str()), ("backend", "Confirm"));
    assert_eq!(approval.action, "Sign up for PostHog with GitHub (EU region)");
    assert_eq!(approval.reason.as_deref(), Some("T-10 needs a project key"));
    assert!(equipe_core::permissions::rule_for(&approval.tool, &approval.action).is_none(), "never an \"always\"");
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Allow, words: None, said: None });
    let answer = waiting.await.unwrap();
    assert!(!answer.is_error && answer.text.contains("yes"), "{}", answer.text);

    let waiting = ask("Start the Vercel Pro trial");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Deny, words: None, said: None });
    let answer = waiting.await.unwrap();
    assert!(answer.text.contains("no"), "{}", answer.text);
}

#[tokio::test]
async fn a_standing_allowance_lets_marked_test_writes_through_and_never_the_floor() {
    use equipe_core::protocol::autonomy::{Kind, Level};
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "qa")).await;
    let ask = |action: &str| {
        let handle = handle.clone();
        let arguments = serde_json::json!({
            "action": action,
            "why": "T-20 checks the seal register end to end",
            "kind": "production_data",
            "system": "ERP",
            "op": "create",
            "summary": { "changes": "One unsubmitted test record in the ERP", "who_sees": "Only ERP admins", "undo": "Deleted by qa within 7 days" },
            "standing": { "words": "Test records titled [test] in the ERP: create, and delete the ones you made within 7 days", "marker": "[test]", "ops": ["create", "delete"], "undo_days": 7 },
        });
        tokio::spawn(async move { tool(&handle, "qa", "ask_person", arguments).await })
    };
    // The first one asks, its plain words and the scope it offers on the card.
    let waiting = ask("Create one unsubmitted seal-register record titled '[test] link check — to be deleted' in the ERP");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    let card = approval.ask.clone().expect("the policy read it");
    assert_eq!(card.kind, Kind::ProductionData);
    assert_eq!(card.plain.as_ref().map(|p| p.who_sees.as_str()), Some("Only ERP admins"));
    assert_eq!(card.standing.as_ref().and_then(|s| s.marker.as_deref()), Some("[test]"));
    handle.send(Command::AllowKind { squad: "acme".into(), approval: approval.id, days: 7 });
    let answer = waiting.await.unwrap();
    assert!(answer.text.contains("yes"), "{}", answer.text);
    let changed = until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if !state.allowances.is_empty())).await;
    let Some(Event::AutonomyChanged { state, .. }) = changed.last() else { unreachable!() };
    assert_eq!(state.allowances[0].uses, 1, "the first request is its first use");

    // The next marked write goes ahead without a card, told in one line.
    let answer = ask("Create a second seal-register record titled '[test] link check 2' in the ERP").await.unwrap();
    assert!(!answer.is_error && answer.text.contains("go ahead"), "{}", answer.text);
    until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("[test] link check 2"))).await;

    // One that also sends outside is on the floor: asked, with nothing standing offered.
    let waiting = ask("Create a '[test] link check 3' record in the ERP and email the approvers about it");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(approval.ask.as_ref().map(|a| a.kind), Some(Kind::Outside));
    assert!(approval.ask.as_ref().is_some_and(|a| a.standing.is_none()));
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Deny, words: None, said: None });
    assert!(waiting.await.unwrap().text.contains("no"));

    // Revoked, the same kind asks again.
    handle.send(Command::RevokeAllowance { squad: "acme".into(), id: state.allowances[0].id });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.allowances.iter().all(|a| a.revoked_at.is_some()))).await;
    let waiting = ask("Create a seal-register record titled '[test] link check 4' in the ERP");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Allow, words: None, said: None });
    waiting.await.unwrap();

    // No command lowers the floor.
    handle.send(Command::SetAutonomy { squad: "acme".into(), kind: Kind::Money, level: Level::JustDo });
    handle.send(Command::SetAutonomy { squad: "acme".into(), kind: Kind::Design, level: Level::JustDo });
    let changed = until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.policy.design == Level::JustDo)).await;
    let Some(Event::AutonomyChanged { state, .. }) = changed.last() else { unreachable!() };
    assert_eq!(state.policy.level(Kind::Money), Level::Ask);
}

#[tokio::test]
async fn a_design_choice_is_taken_on_its_recommendation_told_and_can_be_changed() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "designer")).await;
    // At once: no window to wait out in a test.
    handle.send(Command::SetAutonomyWindow { squad: "acme".into(), minutes: 0 });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.policy.window_minutes == 0)).await;
    let choice = serde_json::json!({ "questions": [{ "question": "Which header layout?", "options": [
        { "label": "Centered", "description": "Quieter" },
        { "label": "Left-aligned", "description": "Scans faster", "recommended": true },
    ] }] });
    let answer = tool(&handle, "designer", "ask_decision", choice).await;
    assert!(!answer.is_error && answer.text.contains("Left-aligned"), "{}", answer.text);
    let changed = until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if !state.picks.is_empty())).await;
    let Some(Event::AutonomyChanged { state, .. }) = changed.last() else { unreachable!() };
    let pick = state.picks[0].clone();
    assert_eq!((pick.picked.as_str(), pick.why.as_str()), ("Left-aligned", "Scans faster"));
    until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("Left-aligned"))).await;

    // Changed: the same question is the person's again.
    handle.send(Command::ReopenAutoPick { squad: "acme".into(), set: pick.set });
    let asked = until(&mut events, |e| matches!(e, Event::QuestionsAsked { .. })).await;
    let Some(Event::QuestionsAsked { questions, .. }) = asked.last() else { unreachable!() };
    assert_eq!(questions.id, pick.set);
    handle.send(Command::AnswerQuestions { squad: "acme".into(), id: questions.id, answers: vec![equipe_core::protocol::decide::Answer::pick(0)], about: None });
    until(&mut events, |e| matches!(e, Event::QuestionsClosed { id, answers: Some(_), .. } if *id == pick.set)).await;

    // A question about the squad's own process is the member's to settle.
    let internal = serde_json::json!({ "questions": [{ "question": "Should the follow-up's title be in English?", "kind": "internal", "options": [{ "label": "Yes", "recommended": true }, { "label": "No" }] }] });
    let refused = tool(&handle, "designer", "ask_decision", internal).await;
    assert!(refused.is_error && refused.text.contains("yours to settle"), "{}", refused.text);
}

#[tokio::test]
async fn in_auto_a_member_on_a_ticket_is_fenced_in_and_asks_for_the_rest() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    // Once always allowed, vercel neither asks again nor finds its service fenced off.
    Journal::for_squad(&home, "acme").unwrap().allow("Bash(vercel:*)", "you").unwrap();
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let call = first_ticket_turn(&handle, &mut events, &recorded, "frontend").await;

    assert_eq!(arg(&call, "--permission-mode"), Some("acceptEdits"));
    let settings: serde_json::Value = serde_json::from_str(arg(&call, "--settings").unwrap()).unwrap();
    assert_eq!(settings["sandbox"]["enabled"], true, "the operating system fences its commands in");
    assert_eq!(settings["sandbox"]["autoAllowBashIfSandboxed"], true, "inside the fence, no questions");
    assert!(settings["sandbox"]["network"]["allowedDomains"].as_array().unwrap().iter().any(|d| d == "registry.npmjs.org"));
    assert!(settings["permissions"]["ask"].as_array().unwrap().iter().any(|r| r == "Bash(git push:*)"), "pushing asks");
    assert!(!settings["permissions"]["ask"].as_array().unwrap().iter().any(|r| r == "Bash(vercel:*)"), "always means always");
    assert!(settings["sandbox"]["network"]["allowedDomains"].as_array().unwrap().iter().any(|d| d == "*.vercel.com"));
    assert_eq!(arg(&call, "--permission-prompt-tool"), Some("mcp__equipe__approve"));
    assert!(call.iter().any(|a| a == "Bash(sudo:*)"), "the blocklist travels with every member turn");
    let unread = settings["sandbox"]["filesystem"]["denyRead"].as_array().unwrap();
    assert!(unread.iter().any(|p| p.as_str().unwrap().ends_with("/browser")), "the person's sign-ins: {unread:?}");
}

#[tokio::test]
async fn the_mode_decides_how_a_ticket_runs_and_a_member_can_differ_from_the_squad() {
    let repo = repo();
    // Its ticket's first turn works on until the person stops it: the run stays
    // open for what is said to it next (a turn that ended on its own without a
    // hand-in would be reminded, then handed to the PM).
    let (claude, recorded) = recording_claude(&format!("case \"$*\" in *\"You're on T-\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;

    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::ReadOnly) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { member: None, .. })).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    let run = run_in(&until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await, 2);
    let call = latest_call(&recorded, |p| p.contains("You're on T-1")).await;
    assert_eq!(arg(&call, "--permission-mode"), Some("dontAsk"), "plan reads, even on a ticket");
    assert_eq!(arg(&call, "--permission-prompt-tool"), None);

    handle.send(Command::SetMode { squad: "acme".into(), member: Some("frontend".into()), mode: Some(Mode::Ask) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { member: Some(_), .. })).await;
    handle.send(Command::Interrupt { session: run });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    // Said to its ticket's run, the next turn there runs in the member's mode.
    handle.send(Command::Submit { session: run, text: "go on".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    let call = calls(&recorded).into_iter().rev().find(|c| arg(c, "-p").is_some_and(|p| p.contains("go on"))).expect("its turn on what was said");
    assert_eq!(arg(&call, "--permission-mode"), Some("manual"), "ask me: every change is asked");
    assert_eq!(arg(&call, "--permission-prompt-tool"), Some("mcp__equipe__approve"));

    let snapshot = handle.snapshot("acme").await;
    assert_eq!(snapshot.mode, Mode::ReadOnly);
    assert_eq!(snapshot.sessions.iter().find(|s| s.session == 2).unwrap().mode, Some(Mode::Ask));
}

/// A member asks to run `command`; returns the waiting answer.
fn ask(handle: &Handle, command: &str) -> tokio::task::JoinHandle<ToolResult> {
    let handle = handle.clone();
    let arguments = serde_json::json!({
        "tool_name": "Bash",
        "input": { "command": command, "description": "Install dependencies" },
        "tool_use_id": "toolu_1",
    });
    tokio::spawn(async move {
        handle.tool(ToolCall { run: None, squad: "acme".into(), member: "frontend".into(), name: "approve".into(), arguments }).await
    })
}

#[tokio::test]
async fn a_request_for_permission_waits_for_the_person_and_always_becomes_a_rule() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    // Ask me: every command is put to the person.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Ask) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;

    let waiting = ask(&handle, "npm install react");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!((approval.member.as_str(), approval.ticket, approval.action.as_str()), ("frontend", Some(1), "npm install react"));
    assert_eq!(approval.reason.as_deref(), Some("Install dependencies"));
    assert_eq!(handle.snapshot("acme").await.approvals.len(), 1, "a screen attaching now sees it waiting");
    assert!(!waiting.is_finished(), "the member waits for the person");

    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Always, words: None, said: None });
    let answer = waiting.await.unwrap();
    let verdict: serde_json::Value = serde_json::from_str(&answer.text).unwrap();
    assert_eq!(verdict["behavior"], "allow");
    assert_eq!(verdict["updatedInput"]["command"], "npm install react");
    let seen = until(&mut events, |e| matches!(e, Event::ApprovalResolved { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::Notice { undo: None, text, .. } if text.starts_with("✓ You always allow Bash(npm install:*)"))));
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().allowed().unwrap(), ["Bash(npm install:*)"]);

    // The same kind of thing doesn't ask again; something else does.
    let again = ask(&handle, "npm install lodash").await.unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&again.text).unwrap()["behavior"], "allow");
    let other = ask(&handle, "curl https://example.com");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Deny, words: None, said: None });
    let no: serde_json::Value = serde_json::from_str(&other.await.unwrap().text).unwrap();
    assert_eq!((no["behavior"].as_str(), no["message"].as_str()), (Some("deny"), Some("The person declined.")));
    handle.shutdown().await;
}

#[tokio::test]
async fn an_always_allow_rule_is_listed_for_screens_and_taken_back_asks_again() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Ask) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    assert!(handle.snapshot("acme").await.allowed.is_empty());

    let waiting = ask(&handle, "npm install react");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Always, words: None, said: None });
    waiting.await.unwrap();
    let seen = until(&mut events, |e| matches!(e, Event::Allowed { .. })).await;
    assert!(matches!(seen.last(), Some(Event::Allowed { squad, rules }) if squad == "acme" && rules == &["Bash(npm install:*)"]), "{seen:#?}");
    assert_eq!(handle.snapshot("acme").await.allowed, ["Bash(npm install:*)"], "a screen attaching now lists it");

    // Another squad's word changes nothing here; a rule it never had, nothing at all.
    handle.send(Command::Disallow { squad: "other".into(), rule: "Bash(npm install:*)".into() });
    handle.send(Command::Disallow { squad: "acme".into(), rule: "Bash(npm install:*)".into() });
    let seen = until(&mut events, |e| matches!(e, Event::Allowed { .. })).await;
    assert!(matches!(seen.last(), Some(Event::Allowed { squad, rules }) if squad == "acme" && rules.is_empty()), "{seen:#?}");
    assert!(handle.snapshot("acme").await.allowed.is_empty());
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().allowed().unwrap(), Vec::<String>::new());

    // Taken back, the same kind of thing asks again.
    let _again = ask(&handle, "npm install lodash");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    assert!(matches!(asked.last(), Some(Event::ApprovalRequested { approval, .. }) if approval.action == "npm install lodash"));
    handle.shutdown().await;
}

#[tokio::test]
async fn in_auto_a_command_that_stays_in_the_sandbox_is_not_asked_about() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    // A heredoc Claude Code asks about anyway: inside the fence, equipe allows it.
    let inside = ask(&handle, "mkdir -p src && cat > src/a.ts <<'EOF'\nexport {}\nEOF").await.unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&inside.text).unwrap()["behavior"], "allow");
    // Pushing still asks.
    let _push = ask(&handle, "npm run build && git push origin main");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    assert!(matches!(asked.last(), Some(Event::ApprovalRequested { approval, .. }) if approval.action.contains("git push")));
    handle.shutdown().await;
}

#[tokio::test]
async fn blocked_commands_are_refused_without_asking() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let answer = ask(&handle, "npm test && sudo rm -rf /var").await.unwrap();
    let verdict: serde_json::Value = serde_json::from_str(&answer.text).unwrap();
    assert_eq!(verdict["behavior"], "deny");
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 2, .. })).await;
    assert!(matches!(seen.last(), Some(Event::Notice { text, .. }) if text.starts_with("✗ equipe blocked")));
    handle.shutdown().await;
}

#[tokio::test]
async fn stopping_a_member_withdraws_what_it_was_waiting_for() {
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    let waiting = ask(&handle, "npm publish");
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    // Stopping its ticket's run: what that run waited for goes.
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_ne!(approval.session, 2, "asked from the run, not the member's own conversation");
    handle.send(Command::Interrupt { session: approval.session });
    let resolved = until(&mut events, |e| matches!(e, Event::ApprovalResolved { .. })).await;
    assert!(matches!(resolved.last(), Some(Event::ApprovalResolved { decision: Decision::Deny, .. })));
    // Not allowed — but withdrawn, never the person's no: nobody may report a refusal they never gave.
    let answer: serde_json::Value = serde_json::from_str(&waiting.await.unwrap().text).unwrap();
    assert_eq!(answer["behavior"], "deny");
    let message = answer["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Withdrawn") && message.contains("did not say no"), "{message}");
    assert!(!resolved.iter().any(|e| matches!(e, Event::Notice { text, .. } if text.contains("declined") || text.contains("Declined"))), "{resolved:#?}");
    assert!(handle.snapshot("acme").await.approvals.is_empty());
    handle.shutdown().await;
}

/// Write an executable script without this process ever holding it open for
/// writing: on Linux, a test thread forking at that moment would carry the
/// open file into its child, and running the script would fail with "Text
/// file busy". The script is written beside it and copied in by `cp`.
fn write_script(path: &std::path::Path, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let draft = path.with_extension("draft");
    std::fs::write(&draft, script).unwrap();
    let copied = std::process::Command::new("cp").arg(&draft).arg(path).status().unwrap();
    assert!(copied.success());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

// ── the squad home ──

/// The settings a recorded turn passed to Claude Code.
fn settings_of(call: &[String]) -> serde_json::Value {
    serde_json::from_str(arg(call, "--settings").unwrap()).unwrap()
}

#[tokio::test]
async fn at_its_desk_a_member_writes_the_squads_home_each_change_saved_and_taken_back() {
    let (claude, recorded) = recording_claude(&format!("mkdir -p notes && printf '5월 31일\\n' > notes/tax-deadline.md\n{}", answering("saved")));
    let (site, app) = (named("site"), named("app"));
    let home = squad_home(&[&site, &app]);
    let folder = squads_home(&home);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    // The person edits in Finder before the turn: that is theirs, kept apart.
    std::fs::write(folder.join("notes/mine.md"), "mine\n").unwrap();
    handle.send(Command::Submit { session: 1, text: "세금 마감일 메모해줘".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.starts_with("✎"))).await;
    let undo = seen.iter().find_map(|e| match e {
        Event::Notice { undo, session: 1, text } if text == "✎ pm saved notes/tax-deadline.md in the squad's folder · /home undo takes it back" => undo.clone(),
        _ => None,
    });
    let Some(undo) = undo else { panic!("the line names the change it tells of: {seen:#?}") };

    let call = &calls(&recorded)[0];
    assert_eq!(arg(call, "--permission-mode"), Some("acceptEdits"), "in auto it writes its home on its own");
    let changes = squad_home::changes(&folder, 10).unwrap();
    let saved: Vec<(&str, &str, String)> = changes.iter().map(|c| (c.by.as_str(), c.why.as_str(), c.what())).collect();
    assert_eq!(
        saved,
        [
            ("pm", "세금 마감일 메모해줘", "saved notes/tax-deadline.md".to_owned()),
            (squad_home::PERSON, "changed in the squad's folder", "saved notes/mine.md".to_owned()),
        ]
    );

    assert_eq!(undo, changes[0].id);

    // The person takes it back from the line — a phone's button; their own note stays.
    handle.send(Command::UndoHomeChange { squad: "acme".into(), session: 1, change: undo.clone() });
    let seen = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.starts_with("Taken back"))).await;
    let Some(Event::Notice { undo: Some(again), text, .. }) = seen.last() else { panic!("{seen:#?}") };
    assert_eq!(text, "Taken back: saved notes/tax-deadline.md · you can take this back too");
    assert!(!folder.join("notes/tax-deadline.md").exists() && folder.join("notes/mine.md").exists());
    // The taking back is the person's own change, and can be taken back too.
    assert_eq!(&squad_home::changes(&folder, 1).unwrap()[0].id, again);
    handle.send(Command::UndoHomeChange { squad: "acme".into(), session: 1, change: again.clone() });
    until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.starts_with("Taken back"))).await;
    assert!(folder.join("notes/tax-deadline.md").exists());
    // Never a revision equipe didn't tell of, nor another squad's.
    handle.send(Command::UndoHomeChange { squad: "acme".into(), session: 1, change: "HEAD~1".into() });
    let seen = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(seen.last(), Some(Event::Error { message, .. }) if message.starts_with("The change couldn't be taken back")), "{seen:#?}");
    handle.send(Command::UndoHomeChange { squad: "beta".into(), session: 1, change: undo });
    assert!(folder.join("notes/tax-deadline.md").exists());
}

fn squads_home(home: &Path) -> PathBuf {
    squad_home::path(home, "acme")
}

#[tokio::test]
async fn at_its_desk_the_projects_are_only_read_and_other_squads_folders_not_at_all() {
    let seen = scratch("member-env");
    let (claude, recorded) = recording_claude(&format!("printf '%s' \"$EQUIPE_MEMBER\" > '{}/member'\nprintf '%s' \"$EQUIPE_MEMBER_ENGINE\" > '{0}/engine'\nprintf '%s' \"$EQUIPE_DESIGN_REVIEWER\" > '{0}/reviewer'\n{}", seen.display(), answering("ok")));
    let (site, app) = (named("site"), named("app"));
    let home = squad_home(&[&site, &app]);
    squads::create(&home, "beta", &named("beta-app")).unwrap();
    let beta = squad_home::path(&home, "beta");
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    handle.send(Command::Submit { session: 2, text: "look around".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;

    let call = &calls(&recorded)[0];
    let added: Vec<&str> = call.windows(2).filter(|w| w[0] == "--add-dir").map(|w| w[1].as_str()).collect();
    assert_eq!(added, [site.to_str().unwrap(), app.to_str().unwrap()], "every project, read from the home");
    let settings = settings_of(call);
    let deny: Vec<&str> = settings["permissions"]["deny"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
    assert!(deny.contains(&format!("Read(/{}/**)", beta.display()).as_str()), "{deny:?}");
    assert!(!deny.iter().any(|r| r.contains("/acme/home")), "its own home is its to write");
    // equipe's guard keeps the projects read only — the file tools out, a command's
    // writes too — rather than Claude Code's rule for them, which took `cp`'s source
    // for a write: copying out of a project is reading it.
    let guard = &settings["hooks"]["PreToolUse"][0];
    assert_eq!(guard["matcher"], equipe_core::guard::MATCHER);
    let command = guard["hooks"][0]["command"].as_str().unwrap();
    assert!(command.starts_with("/opt/equipe hook --work "), "{command}");
    // And, before each `Read`, the one that keeps a picture it already viewed out of its context a second time.
    let images = &settings["hooks"]["PreToolUse"][1];
    assert_eq!(images["matcher"], equipe_core::image_repeat::MATCHER);
    let images_command = images["hooks"][0]["command"].as_str().unwrap();
    assert!(images_command.starts_with("/opt/equipe hook --images ") && images_command.ends_with("/tmp/acme/frontend"), "{images_command}");
    for project in [&site, &app] {
        assert!(command.contains(&format!("--read-only {}", project.display())) || command.contains(&format!("--read-only '{}'", project.display())), "{command}");
        assert!(!deny.iter().any(|r| r.contains(project.to_str().unwrap())), "{deny:?}");
    }
    // `equipe browser` is refused by the engine's own rules too, by name and by path.
    let refused: Vec<&str> = call.iter().skip_while(|a| *a != "--disallowedTools").skip(1).take_while(|a| !a.starts_with("--")).map(String::as_str).collect();
    assert!(refused.contains(&"Bash(equipe browser:*)") && refused.contains(&"Bash(/opt/equipe browser:*)"), "{refused:?}");
    assert!(!refused.contains(&"mcp__equipe-platform__google_setup"), "the building member runs Google's setup: {refused:?}");
    // Its commands know they are a member's, and its charter needn't say what the guard refuses.
    assert_eq!(std::fs::read_to_string(seen.join("member")).unwrap(), "frontend");
    assert_eq!(std::fs::read_to_string(seen.join("engine")).unwrap(), "claude", "and the engine they run on, outside its sandbox too");
    // And who reviews its design work this turn: with no Codex here, a fresh Claude, and why.
    let reviewer: equipe_core::protocol::engines::Reviewed = serde_json::from_str(&std::fs::read_to_string(seen.join("reviewer")).unwrap()).unwrap();
    assert_eq!(reviewer, equipe_core::protocol::engines::Reviewed { engine: Engine::Claude, member: Some(Engine::Claude), why: equipe_core::protocol::engines::ReviewWhy::NotInstalled });
    assert!(!arg(call, "--append-system-prompt").unwrap().contains("Never sleep"));
    assert_eq!(settings["sandbox"]["filesystem"]["denyWrite"], serde_json::json!([site, app]));
    assert!(settings["sandbox"]["filesystem"]["denyRead"].as_array().unwrap().contains(&serde_json::json!(beta)));

    // Asked through equipe, the same: refused in any mode, never put to the person.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Full) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;
    let approve = |tool_name: &str, input: serde_json::Value| {
        tool(&handle, "frontend", "approve", serde_json::json!({ "tool_name": tool_name, "input": input, "tool_use_id": "t" }))
    };
    let edit = approve("Edit", serde_json::json!({ "file_path": site.join("README.md") })).await;
    let edit: serde_json::Value = serde_json::from_str(&edit.text).unwrap();
    assert_eq!(edit["behavior"], "deny");
    assert!(edit["message"].as_str().unwrap().contains("only read"), "{edit}");
    let shell = approve("Bash", serde_json::json!({ "command": format!("echo x > {}/a.txt", app.display()) })).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&shell.text).unwrap()["behavior"], "deny");
    let peek = approve("Read", serde_json::json!({ "file_path": beta.join("README.md") })).await;
    let peek: serde_json::Value = serde_json::from_str(&peek.text).unwrap();
    assert_eq!(peek["behavior"], "deny");
    assert!(peek["message"].as_str().unwrap().contains("private"), "{peek}");
    assert!(handle.snapshot("acme").await.approvals.is_empty(), "nothing was put to the person");

    // The PM never runs Google's setup itself: the canary's PM did, for an app not built yet (2026-11-28).
    handle.send(Command::Submit { session: 1, text: "Add Google sign-in".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let pm = calls(&recorded).pop().unwrap();
    let refused: Vec<&str> = pm.iter().skip_while(|a| *a != "--disallowedTools").skip(1).take_while(|a| !a.starts_with("--")).map(String::as_str).collect();
    assert!(refused.contains(&"mcp__equipe-platform__google_setup"), "{refused:?}");
}

#[tokio::test]
async fn a_squad_from_before_homes_gets_one_and_its_desks_move_there_afresh() {
    let (claude, recorded) = recording_claude(&answering("ok"));
    let site = named("site");
    let home = squad_home(&[&site]);
    let folder = squads_home(&home);
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&site, "pm")).await;
        handle.send(Command::Submit { session: 1, text: "hello".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
        handle.shutdown().await;
    }
    // As it was before squad homes: no home, and a desk opened in the project.
    // The desk turn's save runs off the loop: done first, or it writes while the folder goes.
    squad_home::saves_done(&folder);
    std::fs::remove_dir_all(&folder).unwrap();
    Journal::for_squad(&home, "acme").unwrap().set_cwd(1, &site).unwrap();

    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    assert!(folder.join(".git").is_dir() && folder.join("notes").is_dir(), "made on start");
    assert_eq!(handle.snapshot("acme").await.sessions[0].project, folder);
    handle.send(Command::Submit { session: 1, text: "again".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let call = calls(&recorded).pop().unwrap();
    assert_eq!(arg(&call, "--resume"), None, "a conversation begun in the project can't go on in the home");
    assert!(arg(&call, "-p").unwrap().contains("fresh conversation"));
}

// ── tickets that aren't code ──

#[tokio::test]
async fn a_visual_hand_in_shows_the_images_its_branch_made_and_they_follow_it_into_the_folder() {
    let site = named("site");
    // Its turn draws the mark, then works on a while: the hand-in comes meanwhile.
    let turn = format!("case \"$*\" in *\"You're on T-\"*) mkdir -p brand; echo 'pretend png' > brand/logo-a.png; sleep 3;; esac\n{}", answering("working on it"));
    let (claude, _recorded) = recording_claude(&turn);
    let home = squad_home(&[&site]);
    let folder = squads_home(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    // The PM's or the person's acceptance is what these look at: members don't land their own here.
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Logo", "body": "Two marks.", "owner": "designer", "kind": "task" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    for _ in 0..100 {
        if ws.path.join("brand/logo-a.png").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A picture that isn't there: said, to fix; nothing handed in.
    let missing = tool(&handle, "designer", "submit_for_review", serde_json::json!({ "summary": "Done.", "images": ["brand/nope.png"] })).await;
    assert!(missing.is_error && missing.text.contains("brand/nope.png"), "{missing:?}");
    tool(&handle, "designer", "submit_for_review", serde_json::json!({ "summary": "Two marks.", "images": "brand/logo-a.png" })).await;
    let review = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    let ticket = ticket_changed(&review).pop().unwrap();
    let worktree = ticket.worktree.clone().unwrap().canonicalize().unwrap();
    assert_eq!(ticket.images, [worktree.join("brand/logo-a.png").to_string_lossy().into_owned()], "named, and changed on its branch: once");

    // Accepted: the worktree goes, and its pictures are shown from the folder.
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    let done = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Done)).await;
    let ticket = ticket_changed(&done).pop().unwrap();
    assert_eq!(ticket.images, [folder.canonicalize().unwrap().join("brand/logo-a.png").to_string_lossy().into_owned()]);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_designer_hands_a_screen_in_only_once_it_was_checked_and_seen_fresh() {
    let site = named("site");
    // Its edit-time check wrote down a mockup it edited and didn't check since.
    let pending = r#"{"edited":[{"path":"design/mockups/home.html","at":1,"created":true}],"checked":[]}"#;
    let (claude, _recorded) = recording_claude(&writing_turn("design/checks/pending.json", pending));
    let home = squad_home(&[&site]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Home", "body": "A first screen.", "owner": "designer", "kind": "task" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    let ledger = ws.path.join("design/checks/pending.json");
    for _ in 0..100 {
        if ledger.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A screen changed: first, what changed and why it is better — and what stayed.
    let unsaid = tool(&handle, "designer", "submit_for_review", serde_json::json!({ "summary": "Home done." })).await;
    assert!(unsaid.is_error && unsaid.text.contains("changes a screen") && unsaid.text.contains("`changes`") && unsaid.text.contains("`unchanged`"), "{unsaid:?}");
    let refused = tool(&handle, "designer", "submit_for_review", home_done()).await;
    assert!(refused.is_error && refused.text.contains("design/mockups/home.html was edited and not checked") && refused.text.contains("equipe design second-look"), "{refused:?}");

    // Checked and seen: nothing is left in its ledger, and it hands in.
    std::fs::remove_file(&ledger).unwrap();
    let handed = tool(&handle, "designer", "submit_for_review", home_done()).await;
    assert!(!handed.is_error, "{handed:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_designers_screen_change_is_handed_in_with_what_changed_why_it_is_better_and_what_stayed() {
    let site = named("site");
    let turn = format!("case \"$*\" in *\"You're on T-\"*) mkdir -p shots; echo 'pretend png' > shots/home.png; sleep 3;; esac\n{}", answering("working on it"));
    let (claude, _recorded) = recording_claude(&turn);
    let home = squad_home(&[&site]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Home polish", "body": "Polish the home screen.", "owner": "designer", "kind": "task" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    exists(&ws.path.join("shots/home.png")).await;

    // It says it changes a screen: without its change note, refused with what to add.
    let bare = tool(&handle, "designer", "submit_for_review", serde_json::json!({ "summary": "Home done.", "images": "shots/home.png", "changes_screens": true })).await;
    assert!(bare.is_error && bare.text.contains("`changes`") && bare.text.contains("`unchanged`") && bare.text.contains("features, content and data"), "{bare:?}");
    let no_why = tool(&handle, "designer", "submit_for_review", serde_json::json!({ "summary": "Home done.", "changes_screens": true, "changes": [{ "area": "layout", "after": "two columns" }], "unchanged": "copy" })).await;
    assert!(no_why.is_error && no_why.text.contains("`why`"), "{no_why:?}");
    // With it: handed in, the note under its summary for the person.
    let mut noted = home_done();
    noted["images"] = serde_json::json!("shots/home.png");
    noted["changes_screens"] = serde_json::json!(true);
    let handed = tool(&handle, "designer", "submit_for_review", noted).await;
    assert!(!handed.is_error, "{handed:?}");
    let review = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    let note = ticket_changed(&review).pop().and_then(|t| t.note).unwrap_or_default();
    assert!(note.starts_with("Home done."), "{note}");
    assert!(note.contains("What changed and why it is better:\n- layout: one long column \u{2192} hero over two columns \u{2014} the references keep the primary action in the first screenful"), "{note}");
    assert!(note.contains("- Not changed: features, content and copy"), "{note}");
    handle.shutdown().await;
}

/// A designer's hand-in of the home screen, with its change note.
fn home_done() -> serde_json::Value {
    serde_json::json!({
        "summary": "Home done.",
        "changes": [{ "area": "layout", "before": "one long column", "after": "hero over two columns", "why": "the references keep the primary action in the first screenful" }],
        "unchanged": "features, content and copy",
    })
}

#[tokio::test]
async fn the_same_refusal_twice_hands_the_work_in_with_the_gap_marked_and_the_pm_told() {
    let site = named("site");
    let pending = r#"{"edited":[{"path":"design/mockups/home.html","at":1,"created":true}],"checked":[]}"#;
    let (claude, _recorded) = recording_claude(&writing_turn("design/checks/pending.json", pending));
    let home = squad_home(&[&site]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Home", "body": "A first screen.", "owner": "designer", "kind": "task" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    let ledger = ws.path.join("design/checks/pending.json");
    for _ in 0..100 {
        if ledger.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let first = tool(&handle, "designer", "submit_for_review", home_done()).await;
    assert!(first.is_error && first.text.contains("design/mockups/home.html was edited and not checked") && first.text.contains("again the same way"), "it says what a second time does: {first:?}");
    // Nothing changed: the second refusal would be the first's again. It
    // goes in, with what wasn't cleared marked for the person, and the PM hears.
    let second = tool(&handle, "designer", "submit_for_review", home_done()).await;
    assert!(!second.is_error && second.text.contains("Handed in T-1") && second.text.contains("marked"), "{second:?}");
    let told = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("T-1") && text.contains("not cleared"))).await;
    assert!(!told.is_empty());
    handle.shutdown().await;
}

#[tokio::test]
async fn after_three_looks_in_a_row_asking_for_fixes_the_hand_in_goes_with_them_for_the_person() {
    let site = named("site");
    let pending = r#"{"edited":[],"checked":["home"]}"#;
    let record = r#"{"screen":"home","at":1,"files":[],"rendered":true,"new":false,"verdict":{"pass":false,"fixes":[{"where":"hero","what":"the headline wraps at 360"}],"at":5},"fixes_in_a_row":3}"#;
    let turn = format!(
        "case \"$*\" in *\"You're on T-\"*) sleep 1; mkdir -p design/checks; echo '{pending}' > design/checks/pending.json; echo '{record}' > design/checks/home.json;; esac\n{}",
        answering("working on it")
    );
    let (claude, _recorded) = recording_claude(&turn);
    let home = squad_home(&[&site]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Home", "body": "A first screen.", "owner": "designer", "kind": "task" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    let kept = ws.path.join("design/checks/home.json");
    for _ in 0..100 {
        if kept.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Not refused first: the looks already went round three times.
    let handed = tool(&handle, "designer", "submit_for_review", home_done()).await;
    assert!(!handed.is_error && handed.text.contains("Handed in T-1") && handed.text.contains("marked"), "{handed:?}");
    let told = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("T-1") && text.contains("not cleared"))).await;
    assert!(!told.is_empty());
    handle.shutdown().await;
}

/// A ticket's turn that writes `file` (relative to its worktree) with `text`.
fn writing_turn(file: &str, text: &str) -> String {
    format!(
        "case \"$*\" in *\"You're on T-\"*) sleep 1; mkdir -p \"$(dirname '{file}')\"; echo '{text}' > '{file}';; esac\n{}",
        answering("working on it")
    )
}

#[tokio::test]
async fn a_task_with_no_project_runs_in_the_squads_folder_and_goes_in_when_accepted() {
    let (site, app) = (named("site"), named("app"));
    let (claude, recorded) = recording_claude(&writing_turn("outputs/T-1 research/report.md", "three competitors"));
    let home = squad_home(&[&site, &app]);
    let folder = squads_home(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    // A role that doesn't edit code writes in its worktree of the squad's folder all the same.
    add(&handle, &mut events, 2, member(&site, "data")).await;
    // The PM's or the person's acceptance is what these look at: members don't land their own here.
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });

    // Two projects, none named: a task, and it is handed out.
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({
        "title": "Competitor research", "body": "Who else does this?", "owner": "data",
    }))
    .await;
    assert_eq!(made.text, "Created T-1 (task).");
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { of: Some(2), workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    assert!(ws.path.starts_with(home.join("worktrees/acme.home")), "{}", ws.path.display());
    assert!(ws.branch.starts_with("equipe/data-t1-"), "{}", ws.branch);

    let call = latest_call(&recorded, |p| p.contains("Kind: task")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("Kind: task") && prompt.contains("outputs/T-1"), "{prompt}");
    assert_eq!(arg(&call, "--permission-mode"), Some("acceptEdits"));
    let read: Vec<&str> = call.windows(2).filter(|w| w[0] == "--add-dir").map(|w| w[1].as_str()).collect();
    for project in [&site, &app] {
        assert!(read.contains(&project.to_str().unwrap()), "every project is read: {read:?}");
    }

    // Handed in: the review shows the summary and the files it leaves.
    tool(&handle, "data", "submit_for_review", serde_json::json!({ "summary": "Three found." })).await;
    let review =
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    let ticket = ticket_changed(&review).pop().unwrap();
    assert_eq!(ticket.note.as_deref(), Some("Three found.\n\nIn the squad's folder:\n- outputs/T-1 research/report.md\n\nIts files cite no source — check before relying on them."));
    assert!(!folder.join("outputs/T-1 research/report.md").exists(), "not in the folder before it is accepted");

    // Accepted: in the squad home's main at once — no merge question, no branch left.
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    let done =
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Done)).await;
    let ticket = ticket_changed(&done).pop().unwrap();
    assert_eq!((ticket.branch.as_deref(), ticket.merged, ticket.not_on_main()), (None, None, false));
    assert_eq!(std::fs::read_to_string(folder.join("outputs/T-1 research/report.md")).unwrap().trim(), "three competitors");
    assert_eq!(git(&folder, &["status", "--porcelain"]), "", "saved in the folder");
    assert!(!ws.path.exists());
    assert_eq!(git(&folder, &["branch", "--list", "equipe/*"]), "");
    let changes = squad_home::changes(&folder, 1).unwrap();
    assert_eq!(changes[0].by, "data");
    let notices = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(
        matches!(notices.last(), Some(Event::Notice { text, .. }) if text.contains("its work is in the squad's folder")),
        "{notices:#?}"
    );

    // Merging is not a thing for it.
    handle.send(Command::Merge { squad: "acme".into(), ticket: 1, push: false });
    let refused = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(refused.last(), Some(Event::Error { message, .. }) if message.contains("went into the squad's folder")), "{refused:#?}");
}

#[tokio::test]
async fn the_daemon_answers_while_a_task_accepted_at_its_turns_end_waits_to_land_in_the_squads_folder() {
    let (site, app) = (named("site"), named("app"));
    // Its member is still at it when the person accepts: the turn is stopped and the work lands.
    let turn = format!(
        "case \"$*\" in *\"You're on T-\"*) mkdir -p outputs; echo 'found it' > outputs/report.md; sleep 30;; esac\n{}",
        answering("working on it")
    );
    let claude = fake_claude(true, &turn);
    let home = squad_home(&[&site, &app]);
    let folder = squads_home(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "data")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Research", "body": "Who else does this?", "owner": "data" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    for _ in 0..200 {
        if ws.path.join("outputs/report.md").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Another landing holds the squad's folder — as one did in production, for minutes.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (taken, holding) = std::sync::mpsc::channel::<()>();
    let held_folder = folder.clone();
    let holder = std::thread::spawn(move || {
        equipe_core::worktree::one_landing_at_a_time(&held_folder, || {
            let _ = taken.send(());
            let _ = held.recv();
        });
    });
    holding.recv().unwrap();
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });

    // The loop answers all the while: a look at the board comes back at once,
    // and the work waits its turn rather than holding everyone up.
    for _ in 0..3 {
        let board = tokio::time::timeout(Duration::from_secs(5), tool(&handle, "pm", "board", serde_json::json!({}))).await;
        let board = board.expect("the daemon answers while a landing in the squad's folder waits");
        assert!(board.text.contains("T-1"), "{}", board.text);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(!folder.join("outputs/report.md").exists(), "not in before the other landing is through");

    // The other landing through: in the folder, done, its worktree gone.
    release.send(()).unwrap();
    holder.join().unwrap();
    let done = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Done)).await;
    let ticket = ticket_changed(&done).pop().unwrap();
    assert_eq!((ticket.branch.as_deref(), ticket.worktree.as_deref()), (None, None));
    assert_eq!(std::fs::read_to_string(folder.join("outputs/report.md")).unwrap().trim(), "found it");
    assert!(!ws.path.exists());
    handle.shutdown().await;
}

#[tokio::test]
async fn a_task_whose_folder_changed_under_it_goes_back_to_its_member_instead_of_closing() {
    let (site, app) = (named("site"), named("app"));
    let claude = fake_claude(true, &writing_turn("notes/plan.md", "the squads plan"));
    let home = squad_home(&[&site, &app]);
    let folder = squads_home(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Plan", "kind": "task", "owner": "pm" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    tool(&handle, "pm", "submit_for_review", serde_json::json!({ "summary": "Planned." })).await;
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;

    // Meanwhile the person wrote the same note themselves.
    std::fs::write(folder.join("notes/plan.md"), "my plan\n").unwrap();
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    let back = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    assert!(
        matches!(back.last(), Some(Event::WorkStarted { workspace: Some(again), .. }) if again.path == ws.path),
        "same worktree: {back:#?}"
    );
    let tickets = ticket_changed(&back);
    assert!(tickets.iter().all(|t| t.status != TicketStatus::Done), "{tickets:#?}");
    assert!(tickets.iter().any(|t| t.note.as_deref().is_some_and(|n| n.contains("the squad's folder changed"))), "{tickets:#?}");
    // Nothing of the task went in; the person's note is kept, as theirs.
    assert_eq!(std::fs::read_to_string(folder.join("notes/plan.md")).unwrap(), "my plan\n");
    assert_eq!(squad_home::changes(&folder, 1).unwrap()[0].by, squad_home::PERSON);
}

#[tokio::test]
async fn a_code_ticket_still_needs_its_project_when_the_squad_has_several() {
    let (site, app) = (repo(), repo());
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&site, &app]), false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "backend")).await;
    let app_name = app.file_name().unwrap().to_str().unwrap();
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "API", "kind": "code", "project": app_name, "owner": "backend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), project, .. }) = started.last() else { panic!("{started:#?}") };
    assert_eq!(project, &app);
    assert!(ws.path.parent().unwrap().ends_with(Path::new("worktrees").join(app_name)), "{}", ws.path.display());
}

// ── the squad's memory ──

#[tokio::test]
async fn what_one_member_learns_the_next_one_knows_and_the_person_has_the_last_word() {
    let (claude, recorded) = recording_claude(&answering("noted"));
    let site = named("site");
    let home = squad_home(&[&site]);
    let folder = squads_home(&home);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;

    // The person tells pm in conversation; pm keeps it for the squad, as its engine would through equipe's tool.
    handle.send(Command::Submit { session: 1, text: "나는 매년 5월에 종합소득세를 직접 신고해".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let fact = serde_json::json!({
        "name": "tax-filing",
        "description": "사람은 매년 5월에 종합소득세를 직접 신고한다",
        "kind": "deadline",
    });
    let saved = tool(&handle, "pm", "remember", fact).await;
    assert!(!saved.is_error, "{}", saved.text);
    let seen = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.starts_with("✎"))).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::Notice { undo: Some(_), session: 1, text }
            if text == "✎ pm remembered for the squad: 사람은 매년 5월에 종합소득세를 직접 신고한다 · /memory shows what the squad knows")),
        "{seen:#?}"
    );
    let latest = squad_home::changes(&folder, 1).unwrap().remove(0);
    assert_eq!((latest.by.as_str(), latest.what()), ("pm", "saved memory/tax-filing.md".to_owned()));

    // backend joins later, in a session of its own, and knows it from its first turn.
    add(&handle, &mut events, 2, member(&site, "backend")).await;
    handle.send(Command::Submit { session: 2, text: "5월에 할 일 있어?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let charter = arg(&calls(&recorded).pop().unwrap(), "--append-system-prompt").unwrap().to_owned();
    assert!(charter.contains("- [tax-filing](tax-filing.md) (deadline, "), "{charter}");
    assert!(charter.contains("사람은 매년 5월에 종합소득세를 직접 신고한다"), "{charter}");
    assert!(charter.contains(&format!("The squad's memory is {}/memory", folder.display())), "{charter}");

    // The person fixes it in Finder: the next turn has their words, and their change is saved as theirs.
    // (After the last desk turn's own save, made off the loop.)
    let settled = folder.clone();
    tokio::task::spawn_blocking(move || squad_home::saves_done(&settled)).await.unwrap();
    let file = folder.join("memory/tax-filing.md");
    let fixed = std::fs::read_to_string(&file).unwrap().replace("직접 신고한다", "세무사에게 맡긴다");
    std::fs::write(&file, fixed).unwrap();
    handle.send(Command::Submit { session: 2, text: "다시 확인해줘".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let charter = arg(&calls(&recorded).pop().unwrap(), "--append-system-prompt").unwrap().to_owned();
    assert!(charter.contains("사람은 매년 5월에 종합소득세를 세무사에게 맡긴다") && !charter.contains("직접 신고한다"), "{charter}");
    let latest = squad_home::changes(&folder, 1).unwrap().remove(0);
    assert_eq!((latest.by.as_str(), latest.what()), (squad_home::PERSON, "updated memory/tax-filing.md".to_owned()));
    // A member doesn't write over what the person wrote without their yes.
    let overwrite = serde_json::json!({ "name": "tax-filing", "description": "직접 신고한다", "kind": "deadline" });
    assert!(tool(&handle, "backend", "remember", overwrite).await.text.contains("what they wrote wins"));

    // The person deletes it: gone from the next turn, and from the index.
    std::fs::remove_file(&file).unwrap();
    handle.send(Command::Submit { session: 2, text: "또?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let charter = arg(&calls(&recorded).pop().unwrap(), "--append-system-prompt").unwrap().to_owned();
    assert!(!charter.contains("tax-filing") && charter.contains("The squad remembers nothing yet."), "{charter}");
    assert!(!std::fs::read_to_string(folder.join("memory/INDEX.md")).unwrap().contains("tax-filing"));
}

#[tokio::test]
async fn a_secret_value_is_refused_and_another_squad_never_sees_the_memory() {
    let (claude, recorded) = recording_claude(&answering("ok"));
    let site = named("site");
    let home = squad_home(&[&site]);
    squads::create(&home, "beta", &named("beta-app")).unwrap();
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    let secret = serde_json::json!({ "name": "id", "description": "주민번호 900101-1234567", "kind": "person" });
    let refused = tool(&handle, "pm", "remember", secret).await;
    assert!(refused.is_error && refused.text.contains("resident registration number"), "{}", refused.text);
    let fact = serde_json::json!({ "name": "id-copy", "description": "신분증 사본은 outputs/T-3 신분증/id.pdf", "kind": "person" });
    assert!(!tool(&handle, "pm", "remember", fact).await.is_error);

    // beta's member gets beta's memory — empty — and acme's home is denied it.
    let beta = SessionSpec { squad: Some("beta".into()), ..member(&site, "pm") };
    add(&handle, &mut events, 2, beta).await;
    handle.send(Command::Submit { session: 2, text: "hi".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let call = calls(&recorded).pop().unwrap();
    let charter = arg(&call, "--append-system-prompt").unwrap();
    assert!(!charter.contains("id-copy") && charter.contains("remembers nothing yet"), "{charter}");
    let deny = settings_of(&call)["permissions"]["deny"].to_string();
    assert!(deny.contains(&format!("Read(/{}/**)", squads_home(&home).display())), "{deny}");
}

#[tokio::test]
async fn a_send_from_a_messaging_app_waits_for_the_persons_yes_every_time() {
    use equipe_core::desktop_gate::{App, Check, Element, Scene};
    let repo = repo();
    let home = squad_home(&[&repo]);
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    // Even in full access.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Full) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;

    let teams = Scene {
        app: App { name: "Microsoft Teams".into(), bundle_id: Some("com.microsoft.teams2".into()) },
        window: Some("Chat | Kim Minji".into()),
        target: None,
        focused: Some(Element { role: "AXTextArea".into(), value: Some("내일 회의 3시로 옮겨요".into()), ..Default::default() }),
    };
    let check = |tool: &str, input: serde_json::Value, scene: &Scene| Check {
        squad: "acme".into(),
        member: "backend".into(),
        tool: tool.into(),
        input,
        scene: scene.clone(),
        screen: Some(b"\x89PNG fake".to_vec()),
    };

    // Writing the draft goes ahead.
    let typed = handle.desktop_gate(check("mcp__desktop__type_text", serde_json::json!({ "text": "내일 회의 3시로 옮겨요" }), &teams)).await;
    assert!(!typed.is_error, "{}", typed.text);
    // Return without saying what it sends is turned back, unasked.
    let unsaid = handle.desktop_gate(check("mcp__desktop__key", serde_json::json!({ "keys": "return" }), &teams)).await;
    assert!(unsaid.is_error && unsaid.text.contains("`why`"), "{}", unsaid.text);

    let send = || {
        let handle = handle.clone();
        let check = check("mcp__desktop__key", serde_json::json!({ "keys": "return", "why": "Kim Minji에게 회의 시간 변경 답장" }), &teams);
        tokio::spawn(async move { handle.desktop_gate(check).await })
    };
    // "Always" is only ever once: the next send asks again.
    for decision in [Decision::Always, Decision::Allow] {
        let waiting = send();
        let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
        let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
        assert_eq!((approval.member.as_str(), approval.tool.as_str()), ("backend", "Send"));
        assert_eq!(approval.action, "press return in Microsoft Teams · Chat | Kim Minji\n내일 회의 3시로 옮겨요");
        assert_eq!(approval.reason.as_deref(), Some("Kim Minji에게 회의 시간 변경 답장"));
        let preview = approval.preview.clone().expect("the screen, to open");
        assert_eq!(std::fs::read(&preview).unwrap(), b"\x89PNG fake");
        assert!(equipe_core::permissions::rule_for(&approval.tool, &approval.action).is_none(), "never an \"always\"");
        handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision, words: None, said: None });
        let answer = waiting.await.unwrap();
        assert!(!answer.is_error, "{}", answer.text);
        assert!(!Path::new(&preview).exists(), "the screenshot is gone once answered");
    }
    assert!(Journal::for_squad(&home, "acme").unwrap().allowed().unwrap().is_empty(), "no rule kept");

    // A no: the input never runs, and the member hears why.
    let waiting = send();
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: Decision::Deny, words: None, said: None });
    let answer = waiting.await.unwrap();
    assert!(answer.is_error && answer.text.contains("Not sent"), "{}", answer.text);

    // TextEdit isn't a messaging app: Return goes ahead.
    let textedit = Scene { app: App { name: "TextEdit".into(), bundle_id: Some("com.apple.TextEdit".into()) }, ..Default::default() };
    assert!(!handle.desktop_gate(check("key", serde_json::json!({ "keys": "return" }), &textedit)).await.is_error);
    // A password field takes nothing, anywhere, in any mode.
    let login = Scene { focused: Some(Element { role: "AXSecureTextField".into(), ..Default::default() }), ..textedit.clone() };
    let refused = handle.desktop_gate(check("type_text", serde_json::json!({ "text": "hunter2" }), &login)).await;
    assert!(refused.is_error && refused.text.contains("password"), "{}", refused.text);

    // The person takes Teams off the list: it no longer asks.
    Journal::for_squad(&home, "acme").unwrap().set_messaging_apps(&["Slack".into()]).unwrap();
    assert!(!handle.desktop_gate(check("key", serde_json::json!({ "keys": "return" }), &teams)).await.is_error);
}

// ── work that isn't code ──

#[tokio::test]
async fn a_squad_of_only_a_pm_researches_tax_deadlines_into_its_folder_and_memory() {
    let file = "outputs/T-1 세금 마감/deadlines.md";
    let report = "# 올해 세금 마감\\n- 5월 31일 종합소득세 신고·납부 (출처: https://www.nts.go.kr/income-tax)\\n- 7월 25일 부가가치세 1기 확정 (확인되지 않음)";
    let (claude, recorded) = recording_claude(&format!(
        "case \"$*\" in *\"You're on T-\"*) sleep 1; mkdir -p \"$(dirname '{file}')\"; printf '{report}\\n' > '{file}';; esac\n{}",
        answering("정리했어요")
    ));
    let home = scratch("home");
    squads::create_without_project(&home, "acme").unwrap();
    let folder = squads_home(&home);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&scratch("elsewhere"), "pm")).await;

    // The person asks the PM — the only member — for something that isn't code.
    handle.send(Command::Submit { session: 1, text: "올해 내가 챙겨야 할 세금 마감을 조사해서 정리해줘".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let charter = arg(&calls(&recorded)[0], "--append-system-prompt").unwrap().to_owned();
    for part in ["Not every request needs a ticket", "do yourself, right in the conversation", "`task` for finding out", "own it yourself", "`propose_team_change`", "marked unconfirmed"] {
        assert!(charter.contains(part), "{part}: {charter}");
    }
    assert!(!charter.contains("You don't write code or edit files") && !charter.contains("software squad"), "{charter}");

    // Research worth checking: the PM puts it on the board as a task for itself — no project needed.
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({
        "title": "세금 마감 조사", "body": "올해 챙길 세금 마감을 출처와 함께 정리", "owner": "pm",
    }))
    .await;
    assert!(made.text.starts_with("Created T-1 (task). It serves the person's request R-1"), "{made:?}");
    until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(1), ticket: 1, .. })).await;
    let brief = arg(&latest_call(&recorded, |p| p.contains("give each fact its source")).await, "-p").unwrap().to_owned();
    assert!(brief.contains("give each fact its source") && brief.contains("unconfirmed"), "{brief}");

    // What recurs goes into the squad's memory; the work is handed in.
    let fact = serde_json::json!({ "name": "income-tax-deadline", "description": "종합소득세 신고·납부는 매년 5월 31일까지", "kind": "deadline" });
    let saved = tool(&handle, "pm", "remember", fact).await;
    assert!(!saved.is_error, "{}", saved.text);
    tool(&handle, "pm", "submit_for_review", serde_json::json!({ "summary": "마감 2건 정리. 부가세 1기는 확인되지 않음." })).await;
    let review =
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    let note = ticket_changed(&review).pop().unwrap().note.unwrap();
    assert_eq!(
        note,
        format!("마감 2건 정리. 부가세 1기는 확인되지 않음.\n\nIn the squad's folder:\n- {file}\n\nSources its files cite:\n- https://www.nts.go.kr/income-tax")
    );

    // Accepted: the result, with its source, is in the squad's folder, and the deadline in its memory.
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Done)).await;
    let kept = std::fs::read_to_string(folder.join(file)).unwrap();
    assert!(kept.contains("https://www.nts.go.kr/income-tax") && kept.contains("확인되지 않음"), "{kept}");
    assert!(std::fs::read_to_string(folder.join("memory/INDEX.md")).unwrap().contains("income-tax-deadline"));
    handle.send(Command::Submit { session: 1, text: "다음 마감은?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let charter = arg(&calls(&recorded).pop().unwrap(), "--append-system-prompt").unwrap().to_owned();
    assert!(charter.contains("종합소득세 신고·납부는 매년 5월 31일까지"), "{charter}");
}

#[tokio::test]
async fn a_custom_role_edits_a_projects_files_only_when_the_person_says_so() {
    let (claude, recorded) = recording_claude(&answering("ok"));
    let site = repo();
    let home = squad_home(&[&site]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "writer")).await;
    add(&handle, &mut events, 3, SessionSpec { access: Access::EditFiles, ..member(&site, "editor") }).await;
    let sessions = handle.snapshot("acme").await.sessions;
    let access = |name: &str| sessions.iter().find(|s| s.member.as_ref().is_some_and(|m| m.name == name)).unwrap().access;
    assert_eq!((access("writer"), access("editor")), (Access::ReadOnly, Access::EditFiles));

    // On a code ticket the one that edits gets a branch of its own; the other only reads.
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Docs", "kind": "code", "owner": "editor" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    assert!(matches!(started.last(), Some(Event::WorkStarted { of: Some(3), workspace: Some(_), .. })), "{started:#?}");
    // One turn at a time, so the stand-in records each.
    let run = run_in(&started, 3);
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Review docs", "kind": "code", "owner": "writer" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    assert!(matches!(started.last(), Some(Event::WorkStarted { of: Some(2), workspace: None, .. })), "{started:#?}");
    let run = run_in(&started, 2);
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    let charters: Vec<String> = calls(&recorded).iter().filter_map(|c| arg(c, "--append-system-prompt").map(str::to_owned)).collect();
    let of = |name: &str| {
        let who = format!("You are {name},");
        charters.iter().find(|c| c.starts_with(&who)).unwrap_or_else(|| panic!("{who} {charters:#?}")).clone()
    };
    assert!(of("writer").contains("you don't change their files"), "{}", of("writer"));
    assert!(of("editor").contains("You may change a project's files on a code ticket"), "{}", of("editor"));
}

/// A turn that answers `text` with a conversation id of its own call's number,
/// so a test can see which conversation the next turn continues.
fn answering_per_call(text: &str) -> String {
    answering(text).replace("\"session_id\":\"sess-1\"", "\"session_id\":\"sess-$n\"")
}

#[tokio::test]
async fn a_member_says_when_its_work_is_done_and_when_what_it_ships_is_live() {
    let repo = repo();
    let (claude, _) = recording_claude(&format!("sleep 1\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "ship it".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let said = tool(&handle, "pm", "estimate", serde_json::json!({
        "done_in_minutes": 10, "what": "the release", "live_in_minutes": 20, "live_what": "v1 on Homebrew",
    }))
    .await;
    assert!(!said.is_error, "{said:?}");
    let seen = until(&mut events, |e| matches!(e, Event::Estimated { .. })).await;
    let Some(Event::Estimated { session: 1, estimate: Some(e) }) = seen.last() else { panic!("{seen:#?}") };
    assert!(e.done_at.unwrap().abs_diff(now + 600) < 5 && e.live_at.unwrap().abs_diff(now + 1200) < 5, "{e:?}");
    assert_eq!((e.what.as_deref(), e.live_what.as_deref()), (Some("the release"), Some("v1 on Homebrew")));
    // Screens attaching later see it.
    let snapshot = handle.snapshot("acme").await;
    assert!(snapshot.sessions[0].estimate.as_ref().is_some_and(|s| s.done_at.is_some()));
    // The turn over, the work is done; what ships is still on its way.
    let seen = until(&mut events, |e| matches!(e, Event::Estimated { .. })).await;
    let Some(Event::Estimated { estimate: Some(e), .. }) = seen.last() else { panic!("{seen:#?}") };
    assert!(e.done_at.is_none() && e.live_at.is_some(), "{e:?}");
    // Nothing to say: the member is told how.
    let none = tool(&handle, "pm", "estimate", serde_json::json!({})).await;
    assert!(none.is_error);
}

#[tokio::test]
async fn without_a_members_word_equipe_guesses_from_how_long_such_turns_took() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    // The PM's desk turns took 5, 10 and 20 minutes before.
    let journal = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap();
    for minutes in [5, 10, 20] {
        journal.record_turn_time("pm", minutes * 60).unwrap();
    }
    drop(journal);
    let (claude, _) = recording_claude(&format!("sleep 1\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    handle.send(Command::Submit { session: 1, text: "look into it".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::Estimated { .. })).await;
    let Some(Event::Estimated { estimate: Some(e), .. }) = seen.last() else { panic!("{seen:#?}") };
    assert!(e.guessed && e.done_at.unwrap().abs_diff(now + 600) < 5, "the median, 10 minutes: {e:?}");
    // The member's own word replaces the guess.
    tool(&handle, "pm", "estimate", serde_json::json!({ "done_in_minutes": 2 })).await;
    let seen = until(&mut events, |e| matches!(e, Event::Estimated { .. })).await;
    let Some(Event::Estimated { estimate: Some(e), .. }) = seen.last() else { panic!("{seen:#?}") };
    assert!(!e.guessed && e.done_at.unwrap().abs_diff(now + 120) < 5, "{e:?}");
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    // A turn under a minute isn't kept to guess from.
    let journal = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap();
    assert_eq!(journal.turn_times("pm").unwrap().len(), 3);
}

#[tokio::test]
async fn a_member_keeps_one_conversation_whatever_project_is_in_view() {
    let site = named("site");
    let app = named("app");
    let (claude, recorded) = recording_claude(&answering_per_call("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    let mut seen = Vec::new();
    for (project, text) in [(Some("app"), "app one"), (Some("site"), "site one"), (None, "squad one")] {
        handle.send(Command::Focus { squad: "acme".into(), project: project.map(str::to_owned) });
        handle.send(Command::Submit { session: 1, text: text.into(), about: None });
        seen.extend(until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await);
    }
    let all = calls(&recorded);
    let resumed: Vec<Option<&str>> = all.iter().map(|c| arg(c, "--resume")).collect();
    assert_eq!(resumed, [None, Some("sess-0"), Some("sess-1")], "one conversation, carried on");
    assert!(arg(&all[0], "-p").unwrap().contains("looking at the project app"));
    assert!(arg(&all[1], "-p").unwrap().contains("looking at the project site"));
    assert!(arg(&all[2], "-p").unwrap().contains("looking at the whole squad"));
    assert!(!seen.iter().any(|e| matches!(e, Event::LaneOpened { .. })), "{seen:#?}");
    // One conversation; each message marked with the project it was about,
    // for the screens to show one project's slice.
    let marked: Vec<Option<&str>> = seen.iter().filter_map(|e| if let Event::Thread { session: 1, project } = e { Some(project.as_deref()) } else { None }).collect();
    assert_eq!(marked, [Some("app"), Some("site"), None], "{seen:#?}");
}

#[tokio::test]
async fn each_message_its_reply_and_its_steps_are_about_the_project_in_focus_when_sent() {
    use equipe_core::protocol::transcript::scope;
    let site = named("site");
    let app = named("app");
    let (claude, _recorded) = recording_claude(&answering_per_call("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    let mut seen = Vec::new();
    for (project, text) in [(Some("app"), "app one"), (Some("app"), "app two"), (Some("site"), "site one"), (None, "squad one")] {
        handle.send(Command::Focus { squad: "acme".into(), project: project.map(str::to_owned) });
        handle.send(Command::Submit { session: 1, text: text.into(), about: None });
        seen.extend(until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await);
    }
    // A marker only where the project changes.
    assert_eq!(seen.iter().filter(|e| matches!(e, Event::Thread { .. })).count(), 3, "{seen:#?}");
    // A screen attaching reads what each line is about from the conversation.
    let recent = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 1).unwrap().recent;
    let about: Vec<(String, Option<String>)> = recent
        .iter()
        .zip(scope::of(&recent))
        .filter_map(|(e, about)| match e {
            Entry::User { text, .. } => Some((format!("user: {text}"), about)),
            Entry::Reply { text } => Some((format!("reply: {text}"), about)),
            _ => None,
        })
        .collect();
    let app = || Some("app".to_owned());
    assert_eq!(
        about,
        [
            ("user: app one".into(), app()),
            ("reply: ok".into(), app()),
            ("user: app two".into(), app()),
            ("reply: ok".into(), app()),
            ("user: site one".into(), Some("site".into())),
            ("reply: ok".into(), Some("site".into())),
            ("user: squad one".into(), None),
            ("reply: ok".into(), None),
        ]
    );
    // The PM is told as before: the whole conversation, the prefix in its prompt only.
    assert!(!recent.iter().any(|e| matches!(e, Entry::User { text, .. } if text.starts_with('['))));
    assert!(scope::LOOKING_AT.starts_with("[equipe: the person is looking at the project") && scope::WHOLE_SQUAD.starts_with("[equipe: the person is looking at the whole squad"));
}

#[tokio::test]
async fn news_in_the_pms_conversation_is_about_its_tickets_project() {
    use equipe_core::protocol::transcript::scope;
    let site = named("site");
    let app = named("app");
    let (claude, _recorded) = recording_claude(&answering_per_call("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    handle.send(Command::Focus { squad: "acme".into(), project: Some("site".into()) });
    handle.send(Command::Submit { session: 1, text: "hi".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    // A teammate proposes work for the app: the news is about the app.
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    let made = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "App icon", "body": "x", "project": "app" })).await;
    assert!(!made.is_error, "{made:?}");
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    let marks: Vec<Option<&str>> = seen.iter().filter_map(|e| if let Event::Thread { session: 1, project } = e { Some(project.as_deref()) } else { None }).collect();
    assert_eq!(marks, [Some("app")], "the PM rests: no need to mark the way back — {seen:#?}");
    let recent = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 1).unwrap().recent;
    let scopes = scope::of(&recent);
    let at = recent.iter().rposition(|e| matches!(e, Entry::Note { .. })).unwrap();
    assert_eq!(scopes[at].as_deref(), Some("app"), "{recent:#?}");
    let hi = recent.iter().position(|e| matches!(e, Entry::User { text, .. } if text == "hi")).unwrap();
    assert_eq!(scopes[hi].as_deref(), Some("site"));
}

#[tokio::test]
async fn news_of_another_project_mid_turn_leaves_the_reply_about_its_own() {
    use equipe_core::protocol::transcript::scope;
    let site = named("site");
    let app = named("app");
    let (claude, _recorded) = recording_claude(&format!("sleep 1\n{}", answering_per_call("ok")));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    // The designer's ticket waits as a proposal: only the news of it reaches the PM.
    handle.send(Command::SetPmAccepts { squad: "acme".into(), on: false });
    until(&mut events, |e| matches!(e, Event::PmAcceptsChanged { on: false, .. })).await;
    handle.send(Command::Focus { squad: "acme".into(), project: Some("site".into()) });
    handle.send(Command::Submit { session: 1, text: "hi".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let made = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "App icon", "body": "x", "project": "app" })).await;
    assert!(!made.is_error, "{made:?}");
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let marks: Vec<Option<&str>> = seen.iter().filter_map(|e| if let Event::Thread { session: 1, project } = e { Some(project.as_deref()) } else { None }).collect();
    assert_eq!(marks, [Some("app"), Some("site")], "{seen:#?}");
    let recent = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 1).unwrap().recent;
    let scopes = scope::of(&recent);
    let reply = recent.iter().rposition(|e| matches!(e, Entry::Reply { .. })).unwrap();
    assert_eq!(scopes[reply].as_deref(), Some("site"), "{recent:#?}");
}

#[tokio::test]
async fn a_memo_carries_the_project_it_was_left_about() {
    let site = named("site");
    let app = named("app");
    let (claude, recorded) = recording_claude(&format!("sleep 1\n{}", answering_per_call("ok")));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    handle.send(Command::Focus { squad: "acme".into(), project: Some("site".into()) });
    handle.send(Command::Submit { session: 1, text: "site one".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { .. })).await;
    handle.send(Command::SubmitLater { session: 1, text: "about the site".into(), about: None });
    until(&mut events, |e| matches!(e, Event::MessageQueued { .. })).await;
    // Looking elsewhere by the time it goes in: it is still about site.
    handle.send(Command::Focus { squad: "acme".into(), project: Some("app".into()) });
    until(&mut events, |e| matches!(e, Event::UserMessage { text, .. } if text == "about the site")).await;
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let all = calls(&recorded);
    let memo = all.iter().find(|c| arg(c, "-p").is_some_and(|p| p.contains("about the site"))).expect("the memo's turn");
    assert!(arg(memo, "-p").unwrap().contains("looking at the project site"), "{memo:?}");
    assert_eq!(arg(memo, "--resume"), Some("sess-0"));
}

#[tokio::test]
async fn the_pm_on_a_ticket_of_its_own_is_still_reached_beside_it() {
    let site = named("site");
    let app = named("app");
    // The ticket's work is slow; the overview names the ticket, not its body.
    let turn = format!("case \"$*\" in *\"slow-work\"*) sleep 8;; esac\n{}", answering_per_call("ok"));
    let (claude, recorded) = recording_claude(&turn);
    let home = squad_home(&[&site, &app]);
    let (npx, _) = fake_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Translate the site", "body": "slow-work", "owner": "pm", "project": "site" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(1), .. })).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Login page", "body": "-", "owner": "qa", "project": "app" })).await;

    // The PM's own ticket runs beside it; what the person says is its own conversation's.
    handle.send(Command::Focus { squad: "acme".into(), project: None });
    handle.send(Command::Submit { session: 1, text: "how is everything?".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::LaneOpened { .. })), "no lane needed: {seen:#?}");
    let lane = 1;
    // Answered while the ticket's work goes on.
    assert!(matches!(seen.last(), Some(Event::TurnEnded { session, .. }) if *session == lane), "{seen:#?}");
    assert!(!seen.iter().any(|e| matches!(e, Event::SteerQueued { .. } | Event::MessageQueued { .. })), "not into the ticket's work");
    // About the whole squad, it is told where every project stands.
    let all = calls(&recorded);
    let call = all.iter().find(|c| arg(c, "-p").is_some_and(|p| p.contains("how is everything?"))).unwrap();
    let prompt = arg(call, "-p").unwrap();
    assert!(prompt.contains("- site: pm on T-1 (Translate the site), at work"), "{prompt}");
    assert!(prompt.contains("- app: no one on it now; 1 to do or in progress"), "{prompt}");
    // Its browser is its own, not the ticket's. On a slow runner the ticket's
    // call can still be on its way into the record: wait for it a little.
    let mut ticket = None;
    for _ in 0..100 {
        ticket = calls(&recorded).into_iter().find(|c| arg(c, "-p").is_some_and(|p| p.contains("slow-work")));
        if ticket.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let ticket = ticket.expect("the ticket's call is recorded");
    assert_ne!(browser_of(call)["url"], browser_of(&ticket)["url"]);
    // Team news shows where the PM talks now.
    tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "designer", "project": "site" })).await;
    let news = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("proposed"))).await;
    assert!(matches!(news.last(), Some(Event::Notice { session, .. }) if *session == lane), "{news:#?}");
}

#[tokio::test]
async fn said_to_the_pm_while_its_conversation_beside_the_work_is_at_it_steers_that_conversation() {
    let site = named("site");
    // The ticket's work is slow, and so is the PM's answer beside it.
    let turn = format!("case \"$*\" in *\"slow-work\"*) sleep 8;; *\"slow-talk\"*) sleep 4;; esac\n{}", answering_per_call("ok"));
    let (claude, _) = recording_claude(&turn);
    let home = squad_home(&[&site]);
    let (npx, _) = fake_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Translate the site", "body": "slow-work", "owner": "pm", "project": "site", "kind": "task" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(1), .. })).await;

    handle.send(Command::Submit { session: 1, text: "slow-talk: how is it?".into(), about: Some(None) });
    let seen = until(&mut events, |e| matches!(e, Event::UserMessage { text, .. } if text.starts_with("slow-talk"))).await;
    // Its ticket runs in a session of its own: the PM's conversation takes the message at once.
    let lane = 1;
    assert!(matches!(seen.last(), Some(Event::UserMessage { session, .. }) if *session == lane), "the person's message is the PM's, at once: {seen:#?}");

    // Said to the PM while it answers: it steers that conversation, which
    // the screen shows waiting — never the ticket's run.
    handle.send(Command::Submit { session: 1, text: "and the footer".into(), about: Some(None) });
    let seen = until(&mut events, |e| matches!(e, Event::SteerQueued { .. } | Event::MessageQueued { .. })).await;
    assert!(matches!(seen.last(), Some(Event::SteerQueued { session, text, project: None }) if *session == lane && text == "and the footer"), "{seen:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_person_names_a_conversation_and_the_name_stays_through_turns_a_restart_and_put_away() {
    let site = named("site");
    let (claude, _recorded) = recording_claude(&answering_per_call("ok"));
    let home = squad_home(&[&site]);
    let refused = |events: &[Event], id: u64| events.iter().any(|e| matches!(e, Event::ConversationRenameRefused { session } if *session == id));
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&site, "pm")).await;
        handle.send(Command::NewConversation { squad: "acme".into(), session: 50, project: Some("site".into()) });
        until(&mut events, |e| matches!(e, Event::LaneOpened { session: 50, .. })).await;
        handle.send(Command::Submit { session: 50, text: "login is broken".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: 50, .. })).await;

        // Its spaces made one, kept, told to every screen.
        handle.send(Command::RenameConversation { squad: "acme".into(), session: 50, title: "  Login\n  page  ".into() });
        until(&mut events, |e| matches!(e, Event::ConversationTitle { session: 50, title, named: true } if title == "Login page")).await;

        // Refused, the title as it was: nothing left of the name, too long a one,
        // the PM's own conversation, another squad's, one that isn't there.
        for (squad, session, title) in [("acme", 50, "   "), ("acme", 50, &"x".repeat(41)[..]), ("acme", 1, "PM"), ("other", 50, "Elsewhere"), ("acme", 99, "Nobody")] {
            handle.send(Command::RenameConversation { squad: squad.into(), session, title: title.into() });
            let seen = until(&mut events, |e| matches!(e, Event::ConversationRenameRefused { .. })).await;
            assert!(refused(&seen, session), "{squad} {session} {title:?}: {seen:#?}");
            assert!(!seen.iter().any(|e| matches!(e, Event::ConversationTitle { .. })), "{seen:#?}");
        }
        // Forty characters is a name.
        handle.send(Command::RenameConversation { squad: "acme".into(), session: 50, title: "가".repeat(40) });
        until(&mut events, |e| matches!(e, Event::ConversationTitle { session: 50, title, named: true } if title.chars().count() == 40)).await;
        handle.send(Command::RenameConversation { squad: "acme".into(), session: 50, title: "Login page".into() });
        until(&mut events, |e| matches!(e, Event::ConversationTitle { session: 50, .. })).await;

        // Another turn names nothing over it.
        handle.send(Command::Submit { session: 50, text: "and the signup?".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: 50, .. })).await;
        let snapshot = handle.snapshot("acme").await;
        assert_eq!(snapshot.sessions.iter().find(|s| s.session == 50).and_then(|s| s.title.clone()).as_deref(), Some("Login page"));
        handle.shutdown().await;
    }

    // Through a restart…
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    let snapshot = handle.snapshot("acme").await;
    assert_eq!(snapshot.sessions.iter().find(|s| s.session == 50).and_then(|s| s.title.clone()).as_deref(), Some("Login page"));
    // …and put away and taken up again.
    handle.send(Command::CloseConversation { session: 50 });
    until(&mut events, |e| matches!(e, Event::SessionClosed { session: 50 })).await;
    let snapshot = handle.snapshot("acme").await;
    assert_eq!(snapshot.put_away.iter().find(|c| c.session == 50).and_then(|c| c.title.clone()).as_deref(), Some("Login page"));
    handle.send(Command::ReopenConversation { squad: "acme".into(), session: 50 });
    let seen = until(&mut events, |e| matches!(e, Event::ConversationBack { session: 50, .. })).await;
    assert!(matches!(seen.last(), Some(Event::ConversationBack { title: Some(t), .. }) if t == "Login page"), "{seen:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_person_talks_with_the_pm_in_conversations_of_their_own_kept_through_a_restart() {
    let site = named("site");
    let app = named("app");
    let (claude, recorded) = recording_claude(&answering_per_call("ok"));
    let home = squad_home(&[&site, &app]);
    let said = |calls: &[Vec<String>], words: &str| calls.iter().find(|c| arg(c, "-p").is_some_and(|p| p.contains(words))).cloned().unwrap_or_else(|| panic!("no turn said {words}"));
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&site, "pm")).await;
        handle.send(Command::Submit { session: 1, text: "the pm's own".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;

        // A conversation about the site: its own, beside the PM's.
        handle.send(Command::NewConversation { squad: "acme".into(), session: 50, project: Some("site".into()) });
        let opened = until(&mut events, |e| matches!(e, Event::LaneOpened { session: 50, .. })).await;
        assert!(matches!(opened.last(), Some(Event::LaneOpened { of: 1, project: Some(p), kept: true, .. }) if p == "site"), "{opened:#?}");
        // The screen looks at the whole squad; the conversation is about the site.
        handle.send(Command::Submit { session: 50, text: "login is broken".into(), about: Some(None) });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: 50, .. })).await;
        // Said to the PM itself, it is still the PM's own.
        handle.send(Command::Submit { session: 1, text: "the pm again".into(), about: None });
        let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
        assert!(matches!(seen.last(), Some(Event::TurnEnded { session: 1, .. })), "{seen:#?}");
        handle.send(Command::NewConversation { squad: "acme".into(), session: 51, project: None });
        until(&mut events, |e| matches!(e, Event::LaneOpened { session: 51, .. })).await;
        handle.send(Command::Submit { session: 51, text: "what next?".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: 51, .. })).await;

        let all = calls(&recorded);
        let login = said(&all, "login is broken");
        assert!(arg(&login, "-p").unwrap().contains("looking at the project site"), "{login:?}");
        assert_eq!(arg(&login, "--resume"), None, "not the PM's own conversation");
        assert_eq!(arg(&said(&all, "what next?"), "--resume"), None, "nor the other one");
        // Each carries on its own.
        handle.send(Command::Submit { session: 50, text: "and the signup?".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: 50, .. })).await;
        assert_eq!(arg(&said(&calls(&recorded), "and the signup?"), "--resume"), Some("sess-1"));

        handle.send(Command::MoveConversation { session: 51, project: Some("app".into()) });
        until(&mut events, |e| matches!(e, Event::LaneMoved { session: 51, project: Some(p) } if p == "app")).await;
        handle.shutdown().await;
    }

    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    let snapshot = handle.snapshot("acme").await;
    let mut kept: Vec<_> = snapshot.sessions.iter().filter_map(|s| s.lane.as_ref().map(|l| (s.session, l.of, l.project.clone(), l.kept, s.title.clone()))).collect();
    kept.sort();
    assert_eq!(
        kept,
        [(50, 1, Some("site".to_owned()), true, Some("login is broken".to_owned())), (51, 1, Some("app".to_owned()), true, Some("what next".to_owned()))],
        "both back, where they were left"
    );
    let login = snapshot.sessions.iter().find(|s| s.session == 50).unwrap();
    assert!(text_entries(&login.recent).contains(&"user: and the signup?".to_owned()), "{:?}", login.recent);
    handle.send(Command::Submit { session: 50, text: "still there?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 50, .. })).await;
    assert_eq!(arg(&said(&calls(&recorded), "still there?"), "--resume"), Some("sess-6"), "picked up where it was left"); // two topic-naming side turns ran in between

    // Put away: it leaves, and stays away.
    handle.send(Command::CloseConversation { session: 51 });
    until(&mut events, |e| matches!(e, Event::SessionClosed { session: 51 })).await;
    handle.shutdown().await;
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    let snapshot = handle.snapshot("acme").await;
    let left: Vec<_> = snapshot.sessions.iter().filter(|s| s.lane.is_some()).map(|s| s.session).collect();
    assert_eq!(left, [50]);
    // Listed as put away, to be taken up again as it was left.
    let away: Vec<_> = snapshot.put_away.iter().map(|c| (c.session, c.project.clone(), c.title.clone())).collect();
    assert_eq!(away, [(51, Some("app".to_owned()), Some("what next".to_owned()))]);
    handle.send(Command::ReopenConversation { squad: "acme".into(), session: 51 });
    let seen = until(&mut events, |e| matches!(e, Event::PutAwayChanged { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::LaneOpened { session: 51, of: 1, project: Some(p), kept: true } if p == "app")), "{seen:#?}");
    let back = seen.iter().find_map(|e| if let Event::ConversationBack { session: 51, title, lines, lines_at } = e { Some((title.clone(), text_entries(lines), lines.len() == lines_at.len() && lines.iter().zip(lines_at).all(|(e, at)| !matches!(e, Entry::User { .. }) || at.is_some()))) } else { None }).expect("its lines");
    assert!(back.2, "taken up again, each message says when it was said");
    assert_eq!(back.0.as_deref(), Some("what next"));
    assert!(back.1.contains(&"user: what next?".to_owned()), "{:?}", back.1);
    assert!(matches!(seen.last(), Some(Event::PutAwayChanged { list, .. }) if list.is_empty()));
    handle.send(Command::Submit { session: 51, text: "and now?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 51, .. })).await;
    assert!(arg(&said(&calls(&recorded), "and now?"), "--resume").is_some(), "carried on, not begun again");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_members_model_changes_between_turns_and_its_conversation_carries_on() {
    let cwd = scratch("model");
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&cwd])));
    add(&handle, &mut events, 1, member(&cwd, "data")).await;
    handle.send(Command::Submit { session: 1, text: "one".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.send(Command::SetModel { session: 1, model: "opus".into() });
    until(&mut events, |e| matches!(e, Event::ModelKnown { session: 1, model, .. } if model == "opus")).await;
    handle.send(Command::Submit { session: 1, text: "two".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let all = calls(&recorded);
    assert_eq!(arg(&all[0], "--model"), Some("sonnet"));
    assert_eq!(arg(&all[1], "--model"), Some("opus"));
    assert_eq!(arg(&all[1], "--resume"), Some("sess-1"));
}

#[tokio::test]
async fn an_alias_stays_what_is_asked_for_while_the_screens_hear_what_it_ran_as() {
    let cwd = scratch("alias");
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&cwd])));
    add(&handle, &mut events, 1, member(&cwd, "data")).await;
    handle.send(Command::Submit { session: 1, text: "one".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    // The engine named what `sonnet` is on this machine; the member is still set to `sonnet`.
    assert!(seen.iter().any(|e| matches!(e, Event::ModelKnown { session: 1, model, asked: Some(asked) } if model == "claude-test" && asked == "sonnet")), "{seen:#?}");
    let snapshot = handle.snapshot("acme").await;
    let info = snapshot.sessions.iter().find(|s| s.session == 1).unwrap();
    assert_eq!((info.model.as_deref(), info.asked_model.as_deref()), (Some("claude-test"), Some("sonnet")));
    handle.send(Command::Submit { session: 1, text: "two".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let all = calls(&recorded);
    assert_eq!(arg(&all[1], "--model"), Some("sonnet"), "asked by its alias again, never pinned to what it ran as");
}

#[tokio::test]
async fn a_new_member_starts_with_the_model_and_effort_the_person_set_for_its_role() {
    let cwd = scratch("role-model");
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&cwd])));
    let default = RoleModel { role: "frontend".into(), engine: Engine::Claude, model: Some("claude-opus-5-5".into()), effort: Some("max".into()) };
    handle.send(Command::SetRoleModel { squad: "acme".into(), default: default.clone() });
    until(&mut events, |e| matches!(e, Event::RoleModelsChanged { defaults, .. } if defaults.len() == 1)).await;
    // A frontend's default is the software engineer's.
    assert_eq!(handle.snapshot("acme").await.role_models, [RoleModel { role: "engineer".into(), ..default }]);
    add(&handle, &mut events, 1, member(&cwd, "frontend")).await;
    handle.send(Command::Submit { session: 1, text: "one".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let all = calls(&recorded);
    assert_eq!((arg(&all[0], "--model"), arg(&all[0], "--effort")), (Some("claude-opus-5-5"), Some("max")));
    // Cleared: the recommendation again for the next one.
    handle.send(Command::SetRoleModel { squad: "acme".into(), default: RoleModel { role: "frontend".into(), engine: Engine::Claude, model: None, effort: None } });
    until(&mut events, |e| matches!(e, Event::RoleModelsChanged { defaults, .. } if defaults.is_empty())).await;
}

#[tokio::test]
async fn a_role_set_to_a_providers_model_starts_its_new_members_on_it_on_codexs_agent() {
    let cwd = scratch("role-provider");
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&cwd]);
    // A server on this machine: no key needed.
    let id = equipe_core::model_providers::add(&home, "ollama", None, None).unwrap();
    let model = equipe_core::model_providers::model_ref(&id, "qwen3-coder:30b");
    let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../providers/tests/fake-codex/codex");
    let (handle, mut events) = runtime::start(Config { codex_binary: codex.to_string_lossy().into_owned(), ..with_tools(&claude, &home) });
    // Set where the screen shows the role, on Claude Code: the member runs on Codex's agent all the same.
    let default = RoleModel { role: "frontend".into(), engine: Engine::Claude, model: Some(model.clone()), effort: None };
    handle.send(Command::SetRoleModel { squad: "acme".into(), default });
    until(&mut events, |e| matches!(e, Event::RoleModelsChanged { defaults, .. } if defaults.len() == 1)).await;
    let started = |id: u64| move |e: &Event| matches!(e, Event::SessionStarted { session, .. } | Event::Error { session: Some(session), .. } if *session == id);
    handle.send(Command::Start { session: 1, spec: member(&cwd, "frontend") });
    let seen = until(&mut events, started(1)).await;
    let Some(Event::SessionStarted { engine: Engine::Codex, model: Some(on), .. }) = seen.last() else { panic!("{seen:#?}") };
    assert_eq!(on, &model);
    // Another role keeps Claude Code (a backend would be the same engineer).
    handle.send(Command::Start { session: 2, spec: member(&cwd, "designer") });
    let seen = until(&mut events, started(2)).await;
    assert!(matches!(seen.last(), Some(Event::SessionStarted { engine: Engine::Claude, .. })), "{seen:#?}");
}

#[tokio::test]
async fn a_role_set_to_an_anthropic_compatible_providers_model_starts_its_new_members_on_claude_code_on_it() {
    let cwd = scratch("role-anthropic");
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&cwd]);
    // A server on this machine speaking Anthropic's API.
    let id = equipe_core::model_providers::add(&home, "anthropic-other", Some("http://127.0.0.1:9"), None).unwrap();
    let model = equipe_core::model_providers::model_ref(&id, "glm-4.6");
    let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../providers/tests/fake-codex/codex");
    let (handle, mut events) = runtime::start(Config { codex_binary: codex.to_string_lossy().into_owned(), ..with_tools(&claude, &home) });
    // Set where the screen shows the role on Codex: the member runs on Claude Code all the same.
    handle.send(Command::SetRoleModel { squad: "acme".into(), default: RoleModel { role: "qa".into(), engine: Engine::Codex, model: Some(model.clone()), effort: None } });
    until(&mut events, |e| matches!(e, Event::RoleModelsChanged { defaults, .. } if defaults.len() == 1)).await;
    let started = |id: u64| move |e: &Event| matches!(e, Event::SessionStarted { session, .. } | Event::Error { session: Some(session), .. } if *session == id);
    handle.send(Command::Start { session: 1, spec: member(&cwd, "qa") });
    let seen = until(&mut events, started(1)).await;
    let Some(Event::SessionStarted { engine: Engine::Claude, model: Some(on), .. }) = seen.last() else { panic!("{seen:#?}") };
    assert_eq!(on, &model);
}

#[tokio::test]
async fn a_codex_member_set_to_an_anthropic_compatible_providers_model_moves_to_claude_code_on_it() {
    let cwd = scratch("move-anthropic");
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&cwd]);
    let id = equipe_core::model_providers::add(&home, "anthropic-other", Some("http://127.0.0.1:9"), None).unwrap();
    let model = equipe_core::model_providers::model_ref(&id, "glm-4.6");
    let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../providers/tests/fake-codex/codex");
    let (handle, mut events) = runtime::start(Config { codex_binary: codex.to_string_lossy().into_owned(), ..with_tools(&claude, &home) });
    let mut spec = member(&cwd, "frontend");
    spec.engine = Some(Engine::Codex);
    handle.send(Command::Start { session: 1, spec });
    until(&mut events, |e| matches!(e, Event::SessionStarted { session: 1, .. } | Event::Error { .. })).await;
    handle.send(Command::SetModel { session: 1, model: model.clone() });
    let seen = until(&mut events, |e| matches!(e, Event::SessionStarted { engine: Engine::Claude, .. } | Event::Error { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::Notice { session: 1, text, .. } if text.contains("glm-4.6") && text.contains("Claude Code") && text.contains("next ticket"))), "{seen:#?}");
    assert!(seen.iter().any(|e| matches!(e, Event::EngineProposed { proposal, .. } if proposal.moves.iter().any(|m| m.member == "frontend" && m.to == Engine::Claude && m.model.as_deref() == Some(model.as_str())))), "{seen:#?}");
    let Some(Event::SessionStarted { engine: Engine::Claude, model: Some(on), .. }) = seen.last() else { panic!("{seen:#?}") };
    assert_eq!(on, &model);
}

#[tokio::test]
async fn a_claude_member_set_to_a_providers_model_moves_to_codexs_agent_on_it_at_its_next_ticket() {
    let cwd = scratch("move-provider");
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&cwd]);
    let id = equipe_core::model_providers::add(&home, "ollama", None, None).unwrap();
    let model = equipe_core::model_providers::model_ref(&id, "qwen3-coder:30b");
    let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../providers/tests/fake-codex/codex");
    let (handle, mut events) = runtime::start(Config { codex_binary: codex.to_string_lossy().into_owned(), ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&cwd, "frontend")).await;
    // Between tickets: the boundary is now.
    handle.send(Command::SetModel { session: 1, model: model.clone() });
    let seen = until(&mut events, |e| matches!(e, Event::SessionStarted { engine: Engine::Codex, .. } | Event::Error { .. })).await;
    // Told where it goes, on a card the person can undo.
    assert!(seen.iter().any(|e| matches!(e, Event::Notice { undo: None, session: 1, text } if text.contains("qwen3-coder:30b") && text.contains("Ollama") && text.contains("next ticket"))), "{seen:#?}");
    assert!(seen.iter().any(|e| matches!(e, Event::EngineProposed { proposal, .. } if proposal.moves.iter().any(|m| m.member == "frontend" && m.to == Engine::Codex && m.model.as_deref() == Some(model.as_str())))), "{seen:#?}");
    let Some(Event::SessionStarted { session, engine: Engine::Codex, model: Some(on), member, .. }) = seen.last() else { panic!("{seen:#?}") };
    assert_ne!(*session, 1, "started again on the other engine");
    assert_eq!((on.as_str(), member.as_ref().map(|m| m.name.as_str())), (model.as_str(), Some("frontend")), "under the same name, on the provider's model");
    // Its old conversation is closed, and it isn't on Claude Code any more.
    assert!(seen.iter().any(|e| matches!(e, Event::SessionClosed { session: 1 })), "{seen:#?}");
}

#[tokio::test]
async fn a_move_to_the_other_engine_is_kept_with_its_packet_and_the_conversation_before_it() {
    let cwd = scratch("move-kept");
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&cwd]);
    let id = equipe_core::model_providers::add(&home, "ollama", None, None).unwrap();
    let model = equipe_core::model_providers::model_ref(&id, "qwen3-coder:30b");
    let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../providers/tests/fake-codex/codex");
    let (handle, mut events) = runtime::start(Config { codex_binary: codex.to_string_lossy().into_owned(), equipe_binary: Some("/opt/equipe".into()), ..config(&claude, &home, true) });
    add(&handle, &mut events, 1, member(&cwd, "frontend")).await;
    handle.send(Command::Submit { session: 1, text: "Tidy the header first".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    handle.send(Command::SetModel { session: 1, model });
    let seen = until(&mut events, |e| matches!(e, Event::MemberMoved { .. } | Event::Error { .. })).await;
    let Some(Event::MemberMoved { squad, hand_over }) = seen.last() else { panic!("{seen:#?}") };
    assert_eq!((squad.as_str(), hand_over.member.as_str(), hand_over.from_session, hand_over.from, hand_over.to, hand_over.ticket), ("acme", "frontend", 1, Engine::Claude, Engine::Codex, None));
    let fresh = hand_over.to_session;
    assert!(seen.iter().any(|e| matches!(e, Event::SessionStarted { session, .. } if *session == fresh)), "the session it names is the one that started: {seen:#?}");
    // The screens learn it with the squad too, and can read back what the new session was handed.
    assert_eq!(handle.snapshot("acme").await.hand_overs, std::slice::from_ref(hand_over));
    handle.send(Command::HandOver { squad: "acme".into(), session: fresh });
    let back = until(&mut events, |e| matches!(e, Event::HandOver { .. })).await;
    let Some(Event::HandOver { session, packet, lines, lines_at, .. }) = back.last() else { unreachable!() };
    assert_eq!(*session, fresh);
    assert!(packet.starts_with("[equipe] You are frontend, carrying on on Codex what you were doing on Claude"), "{packet}");
    assert!(packet.contains("Tidy the header first"), "the person's words, verbatim: {packet}");
    assert!(lines.iter().any(|e| matches!(e, Entry::User { text, .. } if text == "Tidy the header first")), "the conversation before: {lines:#?}");
    assert!(lines.iter().any(|e| matches!(e, Entry::Reply { text } if text == "ok")), "{lines:#?}");
    assert_eq!(lines.len(), lines_at.len(), "a time for each line");
    // Asked about a session nobody handed anything: no answer at all.
    handle.send(Command::HandOver { squad: "acme".into(), session: 1 });
    assert!(!within(&mut events, 300).await.iter().any(|e| matches!(e, Event::HandOver { .. })));
}

#[tokio::test]
async fn a_folder_inside_a_repository_is_a_project_of_its_own_worked_in_its_folder() {
    let repo = repo();
    let desktop = repo.join("crates").join("desktop");
    std::fs::create_dir_all(&desktop).unwrap();
    std::fs::write(desktop.join("main.rs"), "fn main() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "desktop"]);
    // Each turn writes down where it ran.
    let wd = scratch("wd");
    let turn = format!("pwd > '{}/cwd'\n{}", wd.display(), answering("ok"));
    let claude = fake_claude(true, &turn);
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo, &desktop])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let name = format!("{}-desktop", repo.file_name().unwrap().to_string_lossy());
    assert_eq!(equipe_core::board::project_name(&desktop), name);
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Window", "body": "-", "owner": "frontend", "project": name })).await;
    assert!(!made.is_error, "{made:?}");
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), project, .. }) = started.last() else { panic!("{started:#?}") };
    assert_eq!(project, &desktop);
    // Its run's conversation marks what follows as that project's.
    let run = run_in(&started, 2);
    assert!(started.iter().any(|e| matches!(e, Event::Thread { session, project: Some(p) } if *session == run && *p == name)), "{started:#?}");
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    // The worktree is the whole repository's; the member works in the folder.
    let ran = std::fs::read_to_string(wd.join("cwd")).unwrap();
    let ran = std::fs::canonicalize(ran.trim()).unwrap();
    assert_eq!(ran, std::fs::canonicalize(ws.path.join("crates").join("desktop")).unwrap());
}

/// A Mac nobody has touched for ten minutes, unlocked.
struct QuietMac;

impl equipe_core::desktop::Probe for QuietMac {
    fn idle(&self) -> Option<f64> {
        Some(600.0)
    }
    fn screen(&self) -> equipe_core::desktop::Screen {
        equipe_core::desktop::Screen::Open
    }
}

#[tokio::test]
async fn two_members_at_the_screen_take_turns_and_desktop_stop_refuses_both() {
    use equipe_core::desktop::Use;
    use equipe_core::protocol::{DesktopState, MemberRef};

    let repo = repo();
    let claude = fake_claude(true, &answering("ok"));
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(Config { mac: Box::new(QuietMac), ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&repo, "frontend")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    let who = |name: &str| MemberRef { squad: "acme".into(), member: name.into() };
    // Every screen is told who has it now.
    let shows = async |events: &mut UnboundedReceiver<Event>, want: DesktopState| {
        until(events, |e| matches!(e, Event::Desktop { desktop } if *desktop == want)).await;
    };

    // Both at once: one has it, the other waits in line.
    let (a, b) = tokio::join!(handle.desktop_ask(who("frontend"), Use::Input), handle.desktop_ask(who("backend"), Use::Input));
    let (first, second, start) = match (a, b) {
        (Ok(start), Err(no)) => (who("frontend"), who("backend"), (start, no)),
        (Err(no), Ok(start)) => (who("backend"), who("frontend"), (start, no)),
        other => panic!("exactly one may use the screen: {other:?}"),
    };
    let (start, refusal) = start;
    assert!(refusal.starts_with(&format!("{} is using the screen; you are number 1 in line", first.member)), "{refusal}");
    shows(&mut events, DesktopState { holder: Some(first.clone()), queue: vec![second.clone()], stopped: false, ..Default::default() }).await;
    handle.desktop_done(first.clone(), start, true);
    assert!(handle.desktop_ask(second.clone(), Use::Look).await.is_err(), "looking waits its turn too");

    // The first one's turn ends: the one waiting carries on.
    let session = if first.member == "frontend" { 1 } else { 2 };
    handle.send(Command::Submit { session, text: "go".into(), about: None });
    shows(&mut events, DesktopState { holder: Some(second.clone()), queue: vec![], stopped: false, ..Default::default() }).await;
    assert!(handle.desktop_ask(second.clone(), Use::Input).await.is_ok());
    assert!(handle.desktop_ask(first.clone(), Use::Input).await.is_err());

    // The person takes it back: nobody's click or keystroke goes in, nobody waits.
    handle.send(Command::Desktop { open: false });
    shows(&mut events, DesktopState { holder: None, queue: vec![], stopped: true, ..Default::default() }).await;
    for member in [&first, &second] {
        let refusal = handle.desktop_ask(member.clone(), Use::Input).await.unwrap_err();
        assert!(refusal.contains("/desktop stop"), "{refusal}");
    }
    assert_eq!(handle.busy().await.desktop, DesktopState { holder: None, queue: vec![], stopped: true, ..Default::default() });
    assert!(handle.snapshot("acme").await.desktop.stopped);

    // Opened again; a member lets go of it itself.
    handle.send(Command::Desktop { open: true });
    shows(&mut events, DesktopState::default()).await;
    assert!(handle.desktop_ask(first.clone(), Use::Input).await.is_ok());
    assert!(handle.desktop_release(first.clone()).await);
    assert!(handle.desktop_ask(second, Use::Input).await.is_ok());
}

#[tokio::test]
async fn one_browser_at_a_time_comes_on_screen_and_a_member_can_call_for_it() {
    // The screen this test puts the browser on exists, also on a Linux runner with no display.
    // SAFETY: the same value from every test that sets it.
    unsafe { std::env::set_var("EQUIPE_SCREEN", "yes") };
    let repo = repo();
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let (npx, launched) = fake_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let shown = |name: &str| Journal::for_squad(&home, "acme").unwrap().browser_shown(name);
    // Between turns, showing one opens it on screen at once…
    handle.send(Command::ShowBrowser { squad: "acme".into(), member: Some("pm".into()), show: true });
    for _ in 0..200 {
        if launches(&launched).iter().any(|a| !a.iter().any(|x| x == "--headless")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(launches(&launched).iter().any(|a| !a.iter().any(|x| x == "--headless")), "pm's window opened at once");
    // …and showing another puts the first away.
    handle.send(Command::ShowBrowser { squad: "acme".into(), member: Some("frontend".into()), show: true });
    for _ in 0..200 {
        if shown("frontend") && !shown("pm") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(shown("frontend") && !shown("pm"));
    // A member calls its own browser up for the person.
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://vercel.com/login", "why": "Sign in to Vercel" })).await;
    assert!(!said.is_error && said.text.contains("comes up on the person's screen"), "{said:?}");
    assert!(shown("pm") && !shown("frontend"));
}

/// A stand-in `npx` that also plays the browser host (`browser-host.cjs`):
/// each request it is sent written down, a lane's tabs told when it opens or
/// moves, and who has a lane in hand told back as the host tells it.
fn fake_host_npx() -> (PathBuf, PathBuf) {
    let (npx, _) = fake_npx();
    let dir = npx.parent().unwrap().to_owned();
    let ops = dir.join("host-ops");
    let host = dir.join("host.py");
    std::fs::write(
        &host,
        format!(
            r#"import json, socket, struct, sys
pages = {{}}
ports = []
def say(m):
    b = json.dumps(m).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(b) + 1) + bytes([1]) + b)
    sys.stdout.buffer.flush()
def tabs(lane):
    pid, url = pages[lane]
    say({{"type": "tabs", "lane": lane, "member": lane.split("/")[1], "pages": [{{"id": pid, "url": url, "title": "", "signals": {{"password": "still-asks" in url}}}}], "agent": pid}})
say({{"type": "ready"}})
for line in sys.stdin:
    with open({ops:?}, "a") as f:
        f.write(line)
    op = json.loads(line)
    if op.get("op") == "account":
        say({{"type": "account", "site": op["site"], "signed_in": True, "account": "a***@gmail.com"}})
    if op.get("op") == "lane":
        # Its MCP endpoint, as the host opens one per lane. The daemon picked the port by
        # binding and letting it go, so another test may hold it by now: that costs only
        # the endpoint, never this host and every tab it would tell after.
        if op["id"] not in pages:
            try:
                s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", op["port"])); s.listen(); ports.append(s)
            except OSError as e:
                sys.stderr.write("no endpoint on port %s: %s\n" % (op["port"], e))
        pages.setdefault(op["id"], [9000001 + len(pages), "about:blank"])
        tabs(op["id"])
    elif op.get("op") == "goto" and op.get("lane") in pages:
        pages[op["lane"]][1] = op["url"]
        tabs(op["lane"])
    elif op.get("op") == "control":
        say({{"type": "control", "lane": op["lane"], "by": op.get("by")}})
    elif op.get("op") == "cookies" and op.get("lane") in pages:
        # The sign-in's cookies went in and the page loaded again.
        pages[op["lane"]][1] = op.get("url") or pages[op["lane"]][1]
        tabs(op["lane"])
    elif op.get("op") == "exit":
        # The host and its Chrome went away (a test says so); the next browser starts it again.
        sys.exit(0)
    elif op.get("op") == "suspend":
        # The profile's Chrome closed: its tabs are gone, and the daemon is told.
        pages.clear()
        say({{"type": "suspended", "profile": op.get("profile", "")}})
"#,
            ops = ops.to_string_lossy()
        ),
    )
    .unwrap();
    let script = std::fs::read_to_string(&npx).unwrap();
    // `npx -y -p playwright node <host> …` is the host; anything else a member's browser.
    let host_line = format!("#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = node ] && exec python3 -u '{}'; done\n", host.display());
    write_script(&npx, &script.replacen("#!/bin/sh\n", &host_line, 1));
    (npx, ops)
}

#[tokio::test]
async fn a_member_hands_its_browser_to_the_panel_of_a_screen_on_another_mac_and_carries_on_when_it_comes_back() {
    // The screen this test puts the browser on exists, also on a Linux runner with no display.
    // SAFETY: the same value from every test that sets it.
    unsafe { std::env::set_var("EQUIPE_SCREEN", "yes") };
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    // The app attached from another Mac, its browser panel not open yet.
    handle.browser_hub().await.unwrap().screen(true);

    let why = "Umbriles Inc. 계정 소유자 Apple ID로 App Store Connect에 로그인해 주세요";
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://appstoreconnect.apple.com/", "why": why })).await;
    assert!(!said.is_error && said.text.contains("browser panel") && said.text.contains("carry on by yourself"), "{said:?}");
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::BrowserControl { lane, by: Some(by), why: Some(w), .. } if lane == "acme/pm" && by == "person" && w == why)),
        "every screen is told: in the person's hands, and what for: {seen:?}"
    );
    assert!(seen.iter().any(|e| matches!(e, Event::Notice { undo: None, session: 1, text } if text.contains(why) && text.contains("browser panel"))), "{seen:?}");
    // Nothing comes up on the daemon's own screen.
    assert!(!Journal::for_squad(&home, "acme").unwrap().browser_shown("pm"));
    let sent = || std::fs::read_to_string(&ops).unwrap_or_default();
    for _ in 0..400 {
        if sent().contains("\"control\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sent = sent();
    assert!(sent.contains("appstoreconnect.apple.com") && sent.contains("\"by\":\"person\""), "{sent}");
    // A member's ask, not the person's hand yet: a hosted team's page may open it much later.
    assert!(sent.lines().any(|l| l.contains("\"op\":\"control\"") && l.contains("\"why\":\"ask\"")), "{sent}");
    assert!(!sent.lines().any(|l| l.contains("\"shown\":true")), "no window on this Mac: {sent}");

    // The person presses "done — give it back": its turn starts again, told so —
    // a notice in the conversation, not a message of the person's.
    let before = calls(&recorded).len();
    handle.send(Command::BrowserControl { lane: "acme/pm".into(), take: false });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::UserMessage { .. })), "never the person's words: {seen:?}");
    assert!(seen.iter().any(|e| matches!(e, Event::Notice { undo: None, session: 1, text } if text.contains("gave the browser back"))), "{seen:?}");
    let all = calls(&recorded);
    assert_eq!(all.len(), before + 1, "one turn, without the person typing a word");
    let prompt = arg(all.last().unwrap(), "-p").unwrap();
    assert!(prompt.contains("pressed Done") && prompt.contains(why), "{prompt}");

    // The person closes a tab of pm's: pm's conversation says so.
    handle.send(Command::BrowserCloseTab { page: 9_000_001 });
    until(&mut events, |e| matches!(e, Event::Notice { undo: None, session: 1, text } if text.contains("closed this browser tab") && text.contains("appstoreconnect"))).await;

    // That screen gone and none other attached: the window on this Mac, as before.
    handle.browser_hub().await.unwrap().screen(false);
    // Its page on the site shows no sign-in: it is told to look first, once…
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://appstoreconnect.apple.com/", "why": why })).await;
    assert!(said.text.contains("shows no sign-in") && said.text.contains("Don't ask the person yet"), "{said:?}");
    // …and asking again, the person is asked.
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://appstoreconnect.apple.com/", "why": why })).await;
    assert!(said.text.contains("comes up on the person's screen"), "{said:?}");
    assert!(Journal::for_squad(&home, "acme").unwrap().browser_shown("pm"));
}

/// A hosted team's Accounts page asks who the shared Chrome is signed in to
/// a site as, and signs it out of one: both go to the browser host, the site
/// as a site (never a whole address), and the host's answer reaches every
/// screen as it said it.
#[tokio::test]
async fn the_shared_browser_says_who_it_is_signed_in_as_and_signs_out_of_a_site() {
    let repo = repo();
    let (claude, _recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::BrowserAccount { site: "https://accounts.google.com/signin?continue=x".into() });
    let line = host_line(&ops, |l| l.contains("\"op\":\"account\"")).await;
    assert!(line.contains("google.com") && !line.contains("continue"), "{line}");
    until(&mut events, |e| matches!(e, Event::BrowserAccount { site, signed_in: true, account: Some(a) } if site.contains("google.com") && a == "a***@gmail.com")).await;
    handle.send(Command::BrowserSignOut { site: "https://dashboard.stripe.com/login".into() });
    let line = host_line(&ops, |l| l.contains("\"op\":\"signout\"")).await;
    assert!(line.contains("stripe.com") && !line.contains("/login"), "{line}");
}

/// A member whose session expired asks the person to sign in again and
/// again within a minute: the person gets one ask — one panel, one notice,
/// one hand-off on the record — and the member is told to wait on it. Once
/// the person hands the browser back, the member looks before asking anew.
#[tokio::test]
async fn asking_again_for_a_sign_in_still_open_makes_no_second_ask() {
    let repo = repo();
    let (claude, _recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let (npx, _ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.browser_hub().await.unwrap().screen(true);

    let url = "https://app.example.com/login";
    let why = "Sign in to the app: the session expired";
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": url, "why": why })).await;
    assert!(!said.is_error && said.text.contains("browser panel"), "{said:?}");
    // The notice, and the host's word that the browser is in the person's hands, in either order.
    let handed = |e: &Event| matches!(e, Event::BrowserControl { by: Some(_), why: Some(w), .. } if w == why);
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    if !seen.iter().any(handed) {
        until(&mut events, handed).await;
    }

    // Asked again at once, and again: the same ask, still open with the person.
    for _ in 0..2 {
        let again = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": url, "why": why })).await;
        assert!(!again.is_error && again.text.contains("still open") && again.text.contains("don't ask again"), "{again:?}");
    }
    let handoffs = || {
        Journal::for_squad(&home, "acme").unwrap().logins_since(0).unwrap().into_iter().filter(|e| e.kind == equipe_core::logins::Kind::Handoff && e.site == "app.example.com").count()
    };
    assert_eq!(handoffs(), 1, "one hand-off on the record");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut extra = Vec::new();
    while let Ok(event) = events.try_recv() {
        extra.push(event);
    }
    assert!(!extra.iter().any(|e| matches!(e, Event::Notice { session: 1, text, .. } if text.contains(why))), "no second notice: {extra:?}");
    // (The host may say again who holds the lane as its page loads; a hand-off says what for.)
    assert!(!extra.iter().any(handed), "no second hand-off: {extra:?}");

    // Handed back: it looks at its page first, once, then may ask anew.
    handle.send(Command::BrowserControl { lane: "acme/pm".into(), take: false });
    until(&mut events, |e| matches!(e, Event::BrowserControl { lane, by: None, .. } if lane == "acme/pm")).await;
    let after = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": url, "why": why })).await;
    assert!(after.text.contains("just handed your browser back") && after.text.contains("reload your page"), "{after:?}");
    let anew = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": url, "why": why })).await;
    assert!(anew.text.contains("browser panel"), "a new ask once it was looked at: {anew:?}");
    assert_eq!(handoffs(), 2);
}

/// A stand-in for Google Chrome as the person's own window: each launch's
/// arguments written down, then it stays up until it is closed.
fn fake_plain_chrome(home: &std::path::Path) -> PathBuf {
    let dir = scratch("plain-chrome");
    let launches = dir.join("launches");
    let chrome = dir.join("chrome");
    write_script(&chrome, &format!("#!/bin/sh\necho \"$@\" >> '{}'\nexec sleep 300\n", launches.display()));
    std::fs::create_dir_all(home.join("browser")).unwrap();
    std::fs::write(home.join("browser").join("plain-chrome"), format!("{}\n", chrome.display())).unwrap();
    std::fs::write(home.join("browser").join("handoff"), "window\n").unwrap();
    launches
}

#[tokio::test]
async fn a_sign_in_hand_off_goes_to_a_plain_chrome_window_and_the_automated_browser_comes_back_on_done() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let launches = fake_plain_chrome(&home);
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    // A screen with a panel is attached: the window is where the person signs in all the same.
    handle.browser_hub().await.unwrap().screen(true);

    // The browser host is up, as after any step a member took.
    handle.send(Command::BrowserNewTab { url: None, profile: None });
    for _ in 0..400 {
        if std::fs::read_to_string(&ops).unwrap_or_default().contains("\"op\":\"newtab\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let url = "https://auth.openai.com/log-in";
    let why = "Sign in to OpenAI";
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": url, "why": why })).await;
    assert!(!said.is_error && said.text.contains("normal Chrome window") && said.text.contains("carry on by yourself"), "{said:?}");
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::BrowserControl { lane, by: Some(_), why: Some(w), .. } if lane == "acme/pm" && w == why)), "{seen:?}");
    assert!(seen.iter().any(|e| matches!(e, Event::BrowserWindow { lane, open: true, .. } if lane == "acme/pm")), "a placeholder instead of the picture: {seen:?}");

    // The automated browser was closed first, then Chrome opened on the same folder, plainly.
    let launched = || std::fs::read_to_string(&launches).unwrap_or_default();
    for _ in 0..400 {
        if !launched().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let launched = launched();
    let sent = std::fs::read_to_string(&ops).unwrap_or_default();
    assert!(sent.contains("\"op\":\"suspend\""), "{sent}");
    assert!(launched.contains(&format!("--user-data-dir={}", home.join("browser").join("chrome").display())) && launched.contains(url), "{launched}");
    for automated in ["remote-debugging", "enable-automation", "disable-blink-features", "headless"] {
        assert!(!launched.contains(automated), "a plain window: {launched}");
    }
    assert!(!sent.lines().any(|l| l.contains("\"op\":\"control\"")), "no hold on a page that doesn't exist now: {sent}");

    // Done: the window closes, the browser opens again on the same profile, back at the page,
    // and its member carries on, told where it is.
    let before = calls(&recorded).len();
    handle.send(Command::BrowserControl { lane: "acme/pm".into(), take: false });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::BrowserWindow { lane, open: false, .. } if lane == "acme/pm")), "{seen:?}");
    assert!(seen.iter().any(|e| matches!(e, Event::BrowserControl { lane, by: None, .. } if lane == "acme/pm")), "{seen:?}");
    let sent = std::fs::read_to_string(&ops).unwrap_or_default();
    let resumed = sent.find("\"op\":\"resume\"").unwrap_or_else(|| panic!("resumed: {sent}"));
    assert!(resumed < sent.rfind("\"op\":\"goto\"").unwrap_or(0), "resumed, then taken back to the page: {sent}");
    let all = calls(&recorded);
    assert_eq!(all.len(), before + 1, "one turn, without the person typing a word");
    let prompt = arg(all.last().unwrap(), "-p").unwrap();
    assert!(prompt.contains("pressed Done") && prompt.contains(why) && prompt.contains(url), "{prompt}");
}

#[tokio::test]
async fn a_sign_in_the_person_finishes_in_their_own_chrome_window_is_recorded_kept_and_offered_to_save() {
    // The real path on a Mac: the shared host Chrome, the person's own window on its profile.
    unsafe { std::env::set_var("EQUIPE_VAULT_IN_MEMORY", "1") };
    let repo = repo();
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let launches = fake_plain_chrome(&home);
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "backend")).await;
    handle.browser_hub().await.unwrap().screen(true);
    handle.send(Command::BrowserNewTab { url: None, profile: None });
    for _ in 0..400 {
        if std::fs::read_to_string(&ops).unwrap_or_default().contains("\"op\":\"newtab\"") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let url = "https://erp.example/home";
    let said = tool(&handle, "backend", "show_my_browser", serde_json::json!({ "url": url, "why": "Sign in to the ERP" })).await;
    assert!(said.text.contains("normal Chrome window"), "{said:?}");
    for _ in 0..400 {
        if !std::fs::read_to_string(&launches).unwrap_or_default().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(std::fs::read_to_string(&launches).unwrap_or_default().contains("--profile-directory="), "the members' own profile");
    // The person signs in there and presses Done: the browser comes back on the ERP, past its sign-in.
    handle.send(Command::BrowserControl { lane: "acme/backend".into(), take: false });
    let seen = until(&mut events, |e| matches!(e, Event::LoginOffered { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::LoginOffered { offer } if offer.site == "erp.example")), "saving the login is offered once: {seen:?}");
    let db = equipe_core::journal::squad_dir(&home, "acme").join("squad.db");
    let rows = equipe_core::logins::read(&db, 0).unwrap();
    assert!(
        rows.iter().any(|r| r.kind == equipe_core::logins::Kind::SignedIn && r.site == "erp.example" && r.member == "backend" && r.by.as_deref() == Some("person")),
        "{rows:?}"
    );
    assert_eq!(equipe_core::logins::summarize(&rows).signed_in, 1, "`equipe logins stats` counts it");
    // Its cookies are asked of the profile's Chrome, to keep for every squad.
    let line = host_line(&ops, |l| l.contains("\"op\":\"collect\"")).await;
    assert!(line.contains("erp.example"), "{line}");
}

/// A ticket's run hands its member's browser to the person for a sign-in
/// (every lane shares the member's sign-ins). When they press Done, the run
/// that asked carries on — never the member's own conversation, which knows
/// nothing of the ticket: one such turn once handed a ticket back with
/// nothing to go on.
#[tokio::test]
async fn a_run_that_handed_the_browser_over_carries_on_when_the_person_is_done() {
    let repo = repo();
    // The run's first turn takes a moment: it hands the browser over meanwhile.
    let turn = format!("case \"$2\" in *\"You're on T-1\"*) sleep 2;; esac\n{}", answering("ok"));
    let (claude, recorded) = recording_claude(&turn);
    let home = squad_home(&[&repo]);
    let (npx, _ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    handle.browser_hub().await.unwrap().screen(true);
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Check the ERP's events", "body": "-", "owner": "backend" })).await;
    let run = run_in(&until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await, 2);
    let said = tool_on(&handle, "backend", 1, "show_my_browser", serde_json::json!({ "url": "https://erp.example/login", "why": "Sign in to the ERP" })).await;
    assert!(!said.is_error && said.text.contains("browser panel"), "{said:?}");
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    let before = calls(&recorded).len();
    handle.send(Command::BrowserControl { lane: "acme/backend".into(), take: false });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let ended: Vec<u64> = seen.iter().filter_map(|e| if let Event::TurnEnded { session, .. } = e { Some(*session) } else { None }).collect();
    assert_eq!(ended, [run], "the run carried on, not the member's own conversation: {seen:#?}");
    let all = calls(&recorded);
    assert!(all.len() > before, "a turn of the run's");
    let prompt = arg(&all[before], "-p").unwrap();
    assert!(prompt.contains("pressed Done") && prompt.contains("Sign in to the ERP"), "{prompt}");
}

#[tokio::test]
async fn a_sign_in_hand_off_without_chrome_goes_to_the_panel_and_says_why() {
    let repo = repo();
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    std::fs::create_dir_all(home.join("browser")).unwrap();
    std::fs::write(home.join("browser").join("handoff"), "window\n").unwrap();
    // Chrome named, and not there.
    std::fs::write(home.join("browser").join("plain-chrome"), "/nonexistent/Google Chrome\n").unwrap();
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.browser_hub().await.unwrap().screen(true);

    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://auth.openai.com/log-in", "why": "Sign in" })).await;
    assert!(!said.is_error && said.text.contains("browser panel"), "{said:?}");
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::Notice { text, .. } if text.contains("Chrome isn't installed") && text.contains("browser panel"))), "{seen:?}");
    assert!(!seen.iter().any(|e| matches!(e, Event::BrowserWindow { .. })));
    assert!(!std::fs::read_to_string(&ops).unwrap_or_default().contains("suspend"), "its automated browser was never closed");
}

fn cookie(name: &str, domain: &str) -> equipe_core::protocol::HandoffCookie {
    equipe_core::protocol::HandoffCookie { name: name.into(), value: "v-secret".into(), domain: domain.into(), path: "/".into(), expires: None, secure: true, http_only: true, same_site: Some("Lax".into()) }
}

#[tokio::test]
async fn a_sign_in_view_on_a_remote_screen_hands_its_scoped_cookies_to_the_members_browser_and_the_member_carries_on() {
    let repo = repo();
    let (claude, recorded) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    // The setting is on (`window`: the person's own window, here a view of their screen).
    let _ = fake_plain_chrome(&home);
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    // The app, on another Mac, with a panel that can open a sign-in view.
    let hub = handle.browser_hub().await.unwrap();
    hub.screen(true);
    hub.web_view(true);
    let sent = || std::fs::read_to_string(&ops).unwrap_or_default();

    // Cookies from a screen with no hand-off under way (a stale view after a restart) go nowhere.
    handle.send(Command::BrowserCookies { lane: "acme/pm".into(), hosts: vec!["chatgpt.com".into()], cookies: vec![cookie("stale", "chatgpt.com")], failed: false });

    let url = "https://chatgpt.com/auth/login";
    let why = "Sign in to ChatGPT";
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": url, "why": why })).await;
    assert!(!said.is_error && said.text.contains("sign-in view") && said.text.contains("carry on by yourself"), "{said:?}");
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::BrowserWindow { lane, open: true, view: Some(v), .. } if lane == "acme/pm" && v.url == url && v.site == "chatgpt.com")),
        "the screen is asked for a view at the page: {seen:?}"
    );
    assert!(seen.iter().any(|e| matches!(e, Event::BrowserControl { lane, by: Some(_), why: Some(w), .. } if lane == "acme/pm" && w == why)), "{seen:?}");

    // No Chrome window, no suspension of the member's browser: nothing of the daemon's Mac is touched.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!sent().contains("\"op\":\"suspend\""), "{}", sent());

    // The person signed in (through auth.openai.com); the view sends what it holds, and Done.
    let before = calls(&recorded).len();
    handle.send(Command::BrowserCookies {
        lane: "acme/pm".into(),
        hosts: vec!["auth.openai.com".into(), "chatgpt.com".into()],
        cookies: vec![cookie("session", "chatgpt.com"), cookie("auth", ".auth.openai.com"), cookie("tracker", ".doubleclick.net"), cookie("google", ".google.com")],
        failed: false,
    });
    handle.send(Command::BrowserControl { lane: "acme/pm".into(), take: false });
    let seen = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::BrowserWindow { lane, open: false, challenged: false, .. } if lane == "acme/pm")), "{seen:?}");
    assert!(seen.iter().any(|e| matches!(e, Event::BrowserControl { lane, by: None, .. } if lane == "acme/pm")), "{seen:?}");
    let sent = sent();
    let line = sent.lines().find(|l| l.contains("\"op\":\"cookies\"")).unwrap_or_else(|| panic!("cookies went to the host: {sent}"));
    assert!(line.contains("\"session\"") && line.contains("\"auth\"") && line.contains(url), "{line}");
    assert!(!line.contains("tracker") && !line.contains("doubleclick") && !line.contains("google") && !line.contains("stale"), "only the sign-in's sites: {line}");
    assert_eq!(sent.matches("\"op\":\"cookies\"").count(), 1, "the stale ones went nowhere, nor did a replay");
    let all = calls(&recorded);
    assert_eq!(all.len(), before + 1, "one turn, without the person typing a word");
    let prompt = arg(all.last().unwrap(), "-p").unwrap();
    assert!(prompt.contains("pressed Done") && prompt.contains(why) && prompt.contains(url), "{prompt}");
    assert!(!prompt.contains("v-secret"), "a cookie's value never reaches a member");
}

#[tokio::test]
async fn a_sign_in_the_person_made_where_no_member_could_watch_is_seen_through_when_the_browser_comes_back() {
    unsafe { std::env::set_var("EQUIPE_VAULT_IN_MEMORY", "1") };
    let repo = repo();
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let _ = fake_plain_chrome(&home);
    let (npx, _ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let hub = handle.browser_hub().await.unwrap();
    hub.screen(true);
    hub.web_view(true);
    // The person signs in in a sign-in view — no member's tab sees it — and presses Done.
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://erp.example/home", "why": "Sign in to the ERP" })).await;
    assert!(said.text.contains("sign-in view"), "{said:?}");
    let _ = until(&mut events, |e| matches!(e, Event::BrowserWindow { open: true, .. })).await;
    handle.send(Command::BrowserCookies { lane: "acme/pm".into(), hosts: vec!["erp.example".into()], cookies: vec![cookie("erp_session", "erp.example")], failed: false });
    handle.send(Command::BrowserControl { lane: "acme/pm".into(), take: false });
    // pm's page is back on the ERP, past its sign-in: a sign-in finished, on the record as the person's.
    let db = equipe_core::journal::squad_dir(&home, "acme").join("squad.db");
    let mut finished = false;
    for _ in 0..200 {
        let rows = equipe_core::logins::read(&db, 0).unwrap_or_default();
        if rows.iter().any(|r| r.kind == equipe_core::logins::Kind::SignedIn && r.site == "erp.example" && r.member == "pm" && r.by.as_deref() == Some("person")) {
            finished = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(finished, "{:?}", equipe_core::logins::read(&db, 0));
}

/// The Atinum squad's 2026-11-19 Google asks: the person was asked, signed in,
/// and nothing was written — the watch after the hand-back had ended, or the
/// daemon had been restarted for an update since. The ask stands open on the
/// record, so the member's page past Google's sign-in, whenever it is seen,
/// is the finish: on the record as the person's, and kept.
#[tokio::test]
async fn a_google_ask_the_record_left_open_is_finished_by_its_members_page_past_the_sign_in_after_a_restart() {
    unsafe { std::env::set_var("EQUIPE_VAULT_IN_MEMORY", "1") };
    let repo = repo();
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let asked = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 20 * 60;
    let journal = Journal::for_squad(&home, "acme").unwrap();
    for row in [
        equipe_core::logins::Entry::new(asked, "accounts.google.com", "pm", equipe_core::logins::Kind::Card, Some(equipe_core::logins::Cause::SessionExpired), None),
        equipe_core::logins::Entry::new(asked + 2, "accounts.google.com", "pm", equipe_core::logins::Kind::FillFailed, None, Some(equipe_core::logins::BY_EQUIPE)),
        equipe_core::logins::Entry::new(asked + 60, "accounts.google.com", "pm", equipe_core::logins::Kind::Handoff, Some(equipe_core::logins::Cause::SessionExpired), None),
    ] {
        journal.record_login(&row).unwrap();
    }
    drop(journal);
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.browser_hub().await.unwrap().screen(true);
    // A hand-over that says nothing of a sign-in (no ask of its own), on a page past Google's: the person is done, the browser comes back.
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://console.cloud.google.com/home", "why": "Look at the console" })).await;
    assert!(!said.is_error, "{said:?}");
    handle.send(Command::BrowserControl { lane: "acme/pm".into(), take: false });
    let db = equipe_core::journal::squad_dir(&home, "acme").join("squad.db");
    let mut rows = Vec::new();
    for _ in 0..200 {
        rows = equipe_core::logins::read(&db, 0).unwrap_or_default();
        if rows.iter().any(|r| r.kind == equipe_core::logins::Kind::SignedIn) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        rows.iter().any(|r| r.kind == equipe_core::logins::Kind::SignedIn && r.site == "accounts.google.com" && r.member == "pm" && r.by.as_deref() == Some("person")),
        "{rows:?}"
    );
    // Kept for the squads sharing the browser, and recorded once.
    let line = host_line(&ops, |l| l.contains("\"op\":\"collect\"") && l.contains("accounts.google.com")).await;
    assert!(line.contains("accounts.google.com"), "{line}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rows = equipe_core::logins::read(&db, 0).unwrap();
    assert_eq!(rows.iter().filter(|r| r.kind == equipe_core::logins::Kind::SignedIn).count(), 1, "{rows:?}");
}

#[tokio::test]
async fn a_sign_in_from_a_view_the_site_doesnt_take_goes_on_in_the_members_own_browser_and_that_site_skips_the_view_after() {
    let repo = repo();
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let _ = fake_plain_chrome(&home);
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "backend")).await;
    let hub = handle.browser_hub().await.unwrap();
    hub.screen(true);
    hub.web_view(true);
    // A site that ties its session to the browser that made it: still asking once the view's cookies went in.
    let url = "https://chat.example/login?still-asks";
    let said = tool(&handle, "backend", "show_my_browser", serde_json::json!({ "url": url, "why": "Sign in to the chat" })).await;
    assert!(said.text.contains("sign-in view"), "{said:?}");
    let _ = until(&mut events, |e| matches!(e, Event::BrowserWindow { open: true, .. })).await;
    handle.send(Command::BrowserCookies { lane: "acme/backend".into(), hosts: vec!["chat.example".into()], cookies: vec![cookie("chat_d", "chat.example")], failed: false });
    handle.send(Command::BrowserControl { lane: "acme/backend".into(), take: false });
    // Not handed back to the member: its own browser goes into the person's hands, said plainly.
    let seen = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("didn't hold"))).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::TurnEnded { .. })), "the member isn't told to carry on yet: {seen:?}");
    let line = host_line(&ops, |l| l.contains("\"op\":\"control\"") && l.contains("\"by\":\"person\"")).await;
    assert!(line.contains("acme/backend"), "{line}");
    assert!(std::fs::read_to_string(home.join("browser").join("view-no-carry")).unwrap_or_default().contains("chat.example"));
}

/// The line of the host's requests that matches, waited for.
async fn host_line(ops: &Path, wanted: impl Fn(&str) -> bool) -> String {
    for _ in 0..LOOKS {
        if let Some(line) = std::fs::read_to_string(ops).unwrap_or_default().lines().rev().find(|l| wanted(l)) {
            return line.to_owned();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no such request to the host: {}", std::fs::read_to_string(ops).unwrap_or_default());
}

#[tokio::test]
async fn a_sign_in_made_once_is_kept_for_the_squad_put_back_into_every_browser_and_asked_again_only_when_the_site_ends_it() {
    // The kept sign-ins' key goes to a secret store in memory: never the Keychain.
    unsafe { std::env::set_var("EQUIPE_VAULT_IN_MEMORY", "1") };
    let repo = repo();
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let _ = fake_plain_chrome(&home);
    let (npx, ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "qa")).await;
    add(&handle, &mut events, 3, member(&repo, "backend")).await;
    let hub = handle.browser_hub().await.unwrap();
    hub.screen(true);
    hub.web_view(true);
    let sent = || std::fs::read_to_string(&ops).unwrap_or_default();
    // Kept in the store every squad on the machine shares.
    let kept = equipe_core::signin_store::path(&home, equipe_core::signin_store::SHARED);

    // pm hands its browser over; the person signs in to the app through Google in the view, and Done.
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://app.example/login", "why": "Sign in to the app" })).await;
    assert!(said.text.contains("sign-in view"), "{said:?}");
    let _ = until(&mut events, |e| matches!(e, Event::BrowserWindow { open: true, .. })).await;
    handle.send(Command::BrowserCookies {
        lane: "acme/pm".into(),
        hosts: vec!["accounts.google.com".into(), "app.example".into()],
        // A session cookie (no expiry), and Google's `__Host-` one with the dot the web view gives every domain.
        cookies: vec![cookie("app_session", ".app.example"), cookie("__Host-GAPS", ".accounts.google.com"), cookie("SID", ".google.com")],
        failed: false,
    });
    handle.send(Command::BrowserControl { lane: "acme/pm".into(), take: false });
    let line = host_line(&ops, |l| l.contains("\"op\":\"cookies\"") && l.contains("acme/pm")).await;
    assert!(line.contains("\"domain\":\"accounts.google.com\"") && !line.contains("\".accounts.google.com\""), "a `__Host-` cookie goes in host-only, or Chrome refuses the lot: {line}");
    for _ in 0..200 {
        if kept.is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sealed = String::from_utf8_lossy(&std::fs::read(&kept).expect("kept for the squad")).into_owned();
    assert!(!sealed.contains("v-secret") && !sealed.contains("app_session") && !sealed.contains("app.example"), "sealed: no value, no name, no site");

    // qa needs the app too: the kept sign-in goes into its browser and its page loads again — the person isn't asked.
    let said = tool(&handle, "qa", "show_my_browser", serde_json::json!({ "url": "https://app.example/dashboard", "why": "Sign in to the app" })).await;
    assert!(!said.is_error && said.text.contains("equipe keeps that sign-in") && !said.text.contains("sign-in view"), "{said:?}");
    assert!(!said.text.contains("v-secret"), "a value never reaches a member");
    let line = host_line(&ops, |l| l.contains("\"op\":\"cookies\"") && l.contains("acme/qa")).await;
    assert!(line.contains("app_session") && line.contains("__Host-GAPS") && line.contains("https://app.example/dashboard"), "{line}");
    assert!(line.contains("\"missing\":true"), "only what its Chrome lacks, never over a fresher cookie: {line}");

    // The host's Chrome goes away; the next browser starts it again, and the kept sign-ins go back in —
    // the session's own too, which a clean exit of Chrome drops.
    assert_eq!(sent().matches("\"op\":\"restore\"").count(), 0, "the Chrome that took the sign-in holds it: nothing to put back");
    assert!(hub.op(&serde_json::json!({ "op": "exit" })));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let said = tool(&handle, "backend", "show_my_browser", serde_json::json!({ "url": "https://other.example/", "why": "Sign in to the other site" })).await;
    assert!(said.text.contains("sign-in view"), "nothing kept for that site: the person is asked: {said:?}");
    let line = host_line(&ops, |l| l.contains("\"op\":\"restore\"")).await;
    assert!(line.contains("app_session") && line.contains("\"expires\":null") && line.contains("__Host-GAPS"), "{line}");

    // qa's page still asks: the site ended that sign-in. Now — once — the person is asked, and it is kept no more.
    let said = tool(&handle, "qa", "show_my_browser", serde_json::json!({ "url": "https://app.example/dashboard", "why": "The saved sign-in no longer works" })).await;
    assert!(said.text.contains("sign-in view"), "{said:?}");
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": "https://app.example/", "why": "Sign in to the app" })).await;
    assert!(!said.text.contains("equipe keeps that sign-in"), "the ended sign-in isn't tried again: {said:?}");
}

#[tokio::test]
async fn a_sign_in_view_whose_screen_goes_away_or_fails_falls_back_to_a_plain_chrome_window_or_the_panel() {
    let repo = repo();
    let (claude, _) = recording_claude(&answering("ok"));
    let home = squad_home(&[&repo]);
    let launches = fake_plain_chrome(&home);
    let (npx, _ops) = fake_host_npx();
    let (handle, mut events) = runtime::start(Config { npx: Some(npx), browser_host: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let hub = handle.browser_hub().await.unwrap();
    hub.screen(true);
    hub.web_view(true);
    let url = "https://chatgpt.com/auth/login";
    let said = tool(&handle, "pm", "show_my_browser", serde_json::json!({ "url": url, "why": "Sign in" })).await;
    assert!(said.text.contains("sign-in view"), "{said:?}");
    // The screen that was to take it goes away (or says it couldn't open the view): a window of its own on the daemon's Mac.
    hub.web_view(false);
    let seen = until(&mut events, |e| matches!(e, Event::BrowserWindow { open: true, view: None, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::BrowserWindow { open: false, view: None, .. })), "the view is over first: {seen:?}");
    for _ in 0..400 {
        if std::fs::read_to_string(&launches).is_ok_and(|t| t.contains(url)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(std::fs::read_to_string(&launches).unwrap_or_default().contains(url), "a plain Chrome opened at the page");
    // Cookies from the gone view are not taken.
    handle.send(Command::BrowserCookies { lane: "acme/pm".into(), hosts: vec![], cookies: vec![cookie("late", "chatgpt.com")], failed: false });
}

#[tokio::test]
async fn after_a_member_answers_the_person_their_next_message_is_guessed() {
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let turn = format!(
        "case \"$*\" in\n*no-session-persistence*) echo '{{\"type\":\"result\",\"is_error\":false,\"result\":\"yes, tidy them\"}}' ;;\n*)\n{}\n;;\nesac",
        answering("Done. Shall I tidy the other pages too?")
    );
    let (claude, recorded) = recording_claude(&turn);
    let (handle, mut events) = runtime::start(Config { suggest: true, ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&cwd, "frontend")).await;

    handle.send(Command::Submit { session: 1, text: "fix the button".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::Suggestion { .. })).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::Suggestion { session: 1, text } if text == "yes, tidy them")),
        "{seen:?}"
    );
    // The guess reads the end of the conversation, not the member's own one.
    let guess = &calls(&recorded)[1];
    assert_eq!(arg(guess, "--model"), Some("haiku"));
    assert_eq!(arg(guess, "--resume"), None);
    let prompt = arg(guess, "-p").unwrap();
    assert!(prompt.contains("[person] fix the button"), "{prompt}");
    assert!(prompt.contains("[frontend] Done. Shall I tidy the other pages too?"), "{prompt}");
    // And it isn't part of the conversation.
    let snapshot = handle.snapshot("acme").await;
    assert!(!snapshot.suggestions_off);

    // Turned off, none is guessed.
    handle.send(Command::Suggestions { squad: "acme".into(), on: false });
    handle.send(Command::Submit { session: 1, text: "and the footer".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(calls(&recorded).len(), 3, "the turn, its guess, the next turn");
    assert!(handle.snapshot("acme").await.suggestions_off);
}

// ── the person's own hand on the board ──

fn draft(title: &str, assignee: Option<&str>) -> TicketDraft {
    TicketDraft { title: title.into(), body: "- [ ] it works".into(), assignee: assignee.map(Into::into), ..Default::default() }
}

fn error_text(events: &[Event]) -> String {
    match events.last() {
        Some(Event::Error { message, .. }) => message.clone(),
        other => panic!("not an error: {other:?}"),
    }
}

fn notice_to(events: &[Event], session: u64) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Notice { undo: None, session: s, text } if *s == session => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_ticket_for_an_old_engineer_role_goes_to_the_software_engineer() {
    // A squad made after the one-builder change has an `engineer`; platform signals, older PMs and screens still say
    // `frontend` or `backend` (children-targeti-b80x, 2026-11-30: "No one called frontend on the squad").
    let cwd = scratch("cwd");
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    add(&handle, &mut events, 2, member(&cwd, "engineer")).await;
    let refused = |e: &Event| matches!(e, Event::Error { session: None, .. });
    handle.send(Command::CreateTicket { squad: "acme".into(), draft: draft("Fix the form", Some("frontend")) });
    // Made, and taken up by the engineer (in a run of its own).
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::InProgress) || refused(e)).await;
    assert!(!seen.iter().any(refused), "{seen:#?}");
    handle.send(Command::CreateTicket { squad: "acme".into(), draft: draft("Speed up the API", Some("backend")) });
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2) || refused(e)).await;
    assert!(!seen.iter().any(refused), "{seen:#?}");
    // A role nobody holds is still refused.
    handle.send(Command::CreateTicket { squad: "acme".into(), draft: draft("Logo", Some("designer")) });
    assert_eq!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await), "No one called designer on the squad.");
}

#[tokio::test]
async fn the_person_writes_a_ticket_its_owner_takes_it_and_the_pm_hears_with_its_next_message() {
    let cwd = scratch("cwd");
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    add(&handle, &mut events, 2, member(&cwd, "qa")).await;

    let empty = TicketDraft { title: "  ".into(), ..Default::default() };
    handle.send(Command::CreateTicket { squad: "acme".into(), draft: empty });
    assert_eq!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await), "A ticket needs a title.");
    handle.send(Command::CreateTicket { squad: "acme".into(), draft: draft("Test plan", Some("designer")) });
    assert_eq!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await), "No one called designer on the squad.");

    let plan = TicketDraft { priority: Priority::High, ..draft("Test plan", Some("qa")) };
    handle.send(Command::CreateTicket { squad: "acme".into(), draft: plan });
    let seen = until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(2), ticket: 1, .. })).await;
    let made = ticket_changed(&seen).into_iter().next().unwrap();
    assert_eq!((made.status, made.created_by.as_str(), made.priority, made.owner.as_deref()), (TicketStatus::Todo, "you", Priority::High, Some("qa")));
    assert!(made.updated_at.is_some());
    assert!(notice_to(&seen, 1).contains(&"You put T-1 on the board for qa · Test plan.".to_owned()), "{seen:#?}");

    // With no owner, the PM is asked to give it one — with its next message.
    handle.send(Command::CreateTicket { squad: "acme".into(), draft: draft("Release notes", None) });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2)).await;
    handle.send(Command::Submit { session: 1, text: "what's next?".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let prompt = calls(&recorded).into_iter().filter_map(|c| arg(&c, "-p").map(str::to_owned)).find(|p| p.contains("what's next?")).unwrap();
    assert!(prompt.contains("The person put T-1 on the board for qa, high priority: Test plan."), "{prompt}");
    assert!(prompt.contains("The person put T-2 on the board, with no owner yet: Release notes. Give it one"), "{prompt}");
}

#[tokio::test]
async fn the_persons_edits_are_checked_then_told_to_the_pm_and_the_members_concerned() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    add(&handle, &mut events, 2, member(&cwd, "qa")).await;
    add(&handle, &mut events, 3, member(&cwd, "data")).await;
    // Nobody on the squad designs: these wait.
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Logo", "body": "-", "owner": "designer" })).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Icons", "body": "-", "owner": "designer", "depends_on": [1] })).await;
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2)).await;
    let edit = |ticket: u32, changes: TicketEdit| Command::EditTicket { squad: "acme".into(), ticket, changes };

    handle.send(edit(1, TicketEdit { depends_on: Some(vec![2]), ..Default::default() }));
    assert_eq!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await), "That would make a loop of waiting: T-1 → T-2 → T-1.");
    handle.send(edit(1, TicketEdit { depends_on: Some(vec![9]), ..Default::default() }));
    assert!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await).contains("T-9"));
    handle.send(edit(1, TicketEdit { assignee: Some(Some("frontend".into())), ..Default::default() }));
    assert_eq!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await), "No one called frontend on the squad.");
    handle.send(edit(2, TicketEdit { project: Some(Some("/nowhere".into())), ..Default::default() }));
    assert!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await).contains("no project"));

    // Title, priority and owner at once: one change, saved, and told.
    let changes = TicketEdit { title: Some("Brand logo".into()), priority: Some(Priority::Urgent), assignee: Some(Some("qa".into())), ..Default::default() };
    handle.send(edit(1, changes));
    let seen = until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(2), ticket: 1, .. })).await;
    let changed = ticket_changed(&seen).into_iter().next().unwrap();
    assert_eq!((changed.title.as_str(), changed.priority, changed.owner.as_deref()), ("Brand logo", Priority::Urgent, Some("qa")));
    let news = "You changed T-1: title “Brand logo” · priority normal → urgent · owner designer → qa";
    assert!(notice_to(&seen, 1).contains(&news.to_owned()), "the PM's conversation says so: {seen:#?}");
    assert!(notice_to(&seen, 2).contains(&news.to_owned()), "and the member it went to: {seen:#?}");
    assert!(notice_to(&seen, 3).is_empty(), "nobody else");

    // Given to someone else mid-work: its member stops, the other picks it up.
    handle.send(edit(1, TicketEdit { assignee: Some(Some("data".into())), ..Default::default() }));
    let moved = until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(3), ticket: 1, .. })).await;
    assert!(moved.iter().any(|e| matches!(e, Event::WorkEnded { of: Some(2), ticket: 1, .. })), "{moved:#?}");
    assert!(ticket_changed(&moved).iter().any(|t| t.status == TicketStatus::Todo && t.owner.as_deref() == Some("data")));
    handle.send(edit(1, TicketEdit { assignee: Some(None), ..Default::default() }));
    assert!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await).contains("being worked on"));

    // Several at once: each changed, the PM told once for all.
    handle.send(Command::EditTickets { squad: "acme".into(), tickets: vec![1, 2], changes: TicketEdit { priority: Some(Priority::Low), ..Default::default() } });
    let batch = until(&mut events, |e| matches!(e, Event::Notice { undo: None, session: 1, text } if text.starts_with("You changed 2"))).await;
    assert_eq!(notice_to(&batch, 1), ["You changed 2 tickets: priority 2"], "one line, not one a ticket: {batch:#?}");
    assert_eq!(ticket_changed(&batch).iter().filter(|t| t.priority == Priority::Low).count(), 2);

    // Its record keeps what the person did.
    handle.send(Command::TicketHistory { squad: "acme".into(), ticket: 1 });
    let history = until(&mut events, |e| matches!(e, Event::TicketHistory { .. })).await;
    let Some(Event::TicketHistory { ticket: 1, entries, .. }) = history.last() else { panic!("{history:#?}") };
    let kinds: Vec<(&str, &str)> = entries.iter().map(|e| (e.by.as_str(), e.kind.as_str())).collect();
    assert!(kinds.contains(&("you", "edited")) && kinds.contains(&("you", "reassigned")), "{kinds:?}");
    // The read sends the ticket itself first, so a screen that missed it mends its list; a number never on the board gets its record alone.
    assert!(ticket_changed(&history).iter().any(|t| t.id == 1), "{history:#?}");
    handle.send(Command::TicketHistory { squad: "acme".into(), ticket: 99 });
    let none = until(&mut events, |e| matches!(e, Event::TicketHistory { ticket: 99, .. })).await;
    assert!(ticket_changed(&none).is_empty(), "{none:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn moving_a_ticket_means_what_its_button_would_and_the_board_order_decides_what_goes_first() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    for title in ["One", "Two", "Three"] {
        tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": title, "body": "-", "owner": "qa" })).await;
    }
    let to = |ticket: u32, status: Option<TicketStatus>, before: Option<u32>| Command::MoveTicket { squad: "acme".into(), ticket, status, before };

    // Not the person's to do by hand.
    handle.send(to(1, Some(TicketStatus::InProgress), None));
    assert!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await).contains("starts when its owner picks it up"));
    handle.send(to(1, Some(TicketStatus::Done), None));
    assert!(error_text(&until(&mut events, |e| matches!(e, Event::Error { .. })).await).contains("hasn't been handed in"));

    // T-3 first, then T-2 above T-1.
    handle.send(to(3, None, Some(1)));
    handle.send(to(2, None, Some(1)));
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.rank != 0)).await;
    let mut todo: Vec<Ticket> = handle.snapshot("acme").await.tickets;
    todo.sort_by_key(|t| (t.order_key(), t.id));
    assert_eq!(todo.iter().map(|t| t.id).collect::<Vec<_>>(), [3, 2, 1]);
    // The board's order decides what is picked up first — not priority.
    handle.send(Command::EditTicket { squad: "acme".into(), ticket: 1, changes: TicketEdit { priority: Some(Priority::Urgent), ..Default::default() } });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.priority == Priority::Urgent)).await;
    // One ticket at a time: the person's own cap ([`equipe_core::lanes::member_limit`]). A nearly used
    // up plan no longer does it by itself: the table only eases off to two in a window's last 10%.
    handle.send(Command::SetParallel { squad: "acme".into(), parallel: equipe_core::protocol::lanes::Parallel::max(1, 16) });
    until(&mut events, |e| matches!(e, Event::ParallelChanged { .. })).await;
    add(&handle, &mut events, 2, member(&cwd, "qa")).await;
    let first = until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(2), .. })).await;
    assert!(matches!(first.last(), Some(Event::WorkStarted { ticket: 3, .. })), "{first:#?}");

    // Back to a proposal, then taken on again — not done.
    handle.send(to(2, Some(TicketStatus::Proposed), None));
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Proposed)).await;
    handle.send(Command::Accept { squad: "acme".into(), ticket: 2 });
    let taken = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2)).await;
    assert_eq!(ticket_changed(&taken).pop().unwrap().status, TicketStatus::Todo, "a proposal accepted is work to do, not work done");
    // Dropped by dragging to cancelled, and brought back.
    handle.send(to(3, Some(TicketStatus::Cancelled), None));
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 3 && ticket.status == TicketStatus::Cancelled)).await;
    handle.send(to(3, Some(TicketStatus::Todo), None));
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 3 && ticket.status == TicketStatus::Todo)).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn a_persons_comment_reaches_the_member_on_it_or_waits_for_its_owner_and_the_pm() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Audit", "body": "-", "owner": "qa" })).await;
    handle.send(Command::CommentTicket { squad: "acme".into(), ticket: 1, text: "check the login page too".into() });
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(notice_to(&seen, 1).contains(&"You commented on T-1: check the login page too".to_owned()));
    let Some(Event::TicketHistory { entries, .. }) = seen.iter().find(|e| matches!(e, Event::TicketHistory { .. })) else { panic!("{seen:#?}") };
    assert_eq!(entries.last().map(|e| (e.kind.as_str(), e.text.as_str())), Some(("comment", "check the login page too")));
    // On it: the member reads it as the person talking to it.
    add(&handle, &mut events, 2, member(&cwd, "qa")).await;
    let run = run_in(&until(&mut events, |e| matches!(e, Event::WorkStarted { of: Some(2), .. })).await, 2);
    handle.send(Command::CommentTicket { squad: "acme".into(), ticket: 1, text: "and the footer".into() });
    // Into the ticket's run, never the member's own conversation.
    let said = until(&mut events, |e| matches!(e, Event::SteerQueued { session, .. } | Event::MessageQueued { session, .. } if *session == run)).await;
    assert!(said.iter().any(|e| matches!(e, Event::SteerQueued { text, .. } | Event::MessageQueued { text, .. } if text == "[T-1] and the footer")), "{said:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_desktop_is_only_for_members_the_person_turned_it_on_for() {
    let (claude, recorded) = recording_claude(&answering("ok"));
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&cwd, "frontend")).await;
    let desktop = |member: &str| ToolCall { run: None, squad: "acme".into(), member: member.into(), name: "screenshot".into(), arguments: serde_json::json!({}) };
    let servers = |call: &[String]| -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(arg(call, "--mcp-config").unwrap()).unwrap()["mcpServers"].clone()
    };

    // Off by default: no tools, and a call made anyway is refused.
    handle.send(Command::Submit { session: 1, text: "go".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(servers(&calls(&recorded)[0]).get("desktop").is_none());
    let refused = handle.desktop(desktop("frontend")).await;
    assert!(refused.is_error && refused.text.contains("off for frontend"), "{}", refused.text);

    // Turned on: the next turn has them, and a call goes on to the helper — not installed here.
    Journal::for_squad(&home, "acme").unwrap().set_desktop("frontend", true).unwrap();
    handle.send(Command::Submit { session: 1, text: "go".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let call = calls(&recorded).pop().unwrap();
    if cfg!(target_os = "macos") {
        let args: Vec<String> = servers(&call)["desktop"]["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_owned()).collect();
        assert_eq!(&args[..3], ["mcp", "--server", "desktop"]);
        assert!(call.iter().any(|a| a == "mcp__desktop"), "used without asking in auto: {call:?}");
    }
    let helper = handle.desktop(desktop("frontend")).await;
    assert!(helper.is_error && helper.text.contains("equipe desktop setup"), "{}", helper.text);
    assert!(handle.desktop(desktop("nobody")).await.text.contains("off for nobody"));
}

#[tokio::test]
async fn only_qa_and_mobile_get_the_phone_and_only_in_a_squad_with_a_mobile_app() {
    let servers = |call: &[String]| -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(arg(call, "--mcp-config").unwrap()).unwrap()["mcpServers"].clone()
    };
    let phone = |member: &str| ToolCall { run: None, squad: "acme".into(), member: member.into(), name: "look".into(), arguments: serde_json::json!({}) };
    for mobile in [false, true] {
        let (claude, recorded) = recording_claude(&answering("ok"));
        let cwd = scratch("cwd");
        if mobile {
            std::fs::create_dir_all(cwd.join("android/app")).unwrap();
            std::fs::write(cwd.join("android/app/build.gradle"), "apply plugin: 'com.android.application'\n").unwrap();
        }
        let home = squad_home(&[&cwd]);
        let (handle, mut events) = runtime::start(with_tools(&claude, &home));
        add(&handle, &mut events, 1, member(&cwd, "qa")).await;
        add(&handle, &mut events, 2, member(&cwd, "frontend")).await;
        for session in [1, 2] {
            handle.send(Command::Submit { session, text: "go".into(), about: None });
            until(&mut events, |e| matches!(e, Event::TurnEnded { session: s, .. } if *s == session)).await;
        }
        let turns = calls(&recorded);
        let (qa, frontend) = (&turns[turns.len() - 2], &turns[turns.len() - 1]);
        assert!(servers(frontend).get("phone").is_none(), "a frontend member never gets the phone");
        assert!(!frontend.iter().any(|a| a == "mcp__phone"));
        if mobile {
            let args: Vec<String> = servers(qa)["phone"]["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_owned()).collect();
            assert_eq!(&args[..3], ["mcp", "--server", "phone"]);
            assert!(qa.iter().any(|a| a == "mcp__phone"), "the ticket's own device: used without asking");
            // At the desk, with no ticket: a device is a ticket's, so nothing is started.
            let desk = handle.phone(phone("qa")).await;
            assert!(desk.is_error && desk.text.contains("ticket"), "{}", desk.text);
        } else {
            assert!(servers(qa).get("phone").is_none(), "no mobile app: QA is told and given exactly what it was");
            assert!(!qa.iter().any(|a| a == "mcp__phone"));
        }
        let refused = handle.phone(phone("frontend")).await;
        assert!(refused.is_error && refused.text.contains("QA and mobile"), "{}", refused.text);
        handle.shutdown().await;
    }
}

#[tokio::test]
async fn only_a_designer_gets_equipe_designs_tools_and_only_when_it_is_installed() {
    let servers = |call: &[String]| -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(arg(call, "--mcp-config").unwrap()).unwrap()["mcpServers"].clone()
    };
    let bin = scratch("bin");
    let design = bin.join("equipe-design");
    std::fs::write(&design, "#!/bin/sh\n").unwrap();
    for (path, installed) in [(Some(std::env::join_paths([scratch("empty"), bin.clone()]).unwrap()), true), (Some(scratch("empty").into_os_string()), false), (None, false)] {
        let (claude, recorded) = recording_claude(&answering("ok"));
        let cwd = scratch("cwd");
        let (handle, mut events) = runtime::start(Config { design_path: path, ..with_tools(&claude, &squad_home(&[&cwd])) });
        add(&handle, &mut events, 1, member(&cwd, "designer")).await;
        add(&handle, &mut events, 2, member(&cwd, "frontend")).await;
        for session in [1, 2] {
            handle.send(Command::Submit { session, text: "go".into(), about: None });
            until(&mut events, |e| matches!(e, Event::TurnEnded { session: s, .. } if *s == session)).await;
        }
        let made = calls(&recorded);
        let (designer, frontend) = (servers(&made[0]), servers(&made[1]));
        assert!(frontend.get("design").is_none(), "{frontend}");
        if installed {
            assert_eq!(designer["design"], serde_json::json!({ "type": "stdio", "command": design, "args": ["mcp"] }));
            assert!(made[0].iter().any(|a| a == "mcp__design"), "used without asking in auto: {:?}", made[0]);
        } else {
            assert!(designer.get("design").is_none(), "{designer}");
            assert!(designer.get("equipe").is_some(), "the board's tools still: {designer}");
        }
        handle.shutdown().await;
    }
}

// ── the design system ──

#[tokio::test]
async fn a_screen_asking_for_the_design_system_gets_it_and_then_what_the_designer_saves() {
    let project = repo();
    let home = squad_home(&[&project]);
    let (handle, _all) = runtime::start(config(&fake_claude(true, &answering("hi")), &home, true));
    let design = squad_home::path(&home, "acme").join("design");
    std::fs::create_dir_all(&design).unwrap();
    std::fs::write(design.join("tokens.json"), r##"{ "color": { "$type": "color", "light": { "bg": { "$value": "#F6F5F1" } }, "dark": { "bg": { "$value": "#0A0A0C" } } } }"##).unwrap();
    std::fs::write(design.join("guidelines.md"), "# Brand\n").unwrap();
    let (_, mut screen) = handle.subscribe("acme").await.unwrap();
    handle.send(Command::Design { squad: "acme".into() });
    let seen = until(&mut screen, |e| matches!(e, Event::Design { .. })).await;
    let Some(Event::Design { squad, systems, folder, taste }) = seen.last() else { unreachable!() };
    assert_eq!((squad.as_str(), folder.as_str()), ("acme", design.to_str().unwrap()));
    assert_eq!(taste.len(), 1, "the squad's, empty as yet");
    assert!(taste[0].notes.is_empty() && taste[0].project.is_none());
    assert_eq!(systems.len(), 1);
    assert_eq!(systems[0].modes, ["light", "dark"]);
    assert_eq!(systems[0].tokens[0].value_in(Some("dark")), "#0A0A0C");
    assert_eq!(systems[0].guidelines.as_deref(), Some("# Brand\n"));
    // The designer saves: the screen hears it without asking again.
    std::fs::write(design.join("tokens.json"), r##"{ "color": { "$type": "color", "bg": { "$value": "#FFFFFF" }, "accent": { "$value": "#1D4ED8" } } }"##).unwrap();
    let seen = until(&mut screen, |e| matches!(e, Event::Design { .. })).await;
    let Some(Event::Design { systems, .. }) = seen.last() else { unreachable!() };
    assert_eq!(systems[0].tokens.len(), 2);
    assert!(systems[0].modes.is_empty());
    // The person writes down a taste note: kept in the squad's memory, and the screen follows.
    let add = |text: &str| Command::Taste { squad: "acme".into(), project: None, change: equipe_core::protocol::design::TasteChange::Add { text: text.into() } };
    handle.send(add("모서리는 둥글게"));
    let seen = until(&mut screen, |e| matches!(e, Event::Design { taste, .. } if !taste.is_empty() && !taste[0].notes.is_empty())).await;
    let Some(Event::Design { taste, .. }) = seen.last() else { unreachable!() };
    assert_eq!(taste[0].notes[0].text, "모서리는 둥글게");
    assert!(squad_home::path(&home, "acme").join("memory/design-taste-notes.md").is_file());
    // Two lines: refused, in words.
    handle.send(add("둥글게\n그리고 밝게"));
    let seen = until(&mut screen, |e| matches!(e, Event::Error { .. })).await;
    let Some(Event::Error { message, .. }) = seen.last() else { unreachable!() };
    assert!(!message.is_empty() && !message.contains("taste."), "{message}");
}

#[tokio::test]
async fn a_screen_asking_for_references_gets_a_page_of_patterns_and_may_read_their_pictures_only() {
    let project = repo();
    let home = squad_home(&[&project]);
    let (handle, _all) = runtime::start(config(&fake_claude(true, &answering("hi")), &home, true));
    let refs = squad_home::path(&home, "acme").join("design/references");
    std::fs::create_dir_all(refs.join("kpi-tile")).unwrap();
    std::fs::create_dir_all(refs.join("data-table")).unwrap();
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8"/></svg>"#;
    std::fs::write(refs.join("kpi-tile/a.svg"), svg).unwrap();
    std::fs::write(refs.join("kpi-tile/notes.md"), "## Acme — Orders\n- Source: https://example.com/a (Gallery), 2026-10-02, `a.svg`\n- Take: one number\n").unwrap();
    std::fs::write(squad_home::path(&home, "acme").join("secret.svg"), svg).unwrap();
    let (_, mut screen) = handle.subscribe("acme").await.unwrap();
    handle.send(Command::DesignRefs { squad: "acme".into(), project: None, ticket: None, query: String::new(), offset: 0 });
    let seen = until(&mut screen, |e| matches!(e, Event::DesignRefs { .. })).await;
    let Some(Event::DesignRefs { total, patterns, query, offset, .. }) = seen.last() else { unreachable!() };
    assert_eq!((*total, patterns.len(), query.as_str(), *offset), (2, 2, "", 0));
    assert_eq!(patterns[1].name, "kpi-tile");
    assert_eq!(patterns[1].notes[0].host.as_deref(), Some("example.com"));
    let picture = patterns[1].pictures[0].path.clone();
    let ask = |path: &str| equipe_core::protocol::rpc::ReadImage { squad: "acme".into(), path: path.into(), max: None };
    assert_eq!(equipe_core::visuals::serve(&home, &ask(&picture), None).unwrap().mime, "image/svg+xml");
    let secret = squad_home::path(&home, "acme").join("secret.svg");
    assert!(equipe_core::visuals::serve(&home, &ask(&secret.to_string_lossy()), None).is_err(), "the rest of the squad's folder stays shut");
    handle.send(Command::DesignRefs { squad: "acme".into(), project: None, ticket: None, query: "number".into(), offset: 0 });
    let seen = until(&mut screen, |e| matches!(e, Event::DesignRefs { query, .. } if query == "number")).await;
    let Some(Event::DesignRefs { total, patterns, .. }) = seen.last() else { unreachable!() };
    assert_eq!((*total, patterns[0].name.as_str()), (1, "kpi-tile"));
}

#[tokio::test]
async fn a_design_systems_versions_come_when_asked_and_going_back_is_a_ticket_for_review() {
    let project = repo();
    let home = squad_home(&[&project]);
    let (handle, _all) = runtime::start(config(&fake_claude(true, &answering("hi")), &home, true));
    let (_, mut screen) = handle.subscribe("acme").await.unwrap();
    let folder = squad_home::path(&home, "acme");
    let design = folder.join("design");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").arg("-C").arg(&folder).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    if !folder.join(".git").exists() {
        git(&["init", "-q", "-b", "main"]);
    }
    std::fs::create_dir_all(&design).unwrap();
    std::fs::write(design.join("tokens.json"), r##"{ "color": { "$type": "color", "bg": { "$value": "#F6F5F1" } } }"##).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "designer: T-144 브랜드 가이드라인"]);
    std::fs::write(design.join("guidelines.md"), "# Brand\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "the person: guidelines"]);
    handle.send(Command::DesignVersions { squad: "acme".into(), project: None });
    let seen = until(&mut screen, |e| matches!(e, Event::DesignVersions { .. })).await;
    let Some(Event::DesignVersions { project, versions, .. }) = seen.last() else { unreachable!() };
    assert!(project.is_none());
    let said: Vec<(Option<u32>, &str)> = versions.iter().map(|v| (v.ticket, v.subject.as_str())).collect();
    assert_eq!(said, [(None, "the person: guidelines"), (Some(144), "브랜드 가이드라인")], "newest first");
    // Back to T-144's: a new ticket, nothing rewritten.
    let first = versions[1].commit.clone();
    handle.send(Command::RestoreDesign { squad: "acme".into(), project: None, commit: first[..10].to_owned() });
    let seen = until(&mut screen, |e| matches!(e, Event::TicketChanged { .. } | Event::Error { .. })).await;
    let Some(Event::TicketChanged { ticket, .. }) = seen.last() else { panic!("{:?}", seen.last()) };
    assert!(ticket.title.contains(&first[..7]) && ticket.body.contains(&first), "{ticket:?}");
    assert_eq!(ticket.kind, equipe_core::protocol::TicketKind::Task);
    assert_eq!(ticket.status, TicketStatus::Todo);
    handle.send(Command::RestoreDesign { squad: "acme".into(), project: None, commit: "0000000deadbeef".into() });
    let seen = until(&mut screen, |e| matches!(e, Event::Error { .. })).await;
    let Some(Event::Error { message, .. }) = seen.last() else { unreachable!() };
    assert!(message.contains("0000000dead"), "{message}");
}

// ── members' desktop calls: the lease, then the send gate, then the helper ──

/// A Mac whose last input the test sets (seconds ago), unlocked.
#[derive(Clone)]
struct Hands(std::sync::Arc<std::sync::Mutex<f64>>);

impl equipe_core::desktop::Probe for Hands {
    fn idle(&self) -> Option<f64> {
        Some(*self.0.lock().unwrap())
    }
    fn screen(&self) -> equipe_core::desktop::Screen {
        equipe_core::desktop::Screen::Open
    }
}

/// A desktop helper on the socket: it says the screen is `scene`, and keeps
/// every call that reached it — what would have touched the Mac.
#[derive(Clone)]
struct FakeHelper {
    scene: std::sync::Arc<std::sync::Mutex<serde_json::Value>>,
    reached: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
}

impl FakeHelper {
    fn start(home: &Path) -> FakeHelper {
        use equipe_desktop_control::helper;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        helper::ensure_token(home).unwrap();
        let listener = tokio::net::UnixListener::bind(helper::socket_path(home)).unwrap();
        let fake = FakeHelper { scene: Default::default(), reached: Default::default() };
        let serving = fake.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                tokio::io::BufReader::new(read).read_line(&mut line).await.unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let tool = request["tool"].as_str().unwrap().to_owned();
                let reply = match tool.as_str() {
                    helper::SCENE => ToolResult::ok(serving.scene.lock().unwrap().to_string()),
                    helper::CAPTURE => ToolResult {
                        text: String::new(),
                        is_error: false,
                        image: Some(equipe_core::protocol::rpc::Image { mime: "image/jpeg".into(), data: "/9hmYWtl".into() }),
                    },
                    _ => {
                        serving.reached.lock().unwrap().push((tool.clone(), request["arguments"].clone()));
                        ToolResult::ok(format!("{tool} done"))
                    }
                };
                write.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
            }
        });
        fake
    }

    fn tools(&self) -> Vec<String> {
        self.reached.lock().unwrap().iter().map(|(tool, _)| tool.clone()).collect()
    }
}

/// A squad home short enough for a socket path in it (macOS allows 104 bytes).
fn short_home(project: &Path) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let home = PathBuf::from(format!("/tmp/eq-dt-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let home = home.canonicalize().unwrap();
    squads::create(&home, "acme", project).unwrap();
    home
}

fn desktop_call(member: &str, tool: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall { run: None, squad: "acme".into(), member: member.into(), name: tool.into(), arguments }
}

/// Two members with the desktop on, a Mac nobody has touched for ten
/// minutes, and a helper showing TextEdit.
async fn at_the_desktop() -> (Handle, UnboundedReceiver<Event>, FakeHelper, std::sync::Arc<std::sync::Mutex<f64>>, PathBuf) {
    let repo = repo();
    let claude = fake_claude(true, &answering("ok"));
    let home = short_home(&repo);
    let hands = std::sync::Arc::new(std::sync::Mutex::new(600.0));
    let (handle, mut events) = runtime::start(Config { mac: Box::new(Hands(hands.clone())), ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&repo, "frontend")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    for name in ["frontend", "backend"] {
        Journal::for_squad(&home, "acme").unwrap().set_desktop(name, true).unwrap();
    }
    let helper = FakeHelper::start(&home);
    *helper.scene.lock().unwrap() = serde_json::json!({ "app": { "name": "TextEdit", "bundle_id": "com.apple.TextEdit" }, "window": "Untitled" });
    (handle, events, helper, hands, home)
}

#[tokio::test]
async fn members_take_turns_at_the_screen_and_the_person_comes_first() {
    use equipe_core::protocol::MemberRef;
    let (handle, _events, helper, hands, home) = at_the_desktop().await;
    let click = |member: &str| desktop_call(member, "click", serde_json::json!({ "x": 10, "y": 10, "app": "TextEdit" }));

    // Both click at once: one does, the other is told to wait its turn.
    let (a, b) = tokio::join!(handle.desktop(click("frontend")), handle.desktop(click("backend")));
    let (first, second) = match (a.is_error, b.is_error) {
        (false, true) => (("frontend", a), ("backend", b)),
        (true, false) => (("backend", b), ("frontend", a)),
        _ => panic!("exactly one may use the screen: {} / {}", a.text, b.text),
    };
    assert_eq!(first.1.text, "click done");
    assert!(second.1.text.starts_with(&format!("{} is using the screen; you are number 1 in line", first.0)), "{}", second.1.text);
    assert_eq!(helper.tools(), ["click"], "the one waiting reached nothing");
    // The input carries the scene it was checked against.
    assert_eq!(helper.reached.lock().unwrap()[0].1["_expect"]["app"]["name"], "TextEdit");
    // The first lets go: the one in line carries on.
    assert!(handle.desktop_release(MemberRef { squad: "acme".into(), member: first.0.into() }).await);
    assert!(!handle.desktop(click(second.0)).await.is_error);
    assert!(handle.desktop(click(first.0)).await.is_error);
    assert_eq!(helper.tools(), ["click", "click"]);

    // /desktop stop: nobody's call reaches the Mac.
    handle.send(Command::Desktop { open: false });
    let stopped = handle.desktop(click(second.0)).await;
    assert!(stopped.is_error && stopped.text.contains("/desktop stop"), "{}", stopped.text);
    assert!(handle.desktop(desktop_call(second.0, "screenshot", serde_json::json!({}))).await.is_error);
    assert_eq!(helper.tools().len(), 2);
    handle.send(Command::Desktop { open: true });

    // The person is at the Mac: looking goes ahead, clicking and typing don't.
    *hands.lock().unwrap() = 2.0;
    for (tool, args) in [
        ("click", serde_json::json!({ "x": 10, "y": 10, "app": "TextEdit" })),
        ("type_text", serde_json::json!({ "text": "hi", "app": "TextEdit" })),
        ("key", serde_json::json!({ "keys": "cmd+s" })),
    ] {
        let refused = handle.desktop(desktop_call("backend", tool, args)).await;
        assert!(refused.is_error && refused.text.contains("The person is using the Mac"), "{tool}: {}", refused.text);
    }
    for tool in ["screenshot", "elements"] {
        let looked = handle.desktop(desktop_call("backend", tool, serde_json::json!({ "app": "TextEdit" }))).await;
        assert_eq!(looked.text, format!("{tool} done"));
    }
    assert_eq!(helper.tools(), ["click", "click", "screenshot", "elements"]);
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn a_members_send_from_teams_waits_for_the_persons_yes_and_a_password_field_gets_nothing() {
    let (handle, mut events, helper, hands, home) = at_the_desktop().await;
    let teams = serde_json::json!({
        "app": { "name": "Microsoft Teams", "bundle_id": "com.microsoft.teams2" },
        "window": "Chat | Kim Minji",
        "focused": { "role": "AXTextArea", "value": "내일 회의 3시로 옮겨요" },
    });
    *helper.scene.lock().unwrap() = teams.clone();
    let call = |tool: &str, args: serde_json::Value| desktop_call("backend", tool, args);

    // The draft is written at once.
    let typed = handle.desktop(call("type_text", serde_json::json!({ "text": "내일 회의 3시로 옮겨요", "app": "Microsoft Teams" }))).await;
    assert_eq!(typed.text, "type_text done");
    let expect = helper.reached.lock().unwrap()[0].1["_expect"].clone();
    assert_eq!((&expect["window"], &expect["focused"]), (&teams["window"], &serde_json::json!({ "role": "AXTextArea" })), "a draft may still change");
    // Return without saying what it sends goes back to the member, unasked.
    let unsaid = handle.desktop(call("key", serde_json::json!({ "keys": "return" }))).await;
    assert!(unsaid.is_error && unsaid.text.contains("`why`"), "{}", unsaid.text);
    assert_eq!(helper.tools(), ["type_text"]);

    let send = || {
        let handle = handle.clone();
        let call = call("key", serde_json::json!({ "keys": "return", "why": "Kim Minji에게 회의 시간 변경 답장" }));
        tokio::spawn(async move { handle.desktop(call).await })
    };
    // A no: Return never reaches Teams.
    let waiting = send();
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(approval.action, "press return in Microsoft Teams · Chat | Kim Minji\n내일 회의 3시로 옮겨요");
    let preview = approval.preview.clone().expect("the screen, to look at");
    assert!(preview.ends_with(".jpg") && std::fs::read(&preview).unwrap() == b"\xff\xd8fake", "{preview}");
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: equipe_core::protocol::Decision::Deny, words: None, said: None });
    let answer = waiting.await.unwrap();
    assert!(answer.is_error && answer.text.contains("Not sent"), "{}", answer.text);
    assert_eq!(helper.tools(), ["type_text"]);

    // A password field takes nothing, in any app.
    *helper.scene.lock().unwrap() = serde_json::json!({
        "app": { "name": "Safari", "bundle_id": "com.apple.Safari" },
        "focused": { "role": "AXSecureTextField" },
    });
    let refused = handle.desktop(call("type_text", serde_json::json!({ "text": "hunter2", "app": "Safari" }))).await;
    assert!(refused.is_error && refused.text.contains("password"), "{}", refused.text);
    assert_eq!(helper.tools(), ["type_text"]);

    // A yes: it goes ahead — even though the person, answering, just touched the Mac.
    *helper.scene.lock().unwrap() = teams.clone();
    let waiting = send();
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(helper.tools(), ["type_text"], "nothing pressed while the person decides");
    *hands.lock().unwrap() = 1.0;
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: equipe_core::protocol::Decision::Allow, words: None, said: None });
    let answer = waiting.await.unwrap();
    assert_eq!(answer.text, "key done");
    let reached = helper.reached.lock().unwrap().clone();
    assert_eq!((reached[1].0.as_str(), &reached[1].1["_expect"]), ("key", &teams), "only on the screen it was asked about");
    // The person's hands on the Mac still hold back the members' other input.
    let held = handle.desktop(call("type_text", serde_json::json!({ "text": "다음 메시지" }))).await;
    assert!(held.is_error && held.text.contains("The person is using the Mac"), "{}", held.text);
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn headless_ref_actions_run_beside_the_person_and_other_members_and_still_meet_the_send_gate() {
    let (handle, mut events, helper, hands, home) = at_the_desktop().await;
    let call = |member: &str, tool: &str, args: serde_json::Value| desktop_call(member, tool, args);

    // frontend holds the screen for physical input; then the person starts typing.
    assert!(!handle.desktop(call("frontend", "click", serde_json::json!({ "x": 10, "y": 10, "app": "TextEdit" }))).await.is_error);
    *hands.lock().unwrap() = 0.5;
    // backend reads and acts through Accessibility all the same: no line, no waiting.
    let (read, acted) = tokio::join!(
        handle.desktop(call("backend", "snapshot", serde_json::json!({ "app": "TextEdit" }))),
        handle.desktop(call("backend", "act", serde_json::json!({ "ref": "e3", "action": "type", "text": "notes" }))),
    );
    assert_eq!((read.text.as_str(), acted.text.as_str()), ("snapshot done", "act done"));
    // Physical input still waits for its turn and for the person.
    let held = handle.desktop(call("backend", "act", serde_json::json!({ "ref": "e3", "headed": true }))).await;
    assert!(held.is_error, "{}", held.text);
    let mut reached = helper.tools();
    reached.sort();
    assert_eq!(reached, ["act", "click", "snapshot"]);
    let act = helper.reached.lock().unwrap().iter().find(|(t, _)| t == "act").unwrap().1.clone();
    assert_eq!(act["_expect"]["app"]["name"], "TextEdit", "a ref action is checked like any input");

    // In a messaging app, pressing Send by its ref asks the person, every time.
    let slack = serde_json::json!({
        "app": { "name": "Slack", "bundle_id": "com.tinyspeck.slackmacgap" },
        "window": "launch-plan (Channel) - Acme - Slack",
        "ref": "@s4k9m2qa:e74",
        "target": { "role": "AXButton", "title": "Send now" },
        "focused": { "role": "AXTextField", "value": "Moving the review to 3pm" },
        "draft_ref": "@s4k9m2qa:e70",
    });
    *helper.scene.lock().unwrap() = slack.clone();
    let unsaid = handle.desktop(call("backend", "act", serde_json::json!({ "ref": "e74" }))).await;
    assert!(unsaid.is_error && unsaid.text.contains("`why`"), "{}", unsaid.text);
    let send = {
        let handle = handle.clone();
        let call = call("backend", "act", serde_json::json!({ "ref": "e74", "why": "the review time, to #launch-plan" }));
        tokio::spawn(async move { handle.desktop(call).await })
    };
    let asked = until(&mut events, |e| matches!(e, Event::ApprovalRequested { .. })).await;
    let Some(Event::ApprovalRequested { approval, .. }) = asked.last() else { unreachable!() };
    assert_eq!(approval.action, "click \"Send now\" in Slack · launch-plan (Channel) - Acme - Slack\nMoving the review to 3pm");
    assert_eq!(helper.tools().iter().filter(|t| *t == "act").count(), 1, "nothing pressed while the person decides");
    handle.send(Command::Decide { squad: "acme".into(), approval: approval.id, decision: equipe_core::protocol::Decision::Allow, words: None, said: None });
    let answer = send.await.unwrap();
    assert_eq!(answer.text, "act done");
    let sent = helper.reached.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(sent["_asked"], true, "after a yes the helper re-reads the conversation and the draft");
    assert_eq!(sent["_expect"]["target"]["title"], "Send now");
    assert_eq!(sent["_expect"]["focused"]["value"], "Moving the review to 3pm", "the draft the person read");

    // /desktop stop: not even reading.
    handle.send(Command::Desktop { open: false });
    let stopped = handle.desktop(call("backend", "snapshot", serde_json::json!({ "app": "TextEdit" }))).await;
    assert!(stopped.is_error && stopped.text.contains("/desktop stop"), "{}", stopped.text);
    let _ = std::fs::remove_dir_all(home);
}

// ── design QA ──

/// A ticket's turn that saves a screenshot, `shot.png`, in its worktree, then works on a while.
fn screenshot_turn() -> String {
    format!("case \"$*\" in *\"You're on T-\"*) echo 'pretend png' > shot.png; echo 'pretend png' > built-390.png; sleep 2;; esac\n{}", answering("working on it"))
}

/// [`recording_claude`] with [`screenshot_turn`]'s turns held open while the
/// test holds them ([`hold_turns`], held from the start): a hand-in the test
/// makes "in the member's turn" finds the turn still running however long its
/// checks take (the risk-batch precheck runs a process before taking it),
/// instead of racing the turn's two seconds on a loaded machine.
fn held_recording_claude() -> (PathBuf, PathBuf) {
    let calls = scratch("calls");
    let hold = calls.join("hold");
    std::fs::write(&hold, "").unwrap();
    let turn = format!(
        "case \"$*\" in *\"You're on T-\"*) echo 'pretend png' > shot.png; echo 'pretend png' > built-390.png; sleep 2; i=0; while [ -e '{}' ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done;; esac\n{}",
        hold.display(),
        answering("working on it")
    );
    let record = format!("{}{turn}", RECORD_CALL.replace("{dir}", &calls.display().to_string()));
    (fake_claude(true, &record), calls)
}

/// Hold the turns of [`held_recording_claude`] (its `recorded` folder) open again.
fn hold_turns(recorded: &Path) {
    std::fs::write(recorded.join("hold"), "").unwrap();
}

/// Let the turns of [`held_recording_claude`] end.
fn release_turns(recorded: &Path) {
    let _ = std::fs::remove_file(recorded.join("hold"));
}

/// Wait until `file` exists.
async fn exists(file: &Path) {
    for _ in 0..LOOKS {
        if file.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{} never appeared", file.display());
}

/// Wait until the designer's turn on the design QA that `started` (its events, up to
/// its `WorkStarted`) has taken its pictures: the turn takes them a moment after it
/// starts, and a verdict that names them finds them only then.
async fn designer_pictures(started: &[Event]) {
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    // `screenshot_turn` writes shot.png, then built-390.png: once the last is whole, both are.
    let last = ws.path.join("built-390.png");
    for _ in 0..LOOKS {
        if std::fs::metadata(&last).is_ok_and(|m| m.len() > 0) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{} never appeared", last.display());
}

/// A squad of a PM, a frontend and a designer, with T-1 handed in by the
/// frontend as changing screens: it waits in review on design QA T-2, which
/// the designer has picked up.
/// The squad's design QA run per ticket: every screen change gets a designer's turn, precheck or not.
fn per_ticket_design_qa(home: &Path) {
    Journal::for_squad(home, "acme").unwrap().set_design_qa_mode(equipe_core::design_qa::Mode::PerTicket).unwrap();
}

async fn screens_in_design_qa(recorded: &Path, handle: &Handle, events: &mut UnboundedReceiver<Event>, site: &Path) -> Ticket {
    add(handle, events, 1, member(site, "pm")).await;
    add(handle, events, 2, member(site, "frontend")).await;
    add(handle, events, 3, member(site, "designer")).await;
    tool(handle, "pm", "create_ticket", serde_json::json!({ "title": "Settings screen", "body": "Per the spec in design/settings.md.", "owner": "frontend" })).await;
    let started = until(events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    exists(&ws.path.join("shot.png")).await;

    // With a designer on the squad, an engineer says users see the change — and shows it.
    let unseen = tool(handle, "frontend", "submit_for_review", serde_json::json!({ "summary": "Settings built.", "changes_screens": true })).await;
    assert!(unseen.is_error && unseen.text.contains("screenshot"), "{unseen:?}");
    let unchecked = tool(handle, "frontend", "submit_for_review", serde_json::json!({ "summary": "Settings built.", "changes_screens": true, "images": ["shot.png"] })).await;
    assert!(unchecked.is_error && unchecked.text.contains("missing: languages, widths, light and dark, large text"), "{unchecked:?}");
    let handed = tool(handle, "frontend", "submit_for_review", serde_json::json!({
        "summary": "Settings built.",
        "changes_screens": true,
        "images": ["shot.png"],
        "screen_checks": ["languages", "widths", "light_dark", "large_text"],
    })).await;
    assert!(!handed.is_error && handed.text.contains("designer checks"), "{handed:?}");

    // In review, held for design QA: a task for the designer, who takes it.
    let qa = until(events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    designer_pictures(&qa).await;
    let changed = ticket_changed(&qa);
    let held = changed.iter().rev().find(|t| t.id == 1).unwrap().clone();
    assert_eq!((held.status, held.design_qa), (TicketStatus::Review, Some(2)));
    let made = changed.iter().find(|t| t.id == 2).unwrap();
    assert_eq!((made.kind, made.owner.as_deref(), made.created_by.as_str()), (equipe_core::protocol::TicketKind::Task, Some("designer"), "equipe"));
    assert!(made.title.contains("T-1") && made.title.contains("Settings screen"), "{}", made.title);
    assert!(matches!(qa.last(), Some(Event::WorkStarted { of: Some(3), .. })), "{qa:#?}");
    // The person isn't told it's ready for review yet; the PM hears the designer checks it first.
    let told = text_of_notices(&qa);
    assert!(told.iter().any(|t| t.contains("checks its screens before your review")), "{told:#?}");
    assert!(!told.iter().any(|t| t.contains("handed in T-1 for your review")), "{told:#?}");

    let call = latest_call(recorded, |p| p.contains("This is design QA of T-1")).await;
    let prompt = arg(&call, "-p").unwrap();
    for part in ["Per the spec in design/settings.md.", "Settings built.", "shot.png", "finish with design_qa", "never enough to pass", "equipe design render http://localhost:", "polish"] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    // A design QA ends with a verdict, not a hand-in.
    let wrong = tool(handle, "designer", "submit_for_review", serde_json::json!({ "summary": "Looks fine." })).await;
    assert!(wrong.is_error && wrong.text.contains("design_qa"), "{wrong:?}");
    held
}

fn text_of_notices(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_design_qa_ticket_closed_by_the_designers_verdict_clears_its_lane_tmp_like_an_accept() {
    let site = repo();
    let (claude, recorded) = recording_claude(&screenshot_turn());
    let home = squad_home(&[&site]);
    per_ticket_design_qa(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    screens_in_design_qa(&recorded, &handle, &mut events, &site).await;
    let lane = home.join("tmp").join("acme").join("t2");
    std::fs::create_dir_all(&lane).unwrap();
    std::fs::write(lane.join("big.bin"), b"x").unwrap();
    let passed = tool(&handle, "designer", "design_qa", serde_json::json!({
        "verdict": "pass",
        "findings": "Matches the spec.",
        "compared": true,
        "checked": ["390", "1280", "dark"],
        "polish": ["Section gaps 40 and 48 alternate; the scale says 48"],
        "images": ["shot.png", "built-390.png"],
    })).await;
    assert!(!passed.is_error, "{passed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Done)).await;
    for _ in 0..200 {
        if !lane.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!lane.exists(), "the QA ticket's lane folder goes when the verdict closes it");
    handle.shutdown().await;
}

#[tokio::test]
async fn changed_screens_pass_design_qa_before_the_person_reviews_them() {
    let site = repo();
    let (claude, recorded) = recording_claude(&screenshot_turn());
    let home = squad_home(&[&site]);
    per_ticket_design_qa(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    screens_in_design_qa(&recorded, &handle, &mut events, &site).await;

    // On the engineer's screenshot alone, or its own one look, no pass.
    let thin = tool(&handle, "designer", "design_qa", serde_json::json!({ "verdict": "pass", "findings": "Matches the spec.", "checked": ["1280"], "images": ["shot.png"] })).await;
    assert!(thin.is_error && thin.text.contains("pictures of your own") && thin.text.contains("beside the spec"), "{thin:?}");
    let passed = tool(&handle, "designer", "design_qa", serde_json::json!({
        "verdict": "pass",
        "findings": "Matches the spec.",
        "compared": true,
        "checked": ["390", "1280", "dark"],
        "polish": ["Section gaps 40 and 48 alternate; the scale says 48"],
        "images": ["shot.png", "built-390.png"],
    })).await;
    assert!(!passed.is_error, "{passed:?}");
    let done = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Done)).await;
    let checked = ticket_changed(&done).into_iter().rev().find(|t| t.id == 1).unwrap();
    assert_eq!((checked.status, checked.design_qa), (TicketStatus::Review, None), "on to the person");
    let note = checked.note.unwrap();
    assert!(note.starts_with("Settings built.") && note.contains("Design QA by designer (T-2): passed.") && note.contains("Matches the spec."), "{note}");
    assert!(note.contains("Polish:\n1. Section gaps") && note.contains("Checked: 390, 1280, dark."), "polish reaches the person even on a pass: {note}");
    assert_eq!(checked.images.len(), 4, "the engineer's screenshots, then the designer's: {:?}", checked.images);
    assert!(checked.images[2..].iter().all(|i| i.contains("/squads/acme/home/")), "the designer's own come last: {:?}", checked.images);
    let told = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("passed the screens of T-1"))).await;
    assert!(!told.is_empty());

    // The person accepts it as any hand-in.
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Done)).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn screens_that_need_changes_go_back_to_their_engineer() {
    let site = repo();
    let (claude, recorded) = recording_claude(&screenshot_turn());
    let home = squad_home(&[&site]);
    per_ticket_design_qa(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    let held = screens_in_design_qa(&recorded, &handle, &mut events, &site).await;

    let vague = tool(&handle, "designer", "design_qa", serde_json::json!({ "verdict": "changes", "findings": "Feels off.", "checked": ["1280"] })).await;
    assert!(vague.is_error && vague.text.contains("blockers"), "{vague:?}");
    let sent = tool(&handle, "designer", "design_qa", serde_json::json!({ "verdict": "changes", "findings": "Close, one difference.", "checked": ["1280"], "blockers": ["The title is 20px; the spec says 24px."] })).await;
    assert!(!sent.is_error, "{sent:?}");
    let again = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    assert!(matches!(again.last(), Some(Event::WorkStarted { of: Some(2), workspace: Some(ws), .. }) if Some(&ws.branch) == held.branch.as_ref()), "{again:#?}");
    let qa = ticket_changed(&again).into_iter().rev().find(|t| t.id == 2).unwrap();
    assert_eq!(qa.status, TicketStatus::Done);
    let call = latest_call(&recorded, |p| p.contains("designer checked its screens and sent it back")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("The title is 20px; the spec says 24px.") && prompt.contains("fresh screenshots"), "{prompt}");
    assert!(!prompt.contains("The person sent it back"), "the designer did, not the person: {prompt}");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_person_taking_a_ticket_over_drops_its_design_qa() {
    let site = repo();
    let (claude, recorded) = recording_claude(&screenshot_turn());
    let home = squad_home(&[&site]);
    per_ticket_design_qa(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    screens_in_design_qa(&recorded, &handle, &mut events, &site).await;

    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    let done = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Done)).await;
    let changed = ticket_changed(&done);
    assert!(changed.iter().any(|t| t.id == 2 && t.status == TicketStatus::Cancelled), "{changed:#?}");
    assert_eq!(changed.iter().rev().find(|t| t.id == 1).unwrap().design_qa, None);
    handle.shutdown().await;
}

/// A stand-in for `equipe design precheck` that writes `report` as its
/// report into the folder it is given; the squad's gate set to `gate` and
/// its design QA to `mode`.
fn precheck_stand_in_for(home: &Path, mode: equipe_core::design_qa::Mode, gate: equipe_core::design_qa::GateMode, report: serde_json::Value) -> PathBuf {
    let fixture = home.join("precheck-report.json");
    std::fs::write(&fixture, report.to_string()).unwrap();
    let bin = home.join("bin").join("equipe");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    let script = format!(
        "#!/bin/sh\n[ \"$1 $2\" = \"design precheck\" ] || exit 0\nout=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = \"--out\" ] && out=\"$2\"; shift; done\nmkdir -p \"$out\" && cp '{}' \"$out/report.json\"\n",
        fixture.display()
    );
    std::fs::write(&bin, script).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let journal = Journal::for_squad(home, "acme").unwrap();
    journal.set_design_qa_gate(gate).unwrap();
    journal.set_design_qa_mode(mode).unwrap();
    bin
}

/// A precheck report: one state of `settings/main`, its picture at 390 light
/// changed or not, and `findings`.
fn precheck_report(changed: bool, findings: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "schema": 1,
        "touched": ["settings/main"],
        "conditions": ["390.light.normal"],
        "shots": [{ "key": "settings/main/default", "condition": "390.light.normal", "picture": "/tmp/settings.png",
                    "diff": { "share": if changed { 0.3 } else { 0.0 }, "changed": changed, "resized": false } }],
        "findings": findings,
    })
}

/// The squad of `screens_in_design_qa`, with T-1 handed in with changed
/// screens and its precheck stood in for by `report` under `gate`.
async fn hand_in_with_precheck(gate: equipe_core::design_qa::GateMode, report: serde_json::Value) -> (Handle, UnboundedReceiver<Event>, PathBuf, PathBuf) {
    hand_in_in_mode(equipe_core::design_qa::Mode::PerTicket, gate, report, SPEC_BODY, |_| {}).await
}

/// The body of the ticket handed in, as the per-ticket tests have it.
const SPEC_BODY: &str = "Per the spec in design/settings.md.";

/// The same with the squad's design QA in `mode`, its journal set up by `setup` first.
async fn hand_in_in_mode(mode: equipe_core::design_qa::Mode, gate: equipe_core::design_qa::GateMode, report: serde_json::Value, body: &str, setup: impl FnOnce(&Journal)) -> (Handle, UnboundedReceiver<Event>, PathBuf, PathBuf) {
    let site = repo();
    let (claude, recorded) = held_recording_claude();
    let home = squad_home(&[&site]);
    let bin = precheck_stand_in_for(&home, mode, gate, report);
    setup(&Journal::for_squad(&home, "acme").unwrap());
    let (handle, mut events) = runtime::start(Config { equipe_binary: Some(bin), ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    add(&handle, &mut events, 3, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Settings screen", "body": body, "owner": "frontend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    exists(&ws.path.join("shot.png")).await;
    let handed = tool(&handle, "frontend", "submit_for_review", serde_json::json!({
        "summary": "Settings built.",
        "changes_screens": true,
        "images": ["shot.png"],
        "screen_checks": ["languages", "widths", "light_dark", "large_text"],
    })).await;
    release_turns(&recorded);
    assert!(!handed.is_error, "{handed:?}");
    (handle, events, recorded, home)
}

#[tokio::test]
async fn in_shadow_the_designer_gets_the_precheck_report_and_what_the_gate_would_do_is_kept_beside_its_verdict() {
    use equipe_core::design_qa::GateMode;
    let (handle, mut events, recorded, home) = hand_in_with_precheck(GateMode::Shadow, precheck_report(false, serde_json::json!([]))).await;
    // Nothing changed and clean: the gate would pass it — in shadow the designer still checks, with the report.
    let qa = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    designer_pictures(&qa).await;
    let call = latest_call(&recorded, |p| p.contains("This is design QA of T-1")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("equipe's precheck already rendered") && prompt.contains("The gate would pass this without a designer turn"), "{prompt}");
    assert!(prompt.contains("don't shoot every condition"), "{prompt}");
    let run = Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap();
    assert_eq!((run.checked, run.round, run.gate.as_str(), run.precheck.as_str(), run.decision.as_deref(), run.acted), (1, 1, "shadow", "done", Some("auto_pass"), false));
    // The designer's verdict is kept beside it.
    let passed = tool(&handle, "designer", "design_qa", serde_json::json!({
        "verdict": "pass", "findings": "Matches the spec.", "compared": true, "checked": ["390", "1280", "dark"], "images": ["shot.png", "built-390.png"],
    })).await;
    assert!(!passed.is_error, "{passed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Done)).await;
    let run = Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap();
    assert_eq!((run.verdict.as_deref(), run.verdict_by.as_deref()), (Some("pass"), Some("designer")));
    handle.shutdown().await;
}

#[tokio::test]
async fn with_the_gate_on_nothing_changed_and_clean_passes_without_a_designer_turn() {
    use equipe_core::design_qa::GateMode;
    let (handle, mut events, _recorded, home) = hand_in_with_precheck(GateMode::On, precheck_report(false, serde_json::json!([]))).await;
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Done)).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })), "no designer turn");
    let told = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("precheck passed the screens of T-1"))).await;
    assert!(!told.is_empty());
    let checked = Journal::for_squad(&home, "acme").unwrap().ticket(1).unwrap().unwrap();
    assert_eq!((checked.status, checked.design_qa), (TicketStatus::Review, None), "on to the person");
    assert!(checked.note.as_deref().is_some_and(|n| n.contains("Design QA by equipe (T-2): passed.") && n.contains("Passed without a designer turn")), "{:?}", checked.note);
    let run = Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap();
    assert_eq!((run.decision.as_deref(), run.acted, run.verdict.as_deref(), run.verdict_by.as_deref()), (Some("auto_pass"), true, Some("pass"), Some("equipe")));
    handle.shutdown().await;
}

/// T-1 marked as built from the live prototype the person picked with "Use this".
fn from_picked_prototype(journal: &Journal) {
    journal.ticket_event(1, "equipe", equipe_core::design::session::APPROVED_PROTOTYPE, "http://localhost:5173/proto/b").unwrap();
}

#[tokio::test]
async fn a_screen_built_from_the_picked_prototype_passes_on_its_precheck_without_a_designer_turn() {
    use equipe_core::design_qa::{GateMode, Mode};
    // The squad's gate only in shadow, and the screen new (its picture changed): still no designer turn.
    let (handle, mut events, _recorded, home) = hand_in_in_mode(Mode::PerTicket, GateMode::Shadow, precheck_report(true, serde_json::json!([])), SPEC_BODY, from_picked_prototype).await;
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Done)).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })), "no designer turn");
    let checked = Journal::for_squad(&home, "acme").unwrap().ticket(1).unwrap().unwrap();
    assert_eq!(checked.status, TicketStatus::Review, "on to the person");
    assert!(!checked.images.is_empty(), "the built screens, one tap from the review");
    let run = Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap();
    assert_eq!((run.decision.as_deref(), run.acted, run.verdict_by.as_deref()), (Some("auto_pass"), true, Some("equipe")));
    let qa = Journal::for_squad(&home, "acme").unwrap().ticket(2).unwrap().unwrap();
    assert!(qa.note.as_deref().is_some_and(|n| n.contains("prototype the person picked") && n.contains("See the result: /tmp/settings.png") && n.contains("http://localhost:5173/proto/b")), "{:?}", qa.note);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_screen_built_from_the_picked_prototype_whose_precheck_fails_goes_to_the_designer() {
    use equipe_core::design_qa::{GateMode, Mode};
    let blocker = serde_json::json!([{ "rule": "text-clipped", "severity": "blocker", "class": "content", "key": "settings/main/default",
        "conditions": ["390.light.text-200"], "selector": "button.save", "text": "Save", "evidence": "cut short with an ellipsis (a control's label)", "new": true }]);
    let (handle, mut events, _recorded, home) = hand_in_in_mode(Mode::PerTicket, GateMode::On, precheck_report(true, blocker), SPEC_BODY, from_picked_prototype).await;
    let qa = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    assert!(!qa.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 1, .. })), "to the designer, not straight back to the engineer");
    let run = Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap();
    assert_eq!((run.decision.as_deref(), run.acted), (Some("designer"), false));
    handle.shutdown().await;
}

#[tokio::test]
async fn with_the_gate_on_a_definite_failure_goes_back_to_its_engineer_without_a_designer_turn() {
    use equipe_core::design_qa::GateMode;
    let blocker = serde_json::json!([{ "rule": "text-clipped", "severity": "blocker", "class": "content", "key": "settings/main/default",
        "conditions": ["390.light.text-200"], "selector": "button.save", "text": "Save", "evidence": "cut short with an ellipsis (a control's label)", "new": true }]);
    let (handle, mut events, recorded, home) = hand_in_with_precheck(GateMode::On, precheck_report(true, blocker)).await;
    let again = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    assert!(!again.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })), "no designer turn");
    let call = latest_call(&recorded, |p| p.contains("sent it back")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("text-clipped") && prompt.contains("button.save"), "the engineer gets what failed: {prompt}");
    let run = Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap();
    assert_eq!((run.decision.as_deref(), run.acted, run.verdict.as_deref()), (Some("send_back"), true, Some("changes")));
    handle.shutdown().await;
}

/// The squad in `mode` with `report` standing in for the precheck, T-1 started on the frontend, and its
/// `submit_for_review` answer — before any assertion on it. T-1's turn is held open
/// until the test lets it end ([`release_turns`]).
async fn submit_in_mode(mode: equipe_core::design_qa::Mode, gate: equipe_core::design_qa::GateMode, report: serde_json::Value) -> (Handle, UnboundedReceiver<Event>, PathBuf, PathBuf, ToolResult) {
    let site = repo();
    let (claude, recorded) = held_recording_claude();
    let home = squad_home(&[&site]);
    let bin = precheck_stand_in_for(&home, mode, gate, report);
    let (handle, mut events) = runtime::start(Config { equipe_binary: Some(bin), ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    add(&handle, &mut events, 3, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Settings screen", "body": SPEC_BODY, "owner": "frontend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    exists(&ws.path.join("shot.png")).await;
    let handed = tool(&handle, "frontend", "submit_for_review", serde_json::json!({
        "summary": "Settings built.",
        "changes_screens": true,
        "images": ["shot.png"],
        "screen_checks": ["languages", "widths", "light_dark", "large_text"],
    })).await;
    (handle, events, recorded, home, handed)
}

#[tokio::test]
async fn in_risk_batch_a_definite_failure_is_refused_in_the_engineers_own_turn_and_a_waiver_takes_it_to_a_light_designer_session() {
    use equipe_core::design_qa::{GateMode, Mode};
    let blocker = serde_json::json!([{ "rule": "text-clipped", "severity": "blocker", "class": "content", "key": "settings/main/default",
        "conditions": ["390.light.text-200"], "selector": "button.save", "text": "Save", "evidence": "cut short with an ellipsis (a control's label)", "new": true }]);
    let (handle, mut events, recorded, home, handed) = submit_in_mode(Mode::RiskBatch, GateMode::Shadow, precheck_report(true, blocker)).await;
    // Refused by its self-check before it was taken: answered in the same call, every finding at once, no rerun.
    assert!(handed.is_error, "{handed:?}");
    assert!(handed.text.contains("Not handed in yet") && handed.text.contains("text-clipped") && handed.text.contains("button.save") && handed.text.contains("waive_findings"), "{}", handed.text);
    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert!(journal.ticket(2).unwrap().is_none(), "no design QA ticket, no designer turn");
    let t1 = journal.ticket(1).unwrap().unwrap();
    assert_eq!(t1.status, TicketStatus::InProgress, "still the engineer's, in its own turn");
    assert!(journal.design_qa_run(1).is_none(), "nothing was handed in, so no run after a hand-in");
    let history = journal.ticket_history(1).unwrap();
    assert!(history.iter().any(|(by, kind, _)| by == "equipe" && kind == "self-check"), "the refusal is kept on the record: {history:?}");
    assert!(!history.iter().any(|(_, kind, _)| kind == "precheck" || kind == "handed in"), "no hand-in, no bounce: {history:?}");
    assert_eq!(journal.send_backs(1, equipe_core::protocol::tiers::SendBackReason::Correctness).unwrap(), 0, "a lint, not a send-back: no model escalation");
    drop(journal);

    // Handed in again with the findings waived: a designer judges them, in a light session.
    let instructions = journal::member_instructions_dir(&home, "acme", "designer");
    std::fs::create_dir_all(&instructions).unwrap();
    std::fs::write(instructions.join("CLAUDE.md"), "Mind the spacing.\n").unwrap();
    let waived = tool(&handle, "frontend", "submit_for_review", serde_json::json!({
        "summary": "Settings built; the label is decorative.",
        "changes_screens": true,
        "images": ["shot.png"],
        "screen_checks": ["languages", "widths", "light_dark", "large_text"],
        "waive_findings": "The clipped label is a decorative badge; its full text is in aria-label.",
    })).await;
    release_turns(&recorded);
    assert!(!waived.is_error, "{waived:?}");
    // A designer is needed now: only now its design QA ticket, with the run and report moved to it.
    let qa = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    assert!(matches!(qa.last(), Some(Event::WorkStarted { of: Some(3), .. })), "{qa:#?}");
    let journal = Journal::for_squad(&home, "acme").unwrap();
    let run = journal.design_qa_run(2).unwrap();
    assert_eq!((run.checked, run.round, run.route.as_deref(), run.risk.as_deref(), run.lite), (1, 1, Some("per_ticket"), Some("waived"), true));
    assert!(journal.design_qa_run(1).is_none(), "moved, not copied");
    assert!(run.report.as_deref().is_some_and(|r| r.ends_with("T-2") && Path::new(r).join("report.json").is_file()), "{run:?}");
    assert_eq!(journal.ticket(1).unwrap().unwrap().design_qa, Some(2));
    drop(journal);
    // T-1's turns, sent back, run beside it and may have made more calls since.
    let call = any_call(&recorded, |p| p.contains("You're on T-2")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("decorative badge") && prompt.contains("The precheck's report") && prompt.contains("Finish with design_qa"), "{prompt}");
    assert!(!prompt.contains("worktree of your own") && !prompt.contains("start the preview"), "no checkout to be told about: {prompt}");
    let charter = arg(&call, "--append-system-prompt").unwrap();
    assert!(charter.contains("short design QA session") && charter.len() < 3_000, "a short charter of its own: {charter}");
    assert_eq!(arg(&call, "--tools"), Some("Read,Glob,Grep"), "only looking");
    assert!(arg(&call, "--mcp-config").is_some_and(|c| c.contains("--qa-lite")), "only the light session's board tools");
    assert!(!call.iter().any(|a| a.contains("--plugin-dir")), "no skills");
    assert!(!call.iter().any(|a| a.contains(instructions.to_str().unwrap())), "nor its role's standing instructions: {call:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn in_risk_batch_a_clean_precheck_before_the_hand_in_is_reused_after_it() {
    use equipe_core::design_qa::{GateMode, Mode};
    let (handle, mut events, recorded, home, handed) = submit_in_mode(Mode::RiskBatch, GateMode::Shadow, precheck_report(true, serde_json::json!([]))).await;
    release_turns(&recorded);
    assert!(!handed.is_error && handed.text.contains("Handed in T-1"), "{handed:?}");
    // Its precheck after the hand-in ran on the tree its commit holds: the run before it is reused, nothing rendered twice.
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    let mut run = None;
    for _ in 0..100 {
        run = Journal::for_squad(&home, "acme").unwrap().design_qa_run(1).filter(|r| r.precheck == "done");
        if run.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let run = run.expect("its precheck ran after the hand-in");
    assert_eq!((run.mode.as_deref(), run.precheck_secs), (Some("risk_batch"), Some(0)), "reused: {run:?}");
    assert!(run.report.as_deref().is_some_and(|r| Path::new(r).join("report.json").is_file()), "{run:?}");
    let before = Path::new(run.report.as_deref().unwrap()).with_file_name("T-1-before");
    assert!(!before.exists(), "the run before the hand-in was moved into place, not rendered again: {}", before.display());
    handle.shutdown().await;
}

#[tokio::test]
async fn a_hand_in_whose_main_action_does_not_work_yet_gets_no_design_qa_and_the_pm_hears_function_first() {
    use equipe_core::design_qa::{GateMode, Mode};
    let site = repo();
    let (claude, recorded) = recording_claude(&screenshot_turn());
    let home = squad_home(&[&site]);
    let bin = precheck_stand_in_for(&home, Mode::RiskBatch, GateMode::Shadow, precheck_report(true, serde_json::json!([])));
    let (handle, mut events) = runtime::start(Config { equipe_binary: Some(bin), ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    add(&handle, &mut events, 3, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Booking site", "body": "Teams book a keeper; the form saves.", "owner": "frontend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    exists(&ws.path.join("shot.png")).await;
    let handed = tool(&handle, "frontend", "submit_for_review", serde_json::json!({
        "summary": "Site built and live.",
        "changes_screens": true,
        "images": ["shot.png"],
        "screen_checks": ["languages", "widths", "light_dark", "large_text"],
        "left": "The booking form doesn't save on the live site yet.",
    })).await;
    assert!(!handed.is_error && handed.text.contains("no design") && handed.text.contains("the PM decides"), "{handed:?}");
    // In review, held by nothing: no precheck, no design QA ticket, no designer turn.
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    let t1 = ticket_changed(&seen).into_iter().rev().find(|t| t.id == 1).unwrap();
    assert_eq!(t1.design_qa, None, "{t1:#?}");
    assert!(t1.note.as_deref().is_some_and(|n| n.contains("Left to do: The booking form doesn't save")), "{:?}", t1.note);
    // The PM is told to get the function fixed first, never polish.
    let call = latest_call(&recorded, |p| p.contains("Function before polish")).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("T-1") && prompt.contains("doesn't save on the live site yet"), "{prompt}");
    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert!(journal.design_qa_run(1).is_none() && journal.ticket(2).unwrap().is_none(), "no design QA of a change whose main action is broken");
    handle.shutdown().await;
}

/// A first version's precheck report: a screen the UI map had no picture of (no base to compare with) and many
/// UI files off the map — what made every hand-in of one customer's first version call a designer again.
fn first_version_report() -> serde_json::Value {
    let unmapped: Vec<String> = (0..76).map(|i| format!("src/components/C{i}.tsx")).collect();
    serde_json::json!({
        "schema": 1,
        "touched": ["site/home"],
        "conditions": ["390.light.normal"],
        "shots": [{ "key": "site/home/default", "condition": "390.light.normal", "picture": "/tmp/home.png" }],
        "unmapped": unmapped,
        "findings": [],
    })
}

#[tokio::test]
async fn a_first_version_a_designer_sent_back_is_rechecked_by_its_precheck_not_another_designer_round() {
    use equipe_core::design_qa::{GateMode, Mode};
    let (handle, mut events, recorded, home) = hand_in_in_mode(Mode::RiskBatch, GateMode::Shadow, first_version_report(), "Build the booking site.", |_| {}).await;
    // Round 1: new screens, a designer looks now.
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    let run = Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap();
    assert_eq!((run.route.as_deref(), run.risk.as_deref()), (Some("per_ticket"), Some("new_screens,unmapped_large")));
    let sent = tool(&handle, "designer", "design_qa", serde_json::json!({ "verdict": "changes", "findings": "One real defect.", "checked": ["390"], "blockers": ["The two choice cards in the booking form show no text."] })).await;
    assert!(!sent.is_error, "{sent:?}");
    let again = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    // Its turn held open for the hand-in below, which its precheck runs before taking.
    hold_turns(&recorded);
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = again.last() else { panic!("{again:#?}") };
    // Round 2: fixed (a new commit) and handed in again. The same new screens were seen on round 1: no second designer turn.
    std::fs::write(ws.path.join("choice-cards.txt"), "labels drawn").unwrap();
    for args in [&["add", "-A"][..], &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "fix the choice cards"][..]] {
        assert!(std::process::Command::new("git").arg("-C").arg(&ws.path).args(args).status().unwrap().success());
    }
    let handed = tool_on(&handle, "frontend", 1, "submit_for_review", serde_json::json!({
        "summary": "The choice cards show their text.",
        "changes_screens": true,
        "images": ["shot.png"],
        "screen_checks": ["languages", "widths", "light_dark", "large_text"],
    })).await;
    release_turns(&recorded);
    assert!(!handed.is_error, "{handed:?}");
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review && ticket.design_qa.is_none())).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 3, .. })), "no second designer round");
    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert!(journal.ticket(3).unwrap().is_none(), "no second design QA ticket");
    let run = journal.design_qa_run(1).unwrap();
    assert_eq!((run.round, run.route.as_deref()), (2, Some("batch")), "{run:?}");
    assert!(run.risk.as_deref().is_some_and(|r| r.contains("recheck") && r.contains("new_screens")), "{run:?}");
    assert_eq!(journal.design_qa_waiting_for_batch().len(), 1, "what is left of its design is the daily review's");
    let said = journal.ticket_entries(1).unwrap();
    assert!(said.iter().any(|e| e.kind == "precheck" && e.text.contains("a designer already sent this change back")), "{said:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn in_risk_batch_a_low_risk_change_skips_the_designer_and_the_daily_review_files_fixes_and_audits_a_sample() {
    use equipe_core::design_qa::{GateMode, Mode};
    let (handle, mut events, recorded, home) = hand_in_in_mode(Mode::RiskBatch, GateMode::Shadow, precheck_report(true, serde_json::json!([])), "Add the settings screen.", |j| {
        j.set_design_qa_batch_size(1).unwrap();
        j.set_design_qa_sample(100).unwrap();
    })
    .await;
    // Held on itself while prechecked: no design QA ticket, the change marked as waiting.
    let held = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    assert_eq!(ticket_changed(&held).pop().map(|t| t.design_qa), Some(Some(1)), "held on itself, not ready for review yet");
    // Low risk: on to review, no designer turn and no design QA ticket ever made.
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review && ticket.design_qa.is_none())).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })), "no designer turn");
    assert!(!ticket_changed(&seen).iter().any(|t| t.id == 2), "no standalone design QA ticket");
    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert!(journal.ticket(2).unwrap().is_none());
    let checked = journal.ticket(1).unwrap().unwrap();
    assert_eq!((checked.status, checked.design_qa), (TicketStatus::Review, None), "on to the person");
    let run = journal.design_qa_run(1).unwrap();
    assert_eq!((run.checked, run.route.as_deref(), run.verdict.as_deref(), run.batch), (1, Some("batch"), Some("batched"), None));
    assert_eq!(journal.design_qa_waiting_for_batch().len(), 1);
    assert_eq!(journal.design_qa_skipped_since(0), 1, "counted as a change that skipped its own design QA");
    let recorded_on_it = journal.ticket_entries(1).unwrap();
    assert!(recorded_on_it.iter().any(|e| e.kind == "precheck"), "the precheck's result is on the change itself: {recorded_on_it:#?}");
    drop(journal);

    // The minute's look: one review of it, and its audit, for the designer.
    handle.minute_now().await;
    let review = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2 | 3, .. })).await;
    let made = ticket_changed(&review);
    assert!(made.iter().any(|t| t.id == 2 && t.title.contains("1")), "{made:#?}");
    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert_eq!(journal.design_qa_run(1).unwrap().batch, Some(2));
    assert_eq!(journal.design_qa_run(1).unwrap().audit, Some(3), "a 100% sample audits it");
    assert_eq!(journal.design_qa_batch(3).unwrap().kind, "audit");
    drop(journal);
    let first = match review.last() { Some(Event::WorkStarted { ticket, .. }) => *ticket, _ => unreachable!() };
    // The other review's turns run beside it and may have made several calls since.
    let call = any_call(&recorded, |p| p.contains(&format!("You're on T-{first}"))).await;
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("T-1 Settings screen") && prompt.contains("design_review"), "{prompt}");
    assert!(prompt.contains("don't start a preview or shoot anything again") && prompt.contains("tool calls"), "reuses the precheck's pictures, on a budget: {prompt}");
    // Every change needs its entry.
    // From the run of that review, as its board server calls: a call naming no run is only
    // for a member with exactly one, and the other review may have started by now.
    let empty = tool_on(&handle, "designer", first, "design_review", serde_json::json!({ "findings": "Looked.", "items": [] })).await;
    assert!(empty.is_error && empty.text.contains("T-1"), "{empty:?}");
    let done = tool_on(&handle, "designer", first, "design_review", serde_json::json!({
        "findings": "One real problem.",
        "items": [{ "ticket": 1, "blockers": ["Save is cut off at 390 dark."], "polish": ["Gap 12px; the scale says 16."] }],
    })).await;
    assert!(!done.is_error, "{done:?}");
    let filed = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.title.contains("T-1") && ticket.kind == equipe_core::protocol::TicketKind::Code && ticket.id > 3)).await;
    let fix = ticket_changed(&filed).into_iter().rev().find(|t| t.id > 3 && t.kind == equipe_core::protocol::TicketKind::Code).unwrap();
    assert!(fix.body.contains("Save is cut off at 390 dark.") && fix.owner.as_deref() == Some("frontend"), "{fix:#?}");
    let journal = Journal::for_squad(&home, "acme").unwrap();
    let batch = journal.design_qa_batch(first).unwrap();
    assert_eq!((batch.blockers, batch.fixes, batch.polish), (Some(1), Some(1), Some(1)));
    if first == 3 {
        assert_eq!(journal.design_qa_run(1).unwrap().audit_verdict.as_deref(), Some("miss"), "an S1/S2 the audit found is a miss");
        assert_eq!(journal.design_qa_audits(0, 20), [true]);
    }
    handle.shutdown().await;
}

#[tokio::test]
async fn a_design_qa_whose_precheck_a_restart_cut_short_waits_for_it_and_never_starts_before() {
    let site = repo();
    let (claude, _recorded) = recording_claude(&answering("looking"));
    let home = squad_home(&[&site]);
    // A precheck that takes a few seconds, then writes its report.
    let fixture = home.join("precheck-report.json");
    std::fs::write(&fixture, precheck_report(true, serde_json::json!([])).to_string()).unwrap();
    let bin = home.join("bin").join("equipe");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\n[ \"$1 $2\" = \"design precheck\" ] || exit 0\nout=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = \"--out\" ] && out=\"$2\"; shift; done\nsleep 4\nmkdir -p \"$out\" && cp '{}' \"$out/report.json\"\n",
            fixture.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    {
        // As a restart leaves it: T-1 waits on design QA T-2, whose precheck the journal says runs.
        let journal = Journal::for_squad(&home, "acme").unwrap();
        let ticket = |title: &str, status, kind, owner: &str| Ticket { extra: false, summary: None,
            id: 0,
            title: title.into(),
            body: "-".into(),
            status,
            owner: Some(owner.into()),
            assignee: None,
            project: Some(site.clone()),
            depends_on: Vec::new(),
            branch: None,
            worktree: None,
            execution: None,
            merged: None,
            off_main: None,
            design_qa: None, landing: false,
            plan: None,
            model: None,
            flow: None,
            kind,
            created_by: "pm".into(),
            note: None,
            asks: vec![],
            label: None, remaining: Vec::new(),
            images: Vec::new(),
            updated_at: None,
            started_at: None,
            app: None,
            priority: Default::default(),
            rank: 0,
        };
        let checked = journal.create_ticket(&ticket("Settings screen", TicketStatus::Review, equipe_core::protocol::TicketKind::Code, "frontend")).unwrap();
        journal.set_ticket_work(checked, &journal::TicketWork { base: None, worktree: Some(site.clone()), engine_session: None }).unwrap();
        let qa = journal.create_ticket(&ticket("Design QA of T-1", TicketStatus::Todo, equipe_core::protocol::TicketKind::Task, "designer")).unwrap();
        let mut held = journal.ticket(checked).unwrap().unwrap();
        held.design_qa = Some(qa);
        journal.save_ticket(&held).unwrap();
        journal.set_design_qa_gate(equipe_core::design_qa::GateMode::Shadow).unwrap();
        journal.start_design_qa_run(qa, checked, 1, "shadow", "running").unwrap();
    }
    let (handle, mut events) = runtime::start(Config { equipe_binary: Some(bin), ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 3, member(&site, "designer")).await;
    // The minute's look finds nothing running it and starts it again; meanwhile no designer turn.
    handle.minute_now().await;
    let quiet = within(&mut events, 1500).await;
    assert!(!quiet.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })), "no designer turn while its precheck is under way: {quiet:#?}");
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap().precheck, "running");
    // Its result in, the designer takes it, with the report.
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    assert!(!started.is_empty());
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().design_qa_run(2).unwrap().precheck, "done");
    handle.shutdown().await;
}

/// As an older daemon left it: T-1 in review, held by an open per-change
/// design QA ticket T-2 made under risk-based routing for `risk`.
fn held_by_an_open_design_qa(home: &Path, site: &Path, risk: &str) {
    let journal = Journal::for_squad(home, "acme").unwrap();
    let ticket = |title: &str, status, kind, owner: &str| Ticket { extra: false, summary: None,
        id: 0,
        title: title.into(),
        body: "-".into(),
        status,
        owner: Some(owner.into()),
        assignee: None,
        project: Some(site.to_owned()),
        depends_on: Vec::new(),
        branch: None,
        worktree: None,
        execution: None,
        merged: None,
        off_main: None,
        design_qa: None, landing: false,
        plan: None,
        model: None,
        flow: None,
        kind,
        created_by: "pm".into(),
        note: None,
        asks: vec![],
        label: None, remaining: Vec::new(),
        images: Vec::new(),
        updated_at: None,
        started_at: None,
        app: None,
        priority: Default::default(),
        rank: 0,
    };
    let checked = journal.create_ticket(&ticket("Settings screen", TicketStatus::Review, equipe_core::protocol::TicketKind::Code, "frontend")).unwrap();
    let qa = journal.create_ticket(&ticket("Design QA of T-1", TicketStatus::Todo, equipe_core::protocol::TicketKind::Task, "designer")).unwrap();
    let mut held = journal.ticket(checked).unwrap().unwrap();
    held.design_qa = Some(qa);
    journal.save_ticket(&held).unwrap();
    journal.start_design_qa_run(qa, checked, 1, "on", "done").unwrap();
    journal.set_design_qa_mode_of(qa, "risk_batch", None).unwrap();
    journal.set_design_qa_route(qa, "per_ticket", risk, true).unwrap();
}

#[tokio::test]
async fn an_open_per_change_design_qa_no_longer_holds_its_change_after_an_upgrade() {
    let site = repo();
    let (claude, _recorded) = recording_claude(&answering("looking"));
    let home = squad_home(&[&site]);
    held_by_an_open_design_qa(&home, &site, "broad");
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 3, member(&site, "designer")).await;
    // The release can happen while the members are still being added, its
    // event taken by `add`: read the board instead of waiting for the event.
    let journal = Journal::for_squad(&home, "acme").unwrap();
    let mut released = false;
    for _ in 0..450 {
        if journal.ticket(1).unwrap().is_some_and(|t| t.design_qa.is_none()) {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(released, "the change is no longer held by its design QA");
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, Event::WorkStarted { ticket: 2, .. }), "no designer turn on it");
    }
    assert_eq!(journal.ticket(2).unwrap().unwrap().status, TicketStatus::Done);
    let run = journal.design_qa_run(2).unwrap();
    assert_eq!((run.route.as_deref(), run.verdict.as_deref(), run.batch), (Some("batch"), Some("batched"), None), "into the daily review");
    assert_eq!(journal.design_qa_waiting_for_batch().len(), 1);
    handle.shutdown().await;
}

#[tokio::test]
async fn an_open_design_qa_for_new_screens_still_holds_its_change() {
    let site = repo();
    let (claude, _recorded) = recording_claude(&answering("looking"));
    let home = squad_home(&[&site]);
    held_by_an_open_design_qa(&home, &site, "new_screens");
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 3, member(&site, "designer")).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    assert_eq!(Journal::for_squad(&home, "acme").unwrap().ticket(1).unwrap().unwrap().design_qa, Some(2), "held for a designer before it lands");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_designers_code_ticket_changes_only_the_design_folder() {
    let site = repo();
    let turn = format!(
        "case \"$*\" in *\"You're on T-\"*) mkdir -p design && echo '{{}}' > design/tokens.json && echo 'a {{}}' > app.css; sleep 2;; esac\n{}",
        answering("working on it")
    );
    let (claude, _recorded) = recording_claude(&turn);
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&site]), false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "designer")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Tokens v1", "body": "-", "owner": "designer" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    exists(&ws.path.join("app.css")).await;

    // Beyond `design/`: refused, naming what is outside it.
    let refused = tool(&handle, "designer", "submit_for_review", serde_json::json!({ "summary": "Tokens v1." })).await;
    assert!(refused.is_error && refused.text.contains("`app.css`") && refused.text.contains("`design/`"), "{refused:?}");
    assert!(!refused.text.contains("tokens.json"), "{refused:?}");
    // Only `design/`: handed in, with no design QA of its own.
    std::fs::remove_file(ws.path.join("app.css")).unwrap();
    let handed = tool(&handle, "designer", "submit_for_review", serde_json::json!({ "summary": "Tokens v1." })).await;
    assert!(!handed.is_error && handed.text.contains("the person reviews them"), "{handed:?}");
    let review = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    assert_eq!(ticket_changed(&review).pop().map(|t| (t.id, t.design_qa)), Some((1, None)));
    handle.shutdown().await;
}

#[tokio::test]
async fn without_a_designer_changed_screens_go_straight_to_the_person() {
    let site = repo();
    let (claude, _recorded) = recording_claude(&screenshot_turn());
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&site]), false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Settings screen", "body": "-", "owner": "frontend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    exists(&ws.path.join("shot.png")).await;
    // Nobody to run design QA, but the engineer still proves the complete self-check.
    let handed = tool(&handle, "frontend", "submit_for_review", serde_json::json!({
        "summary": "Settings built.",
        "changes_screens": true,
        "images": ["shot.png"],
        "screen_checks": ["languages", "widths", "light_dark", "large_text"],
    })).await;
    assert!(!handed.is_error && handed.text.contains("the person reviews them"), "{handed:?}");
    let review = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    let ticket = ticket_changed(&review).pop().unwrap();
    assert_eq!((ticket.id, ticket.design_qa), (1, None));
    let told = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("handed in T-1 for your review"))).await;
    assert!(!told.is_empty());
    handle.shutdown().await;
}

#[tokio::test]
async fn a_project_taken_off_the_squad_leaves_its_list_and_its_folder_stays() {
    let (site, app) = (scratch("site"), scratch("app"));
    let home = squad_home(&[&site, &app]);
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    handle.send(Command::RemoveProject { squad: "acme".into(), path: app.clone() });
    let seen = until(&mut events, |e| matches!(e, Event::ProjectsChanged { .. })).await;
    let Some(Event::ProjectsChanged { projects, .. }) = seen.last() else { unreachable!() };
    assert!(!projects.contains(&app) && projects.len() == 1, "{projects:?}");
    assert!(app.is_dir(), "its folder stays");
    // One it doesn't work on: said, and nothing changes.
    handle.send(Command::RemoveProject { squad: "acme".into(), path: app.clone() });
    let failed = until(&mut events, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(failed.last(), Some(Event::Error { message, .. }) if message.contains("wasn't removed")), "{failed:#?}");
}

/// A ticket of `squad`'s at work in `worktree`.
fn ticket_in(home: &Path, squad: &str, project: &Path, worktree: &Path) {
    let journal = Journal::for_squad(home, squad).unwrap();
    let id = journal
        .create_ticket(&Ticket { extra: false, summary: None,
            id: 0,
            title: "Piece".into(),
            body: "-".into(),
            status: TicketStatus::InProgress,
            owner: Some("frontend".into()),
            assignee: Some("frontend".into()),
            project: Some(project.to_owned()),
            depends_on: Vec::new(),
            branch: None,
            worktree: None,
            execution: None,
            merged: None,
            off_main: None,
            design_qa: None, landing: false,
            plan: None,
            model: None,
            flow: None,
            kind: equipe_core::protocol::TicketKind::Code,
            created_by: "pm".into(),
            note: None,
            asks: vec![],
            label: None, remaining: Vec::new(),
            images: Vec::new(),
            updated_at: None,
            started_at: None,
            app: None,
            priority: Default::default(),
            rank: 0,
        })
        .unwrap();
    journal.set_ticket_work(id, &journal::TicketWork { base: None, worktree: Some(worktree.to_owned()), engine_session: None }).unwrap();
}

#[tokio::test]
async fn a_deleted_squad_stops_its_members_and_its_folder_moves_whole_leaving_projects_and_other_squads_be() {
    let (site, shop) = (repo(), repo());
    let home = squad_home(&[&site]);
    squads::create(&home, "beta", &shop).unwrap();
    squads::remember_last(&home, "acme").unwrap();
    // acme's ticket in a worktree of its project, and one in a folder beta's ticket uses too.
    let own = equipe_core::worktree::worktrees_of(&site, &home).join("t1-a");
    std::fs::create_dir_all(own.parent().unwrap()).unwrap();
    git(&site, &["worktree", "add", "-q", "-b", "equipe/dev-t1-a", &own.to_string_lossy()]);
    std::fs::write(own.join("WIP.md"), "half done\n").unwrap();
    let shared = home.join("worktrees").join("shared").join("t2-b");
    std::fs::create_dir_all(&shared).unwrap();
    ticket_in(&home, "acme", &site, &own);
    ticket_in(&home, "acme", &site, &shared);
    ticket_in(&home, "beta", &shop, &shared);
    let site_head = git(&site, &["rev-parse", "HEAD"]);

    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    handle.send(Command::DeleteSquad { squad: "acme".into(), purge: false });
    let seen = until(&mut events, |e| matches!(e, Event::SquadDeleted { .. } | Event::SquadNotDeleted { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::SessionClosed { session: 1 })), "its member stopped: {seen:#?}");
    let Some(Event::SquadDeleted { squad, moved_to, next, freed, purged }) = seen.last() else { panic!("{seen:#?}") };
    assert_eq!((squad.as_str(), next.as_deref()), ("acme", Some("beta")), "beta opens next");
    assert!(*freed > 0 && !purged, "its worktree's room given back, its folder kept to restore");

    // The folder moved whole, its journal closed with its member still on it: moved back, the squad is as it was.
    assert!(moved_to.starts_with(squads::deleted_dir(&home)) && moved_to.file_name().unwrap().to_string_lossy().starts_with("acme-"), "{moved_to:?}");
    assert!(moved_to.join("squad.db").is_file() && moved_to.join("home").join(".git").exists());
    assert!(!home.join("squads").join("acme").exists());
    let kept = Journal::open(&moved_to.join("squad.db")).unwrap();
    assert!(kept.open_sessions().unwrap().iter().any(|s| s.member.is_some()), "the roster stays in the journal");
    assert_eq!(kept.tickets().unwrap().len(), 2, "and the board");
    drop(kept);
    assert_eq!(squads::list(&home).iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["beta"], "the other squad untouched");
    assert_eq!(squads::last_squad(&home).as_deref(), Some("beta"));

    // Its own worktree removed, its branch kept; the one beta uses left; the project as it was.
    assert!(!own.exists(), "its worktree went");
    assert!(!git(&site, &["branch", "--list", "equipe/dev-t1-a"]).is_empty(), "its branch stays");
    assert!(shared.is_dir(), "another squad's ticket uses it");
    assert_eq!(git(&site, &["rev-parse", "HEAD"]), site_head);
    assert!(site.join("README.md").is_file() && git(&site, &["status", "--porcelain"]).is_empty(), "the project untouched");

    // A screen still on it doesn't make it anew; deleting it again is refused.
    let _ = handle.snapshot("acme").await;
    assert!(!home.join("squads").join("acme").exists(), "not made anew by a late look");
    handle.send(Command::DeleteSquad { squad: "acme".into(), purge: false });
    let again = until(&mut events, |e| matches!(e, Event::SquadNotDeleted { .. })).await;
    assert!(matches!(again.last(), Some(Event::SquadNotDeleted { squad, .. }) if squad == "acme"));
    handle.shutdown().await;

    // Brought back by hand, it is whole again.
    std::fs::rename(moved_to, home.join("squads").join("acme")).unwrap();
    assert!(squads::exists(&home, "acme") && !squads::is_gone(&home, "acme"));
}

#[tokio::test]
async fn the_last_squad_may_be_deleted_for_good_and_nothing_is_left_to_open() {
    let site = repo();
    let home = squad_home(&[&site]);
    squads::remember_last(&home, "acme").unwrap();
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    handle.send(Command::DeleteSquad { squad: "acme".into(), purge: true });
    let seen = until(&mut events, |e| matches!(e, Event::SquadDeleted { .. } | Event::SquadNotDeleted { .. })).await;
    assert!(matches!(seen.last(), Some(Event::SquadDeleted { next: None, purged: true, .. })), "{seen:#?}");
    assert_eq!(std::fs::read_dir(squads::deleted_dir(&home)).map(|d| d.count()).unwrap_or(0), 0, "nothing kept to restore");
    assert!(squads::list(&home).is_empty() && squads::last_squad(&home).is_none() && squads::default_squad(&home).is_none());
    assert!(site.join(".git").exists());
    // A screen still on it doesn't make it anew, though nothing of it is kept to say it went.
    let _ = handle.snapshot("acme").await;
    assert!(!home.join("squads").join("acme").exists(), "not made anew by a late look");
    assert!(squads::list(&home).is_empty());
    handle.shutdown().await;
}

// ── Nemotron reviews (against a mock Token Factory on localhost: no network, no key) ──

/// A mock Token Factory: answers every request with `status` and `body`, and
/// keeps each request's text. Its base URL, for `EQUIPE_NEBIUS_BASE_URL`.
async fn mock_token_factory(status: u16, body: String) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1/", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (body, kept) = (body.clone(), kept.clone());
            tokio::spawn(async move {
                let mut data = Vec::new();
                let mut buf = [0u8; 8192];
                while let Ok(n) = socket.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&data).into_owned();
                    let Some(end) = text.find("\r\n\r\n") else { continue };
                    let length = text[..end].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                    if data.len() >= end + 4 + length {
                        break;
                    }
                }
                kept.lock().unwrap().push(String::from_utf8_lossy(&data).into_owned());
                let head = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\nx-request-id: req-mock\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (base, seen)
}

fn nemotron_at(base: &str) -> equipe_core::nemotron::Config {
    equipe_core::nemotron::Config::from_vars(|name| match name {
        "NEBIUS_API_KEY" => Some("sk-mock-not-a-real-key".into()),
        "EQUIPE_NEBIUS_BASE_URL" => Some(base.into()),
        "EQUIPE_NEBIUS_MODEL" => Some("nvidia/mock-nemotron".into()),
        _ => None,
    })
    .unwrap()
}

/// A ticket handed in by the frontend, in a squad whose reviewer asks `base`.
async fn hand_in_reviewed_at(base: &str) -> (Handle, UnboundedReceiver<Event>, PathBuf) {
    let repo = repo();
    let claude = fake_claude(true, &working_turn("HERO.md"));
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(Config { nemotron: Some(nemotron_at(base)), ..config(&claude, &home, false) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Landing hero", "body": "- [ ] A headline and one button.", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    // Handed in mid-turn: at the turn's end the work is committed, and reviewed.
    let handed = tool(&handle, "frontend", "submit_for_review", serde_json::json!({ "summary": "Hero done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    (handle, events, home)
}

#[tokio::test]
async fn code_handed_in_is_reviewed_by_nemotron_kept_and_shown_on_every_screen() {
    let review = r#"{"verdict":"needs_attention","summary":"The button has no handler.","risks":[{"file":"HERO.md","line":1,"why":"Nothing happens on click."}],"missing_tests":["Clicking the button."]}"#;
    let completion = serde_json::json!({
        "model": "nvidia/mock-nemotron",
        "choices": [{ "message": { "role": "assistant", "content": review } }],
        "usage": { "prompt_tokens": 900, "completion_tokens": 80, "total_tokens": 980 },
    });
    let (base, seen) = mock_token_factory(200, completion.to_string()).await;
    let (handle, mut events, _home) = hand_in_reviewed_at(&base).await;

    let reviewed = until(&mut events, |e| matches!(e, Event::CodeReviewed { .. })).await;
    let Some(Event::CodeReviewed { squad, review }) = reviewed.last() else { panic!() };
    assert_eq!((squad.as_str(), review.ticket, review.model.as_str()), ("acme", 1, "nvidia/mock-nemotron"));
    assert_eq!(review.verdict, equipe_core::protocol::review::ReviewVerdict::NeedsAttention);
    assert_eq!(review.summary, "The button has no handler.");
    assert_eq!(review.risks[0].file, "HERO.md");
    // What the model read: the ticket and the branch's diff, with what was made.
    let request = seen.lock().unwrap().last().cloned().unwrap();
    assert!(request.starts_with("POST /v1/chat/completions"), "{request}");
    assert!(request.contains("Landing hero") && request.contains("+made by the squad"), "{request}");
    assert!(request.contains("in English"), "{request}");

    // A screen attaching later sees it; the ticket's record says so, by Nemotron.
    let snapshot = handle.snapshot("acme").await;
    assert_eq!(snapshot.reviews, vec![review.clone()]);
    handle.send(Command::TicketHistory { squad: "acme".into(), ticket: 1 });
    let history = until(&mut events, |e| matches!(e, Event::TicketHistory { .. })).await;
    let Some(Event::TicketHistory { entries, .. }) = history.last() else { panic!() };
    assert!(entries.iter().any(|e| e.by == "nemotron" && e.kind == "reviewed" && e.text == "The button has no handler."), "{entries:#?}");
}

#[tokio::test]
async fn a_review_that_cant_run_says_why_and_never_the_key() {
    let (base, _) = mock_token_factory(401, r#"{"error":"invalid key sk-mock-not-a-real-key"}"#.into()).await;
    let (handle, mut events, _home) = hand_in_reviewed_at(&base).await;
    let said = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("Nemotron"))).await;
    let Some(Event::Notice { undo: None, session, text }) = said.last() else { panic!() };
    assert_eq!(*session, 2, "in the conversation of the member who handed it in");
    assert_eq!(text, "Nemotron couldn't review T-1: Nebius Token Factory didn't accept the API key");
    assert!(!said.iter().any(|e| format!("{e:?}").contains("sk-mock")));
    assert!(handle.snapshot("acme").await.reviews.is_empty());
}

// ── the plan step ──

/// The repository as it was: the same commit, nothing changed or added, no `docs/`.
fn untouched(repo: &Path, head: &str) {
    assert_eq!(git(repo, &["rev-parse", "HEAD"]), head, "no commit in the project's repository");
    assert_eq!(git(repo, &["status", "--porcelain", "--untracked-files=all"]), "", "nothing written into it");
    assert_eq!(git(repo, &["branch", "--format=%(refname:short)"]), "main", "no branch either");
    assert!(!repo.join("docs").exists());
}

#[tokio::test]
async fn a_brief_is_kept_in_the_squads_folder_and_never_written_or_committed_into_the_project() {
    let repo = repo();
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let claude = fake_claude(true, &answering("ok"));
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let project = equipe_core::board::project_name(&repo);
    let wrote = tool(&handle, "pm", "write_brief", serde_json::json!({
        "project": project, "title": "Checkout with Mina", "slug": "checkout", "mode": "startup", "body": "## Who\n\nMina, our designer, on 010-1234-5678.",
    }))
    .await;
    assert!(!wrote.is_error, "{}", wrote.text);
    let folder = squad_home::path(&home, "acme");
    let kept = folder.join("docs").join(&project).join("briefs");
    let name = std::fs::read_dir(&kept).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|n| n.ends_with("-checkout.md")).expect("kept in the squad's folder");
    assert!(wrote.text.contains(&kept.join(&name).to_string_lossy().into_owned()) && wrote.text.contains("not in any repository"), "{}", wrote.text);
    untouched(&repo, &head);
    // Saved there as the PM's change, which the person can take back.
    let change = squad_home::changes(&folder, 1).unwrap().remove(0);
    assert_eq!(change.by, "pm");
    assert_eq!(change.files, [("saved", format!("docs/{project}/briefs/{name}"))]);
    // Listed for the project's page, from there.
    handle.send(Command::ProjectDocs { squad: "acme".into() });
    let got = until(&mut events, |e| matches!(e, Event::ProjectDocs { docs, .. } if !docs.is_empty())).await;
    let Some(Event::ProjectDocs { docs, .. }) = got.last() else { panic!() };
    assert_eq!(docs.len(), 1);
    assert_eq!((docs[0].project.as_deref(), docs[0].path.as_str()), (Some(project.as_str()), kept.join(&name).to_str().unwrap()));
}

/// A git repository called `name`, with one commit.
fn named_repo(name: &str) -> PathBuf {
    let dir = named(name);
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["config", "user.name", "Test"]);
    git(&dir, &["config", "user.email", "test@example.com"]);
    std::fs::write(dir.join("README.md"), "hello\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "init"]);
    dir
}

#[tokio::test]
async fn every_brief_and_plan_is_listed_found_and_one_of_two_copies_kept_in_the_squads_folder_only() {
    use equipe_core::briefs::{self, Kind, Target};
    let (sf, block) = (named_repo("sf"), named_repo("block"));
    let heads = [git(&sf, &["rev-parse", "HEAD"]), git(&block, &["rev-parse", "HEAD"])];
    let claude = fake_claude(true, &answering("ok"));
    let home = squad_home(&[&sf, &block]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&sf, "pm")).await;
    let folder = squad_home::path(&home, "acme");
    let plan = |words: &str| format!("---\ntitle: Your block, unfiltered\ndate: 2026-11-04\nstatus: in_review\ntickets: [4]\n---\n\n{words}\n");
    let kept = briefs::save(&Target::project(&folder, "sf").unwrap(), Kind::Plan, "your-block", &plan("Steps."), "2026-11-04", "pm").unwrap();
    let other = briefs::save(&Target::project(&folder, "block").unwrap(), Kind::Plan, "your-block", &plan("Steps, and one more."), "2026-11-04", "pm").unwrap();
    briefs::save(&Target::squad(&folder), Kind::Brief, "offsite", "---\ntitle: Offsite\ndate: 2026-11-02\nstatus: draft\nticket: 9\n---\n\nWhere we go.\n", "2026-11-02", "pm").unwrap();
    let (kept, other) = (kept.to_string_lossy().into_owned(), other.to_string_lossy().into_owned());
    // All of them, the squad's own too, and the two copies told apart.
    handle.send(Command::ProjectDocs { squad: "acme".into() });
    let got = until(&mut events, |e| matches!(e, Event::ProjectDocs { docs, .. } if docs.len() == 3)).await;
    let Some(Event::ProjectDocs { docs, copies, in_repos, .. }) = got.last() else { panic!() };
    assert_eq!(docs.iter().map(|d| (d.project.as_deref(), d.ticket_ids())).collect::<Vec<_>>(), [(Some("sf"), vec![4]), (Some("block"), vec![4]), (None, vec![9])]);
    assert_eq!(copies.len(), 1);
    assert!(copies[0].differ && copies[0].paths.contains(&kept) && copies[0].paths.contains(&other));
    assert!(in_repos.is_empty(), "equipe wrote nothing into the repositories");
    // Found by their words, in the squad's folder.
    handle.send(Command::SearchDocs { squad: "acme".into(), query: "ONE MORE".into() });
    let got = until(&mut events, |e| matches!(e, Event::DocsFound { .. })).await;
    let Some(Event::DocsFound { query, paths, .. }) = got.last() else { panic!() };
    assert_eq!((query.as_str(), paths.clone()), ("ONE MORE", vec![other.clone()]));
    // One kept: the other gone from the squad's folder, as the person's change.
    handle.send(Command::KeepDocCopy { squad: "acme".into(), session: 1, keep: kept.clone() });
    let got = until(&mut events, |e| matches!(e, Event::ProjectDocs { copies, docs, .. } if copies.is_empty() && docs.len() == 2)).await;
    let undo = got.iter().find_map(|e| match e {
        Event::DocCopyKept { kept: k, removed, undo, .. } if *k == kept && *removed == [other.clone()] => undo.clone(),
        _ => None,
    });
    let undo = undo.expect("told, with its change");
    assert!(got.iter().any(|e| matches!(e, Event::Notice { session: 1, undo: Some(u), .. } if *u == undo)), "{got:#?}");
    assert!(Path::new(&kept).is_file() && !Path::new(&other).exists());
    assert_eq!(squad_home::changes(&folder, 1).unwrap()[0].by, squad_home::PERSON);
    for (repo, head) in [(&sf, &heads[0]), (&block, &heads[1])] {
        untouched(repo, head);
    }
    // Taken back as any change to the folder: both again, and the lists follow.
    handle.send(Command::UndoHomeChange { squad: "acme".into(), session: 1, change: undo });
    until(&mut events, |e| matches!(e, Event::ProjectDocs { copies, .. } if copies.len() == 1)).await;
    assert!(std::fs::read_to_string(&other).unwrap().contains("one more"));
    for (repo, head) in [(&sf, &heads[0]), (&block, &heads[1])] {
        untouched(repo, head);
    }
}

#[tokio::test]
async fn a_plan_is_kept_in_the_squads_folder_reviewed_at_once_and_cut_into_tickets_carrying_their_cases() {
    let repo = repo();
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let claude = fake_claude(true, &answering("ok"));
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "backend")).await;
    add(&handle, &mut events, 3, member(&repo, "qa")).await;
    let wrote = tool(&handle, "pm", "write_plan", serde_json::json!({
        "title": "Magic link", "goal": "Sign in without a password.", "test_plan": "- an expired link says so\n- a used link fails",
        "reviewers": ["backend", "qa"],
    }))
    .await;
    assert!(!wrote.is_error, "{}", wrote.text);
    assert!(wrote.text.contains("Asked backend (T-1), qa (T-2)"), "{}", wrote.text);
    let project = equipe_core::board::project_name(&repo);
    let plans = squad_home::path(&home, "acme").join("docs").join(&project).join("plans");
    let file = std::fs::read_dir(&plans).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with("-magic-link.md")).expect("kept in the squad's folder");
    let name = file.to_string_lossy().into_owned();
    let kept = std::fs::read_to_string(&file).unwrap();
    assert!(kept.contains("status: in_review") && kept.contains("- TP-2: a used link fails"), "{kept}");
    untouched(&repo, &head);
    // Each reviewer's ticket: ready at once, from its angle, naming the plan by its absolute path.
    let board = handle.snapshot("acme").await.tickets;
    let reviews: Vec<_> = board.iter().filter(|t| t.plan.as_deref() == Some(name.as_str())).collect();
    assert_eq!(reviews.iter().map(|t| t.owner.as_deref().unwrap()).collect::<Vec<_>>(), ["backend", "qa"]);
    assert!(reviews.iter().all(|t| t.kind == equipe_core::protocol::TicketKind::Task && t.body.contains(&name) && t.project.as_deref() == Some(repo.as_path())));

    // A reviewer writes only its own notes — naming the plan by its path, or its slug.
    let refused = tool(&handle, "backend", "write_plan", serde_json::json!({ "plan": name, "goal": "mine" })).await;
    assert!(refused.is_error && refused.text.contains("the PM's"), "{}", refused.text);
    let noted = tool(&handle, "qa", "write_plan", serde_json::json!({ "plan": "magic-link", "review": "TP-2 needs two browsers." })).await;
    assert!(!noted.is_error, "{}", noted.text);
    let noted = tool(&handle, "backend", "write_plan", serde_json::json!({ "plan": name, "review": "Fine." })).await;
    assert!(!noted.is_error, "{}", noted.text);
    let kept = std::fs::read_to_string(&file).unwrap();
    assert!(kept.contains("## Review notes\n\n### qa\n\nTP-2 needs two browsers."), "{kept}");
    assert!(kept.contains("Sign in without a password."), "the rest stays: {kept}");

    // A ticket cut from it carries its slice of the test plan, and is listed in it.
    let cut = tool(&handle, "pm", "create_ticket", serde_json::json!({
        "title": "Expired links", "body": "Expired links say so.", "owner": "backend", "plan": name, "tests": ["TP-1"],
    }))
    .await;
    assert!(!cut.is_error, "{}", cut.text);
    let missing = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "x", "body": "-", "owner": "backend", "plan": "magic-link", "tests": ["TP-9"] })).await;
    assert!(missing.is_error && missing.text.contains("TP-9"), "{}", missing.text);
    let made = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.title == "Expired links").unwrap();
    assert_eq!(made.plan.as_deref(), Some(name.as_str()));
    assert!(made.body.starts_with("Expired links say so.\n\nPlan: `") && made.body.contains("- TP-1: an expired link says so") && !made.body.contains("TP-2"), "{}", made.body);
    let mut listed = String::new();
    for _ in 0..50 {
        listed = std::fs::read_to_string(&file).unwrap();
        if listed.contains("tickets: [") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(listed.contains(&format!("status: settled\ntickets: [{}]", made.id)), "{listed}");
    // The code ticket's own branch may be cut by now; main never had the plan.
    assert_eq!(git(&repo, &["rev-parse", "main"]), head);
    assert_eq!(git(&repo, &["ls-tree", "-r", "--name-only", "main"]), "README.md");
}

// ── side chats ──

/// A turn answering `text` under Claude Code's session for the call: a fork
/// gets a session of its own (`fork-1`), and carries on in it.
fn forking(text: &str) -> String {
    format!(
        r#"case "$*" in *--fork-session*|*"--resume fork-1"*) S=fork-1;; *) S=sess-1;; esac
cat <<EOF
{{"type":"system","subtype":"init","model":"claude-test","session_id":"$S"}}
{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"{text}"}}}}}}
{{"type":"result","subtype":"success","is_error":false,"result":"{text}","usage":{{"input_tokens":30,"output_tokens":10}}}}
EOF"#
    )
}

/// The events inside side chat `side`, as it published them.
fn inside(events: &[Event], side: u64) -> Vec<Event> {
    events.iter().filter_map(|e| if let Event::SideChat { side: s, event, .. } = e { (*s == side).then(|| (**event).clone()) } else { None }).collect()
}

fn side_turn_ended(e: &Event) -> bool {
    matches!(e, Event::SideChat { event, .. } if matches!(**event, Event::TurnEnded { .. }))
}

#[tokio::test]
async fn a_side_chat_forks_the_members_conversation_read_only_and_never_adds_to_it() {
    let cwd = scratch("cwd");
    let (claude, recorded) = recording_claude(&forking("ok"));
    let home = squad_home(&[&cwd]);
    let (handle, mut events) = runtime::start(Config { equipe_binary: Some("/opt/equipe".into()), ..config(&claude, &home, false) });
    add(&handle, &mut events, 2, member(&cwd, "frontend")).await;
    handle.send(Command::Submit { session: 2, text: "fix the header".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let before = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 2).unwrap();

    handle.send(Command::StartSideChat { session: 2, side: 77, passage: "the header is fixed".into() });
    let opened = until(&mut events, |e| matches!(e, Event::SideChatOpened { .. })).await;
    assert!(matches!(opened.last(), Some(Event::SideChatOpened { session: 2, side: 77, search: true, squad: Some(s) }) if s == "acme"), "{opened:?}");
    handle.send(Command::SideChatSubmit { session: 2, side: 77, passage: "the header is fixed".into(), text: "why?".into() });
    let seen = until(&mut events, side_turn_ended).await;
    // Its words travel inside it, never as the member's.
    assert!(!seen.iter().any(|e| e.session() == Some(2)), "nothing of it in the member's conversation: {seen:#?}");
    let said = inside(&seen, 77);
    assert!(matches!(&said[0], Event::UserMessage { session: 77, text, .. } if text == "why?"), "{said:?}");
    assert!(said.iter().any(|e| matches!(e, Event::TextDelta { session: 77, text } if text == "ok")));
    assert!(matches!(said.last(), Some(Event::TurnEnded { session: 77, outcome: TurnOutcome::Completed, usage: Some(_) })));

    // On the member's engine, from its own session forked, with reading and the web only.
    let call = latest_call(&recorded, |p| p.contains("[equipe: side chat]")).await;
    assert_eq!(arg(&call, "--resume"), Some("sess-1"));
    assert!(call.iter().any(|a| a == "--fork-session"), "the member's session itself never goes on: {call:?}");
    assert_eq!(arg(&call, "--tools"), Some("Read,Grep,Glob,WebSearch,WebFetch"));
    assert_eq!(arg(&call, "--permission-mode"), Some("dontAsk"));
    assert_eq!(arg(&call, "--mcp-config"), Some(r#"{"mcpServers":{}}"#), "no board");
    assert!(call.iter().any(|a| a == "--strict-mcp-config"));
    assert!(!call.iter().any(|a| a.contains("mcp__equipe") || a == "--append-system-prompt" || a == "--plugin-dir" || a == "--permission-prompt-tool"), "{call:?}");
    assert!(arg(&call, "--settings").is_some_and(|s| s.contains("/opt/equipe hook --side-chat")), "equipe's guard on every call");
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("> the header is fixed") && prompt.ends_with("why?"), "{prompt}");

    // Its next message goes on in the fork, as only what the person said.
    handle.send(Command::SideChatSubmit { session: 2, side: 77, passage: "the header is fixed".into(), text: "and then?".into() });
    until(&mut events, side_turn_ended).await;
    let call = latest_call(&recorded, |p| p == "and then?").await;
    assert_eq!(arg(&call, "--resume"), Some("fork-1"));
    assert!(!call.iter().any(|a| a == "--fork-session"));

    // The member's conversation is as it was, and its next turn its own session's.
    let after = handle.snapshot("acme").await.sessions.into_iter().find(|s| s.session == 2).unwrap();
    assert_eq!(after.recent, before.recent, "the side chat added nothing to it");
    assert_eq!(after.tokens, before.tokens + 2 * 40, "what it used counts toward the member's");
    handle.send(Command::Submit { session: 2, text: "next".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let call = latest_call(&recorded, |p| p.contains("next")).await;
    assert_eq!(arg(&call, "--resume"), Some("sess-1"), "never the fork");

    // Closed, it is let go.
    handle.send(Command::CloseSideChat { side: 77 });
    until(&mut events, |e| matches!(e, Event::SideChatClosed { side: 77, .. })).await;
}

#[tokio::test]
async fn one_side_chat_a_conversation_and_the_conversation_closing_takes_it() {
    let cwd = scratch("cwd");
    let claude = fake_claude(true, &forking("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&cwd]), false));
    add(&handle, &mut events, 2, member(&cwd, "frontend")).await;
    handle.send(Command::StartSideChat { session: 2, side: 1, passage: "a".into() });
    until(&mut events, |e| matches!(e, Event::SideChatOpened { side: 1, .. })).await;
    handle.send(Command::StartSideChat { session: 2, side: 2, passage: "b".into() });
    let seen = until(&mut events, |e| matches!(e, Event::SideChatOpened { side: 2, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::SideChatClosed { side: 1, .. })), "another about it lets the first go");
    // A member with no conversation yet: a fresh one, told the conversation in short.
    handle.send(Command::SideChatSubmit { session: 2, side: 2, passage: "b".into(), text: "why?".into() });
    let said = inside(&until(&mut events, side_turn_ended).await, 2);
    assert!(said.iter().any(|e| matches!(e, Event::TextDelta { text, .. } if text == "ok")), "{said:?}");
    handle.send(Command::Close { session: 2 });
    until(&mut events, |e| matches!(e, Event::SideChatClosed { side: 2, .. })).await;
}

// ── a lane's own temporary folder ──

/// Each lane's temporary folder as its turn saw it: `(kind, TMPDIR, TMP, TEMP)`, `kind` being
/// `ticket` for a ticket's turn and `desk` for any other.
fn temp_seen(dir: &Path) -> Vec<(String, String, String, String)> {
    let mut seen = Vec::new();
    // A turn writes its file aside and moves it in whole: one half written is never read.
    for file in std::fs::read_dir(dir).unwrap().flatten().filter(|f| !f.file_name().to_string_lossy().starts_with('.')) {
        let text = std::fs::read_to_string(file.path()).unwrap();
        let mut lines = text.lines();
        let kind = lines.next().unwrap_or_default().to_owned();
        let value = |name: &str| lines.clone().find_map(|l| l.strip_prefix(&format!("{name}="))).unwrap_or_default().to_owned();
        seen.push((kind, value("TMPDIR"), value("TMP"), value("TEMP")));
    }
    seen
}

#[tokio::test]
async fn a_lane_works_in_a_temporary_folder_of_its_own_that_goes_with_its_ticket_and_no_other_squads() {
    let repo = repo();
    let envs = scratch("envs");
    let turn = format!(
        "case \"$*\" in *\"You're on T-\"*) k=ticket;; *) k=desk;; esac\n{{ echo $k; env | grep -E '^(TMPDIR|TMP|TEMP)='; }} > '{0}'/.$$\nmv '{0}'/.$$ '{0}'/$$\n{1}",
        envs.display(),
        working_turn("HERO.md")
    );
    let (claude, recorded) = recording_claude(&turn);
    let home = squad_home(&[&repo]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;

    // At its desk, a member's folder is its own, under the squad's.
    handle.send(Command::Submit { session: 2, text: "hello".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    let desk = home.join("tmp").join("acme").join("frontend");
    let desk_str = desk.to_string_lossy().into_owned();
    assert!(temp_seen(&envs).contains(&("desk".into(), desk_str.clone(), desk_str.clone(), desk_str)), "{:?}", temp_seen(&envs));

    // On a ticket, the lane's: under the squad's, named for the ticket, and the fence lets it be written.
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    let call = latest_call(&recorded, |p| p.starts_with("[equipe] You're on T-1")).await;
    let lane = home.join("tmp").join("acme").join("t1");
    let lane_str = lane.to_string_lossy().into_owned();
    let ticket_env = ("ticket".to_owned(), lane_str.clone(), lane_str.clone(), lane_str.clone());
    // The turn writes down what it saw a moment after its call is recorded.
    for _ in 0..LOOKS {
        if temp_seen(&envs).iter().any(|seen| seen.0 == "ticket") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(temp_seen(&envs).contains(&ticket_env), "{:?}", temp_seen(&envs));
    assert!(lane.is_dir(), "made before the turn");
    let settings = settings_of(&call);
    let writable = settings["sandbox"]["filesystem"]["allowWrite"].as_array().unwrap();
    assert!(writable.iter().any(|p| *p == lane_str), "{writable:?}");

    // Something left running in it, and the same number's folder of another squad doing the same.
    let others = home.join("tmp").join("other").join("t1");
    std::fs::create_dir_all(&others).unwrap();
    std::fs::write(lane.join("shot.png"), b"x").unwrap();
    std::fs::write(others.join("shot.png"), b"x").unwrap();
    let sleeper = |cwd: &Path| Process::new("sleep").arg("60").current_dir(cwd).stdin(std::process::Stdio::null()).spawn().unwrap();
    let (mut mine, mut theirs) = (sleeper(&lane), sleeper(&others));

    // The ticket is merged: its folder goes, and what ran in it stops; the other squad's stays.
    let handed = tool(&handle, "frontend", "submit_for_review", serde_json::json!({ "summary": "Done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Review)).await;
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.status == TicketStatus::Done)).await;
    for _ in 0..200 {
        if !lane.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!lane.exists(), "the ticket's folder is removed");
    assert!(mine.wait().is_ok(), "what ran in it stopped");
    assert!(others.join("shot.png").exists() && theirs.try_wait().unwrap().is_none(), "another squad's T-1 is left alone");
    assert!(desk.is_dir(), "a desk's folder isn't a ticket's to clear");
    let _ = (theirs.kill(), theirs.wait());
}

// ── context hygiene: fresh sessions at a budget, capped tool answers, obsolete tickets ──

/// A turn that reports `used` tokens of context in a 1M window — a long conversation
/// that hasn't come near its window, which only the token budget catches.
fn answering_in_a_long_window(text: &str, used: u64) -> String {
    format!(
        r#"cat <<EOF
{{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}}
{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}}],"usage":{{"input_tokens":5,"cache_read_input_tokens":{used},"cache_creation_input_tokens":0,"output_tokens":0}}}}}}
{{"type":"result","subtype":"success","is_error":false,"result":"{text}","usage":{{"input_tokens":5,"cache_read_input_tokens":{used},"output_tokens":2}},"modelUsage":{{"claude-test":{{"contextWindow":1000000}}}}}}
EOF"#
    )
}

const ROTATED: &str = "Context refreshed: continued in a fresh session with a summary";

fn rotated(events: &[Event]) -> usize {
    events.iter().filter(|e| matches!(e, Event::Notice { text, .. } if text.contains(ROTATED))).count()
}

async fn say_to(handle: &Handle, events: &mut UnboundedReceiver<Event>, session: u64, text: &str) -> Vec<Event> {
    handle.send(Command::Submit { session, text: text.into(), about: None });
    until(events, |e| matches!(e, Event::TurnEnded { session: s, .. } if *s == session)).await
}

#[tokio::test]
async fn a_desk_conversation_at_its_token_budget_goes_on_in_a_fresh_session_opened_with_a_packet() {
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (claude, recorded) = recording_claude(&answering_in_a_long_window("Noted: Postgres it is.", 260_000));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;

    // 26% of a 1M window: far from full, over the desk's 250k budget.
    let first = say_to(&handle, &mut events, 1, "which database for the API?").await;
    assert_eq!(rotated(&first), 0, "the first turn has no conversation to refresh");
    let second = say_to(&handle, &mut events, 1, "and the pricing page?").await;
    assert_eq!(rotated(&second), 1, "{second:#?}");
    let call = calls(&recorded).pop().unwrap();
    assert_eq!(arg(&call, "--resume"), None, "a fresh engine session, not the old one");
    let prompt = arg(&call, "-p").unwrap();
    // The packet: the last exchanges verbatim, then the person's new message.
    assert!(prompt.contains("fresh session of the same conversation") && prompt.contains("260k tokens"), "{prompt}");
    assert!(prompt.contains("which database for the API?") && prompt.contains("Noted: Postgres it is."), "{prompt}");
    assert!(prompt.ends_with("and the pricing page?"), "{prompt}");
    // Counted for the usage report.
    let counted = Journal::for_squad(&home, "acme").unwrap().rotations_since(0).unwrap();
    assert_eq!(counted, vec![("desk".to_owned(), 1, 260_005)]);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_conversation_under_its_budget_keeps_its_session() {
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (claude, recorded) = recording_claude(&answering_in_a_long_window("ok", 100_000));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    say_to(&handle, &mut events, 1, "first").await;
    let second = say_to(&handle, &mut events, 1, "second").await;
    assert_eq!(rotated(&second), 0);
    let call = calls(&recorded).pop().unwrap();
    assert_eq!(arg(&call, "--resume"), Some("sess-1"), "the same conversation goes on");
    assert!(!arg(&call, "-p").unwrap().contains("fresh session"));
    assert!(Journal::for_squad(&home, "acme").unwrap().rotations_since(0).unwrap().is_empty());
    handle.shutdown().await;
}

#[tokio::test]
async fn with_rotation_off_a_long_conversation_goes_on_as_before() {
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    Journal::for_squad(&home, "acme").unwrap().set_context_rotation(false).unwrap();
    let (claude, recorded) = recording_claude(&answering_in_a_long_window("ok", 400_000));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    say_to(&handle, &mut events, 1, "first").await;
    let second = say_to(&handle, &mut events, 1, "second").await;
    assert_eq!(rotated(&second), 0, "{second:#?}");
    assert_eq!(arg(&calls(&recorded).pop().unwrap(), "--resume"), Some("sess-1"));
    // Turned back on, it rotates at the next turn.
    Journal::for_squad(&home, "acme").unwrap().set_context_rotation(true).unwrap();
    let third = say_to(&handle, &mut events, 1, "third").await;
    assert_eq!(rotated(&third), 1);
    handle.shutdown().await;
}

#[tokio::test]
async fn nothing_rotates_while_a_question_waits_on_the_person_and_it_does_once_answered() {
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let (claude, recorded) = recording_claude(&answering_in_a_long_window("ok", 400_000));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    say_to(&handle, &mut events, 1, "first").await;
    let asked = tool(&handle, "pm", "ask_decision", serde_json::json!({ "questions": [{ "question": "Which store?", "options": ["Redis", "SQLite"] }] })).await;
    assert!(!asked.is_error, "{asked:?}");
    let seen = until(&mut events, |e| matches!(e, Event::QuestionsAsked { .. })).await;
    let set = seen.iter().find_map(|e| if let Event::QuestionsAsked { questions, .. } = e { Some(questions.clone()) } else { None }).unwrap();

    // Over budget, but a question is open: the same session.
    let during = say_to(&handle, &mut events, 1, "meanwhile, status?").await;
    assert_eq!(rotated(&during), 0, "{during:#?}");
    assert_eq!(arg(&calls(&recorded).pop().unwrap(), "--resume"), Some("sess-1"));

    // Answered: the next turn may refresh.
    handle.send(Command::AnswerQuestions { squad: "acme".into(), id: set.id, answers: vec![equipe_core::protocol::decide::Answer { picked: vec![0], ..Default::default() }], about: None });
    let after = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert_eq!(rotated(&after), 1, "{after:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn nothing_rotates_in_the_middle_of_a_turn() {
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    // A turn that takes a moment, reporting a long context when it ends.
    let (claude, _recorded) = recording_claude(&format!("case \"$*\" in *slow*) sleep 2;; esac\n{}", answering_in_a_long_window("ok", 400_000)));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&cwd, "pm")).await;
    say_to(&handle, &mut events, 1, "first").await;
    // The second turn starts afresh (400k over budget) and runs slowly; the
    // person speaks while it works — read by the running turn, not a new session.
    handle.send(Command::Submit { session: 1, text: "slow second".into(), about: None });
    until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains(ROTATED))).await;
    handle.send(Command::Submit { session: 1, text: "one more thing".into(), about: None });
    let rest = until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    assert_eq!(rotated(&rest), 0, "no second refresh inside the turn: {rest:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_ticket_conversation_over_its_budget_is_refreshed_with_the_ticket_its_criteria_and_the_last_exchanges() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    let (claude, recorded) = recording_claude(&answering_in_a_long_window("Wired the limiter in src/login.rs; tests next.", 320_000));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let body = "Rate limit the login.\n\nAcceptance criteria:\n- five tries a minute per address\n- tests pass";
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Login limiter", "body": body, "owner": "frontend" })).await;
    let run = run_in(&until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await, 2);
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;

    // The run's context is 320k, over the ticket budget of 300k: its next turn opens fresh.
    handle.send(Command::Submit { session: run, text: "go on with the tests".into(), about: None });
    let seen = until(&mut events, |e| rotated(std::slice::from_ref(e)) == 1).await;
    assert_eq!(rotated(&seen), 1);
    let call = latest_call(&recorded, |p| p.contains("fresh session") && p.ends_with("go on with the tests")).await;
    assert_eq!(arg(&call, "--resume"), None, "a fresh engine session on the ticket");
    let prompt = arg(&call, "-p").unwrap();
    assert!(prompt.contains("fresh session of the same conversation"), "{prompt}");
    assert!(prompt.contains("T-1 Login limiter") && prompt.contains("five tries a minute per address") && prompt.contains("tests pass"), "the ticket and its criteria: {prompt}");
    assert!(prompt.contains("Wired the limiter in src/login.rs"), "the last exchange: {prompt}");
    assert!(prompt.contains("the worktree is exactly as you left it"), "nothing moved: {prompt}");
    assert!(prompt.ends_with("go on with the tests") && prompt.matches("go on with the tests").count() == 1, "the message follows the packet once: {prompt}");
    // The ticket's own record, and the usage report's count.
    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert!(journal.ticket_history(1).unwrap().iter().any(|(_, kind, _)| kind == "context refreshed"));
    assert!(journal.rotations_since(0).unwrap().iter().any(|(kind, n, _)| kind == "ticket" && *n >= 1));
    handle.shutdown().await;
}

#[tokio::test]
async fn a_long_board_comes_in_pages_each_within_the_cap() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    let (claude, _recorded) = recording_claude(&answering("ok"));
    // Ideas wait on nothing: a board of 400 tickets with long titles, written before the title rule.
    {
        let journal = Journal::for_squad(&home, "acme").unwrap();
        for n in 0..400 {
            let long = Ticket { status: TicketStatus::Idea, ..old_ticket(&format!("Idea number {n} for the roadmap: {}", "a long title ".repeat(10))) };
            journal.create_ticket(&long).unwrap();
        }
    }
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let page = tool(&handle, "pm", "board", serde_json::json!({})).await;
    assert!(!page.is_error);
    assert!(page.text.contains("more open ticket(s) not shown") && page.text.contains("call `board` with `after: "), "{}", page.text);
    assert!(equipe_core::tool_cap::tokens_of(&page.text) <= equipe_core::tool_cap::MAX_TOOL_TOKENS + 100, "{} tokens", equipe_core::tool_cap::tokens_of(&page.text));
    let last: u32 = page.text.rsplit("`after: ").next().unwrap().split(['`', ',']).next().unwrap().parse().unwrap();
    let next = tool(&handle, "pm", "board", serde_json::json!({ "after": last })).await;
    assert!(next.text.contains(&format!("T-{}", last + 1)) && !next.text.contains(&format!("T-{last} ")), "{}", next.text);
    // The status filter narrows it.
    let todos = tool(&handle, "pm", "board", serde_json::json!({ "status": "todo" })).await;
    assert!(todos.text.contains("No open ticket is todo."), "{}", todos.text);
    handle.shutdown().await;
}

/// Put `title` on the board for `owner` as a code ticket of the PM's.
async fn put_on_board(handle: &Handle, title: &str, owner: &str, depends_on: &[u32]) -> String {
    let made = tool(handle, "pm", "create_ticket", serde_json::json!({ "title": title, "body": "-", "owner": owner, "depends_on": depends_on })).await;
    assert!(!made.is_error, "{made:?}");
    made.text
}

#[tokio::test]
async fn a_ticket_whose_blocker_was_cancelled_is_held_for_the_pm_until_the_pm_confirms() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    let (claude, recorded) = recording_claude(&format!("case \"$*\" in *\"You're on T-\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    // T-1 is for a role nobody on the squad holds; T-2 waits for it.
    put_on_board(&handle, "Fix the merge conflicts in the login branch", "qa", &[]).await;
    put_on_board(&handle, "Integrate the login branch after the conflict fix", "frontend", &[1]).await;
    let dropped = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 1, "status": "cancelled" })).await;
    assert!(!dropped.is_error, "{dropped:?}");

    // Not started: held, told to the PM once.
    let held = until(&mut events, |e| matches!(e, Event::Notice { session: 1, text, .. } if text.contains("was held, not started"))).await;
    assert!(matches!(held.last(), Some(Event::Notice { text, .. }) if text.contains("T-2") && text.contains("T-1, which it waits on, was cancelled")), "{held:#?}");
    assert!(!within(&mut events, 600).await.iter().any(|e| matches!(e, Event::WorkStarted { .. })), "T-2 must not start");
    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert!(journal.ticket_history(2).unwrap().iter().any(|(_, kind, _)| kind == "held for the PM"));
    // It is on the PM's brief, for its next message.
    say_to(&handle, &mut events, 1, "status?").await;
    let prompt = calls(&recorded).into_iter().rev().find_map(|c| arg(&c, "-p").filter(|p| p.contains("status?")).map(str::to_owned)).unwrap();
    assert!(prompt.contains("T-2 \"Integrate the login branch after the conflict fix\" was held, not started"), "{prompt}");

    // The PM confirms by touching the ticket: it starts.
    let confirmed = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 2 })).await;
    assert!(!confirmed.is_error, "{confirmed:?}");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn a_second_ticket_with_the_same_title_is_held_and_one_that_only_looks_alike_is_not() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    let (claude, _recorded) = recording_claude(&format!("case \"$*\" in *\"You're on T-\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    put_on_board(&handle, "Rate limit the login endpoint", "frontend", &[]).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;

    // The same title, differently written, while the first is under way: held.
    put_on_board(&handle, "  rate-limit the LOGIN endpoint ", "frontend", &[]).await;
    let held = until(&mut events, |e| matches!(e, Event::Notice { session: 1, text, .. } if text.contains("was held, not started"))).await;
    assert!(matches!(held.last(), Some(Event::Notice { text, .. }) if text.contains("T-1 has the same title")), "{held:#?}");
    assert!(!within(&mut events, 600).await.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })));

    // A different ticket on a like subject is no twin: it starts.
    put_on_board(&handle, "Rate limit the signup endpoint", "frontend", &[]).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 3, .. })).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn with_the_obsolete_check_off_a_twin_starts_as_before() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    Journal::for_squad(&home, "acme").unwrap().set_context_obsolete_check(false).unwrap();
    let (claude, _recorded) = recording_claude(&format!("case \"$*\" in *\"You're on T-\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    put_on_board(&handle, "Rate limit the login endpoint", "frontend", &[]).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    put_on_board(&handle, "Rate limit the login endpoint", "frontend", &[]).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn a_run_whose_ticket_is_cancelled_by_any_path_is_stopped_and_its_session_closed() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    let (claude, _recorded) = recording_claude(&format!("case \"$*\" in *\"You're on T-\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    put_on_board(&handle, "Hero", "frontend", &[]).await;
    let run = run_in(&until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await, 2);

    // The person's cancel stops it at once.
    handle.send(Command::Cancel { squad: "acme".into(), ticket: 1, by: None, why: None });
    let seen = until(&mut events, |e| matches!(e, Event::SessionClosed { session } if *session == run)).await;
    assert!(seen.iter().any(|e| matches!(e, Event::WorkEnded { ticket: 1, .. })), "{seen:#?}");

    // A ticket cancelled behind the runtime's back (another process writing the
    // journal) is caught the next time the board is looked at.
    put_on_board(&handle, "Footer", "frontend", &[]).await;
    let run = run_in(&until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await, 2);
    let journal = Journal::for_squad(&home, "acme").unwrap();
    let mut footer = journal.ticket(2).unwrap().unwrap();
    footer.status = TicketStatus::Cancelled;
    journal.save_ticket(&footer).unwrap();
    tool(&handle, "pm", "board", serde_json::json!({})).await;
    let seen = until(&mut events, |e| matches!(e, Event::SessionClosed { session } if *session == run)).await;
    assert!(seen.iter().any(|e| matches!(e, Event::WorkEnded { ticket: 2, .. })), "{seen:#?}");
    assert!(journal.ticket_history(2).unwrap().iter().any(|(_, kind, _)| kind == "stopped early"));
    handle.shutdown().await;
}

#[tokio::test]
async fn a_reviews_copy_goes_when_its_review_is_over_and_an_open_reviews_stays() {
    let site = repo();
    let home = squad_home(&[&site]);
    let copies = home.join("squads").join("acme").join("review-copies");
    let copy = |name: &str| {
        let dir = copies.join(name);
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("node_modules").join("big.bin"), b"x").unwrap();
        dir
    };
    {
        let journal = Journal::for_squad(&home, "acme").unwrap();
        let ticket = |title: &str, status, owner: &str| Ticket { extra: false, summary: None,
            id: 0,
            title: title.into(),
            body: "-".into(),
            status,
            owner: Some(owner.into()),
            assignee: None,
            project: Some(site.clone()),
            depends_on: Vec::new(),
            branch: None,
            worktree: None,
            execution: None,
            merged: None,
            off_main: None,
            design_qa: None, landing: false,
            plan: None,
            model: None,
            flow: None,
            kind: equipe_core::protocol::TicketKind::Task,
            created_by: "equipe".into(),
            note: None,
            asks: vec![],
            label: None, remaining: Vec::new(),
            images: Vec::new(),
            updated_at: None,
            started_at: None,
            app: None,
            priority: Default::default(),
            rank: 0,
        };
        let change = journal.create_ticket(&ticket("Settings screen", TicketStatus::Review, "frontend")).unwrap();
        for (title, status, owner) in [("QA run: Settings screen", TicketStatus::Todo, "qa"), ("Security check: Settings screen", TicketStatus::Todo, "security"), ("QA run: Settings screen", TicketStatus::Done, "qa")] {
            let review = journal.create_ticket(&ticket(title, status, owner)).unwrap();
            journal.start_independent_review(review, change, owner, 1).unwrap();
        }
    }
    // T-2 and T-3 are open reviews; T-4's review was over before this daemon (a copy from before equipe removed them).
    let (cancelled, open, leftover, odd) = (copy("T-2"), copy("T-3"), copy("T-4"), copy("T-96x"));
    let (claude, _recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    for _ in 0..200 {
        if std::fs::symlink_metadata(&leftover).is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(std::fs::symlink_metadata(&leftover).is_err(), "a closed review's copy left on disk goes at start");

    // A review cancelled: its copy goes; the other review's stays, and so does a folder equipe didn't make.
    handle.send(Command::Cancel { squad: "acme".into(), ticket: 2, by: None, why: None });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Cancelled)).await;
    for _ in 0..200 {
        if std::fs::symlink_metadata(&cancelled).is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(std::fs::symlink_metadata(&cancelled).is_err(), "the cancelled review's copy is removed");
    assert!(open.join("node_modules").join("big.bin").exists(), "an open review's copy stays");
    assert!(odd.join("node_modules").join("big.bin").exists(), "not named T-<n>: never touched");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_cancel_by_equipe_is_never_said_as_the_persons() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    let (claude, _recorded) = recording_claude(&format!("case \"$*\" in *\"You're on T-\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    put_on_board(&handle, "Hero", "frontend", &[]).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;

    // A host's operator cancels a ticket under way: the line names equipe, never "You".
    handle.send(Command::Cancel { squad: "acme".into(), ticket: 1, by: Some("equipe".into()), why: None });
    let seen = until(&mut events, |e| matches!(e, Event::WorkEnded { ticket: 1, .. })).await;
    let seen = [seen, within(&mut events, 300).await].concat();
    let notices: Vec<&String> = seen.iter().filter_map(|e| if let Event::Notice { text, .. } = e { Some(text) } else { None }).collect();
    assert!(notices.iter().any(|t| t.contains("equipe cancelled T-1")), "{notices:#?}");
    assert!(!notices.iter().any(|t| t.contains("You cancelled")), "{notices:#?}");
    let journal = Journal::for_squad(&home, "acme").unwrap();
    assert!(journal.ticket_history(1).unwrap().iter().any(|(by, kind, _)| by == "equipe" && kind == "cancelled"), "{:#?}", journal.ticket_history(1).unwrap());
    // The snapshot says who and why, for the platform (it gives back what work cancelled by equipe cost).
    let snap = handle.snapshot("acme").await;
    assert_eq!(snap.cancels, [equipe_core::protocol::TicketCancel { ticket: 1, by: "equipe".into(), why: Some("equipe".into()) }]);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_cancel_says_why_when_its_canceller_does() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    let (claude, _recorded) = recording_claude(&format!("case \"$*\" in *\"You're on T-\"*) exec sleep 30;; esac\n{}", answering("ok")));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    put_on_board(&handle, "Hero", "frontend", &[]).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    handle.send(Command::Cancel { squad: "acme".into(), ticket: 1, by: Some("equipe".into()), why: Some("stuck".into()) });
    until(&mut events, |e| matches!(e, Event::WorkEnded { ticket: 1, .. })).await;
    let snap = handle.snapshot("acme").await;
    assert_eq!(snap.cancels, [equipe_core::protocol::TicketCancel { ticket: 1, by: "equipe".into(), why: Some("stuck".into()) }]);
    handle.shutdown().await;
}

// ── the standard window, and the engines' own compaction as a backstop ──

/// A turn that writes down whether the 1M window was left out for it.
fn noting_the_window(file: &Path, turn: &str) -> String {
    format!("printf '[%s]\\n' \"$CLAUDE_CODE_DISABLE_1M_CONTEXT\" >> '{}'\n{turn}", file.display())
}

fn window_notes(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file).unwrap_or_default().lines().map(str::to_owned).collect()
}

#[tokio::test]
async fn members_run_on_the_standard_window_unless_the_squad_or_the_ticket_asks_for_the_large_one() {
    let repo = repo();
    let home = squad_home(&[&repo]);
    let notes = scratch("window").join("notes");
    let (claude, recorded) = recording_claude(&noting_the_window(&notes, &answering("ok")));
    let (handle, mut events) = runtime::start(Config { persist: true, ..with_tools(&claude, &home) });
    add(&handle, &mut events, 1, member(&repo, "pm")).await;

    // The standard window: Claude Code is told to leave its 1M variants out, and the desk compacts with room to spare
    // for one big step (a PM at 195k failed with "Prompt is too long", 2026-11-28).
    say_to(&handle, &mut events, 1, "first").await;
    assert_eq!(window_notes(&notes), ["[1]"]);
    assert_eq!(arg(&calls(&recorded).pop().unwrap(), "--autocompact"), Some("160000"));

    // The squad allows the large window: not left out, and Claude Code's own compaction asked for at the desk's budget.
    let journal = Journal::for_squad(&home, "acme").unwrap();
    journal.set_context_window_large(true).unwrap();
    say_to(&handle, &mut events, 1, "second").await;
    assert_eq!(window_notes(&notes), ["[1]", "[]"]);
    assert_eq!(arg(&calls(&recorded).pop().unwrap(), "--autocompact"), Some("300000"));

    // Native compaction off: no window flag either.
    journal.set_context_native_compact(false).unwrap();
    say_to(&handle, &mut events, 1, "third").await;
    assert!(!calls(&recorded).pop().unwrap().iter().any(|a| a == "--autocompact"));

    // Back to standard; a ticket that says it needs the large window gets it, alone.
    journal.set_context_window_large(false).unwrap();
    journal.set_context_native_compact(true).unwrap();
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let body = "Integrate the big branch.\n\ncontext: large\n\nAcceptance: it merges.";
    // (Serving none of the three things the person said: with several open, the PM says so.)
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Integrate the big branch", "body": body, "owner": "frontend", "request": 0 })).await;
    assert!(!made.is_error, "{made:?}");
    let run = run_in(&until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await, 2);
    until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    let call = latest_call(&recorded, |p| p.contains("You're on T-1")).await;
    assert_eq!(arg(&call, "--autocompact"), Some("360000"), "a ticket's budget");
    assert_eq!(window_notes(&notes).last().map(String::as_str), Some("[]"));
    handle.shutdown().await;
}

/// Backdate what the journal kept about conversations: `(id, seconds ago)`,
/// for the conversation itself and each line said in it.
fn age_conversations(home: &Path, ages: &[(u64, i64)]) {
    let db = rusqlite::Connection::open(journal::squad_dir(home, "acme").join("squad.db")).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    for &(id, ago) in ages {
        db.execute("UPDATE conversations SET updated_at = ?1 WHERE id = ?2", rusqlite::params![now - ago, id as i64]).unwrap();
        db.execute("UPDATE entries SET at = ?1 WHERE session = ?2", rusqlite::params![now - ago, id as i64]).unwrap();
    }
}

const HOUR: i64 = 60 * 60;
const DAY: i64 = 24 * HOUR;

#[tokio::test]
async fn conversations_left_alone_are_put_away_by_equipe_and_nothing_else_is() {
    let site = named("site");
    let (claude, _) = recording_claude(&answering_per_call("ok"));
    let home = squad_home(&[&site]);
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&site, "pm")).await;
        // 50: said, long quiet. 51: the same, pinned. 52: said, a day ago.
        for id in [50, 51, 52] {
            handle.send(Command::NewConversation { squad: "acme".into(), session: id, project: None });
            until(&mut events, |e| matches!(e, Event::LaneOpened { session, .. } if *session == id)).await;
            handle.send(Command::Submit { session: id, text: format!("about {id}"), about: None });
            until(&mut events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == id)).await;
        }
        // 53: an empty draft two days old. 54: one an hour old.
        for id in [53, 54] {
            handle.send(Command::NewConversation { squad: "acme".into(), session: id, project: None });
            until(&mut events, |e| matches!(e, Event::LaneOpened { session, .. } if *session == id)).await;
        }
        handle.send(Command::PinConversation { session: 51, pinned: true });
        until(&mut events, |e| matches!(e, Event::ConversationPinned { session: 51, pinned: true })).await;
        handle.shutdown().await;
    }
    age_conversations(&home, &[(50, 4 * DAY), (51, 4 * DAY), (52, DAY), (53, 2 * DAY), (54, HOUR)]);

    // At start the daemon looks once.
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    let seen = until(&mut events, |e| matches!(e, Event::PutAwayChanged { .. })).await;
    let Some(Event::PutAwayChanged { list, .. }) = seen.last() else { panic!("{seen:#?}") };
    let mut away: Vec<_> = list.iter().map(|c| (c.session, c.auto)).collect();
    away.sort();
    assert_eq!(away, [(50, true), (53, true)], "the long quiet and the old empty draft, recorded as equipe's doing");
    let snapshot = handle.snapshot("acme").await;
    let mut kept: Vec<_> = snapshot.sessions.iter().filter_map(|s| s.lane.as_ref().map(|l| (s.session, l.pinned, l.active > 0))).collect();
    kept.sort();
    assert_eq!(kept, [(51, true, true), (52, false, true), (54, false, true)], "pinned, recent and fresh stay; each says when it was last used");

    // Put away is not deleted: it comes back.
    handle.send(Command::ReopenConversation { squad: "acme".into(), session: 50 });
    until(&mut events, |e| matches!(e, Event::ConversationBack { session: 50, .. })).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn with_tidying_off_nothing_is_put_away() {
    let site = named("site");
    let (claude, _) = recording_claude(&answering_per_call("ok"));
    let home = squad_home(&[&site]);
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&site, "pm")).await;
        handle.send(Command::NewConversation { squad: "acme".into(), session: 50, project: None });
        until(&mut events, |e| matches!(e, Event::LaneOpened { session: 50, .. })).await;
        handle.send(Command::Submit { session: 50, text: "about 50".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: 50, .. })).await;
        assert!(!handle.snapshot("acme").await.auto_put_away_off, "on unless turned off");
        handle.send(Command::SetAutoPutAway { squad: "acme".into(), on: false });
        until(&mut events, |e| matches!(e, Event::AutoPutAwayChanged { on: false, .. })).await;
        handle.shutdown().await;
    }
    age_conversations(&home, &[(50, 30 * DAY)]);
    let (handle, _events) = runtime::start(config(&claude, &home, true));
    tokio::time::sleep(Duration::from_secs(2)).await;
    let snapshot = handle.snapshot("acme").await;
    assert!(snapshot.auto_put_away_off);
    assert!(snapshot.sessions.iter().any(|s| s.session == 50) && snapshot.put_away.is_empty(), "a month old, and still on the list");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_conversation_whose_first_turn_failed_is_named_after_the_persons_first_words() {
    let site = named("site");
    let claude = fake_claude(true, "exit 1");
    let home = squad_home(&[&site]);
    {
        let (handle, mut events) = runtime::start(config(&claude, &home, true));
        add(&handle, &mut events, 1, member(&site, "pm")).await;
        handle.send(Command::NewConversation { squad: "acme".into(), session: 50, project: None });
        until(&mut events, |e| matches!(e, Event::LaneOpened { session: 50, .. })).await;
        handle.send(Command::Submit { session: 50, text: "Fix the checkout total.\nIt shows tax twice.".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: 50, .. })).await;
        handle.shutdown().await;
    }
    // Just now: the engine's name may still come.
    let (handle, _events) = runtime::start(config(&claude, &home, true));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(handle.snapshot("acme").await.sessions.iter().find(|s| s.session == 50).is_some_and(|s| s.title.is_none()));
    handle.shutdown().await;

    age_conversations(&home, &[(50, 2 * HOUR)]);
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    until(&mut events, |e| matches!(e, Event::ConversationTitle { session: 50, title, named: false } if title == "Fix the checkout total")).await;
    handle.shutdown().await;
}


#[tokio::test]
async fn the_pm_marks_extra_work_and_can_mark_it_needed_again_while_it_runs() {
    let repo = repo();
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&repo]), false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::Submit { session: 1, text: "Let's build the website for the launch next week".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Add a confetti burst on sign-up", "body": "-", "owner": "frontend", "extra": true })).await;
    assert!(!made.is_error, "{made:?}");
    let needed = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Sign-up works on phones", "body": "-", "owner": "frontend" })).await;
    assert!(!needed.is_error, "{needed:?}");
    let board = handle.snapshot("acme").await.tickets;
    let extra_of = |id| board.iter().find(|t| t.id == id).map(|t| t.extra);
    assert_eq!((extra_of(1), extra_of(2)), (Some(true), Some(false)), "extra only when the PM says");
    let marked = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 1, "extra": false })).await;
    assert!(!marked.is_error && marked.text.contains("needed"), "{marked:?}");
    assert!(!handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == 1).unwrap().extra);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_title_is_a_short_outcome_in_the_squads_language_and_a_rename_keeps_the_old_one() {
    let repo = repo();
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &squad_home(&[&repo]), false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    // The person writes in English: that is the language a title is held to.
    handle.send(Command::Submit { session: 1, text: "Let's build the website for the launch next week".into(), about: None });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    for (title, said) in [
        ("[T-1326 continue] Save the six forms", "bracketed prefix"),
        ("Check the exit-plan sheets (T-896)", "T-896"),
        ("Save, edit, then submit → withdraw", "arrow"),
        ("Verify all four exit-plan sheets after deployment and publish the fund-map report", "characters"),
        ("Publish the fund-map re…", "ellipsis"),
        ("구글시트를 서비스 계정에 공유", "English"),
    ] {
        let refused = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": title, "body": "-", "owner": "backend" })).await;
        assert!(refused.is_error && refused.text.contains(said), "{title}: {refused:?}");
    }
    assert!(handle.snapshot("acme").await.tickets.is_empty(), "nothing was written");
    // A good one goes in, with its label.
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Share the 3 sheets with the account", "body": "-", "owner": "backend", "label": "check" })).await;
    assert!(!made.is_error, "{made:?}");
    let bad_label = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Share the sheets", "body": "-", "label": "qa" })).await;
    assert!(bad_label.is_error && bad_label.text.contains("feature, fix, check"), "{bad_label:?}");
    let ticket = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == 1).unwrap();
    assert_eq!(ticket.label, Some(equipe_core::protocol::title::TicketLabel::Check));
    // A rename is held to the rule too; the old title stays in the history.
    let coded = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 1, "title": "TP-1~24 sheets" })).await;
    assert!(coded.is_error && coded.text.contains("TP-1"), "{coded:?}");
    let renamed = tool(&handle, "pm", "update_ticket", serde_json::json!({ "id": 1, "title": "Share the sheets with the account", "label": "chore" })).await;
    assert!(!renamed.is_error, "{renamed:?}");
    let ticket = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == 1).unwrap();
    assert_eq!((ticket.title.as_str(), ticket.label), ("Share the sheets with the account", Some(equipe_core::protocol::title::TicketLabel::Chore)));
    handle.send(Command::TicketHistory { squad: "acme".into(), ticket: 1 });
    let history = until(&mut events, |e| matches!(e, Event::TicketHistory { .. })).await;
    let Some(Event::TicketHistory { entries, .. }) = history.last() else { panic!("{history:#?}") };
    assert!(entries.iter().any(|e| e.kind == "retitled" && e.text == "Share the 3 sheets with the account"), "{entries:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_pm_retitles_open_tickets_that_break_the_rule_and_equipe_applies_only_what_the_pm_writes() {
    let repo = repo();
    let claude = fake_claude(true, &answering("ok"));
    let home = squad_home(&[&repo]);
    // Written before the rule: put straight into the board's file.
    {
        let journal = Journal::for_squad(&home, "acme").unwrap();
        for title in ["[T-1326 continue] ERP drafts: save → edit → submit", "Share the sheets with the account", "Verify all four exit-plan sheets after deployment and publish fund-map re…"] {
            journal.create_ticket(&old_ticket(title)).unwrap();
        }
        journal.create_ticket(&Ticket { status: TicketStatus::Done, ..old_ticket("Done and dusted (T-9)") }).unwrap();
    }
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let listed = tool(&handle, "pm", "retitle_open_tickets", serde_json::json!({})).await;
    assert!(!listed.is_error, "{listed:?}");
    assert!(listed.text.contains("T-1 ") && listed.text.contains("T-3 ") && !listed.text.contains("T-2 ") && !listed.text.contains("T-4 "), "{}", listed.text);
    assert!(listed.text.contains("Nothing has changed yet"), "{}", listed.text);
    let unchanged = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == 1).unwrap();
    assert!(unchanged.title.starts_with("[T-1326"), "listing changes nothing");
    // Only the PM's call applies; each title is held to the rule.
    let member = tool(&handle, "backend", "retitle_open_tickets", serde_json::json!({})).await;
    assert!(member.is_error, "{member:?}");
    let applied = tool(&handle, "pm", "retitle_open_tickets", serde_json::json!({ "titles": [
        { "id": 1, "title": "Check the six ERP drafts end to end", "label": "check" },
        { "id": 3, "title": "Still T-3 → broken" },
        { "id": 4, "title": "Done ticket" },
    ] })).await;
    assert!(!applied.is_error && applied.text.contains("Retitled 1: T-1"), "{applied:?}");
    assert!(applied.text.contains("T-3") && applied.text.contains("T-4: not an open ticket"), "{}", applied.text);
    let tickets = handle.snapshot("acme").await.tickets;
    let title = |id| tickets.iter().find(|t| t.id == id).unwrap().title.clone();
    assert_eq!(title(1), "Check the six ERP drafts end to end");
    assert!(title(3).ends_with('…'), "a refused title leaves the ticket as it was");
    assert_eq!(title(4), "Done and dusted (T-9)");
    handle.send(Command::TicketHistory { squad: "acme".into(), ticket: 1 });
    let history = until(&mut events, |e| matches!(e, Event::TicketHistory { .. })).await;
    let Some(Event::TicketHistory { entries, .. }) = history.last() else { panic!("{history:#?}") };
    assert!(entries.iter().any(|e| e.kind == "retitled" && e.text.starts_with("[T-1326")), "the old title is kept: {entries:?}");
    let again = tool(&handle, "pm", "retitle_open_tickets", serde_json::json!({})).await;
    assert!(again.text.contains("T-3 ") && !again.text.contains("T-1 "), "{}", again.text);
    handle.shutdown().await;
}

/// A ticket as the board had it before the title rule: written straight into the journal.
fn old_ticket(title: &str) -> Ticket {
    Ticket { extra: false, summary: None,
        id: 0,
        title: title.into(),
        body: "-".into(),
        status: TicketStatus::Todo,
        owner: Some("backend".into()),
        assignee: None,
        project: None,
        depends_on: Vec::new(),
        branch: None,
        worktree: None,
        execution: None,
        merged: None,
        off_main: None,
        design_qa: None, landing: false,
        plan: None,
        model: None,
        flow: None,
        kind: equipe_core::protocol::TicketKind::Task,
        created_by: "pm".into(),
        note: None,
        asks: vec![],
        label: None,
        remaining: Vec::new(),
        images: Vec::new(),
        updated_at: None,
        started_at: None,
        app: None,
        priority: Default::default(),
        rank: 0,
    }
}

// ── design follow-ups (`equipe_core::design_qa::follow_up`) ──

#[tokio::test]
async fn a_designers_findings_keep_their_lineage_go_together_and_stop_at_the_backlog() {
    use equipe_core::design_qa::follow_up::{FollowUp, Kind, Severity};
    let site = repo();
    let (claude, recorded) = recording_claude(&screenshot_turn());
    let home = squad_home(&[&site]);
    per_ticket_design_qa(&home);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    screens_in_design_qa(&recorded, &handle, &mut events, &site).await;
    let journal = Journal::for_squad(&home, "acme").unwrap();

    // On design QA T-2 of T-1: what the designer files is a finding, with its severity.
    let unsaid = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "Gap rhythm", "body": "24 → 32 between sections.", "owner": "frontend" })).await;
    assert!(unsaid.is_error && unsaid.text.contains("`severity`") && unsaid.text.contains("design QA of T-1"), "{unsaid:?}");
    // Polish is never a ticket to run (the meta-work budget): it is kept in T-1's design backlog, an idea.
    let polish = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "Gap rhythm", "body": "24 → 32 between sections.", "owner": "frontend", "severity": "S3" })).await;
    assert!(!polish.is_error && polish.text.contains("design backlog of T-1"), "{polish:?}");
    let made = journal.ticket(3).unwrap().unwrap();
    assert_eq!((made.status, made.title.as_str()), (TicketStatus::Idea, "Design backlog of T-1"));
    assert_eq!(journal.follow_up(3).map(|f| (f.kind, f.parent, f.root, f.severity)), Some((Kind::Backlog, 1, 1, Some(Severity::S3))));
    assert!(made.body.contains("### Gap rhythm (S3, T-1)"), "{}", made.body);

    // A second polish point about the same work goes into that backlog.
    let more = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "Label wraps", "body": "At 390, text 200%.", "owner": "frontend", "severity": "s4" })).await;
    assert!(!more.is_error && more.text.contains("Added to T-3"), "{more:?}");
    assert!(journal.ticket(4).unwrap().is_none(), "no new ticket");
    assert!(journal.ticket(3).unwrap().unwrap().body.ends_with("### Label wraps (S4, T-1)\nAt 390, text 200%."));

    // A blocker is a fix ticket of its own, first in line.
    let fix = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "Save button cut off", "body": "At 320px.", "owner": "frontend", "severity": "S2" })).await;
    assert!(!fix.is_error && fix.text.contains("T-4"), "{fix:?}");
    assert_eq!(journal.follow_up(4).map(|f| (f.kind, f.generation)), Some((Kind::Fix, 1)));
    assert_eq!(journal.ticket(4).unwrap().unwrap().priority, Priority::High);

    // T-1 itself a follow-up of T-7: its polish goes to T-7's design backlog, an idea nothing starts.
    journal.keep_follow_up(&FollowUp { ticket: 1, parent: 7, root: 7, generation: 1, kind: Kind::Fix, severity: Some(Severity::S2) }).unwrap();
    let deep = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "Icon optical size", "body": "18 → 20.", "owner": "frontend", "severity": "S3" })).await;
    assert!(!deep.is_error && deep.text.contains("design backlog of T-7"), "{deep:?}");
    let backlog = journal.ticket(5).unwrap().unwrap();
    assert_eq!((backlog.status, backlog.title.as_str()), (TicketStatus::Idea, "Design backlog of T-7"));
    assert!(backlog.body.contains("### Icon optical size (S3, T-1)"), "{}", backlog.body);
    assert_eq!(journal.follow_up(5).map(|f| (f.kind, f.root, f.generation)), Some((Kind::Backlog, 7, 2)));
    let again = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "Divider weight", "body": "1px.", "severity": "S4" })).await;
    assert!(!again.is_error && again.text.contains("Added to T-5"), "{again:?}");
    // A blocker still goes on a ticket at any depth — here the open fix of the same work.
    let blocker = tool(&handle, "designer", "create_ticket", serde_json::json!({ "title": "Contrast 3.1:1", "body": "Body text on tint.", "severity": "S1" })).await;
    assert!(!blocker.is_error && blocker.text.contains("Added to T-4"), "{blocker:?}");
    assert!(journal.ticket(6).unwrap().is_none());
    handle.shutdown().await;
}

#[tokio::test]
async fn a_polish_follow_up_is_shown_where_its_findings_are_and_a_designer_looks_when_nothing_could_render_it() {
    use equipe_core::design_qa::follow_up::{FollowUp, Kind, Severity};
    let site = repo();
    let (claude, _recorded) = recording_claude(&screenshot_turn());
    let home = squad_home(&[&site]);
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    add(&handle, &mut events, 3, member(&site, "designer")).await;
    // T-1 is a polish follow-up the designer filed from design QA of an earlier ticket.
    let journal = Journal::for_squad(&home, "acme").unwrap();
    journal.keep_follow_up(&FollowUp { ticket: 1, parent: 9, root: 9, generation: 1, kind: Kind::Polish, severity: Some(Severity::S3) }).unwrap();
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Settings gap", "body": "24 → 32 at 390.", "owner": "frontend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let Some(Event::WorkStarted { workspace: Some(ws), .. }) = started.last() else { panic!("{started:#?}") };
    exists(&ws.path.join("shot.png")).await;
    // Its screenshots of where the finding is are enough: no full range asked.
    let handed = tool(&handle, "frontend", "submit_for_review", serde_json::json!({ "summary": "Gap fixed.", "changes_screens": true, "images": ["shot.png"], "screen_checks": ["widths"] })).await;
    assert!(!handed.is_error, "{handed:?}");
    // No precheck could run here (no equipe binary): a gate that saw nothing never passes it, so even a
    // polish follow-up waits for a designer's look instead of going into the daily review unseen.
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    let held = ticket_changed(&seen).into_iter().rev().find(|t| t.id == 1).unwrap();
    assert_eq!(held.design_qa, Some(2), "held for a designer");
    let run = journal.design_qa_run(2).unwrap();
    assert_eq!((run.checked, run.route.as_deref(), run.risk.as_deref()), (1, Some("per_ticket"), Some("unverified")));
    assert!(journal.design_qa_waiting_for_batch().is_empty(), "never into the daily review unseen");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_decision_the_person_cant_perceive_is_turned_back_to_the_member() {
    let cwd = scratch("cwd");
    let home = squad_home(&[&cwd]);
    let claude = fake_claude(true, &answering("ok"));
    let (handle, mut events) = runtime::start(config(&claude, &home, false));
    add(&handle, &mut events, 1, member(&cwd, "designer")).await;
    let dots = tool(&handle, "designer", "ask_decision", serde_json::json!({ "questions": [{
        "question": "Which wording for the processing rule?",
        "options": [{ "label": "aria-disabled·aria-busy together" }, { "label": "aria-disabled, aria-busy together" }],
    }] })).await;
    assert!(dots.is_error && dots.text.contains("isn't the person's to decide") && dots.text.contains("punctuation"), "{dots:?}");
    let notes = tool(&handle, "designer", "ask_decision", serde_json::json!({ "questions": [{
        "question": "Which heading for docs/gallery.md?",
        "options": ["Usage rules", "How to use"],
    }] })).await;
    assert!(notes.is_error && notes.text.contains("docs/gallery.md"), "{notes:?}");
    let real = serde_json::json!({ "questions": [{ "question": "Which direction?", "options": ["Calm", "Bold"] }] });
    // A real design choice: decided and told, so its recommendation is asked for first — once.
    let unmarked = tool(&handle, "designer", "ask_decision", real.clone()).await;
    assert!(unmarked.is_error && unmarked.text.contains("`recommended`"), "{unmarked:?}");
    let again = tool(&handle, "designer", "ask_decision", real).await;
    assert!(!again.is_error, "{again:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_pm_hears_where_each_project_stands_once_per_conversation_then_only_what_changed() {
    use equipe_core::protocol::transcript::scope;
    let site = named("site");
    let app = named("app");
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&site, &app])));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Login page", "body": "-", "owner": "qa", "project": "app" })).await;
    let say = |text: &'static str| Command::Submit { session: 1, text: text.into(), about: Some(None) };
    handle.send(say("how is everything?"));
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    handle.send(say("and now?"));
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let made = tool(&handle, "pm", "create_ticket", serde_json::json!({ "title": "Hero", "body": "-", "owner": "qa", "project": "site", "request": 0 })).await;
    assert!(!made.is_error, "{made:?}");
    handle.send(say("and after that?"));
    until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    let all = calls(&recorded);
    let prompt = |said: &str| all.iter().filter_map(|c| arg(c, "-p")).find(|p| p.ends_with(said)).unwrap_or_else(|| panic!("no call ends with {said}: {all:?}")).to_owned();
    let (first, second, third) = (prompt("how is everything?"), prompt("and now?"), prompt("and after that?"));
    // The first message of the conversation: where each project stands, whole.
    assert!(first.starts_with(scope::WHOLE_SQUAD) && first.contains("- app: no one on it now; 1 to do or in progress") && first.contains("- site: no one on it now"), "{first}");
    // Nothing changed: the framing, and that the overview stands as told.
    assert!(second.starts_with(scope::WHOLE_SQUAD), "every message still says what it is about: {second}");
    assert!(!second.contains("- app: no one on it now") && second.contains("as told earlier in this conversation, unchanged"), "{second}");
    assert!(second.len() < first.len(), "{second}");
    // One project changed: said again (a block this small, whole; a big one, its changed lines — `turn_context`'s tests).
    assert!(third.contains("- site: no one on it now; 1 to do or in progress"), "{third}");
    handle.shutdown().await;
}

#[tokio::test]
async fn on_full_autonomy_a_member_is_never_allowed_to_hand_the_person_a_terminal_chore() {
    use equipe_core::protocol::autonomy::Autonomy;
    let site = named("site");
    let home = scratch("chore").join(".equipe");
    std::fs::create_dir_all(&home).unwrap();
    squads::create(&home, "acme", &site).unwrap();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    let chore = serde_json::json!({
        "ask": "Install Chrome",
        "effort_minutes": 2,
        "needs": ["Run `npx playwright install --with-deps chrome` in a terminal and enter your sudo password."],
    });
    // On the desktop's default the ask is the squad's own to judge: not turned back as an internal step.
    let before = tool(&handle, "frontend", "block_on_person", chore.clone()).await;
    assert!(!before.text.contains("do it yourself"), "{}", before.text);

    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;
    let refused = tool(&handle, "frontend", "block_on_person", chore).await;
    assert!(refused.is_error && refused.text.contains("do it yourself") && refused.text.contains("never ask them to open a terminal"), "{}", refused.text);

    // The same words as a request for the person's yes are turned back too.
    let said = tool(&handle, "frontend", "ask_person", serde_json::json!({ "action": "Run sudo npx playwright install --with-deps chrome", "why": "Chrome is missing" })).await;
    assert!(said.is_error && said.text.contains("do it yourself"), "{}", said.text);
    handle.shutdown().await;
}

#[tokio::test]
async fn on_full_autonomy_a_design_choice_with_a_recommendation_is_taken_at_once_and_the_admin_password_is_never_asked() {
    use equipe_core::protocol::autonomy::{Autonomy, Kind, Level};
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "designer")).await;
    // The policy says ask the person about design, and the window is long: that alone would hold the designer up.
    handle.send(Command::SetAutonomy { squad: "acme".into(), kind: Kind::Design, level: Level::Ask });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.policy.level(Kind::Design) == Level::Ask)).await;
    let choice = serde_json::json!({ "questions": [{ "question": "Which price and time display format?", "options": [
        { "label": "12-hour clock, price after the name", "description": "Familiar" },
        { "label": "24-hour clock, price on the right", "description": "Compact", "recommended": true },
    ] }] });
    let asked = tool(&handle, "designer", "ask_decision", choice.clone()).await;
    assert!(asked.text.contains("Asked"), "on the desktop's setting it is put to the person: {}", asked.text);

    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;
    let taken = tool(&handle, "designer", "ask_decision", choice).await;
    assert!(!taken.is_error && taken.text.contains("Not sent") && taken.text.contains("24-hour clock"), "{}", taken.text);

    // Inventing the product's admin password is the team's: refused with how, never put to the person.
    let password = serde_json::json!({ "questions": [{ "question": "Which admin password should the owner screen use?" }] });
    let refused = tool(&handle, "designer", "ask_decision", password).await;
    assert!(refused.is_error && refused.text.contains("generate a strong one yourself") && refused.text.contains("secret_save"), "{}", refused.text);
    let blocked = tool(&handle, "designer", "block_on_person", serde_json::json!({ "ask": "Choose a password", "effort_minutes": 1, "needs": ["Choose an admin password for the owner screen."] })).await;
    assert!(blocked.is_error && blocked.text.contains("generate a strong one yourself"), "{}", blocked.text);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_file_inside_a_members_own_worktree_is_no_credential_and_never_waits_on_the_person() {
    use equipe_core::protocol::autonomy::{Autonomy, Kind};
    let site = named("site");
    let home = scratch("worktree-read").join(".equipe");
    std::fs::create_dir_all(&home).unwrap();
    squads::create(&home, "acme", &site).unwrap();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(config(&claude, &home, true));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, "frontend")).await;
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Auto) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;
    let shot = home.join("worktrees").join(site.file_name().unwrap()).join("t2-ab12cd34/design/screens/home/built-390.png");
    // Auto: reading it is no key, so it goes ahead.
    assert_eq!(verdict_of(&handle, "Read", serde_json::json!({ "file_path": shot })).await, "allow");
    // A key's own name inside it still asks, and as a key.
    let env = home.join("worktrees").join(site.file_name().unwrap()).join("t2-ab12cd34/.env");
    assert_eq!(asked_and_refused(&handle, &mut events, "Read", serde_json::json!({ "file_path": env })).await, Kind::SignIn);
    // Equipe's own config under the same home is still one.
    assert_eq!(asked_and_refused(&handle, &mut events, "Read", serde_json::json!({ "file_path": home.join("config.json") })).await, Kind::SignIn);

    // Full autonomy: asking about everything, the same read is still the member's own.
    handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(Mode::Ask) });
    until(&mut events, |e| matches!(e, Event::ModeChanged { .. })).await;
    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;
    assert_eq!(verdict_of(&handle, "Read", serde_json::json!({ "file_path": shot })).await, "allow");
    handle.shutdown().await;
}

#[tokio::test]
async fn on_full_autonomy_a_members_business_fact_goes_to_the_pm_instead_of_blocking_on_the_person() {
    use equipe_core::protocol::autonomy::Autonomy;
    let repo = repo();
    let claude = fake_claude(true, "exec sleep 30");
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&repo])));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "designer")).await;
    let fact = serde_json::json!({ "questions": [{ "question": "What is the shop's street address?" }] });
    // As on the desktop: the person is asked.
    let asked = tool(&handle, "designer", "ask_decision", fact.clone()).await;
    assert!(asked.text.starts_with("Asked"), "{}", asked.text);
    until(&mut events, |e| matches!(e, Event::QuestionsAsked { .. })).await;

    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;
    let other = serde_json::json!({ "questions": [{ "question": "What are the real repair prices?" }] });
    let sent = tool(&handle, "designer", "ask_decision", other).await;
    assert!(!sent.is_error && sent.text.contains("placeholder") && sent.text.contains("PM"), "{}", sent.text);
    // Nothing reached the person's screen for it.
    let seen = tokio::time::timeout(std::time::Duration::from_millis(300), until(&mut events, |e| matches!(e, Event::QuestionsAsked { .. }))).await;
    assert!(seen.is_err(), "no card for a business fact");
    // The PM's own question is still the person's.
    let pm = tool(&handle, "pm", "ask_decision", fact).await;
    assert!(pm.text.starts_with("Asked"), "{}", pm.text);
    handle.shutdown().await;
}

/// A reviewer verifies and never publishes: QA and the security reviewer may fetch the product's own pages
/// without asking, and never deploy, roll back, push, commit or touch the squad's secrets — whatever the mode.
#[tokio::test]
async fn a_reviewer_fetches_the_products_pages_and_never_deploys_pushes_or_reads_secrets() {
    let cwd = scratch("reviewer");
    let (claude, recorded) = recording_claude(&answering("ok"));
    let (handle, mut events) = runtime::start(with_tools(&claude, &squad_home(&[&cwd])));
    add(&handle, &mut events, 1, member(&cwd, "qa")).await;
    add(&handle, &mut events, 2, member(&cwd, "designer")).await;
    for session in [1, 2] {
        handle.send(Command::Submit { session, text: "look".into(), about: None });
        until(&mut events, |e| matches!(e, Event::TurnEnded { session: s, .. } if *s == session)).await;
    }
    let all = calls(&recorded);
    let joined = |i: usize| all[i].join(" ");
    let qa = (0..all.len()).find(|i| joined(*i).contains("QA evaluator")).expect("the QA turn");
    let other = (0..all.len()).find(|i| *i != qa).unwrap();
    for rule in ["mcp__equipe-platform__deploy_site", "mcp__equipe-platform__rollback_site", "Bash(git push:*)", "Bash(git commit:*)", "mcp__equipe__secret_write"] {
        assert!(joined(qa).contains(rule), "{rule} is refused to QA");
        assert!(!joined(other).contains(rule) || rule.starts_with("Bash(git push"), "{rule} is only a reviewer's refusal");
    }
    assert!(joined(qa).contains("WebFetch(domain:equipe.page)"), "QA fetches the product's own pages");
    assert!(!joined(other).contains("WebFetch(domain:equipe.page)"));
}
