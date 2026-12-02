//! Handed-in work the person accepts in words, driven the way a screen and an
//! engine drive it: the PM's `propose_accept` (or a screen's reading of the
//! person's own words) in, the card out as an event — and nothing accepted
//! until the person's own command confirms it, which runs what the board's
//! buttons send. No tool accepts or merges, and nothing in the daemon does but
//! the person's commands.

use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use equipe_core::protocol::accept::{AcceptProposal, Confirmed, FROM_WORDS, Land, Verdict};
use equipe_core::protocol::rpc::{RunKey, ToolCall, ToolResult};
use equipe_core::protocol::{Access, Command, Event, SessionSpec, SessionState, TicketStatus};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-accept-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Windows canonicalization adds the verbatim `\\?\` prefix, which Git for
    // Windows does not accept as a `worktree add` destination.
    #[cfg(windows)]
    return dir;
    #[cfg(not(windows))]
    dir.canonicalize().unwrap()
}

/// Write an executable script without holding it open for writing (see tests/runtime.rs).
#[cfg(unix)]
fn write_script(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let draft = path.with_extension("draft");
    std::fs::write(&draft, script).unwrap();
    assert!(Process::new("cp").arg(&draft).arg(path).status().unwrap().success());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A stand-in `claude`, signed in: a ticket's turn takes a moment and writes
/// `HERO.md` where it runs; every turn answers in a line.
fn claude() -> PathBuf {
    #[cfg(unix)]
    let bin = scratch("bin").join("claude");
    #[cfg(windows)]
    let bin = scratch("bin").join("claude.exe");
    #[cfg(unix)]
    {
    let answer = r#"cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}}
{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#;
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\nif [ \"$2\" = --input-format ] && IFS= read -r line; then set -- -p \"$(printf '%s' \"$line\" | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"][\"content\"], end=\"\")')\" \"$@\"; fi\ncase \"$*\" in *\"You're on T-\"*) sleep 1; echo \"made by the squad\" > HERO.md;; esac\n{answer}\n"
    );
    write_script(&bin, &script);
    }
    #[cfg(windows)]
    {
        // A native fake keeps TP-5 independent of cmd.exe quoting. The real
        // npm `.cmd` launchers are exercised separately by the Windows job.
        let source = bin.with_extension("rs");
        std::fs::write(
            &source,
            r##"fn main() {
    if std::env::args().nth(1).as_deref() == Some("auth") {
        println!(r#"{{"loggedIn":true,"authMethod":"claude.ai"}}"#);
        return;
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    if std::fs::metadata(".git").is_ok_and(|m| m.is_file()) {
        std::fs::write("HERO.md", "made by the squad\n").unwrap();
    }
    println!(r#"{{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}}"#);
    println!(r#"{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"ok"}}}}}}"#);
    println!(r#"{{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{{"input_tokens":3,"output_tokens":1}}}}"#);
}
"##,
        )
        .unwrap();
        let built = Process::new("rustc").args(["--edition=2024", "-o"]).arg(&bin).arg(&source).status().unwrap();
        assert!(built.success(), "build the Windows fake engine");
    }
    bin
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

fn config(claude: &Path, home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        claude_binary: claude.to_string_lossy().into_owned(),
        // No Codex CLI either: the person's own must never run in a test.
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
    if tokio::time::timeout(Duration::from_secs(60), wait).await.is_err() {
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

/// Wait until the run of `ticket` has no turn going.
async fn run_idle(handle: &Handle, ticket: u32) {
    for _ in 0..600 {
        let snapshot = handle.snapshot("acme").await;
        if snapshot.sessions.iter().any(|s| s.run.is_some_and(|r| r.ticket == ticket) && s.state == SessionState::Ready) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("T-{ticket}'s run never ended its turn");
}

fn proposed(events: &[Event]) -> AcceptProposal {
    events.iter().find_map(|e| if let Event::AcceptProposed { proposal, .. } = e { Some(proposal.clone()) } else { None }).expect("proposed")
}

async fn status(handle: &Handle, id: u32) -> TicketStatus {
    handle.snapshot("acme").await.tickets.iter().find(|t| t.id == id).map(|t| t.status).expect("on the board")
}

/// A squad of a PM and a frontend on one repository: T-1 handed in, in
/// review, and T-2 waiting on it.
async fn handed_in() -> (Handle, UnboundedReceiver<Event>, PathBuf) {
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    // The PM's acceptance is what these look at: members don't land their own here.
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    tool(&handle, "pm", "create_ticket", json!({ "title": "Pricing", "body": "-", "owner": "frontend", "depends_on": [1] })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Hero done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    (handle, events, repo)
}

#[tokio::test]
async fn the_pm_puts_it_on_a_card_and_only_the_persons_confirmation_accepts_and_merges() {
    let (handle, mut events, repo) = handed_in().await;

    // A member doesn't put acceptance to the person: the tool is the PM's.
    let refused = tool(&handle, "frontend", "propose_accept", json!({ "verdict": "accept", "tickets": [1] })).await;
    assert!(refused.is_error && refused.text.contains("Only the PM"), "{refused:?}");
    // Checked before anything waits.
    let odd = tool(&handle, "pm", "propose_accept", json!({ "verdict": "accept", "tickets": [99] })).await;
    assert!(odd.is_error && odd.text.contains("there is no T-99"), "{odd:?}");

    // "전부 수락, 머지까지": the card goes up, T-2 (not handed in) left out, said why.
    let said = tool(&handle, "pm", "propose_accept", json!({ "verdict": "merge", "tickets": [1, 2, 1], "summary": "Hero", "why": "visible" })).await;
    assert!(!said.is_error && said.text.starts_with("Proposed — the person confirms on a card: accepting and merging T-1. Confirmed, T-2 can start."), "{said:?}");
    assert!(said.text.contains("Left out: T-2 is todo, not handed in yet.") && said.text.contains("Don't explain buttons"), "{said:?}");
    let card = proposed(&until(&mut events, |e| matches!(e, Event::AcceptProposed { .. })).await);
    assert_eq!((card.verdict, card.tickets.as_slice(), card.by.as_str(), card.session), (Verdict::Merge, &[1][..], "pm", 1));
    // Proposed is not accepted: still in review, and a screen attaching sees the card.
    assert_eq!(status(&handle, 1).await, TicketStatus::Review);
    assert_eq!(handle.snapshot("acme").await.accepts, std::slice::from_ref(&card));
    // The same again, from the PM or from the person's words on a screen: one card.
    let again = tool(&handle, "pm", "propose_accept", json!({ "verdict": "merge", "all": true })).await;
    assert!(!again.is_error && again.text.starts_with("Already on a card in front of the person: T-1"), "{again:?}");
    handle.send(Command::ProposeAccept { squad: "acme".into(), session: 1, verdict: Verdict::Merge, tickets: vec![1], note: String::new() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(handle.snapshot("acme").await.accepts.len(), 1);

    // The person confirms, merging as their screen's way says: what A and the merge send.
    handle.send(Command::ConfirmAccept { squad: "acme".into(), id: card.id, tickets: vec![Confirmed { ticket: 1, merge: Some(Land::Merge) }], said: None });
    let mut seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(seen.iter().any(|e| matches!(e, Event::AcceptClosed { id, confirmed: true, tickets, .. } if *id == card.id && tickets == &[1])), "{seen:#?}");
    assert_eq!(git(&repo, &["show", "main:HERO.md"]), "made by the squad", "on main");
    // And T-2, waiting on it, started as soon as it was accepted (its start can follow the merge's event).
    if !seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })) {
        seen.extend(until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await);
    }
    assert!(seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })), "{seen:#?}");
    assert!(handle.snapshot("acme").await.accepts.is_empty());
    // Confirmed again from another screen: nothing more.
    handle.send(Command::ConfirmAccept { squad: "acme".into(), id: card.id, tickets: vec![Confirmed::only(1)], said: None });
    handle.send(Command::DeclineAccept { squad: "acme".into(), id: card.id });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(status(&handle, 1).await, TicketStatus::Done);
    handle.shutdown().await;
}

#[tokio::test]
async fn the_pm_accepts_its_teams_work_itself_unless_the_person_keeps_that_for_themselves() {
    let (handle, mut events, repo) = handed_in().await;
    // A member doesn't accept its own or a teammate's work.
    let refused = tool(&handle, "frontend", "accept_work", json!({ "tickets": [1], "checked": "looks fine" })).await;
    assert!(refused.is_error && refused.text.contains("Only the PM"), "{refused:?}");
    // The PM says what it checked, or nothing is accepted.
    let bare = tool(&handle, "pm", "accept_work", json!({ "tickets": [1] })).await;
    assert!(bare.is_error && bare.text.contains("`checked`"), "{bare:?}");
    assert_eq!(status(&handle, 1).await, TicketStatus::Review);

    // Handed in, the PM is woken to look at it — not left until someone speaks to it.
    let woken = until(&mut events, |e| matches!(e, Event::UserMessage { session: 1, .. } | Event::TurnEnded { session: 1, .. })).await;
    assert!(woken.iter().any(|e| matches!(e, Event::TurnEnded { session: 1, .. })), "the PM took a turn on it: {woken:#?}");
    // Checked and accepted: done, merged into main, and what waited on it starts.
    let ok = tool(&handle, "pm", "accept_work", json!({ "tickets": [1, 2], "checked": "Read the diff: the hero renders, nothing else touched." })).await;
    assert!(!ok.is_error && ok.text.contains("Accepted T-1") && ok.text.contains("T-2"), "{ok:?}");
    let mut seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert_eq!(git(&repo, &["show", "main:HERO.md"]), "made by the squad", "on main");
    if !seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })) {
        seen.extend(until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await);
    }
    assert!(seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })), "{seen:#?}");
    assert!(handle.snapshot("acme").await.pm_accepts, "the PM accepts unless the person says otherwise");

    // A member's proposal is simply done: on the board, its own, no sorting.
    let put = tool(&handle, "frontend", "create_ticket", json!({ "title": "Footer links", "body": "-" })).await;
    assert!(!put.is_error && put.text.contains("is on the board"), "{put:?}");
    let footer = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.title == "Footer links").unwrap();
    assert_eq!((footer.status == TicketStatus::Proposed, footer.owner.as_deref()), (false, Some("frontend")));
    // The person keeps acceptance for themselves: the PM only puts it on a card.
    handle.send(Command::SetPmAccepts { squad: "acme".into(), on: false });
    until(&mut events, |e| matches!(e, Event::PmAcceptsChanged { on: false, .. })).await;
    // T-2's turn is over by now (its engine only takes a moment): a hand-in that
    // lands after its run's turn ended is settled at once, not at a turn end
    // that never comes.
    run_idle(&handle, 2).await;
    // Its own proposal runs beside T-2 now: the hand-in says which run it is.
    let handed = tool_on(&handle, "frontend", 2, "submit_for_review", json!({ "summary": "Pricing done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Review)).await;
    let kept = tool(&handle, "pm", "accept_work", json!({ "tickets": [2], "checked": "fine" })).await;
    assert!(kept.is_error && kept.text.contains("propose_accept"), "{kept:?}");
    assert_eq!(status(&handle, 2).await, TicketStatus::Review);
    handle.shutdown().await;
}

/// A 1×1 PNG.
const PNG: [u8; 67] = [
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

#[tokio::test]
async fn accepted_screen_work_is_shown_to_the_person_with_its_screenshots_and_link() {
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    // Its screenshots, saved in its worktree and never committed.
    let worktree = handle.snapshot("acme").await.tickets.iter().find(|t| t.id == 1).and_then(|t| t.worktree.clone()).expect("a worktree");
    std::fs::create_dir_all(worktree.join("handin-shots")).unwrap();
    for name in ["hero-1280.png", "hero-390.png", "hero-1280-dark.png"] {
        std::fs::write(worktree.join("handin-shots").join(name), PNG).unwrap();
    }
    let handed = tool(
        &handle,
        "frontend",
        "submit_for_review",
        json!({ "summary": "Hero done. Preview: https://hero-git-t1-acme.vercel.app/ (PR https://github.com/acme/site/pull/1)", "changes_screens": false,
                "images": ["handin-shots/hero-1280.png", "handin-shots/hero-390.png", "handin-shots/hero-1280-dark.png"] }),
    )
    .await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;

    let ok = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Looked at the screenshots." })).await;
    assert!(!ok.is_error, "{ok:?}");
    // The PM hears the person sees it already: no pasting, no extra turn for it.
    assert!(ok.text.contains("The person sees T-1's result in the team chat now: 3 screenshots, its link (https://hero-git-t1-acme.vercel.app/)"), "{ok:?}");
    assert!(ok.text.contains("Don't paste them again"), "{ok:?}");
    // The person sees it: the screenshots as attachment tags in the uploads, and the link.
    let seen = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.starts_with("T-1 is done"))).await;
    let text = seen.iter().rev().find_map(|e| if let Event::Notice { text, .. } = e { Some(text.clone()) } else { None }).unwrap();
    let uploads = home.join("uploads");
    let tags: Vec<&str> = text.lines().filter(|l| l.starts_with("[image: ")).collect();
    assert_eq!(tags.len(), 3, "{text}");
    for tag in &tags {
        let path = tag.trim_start_matches("[image: ").trim_end_matches(']');
        assert!(Path::new(path).starts_with(&uploads) && Path::new(path).is_file(), "{tag}");
    }
    assert!(text.starts_with("T-1 is done — here is how it looks now · Hero"), "{text}");
    assert!(text.ends_with("See it live: https://hero-git-t1-acme.vercel.app/"), "{text}");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_persons_words_raise_the_card_a_no_keeps_it_as_it_is_and_the_board_settles_it() {
    let (handle, mut events, _repo) = handed_in().await;

    // A screen read "T-1 수락" in the person's message: the card, in that conversation, at once.
    handle.send(Command::ProposeAccept { squad: "acme".into(), session: 1, verdict: Verdict::Accept, tickets: vec![1], note: String::new() });
    let card = proposed(&until(&mut events, |e| matches!(e, Event::AcceptProposed { .. })).await);
    assert_eq!((card.by.as_str(), card.session, card.tickets.as_slice()), (FROM_WORDS, 1, &[1][..]));
    // The PM, hearing the same words a moment later, raises nothing twice.
    let pm = tool(&handle, "pm", "propose_accept", json!({ "verdict": "accept", "tickets": [1] })).await;
    assert!(!pm.is_error && pm.text.starts_with("Already on a card"), "{pm:?}");

    // The person says no: nothing changes, the PM hears it, and it doesn't come back at once.
    handle.send(Command::DeclineAccept { squad: "acme".into(), id: card.id });
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::AcceptClosed { id, confirmed: false, .. } if *id == card.id)), "{seen:#?}");
    assert!(matches!(seen.last(), Some(Event::Notice { text, .. }) if text == "You didn't accept T-1 — it stays in review"), "{seen:#?}");
    assert_eq!(status(&handle, 1).await, TicketStatus::Review);
    let again = tool(&handle, "pm", "propose_accept", json!({ "verdict": "accept", "tickets": [1] })).await;
    assert!(again.is_error && again.text.contains("said no to that very card"), "{again:?}");

    // Sending back needs the person's words; then accepted on the board instead, the card is moot.
    let bare = tool(&handle, "pm", "propose_accept", json!({ "verdict": "changes", "tickets": [1] })).await;
    assert!(bare.is_error && bare.text.contains("`note`"), "{bare:?}");
    tool(&handle, "pm", "propose_accept", json!({ "verdict": "changes", "tickets": [1], "note": "Bigger button", "why": "visible" })).await;
    let back = proposed(&until(&mut events, |e| matches!(e, Event::AcceptProposed { .. })).await);
    handle.send(Command::Accept { squad: "acme".into(), ticket: 1 });
    let seen = until(&mut events, |e| matches!(e, Event::AcceptClosed { .. })).await;
    assert!(matches!(seen.last(), Some(Event::AcceptClosed { id, confirmed: false, .. }) if *id == back.id), "{seen:#?}");
    // Confirmed late, from a screen that hadn't heard: nothing is sent back.
    handle.send(Command::ConfirmAccept { squad: "acme".into(), id: back.id, tickets: vec![Confirmed::only(1)], said: None });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(status(&handle, 1).await, TicketStatus::Done);
    handle.shutdown().await;
}

// ── the project's checks, run on the merged result before the PM's acceptance lands ──

/// [`handed_in`], on a repository whose main declares `checks` in
/// `.equipe/checks.json`.
async fn handed_in_checked(checks: &str) -> (Handle, UnboundedReceiver<Event>, PathBuf) {
    let repo = repo();
    std::fs::create_dir_all(repo.join(".equipe")).unwrap();
    std::fs::write(repo.join(".equipe/checks.json"), checks).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "declare the checks"]);
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    // The PM's acceptance is what these look at: members don't land their own here.
    handle.send(Command::SetSelfLand { squad: "acme".into(), on: false });
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Hero done, tests pass.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    // Main moves on meanwhile: the branch is behind it, as T-578's was.
    std::fs::write(repo.join("LATER.md"), "later\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "later on main"]);
    (handle, events, repo)
}

fn on_main(repo: &Path, file: &str) -> bool {
    Process::new("git").arg("-C").arg(repo).args(["cat-file", "-e", &format!("main:{file}")]).stderr(std::process::Stdio::null()).status().unwrap().success()
}

#[cfg(unix)]
#[tokio::test]
async fn checks_that_pass_on_the_merged_result_accept_and_merge_it() {
    // The command sees the merge: the branch's file and main's later one together.
    let (handle, mut events, repo) = handed_in_checked(r#"{ "commands": ["test -f HERO.md && test -f LATER.md"] }"#).await;
    let main_before = git(&repo, &["rev-parse", "main"]);
    let ok = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Read the diff." })).await;
    assert!(!ok.is_error && ok.text.starts_with("Checking T-1 first"), "{ok:?}");
    // Not accepted on the PM's word: in review until the checks pass.
    assert_eq!(status(&handle, 1).await, TicketStatus::Review);
    let again = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "again" })).await;
    assert!(again.text.contains("checks are running already") || again.text.contains("accepted already"), "{again:?}");
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(seen.iter().any(|e| matches!(e, Event::Notice { text, .. } if text.contains("once the project's checks passed"))), "{seen:#?}");
    assert_eq!(status(&handle, 1).await, TicketStatus::Done);
    assert!(on_main(&repo, "HERO.md") && on_main(&repo, "LATER.md"));
    // What landed is the merge that was checked: main's old tip and the branch, as its parents.
    assert_eq!(git(&repo, &["rev-parse", "main^1"]), main_before);
    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn failing_checks_send_it_back_with_the_output_and_leave_main_untouched() {
    let (handle, mut events, repo) = handed_in_checked(r#"{ "commands": ["echo the hero breaks the build; test ! -f HERO.md"] }"#).await;
    let main_before = git(&repo, &["rev-parse", "main"]);
    let ok = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Looks right." })).await;
    assert!(!ok.is_error && ok.text.contains("Checking T-1"), "{ok:?}");
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Todo)).await;
    let back = seen.iter().rev().find_map(|e| if let Event::TicketChanged { ticket, .. } = e { (ticket.id == 1).then(|| ticket.clone()) } else { None }).unwrap();
    let note = back.note.unwrap_or_default();
    assert!(note.starts_with("Reopened by the PM: equipe ran the project's checks"), "{note}");
    assert!(note.contains("test ! -f HERO.md") && note.contains("exit code 1") && note.contains("the hero breaks the build"), "{note}");
    assert_eq!(back.owner.as_deref(), Some("frontend"), "back to its member");
    assert_eq!(git(&repo, &["rev-parse", "main"]), main_before, "main untouched");
    assert!(!on_main(&repo, "HERO.md"));
    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn main_failing_its_own_checks_doesnt_hold_the_work_and_one_ticket_fixes_main() {
    let (handle, mut events, repo) = handed_in_checked(r#"{ "commands": ["false"] }"#).await;
    tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Fine." })).await;
    // Not T-1's fault: it lands, the failure recorded as pre-existing on main.
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert_eq!(status(&handle, 1).await, TicketStatus::Done);
    assert!(on_main(&repo, "HERO.md"));
    let board = handle.snapshot("acme").await.tickets;
    let red: Vec<_> = board.iter().filter(|t| t.title == "Main is red: false").collect();
    assert_eq!(red.len(), 1, "{board:#?}");
    assert_eq!(red[0].priority, equipe_core::protocol::Priority::Urgent);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_checks_file_that_cant_be_read_merges_nothing() {
    let (handle, _events, repo) = handed_in_checked(r#"{ "command": ["typo"] }"#).await;
    let main_before = git(&repo, &["rev-parse", "main"]);
    let held = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Fine." })).await;
    assert!(held.text.starts_with("Nothing accepted.") && held.text.contains(".equipe/checks.json isn't valid"), "{held:?}");
    assert_eq!(status(&handle, 1).await, TicketStatus::Review);
    assert_eq!(git(&repo, &["rev-parse", "main"]), main_before);
    handle.shutdown().await;
}

#[tokio::test]
async fn with_no_checks_declared_it_merges_as_before_and_says_none_ran() {
    let (handle, mut events, repo) = handed_in().await;
    let ok = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Read the diff." })).await;
    assert!(!ok.is_error && ok.text.starts_with("Accepted T-1") && ok.text.contains("No project checks ran for T-1"), "{ok:?}");
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(seen.iter().any(|e| matches!(e, Event::Notice { text, .. } if text.contains("No project checks ran") && text.contains(".equipe/checks.json"))), "{seen:#?}");
    // On its way to main, the board says so — and once there, no longer.
    assert!(seen.iter().any(|e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.landing_now())), "{seen:#?}");
    assert!(seen.iter().rev().find_map(|e| if let Event::TicketChanged { ticket, .. } = e { (ticket.id == 1).then_some(!ticket.landing) } else { None }).unwrap());
    assert!(on_main(&repo, "HERO.md"));
    handle.shutdown().await;
}

#[tokio::test]
async fn accepted_work_whose_landing_failed_lands_again_without_asking_the_person_twice() {
    let (handle, mut events, repo) = handed_in().await;
    // A file left in main's checkout stands in the way of the landing.
    std::fs::write(repo.join("HERO.md"), "leftover\n").unwrap();
    let ok = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "Read the diff." })).await;
    assert!(!ok.is_error && ok.text.starts_with("Accepted T-1"), "{ok:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.off_main.is_some())).await;
    assert!(!on_main(&repo, "HERO.md"));
    // Cleared; the person now keeps acceptance for themselves — and still isn't asked:
    // T-1 was accepted already, and landing it again is no new acceptance.
    std::fs::remove_file(repo.join("HERO.md")).unwrap();
    handle.send(Command::SetPmAccepts { squad: "acme".into(), on: false });
    until(&mut events, |e| matches!(e, Event::PmAcceptsChanged { on: false, .. })).await;
    let again = tool(&handle, "pm", "propose_accept", json!({ "verdict": "merge", "tickets": [1], "summary": "Hero" })).await;
    assert!(!again.is_error && again.text.contains("accepted already") && again.text.contains("nothing to put to the person"), "{again:?}");
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::AcceptProposed { .. } | Event::ApprovalRequested { .. })), "no card: {seen:#?}");
    assert!(handle.snapshot("acme").await.accepts.is_empty());
    assert_eq!(git(&repo, &["show", "main:HERO.md"]), "made by the squad", "on main");
    handle.shutdown().await;
}

// ── the git side of the PM's acceptance, off the daemon's loop ──

#[tokio::test]
async fn an_acceptance_under_way_is_not_done_twice() {
    let (handle, mut events, repo) = handed_in().await;
    // Asked twice at once: the first is worked out off the loop, and the
    // second, meanwhile, hears that it is under way — nothing twice.
    let args = json!({ "tickets": [1], "checked": "Read the diff." });
    let (first, second) = tokio::join!(tool(&handle, "pm", "accept_work", args.clone()), tool(&handle, "pm", "accept_work", args));
    assert!(!first.is_error && first.text.starts_with("Accepted T-1"), "{first:?}");
    assert!(!second.is_error && second.text.starts_with("Nothing accepted.") && second.text.contains("T-1 is already being accepted"), "{second:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(on_main(&repo, "HERO.md"));
    assert_eq!(status(&handle, 1).await, TicketStatus::Done);
    // Asked again once it is through: it is simply done already.
    let late = tool(&handle, "pm", "accept_work", json!({ "tickets": [1], "checked": "again" })).await;
    assert!(late.text.starts_with("Nothing accepted.") && !late.text.contains("already being accepted"), "{late:?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_loop_answers_others_while_an_acceptance_is_worked_out() {
    let (handle, mut events, repo) = handed_in().await;
    // T-1's worktree holds a web project's dependencies, as real ones do:
    // releasing it takes a while, and none of that holds the loop.
    let worktree = handle.snapshot("acme").await.tickets.iter().find(|t| t.id == 1).and_then(|t| t.worktree.clone()).expect("T-1's worktree is kept");
    for package in 0..300 {
        let dir = worktree.join("node_modules").join(format!("package-{package}"));
        std::fs::create_dir_all(&dir).unwrap();
        for file in 0..10 {
            std::fs::write(dir.join(format!("file-{file}.js")), "module.exports = 1;\n").unwrap();
        }
    }
    // The acceptance and a screen's look at the board, asked together: the
    // board answers while the acceptance is still being worked out.
    let args = json!({ "tickets": [1], "checked": "Read the diff." });
    let (accepted, board) = tokio::join!(tool(&handle, "pm", "accept_work", args), handle.snapshot("acme"));
    let then = board.tickets.iter().find(|t| t.id == 1).map(|t| t.status);
    assert_eq!(then, Some(TicketStatus::Review), "the loop answered before the acceptance was through");
    // And the PM's call still answers with what really happened.
    assert!(!accepted.is_error && accepted.text.starts_with("Accepted T-1"), "{accepted:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(on_main(&repo, "HERO.md"));
    assert!(!worktree.exists(), "its worktree went");
    handle.shutdown().await;
}

/// The guarantee, in the code itself: the daemon accepts a ticket only for
/// [`Command::Accept`] (or the person's own move to done on the board), merges
/// only for [`Command::Merge`], sends back only for [`Command::Reopen`] (or
/// their move back) — and the only other places those commands are sent are
/// the person's [`Command::ConfirmAccept`] and the person's own words in a
/// [`Command::Say`] (`by_words`: low risk after its undo window, the rest only
/// read back and confirmed by their next own message, in "all by words"). No
/// tool, and no reading of a member's words, reaches any of it.
#[test]
fn nothing_accepts_or_merges_but_the_persons_commands() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![src.join("runtime.rs"), src.join("by_words.rs")];
    files.extend(std::fs::read_dir(src.join("runtime")).unwrap().flatten().map(|e| e.path()));
    files.sort();
    let watched = ["self.accept(", "self.merge(", "worktree::land(", "worktree::land_checked(", "self.reopen(", "end_work(id, WorkEnd::Accepted)", "TicketStatus::Done)", "Command::Accept {", "Command::Merge {", "Command::Reopen {", "confirm_accept("];
    let mut found: Vec<String> = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        // Only the daemon's own code: its tests send what screens send.
        let text = text.split("#[cfg(test)]").next().unwrap_or_default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with("//") {
                continue;
            }
            if watched.iter().any(|w| line.contains(w)) {
                found.push(format!("{name}: {line}"));
            }
        }
    }
    found.sort();
    let mut expected = vec![
            // The PM's `accept_work`, only while the person lets the PM accept (`SetPmAccepts`).
            "accept.rs: Box::pin(self.accept(squad, ticket, crate::telemetry::Accepter::Pm)).await;",
            "accept.rs: self.merge(squad, ticket, push);",
            // Work accepted already, its landing failed: landed again (`land_again`) — never a new acceptance.
            "accept.rs: self.merge(squad, ticket, push);",
            // Its closing git work (a worktree released), read before it is accepted and done off the loop.
            "accept.rs: self.close_git(squad, &t, &saved, TicketStatus::Done)",
            // The same, once the project's checks passed on the very merge that lands (`gate.rs`).
            "gate.rs: Box::pin(self.accept(squad, ticket, crate::telemetry::Accepter::Pm)).await;",
            "gate.rs: None => self.merge(squad, ticket, gate.push),",
            "gate.rs: worktree::land_checked(&repo, &branch, &merge).map(|main| (main, push.then(|| worktree::push_main(&repo).map(|_| ()))))",
            "accept.rs: pub(super) async fn confirm_accept(&mut self, squad: &str, id: u64, picked: Vec<Confirmed>, said: Option<equipe_protocol::by_words::Said>) {",
            "accept.rs: Box::pin(self.handle(Command::Reopen { squad, ticket, note: proposal.note.clone() })).await;",
            "accept.rs: Box::pin(self.handle(Command::Accept { squad: squad.clone(), ticket })).await;",
            "accept.rs: Box::pin(self.handle(Command::Merge { squad, ticket, push: land == Land::Push })).await;",
            // The PM's `change_setting` merge: always on a card, done by the daemon on the person's tap.
            "controls.rs: Change::Merge { ticket, push } => Command::Merge { squad: squad_name, ticket, push },",
            "runtime.rs: Command::Accept { squad, ticket } => self.accept(&squad, ticket, crate::telemetry::Accepter::Person).await,",
            "runtime.rs: Command::Merge { squad, ticket, push } => self.merge(&squad, ticket, push),",
            "runtime.rs: Command::Reopen { squad, ticket, note } => self.reopen(&squad, ticket, note).await,",
            "runtime.rs: Command::ConfirmAccept { squad, id, tickets, said } => self.confirm_accept(&squad, id, tickets, said).await,",
            "runtime.rs: self.end_work(id, WorkEnd::Accepted);",
            // A merge one of the above asked for, failed for another reason than a
            // conflict (`off_main: failed`), tried again a few times — never a new one.
            "runtime.rs: self.merge(&squad, ticket, push);",
            "runtime.rs: None => self.close_ticket(squad, found, TicketStatus::Done),",
            // Only read: the finished tickets whose spend estimates a new one's (`scope_gate`).
            "runtime.rs: let done: Vec<TicketId> = tickets.iter().filter(|t| t.status == TicketStatus::Done).map(|t| t.id).rev().take(40).collect();",
            "tickets.rs: board::Move::Accept => self.accept(squad, id, crate::telemetry::Accepter::Person).await,",
            "tickets.rs: board::Move::SendBack => self.reopen(squad, id, String::new()).await,",
            // The person's own words (`Say`), as their card's buttons would: run by `runtime/words.rs` only.
            "by_words.rs: Verb::Accept => vec![Command::Accept { squad, ticket }],",
            "by_words.rs: out.push(Command::Accept { squad: squad.clone(), ticket });",
            "by_words.rs: out.push(Command::Merge { squad, ticket, push });",
    ];
    expected.sort();
    assert_eq!(found, expected, "accepting, merging and sending back run only on the person's commands — and the PM's accept_work they allow");
    // And no member has a tool that accepts, merges or confirms — the PM accepts only with `accept_work`.
    for is_pm in [true, false] {
        for tool in equipe_core::board::tools(is_pm) {
            let name = tool["name"].as_str().unwrap();
            assert!(!name.contains("merge") && !name.contains("confirm") && (!name.contains("accept") || name == "propose_accept" || (is_pm && name == "accept_work")), "{name}");
        }
    }
}

// ── members land their own work (`flow`) ──

/// A squad of a PM, a designer and a frontend on one repository, members
/// landing their own work (the default).
async fn landing_squad() -> (Handle, UnboundedReceiver<Event>, PathBuf) {
    let repo = repo();
    // An origin, where the project deploys from: landed work is pushed there.
    let origin = scratch("origin");
    git(&origin, &["init", "-q", "--bare", "-b", "main"]);
    git(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    add(&handle, &mut events, 3, member(&repo, "designer")).await;
    (handle, events, repo)
}

#[tokio::test]
async fn work_handed_in_with_something_left_never_lands_by_itself_until_it_is_handed_in_whole() {
    let (handle, mut events, repo) = landing_squad().await;
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Hero built.", "changes_screens": false, "left": "The sign-up button doesn't save yet." })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(status(&handle, 1).await, TicketStatus::Review, "held for the PM: its main action doesn't work yet");
    assert!(Process::new("git").arg("-C").arg(&repo).args(["show", "main:HERO.md"]).output().map(|o| !o.status.success()).unwrap_or(true), "not on main");
    // Sent back for the function, then handed in whole: it lands by its member as any work.
    let back = tool(&handle, "pm", "comment", json!({ "id": 1, "text": "Make the sign-up button save first.", "review": "changes" })).await;
    assert!(!back.is_error, "{back:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::InProgress)).await;
    run_idle(&handle, 1).await;
    let whole = tool_on(&handle, "frontend", 1, "submit_for_review", json!({ "summary": "Sign-up saves.", "changes_screens": false })).await;
    assert!(!whole.is_error, "{whole:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert_eq!(status(&handle, 1).await, TicketStatus::Done);
    handle.shutdown().await;
}

#[tokio::test]
async fn work_that_needs_no_one_lands_by_its_member_and_what_a_person_must_see_waits_for_the_pm() {
    let (handle, mut events, repo) = landing_squad().await;
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Hero done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    // Nobody accepts it: its member lands it, the gates passing, and it is on main.
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert_eq!(git(&repo, &["show", "main:HERO.md"]), "made by the squad", "on main");
    assert_eq!(status(&handle, 1).await, TicketStatus::Done);
    // And it goes live: main is pushed to origin, as the PM's acceptance did.
    let origin = PathBuf::from(git(&repo, &["remote", "get-url", "origin"]));
    let mut pushed = String::new();
    for _ in 0..100 {
        pushed = Process::new("git").arg("-C").arg(&origin).args(["show", "main:HERO.md"]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default();
        if !pushed.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(pushed, "made by the squad", "pushed to origin");
    // The person's digest says who landed it.
    let mut decided = Vec::new();
    for _ in 0..100 {
        decided = handle.snapshot("acme").await.decided;
        if !decided.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = decided;

    // Money is the person's to see: it waits in review for the PM.
    tool(&handle, "pm", "create_ticket", json!({ "title": "Payment checkout page", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    run_idle(&handle, 2).await;
    let handed = tool_on(&handle, "frontend", 2, "submit_for_review", json!({ "summary": "Checkout done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Review)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(status(&handle, 2).await, TicketStatus::Review, "the gate holds it for the PM");
    handle.shutdown().await;
}

#[tokio::test]
async fn the_baton_moves_a_ticket_to_the_next_role_on_the_same_branch_with_no_new_ticket() {
    let (handle, mut events, _repo) = landing_squad().await;
    let made = tool(
        &handle,
        "pm",
        "create_ticket",
        json!({ "title": "New input box", "body": "-", "owner": "designer", "steps": [{ "text": "Prototype", "who": "designer" }, { "text": "Build", "who": "frontend" }] }),
    )
    .await;
    assert!(!made.is_error && made.text.contains("1. [ ] Prototype — designer"), "{made:?}");
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let branch = started.iter().rev().find_map(|e| if let Event::TicketChanged { ticket, .. } = e { ticket.branch.clone() } else { None });
    // Meta work and the next part go on the ticket, not new tickets.
    let check = tool(&handle, "designer", "create_ticket", json!({ "title": "Verify the input box", "body": "-", "label": "check" })).await;
    assert!(check.is_error && check.text.contains("check_steps"), "{check:?}");
    let ticked = tool(&handle, "designer", "check_steps", json!({ "done": [1], "add": [{ "text": "Empty state" }] })).await;
    assert!(!ticked.is_error && ticked.text.contains("1 of 3 done"), "{ticked:?}");
    let passed = tool(&handle, "designer", "pass_baton", json!({ "to": "frontend", "note": "Prototype is in design/." })).await;
    assert!(!passed.is_error && passed.text.contains("goes to frontend"), "{passed:?}");
    // The frontend picks it up: the same ticket, its branch kept, from the designer.
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, session, .. } if *session != 3)).await;
    let t = handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == 1).unwrap();
    assert_eq!((t.status, t.assignee.as_deref()), (TicketStatus::InProgress, Some("frontend")));
    assert_eq!(t.flow.as_ref().and_then(|f| f.from.as_deref()), Some("designer"));
    if let Some(branch) = branch {
        assert_eq!(t.branch.as_deref(), Some(branch.as_str()), "the same branch");
    }
    assert_eq!(handle.snapshot("acme").await.tickets.len(), 1, "no new ticket");
    handle.shutdown().await;
}

// ── finished work lands now: a red main, additive migrations, the PM's say ──

/// A squad of a PM, a frontend and a backend on a repository whose main
/// declares `checks` (if any), members landing their own work.
async fn landing_squad_with(checks: Option<&str>) -> (Handle, UnboundedReceiver<Event>, PathBuf) {
    let repo = repo();
    if let Some(checks) = checks {
        std::fs::create_dir_all(repo.join(".equipe")).unwrap();
        std::fs::write(repo.join(".equipe/checks.json"), checks).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "declare the checks"]);
    }
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    add(&handle, &mut events, 3, member(&repo, "backend")).await;
    (handle, events, repo)
}

/// The id of the ticket titled `title`.
async fn ticket_titled(handle: &Handle, title: &str) -> u32 {
    handle.snapshot("acme").await.tickets.iter().find(|t| t.title == title).map(|t| t.id).expect("on the board")
}

/// Where `branch` is checked out.
fn worktree_of(repo: &Path, branch: &str) -> PathBuf {
    let list = git(repo, &["worktree", "list", "--porcelain"]);
    let mut path = None;
    for line in list.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(p));
        }
        if line == format!("branch refs/heads/{branch}") {
            return path.expect("a worktree before its branch");
        }
    }
    panic!("{branch} isn't checked out: {list}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_check_main_fails_on_its_own_never_holds_finished_work_and_one_ticket_fixes_main() {
    let (handle, mut events, repo) = landing_squad_with(Some(r#"{ "commands": ["echo main is red; false"] }"#)).await;
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Hero done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    // No PM turn, no person: its member lands it though main fails the check on its own.
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(on_main(&repo, "HERO.md"));
    let red_title = "Main is red: echo main is red; false";
    let red = ticket_titled(&handle, red_title).await;
    let board = handle.snapshot("acme").await.tickets;
    let t = board.iter().find(|t| t.id == red).unwrap();
    assert_eq!((t.priority, t.owner.as_deref()), (equipe_core::protocol::Priority::Urgent, Some("frontend")), "top priority, with the member that met it");

    // Nothing waits on it: a dependency on it is refused.
    let chained = tool(&handle, "pm", "create_ticket", json!({ "title": "MCP draft formatting", "body": "-", "owner": "backend", "depends_on": [red] })).await;
    assert!(chained.is_error && chained.text.contains("nothing waits on it"), "{chained:?}");

    // A member that finds it failing on main too hands in anyway: the same ticket, not a second.
    tool(&handle, "pm", "create_ticket", json!({ "title": "MCP draft formatting", "body": "-", "owner": "backend" })).await;
    let mcp = ticket_titled(&handle, "MCP draft formatting").await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket, .. } if *ticket == mcp)).await;
    run_idle(&handle, mcp).await;
    let handed = tool_on(&handle, "backend", mcp, "submit_for_review", json!({ "summary": "Formatting done.", "changes_screens": false, "failing_on_main": ["echo main is red; false"] })).await;
    assert!(!handed.is_error && handed.text.contains("pre-existing on main") && handed.text.contains(&format!("T-{red}")), "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == mcp && ticket.status == TicketStatus::Done)).await;
    let reds = handle.snapshot("acme").await.tickets.iter().filter(|t| t.title == red_title).count();
    assert_eq!(reds, 1, "exactly one ticket fixes main");
    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_additive_migration_lands_like_code_and_a_destructive_one_waits_for_a_yes() {
    let (handle, mut events, repo) = landing_squad_with(None).await;
    // Additive: new table and a nullable column.
    tool(&handle, "pm", "create_ticket", json!({ "title": "Usage timing", "body": "-", "owner": "backend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let branch = started.iter().rev().find_map(|e| if let Event::TicketChanged { ticket, .. } = e { ticket.branch.clone().filter(|_| ticket.id == 1) } else { None }).expect("its branch");
    run_idle(&handle, 1).await;
    let tree = worktree_of(&repo, &branch);
    std::fs::create_dir_all(tree.join("db/migrations")).unwrap();
    std::fs::write(tree.join("db/migrations/225_usage_event_timing.sql"), "CREATE TABLE usage_event_timing (id bigserial PRIMARY KEY, took_ms int);\nALTER TABLE usage_events ADD COLUMN started_at timestamptz;\n").unwrap();
    // Asking the person to approve it isn't needed: it lands like code.
    let asked = tool_on(&handle, "backend", 1, "ask_person", json!({ "action": "Apply db/migrations/225_usage_event_timing.sql to production", "why": "new timing table", "summary": { "changes": "A new table" }, "kind": "production_data" })).await;
    assert!(!asked.is_error && asked.text.starts_with("Not asked") && asked.text.contains("land like code"), "{asked:?}");
    assert!(handle.snapshot("acme").await.approvals.is_empty(), "no card for the person");
    let handed = tool_on(&handle, "backend", 1, "submit_for_review", json!({ "summary": "Timing table added.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(on_main(&repo, "db/migrations/225_usage_event_timing.sql"), "landed by its member");

    // Destructive: it waits for a yes, in review.
    tool(&handle, "pm", "create_ticket", json!({ "title": "Usage cleanup", "body": "-", "owner": "backend" })).await;
    let started = until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    let branch = started.iter().rev().find_map(|e| if let Event::TicketChanged { ticket, .. } = e { ticket.branch.clone().filter(|_| ticket.id == 2) } else { None }).expect("its branch");
    run_idle(&handle, 2).await;
    let tree = worktree_of(&repo, &branch);
    std::fs::create_dir_all(tree.join("db/migrations")).unwrap();
    std::fs::write(tree.join("db/migrations/226_drop_old_usage.sql"), "DROP TABLE old_usage;\n").unwrap();
    let asked = tool_on(&handle, "backend", 2, "ask_person", json!({ "action": "Apply db/migrations/226_drop_old_usage.sql to production", "why": "cleanup", "summary": { "changes": "Drops a table" }, "kind": "production_data" })).await;
    assert!(!asked.text.starts_with("Not asked"), "a drop is the person's: {asked:?}");
    let handed = tool_on(&handle, "backend", 2, "submit_for_review", json!({ "summary": "Old table dropped.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 2 && ticket.status == TicketStatus::Review)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(status(&handle, 2).await, TicketStatus::Review, "the gate holds it");
    assert!(!on_main(&repo, "db/migrations/226_drop_old_usage.sql"));
    handle.shutdown().await;
}

#[tokio::test]
async fn the_pms_card_never_holds_work_its_member_lands() {
    let (handle, mut events, repo) = landing_squad_with(None).await;
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Hero done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.status == TicketStatus::Review)).await;
    // The PM, briefed of the hand-in, tries to put it to the person: no card, it lands by its member.
    let said = tool(&handle, "pm", "propose_accept", json!({ "verdict": "accept", "tickets": [1], "why": "visible" })).await;
    assert!(handle.snapshot("acme").await.accepts.is_empty(), "no card for work that lands itself: {said:?}");
    assert!(said.text.contains("landed by its member") || status(&handle, 1).await == TicketStatus::Done, "{said:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    assert!(handle.snapshot("acme").await.accepts.is_empty(), "no card left behind");
    assert!(on_main(&repo, "HERO.md"));
    handle.shutdown().await;
}

// ── landed work goes live: the project's own go-live command ──

/// A squad of a PM, a frontend and a backend on a repository pushed to an
/// origin, whose main declares `deploy` as its `.equipe/deploy.json`;
/// members landing their own work. `{runs}` in it is a file outside the
/// repository the command may write to.
async fn going_live_squad(deploy: &str) -> (Handle, UnboundedReceiver<Event>, PathBuf, PathBuf) {
    let repo = repo();
    let runs = scratch("runs").join("runs.txt");
    std::fs::create_dir_all(repo.join(".equipe")).unwrap();
    std::fs::write(repo.join(".equipe/deploy.json"), deploy.replace("{runs}", runs.to_str().unwrap())).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "declare how it goes live"]);
    let origin = scratch("origin");
    git(&origin, &["init", "-q", "--bare", "-b", "main"]);
    git(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    add(&handle, &mut events, 3, member(&repo, "backend")).await;
    (handle, events, repo, runs)
}

/// The lines the fake deploy wrote, once it wrote any (or after a minute).
async fn deploy_runs(runs: &Path) -> Vec<String> {
    for _ in 0..600 {
        if let Ok(text) = std::fs::read_to_string(runs)
            && !text.trim().is_empty()
        {
            return text.lines().map(str::to_owned).collect();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Vec::new()
}

#[cfg(unix)]
#[tokio::test]
async fn landings_close_together_go_live_once_by_the_projects_own_command() {
    let (handle, mut events, repo, runs) = going_live_squad(r#"{ "command": "git rev-parse HEAD >> {runs}", "from": "main", "quietSeconds": 8 }"#).await;
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    tool(&handle, "pm", "create_ticket", json!({ "title": "Search API", "body": "-", "owner": "backend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 2, .. })).await;
    run_idle(&handle, 1).await;
    run_idle(&handle, 2).await;
    // Both handed in at once: each lands by its member, and main is pushed each time.
    let one = tool_on(&handle, "frontend", 1, "submit_for_review", json!({ "summary": "Hero done.", "changes_screens": false })).await;
    let two = tool_on(&handle, "backend", 2, "submit_for_review", json!({ "summary": "API done.", "changes_screens": false })).await;
    assert!(!one.is_error && !two.is_error, "{one:?} {two:?}");
    for ticket in [1, 2] {
        until(&mut events, |e| matches!(e, Event::TicketChanged { ticket: t, .. } if t.id == ticket && t.merged == Some(true))).await;
    }
    // Pushed is not live: nothing ran yet, within the quiet time.
    assert!(std::fs::read_to_string(&runs).unwrap_or_default().is_empty(), "the command waits for landings to settle");
    // Once they settled, the command ran once for both, on main as pushed.
    let ran = deploy_runs(&runs).await;
    assert_eq!(ran.len(), 1, "{ran:?}");
    let pushed = git(&repo, &["rev-parse", "origin/main"]);
    assert_eq!(ran[0], pushed, "it deployed main as origin has it");
    // What it deployed is a deploy equipe saw succeed, not "on main".
    let seen = until(&mut events, |e| matches!(e, Event::DeploysChanged { deploys, .. } if deploys.iter().any(|d| d.source == equipe_core::protocol::deploys::DeploySource::Command))).await;
    let Some(Event::DeploysChanged { deploys, .. }) = seen.last() else { unreachable!() };
    let live = deploys.iter().find(|d| d.source == equipe_core::protocol::deploys::DeploySource::Command).unwrap();
    assert_eq!(live.to, pushed);
    // (Both members' engines write the same file: T-2 brings nothing new to main, so only T-1 is in it.)
    assert!(live.source.is_live() && live.tickets.contains(&1), "{live:?}");
    // And it doesn't run again on its own.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1, "one run for two landings");
    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_go_live_command_that_fails_reaches_the_pm_with_why() {
    let (handle, mut events, _repo, runs) = going_live_squad(r#"{ "command": "echo tried >> {runs}; echo 'Error: no deploy token' >&2; exit 4", "quietSeconds": 1 }"#).await;
    tool(&handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "-", "owner": "frontend" })).await;
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let handed = tool(&handle, "frontend", "submit_for_review", json!({ "summary": "Hero done.", "changes_screens": false })).await;
    assert!(!handed.is_error, "{handed:?}");
    until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == 1 && ticket.merged == Some(true))).await;
    // It ran, failed, and the PM's conversation says so — never that it went live.
    let seen = until(&mut events, |e| matches!(e, Event::Notice { session: 1, text, .. } if text.contains("isn't live yet"))).await;
    let Some(Event::Notice { text, .. }) = seen.last() else { unreachable!() };
    assert!(text.contains("`echo tried") && text.contains("failed"), "{text}");
    assert_eq!(deploy_runs(&runs).await, ["tried"]);
    assert!(
        !seen.iter().any(|e| matches!(e, Event::DeploysChanged { deploys, .. } if deploys.iter().any(|d| d.source.is_live()))),
        "a failed deploy is no deploy: {seen:#?}"
    );
    handle.shutdown().await;
}

