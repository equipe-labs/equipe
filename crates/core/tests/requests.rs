//! The person's requests, driven the way a screen and an engine drive them:
//! what they ask a member for becomes one request, and the tickets the
//! member puts on the board in answer serve it; tickets made while working on it join it; a
//! screen sees where it stands; a milestone is told once in the conversation
//! it was asked in; the member's next turn there starts with where it stands;
//! and asking after it while the member is busy is answered from the board.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use equipe_core::protocol::requests::{Link, Milestone, Phase, Request};
use equipe_core::protocol::rpc::{RunKey, ToolCall, ToolResult};
use equipe_core::protocol::{Access, Command, Event, SessionSpec, TicketDraft, TicketStatus};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-requests-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn write_script(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A stand-in `claude` that writes down every turn's arguments (the prompt
/// first, as `-p`), one file a call; a prompt saying LONG keeps its turn
/// going a long while, one saying SLOW a few seconds, one saying PAGE changes a page of the product, and a ticket's run
/// leaves a change in its worktree.
fn recording_claude() -> (PathBuf, PathBuf) {
    let calls = scratch("calls");
    let bin = scratch("bin").join("claude");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\n\
if [ \"$2\" = --input-format ] && IFS= read -r line; then set -- -p \"$(printf '%s' \"$line\" | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"][\"content\"], end=\"\")')\" \"$@\"; fi\n\
n=0\nwhile ! mkdir '{dir}/.n-'$n 2>/dev/null; do n=$((n+1)); done\n\
for a in \"$@\"; do printf '%s\\n<<arg>>\\n' \"$a\"; done > '{dir}/.call-'$$\nmv '{dir}/.call-'$$ '{dir}/call-'$(printf %03d $n)-$$\n\
case \"$*\" in *LONG*) exec sleep 30;; *SLOW*) sleep 3; echo made > HERO.md;; *PAGE*) echo '<h1>Hero</h1>' > index.html;; *\"You're on T-\"*) echo made > HERO.md;; esac\n\
cat <<EOF\n{{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"claude-test\",\"session_id\":\"sess-1\"}}\n\
{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"usage\":{{\"input_tokens\":3,\"output_tokens\":1}}}}\nEOF\n",
        dir = calls.display()
    );
    write_script(&bin, &script);
    (bin, calls)
}

/// Each recorded turn's prompt, oldest first.
fn prompts(dir: &Path) -> Vec<String> {
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("call-")).map(|e| e.path()).collect();
    files.sort();
    files
        .iter()
        .filter_map(|f| {
            let args: Vec<String> = std::fs::read_to_string(f).unwrap().split("\n<<arg>>\n").map(str::to_owned).collect();
            args.iter().position(|a| a == "-p").and_then(|i| args.get(i + 1).cloned())
        })
        .collect()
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
        codex_binary: "/nonexistent/codex".into(),
        persist: true,
        retention_days: 90,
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
    if tokio::time::timeout(Duration::from_secs(30), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
    seen
}

/// Every event that came in meanwhile, without waiting.
fn drain(rx: &mut UnboundedReceiver<Event>) -> Vec<Event> {
    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        seen.push(event);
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

async fn tool(handle: &Handle, member: &str, name: &str, arguments: serde_json::Value) -> ToolResult {
    handle.tool(ToolCall { run: None, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await
}

/// What a member's permission request comes to: the verdict it got at once
/// (`allow` or `deny`, with its message), or `asked` — a card put to the
/// person, answered no here.
async fn permission(handle: &Handle, events: &mut UnboundedReceiver<Event>, member: &str, tool_name: &str, input: serde_json::Value) -> (String, String) {
    let (asker, member) = (handle.clone(), member.to_owned());
    let arguments = json!({ "tool_name": tool_name, "input": input, "tool_use_id": "t" });
    let mut call = tokio::spawn(async move { tool(&asker, &member, "approve", arguments).await });
    let said = |result: ToolResult| {
        let verdict: serde_json::Value = serde_json::from_str(&result.text).unwrap();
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

/// A tool call from the run of `ticket`, as its board server makes it.
async fn tool_on(handle: &Handle, member: &str, ticket: u32, name: &str, arguments: serde_json::Value) -> ToolResult {
    let snapshot = handle.snapshot("acme").await;
    let run = snapshot.sessions.iter().find_map(|s| s.run.filter(|r| r.ticket == ticket).map(|r| RunKey { session: s.session, ticket, generation: r.generation }));
    handle.tool(ToolCall { run, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await
}

async fn requests(handle: &Handle) -> Vec<Request> {
    handle.snapshot("acme").await.requests
}

fn news(events: &[Event]) -> Vec<(Milestone, String)> {
    events.iter().filter_map(|e| if let Event::RequestNews { milestone, line, .. } = e { Some((*milestone, line.clone())) } else { None }).collect()
}

fn notices(events: &[Event], to: u64) -> Vec<String> {
    events.iter().filter_map(|e| if let Event::Notice { session, text, .. } = e { (*session == to).then(|| text.clone()) } else { None }).collect()
}

#[tokio::test]
async fn what_the_person_asks_for_is_one_request_its_tickets_follow_and_its_news_is_told_once() {
    // SAFETY: every test in this file sets it the same, before its daemon starts.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "designer")).await;
    add(&handle, &mut events, 3, member(&repo, "frontend")).await;

    // The PM's own ticket, with no word of the person's to answer: no request.
    tool(&handle, "pm", "create_ticket", json!({ "title": "Tidy the docs", "body": "-", "owner": "pm", "kind": "task" })).await;
    assert!(requests(&handle).await.is_empty());

    // The person asks the designer; its turn answers them, and files two tickets.
    handle.send(Command::Submit { session: 2, text: "A new input box and a new left menu\n(take your time, LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 2, .. })).await;
    let spec = tool(&handle, "designer", "create_ticket", json!({ "title": "Spec the composer", "body": "-", "owner": "designer", "kind": "task" })).await;
    assert!(!spec.is_error && spec.text.contains("R-1"), "{spec:?}");
    let menu = tool(&handle, "designer", "create_ticket", json!({ "title": "Spec the left menu", "body": "-", "owner": "designer", "kind": "task" })).await;
    assert!(menu.text.contains("R-1"), "the same words, the same request: {menu:?}");
    let listed = requests(&handle).await;
    assert_eq!(listed.len(), 1, "{listed:#?}");
    let r = &listed[0];
    assert_eq!((r.id, r.title.as_str(), r.session, r.member.as_deref()), (1, "A new input box and a new left menu", Some(2), Some("designer")));
    assert_eq!(r.tickets.iter().map(|t| (t.ticket, t.link)).collect::<Vec<_>>(), [(2, Link::Asked), (3, Link::Asked)]);
    assert_eq!(r.status.parts.len(), 2, "each ticket asked for is a part");

    // A request named that doesn't exist is refused before anything is made.
    let odd = tool(&handle, "pm", "create_ticket", json!({ "title": "Build it", "body": "-", "request": 9 })).await;
    assert!(odd.is_error && odd.text.contains("no request R-9"), "{odd:?}");

    // The PM puts the build for the frontend on the board, and puts it with the request.
    tool(&handle, "pm", "create_ticket", json!({ "title": "Build the composer", "body": "-", "owner": "frontend" })).await;
    let linked = tool(&handle, "pm", "update_ticket", json!({ "id": 4, "request": "R-1" })).await;
    assert!(!linked.is_error && linked.text.contains("R-1"), "{linked:?}");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 4, .. })).await;

    // While building it the frontend files work of its own (saying why it isn't the next item of
    // its ticket's checklist): it joins by its lineage.
    let follow = tool_on(&handle, "frontend", 4, "create_ticket", json!({ "title": "Check the composer on phones", "body": "-", "owner": "qa", "kind": "task", "separate_why": "A check on real phones, nothing on this branch" })).await;
    assert!(follow.text.contains("R-1"), "{follow:?}");
    let r = requests(&handle).await.remove(0);
    assert!(r.tickets.iter().any(|t| t.ticket == 5 && t.parent == Some(4) && t.link == Link::Made), "{:?}", r.tickets);
    assert!(r.status.parts.iter().any(|p| p.ticket == 4 && p.phase == Phase::Working), "{:?}", r.status.parts);

    // Asked after while the designer is busy: equipe answers from the board, at once.
    drain(&mut events);
    handle.send(Command::Submit { session: 2, text: "how's the composer going?".into(), about: None });
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 2, text, .. } if text.starts_with("equipe answer"))).await;
    let answer = notices(&seen, 2).into_iter().find(|t| t.starts_with("equipe answer")).unwrap();
    assert!(answer.contains("designer works") && answer.contains("Build the composer — frontend is on it"), "{answer}");
    // …and that question isn't a new request.
    assert_eq!(requests(&handle).await.len(), 1);

    // Handed in, then accepted by the person: a milestone, told once, after it settles.
    let handed = tool_on(&handle, "frontend", 4, "submit_for_review", json!({ "summary": "Built.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 4 && ticket.status == TicketStatus::Review)).await;
    drain(&mut events);
    handle.minute_now().await;
    assert!(news(&drain(&mut events)).is_empty(), "handed in is no news yet");
    handle.send(Command::Accept { squad: "acme".into(), ticket: 4 });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 4 && ticket.status == TicketStatus::Done)).await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    handle.minute_now().await;
    let seen = drain(&mut events);
    let told = news(&seen);
    assert_eq!(told.len(), 1, "{seen:#?}");
    assert!(matches!(told[0].0, Milestone::Done | Milestone::Live), "{told:?}");
    let line = notices(&seen, 2).into_iter().find(|t| t.starts_with("Your request")).expect("told in the conversation it was asked in");
    assert!(line.contains("“A new input box and a new left menu”") && line.contains("Build the composer — "), "{line}");
    handle.minute_now().await;
    assert!(news(&drain(&mut events)).is_empty(), "once each");

    // The designer's next turn in that conversation starts with where it stands.
    handle.send(Command::Interrupt { session: 2 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    handle.send(Command::Submit { session: 2, text: "and the menu?".into(), about: None });
    // (What was steered into the turn stopped comes first, as a memo; the next turn, either way.)
    let mut last = None;
    for _ in 0..100 {
        last = prompts(&calls).into_iter().rfind(|p| p.contains("what the person asked for in this conversation") && p.contains("(T-2"));
        if last.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let last = last.expect("the turn ran");
    assert!(last.contains("R-1 “A new input box and a new left menu” (T-2, T-3, T-4, T-5)"), "{last}");
    assert!(last.contains("Spec the left menu — "), "{last}");

    handle.shutdown().await;
}

#[tokio::test]
async fn work_asked_for_with_a_project_picked_is_for_that_product_and_says_when_it_began() {
    // SAFETY: every test in this file sets it the same, before its daemon starts.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 3, member(&repo, "frontend")).await;
    let ticket = |id: u32| {
        let handle = handle.clone();
        async move { handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == id).unwrap() }
    };

    // The person writes with a project picked in a hosted team's web: its note names the app.
    handle.send(Command::Submit { session: 1, text: "Make the logo bigger (LONG)\n\n[equipe: project fern-studio. The person wrote this while looking at the project \"Fern\" (app name fern-studio).]".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let made = tool(&handle, "pm", "create_ticket", json!({ "title": "Bigger logo", "body": "-", "owner": "frontend" })).await;
    assert!(made.text.contains("R-1"), "{made:?}");
    let t = ticket(1).await;
    assert_eq!(t.app.as_deref(), Some("fern-studio"));

    // Its run starts (its member is free: at once): when is kept. What it files while working is for the same product.
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let started = ticket(1).await.started_at.expect("started");
    assert!(started > 0);
    let follow = tool_on(&handle, "frontend", 1, "create_ticket", json!({ "title": "Check the logo on phones", "body": "-", "owner": "qa", "kind": "task", "separate_why": "A check on real phones, nothing on this branch" })).await;
    assert!(!follow.is_error, "{follow:?}");
    assert_eq!(ticket(2).await.app.as_deref(), Some("fern-studio"));

    // Named by its maker: that one; a name that isn't an app's is refused.
    let named = tool(&handle, "pm", "create_ticket", json!({ "title": "Tidy the docs", "body": "-", "owner": "pm", "kind": "task", "app": "docs-site", "request": 0 })).await;
    assert!(!named.is_error, "{named:?}");
    assert_eq!(ticket(3).await.app.as_deref(), Some("docs-site"));
    let odd = tool(&handle, "pm", "create_ticket", json!({ "title": "Tidy more", "body": "-", "owner": "pm", "kind": "task", "app": "Docs Site", "request": 0 })).await;
    assert!(odd.is_error && odd.text.contains("app name"), "{odd:?}");

    // Work for another request, written with no project picked, is not for the product its maker happens to be on
    // (CCB, 2026-12-08: another product's fix filed under the one the PM was busy with).
    // The person puts it on the board themselves, with no project picked: a request of its own (R-2).
    let draft = TicketDraft { title: "Put the other app on my phone".into(), body: "-".into(), ..Default::default() };
    handle.send(Command::CreateTicket { squad: "acme".into(), draft });
    until(&mut events, |e| matches!(e, Event::RequestChanged { .. })).await;
    let other = tool_on(&handle, "frontend", 1, "create_ticket", json!({ "title": "Phone preview of the other app", "body": "-", "owner": "qa", "kind": "task", "request": 2, "separate_why": "Another request" })).await;
    assert!(!other.is_error && other.text.contains("R-2"), "{other:?}");
    let id = other.text.split("T-").nth(1).and_then(|x| x.split(|c: char| !c.is_ascii_digit()).next()).and_then(|n| n.parse::<u32>().ok()).expect("its number");
    assert_eq!(ticket(id).await.app, None, "{other:?}");

    // Filed under the wrong product: the PM corrects it, at any status.
    let fixed = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "app": "oak-books" })).await;
    assert!(!fixed.is_error && fixed.text.contains("oak-books"), "{fixed:?}");
    assert_eq!(ticket(1).await.app.as_deref(), Some("oak-books"));
    let bad = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "app": "Oak Books" })).await;
    assert!(bad.is_error && bad.text.contains("app name"), "{bad:?}");
    // For no one product: cleared, by "none" or null.
    let cleared = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "app": "none" })).await;
    assert!(!cleared.is_error && cleared.text.contains("no one product"), "{cleared:?}");
    assert_eq!(ticket(1).await.app, None);
    tool(&handle, "pm", "update_ticket", json!({ "id": 1, "app": "oak-books" })).await;
    let null = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "app": null })).await;
    assert!(!null.is_error, "{null:?}");
    assert_eq!(ticket(1).await.app, None);

    handle.shutdown().await;
}

