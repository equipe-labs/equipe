//! The daemon over its socket: screens attach, detach and come back; the work
//! and its record outlive both the screens and the daemon process.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use equipe_core::gateway::{self, Client};
use equipe_core::protocol::rpc::ToolCall;
use equipe_core::protocol::{Access, Command, Entry, Event, SessionSpec, SessionState, TicketStatus};
use equipe_core::runtime::Config;
use equipe_core::squads;
use equipe_providers::CredentialStore;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A fresh directory — a counter keeps parallel tests apart — under /tmp,
/// because Unix socket paths are limited to ~100 bytes.
fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = PathBuf::from("/tmp").join(format!("eqg-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_claude(turn: &str) -> PathBuf {
    let bin = scratch("bin").join("claude");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\n{turn}\n"
    );
    write_script(&bin, &script);
    bin
}

/// Answers `text` after `delay` seconds, continuing sess-1 when asked to.
fn slow_answer(delay: &str) -> String {
    format!(
        r#"sleep {delay}
case "$*" in *"--resume sess-1"*) T=resumed;; *) T=fresh;; esac
cat <<EOF
{{"type":"system","subtype":"init","model":"m","session_id":"sess-1"}}
{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"$T"}}}}}}
{{"type":"result","subtype":"success","is_error":false,"result":"$T","usage":{{"input_tokens":1,"output_tokens":1}}}}
EOF"#
    )
}