// ── blocked on work that doesn't exist yet ──

/// The ticket `id` as the board has it.
async fn ticket_of(handle: &Handle, id: u32) -> equipe_core::protocol::Ticket {
    handle.snapshot("acme").await.tickets.into_iter().find(|t| t.id == id).expect("on the board")
}

/// Wait until ticket `id` is `status`.
async fn until_status(handle: &Handle, id: u32, want: TicketStatus) -> equipe_core::protocol::Ticket {
    for _ in 0..600 {
        let t = ticket_of(handle, id).await;
        if t.status == want {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("T-{id} never became {want:?}: {:?}", ticket_of(handle, id).await);
}

/// A frontend ticket needs a server endpoint nobody made: its member names
/// the missing piece, and equipe puts it on the board for the backend — the
/// frontend ticket waits on it, back to its member once it lands, passed to
/// nobody meanwhile.
#[tokio::test]
async fn a_hand_back_naming_the_missing_piece_makes_its_ticket_and_parks_the_blocked_one() {
    let (handle, mut events, _repo) = landing_squad_with(None).await;
    let made = tool(&handle, "pm", "create_ticket", json!({ "title": "Admin-only MCP delete", "body": "-", "owner": "frontend", "kind": "code" })).await;
    assert!(!made.is_error, "{made:?}");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    // A role the squad doesn't have is refused, with what to do instead.
    let nobody = tool_on(&handle, "frontend", 1, "hand_back", json!({ "reason": "cannot", "note": "-", "blocked_on": { "role": "data", "what": "Usage table" } })).await;
    assert!(nobody.is_error && nobody.text.contains("Nobody on the squad is data"), "{nobody:?}");
    let back = tool_on(
        &handle,
        "frontend",
        1,
        "hand_back",
        json!({ "reason": "cannot", "note": "The server contract has no such endpoint.", "blocked_on": { "role": "backend", "what": "Read-only admin status endpoint after a lost response" } }),
    )
    .await;
    assert!(!back.is_error && back.text.contains("waits on what is missing"), "{back:?}");
    let blocked = until_status(&handle, 1, TicketStatus::Todo).await;
    let board = handle.snapshot("acme").await.tickets;
    let prerequisite = board.iter().find(|t| t.title == "Read-only admin status endpoint after a lost response").expect("the missing piece is on the board");
    assert_eq!(prerequisite.owner.as_deref(), Some("backend"));
    assert!(prerequisite.body.contains("Unblocks T-1") && prerequisite.body.contains("no such endpoint"), "{}", prerequisite.body);
    assert_eq!(blocked.depends_on, vec![prerequisite.id], "the blocked ticket waits on it");
    assert_eq!((blocked.owner.as_deref(), blocked.assignee.as_deref()), (Some("frontend"), None), "and goes back to frontend once it lands");
    // The backend takes the missing piece; the blocked ticket stays parked.
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket, .. } if *ticket == prerequisite.id)).await;
    assert_eq!(ticket_of(&handle, 1).await.status, TicketStatus::Todo);
    assert_eq!(board.len(), 2, "one ticket made, nothing else");
    handle.shutdown().await;
}

