//! One lead conversation per project (`docs/project-sessions.md`), driven the way a screen drives it: a team with
//! two projects, the lead talked to in each project's chat and in Home, a stand-in `claude` that writes down every
//! turn. With the switch on, everything a project's conversation is given — its system prompt, its message with
//! every block equipe puts in front of it, the folders it reads, the conversation it resumes, and what its tools
//! answer — is asserted to say nothing of the other project.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use equipe_core::journal::{self, Journal};
use equipe_core::protocol::rpc::{ToolCall, ToolResult};
use equipe_core::protocol::{Access, Command, Event, SessionSpec};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-ps-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn named(name: &str) -> PathBuf {
    let dir = scratch(name).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_script(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let draft = path.with_extension("draft");
    std::fs::write(&draft, script).unwrap();
    assert!(std::process::Command::new("cp").arg(&draft).arg(path).status().unwrap().success());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A stand-in `claude` that writes down each turn's arguments (its prompt as `-p`) and answers `ok` in a conversation
/// named for the call (`sess-<n>`), so a test sees which conversation each turn resumed.
fn recording_claude() -> (PathBuf, PathBuf) {
    let calls = scratch("calls");
    let bin = scratch("bin").join("claude");
    let record = "n=0\nwhile ! mkdir '{dir}/.n-'$n 2>/dev/null; do n=$((n+1)); done\n\
for a in \"$@\"; do printf '%s\\n<<arg>>\\n' \"$a\"; done > '{dir}/.call-'$$\n\
mv '{dir}/.call-'$$ '{dir}/call-'$(printf %03d $n)-$$\n"
        .replace("{dir}", &calls.display().to_string());
    let answer = r#"cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-$n"}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}}
{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#;
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\nif [ \"$2\" = --input-format ] && IFS= read -r line; then set -- -p \"$(printf '%s' \"$line\" | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"message\"][\"content\"], end=\"\")')\" \"$@\"; fi\n{record}{answer}\n"
    );
    write_script(&bin, &script);
    (bin, calls)
}

fn calls(dir: &Path) -> Vec<Vec<String>> {
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("call-")).map(|e| e.path()).collect();
    files.sort();
    files.iter().map(|f| std::fs::read_to_string(f).unwrap().split("\n<<arg>>\n").filter(|a| !a.is_empty()).map(str::to_owned).collect()).collect()
}

fn arg<'a>(call: &'a [String], flag: &str) -> Option<&'a str> {
    call.iter().position(|a| a == flag).and_then(|i| call.get(i + 1)).map(String::as_str)
}

fn args<'a>(call: &'a [String], flag: &str) -> Vec<&'a str> {
    call.iter().enumerate().filter(|(_, a)| *a == flag).filter_map(|(i, _)| call.get(i + 1)).map(String::as_str).collect()
}

/// Everything a turn shows its model: the system prompt, the message (every block in front of it included), the
/// folders it reads, the conversation it resumes, and the servers its tools come from.
fn what_the_model_sees(call: &[String]) -> String {
    let mut seen = vec![arg(call, "--append-system-prompt").unwrap_or_default(), arg(call, "-p").unwrap_or_default(), arg(call, "--resume").unwrap_or_default()];
    seen.extend(args(call, "--add-dir"));
    seen.extend(arg(call, "--mcp-config"));
    seen.join("\n")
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
    if tokio::time::timeout(Duration::from_secs(45), wait).await.is_err() {
        panic!("timed out; events so far: {seen:#?}");
    }
    seen
}

async fn tool(handle: &Handle, name: &str, arguments: serde_json::Value) -> ToolResult {
    handle.tool(ToolCall { run: None, squad: "acme".into(), member: "pm".into(), name: name.into(), arguments }).await
}