#[tokio::test]
async fn a_ticket_the_person_puts_on_the_board_is_a_request_told_in_the_pms_conversation() {
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let draft = TicketDraft { title: "Fix the footer links".into(), body: "-".into(), ..Default::default() };
    handle.send(Command::CreateTicket { squad: "acme".into(), draft });
    until(&mut events, |e| matches!(e, Event::RequestChanged { .. })).await;
    let listed = requests(&handle).await;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].title.as_str(), listed[0].session), ("Fix the footer links", Some(1)));
    // Dropped: all of it is finished, and that is told once.
    handle.send(Command::Cancel { squad: "acme".into(), ticket: 1, by: None, why: None });
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Cancelled)).await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    drain(&mut events);
    handle.minute_now().await;
    let seen = drain(&mut events);
    assert_eq!(news(&seen).iter().map(|(m, _)| *m).collect::<Vec<_>>(), [Milestone::AllDone], "{seen:#?}");
    assert!(notices(&seen, 1).iter().any(|t| t.contains("Fix the footer links — dropped") && t.contains("all done")), "{seen:#?}");
    assert!(requests(&handle).await[0].closed_at.is_some());
    handle.shutdown().await;
}

#[tokio::test]
async fn a_stopped_kind_of_work_is_cancelled_and_turned_away_until_the_person_lifts_it() {
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "designer")).await;
    add(&handle, &mut events, 3, member(&repo, "frontend")).await;

    handle.send(Command::Submit { session: 2, text: "Tidy up the component gallery\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 2, .. })).await;
    for title in ["Polish the component gallery spacing", "Component gallery dark mode"] {
        let made = tool(&handle, "designer", "create_ticket", json!({ "title": title, "body": "-", "owner": "designer", "kind": "task" })).await;
        assert!(made.text.contains("R-1"), "{made:?}");
    }

    // "Stop this" on the request: its open tickets go, and the stop stays in force.
    handle.send(Command::StopWork { squad: "acme".into(), request: Some(1), ticket: None, words: String::new(), by: None });
    let seen = until(&mut events, |e| matches!(e, Event::StopsChanged { stops, .. } if !stops.is_empty())).await;
    let Some(Event::StopsChanged { stops, .. }) = seen.last() else { unreachable!() };
    assert_eq!((stops[0].id, stops[0].words.as_str(), stops[0].terms.as_slice()), (1, "Tidy up the component gallery", &["component gallery".to_owned()][..]));
    assert_eq!(stops[0].cancelled, [1, 2]);
    let board = handle.snapshot("acme").await;
    assert!(board.tickets.iter().filter(|t| t.id <= 2).all(|t| t.status == TicketStatus::Cancelled), "{:?}", board.tickets);
    // The person's stop, for the platform: theirs, never given back.
    assert!(board.cancels.iter().filter(|c| c.ticket <= 2).all(|c| c.by == "you" && c.why.as_deref() == Some("you")), "{:?}", board.cancels);
    // The PM's one-line turn about the stop (its prompt carries the request's words, LONG here) is let go.
    assert!(seen.iter().any(|e| matches!(e, Event::SystemMessage { session: 1, text, .. } if text.starts_with("[Stopped by the person]"))), "{seen:#?}");
    handle.send(Command::Interrupt { session: 1 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;

    // New tickets of it are turned away, whoever files them, with why; others go on.
    let again = tool(&handle, "designer", "create_ticket", json!({ "title": "Tighten the component galleries grid", "body": "-", "kind": "task" })).await;
    assert!(again.is_error && again.text.contains("the person stopped this kind of work") && again.text.contains("ask the person first"), "{again:?}");
    let pm = tool(&handle, "pm", "create_ticket", json!({ "title": "Component gallery: fix card radius", "body": "-", "kind": "task" })).await;
    assert!(pm.is_error, "{pm:?}");
    let other = tool(&handle, "pm", "create_ticket", json!({ "title": "Build the checkout", "body": "-", "owner": "frontend" })).await;
    assert!(!other.is_error, "{other:?}");
    assert_eq!(handle.snapshot("acme").await.stops[0].refused, 2);

    // Only the person stops work: a member they didn't tell can't.
    let unasked = tool(&handle, "frontend", "stop_work", json!({ "words": "no more checkout", "terms": ["checkout"] })).await;
    assert!(unasked.is_error && unasked.text.contains("Only the person"), "{unasked:?}");
    // Said in chat: the member they told stops it.
    handle.send(Command::Submit { session: 1, text: "no more onboarding emails, please".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let said = tool(&handle, "pm", "stop_work", json!({ "words": "no more onboarding emails", "terms": ["onboarding email"] })).await;
    assert!(!said.is_error && said.text.contains("S-2"), "{said:?}");
    let email = tool(&handle, "designer", "create_ticket", json!({ "title": "Write the onboarding emails", "body": "-", "kind": "task" })).await;
    assert!(email.is_error && email.text.contains("S-2"), "{email:?}");

    // Every member's next turn starts with what is stopped.
    handle.send(Command::Interrupt { session: 2 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 2, .. })).await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    // The person asks for it again in their own words: that ticket goes on the board.
    handle.send(Command::Submit { session: 2, text: "ok, now do the component gallery spacing after all".into(), about: None });
    let mut told = false;
    for _ in 0..100 {
        told = prompts(&calls).iter().any(|p| p.contains("the person stopped these kinds of work") && p.contains("S-1 “Tidy up the component gallery”"));
        if told {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(told, "{:?}", prompts(&calls));
    let asked = tool(&handle, "designer", "create_ticket", json!({ "title": "Component gallery spacing", "body": "-", "kind": "task" })).await;
    assert!(!asked.is_error, "{asked:?}");

    // Lifted: that work may be filed again.
    handle.send(Command::LiftStop { squad: "acme".into(), stop: 1, by: None });
    until(&mut events, |e| matches!(e, Event::StopsChanged { stops, .. } if stops.iter().all(|s| s.id != 1))).await;
    let lifted = tool(&handle, "pm", "create_ticket", json!({ "title": "Component gallery fonts", "body": "-", "kind": "task" })).await;
    assert!(!lifted.is_error, "{lifted:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn stopped_from_a_screen_the_pm_says_so_and_undo_puts_the_work_back() {
    // my-team-qjba (2026-11-26): the founder switched ideas and had no way to stop the build they no longer wanted.
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;

    handle.send(Command::Submit { session: 1, text: "Build the RentWise site\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    for title in ["Build the RentWise homepage", "Build the RentWise rentals page"] {
        let made = tool(&handle, "pm", "create_ticket", json!({ "title": title, "body": "-", "owner": "frontend", "kind": "task", "request": 1 })).await;
        assert!(!made.is_error, "{made:?}");
    }
    handle.send(Command::Interrupt { session: 1 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    drain(&mut events);

    // "Stop this": cancelled, and the PM is handed a note to say so in one line (a turn of its own, not a later briefing).
    handle.send(Command::StopWork { squad: "acme".into(), request: Some(1), ticket: None, words: String::new(), by: None });
    let seen = until(&mut events, |e| matches!(e, Event::SystemMessage { session: 1, text, .. } | Event::MessageQueued { session: 1, text, .. } if text.starts_with("[Stopped by the person]"))).await;
    let told = seen.iter().find_map(|e| match e {
        Event::SystemMessage { text, .. } | Event::MessageQueued { text, .. } if text.starts_with("[Stopped by the person]") => Some(text.clone()),
        _ => None,
    }).unwrap();
    assert!(told.contains("ONE short line") && told.contains("Build the RentWise site"), "{told}");
    let board = handle.snapshot("acme").await;
    assert!(board.tickets.iter().all(|t| t.status == TicketStatus::Cancelled), "{:?}", board.tickets);
    let stop = board.stops[0].id;

    // "Undo": lifted, and both pieces back on the board.
    handle.send(Command::UndoStop { squad: "acme".into(), stop, by: None });
    until(&mut events, |e| matches!(e, Event::StopsChanged { stops, .. } if stops.is_empty())).await;
    let board = handle.snapshot("acme").await;
    assert!(board.tickets.iter().all(|t| t.status != TicketStatus::Cancelled), "{:?}", board.tickets);
    assert!(board.stops.is_empty());
    handle.shutdown().await;
}

#[tokio::test]
async fn equipe_setting_work_aside_while_credits_ran_out_is_never_shown_as_the_persons_stop() {
    // CCB (2026-12-01): the cloud set old work aside when credits came back; the person's chat read "You cancelled T-39",
    // "Stopped … until you lift it", and the PM was told "[Stopped by the person] … reply in one line".
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    handle.send(Command::Submit { session: 1, text: "Build the RentWise site\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let made = tool(&handle, "pm", "create_ticket", json!({ "title": "Build the RentWise homepage", "body": "-", "owner": "frontend", "kind": "task", "request": 1 })).await;
    assert!(!made.is_error, "{made:?}");
    handle.send(Command::Interrupt { session: 1 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    drain(&mut events);

    handle.send(Command::StopWork { squad: "acme".into(), request: None, ticket: Some(1), words: String::new(), by: Some("equipe".into()) });
    let seen = until(&mut events, |e| matches!(e, Event::StopsChanged { stops, .. } if !stops.is_empty())).await;
    let shown: Vec<String> = seen.iter().filter_map(|e| match e {
        Event::Notice { text, .. } | Event::SystemMessage { text, .. } | Event::MessageQueued { text, .. } => Some(text.clone()),
        _ => None,
    }).collect();
    assert!(!shown.iter().any(|t| t.contains("You cancelled") || t.contains("[Stopped by the person]") || t.contains("until you lift it")), "{shown:#?}");
    assert!(shown.iter().any(|t| t.contains("credits ran out")), "{shown:#?}");
    let board = handle.snapshot("acme").await;
    assert_eq!(board.tickets[0].status, TicketStatus::Cancelled);
    assert_eq!(board.stops[0].by, "equipe");
    // Set aside for the credits: never a failure, for the platform.
    assert_eq!(board.cancels.iter().map(|c| (c.ticket, c.by.as_str(), c.why.as_deref())).collect::<Vec<_>>(), [(1, "credits", Some("credits"))]);
    let stop = board.stops[0].id;

    // Back when the person writes: equipe's own undo, said as such.
    handle.send(Command::UndoStop { squad: "acme".into(), stop, by: Some("equipe".into()) });
    let seen = until(&mut events, |e| matches!(e, Event::StopsChanged { stops, .. } if stops.is_empty())).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::Notice { text, .. } if text.contains("Lifted the stop"))), "{seen:#?}");
    let board = handle.snapshot("acme").await;
    assert_eq!(board.tickets[0].status, TicketStatus::Todo);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_pause_of_all_work_holds_the_teams_own_work_too_until_the_person_says_go() {
    // Golden Boot (11-24, 23:27): "Please pause all work right now: stop T-29, T-30 and T-31 and don't start anything
    // new." The stop was kept as the one term "book", and equipe's own speed tickets and reviews ran on meanwhile.
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;

    handle.send(Command::Submit { session: 1, text: "Please pause all work right now and don't start anything new.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    // The PM keeps it with a term, as on Golden Boot: the person's own words make it a pause of everything.
    let paused = tool(&handle, "pm", "stop_work", json!({ "words": "stop the book buttons", "terms": ["book"] })).await;
    assert!(!paused.is_error && paused.text.contains("Paused all work as S-1"), "{paused:?}");
    let stops = handle.snapshot("acme").await.stops;
    assert!(stops.len() == 1 && stops[0].all, "{stops:?}");

    // equipe's own work filed meanwhile (a "main is red" speed check, say) goes on the board but doesn't start.
    let check = tool(&handle, "pm", "create_ticket", json!({ "title": "Main is red: Lighthouse 91", "body": "-", "owner": "frontend" })).await;
    assert!(!check.is_error, "{check:?}");
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let seen = drain(&mut events);
    assert!(!seen.iter().any(|e| matches!(e, Event::WorkStarted { .. })), "nothing starts while paused: {seen:#?}");
    assert_eq!(handle.snapshot("acme").await.tickets.iter().find(|t| t.id == 1).map(|t| t.status), Some(TicketStatus::Todo));
    // Nothing is landed while paused.
    let accept = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "-" })).await;
    assert!(accept.text.contains("paused all the team's work"), "{accept:?}");
    // Asked again in other words: still one pause.
    let again = tool(&handle, "pm", "stop_work", json!({ "words": "pause everything", "scope": "all" })).await;
    assert!(again.text.contains("paused already (S-1)"), "{again:?}");

    // What the person asks for after the pause goes on.
    handle.send(Command::Interrupt { session: 1 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    handle.send(Command::Submit { session: 1, text: "The FAQ has a spelling mistake in its second answer; correct it when you can.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let typo = tool(&handle, "pm", "create_ticket", json!({ "title": "Fix the FAQ typo", "body": "-", "owner": "frontend", "request": 2 })).await;
    assert!(!typo.is_error && typo.text.contains("R-2"), "{typo:?}");
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { .. })).await;
    assert!(matches!(started.last(), Some(Event::WorkStarted { ticket: 2, .. })), "the new ask starts: {started:#?}");

    // The person says go, in their words: the PM lifts it and what waited starts.
    handle.send(Command::Interrupt { session: 1 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    handle.send(Command::Submit { session: 1, text: "ok, go ahead with everything\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let lifted = tool(&handle, "pm", "stop_work", json!({ "lift": 1 })).await;
    assert!(!lifted.is_error && lifted.text.contains("goes on"), "{lifted:?}");
    until(&mut events, |e| matches!(e, Event::StopsChanged { stops, .. } if stops.is_empty())).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn work_nobody_asked_for_is_proposed_with_its_cost_and_starts_only_after_the_persons_yes() {
    // Golden Boot (11-23, 11-24): "Design setup hadn't started yet, so I've opened its first step" — the designer's own
    // design setup and the restyle that came of it took 38% of the AI spend; 24% went to what the customer asked for.
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    use equipe_core::protocol::autonomy::Autonomy;
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "designer")).await;
    add(&handle, &mut events, 3, member(&repo, "frontend")).await;
    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;

    // The designer opens the design setup by itself: proposed with its cost, never started.
    let setup = tool(&handle, "designer", "create_ticket", json!({ "title": "Design setup: brand brief", "body": "-", "owner": "designer", "label": "design" })).await;
    assert!(!setup.is_error && setup.text.contains("Proposed T-1, not started: nobody asked for it") && setup.text.contains("about $"), "{setup:?}");
    // The PM can't wave it through: set to todo, it stays a proposal and the PM is told why — never "Updated".
    let pushed = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "status": "todo" })).await;
    assert!(pushed.is_error && pushed.text.contains("T-1 stays a proposal, not started"), "{pushed:?}");
    assert_eq!(handle.snapshot("acme").await.tickets.iter().find(|t| t.id == 1).map(|t| t.status), Some(TicketStatus::Proposed));
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert!(!drain(&mut events).iter().any(|e| matches!(e, Event::WorkStarted { ticket: 1, .. })), "nothing nobody asked for starts");

    // The person says yes in their words: linked to their request, it starts.
    handle.send(Command::Submit { session: 1, text: "Yes, go ahead with the brand brief for the site please, that sounds good.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let linked = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "request": 1 })).await;
    assert!(!linked.is_error, "{linked:?}");
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    assert!(!started.is_empty());

    // What the person asks for goes on at once, and something broken is fixed without asking.
    let asked = tool(&handle, "pm", "create_ticket", json!({ "title": "Tidy the booking form", "body": "-", "owner": "frontend", "request": 1 })).await;
    assert!(!asked.is_error && !asked.text.contains("not started"), "{asked:?}");
    let broken = tool(&handle, "frontend", "create_ticket", json!({ "title": "Booking form crashes on submit", "body": "-", "label": "fix", "severity": "S1", "request": 0 })).await;
    assert!(!broken.is_error && !broken.text.contains("nobody asked for it"), "{broken:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_proposal_the_person_takes_on_starts_and_the_work_waiting_on_it_follows() {
    // equipe-tj9v (2026-12-11): the PM's own research ticket was proposed (nobody asked for it), the person took it on,
    // and it sat in todo for good: taking it on never lifted the hold. The request's work that depended on it waited too.
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    use equipe_core::protocol::autonomy::Autonomy;
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;

    let research = tool(&handle, "pm", "create_ticket", json!({ "title": "Research competitor pricing", "body": "-", "owner": "frontend" })).await;
    assert!(!research.is_error && research.text.contains("Proposed T-1, not started"), "{research:?}");
    // The person's request, whose work needs the research first.
    handle.send(Command::Submit { session: 1, text: "Please add a pricing page to the site, priced against the others.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let page = tool(&handle, "pm", "create_ticket", json!({ "title": "Pricing page", "body": "SLOW", "owner": "frontend", "request": 1, "depends_on": [1], "depends_why": "Priced against what the research finds." })).await;
    assert!(!page.is_error && !page.text.contains("not started"), "{page:?}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!drain(&mut events).iter().any(|e| matches!(e, Event::WorkStarted { .. })), "the page waits on the research, the research on the person");

    // The person takes the proposal on, from its card: it starts.
    handle.send(Command::MoveTicket { squad: "acme".into(), ticket: 1, status: Some(TicketStatus::Todo), before: None });
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    // Done, the work waiting on it follows.
    let handed = tool_on(&handle, "frontend", 1, "submit_for_review", json!({ "summary": "Three competitors' prices, in the ticket.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn a_ticket_equipe_puts_on_the_board_with_no_request_is_dispatched_not_held_as_unrequested() {
    // The cloud's live check (equipe-cloud live-check.mjs) puts one check on the board for the engineer through
    // `Command::CreateTicket`, with no request link: it must start, not wait for a yes the way the PM's own
    // unrequested work does in the same squad (that hold is what froze a taken-on proposal on 2026-12-11).
    use equipe_core::protocol::autonomy::Autonomy;
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;

    // In this squad the gate is on: the PM's own work nobody asked for waits.
    let held = tool(&handle, "pm", "create_ticket", json!({ "title": "Research competitor pricing", "body": "-", "owner": "frontend" })).await;
    assert!(!held.is_error && held.text.contains("Proposed T-1, not started"), "{held:?}");
    // equipe's live check, from outside, no request: ready and started.
    let draft = TicketDraft {
        title: "Live check: T-1 · stripe on https://acme.example".into(),
        body: "Check it on the real address with qa_check.".into(),
        assignee: Some("frontend".into()),
        kind: Some(equipe_core::protocol::TicketKind::Task),
        ..Default::default()
    };
    handle.send(Command::CreateTicket { squad: "acme".into(), draft });
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. } | Event::WorkStarted { ticket: 1, .. })).await;
    assert!(matches!(started.last(), Some(Event::WorkStarted { ticket: 2, .. })), "the check starts, the held proposal does not: {started:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn questions_about_a_settled_ticket_are_withdrawn_and_swept_from_before() {
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let set = {
        let (handle, mut events) = runtime::start(config(&claude, &home));
        add(&handle, &mut events, 1, member(&repo, "pm")).await;
        add(&handle, &mut events, 2, member(&repo, "frontend")).await;
        // Its run takes a few seconds: the question and the hand-in below come from a run still going
        // (one that ended at once raced them, and lost on a slow machine).
        tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "SLOW", "owner": "frontend" })).await;
        until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
        let asked = tool_on(&handle, "frontend", 1, "ask_decision", json!({ "questions": [{ "question": "Which hero photo goes on the landing page?", "options": ["The team photo", "The product shot"] }] })).await;
        assert!(!asked.is_error, "{asked:?}");
        let seen = until(&mut events, |e| matches!(e, Event::QuestionsAsked { .. })).await;
        let Some(Event::QuestionsAsked { questions, .. }) = seen.last() else { unreachable!() };
        let set = questions.clone();
        assert_eq!(set.ticket, Some(1));
        // Handed in and accepted: the card about it goes, and the member hears why.
        let handed = tool_on(&handle, "frontend", 1, "submit_for_review", json!({ "summary": "Hero done.", "changes_screens": false })).await;
        assert!(!handed.is_error, "{handed:?}");
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
        assert_eq!(handle.snapshot("acme").await.questions.len(), 1, "still asked while in review");
        handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
        let seen = until(&mut events, |e| matches!(e, Event::QuestionsClosed { id, answers: None, .. } if *id == set.id)).await;
        let seen = [seen, until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("withdrawn"))).await].concat();
        assert!(seen.iter().any(|e| matches!(e, Event::Notice { text, .. } if text == "1 question about T-1 withdrawn: it is settled.")), "{seen:#?}");
        assert!(handle.snapshot("acme").await.questions.is_empty());
        handle.shutdown().await;
        set
    };
    // A card kept from before, about the ticket now done: swept when read.
    let journal = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap();
    let stale = equipe_core::protocol::decide::QuestionSet { id: set.id + 1, ..set.clone() };
    let other = equipe_core::protocol::decide::QuestionSet { id: set.id + 2, ticket: None, ..set };
    journal.set_questions(&[stale, other.clone()]).unwrap();
    drop(journal);
    let (handle, _events) = runtime::start(config(&claude, &home));
    assert_eq!(handle.snapshot("acme").await.questions, [other], "only the one about no settled ticket");
    handle.shutdown().await;
}

#[tokio::test]
async fn small_handed_in_work_is_the_pms_to_decide_and_weighty_work_goes_up_with_why() {
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    // The PM's gate is what this looks at: members don't land their own here (that never reaches a card at all).
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });
    tool(&handle, "pm", "create_ticket", json!({ "title": "Tighten the hero spacing", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool_on(&handle, "frontend", 1, "submit_for_review", json!({ "summary": "The hero sits closer to the menu, so the page reads at a glance. Tests pass.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;

    // Small: no card — the PM is told to decide it, each ticket named by title and what changes.
    let small = tool(&handle, "pm", "propose_accept", json!({ "verdict": "accept", "tickets": [1] })).await;
    assert!(!small.is_error && small.text.starts_with("No card"), "{small:?}");
    assert!(small.text.contains("T-1 “Tighten the hero spacing” — The hero sits closer to the menu, so the page reads at a glance."), "{small:?}");
    assert!(handle.snapshot("acme").await.accepts.is_empty());

    // Weighty, by the PM's word: the card goes up, saying why.
    let weighty = tool(&handle, "pm", "propose_accept", json!({ "verdict": "accept", "tickets": [1], "why": "data", "summary": "Hero" })).await;
    assert!(!weighty.is_error && weighty.text.starts_with("Proposed"), "{weighty:?}");
    let card = handle.snapshot("acme").await.accepts.remove(0);
    assert_eq!(card.summary, "Hero · Needs your yes: “Tighten the hero spacing” (production data)");
    let odd = tool(&handle, "pm", "propose_accept", json!({ "verdict": "accept", "tickets": [1], "why": "vibes" })).await;
    assert!(odd.is_error || odd.text.starts_with("Already"), "{odd:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_requests_ticket_isnt_chained_behind_other_work_and_a_member_unblocks_its_own() {
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "designer")).await;
    // Internal work on the app (T-1), and work on it for qa, who isn't on the squad (T-2, never starts).
    tool(&handle, "pm", "create_ticket", json!({ "title": "Sidebar collapse code", "body": "Collapse the rail in src/components/Sidebar.tsx", "owner": "qa" })).await;

    // The person asks the designer for a prototype: chained behind T-1 without a reason, refused.
    handle.send(Command::Submit { session: 2, text: "A Linear-style live prototype, please\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 2, .. })).await;
    let proto = json!({ "title": "Live prototype of the new layout", "body": "In design/directions/linear-claude/", "owner": "qa", "kind": "task", "depends_on": [1] });
    let chained = tool(&handle, "designer", "create_ticket", proto.clone()).await;
    assert!(chained.is_error && chained.text.contains("work outside it") && chained.text.contains("depends_why"), "{chained:?}");
    // With a reason it may — and the places that don't overlap are pointed out all the same? Only without one.
    let mut why = proto.clone();
    why["depends_why"] = json!("It reuses the collapsed rail's motion");
    let made = tool(&handle, "designer", "create_ticket", why).await;
    assert!(!made.is_error && made.text.contains("R-1"), "{made:?}");

    // The PM can't chain it behind internal work either, without saying why.
    tool(&handle, "pm", "create_ticket", json!({ "title": "Icon swap in the app", "body": "src/icons/", "owner": "qa" })).await;
    let pm = tool(&handle, "pm", "update_ticket", json!({ "id": 2, "depends_on": [1, 3] })).await;
    assert!(pm.is_error && pm.text.contains("T-3"), "{pm:?}");

    // Outside a request, a dependency whose places overlap nothing is only pointed out.
    let loose = tool(&handle, "pm", "create_ticket", json!({ "title": "Docs for the rail", "body": "docs/rail.md", "owner": "qa", "depends_on": [1] })).await;
    assert!(!loose.is_error && loose.text.contains("nothing overlaps"), "{loose:?}");

    // qa isn't here; the designer's own ticket (T-2, owner qa) isn't its own: asking goes to the PM, now.
    let asked = tool(&handle, "designer", "unblock", json!({ "id": 2, "why": "The prototype is only in design/directions/" })).await;
    assert!(!asked.is_error && asked.text.contains("Asked the PM"), "{asked:?}");
    until(&mut events, |e| matches!(e, Event::SystemMessage { session: 1, text, .. } | Event::MessageQueued { session: 1, text, .. } if text.starts_with("[Unblock · designer]"))).await;

    // Its own ticket, not started: it drops the dependency itself, logged, and the PM is told.
    tool(&handle, "pm", "create_ticket", json!({ "title": "Prototype motion notes", "body": "design/directions/notes.md", "owner": "designer", "kind": "task", "depends_on": [1], "depends_why": "test" })).await;
    let own = tool(&handle, "designer", "unblock", json!({ "id": 5, "on": [1], "why": "Notes only, in design/directions/" })).await;
    assert!(!own.is_error && own.text.contains("no longer waits on T-1"), "{own:?}");
    let t5 = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == 5).unwrap();
    assert!(t5.depends_on.is_empty(), "{t5:?}");
    let refused = tool(&handle, "designer", "unblock", json!({ "id": 5, "on": [1], "why": "again" })).await;
    assert!(refused.is_error, "{refused:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn a_qa_review_of_work_asked_after_a_pause_starts_while_the_pause_holds_the_rest() {
    // Team Aman (2026-12-02): a PM's "no other work" pause from three days before was still in force. What the person
    // asked for since went on and was handed in, but each QA run ("Test run: …") was made without the request it
    // checks, so the pause held it unstarted for 9 hours and none of the three changes landed.
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    add(&handle, &mut events, 3, member(&repo, "qa")).await;
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });

    handle.send(Command::Submit { session: 1, text: "Please pause all work right now and don't start anything new.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let paused = tool(&handle, "pm", "stop_work", json!({ "words": "stop the book buttons", "terms": ["book"] })).await;
    assert!(!paused.is_error, "{paused:?}");
    assert!(handle.snapshot("acme").await.stops.iter().any(|s| s.all));
    handle.send(Command::Interrupt { session: 1 });
    until(&mut events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;

    tokio::time::sleep(Duration::from_millis(1_100)).await;
    // Asked after the pause (a second on: the pause and the request are timed in seconds): its ticket starts, and so does the QA run of its hand-in.
    handle.send(Command::Submit { session: 1, text: "The FAQ has a spelling mistake in its second answer; correct it when you can.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let made = tool(&handle, "pm", "create_ticket", json!({ "title": "Fix the FAQ typo", "body": "PAGE", "owner": "frontend", "request": 2 })).await;
    assert!(!made.is_error, "{made:?}");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Typo fixed.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.title.starts_with("Test run: Fix the FAQ typo"))).await;
    let review = seen
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::TicketChanged { ticket, .. } if ticket.title.starts_with("Test run: Fix the FAQ typo") => Some(ticket.id),
            _ => None,
        })
        .expect("a QA review ticket");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket, .. } if *ticket == review)).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn a_pause_of_all_work_keeps_the_site_off_live_but_lets_a_preview_be_made() {
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    handle.send(Command::Submit { session: 1, text: "Please pause all work right now and don't start anything new.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    let paused = tool(&handle, "pm", "stop_work", json!({ "words": "pause everything", "scope": "all" })).await;
    assert!(!paused.is_error && paused.text.contains("Paused all work as S-1"), "{paused:?}");

    // Nothing goes live until they say go: landed main (`deploy_main`) included.
    for tool_name in ["mcp__equipe-platform__deploy_site", "mcp__equipe-platform__promote_version", "mcp__equipe-platform__deploy_main"] {
        let (behavior, message) = permission(&handle, &mut events, "frontend", tool_name, json!({})).await;
        assert_eq!(behavior, "deny", "{tool_name}");
        assert!(message.contains("paused all the team's work (S-1)"), "{message}");
    }
    // A preview and a rollback aren't refused: each is the person's card (tests/hosted_deploys.rs: on a hosted machine too).
    for (tool_name, input) in [("mcp__equipe-platform__deploy_site", json!({ "preview": true })), ("mcp__equipe-platform__rollback_site", json!({}))] {
        let (behavior, message) = permission(&handle, &mut events, "frontend", tool_name, input).await;
        assert_eq!(behavior, "asked", "{tool_name}: {message}");
    }
    handle.shutdown().await;
}

/// A member's `ask_person`: answered at once, or put to the person as a card
/// of its kind (answered no here).
async fn person_asked(handle: &Handle, events: &mut UnboundedReceiver<Event>, arguments: serde_json::Value) -> Result<ToolResult, equipe_core::protocol::autonomy::Kind> {
    let asker = handle.clone();
    let mut call = tokio::spawn(async move { tool(&asker, "frontend", "ask_person", arguments).await });
    let wait = async {
        loop {
            tokio::select! {
                done = &mut call => return Ok(done.unwrap()),
                Some(event) = events.recv() => if let Event::ApprovalRequested { squad, approval } = event {
                    let kind = approval.ask.as_ref().expect("a kind").kind;
                    handle.send(Command::Decide { squad, approval: approval.id, decision: equipe_core::protocol::Decision::Deny, words: None, said: None });
                    let _ = (&mut call).await;
                    return Err(kind);
                },
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), wait).await.expect("answered or put to the person")
}

#[tokio::test]
async fn on_a_squad_running_on_its_own_a_platform_deploy_its_policy_lets_go_ahead_is_never_put_to_the_person() {
    use equipe_core::protocol::autonomy::{Autonomy, Kind, Level};
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    let deploy = json!({ "action": "Deploy the new home page to the live site", "why": "it is checked", "kind": "deploy", "system": "equipe-platform" });
    let by_tool = json!({ "action": "Put the new home page live with deploy_site", "why": "it is checked", "kind": "deploy" });

    // A developer's squad: put to the person, as ever.
    assert_eq!(person_asked(&handle, &mut events, deploy.clone()).await.err(), Some(Kind::Deploy), "standard autonomy asks");

    // On its own, platform deploys just done by its policy (the default): not asked.
    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;
    for request in [&deploy, &by_tool] {
        let said = person_asked(&handle, &mut events, request.clone()).await.expect("not put to the person");
        assert!(!said.is_error && said.text.starts_with("Not asked") && said.text.contains("deploy_site"), "{said:?}");
        assert!(said.text.contains("only the squad's managed platform deploys") && said.text.contains("NOT approved"), "says it covers nothing else: {said:?}");
    }
    // A deploy anywhere else — a store, another host — is the person's card, however it is worded.
    for (action, system) in [
        ("Deploy the build to Steam", None),
        ("Submit to Google Play", None),
        ("Deploy to Cloudflare Pages", None),
        ("Deploy the new home page to the live site", None),
        ("Deploy the site with deploy_site", Some("cloudflare")),
    ] {
        let mut request = json!({ "action": action, "why": "it is checked", "kind": "deploy" });
        if let Some(system) = system {
            request["system"] = json!(system);
        }
        assert!(person_asked(&handle, &mut events, request).await.is_err(), "{action} ({system:?}): a card");
    }
    // What else it does on the floor still asks.
    let with_money = json!({ "action": "Deploy the site and buy the domain for it", "why": "-", "kind": "deploy", "system": "equipe-platform" });
    assert_eq!(person_asked(&handle, &mut events, with_money).await.err(), Some(Kind::Money), "money named: asked");

    // The person keeps deploys for themselves: asked again.
    handle.send(Command::SetAutonomy { squad: "acme".into(), kind: Kind::Deploy, level: Level::Ask });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.policy.deploy == Level::Ask)).await;
    assert_eq!(person_asked(&handle, &mut events, deploy).await.err(), Some(Kind::Deploy), "deploys ask the person");
    assert_eq!(person_asked(&handle, &mut events, by_tool).await.err(), Some(Kind::Deploy), "deploys ask the person");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_pms_own_ticket_for_a_question_heard_as_asking_after_an_old_request_starts_at_once_and_is_handed_in() {
    // A hosted team, 2026-12-11: in a product's chat the person asked the PM to research two questions. Their words
    // shared a term with a request from hours before, so they were heard as asking after it and kept as no request;
    // the PM's own research ticket then served none, waited as work nobody asked for, and the PM's "todo" left it
    // there while telling it only "Updated". Nothing ran; the self-watch woke the PM an hour later off the ticket,
    // it did the work at its desk, and its hand-in failed: "You're not on a ticket".
    // SAFETY: as above.
    unsafe { std::env::set_var("EQUIPE_REQUEST_SETTLE", "0") };
    use equipe_core::protocol::autonomy::Autonomy;
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    // The older request, asked three hours ago in the PM's conversation and covered by its ticket.
    {
        let journal = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap();
        let build: equipe_core::protocol::Ticket = serde_json::from_value(json!({ "id": 0, "title": "Build the booking page", "body": "-", "status": "todo", "depends_on": [], "created_by": "pm", "owner": "frontend" })).unwrap();
        let build = journal.create_ticket(&build).unwrap();
        let then = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 3 * 3600;
        let words = "Make the booking page in English";
        let old = journal.requests().create(words, words, Some(1), Some("pm"), then, true).unwrap();
        journal.requests().link(old, build, None, Link::Linked, then).unwrap();
    }
    let (claude, _calls) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::SetAutonomyMode { squad: "acme".into(), mode: Autonomy::Full });
    until(&mut events, |e| matches!(e, Event::AutonomyChanged { state, .. } if state.mode == Autonomy::Full)).await;

    // The question shares "booking" with the old request: heard as asking after it, so not kept as one yet.
    handle.send(Command::Submit { session: 1, text: "How would the booking review work? Is $39 a fair price? Research my questions and tell me.\n(LONG)".into(), about: None });
    until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. })).await;
    assert_eq!(requests(&handle).await.len(), 1, "asking after the old one, by its words alone");

    // The PM puts its own research on the board: work made in answer to their words is what they asked for.
    let made = tool(&handle, "pm", "create_ticket", json!({ "title": "Research the booking review and its price", "body": "Answer both questions. SLOW", "owner": "pm", "kind": "task" })).await;
    assert!(!made.is_error && !made.text.contains("Proposed") && made.text.contains("R-2"), "{made:?}");
    // It starts at once, as a run of the PM's: the PM is on the ticket.
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    assert!(!started.is_empty());
    let snapshot = handle.snapshot("acme").await;
    assert!(snapshot.sessions.iter().any(|s| s.run.is_some_and(|r| r.ticket == 2)), "a run of the PM's holds T-2");
    // And the PM finishes it there: its hand-in is taken, and the ticket leaves todo.
    let handed = tool_on(&handle, "pm", 2, "submit_for_review", json!({ "summary": "Both questions answered with sources.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && matches!(ticket.status, TicketStatus::Review | TicketStatus::Done))).await;
    handle.shutdown().await;
}