/// The relay seen in production, caught by its notes: passed on, then
/// passed on again with a note that the endpoint doesn't exist — the second
/// isn't passed. The PM gets one card; its yes makes the missing ticket and
/// parks the blocked one on it.
#[tokio::test]
async fn a_second_pass_saying_something_is_missing_goes_to_the_pm_not_to_another_member() {
    let (handle, mut events, _repo) = landing_squad_with(None).await;
    let made = tool(&handle, "pm", "create_ticket", json!({ "title": "Admin-only MCP delete", "body": "-", "owner": "frontend", "kind": "code" })).await;
    assert!(!made.is_error, "{made:?}");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;
    let first = tool_on(&handle, "frontend", 1, "pass_baton", json!({ "to": "backend", "note": "The server contract has no such endpoint; can you check?" })).await;
    assert!(!first.is_error && first.text.contains("goes to backend"), "the first pass is a pass: {first:?}");
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, of: Some(3), .. })).await;
    let second = tool_on(&handle, "backend", 1, "pass_baton", json!({ "to": "frontend", "note": "That endpoint doesn't exist in the API contract either." })).await;
    assert!(!second.is_error && second.text.contains("isn't passed on") && second.text.contains("blocked_on"), "{second:?}");
    let parked = until_status(&handle, 1, TicketStatus::Proposed).await;
    assert!(parked.note.as_deref().is_some_and(|n| n.contains("same missing piece")), "{parked:?}");
    assert_eq!(parked.owner.as_deref(), Some("backend"), "not passed back to frontend");
    // The PM's yes: the missing ticket made, the blocked one waiting on it.
    let yes = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "blocked_on": { "role": "backend", "what": "Admin status endpoint, read-only" } })).await;
    assert!(!yes.is_error && yes.text.contains("Made T-2") && yes.text.contains("T-1 waits on it"), "{yes:?}");
    let blocked = ticket_of(&handle, 1).await;
    assert_eq!((blocked.status, blocked.depends_on.clone()), (TicketStatus::Todo, vec![2]));
    assert_eq!(ticket_of(&handle, 2).await.owner.as_deref(), Some("backend"));
    // Asked again, the one on the board is found, not another made.
    let again = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "blocked_on": { "role": "backend", "what": "Admin status endpoint, read-only" } })).await;
    assert!(again.text.contains("Found T-2"), "{again:?}");
    assert_eq!(handle.snapshot("acme").await.tickets.len(), 2);
    handle.shutdown().await;
}