fn config(home: &Path, claude: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        claude_binary: claude.to_string_lossy().into_owned(),
        // No Codex CLI either: the person's own must never run in a test.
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

async fn daemon(home: &Path, claude: &Path) -> (PathBuf, tokio::task::JoinHandle<std::io::Result<()>>) {
    daemon_with(config(home, claude)).await
}

async fn daemon_with(config: Config) -> (PathBuf, tokio::task::JoinHandle<std::io::Result<()>>) {
    let socket = gateway::socket_path(&config.home);
    let task = tokio::spawn({
        let socket = socket.clone();
        async move { gateway::serve(config, &socket, "test").await }
    });
    for _ in 0..100 {
        if gateway::is_running(&socket).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (socket, task)
}

async fn until(client: &mut Client, done: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut seen = Vec::new();
    let wait = async {
        while let Some(event) = client.next_event().await {
            let stop = done(&event);
            seen.push(event);
            if stop {
                return;
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(15), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
    seen
}

/// A designer joining the squad `acme` from `cwd`.
fn spec(cwd: &Path) -> SessionSpec {
    SessionSpec {
        engine: None,
        model: None,
        access: Access::ReadOnly,
        cwd: cwd.to_owned(),
        role: Some("designer".into()),
        squad: Some("acme".into()),
    }
}

/// A home with the squad `acme` working on a fresh project.
fn squad() -> (PathBuf, PathBuf) {
    let home = scratch("home");
    let project = scratch("proj");
    squads::create(&home, "acme", &project.canonicalize().unwrap()).unwrap();
    (home, project)
}

#[tokio::test]
async fn the_squad_outlives_its_screens_and_its_daemon() {
    let (home, project) = squad();
    let claude = fake_claude(&slow_answer("1"));
    let (socket, daemon_task) = daemon(&home, &claude).await;

    // Screen A opens a session and starts a slow turn, then leaves.
    let (mut a, hello) = Client::connect(&socket, "test", "acme").await.unwrap();
    assert!(hello.snapshot.sessions.is_empty());
    a.send(Command::Start { session: 11, spec: spec(&project) });
    until(&mut a, |e| matches!(e, Event::SessionStarted { .. })).await;
    a.send(Command::Submit { session: 11, text: "keep going without me".into(), about: None });
    until(&mut a, |e| matches!(e, Event::UserMessage { .. })).await;
    drop(a);

    // Screen B attaches mid-turn: it sees the work in progress, then its end.
    let (mut b, hello) = Client::connect(&socket, "test", "acme").await.unwrap();
    let session = &hello.snapshot.sessions[0];
    assert_eq!(session.session, 11);
    assert_eq!(session.state, SessionState::Working);
    assert_eq!(session.recent, vec![Entry::User { text: "keep going without me".into(), kept: Vec::new() }]);
    let rest = until(&mut b, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(rest.iter().any(|e| matches!(e, Event::TextDelta { text, .. } if text == "fresh")));
    drop(b);

    // The daemon stops; a new one resumes the session and its conversation.
    assert!(gateway::shutdown(&socket).await.unwrap());
    daemon_task.await.unwrap().unwrap();
    assert!(!socket.exists(), "the socket is cleaned up");
    let (socket, _daemon) = daemon(&home, &claude).await;

    let (mut c, hello) = Client::connect(&socket, "test", "acme").await.unwrap();
    let session = &hello.snapshot.sessions[0];
    assert_eq!(session.state, SessionState::Ready);
    assert_eq!(
        session.recent,
        vec![Entry::User { text: "keep going without me".into(), kept: Vec::new() }, Entry::Reply { text: "fresh".into() }]
    );
    c.send(Command::Submit { session: 11, text: "and now?".into(), about: None });
    let turn = until(&mut c, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(turn.iter().any(|e| matches!(e, Event::TextDelta { text, .. } if text == "resumed")));
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn two_screens_watch_the_same_team() {
    let (home, project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;

    let (mut a, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    let (mut b, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    a.send(Command::Start { session: 21, spec: spec(&project) });
    until(&mut a, |e| matches!(e, Event::SessionStarted { .. })).await;
    // B sees a session it didn't open, and the message A typed.
    until(&mut b, |e| matches!(e, Event::SessionStarted { session: 21, .. })).await;
    a.send(Command::Submit { session: 21, text: "from A".into(), about: None });
    let seen_by_b = until(&mut b, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(seen_by_b.iter().any(|e| matches!(e, Event::UserMessage { text, .. } if text == "from A")));
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_screens_hello_hears_what_the_daemon_can_do() {
    use equipe_core::protocol::rpc::{self, Hello, Message};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let (home, _project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let (reader, mut writer) = tokio::net::UnixStream::connect(&socket).await.unwrap().into_split();
    let mut lines = BufReader::new(reader).lines();
    let hello = serde_json::json!({ "version": "test", "squad": "acme" });
    writer.write_all(Message::request(1, rpc::HELLO, hello).to_line().as_bytes()).await.unwrap();
    let answer = loop {
        let message = Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if message.id == Some(1) {
            break message;
        }
    };
    // The names as they go over the wire: a screen matches on these strings.
    let sent = answer.result.clone().expect("a hello back");
    let named: Vec<&str> = sent["features"].as_array().expect("features on the wire").iter().filter_map(|f| f.as_str()).collect();
    for feature in ["journal_rpc", "role_instructions", "deploy_qa_evidence"] {
        assert!(named.contains(&feature), "`{feature}` missing from hello: {named:?}");
    }
    assert_eq!(answer.result_as::<Hello>().unwrap().features, rpc::features::all());
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_screen_says_its_language_when_it_attaches() {
    let (home, _project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let (mut screen, _) = Client::connect_in(&socket, "test", "acme", Some(equipe_core::i18n::Lang::De)).await.unwrap();
    screen.send(Command::Accept { squad: "acme".into(), ticket: 99 });
    let seen = until(&mut screen, |e| matches!(e, Event::Error { .. })).await;
    assert!(matches!(seen.last(), Some(Event::Error { message, .. }) if message == "Auf dem Board gibt es kein T-99."), "{seen:#?}");
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_screen_sees_only_its_own_squad() {
    let (home, project) = squad();
    let other = scratch("other");
    squads::create(&home, "beta", &other.canonicalize().unwrap()).unwrap();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let (mut acme, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    let (mut beta, _) = Client::connect(&socket, "test", "beta").await.unwrap();
    beta.send(Command::Start { session: 31, spec: SessionSpec { squad: Some("beta".into()), ..spec(&other) } });
    until(&mut beta, |e| matches!(e, Event::SessionStarted { .. })).await;
    acme.send(Command::Start { session: 32, spec: spec(&project) });
    let seen = until(&mut acme, |e| matches!(e, Event::SessionStarted { .. })).await;
    // The disk's level is every screen's, whichever squad: whatever this disk has.
    let seen: Vec<Event> = seen.into_iter().filter(|e| !matches!(e, Event::DiskLevel { .. })).collect();
    // A designer joining brings its weekly review: acme's own routines, to acme's screen.
    let (theirs, rest): (Vec<Event>, Vec<Event>) = seen.into_iter().partition(|e| matches!(e, Event::RoutinesChanged { .. }));
    assert!(theirs.iter().all(|e| matches!(e, Event::RoutinesChanged { squad, .. } if squad == "acme")), "{theirs:#?}");
    assert!(matches!(rest.as_slice(), [Event::SessionStarted { session: 32, .. }]), "{rest:#?}");
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_members_tool_call_reaches_the_board_over_the_socket() {
    let (home, project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let (mut screen, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    screen.send(Command::Start { session: 41, spec: spec(&project) });
    until(&mut screen, |e| matches!(e, Event::SessionStarted { .. })).await;

    let call = ToolCall {
        run: None,
        squad: "acme".into(),
        member: "designer".into(),
        name: "create_ticket".into(),
        arguments: serde_json::json!({ "title": "A logo", "body": "Something simple." }),
    };
    let result = gateway::call_tool(&socket, &call).await.unwrap();
    // Where the PM runs the work (the default), a member's ticket is simply on the board.
    assert!(!result.is_error && result.text.starts_with("T-1 is on the board"), "{result:?}");
    let seen = until(&mut screen, |e| matches!(e, Event::TicketChanged { .. })).await;
    assert!(matches!(seen.last(), Some(Event::TicketChanged { ticket, .. }) if ticket.status == TicketStatus::Todo));

    let stranger = ToolCall { member: "nobody".into(), ..call };
    assert!(gateway::call_tool(&socket, &stranger).await.unwrap().is_error);
    gateway::shutdown(&socket).await.unwrap();
}

/// A member's real board path, from under its engine: the engine starts the
/// board server its MCP config names, and that server calls the daemon as the
/// member it was started for. Its own calls go through; a call claiming
/// another member's name — board or desktop — is refused, whatever it says.
#[tokio::test]
async fn a_members_board_server_acts_only_as_its_own_member() {
    let (home, project) = squad();
    let bin = scratch("bin");
    let out = bin.join("calls.json");
    let exe = std::env::current_exe().unwrap();
    // The engine: hands its MCP config to the stand-in, then ends its turn.
    let claude = bin.join("claude");
    let script = [
        "#!/bin/sh",
        r#"if [ "$1" = "auth" ]; then echo '{"loggedIn":true,"authMethod":"claude.ai"}'; exit 0; fi"#,
        r#"prev=""; for a in "$@"; do if [ "$prev" = "--mcp-config" ]; then cfg="$a"; fi; prev="$a"; done"#,
        &format!(r#"EQ_STAND_IN=engine EQ_MCP_CONFIG="$cfg" '{}' --exact member_stand_in --nocapture >/dev/null 2>&1"#, exe.display()),
        "cat <<'EOF'",
        r#"{"type":"system","subtype":"init","model":"m","session_id":"sess-1"}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{"input_tokens":1,"output_tokens":1}}"#,
        "EOF",
    ]
    .join("\n");
    write_script(&claude, &script);
    // `equipe mcp`, as the engine starts it: the stand-in, with its arguments.
    let equipe = bin.join("equipe");
    write_script(&equipe, &format!("#!/bin/sh\nEQ_STAND_IN=board EQ_BOARD_ARGS=\"$*\" EQ_OUT='{}' exec '{}' --exact member_stand_in --nocapture\n", out.display(), exe.display()));
    let (socket, _daemon) = daemon_with(Config { equipe_binary: Some(equipe.clone()), ..config(&home, &claude) }).await;
    let (mut screen, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    screen.send(Command::Start { session: 61, spec: spec(&project) });
    until(&mut screen, |e| matches!(e, Event::SessionStarted { .. })).await;
    screen.send(Command::Submit { session: 61, text: "go".into(), about: None });
    until(&mut screen, |e| matches!(e, Event::TurnEnded { session: 61, .. })).await;

    let calls: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).expect("the board server ran")).unwrap();
    assert_eq!(calls["member"], "designer", "started for the member whose turn it is");
    let own = &calls["own"];
    assert!(own["is_error"] == false && own["text"].as_str().unwrap().starts_with("T-1 is on the board"), "{own}");
    for refused in [&calls["tool_as_pm"], &calls["desktop_as_pm"]] {
        assert!(refused["is_error"] == true && refused["text"].as_str().unwrap().contains("can't act as acme/pm"), "{refused}");
    }
    // Only its own ticket is on the board.
    let (_again, hello) = Client::connect(&socket, "test", "acme").await.unwrap();
    assert_eq!(hello.snapshot.tickets.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["From my own board"]);
    gateway::shutdown(&socket).await.unwrap();
}

/// A ticket's run — a lane of its member, beside its conversation — starts
/// its own engine, and the servers that engine starts call the daemon as the
/// member: its board and desktop calls are its member's own, never refused as
/// "not from a turn equipe runs", and never another member's.
#[tokio::test]
async fn a_ticket_runs_servers_act_as_its_member() {
    let home = scratch("home");
    let repo = scratch("repo");
    for args in [&["init", "-q", "-b", "main"][..], &["config", "user.name", "Test"], &["config", "user.email", "test@example.com"]] {
        assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(args).status().unwrap().success());
    }
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    for args in [&["add", "-A"][..], &["commit", "-q", "-m", "init"]] {
        assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(args).status().unwrap().success());
    }
    squads::create(&home, "acme", &repo.canonicalize().unwrap()).unwrap();
    let bin = scratch("bin");
    let out = bin.join("calls");
    std::fs::create_dir_all(&out).unwrap();
    let exe = std::env::current_exe().unwrap();
    let claude = bin.join("claude");
    let script = [
        "#!/bin/sh",
        r#"if [ "$1" = "auth" ]; then echo '{"loggedIn":true,"authMethod":"claude.ai"}'; exit 0; fi"#,
        r#"prev=""; for a in "$@"; do if [ "$prev" = "--mcp-config" ]; then cfg="$a"; fi; prev="$a"; done"#,
        &format!(r#"[ -n "$cfg" ] && EQ_STAND_IN=engine EQ_MCP_CONFIG="$cfg" '{}' --exact member_stand_in --nocapture >/dev/null 2>&1"#, exe.display()),
        "cat <<'EOF'",
        r#"{"type":"system","subtype":"init","model":"m","session_id":"sess-1"}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{"input_tokens":1,"output_tokens":1}}"#,
        "EOF",
    ]
    .join("\n");
    write_script(&claude, &script);
    let equipe = bin.join("equipe");
    write_script(&equipe, &format!("#!/bin/sh\nEQ_STAND_IN=run EQ_BOARD_ARGS=\"$*\" EQ_OUT='{}' exec '{}' --exact member_stand_in --nocapture\n", out.display(), exe.display()));
    let (socket, _daemon) = daemon_with(Config { equipe_binary: Some(equipe.clone()), ..config(&home, &claude) }).await;
    let (mut screen, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    for (session, role) in [(71, "pm"), (72, "frontend")] {
        screen.send(Command::Start { session, spec: SessionSpec { access: Access::EditFiles, role: Some(role.into()), ..spec(&repo) } });
        until(&mut screen, |e| matches!(e, Event::SessionStarted { session: s, .. } if *s == session)).await;
    }
    let made = gateway::call_tool(
        &socket,
        &ToolCall { run: None, squad: "acme".into(), member: "pm".into(), name: "create_ticket".into(), arguments: serde_json::json!({ "title": "A footer", "body": "-", "owner": "frontend", "kind": "code" }) },
    )
    .await
    .unwrap();
    assert!(!made.is_error, "{made:?}");
    // The run's engine starts its servers; they write down what the daemon said.
    let file = out.join("frontend.json");
    for _ in 0..600 {
        if file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let calls: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).expect("the run's servers ran")).unwrap();
    assert!(calls["run"].is_string(), "started for the ticket's run: {calls}");
    for own in [&calls["board"], &calls["desktop"]] {
        let text = own["text"].as_str().unwrap_or_default();
        assert!(!text.contains("doesn't come from a turn") && !text.contains("can't act as"), "its own call is its member's: {own}");
    }
    assert!(calls["board"]["is_error"] == false, "{calls}");
    let as_pm = &calls["desktop_as_pm"];
    assert!(as_pm["is_error"] == true && as_pm["text"].as_str().unwrap().contains("can't act as acme/pm"), "{as_pm}");
    gateway::shutdown(&socket).await.unwrap();
}

/// The engine and the board server of the test above, when this test binary
/// is run as one of them (`EQ_STAND_IN`); nothing otherwise.
#[test]
fn member_stand_in() {
    match std::env::var("EQ_STAND_IN").as_deref() {
        // The engine: starts the board server as its MCP config says.
        Ok("engine") => {
            let config: serde_json::Value = serde_json::from_str(&std::env::var("EQ_MCP_CONFIG").unwrap()).unwrap();
            let board = &config["mcpServers"]["equipe"];
            let args: Vec<&str> = board["args"].as_array().unwrap().iter().filter_map(serde_json::Value::as_str).collect();
            let status = std::process::Command::new(board["command"].as_str().unwrap()).args(args).stdout(std::process::Stdio::null()).status().unwrap();
            assert!(status.success());
        }
        // The board server: its own call, then two as someone else.
        Ok("board") => {
            let args: Vec<String> = std::env::var("EQ_BOARD_ARGS").unwrap().split(' ').map(str::to_owned).collect();
            let arg = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
            let (squad, member, home) = (arg("--squad").unwrap(), arg("--member").unwrap(), PathBuf::from(arg("--home").unwrap()));
            let run = arg("--run").and_then(|r| equipe_core::protocol::rpc::RunKey::parse(&r));
            let socket = gateway::socket_path(&home);
            let ticket = |member: &str, title: &str| ToolCall { run, squad: squad.clone(), member: member.to_owned(), name: "create_ticket".into(), arguments: serde_json::json!({ "title": title, "body": "-" }) };
            let calls = tokio::runtime::Runtime::new().unwrap().block_on(async {
                let own = gateway::call_tool(&socket, &ticket(&member, "From my own board")).await.unwrap();
                let tool_as_pm = gateway::call_tool(&socket, &ticket("pm", "As the PM")).await.unwrap();
                let desktop = ToolCall { name: "snapshot".into(), arguments: serde_json::json!({}), ..ticket("pm", "-") };
                let desktop_as_pm = gateway::call_desktop(&socket, &desktop).await.unwrap();
                serde_json::json!({ "member": member, "own": own, "tool_as_pm": tool_as_pm, "desktop_as_pm": desktop_as_pm })
            });
            // The first turn's only: a later one doesn't write over it.
            if let Ok(mut file) = std::fs::OpenOptions::new().write(true).create_new(true).open(std::env::var("EQ_OUT").unwrap()) {
                use std::io::Write as _;
                file.write_all(calls.to_string().as_bytes()).unwrap();
            }
        }
        // A ticket run's server: its own board and desktop, then a desktop as someone else.
        Ok("run") => {
            let args: Vec<String> = std::env::var("EQ_BOARD_ARGS").unwrap().split(' ').map(str::to_owned).collect();
            let arg = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
            let (squad, member, home) = (arg("--squad").unwrap(), arg("--member").unwrap(), PathBuf::from(arg("--home").unwrap()));
            let Some(run_arg) = arg("--run") else { return };
            let run = equipe_core::protocol::rpc::RunKey::parse(&run_arg);
            let socket = gateway::socket_path(&home);
            let call = |member: &str, name: &str| ToolCall { run, squad: squad.clone(), member: member.to_owned(), name: name.into(), arguments: serde_json::json!({}) };
            let calls = tokio::runtime::Runtime::new().unwrap().block_on(async {
                let board = gateway::call_tool(&socket, &call(&member, "board")).await.unwrap();
                let desktop = gateway::call_desktop(&socket, &call(&member, "apps")).await.unwrap();
                let desktop_as_pm = gateway::call_desktop(&socket, &call("pm", "apps")).await.unwrap();
                serde_json::json!({ "member": member, "run": run_arg, "board": board, "desktop": desktop, "desktop_as_pm": desktop_as_pm })
            });
            let file = PathBuf::from(std::env::var("EQ_OUT").unwrap()).join(format!("{member}.json"));
            if let Ok(mut file) = std::fs::OpenOptions::new().write(true).create_new(true).open(file) {
                use std::io::Write as _;
                file.write_all(calls.to_string().as_bytes()).unwrap();
            }
        }
        _ => {}
    }
}

/// A screen that says it has a browser panel — the app, here or on another
/// Mac — gets a member's browser handed to it rather than a window on the
/// daemon's screen, for as long as it stays attached.
#[tokio::test]
async fn while_the_app_is_attached_a_handed_over_browser_goes_to_its_panel_not_this_macs_screen() {
    // The screen this test puts the browser on exists, also on a Linux runner with no display.
    // SAFETY: the same value from every test that sets it.
    unsafe { std::env::set_var("EQUIPE_SCREEN", "yes") };
    use equipe_core::protocol::rpc::{self, HelloParams, Message};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let (home, project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    // The browser host: a Chrome that never says anything.
    let npx = scratch("npx").join("npx");
    write_script(&npx, "#!/bin/sh\nexec cat > /dev/null\n");
    let (socket, _daemon) = daemon_with(Config { npx: Some(npx), browser_host: true, ..config(&home, &claude) }).await;
    let (mut screen, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    screen.send(Command::Start { session: 51, spec: SessionSpec { role: Some("pm".into()), ..spec(&project) } });
    until(&mut screen, |e| matches!(e, Event::SessionStarted { .. })).await;
    let call = ToolCall { run: None, squad: "acme".into(), member: "pm".into(), name: "show_my_browser".into(), arguments: serde_json::json!({ "why": "Sign in to App Store Connect" }) };

    // The app attaches, saying it has a panel (closed for now).
    let app = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = app.into_split();
    let hello = HelloParams { version: "app".into(), squad: "acme".into(), lang: None, browser_panel: true, phone: false, web_view: false, runs: false, remote: false };
    writer.write_all(Message::request(1, rpc::HELLO, hello).to_line().as_bytes()).await.unwrap();
    let mut lines = tokio::io::BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        if Message::from_line(&line).is_ok_and(|m| m.id == Some(1)) {
            break;
        }
    }
    let result = gateway::call_tool(&socket, &call).await.unwrap();
    assert!(result.text.contains("browser panel"), "to the app's panel: {result:?}");

    // The app gone: the window on this Mac, as before.
    drop((lines, writer));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let result = gateway::call_tool(&socket, &call).await.unwrap();
    assert!(result.text.contains("comes up on the person's screen"), "{result:?}");
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn only_one_daemon_per_socket() {
    let home = scratch("home");
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let second = gateway::serve(config(&home, &claude), &socket, "test").await;
    assert_eq!(second.unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_stale_socket_file_does_not_block_a_new_daemon() {
    let home = scratch("home");
    let claude = fake_claude(&slow_answer("0"));
    let socket = gateway::socket_path(&home);
    std::fs::write(&socket, b"").unwrap(); // left behind by a daemon that crashed
    let (socket, _daemon) = daemon(&home, &claude).await;
    assert!(gateway::is_running(&socket).await);
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_screen_that_said_hello_reads_back_an_upload_and_nothing_else() {
    use equipe_core::protocol::rpc::{self, Message, ReadUpload, UploadRead};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let (home, _project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let (_, shot) = gateway::create_upload(&home, "paste.png", None).unwrap();
    std::fs::write(&shot, b"picture").unwrap();

    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut ask = async |id: u64, method: &str, params: serde_json::Value| -> Message {
        writer.write_all(Message::request(id, method, params).to_line().as_bytes()).await.unwrap();
        loop {
            let message = Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if message.id == Some(id) {
                return message;
            }
        }
    };
    let read = |path: &std::path::Path| serde_json::to_value(ReadUpload { path: path.to_owned(), size_only: false }).unwrap();

    let before = ask(1, rpc::READ_UPLOAD, read(&shot)).await;
    assert!(before.error.is_some(), "not before hello: {before:?}");
    let hello = ask(2, rpc::HELLO, serde_json::json!({ "version": "test", "squad": "acme" })).await;
    assert!(hello.result.is_some());
    let got = ask(3, rpc::READ_UPLOAD, read(&shot)).await.result_as::<UploadRead>().unwrap();
    assert_eq!(got.size, 7);
    use base64::Engine as _;
    assert_eq!(base64::engine::general_purpose::STANDARD.decode(got.data.unwrap()).unwrap(), b"picture");
    let outside = ask(4, rpc::READ_UPLOAD, read(&home.join("squads.json"))).await;
    assert!(outside.error.is_some() && outside.result.is_none(), "{outside:?}");
    let climbing = ask(5, rpc::READ_UPLOAD, read(&gateway::uploads_dir(&home).join("../squads.json"))).await;
    assert!(climbing.error.is_some());
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn the_look_of_the_screen_used_last_is_kept_and_outlives_it() {
    use equipe_core::protocol::look::{PersonLook, ScreenLook, Theme};
    use equipe_core::protocol::rpc::{self, Message};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let (home, _project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let look = |machine: &str, lang: &str, idle: Option<u64>| ScreenLook {
        machine: machine.into(),
        app: "equipe-desktop".into(),
        version: if machine == "MacBook" { "0.103.25".into() } else { "0.86.3".into() },
        lang: lang.into(),
        theme: Theme::Light,
        width: 1300,
        height: 800,
        sidebar_width: Some(180),
        zoom: 100,
        idle,
        ..ScreenLook::default()
    };
    // A screen of its own: the hello, then what it tells; asked back on another line.
    let screen = async |hello: bool, told: &[ScreenLook]| -> (tokio::net::unix::OwnedWriteHalf, tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>) {
        let (reader, mut writer) = tokio::net::UnixStream::connect(&socket).await.unwrap().into_split();
        let mut lines = BufReader::new(reader).lines();
        if hello {
            writer.write_all(Message::request(1, rpc::HELLO, serde_json::json!({ "version": "app", "squad": "acme" })).to_line().as_bytes()).await.unwrap();
            while Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap().id != Some(1) {}
        }
        for look in told {
            writer.write_all(Message::notification(rpc::SCREEN_LOOK, look).to_line().as_bytes()).await.unwrap();
        }
        (writer, lines)
    };
    let asked = async || -> PersonLook {
        let (mut writer, mut lines) = screen(false, &[]).await;
        // What a screen tells lands off the line: asked until it is there, a moment at most.
        writer.write_all(Message::request(9, rpc::PERSON_LOOK, serde_json::json!({})).to_line().as_bytes()).await.unwrap();
        loop {
            let message = Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if message.id == Some(9) {
                return message.result_as::<PersonLook>().expect("an answer, empty or not");
            }
        }
    };
    let settled = async |want: &str| -> PersonLook {
        for _ in 0..100 {
            let got = asked().await;
            if got.look.as_ref().is_some_and(|s| s.look.machine == want) {
                return got;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{want}'s look never became the person's: {:?}", asked().await);
    };
    assert_eq!(asked().await, PersonLook::default(), "no screen ever said");
    // Told before hello: no squad to keep it for.
    drop(screen(false, &[look("Stranger", "fr", Some(0))]).await);
    // The MacBook, in use; the Mac mini's app after it, with nobody at it.
    let macbook = screen(true, &[look("MacBook", "en", Some(0))]).await;
    let person = settled("MacBook").await.look.unwrap();
    assert_eq!((person.look.lang.as_str(), person.look.version.as_str(), person.look.sidebar_width), ("en", "0.103.25", Some(180)));
    let mini = screen(true, &[look("Mac mini", "ko", None)]).await;
    for _ in 0..100 {
        if equipe_core::looks::of(&home, "acme").screens.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(equipe_core::looks::of(&home, "acme").screens.len(), 2, "the mini's kept too");
    assert_eq!(asked().await.look.unwrap().look.machine, "MacBook", "the screen used last, not the one heard from last");
    // Both gone, the daemon still knows — and from the journal, the next one too.
    drop((macbook, mini));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(asked().await.look.unwrap().look.machine, "MacBook");
    assert_eq!(equipe_core::looks::person(&home).unwrap().look.machine, "MacBook");
    assert!(!equipe_core::looks::of(&home, "acme").screens.iter().any(|s| s.look.machine == "Stranger"));
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_screen_reads_the_pictures_its_squad_shows_and_nothing_else() {
    use equipe_core::protocol::decide::{Choice, Question, QuestionSet};
    use equipe_core::protocol::rpc::{self, ImageRead, Message, ReadImage};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let (home, _project) = squad();
    let folder = equipe_core::squad_home::path(&home, "acme");
    std::fs::create_dir_all(folder.join("brand")).unwrap();
    // A 2×1 PNG, and one beside it that nothing shows.
    image::RgbImage::new(2, 1).save(folder.join("brand/a.png")).unwrap();
    image::RgbImage::new(2, 1).save(folder.join("brand/hidden.png")).unwrap();
    let shown = folder.join("brand/a.png").canonicalize().unwrap().to_string_lossy().into_owned();
    let hidden = folder.join("brand/hidden.png").canonicalize().unwrap().to_string_lossy().into_owned();
    let option = |label: &str, images: Vec<String>| Choice { label: label.into(), images, ..Choice::default() };
    let set = QuestionSet {
        id: 5,
        session: 1,
        member: "designer".into(),
        ticket: None,
        questions: vec![Question { question: "Which logo?".into(), options: vec![option("A", vec![shown.clone()]), option("B", vec![])], ..Question::default() }],
        asked_at: 1,
        review: false,
        retro: None,
    };
    let journal = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap();
    journal.set_questions(&[set]).unwrap();
    // A reply that embeds a picture (relative to where its member works) and names a folder.
    std::fs::create_dir_all(folder.join("drafts/T-2 갤러리")).unwrap();
    image::RgbImage::new(3, 2).save(folder.join("drafts/plan.png")).unwrap();
    image::RgbImage::new(4, 2).save(folder.join("drafts/T-2 갤러리/site.png")).unwrap();
    let record = equipe_core::journal::SessionRecord { id: 9, member: None, mode: None, engine: equipe_core::protocol::Engine::Claude, model: None, access: equipe_core::protocol::Access::ReadOnly, cwd: folder.clone(), repo: None, branch: None, base: None, engine_session: None, title: None, tokens: 0, open: false };
    journal.record_session(&record).unwrap();
    let said = format!("시안입니다.\n\n![평면도](drafts/plan.png)\n\n폴더: {}/drafts/T-2 갤러리/", folder.display());
    journal.append(9, &equipe_core::protocol::Entry::Reply { text: said }).unwrap();
    drop(journal);
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;

    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut ask = async |id: u64, method: &str, params: serde_json::Value| -> Message {
        writer.write_all(Message::request(id, method, params).to_line().as_bytes()).await.unwrap();
        loop {
            let message = Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if message.id == Some(id) {
                return message;
            }
        }
    };
    let read = |squad: &str, path: &str| serde_json::to_value(ReadImage { squad: squad.into(), path: path.into(), max: Some(64) }).unwrap();

    let before = ask(1, rpc::READ_IMAGE, read("acme", &shown)).await;
    assert!(before.error.is_some(), "not before hello: {before:?}");
    assert!(ask(2, rpc::HELLO, serde_json::json!({ "version": "test", "squad": "acme" })).await.result.is_some());
    let got = ask(3, rpc::READ_IMAGE, read("acme", &shown)).await.result_as::<ImageRead>().unwrap();
    assert_eq!((got.mime.as_str(), got.width, got.height), ("image/png", Some(2), Some(1)));
    let unshown = ask(4, rpc::READ_IMAGE, read("acme", &hidden)).await;
    assert!(unshown.error.is_some() && unshown.result.is_none(), "{unshown:?}");
    let other = ask(5, rpc::READ_IMAGE, read("zeta", &shown)).await;
    assert!(other.error.is_some(), "only the squad it follows: {other:?}");
    let secret = ask(6, rpc::READ_IMAGE, read("acme", &home.join("squads.json").to_string_lossy())).await;
    assert!(secret.error.is_some());
    // The reply's picture, by the path a screen makes of it; the folder's, listed then read.
    let plan = folder.join("drafts/plan.png").to_string_lossy().into_owned();
    let got = ask(7, rpc::READ_IMAGE, read("acme", &plan)).await.result_as::<ImageRead>().unwrap();
    assert_eq!(got.width, Some(3));
    let named = format!("{}/drafts/T-2 갤러리", folder.display());
    let list = |squad: &str| serde_json::to_value(rpc::ListImages { squad: squad.into(), folder: named.clone(), max: None }).unwrap();
    let listed = ask(8, rpc::LIST_IMAGES, list("acme")).await.result_as::<rpc::ImageList>().unwrap();
    assert_eq!((listed.total, listed.images.len()), (1, 1));
    assert_eq!(ask(9, rpc::READ_IMAGE, read("acme", &listed.images[0])).await.result_as::<ImageRead>().unwrap().width, Some(4));
    assert!(ask(10, rpc::LIST_IMAGES, list("zeta")).await.error.is_some(), "only the squad it follows");
    let unnamed = serde_json::to_value(rpc::ListImages { squad: "acme".into(), folder: folder.join("brand").to_string_lossy().into_owned(), max: None }).unwrap();
    assert!(ask(11, rpc::LIST_IMAGES, unnamed).await.error.is_some(), "a folder nothing names");
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_screen_watches_a_tickets_design_work_from_its_design_folder_only() {
    use equipe_core::design::lint::record::{self, Record};
    use equipe_core::protocol::rpc::{self, ImageRead, Message, ReadImage};
    use equipe_core::protocol::studio::{Studio, StudioAsk};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let (home, _project) = squad();
    // A designer's ticket at work, its worktree's design folder holding a check and its picture.
    let worktree = scratch("studio-worktree").canonicalize().unwrap();
    let design = worktree.join("design");
    std::fs::create_dir_all(design.join("checks/home")).unwrap();
    image::RgbImage::new(5, 3).save(design.join("checks/home/1280.png")).unwrap();
    record::write(&design, &Record { screen: "home".into(), at: 10, rendered: true, pictures: vec!["design/checks/home/1280.png".into()], ..Record::default() }).unwrap();
    image::RgbImage::new(2, 2).save(worktree.join("outside.png")).unwrap();
    let ticket: equipe_core::protocol::Ticket = serde_json::from_value(serde_json::json!({ "id": 0, "title": "Home", "body": "", "status": "in_progress", "kind": "task", "depends_on": [], "owner": "designer", "created_by": "pm" })).unwrap();
    let journal = equipe_core::journal::Journal::for_squad(&home, "acme").unwrap();
    let id = journal.create_ticket(&ticket).unwrap();
    journal.set_ticket_work(id, &equipe_core::journal::TicketWork { worktree: Some(worktree.clone()), ..Default::default() }).unwrap();
    drop(journal);
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;

    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut ask = async |n: u64, method: &str, params: serde_json::Value| -> Message {
        writer.write_all(Message::request(n, method, params).to_line().as_bytes()).await.unwrap();
        loop {
            let message = Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if message.id == Some(n) {
                return message;
            }
        }
    };
    let watch = |squad: &str, ticket: u32| serde_json::to_value(StudioAsk { squad: squad.into(), ticket }).unwrap();
    assert!(ask(1, rpc::DESIGN_STUDIO, watch("acme", id)).await.error.is_some(), "not before hello");
    assert!(ask(2, rpc::HELLO, serde_json::json!({ "version": "test", "squad": "acme" })).await.result.is_some());
    let studio = ask(3, rpc::DESIGN_STUDIO, watch("acme", id)).await.result_as::<Studio>().unwrap();
    assert_eq!(studio.checks.len(), 1);
    let picture = studio.checks[0].pictures[0].path.clone();
    assert_eq!(studio.checks[0].pictures[0].width, Some(1280));
    assert!(ask(4, rpc::DESIGN_STUDIO, watch("zeta", id)).await.error.is_some(), "only the squad it follows");
    assert!(ask(5, rpc::DESIGN_STUDIO, watch("acme", id + 40)).await.error.is_some(), "a ticket the board doesn't have");
    // Its pictures are given; the worktree's others are not.
    let read = |path: &str| serde_json::to_value(ReadImage { squad: "acme".into(), path: path.into(), max: None }).unwrap();
    assert_eq!(ask(6, rpc::READ_IMAGE, read(&picture)).await.result_as::<ImageRead>().unwrap().width, Some(5));
    assert!(ask(7, rpc::READ_IMAGE, read(&worktree.join("outside.png").to_string_lossy())).await.error.is_some());
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn the_socket_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let home = scratch("home");
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_screen_reads_and_sets_the_persons_telemetry_answer() {
    use equipe_core::protocol::rpc::{self, Message};
    use equipe_core::protocol::telemetry::{Consent, TelemetryStatus};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let (home, _project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut ask = async |id: u64, method: &str, params: serde_json::Value| -> Message {
        writer.write_all(Message::request(id, method, params).to_line().as_bytes()).await.unwrap();
        loop {
            let message = Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if message.id == Some(id) {
                return message;
            }
        }
    };
    let first = ask(1, rpc::TELEMETRY, serde_json::Value::Null).await.result_as::<TelemetryStatus>().unwrap();
    assert_eq!((first.consent, first.sending), (Consent::Unset, false), "never asked: nothing goes out");
    let on = ask(2, rpc::TELEMETRY_SET, serde_json::json!({ "on": true })).await.result_as::<TelemetryStatus>().unwrap();
    assert_eq!(on.consent, Consent::On);
    let off = ask(3, rpc::TELEMETRY_SET, serde_json::json!({ "on": false })).await.result_as::<TelemetryStatus>().unwrap();
    assert_eq!((off.consent, off.sending), (Consent::Off, false));
    assert_eq!(equipe_core::telemetry::status(&home).consent, Consent::Off, "kept where the daemon reads it");
    assert!(ask(4, rpc::TELEMETRY_SET, serde_json::json!({})).await.error.is_some());
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn the_daemon_says_who_is_mid_turn() {
    let (home, project) = squad();
    let claude = fake_claude(&slow_answer("1"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    assert!(gateway::busy(&socket).await.unwrap().unwrap().idle(), "nobody yet");

    let (mut screen, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    screen.send(Command::Start { session: 4, spec: spec(&project) });
    until(&mut screen, |e| matches!(e, Event::SessionStarted { .. })).await;
    screen.send(Command::Submit { session: 4, text: "a long job".into(), about: None });
    until(&mut screen, |e| matches!(e, Event::UserMessage { .. })).await;
    let busy = gateway::busy(&socket).await.unwrap().unwrap();
    assert_eq!(busy.working, ["acme/designer"]);
    assert!(!busy.idle());

    until(&mut screen, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(gateway::busy(&socket).await.unwrap().unwrap().idle(), "between turns: safe to restart");
    gateway::shutdown(&socket).await.unwrap();
    assert_eq!(gateway::busy(&socket).await.unwrap(), None, "no daemon, no answer");
}

#[tokio::test]
async fn a_phone_screens_words_reach_the_member_as_read_on_a_phone_and_it_takes_back_a_change() {
    let (home, project) = squad();
    let prompts = scratch("prompts");
    // The person's message comes in on stdin, its first line.
    let claude = fake_claude(&format!("IFS= read -r line\nprintf '%s' \"$line\" > '{}/turn-'$(ls '{}' | wc -l | tr -d ' ')\n{}", prompts.display(), prompts.display(), slow_answer("0")));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let (mut phone, _) = Client::connect_phone(&socket, "test", "acme").await.unwrap();
    let (mut mac, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    mac.send(Command::Start { session: 4, spec: spec(&project) });
    until(&mut mac, |e| matches!(e, Event::SessionStarted { .. })).await;
    // The turn that brought `said`, as the engine read it.
    let turn = |said: &str| {
        let read: Vec<String> = std::fs::read_dir(&prompts).unwrap().flatten().map(|f| std::fs::read_to_string(f.path()).unwrap()).collect();
        read.into_iter().find(|t| t.contains(said)).unwrap_or_else(|| panic!("no turn with {said}"))
    };

    // From the phone: the member reads it as sent from a phone; the screens, only the words.
    phone.send(Command::Submit { session: 4, text: "how is it going?".into(), about: None });
    let seen = until(&mut phone, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(seen.iter().any(|e| matches!(e, Event::UserMessage { text, .. } if text == "how is it going?")), "{seen:#?}");
    assert!(turn("how is it going?").contains(equipe_core::roles::PHONE_MARK), "{}", turn("how is it going?"));
    // From the Mac: no mark.
    mac.send(Command::Submit { session: 4, text: "and now?".into(), about: None });
    until(&mut mac, |e| matches!(e, Event::UserMessage { text, .. } if text == "and now?")).await;
    until(&mut mac, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(!turn("and now?").contains(equipe_core::roles::PHONE_MARK), "{}", turn("and now?"));

    // A member's change to the squad's folder, taken back from the phone.
    let folder = equipe_core::squad_home::path(&home, "acme");
    // The desk turns' own saves, made off the loop, done first.
    let settled = folder.clone();
    tokio::task::spawn_blocking(move || equipe_core::squad_home::saves_done(&settled)).await.unwrap();
    std::fs::write(folder.join("notes/e2e.md"), "x\n").unwrap();
    let change = equipe_core::squad_home::save(&folder, "designer", "a note").unwrap().unwrap();
    phone.send(Command::UndoHomeChange { squad: "acme".into(), session: 4, change: change.id });
    // The desk turns' own changes are told once saved, off the loop: the notice looked for is the one taking it back.
    let seen = until(&mut phone, |e| matches!(e, Event::Notice { undo: Some(_), text, .. } if text.starts_with("Taken back"))).await;
    assert!(matches!(seen.last(), Some(Event::Notice { session: 4, text, .. }) if text == "Taken back: saved notes/e2e.md · you can take this back too"), "{seen:#?}");
    assert!(!folder.join("notes/e2e.md").exists());
}

#[tokio::test]
async fn the_daemon_says_how_it_runs_from_its_own_environment() {
    let (home, _project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    // Served in this process: what it says is this process's own.
    let runs = gateway::runs(&socket).await.expect("it answers `runs`");
    assert_eq!(runs.pid, std::process::id());
    assert_eq!(runs.ssh, equipe_core::engine_auth::ssh_bound(&|name| std::env::var(name).ok()), "bound to an SSH connection exactly when started from one");
    assert_eq!(runs.login_session, equipe_core::engine_auth::in_login_session());
    gateway::shutdown(&socket).await.unwrap();
    assert_eq!(gateway::runs(&socket).await, None, "no daemon, no answer");
}

#[tokio::test]
async fn a_client_reads_a_squads_turns_and_members_own_doing_without_opening_its_journal() {
    use equipe_core::protocol::rpc::{self, JournalAudit, JournalLandedAudit, JournalTurns, Message};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let (home, _project) = squad();
    let db = equipe_core::journal::squad_dir(&home, "acme").join("squad.db");
    drop(equipe_core::journal::Journal::for_squad(&home, "acme").unwrap());
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "INSERT INTO turns (member, role, ticket, began, ended, outcome, tokens, engine, model, input, output, cache_write, cache_write_long, cache_read)
               VALUES ('engineer', 'engineer', 3, 100, 160, 'done', 0, 'claude', 'opus', 10, 20, 30, 40, 50);
             INSERT INTO turns (member, role, ticket, began, ended, outcome, tokens) VALUES ('pm', 'pm', NULL, 200, 210, 'done', 0);
             INSERT INTO tickets (id, title, body, status, created_by, created_at, updated_at) VALUES (3, 'Checkout', '', 'done', 'pm', 0, 0);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ticket_events (ticket, seq, at, by, kind, text) VALUES (3, 1, 170, 'engineer', ?1, '')",
            [equipe_core::lead_time::SELF_LANDED],
        )
        .unwrap();
    }
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    // Raw JSON-RPC lines, as a client in any language sends them.
    let mut ask = async |id: u64, method: &str, params: serde_json::Value| -> Message {
        writer.write_all(Message::request(id, method, params).to_line().as_bytes()).await.unwrap();
        loop {
            let message = Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if message.id == Some(id) {
                return message;
            }
        }
    };
    let turns = ask(1, rpc::JOURNAL_TURNS, serde_json::json!({ "squad": "acme" })).await;
    let raw = turns.result.clone().unwrap();
    assert_eq!(
        raw,
        serde_json::json!({ "max_rowid": 2, "rows": [
            { "rowid": 1, "engine": "claude", "model": "opus", "ticket": 3, "began": 100, "ended": 160,
              "input": 10, "output": 20, "cache_write": 30, "cache_write_long": 40, "cache_read": 50 },
            { "rowid": 2, "engine": "", "model": "", "began": 200, "ended": 210,
              "input": 0, "output": 0, "cache_write": 0, "cache_write_long": 0, "cache_read": 0 }
        ] })
    );
    let page = ask(2, rpc::JOURNAL_TURNS, serde_json::json!({ "squad": "acme", "after_rowid": 1, "limit": 1 })).await.result_as::<JournalTurns>().unwrap();
    assert_eq!(page.rows.iter().map(|r| r.rowid).collect::<Vec<_>>(), [2]);
    let lookup = ask(3, rpc::JOURNAL_TURNS, serde_json::json!({ "squad": "acme", "ended_before": 200 })).await.result_as::<JournalTurns>().unwrap();
    assert_eq!((lookup.max_rowid_before, lookup.rows.len()), (Some(1), 0));

    let audit = ask(4, rpc::JOURNAL_AUDIT, serde_json::json!({ "squad": "acme" })).await.result_as::<JournalAudit>().unwrap();
    assert_eq!(audit, JournalAudit { stops: Vec::new(), landed: vec![JournalLandedAudit { ticket: 3, at: 170, by: "engineer".into(), title: "Checkout".into() }] });
    assert!(ask(5, rpc::JOURNAL_AUDIT, serde_json::json!({ "squad": "acme", "after_event_at": 170 })).await.result_as::<JournalAudit>().unwrap().landed.is_empty());

    // A squad that isn't there, or no squad named: a JSON-RPC error, and the daemon answers on.
    let missing = ask(6, rpc::JOURNAL_TURNS, serde_json::json!({ "squad": "ghost" })).await;
    let error = missing.error.expect("an error, not an answer");
    assert!(missing.result.is_none() && error.code == -32000 && error.message.contains("no squad named"), "{error:?}");
    assert_eq!(ask(7, rpc::JOURNAL_AUDIT, serde_json::json!({ "squad": "../acme" })).await.error.map(|e| e.code), Some(-32000));
    assert_eq!(ask(8, rpc::JOURNAL_AUDIT, serde_json::json!({})).await.error.map(|e| e.code), Some(-32602));
    assert!(!equipe_core::journal::squad_dir(&home, "ghost").exists(), "a read makes no squad");
    assert!(ask(9, rpc::VERSION, serde_json::Value::Null).await.result.is_some());
    gateway::shutdown(&socket).await.unwrap();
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

/// A stand-in for the daemon's phone link on `home`'s `remote.sock`: a code
/// for `pair`, the list for `devices`; every line it reads goes to the result.
fn fake_phone_link(home: &Path) -> tokio::sync::mpsc::UnboundedReceiver<String> {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::UnixListener::bind(equipe_core::pairing::socket_path(home)).unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let _ = tx.send(line.clone());
                    let answer = if line.contains("\"pair\"") {
                        let expires = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64 + 300_000;
                        format!("{{\"qr\":\"equipe://pair?s=secret\",\"expires\":{expires}}}\n")
                    } else if line.contains("\"devices\"") {
                        "{\"op\":\"devices\",\"devices\":[{\"id\":\"a1\",\"name\":\"iPhone\",\"platform\":\"ios\",\"added\":1}],\"relay\":\"https://r\",\"connected\":true}\n".to_owned()
                    } else {
                        continue;
                    };
                    let _ = writer.write_all(answer.as_bytes()).await;
                }
                let _ = tx.send("closed".into());
            });
        }
    });
    rx
}

#[tokio::test]
async fn a_screen_pairs_a_phone_with_the_daemons_machine_and_only_it_sees_the_code() {
    let (home, _project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let mut link = fake_phone_link(&home);
    let (mut asker, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    let (mut other, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    asker.send(Command::Devices);
    let seen = until(&mut asker, |e| matches!(e, Event::Devices { .. })).await;
    assert!(matches!(seen.last(), Some(Event::Devices { devices, connected: true, .. }) if devices[0].name == "iPhone"));
    asker.send(Command::PairStart);
    let seen = until(&mut asker, |e| matches!(e, Event::PairOffer { .. })).await;
    assert!(matches!(seen.last(), Some(Event::PairOffer { url, seconds }) if url == "equipe://pair?s=secret" && *seconds > 290));
    // The runtime never hears of it, and no other screen sees the code.
    tokio::time::sleep(Duration::from_millis(200)).await;
    while let Some(event) = other.try_event() {
        assert!(!matches!(event, Event::PairOffer { .. } | Event::Devices { .. }), "{event:?}");
    }
    assert_eq!(link.recv().await.unwrap(), r#"{"op":"devices"}"#);
    assert_eq!(link.recv().await.unwrap(), r#"{"op":"pair"}"#);
    // The screen leaving closes its line to the link, which closes its code.
    drop(asker);
    let closed = tokio::time::timeout(Duration::from_secs(5), link.recv()).await.unwrap().unwrap();
    assert_eq!(closed, "closed");
    gateway::shutdown(&socket).await.unwrap();
}

#[tokio::test]
async fn a_daemon_without_its_phone_link_says_so_in_the_screens_language() {
    let (home, _project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let (mut screen, _) = Client::connect_in(&socket, "test", "acme", Some(equipe_core::i18n::Lang::De)).await.unwrap();
    screen.send(Command::PairStart);
    let seen = until(&mut screen, |e| matches!(e, Event::PairEnded { .. })).await;
    assert!(
        matches!(seen.last(), Some(Event::PairEnded { why: equipe_core::protocol::PairEnd::Unavailable, message }) if message.contains("Daemon")),
        "{seen:#?}"
    );
    gateway::shutdown(&socket).await.unwrap();
}

/// docs/METRICS.md end to end: a screen connects the fake source, refreshes
/// and reads the numbers back; a member reads them with `metrics`; the key is
/// in none of it, nor in a file of equipe's home.
#[tokio::test]
async fn a_screen_connects_metrics_and_a_member_reads_them_without_the_key() {
    use equipe_core::metrics::{InMemory, Metrics};
    use equipe_core::protocol::metrics::{self as m, Connection, QueryResult, Sources, Summary};
    use equipe_core::protocol::rpc::Message;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    const KEY: &str = "fake-KEY-99887766";
    let (home, project) = squad();
    let claude = fake_claude(&slow_answer("0"));
    let mut metrics = Metrics::new(&home, Box::new(InMemory::default()));
    metrics.with_fake = true;
    let socket = gateway::socket_path(&home);
    let _daemon = tokio::spawn({
        let (socket, config) = (socket.clone(), config(&home, &claude));
        async move { gateway::serve_with(config, &socket, "test", std::sync::Arc::new(metrics)).await }
    });
    for _ in 0..100 {
        if gateway::is_running(&socket).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut said = String::new();
    let mut ask = async |id: u64, method: &str, params: serde_json::Value| -> Message {
        writer.write_all(Message::request(id, method, params).to_line().as_bytes()).await.unwrap();
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            said.push_str(&line);
            let message = Message::from_line(&line).unwrap();
            if message.id == Some(id) {
                return message;
            }
        }
    };
    let sources = ask(1, m::SOURCES, serde_json::json!({ "squad": "acme" })).await.result_as::<Sources>().unwrap();
    assert!(sources.connections.is_empty() && sources.kinds.iter().any(|k| k.kind == m::SourceKind::Fake));
    let params = serde_json::json!({ "squad": "acme", "project": "site", "kind": "fake", "settings": { "token": KEY, "seed": "5" } });
    let connection = ask(2, m::CONNECT, params).await.result_as::<Connection>().unwrap();
    assert_eq!(connection.keys, ["token"]);
    let refreshed = ask(3, m::REFRESH, serde_json::json!({ "squad": "acme" })).await.result_as::<Sources>().unwrap();
    assert!(refreshed.connections[0].last_ok.is_some(), "{refreshed:?}");
    let read = ask(4, m::QUERY, serde_json::json!({ "squad": "acme", "project": "site", "days": 7 })).await.result_as::<QueryResult>().unwrap();
    let visits = read.values.iter().find(|v| v.metric == "visits").unwrap();
    assert_eq!(visits.days_known, 7);
    assert!(visits.value.is_some_and(|v| v > 0.0));
    let card = ask(5, m::SUMMARY, serde_json::json!({ "squad": "acme" })).await.result_as::<Summary>().unwrap();
    assert_eq!(card.tiles.iter().map(|t| t.metric.as_str()).collect::<Vec<_>>(), ["visits", "stars"]);
    assert_eq!(ask(6, m::QUERY, serde_json::json!({ "squad": "acme", "days": 999 })).await.error.unwrap().code, -32602);
    assert!(!said.contains(KEY), "an answer over the socket holds the key");

    // A member reads them with its `metrics` tool.
    let (mut screen, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    screen.send(Command::Start { session: 41, spec: spec(&project) });
    until(&mut screen, |e| matches!(e, Event::SessionStarted { .. })).await;
    let call = ToolCall { run: None, squad: "acme".into(), member: "designer".into(), name: "metrics".into(), arguments: serde_json::json!({ "days": 7 }) };
    let result = gateway::call_tool(&socket, &call).await.unwrap();
    assert!(!result.is_error && result.text.contains("Visits `visits`"), "{result:?}");
    assert!(!result.text.contains(KEY));

    let mut files = vec![home.join("metrics")];
    while let Some(dir) = files.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            if entry.path().is_dir() {
                files.push(entry.path());
            } else {
                assert!(!std::fs::read_to_string(entry.path()).unwrap().contains(KEY), "{} holds the key", entry.path().display());
            }
        }
    }
    assert!(home.join("metrics/acme").join(&connection.id).read_dir().unwrap().count() == 1, "today's snapshot");
    gateway::shutdown(&socket).await.unwrap();
}

/// A daemon serving `home` that leaves by `leave`.
async fn daemon_leaving(home: &Path, claude: &Path, leave: gateway::Leave) -> (PathBuf, tokio::task::JoinHandle<std::io::Result<()>>) {
    let config = config(home, claude);
    let socket = gateway::socket_path(&config.home);
    let task = tokio::spawn({
        let socket = socket.clone();
        async move { gateway::serve_leaving(config, &socket, "test", leave).await }
    });
    for _ in 0..100 {
        if gateway::is_running(&socket).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (socket, task)
}

/// Whether `task` ends within `wait`.
async fn ends_within(task: &mut tokio::task::JoinHandle<std::io::Result<()>>, wait: Duration) -> bool {
    tokio::time::timeout(wait, task).await.is_ok_and(|done| done.unwrap().is_ok())
}

const QUICK_TRIAL: gateway::Leave = gateway::Leave { home_gone: true, idle: Some(Duration::from_millis(400)), every: Duration::from_millis(50), hung: None };

#[tokio::test]
async fn a_trial_daemon_leaves_once_no_screen_has_come_for_a_while() {
    let home = scratch("home");
    let claude = fake_claude(&slow_answer("0"));
    let (socket, mut trial) = daemon_leaving(&home, &claude, QUICK_TRIAL).await;
    // The person's own daemon, beside it, never does.
    let own_home = scratch("home");
    let (own_socket, mut own) = daemon_leaving(&own_home, &claude, gateway::Leave::NEVER).await;

    // A screen attached keeps it, however long it stays.
    let (screen, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    assert!(!ends_within(&mut trial, Duration::from_millis(900)).await, "a screen is attached");
    drop(screen);

    assert!(ends_within(&mut trial, Duration::from_secs(5)).await, "no screen for a while: it leaves");
    assert!(!socket.exists(), "and cleans up its socket");
    assert!(!ends_within(&mut own, Duration::from_millis(200)).await, "the person's daemon stays");
    assert!(gateway::is_running(&own_socket).await);
    gateway::shutdown(&own_socket).await.unwrap();
}

#[tokio::test]
async fn a_trial_daemon_waits_for_a_member_mid_turn() {
    let (home, project) = squad();
    let claude = fake_claude(&slow_answer("2"));
    let (socket, mut trial) = daemon_leaving(&home, &claude, QUICK_TRIAL).await;

    let (mut a, _) = Client::connect(&socket, "test", "acme").await.unwrap();
    a.send(Command::Start { session: 11, spec: spec(&project) });
    until(&mut a, |e| matches!(e, Event::SessionStarted { .. })).await;
    a.send(Command::Submit { session: 11, text: "keep going without me".into(), about: None });
    until(&mut a, |e| matches!(e, Event::UserMessage { .. })).await;
    drop(a);

    // No screen, but a member is at work: it stays until the turn is done.
    assert!(!ends_within(&mut trial, Duration::from_millis(1200)).await, "a member is mid-turn");
    assert!(ends_within(&mut trial, Duration::from_secs(10)).await, "the turn over and no screen: it leaves");
}

#[tokio::test]
async fn a_trial_daemon_whose_home_is_removed_leaves() {
    let home = scratch("home");
    let claude = fake_claude(&slow_answer("0"));
    let leave = gateway::Leave { idle: None, ..QUICK_TRIAL };
    let (_socket, mut trial) = daemon_leaving(&home, &claude, leave).await;
    assert!(!ends_within(&mut trial, Duration::from_millis(600)).await, "no idle rule: it stays while its home is there");
    std::fs::remove_dir_all(&home).unwrap();
    assert!(ends_within(&mut trial, Duration::from_secs(5)).await, "its home gone: it leaves");
}

/// A screen from before a member's ticket runs (no `runs` in its hello — the
/// terminal, the phone, an older app) sees the member's one run as its work,
/// and for several a line saying to update — never one run standing for the
/// others, never a run as a member. A screen that says `runs` sees them all.
#[tokio::test]
async fn a_screen_from_before_runs_never_sees_one_run_standing_for_several() {
    use equipe_core::protocol::rpc::{self, Hello, HelloParams, Message};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let (home, project) = squad();
    let claude = fake_claude(&slow_answer("30"));
    let (socket, _daemon) = daemon(&home, &claude).await;
    let (mut old, _) = Client::connect(&socket, "old", "acme").await.unwrap();
    old.send(Command::Start { session: 51, spec: SessionSpec { role: Some("pm".into()), ..spec(&project) } });
    until(&mut old, |e| matches!(e, Event::SessionStarted { session: 51, .. })).await;
    old.send(Command::Start { session: 52, spec: SessionSpec { role: Some("qa".into()), ..spec(&project) } });
    until(&mut old, |e| matches!(e, Event::SessionStarted { session: 52, .. })).await;
    let ticket = |title: &str| ToolCall { run: None, squad: "acme".into(), member: "pm".into(), name: "create_ticket".into(), arguments: serde_json::json!({ "title": title, "body": "-", "owner": "qa", "kind": "code" }) };

    // One run: it is qa's work, as this screen always knew it.
    assert!(!gateway::call_tool(&socket, &ticket("Hero")).await.unwrap().is_error);
    let seen = until(&mut old, |e| matches!(e, Event::WorkStarted { session: 52, ticket: 1, .. })).await;
    assert!(!seen.iter().any(|e| matches!(e, Event::RunOpened { .. } | Event::SessionStarted { .. })), "no run as a member: {seen:#?}");
    // Two: no work shown, and the member's conversation says to update.
    assert!(!gateway::call_tool(&socket, &ticket("Footer")).await.unwrap().is_error);
    let seen = until(&mut old, |e| matches!(e, Event::Notice { session: 52, text, .. } if text.contains("update equipe"))).await;
    assert!(seen.iter().any(|e| matches!(e, Event::WorkEnded { session: 52, ticket: 1, .. })), "{seen:#?}");
    assert!(!seen.iter().any(|e| matches!(e, Event::WorkStarted { ticket: 2, .. })), "never the second as its work: {seen:#?}");
    // Attaching now, the same.
    let (_again, hello) = Client::connect(&socket, "old", "acme").await.unwrap();
    let ids: Vec<u64> = hello.snapshot.sessions.iter().map(|s| s.session).collect();
    assert_eq!(ids, [51, 52]);
    let qa = &hello.snapshot.sessions[1];
    assert_eq!(qa.work, None);
    assert!(matches!(qa.recent.last(), Some(Entry::Note { text, .. }) if text.contains("2 tickets")), "{:?}", qa.recent);

    // A screen that knows runs lists both under qa.
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let hello = HelloParams { version: "app".into(), squad: "acme".into(), lang: None, browser_panel: false, phone: false, web_view: false, runs: true, remote: false };
    writer.write_all(Message::request(1, rpc::HELLO, hello).to_line().as_bytes()).await.unwrap();
    let mut lines = tokio::io::BufReader::new(reader).lines();
    let hello = loop {
        let message = Message::from_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if message.id == Some(1) {
            break message.result_as::<Hello>().unwrap();
        }
    };
    let mut runs: Vec<(u64, u32)> = hello.snapshot.sessions.iter().filter_map(|s| s.run.map(|r| (r.of, r.ticket))).collect();
    runs.sort();
    assert_eq!(runs, [(52, 1), (52, 2)]);
    gateway::shutdown(&socket).await.unwrap();
}