/// The lead's turn on `text`, said in `about`'s chat (`None`: Home), and the arguments it ran with.
async fn say(handle: &Handle, events: &mut UnboundedReceiver<Event>, recorded: &Path, about: Option<&str>, text: &str) -> Vec<String> {
    let before = calls(recorded).len();
    handle.send(Command::Submit { session: 1, text: text.into(), about: Some(about.map(str::to_owned)) });
    until(events, |e| matches!(e, Event::TurnEnded { session: 1, .. })).await;
    for _ in 0..200 {
        let all = calls(recorded);
        if all.len() > before {
            return all[before].clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no turn ran for {text}");
}

fn ticket_of(result: &ToolResult) -> u32 {
    let at = result.text.find("T-").unwrap_or_else(|| panic!("no ticket in {result:?}"));
    result.text[at + 2..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap()
}

#[tokio::test]
async fn each_projects_conversation_sees_its_own_project_only() {
    let bloom = named("bloom-market");
    let kick = named("kick-club");
    let home = scratch("home");
    squads::create(&home, "acme", &bloom).unwrap();
    squads::add_project(&home, "acme", &kick).unwrap();
    let (claude, recorded) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    handle.send(Command::Start {
        session: 1,
        spec: SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: bloom.clone(), role: Some("pm".into()), squad: Some("acme".into()) },
    });
    until(&mut events, |e| matches!(e, Event::SessionStarted { session: 1, .. })).await;

    // Before: one conversation for both projects. The kick-club turn goes on in the conversation the bloom-market
    // turn began — the model reads one project's talk while it answers in the other's chat.
    let first = say(&handle, &mut events, &recorded, Some("bloom-market"), "TULIPMSG-0 plant tulips on the banner").await;
    let shared = say(&handle, &mut events, &recorded, Some("kick-club"), "KICKMSG-0 the crest needs gold").await;
    assert_eq!(arg(&first, "--resume"), None);
    assert_eq!(arg(&shared, "--resume"), Some("sess-0"), "the shared conversation, as it was");

    // The board, the memory and a note held for one project, made from Home.
    let tulip = ticket_of(&tool(&handle, "create_ticket", serde_json::json!({ "title": "Tulip banner", "body": "-", "owner": "frontend", "project": "bloom-market", "proposal": true, "request": 0 })).await);
    let crest = tool(&handle, "create_ticket", serde_json::json!({ "title": "KICKSECRET crest redesign", "body": "-", "owner": "frontend", "project": "kick-club", "proposal": true, "request": 0 })).await;
    let crest = ticket_of(&crest);
    let fact = tool(&handle, "remember", serde_json::json!({ "name": "kick-club colours", "description": "the club's colours", "kind": "decision", "body": "KICKFACT red and black" })).await;
    assert!(!fact.is_error, "{fact:?}");
    let person = tool(&handle, "remember", serde_json::json!({ "name": "Writes in short messages", "description": "the person prefers short answers", "kind": "person", "body": "PERSONFACT short answers" })).await;
    assert!(!person.is_error, "{person:?}");

    // The switch, for this team.
    Journal::open(&journal::squad_dir(&home, "acme").join("squad.db")).unwrap().set_project_sessions(Some(true)).unwrap();
    let handed = tool(&handle, "hand_over", serde_json::json!({ "project": "kick-club", "note": "KICKNOTE add a fixtures page" })).await;
    assert!(!handed.is_error, "{handed:?}");

    let kick_words = ["kick-club", "KICKMSG", "KICKSECRET", "KICKFACT", "KICKNOTE", &*kick.to_string_lossy()];
    let bloom_words = ["bloom-market", "TULIPMSG", "Tulip banner", &*bloom.to_string_lossy()];
    let sees_none = |call: &[String], words: &[&str], ticket: u32, what: &str| {
        let seen = what_the_model_sees(call);
        for word in words {
            if let Some(at) = seen.find(word) {
                let from = seen[..at].char_indices().rev().nth(150).map_or(0, |(i, _)| i);
                let to = seen[at..].char_indices().nth(150).map_or(seen.len(), |(i, _)| at + i);
                panic!("{what} saw {word:?}: …{}…", &seen[from..to]);
            }
        }
        assert!(!equipe_core::requests::mentioned(&seen).contains(&ticket), "{what} saw T-{ticket}");
    };

    // After: bloom-market's own conversation, begun fresh (the shared one is retired), opened with its own earlier
    // lines and nothing of kick-club's.
    let a1 = say(&handle, &mut events, &recorded, Some("bloom-market"), "TULIPMSG-1 and a spring sale").await;
    assert_eq!(arg(&a1, "--resume"), None, "never the shared conversation");
    assert!(arg(&a1, "-p").unwrap().contains("TULIPMSG-0"), "seeded with its own earlier talk: {:?}", arg(&a1, "-p"));
    assert!(arg(&a1, "--append-system-prompt").unwrap().contains("PERSONFACT") || arg(&a1, "--append-system-prompt").unwrap().contains("short answers"), "facts about the person stay");
    sees_none(&a1, &kick_words, crest, "bloom-market's first turn");
    let mcp: serde_json::Value = serde_json::from_str(arg(&a1, "--mcp-config").unwrap()).unwrap();
    let server_args: Vec<&str> = mcp["mcpServers"]["equipe"]["args"].as_array().unwrap().iter().filter_map(|a| a.as_str()).collect();
    assert!(server_args.windows(2).any(|w| w == ["--project", "bloom-market"]), "its tools are pinned to it: {server_args:?}");

    // Its tools answer for bloom-market only, whatever is asked.
    let board = tool(&handle, "board", serde_json::json!({})).await;
    assert!(board.text.contains("Tulip banner") && !board.text.contains("KICKSECRET"), "{board:?}");
    let pinned = tool(&handle, "board", serde_json::json!({ "__equipe_project": "bloom-market" })).await;
    assert!(!pinned.text.contains("KICKSECRET"), "{pinned:?}");
    let other = tool(&handle, "comment", serde_json::json!({ "id": crest, "text": "hello" })).await;
    assert!(other.is_error && other.text.contains("not this project's"), "{other:?}");
    let elsewhere = tool(&handle, "create_ticket", serde_json::json!({ "title": "Gold crest", "body": "-", "owner": "frontend", "project": "kick-club", "proposal": true, "request": 0 })).await;
    assert!(elsewhere.is_error && elsewhere.text.contains("hand_over"), "{elsewhere:?}");
    let here = tool(&handle, "create_ticket", serde_json::json!({ "title": "Sale banner", "body": "-", "owner": "frontend", "kind": "code", "proposal": true, "request": 0 })).await;
    assert!(!here.is_error, "a code ticket with no project is made in this one: {here:?}");
    let pass = tool(&handle, "hand_over", serde_json::json!({ "project": "kick-club", "note": "KICKNOTE2 a matchday banner too" })).await;
    assert!(!pass.is_error, "{pass:?}");

    let a2 = say(&handle, &mut events, &recorded, Some("bloom-market"), "TULIPMSG-2 how is it going").await;
    assert_eq!(arg(&a2, "--resume"), Some("sess-2"), "its own conversation goes on");
    sees_none(&a2, &kick_words, crest, "bloom-market's second turn");

    // kick-club's own conversation: fresh, with its own earlier talk and the notes handed to it, nothing of bloom-market.
    let b1 = say(&handle, &mut events, &recorded, Some("kick-club"), "KICKMSG-1 and the fixtures").await;
    assert_eq!(arg(&b1, "--resume"), None, "not bloom-market's conversation, not the shared one");
    let b1_prompt = arg(&b1, "-p").unwrap();
    assert!(b1_prompt.contains("KICKMSG-0") && b1_prompt.contains("KICKNOTE add a fixtures page") && b1_prompt.contains("KICKNOTE2"), "{b1_prompt}");
    sees_none(&b1, &bloom_words, tulip, "kick-club's first turn");

    // Back in bloom-market: its own conversation again.
    let a3 = say(&handle, &mut events, &recorded, Some("bloom-market"), "TULIPMSG-3 one more thing").await;
    assert_eq!(arg(&a3, "--resume"), Some("sess-3"));
    sees_none(&a3, &kick_words, crest, "bloom-market's third turn");

    // Home: a conversation of its own, never a project's, with the overview of both.
    let h = say(&handle, &mut events, &recorded, None, "how is everything").await;
    assert!(!matches!(arg(&h, "--resume"), Some("sess-0" | "sess-2" | "sess-3" | "sess-4" | "sess-5")), "{:?}", arg(&h, "--resume"));
    let home_prompt = arg(&h, "-p").unwrap();
    assert!(home_prompt.contains("bloom-market") && home_prompt.contains("kick-club"), "Home sees every project through its overview: {home_prompt}");
    assert!(!home_prompt.contains("TULIPMSG-1") && !home_prompt.contains("KICKMSG-1"), "not their talk: {home_prompt}");
    handle.shutdown().await;
}

#[tokio::test]
async fn with_the_switch_off_nothing_changes() {
    let site = named("site-a");
    let app = named("app-b");
    let home = scratch("home");
    squads::create(&home, "acme", &site).unwrap();
    squads::add_project(&home, "acme", &app).unwrap();
    let (claude, recorded) = recording_claude();
    let (handle, mut events) = runtime::start(config(&claude, &home));
    handle.send(Command::Start {
        session: 1,
        spec: SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: site.clone(), role: Some("pm".into()), squad: Some("acme".into()) },
    });
    until(&mut events, |e| matches!(e, Event::SessionStarted { session: 1, .. })).await;
    Journal::open(&journal::squad_dir(&home, "acme").join("squad.db")).unwrap().set_project_sessions(Some(false)).unwrap();
    say(&handle, &mut events, &recorded, Some("site-a"), "one").await;
    let second = say(&handle, &mut events, &recorded, Some("app-b"), "two").await;
    assert_eq!(arg(&second, "--resume"), Some("sess-0"), "one conversation, as before");
    let mcp: serde_json::Value = serde_json::from_str(arg(&second, "--mcp-config").unwrap()).unwrap();
    assert!(!mcp["mcpServers"]["equipe"]["args"].as_array().unwrap().iter().any(|a| a == "--project"));
    handle.shutdown().await;
}