#[tokio::test]
async fn a_first_version_goes_out_public_and_only_a_live_products_change_waits_for_a_yes() {
    // The owner, 2026-11-28: a new product's first version deploys public at once — no private preview first, no yes.
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    let made = tool(&handle, "pm", "create_ticket", json!({ "title": "First version of the shop", "body": "Build it.", "owner": "frontend", "wait_for_person": true })).await;
    assert!(!made.is_error, "{made:?}");
    let first = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap().ticket(1).unwrap().unwrap();
    assert!(!equipe_core::flow::held_for_person(&first.body), "a first version isn't held: {}", first.body);
    let refused = tool(&handle, "pm", "update_ticket", json!({ "id": 1, "wait_for_person": true })).await;
    assert!(refused.is_error && refused.text.contains("never been live"), "{refused:?}");

    // Once the product went live, a change the PM promised to show first waits for the person's yes.
    let deploy: equipe_core::protocol::deploys::Deploy = serde_json::from_value(json!({ "id": 1, "project": "repo", "path": repo, "to": "abc1234", "at": 1 })).unwrap();
    equipe_core::journal::Journal::for_squad(&home, "acme").unwrap().set_deploys(&[deploy]).unwrap();
    let held = tool(&handle, "pm", "create_ticket", json!({ "title": "New hero for the shop", "body": "Look A.", "owner": "frontend", "wait_for_person": true })).await;
    assert!(!held.is_error, "{held:?}");
    let second = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap().ticket(2).unwrap().unwrap();
    assert!(equipe_core::flow::held_for_person(&second.body), "{}", second.body);
    handle.shutdown().await;
}

