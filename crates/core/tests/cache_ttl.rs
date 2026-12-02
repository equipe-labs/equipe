//! A conversation's prompt cache keeps one lifetime from its first turn on: the first turn ends before
//! its engine conversation has a name, and what it asked for is kept on that conversation all the same —
//! so the second turn asks for what the first wrote, whatever the member's other turns did. On equipe
//! credits (`EQUIPE_AI=credits`, this binary's alone), on an engine in memory.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use equipe_core::launcher::FakeLauncher;
use equipe_core::protocol::{Access, Command, Engine, Event, SessionSpec};
use equipe_core::runtime::{self, Config, Handle, Seams};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use equipe_providers::claude_code::Turn;
use equipe_providers::turn::{TurnResult, TurnUsage};
use tokio::sync::mpsc::UnboundedReceiver;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("equipe-cache-ttl-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn config(home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        // Never run: every Claude Code turn goes to the launcher.
        claude_binary: "/nonexistent/claude".into(),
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

/// A turn that answered, in conversation `session` if the engine named one, having written `write`
/// tokens to the cache, `long` of them for an hour.
fn answered(session: Option<&str>, write: u64, long: u64) -> Turn {
    let usage = TurnUsage { input_tokens: Some(10), output_tokens: Some(1), cache_write_tokens: Some(write), cache_write_long_tokens: Some(long), ..TurnUsage::default() };
    Turn { result: TurnResult { text: "ok".into(), status: "completed".into(), usage: Some(usage) }, session_id: session.map(str::to_owned) }
}

async fn say(handle: &Handle, events: &mut UnboundedReceiver<Event>, text: &str) {
    handle.send(Command::Submit { session: 1, text: text.into(), about: None });
    let wait = async {
        while let Some(event) = events.recv().await {
            if matches!(event, Event::TurnEnded { session: 1, .. }) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the turn ended");
}

fn ttl(turn: &equipe_core::launcher::SeenTurn) -> Option<&str> {
    turn.env.iter().find(|(k, _)| k == "CLAUDE_CODE_PROMPT_CACHE_TTL").map(|(_, v)| v.as_str())
}

#[tokio::test]
async fn a_conversations_second_turn_asks_for_the_cache_lifetime_its_first_turn_kept() {
    // SAFETY: set before the runtime starts, in a test binary of this one test.
    unsafe { std::env::set_var("EQUIPE_AI", "credits") };
    let home = scratch("home");
    squads::create_without_project(&home, "acme").unwrap();
    let fake = FakeLauncher::new();
    // A turn that names no conversation and wrote for 5 minutes: the member's next turn, right after, keeps 5 minutes.
    fake.answer(vec![], Ok(answered(None, 100, 0)));
    // The conversation's first turn: asks for 5 minutes — while the engine reports an hour's write, so the
    // member's last turn (the fallback for a conversation with nothing kept) would say an hour.
    fake.answer(vec![], Ok(answered(Some("sess-a"), 100, 100)));
    fake.answer(vec![], Ok(answered(Some("sess-a"), 0, 0)));
    let (handle, mut events) = runtime::start_with(config(&home), Seams { launcher: Arc::new(fake.clone()), ..Seams::default() });
    let spec = SessionSpec { engine: Some(Engine::Claude), model: None, access: Access::ReadOnly, cwd: home.clone(), role: Some("engineer".into()), squad: Some("acme".into()) };
    handle.send(Command::Start { session: 1, spec: SessionSpec { engine: None, ..spec } });
    for text in ["one", "two", "three"] {
        say(&handle, &mut events, text).await;
    }
    let turns = fake.turns();
    assert_eq!(turns.iter().map(|t| t.resume.as_deref()).collect::<Vec<_>>(), [None, None, Some("sess-a")]);
    assert_eq!(turns.iter().map(ttl).collect::<Vec<_>>(), [Some("1h"), Some("5m"), Some("5m")], "the second turn of sess-a reads what its first wrote");

    // Kept on the conversation as its first turn ended, though it had no name until after; and that turn is named too.
    handle.shutdown().await;
    let db = rusqlite::Connection::open(equipe_core::journal::squad_dir(&home, "acme").join("squad.db")).unwrap();
    let kept: (String, i64) = db.query_row("SELECT ttl, open FROM cache_ttl WHERE session = 'sess-a'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(kept, ("5m".to_owned(), 0));
    let named: Vec<Option<String>> = db.prepare("SELECT session FROM turns ORDER BY rowid").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(named, [None, Some("sess-a".to_owned()), Some("sess-a".to_owned())]);
}