#[tokio::test]
async fn done_work_that_changed_no_code_has_nothing_to_merge_and_raises_no_error() {
    // Team Aman's T-66, 2026-11-28: "Put asap live on its free address" changed no code; merging it failed with
    // "T-66 has no branch to merge" and the PM's turn ended in the catch-up fallback.
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let journal = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap();
    let t = equipe_core::protocol::Ticket { project: Some(repo.clone()), ..serde_json::from_value(json!({ "id": 0, "title": "Put the shop live on its free address", "body": "-", "status": "done", "owner": null, "assignee": null, "project": null, "depends_on": [], "branch": null, "created_by": "pm", "note": null })).unwrap() };
    let id = journal.create_ticket(&t).unwrap();
    drop(journal);
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    handle.send(Command::Merge { squad: "acme".into(), ticket: id, push: false });
    let seen = until(&mut events, |e| matches!(e, Event::TicketChanged { ticket, .. } if ticket.id == id && ticket.merged == Some(true)) || matches!(e, Event::Error { .. })).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::Error { .. })), "{seen:#?}");
    handle.shutdown().await;
}

#[tokio::test]
async fn work_the_person_will_see_first_goes_to_its_preview_but_never_live() {
    // `wait_for_person`: the deploy guard told the member "Show it on its preview" — and refused the preview too.
    let repo = repo();
    let home = scratch("home");
    squads::create(&home, "acme", &repo).unwrap();
    let (handle, mut events) = runtime::start(config(&claude(), &home));
    add(&handle, &mut events, 1, member(&repo, "pm")).await;
    add(&handle, &mut events, 2, member(&repo, "frontend")).await;
    // The product is live, so a change can be held for the person's yes.
    let deploy: equipe_core::protocol::deploys::Deploy = serde_json::from_value(json!({ "id": 1, "project": "repo", "path": repo, "to": "abc1234", "at": 1 })).unwrap();
    equipe_core::journal::Journal::for_squad(&home, "acme").unwrap().set_deploys(&[deploy]).unwrap();
    let held = tool(&handle, "pm", "create_ticket", json!({ "title": "New hero for the shop", "body": "Look A.", "owner": "frontend", "wait_for_person": true })).await;
    assert!(!held.is_error, "{held:?}");
    assert!(equipe_core::flow::held_for_person(&equipe_core::journal::Journal::for_squad(&home, "acme").unwrap().ticket(1).unwrap().unwrap().body));
    until(&mut events, |e| matches!(e, Event::WorkStarted { ticket: 1, .. })).await;

    // Live: refused, whichever way it would go live.
    let site = "mcp__equipe-platform__deploy_site";
    for (tool_name, input) in [
        (site, json!({})),
        (site, json!({ "preview": false })),
        ("mcp__equipe-platform__promote_version", json!({ "version": "v2" })),
        ("mcp__equipe-platform__deploy_main", json!({})),
    ] {
        let (behavior, message) = permission(&handle, &mut events, "frontend", tool_name, input.clone()).await;
        assert_eq!(behavior, "deny", "{tool_name} {input}");
        assert!(message.contains("would see this first") && message.contains("preview"), "{message}");
    }
    // Its preview is what the person was promised: not refused (off a hosted team's machine it is the person's card, as any tool).
    let (behavior, message) = permission(&handle, &mut events, "frontend", site, json!({ "preview": true })).await;
    assert_ne!(behavior, "deny", "{message}");
    handle.shutdown().await;
}
