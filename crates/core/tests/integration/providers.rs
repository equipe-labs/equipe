//! Model providers the person connects from a screen — added, listed,
//! removed — and members set to one of their models, driven the way a
//! screen drives the runtime. Against a stand-in OpenAI-compatible server on
//! this machine and the stand-in `codex` (the providers' `tests/fake-codex`):
//! no provider is reached, and no key is real.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use equipe_core::protocol::{Access, Command, Engine, Event, ProviderKey, ProviderProblem, ProviderStatus, ProviderTest, SessionSpec, TurnOutcome, secrets::SecretValue};
use equipe_core::runtime::{self, Config, Handle};
use equipe_providers::CredentialStore;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedReceiver;

const KEY: &str = "sk-test-not-a-real-key-42";

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-pv-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The stand-in `codex`: what it is sent, and each run's command line.
fn fake_codex(env: &str) -> (PathBuf, PathBuf, PathBuf) {
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../providers/tests/fake-codex/codex").canonicalize().unwrap();
    let logs = scratch("log");
    let (log, args) = (logs.join("sent.jsonl"), logs.join("args.jsonl"));
    let bin = scratch("bin").join("codex");
    write_script(&bin, &format!("#!/bin/sh\nFAKE_CODEX_LOG='{}' FAKE_CODEX_ARGS='{}' {env} exec '{}' \"$@\"\n", log.display(), args.display(), fake.display()));
    (bin, log, args)
}

fn no_claude() -> PathBuf {
    let bin = scratch("bin").join("claude");
    write_script(&bin, "#!/bin/sh\necho '{\"loggedIn\":false}'\n");
    bin
}

fn config(codex: &Path, home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        claude_binary: no_claude().to_string_lossy().into_owned(),
        codex_binary: codex.to_string_lossy().into_owned(),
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

/// A stand-in OpenAI-compatible server answering `GET /models` with
/// `status` and `body`: its base URL, and the requests' heads.
async fn server(status: u16, body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let kept = kept.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16_384];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                kept.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let head = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
            });
        }
    });
    (base, seen)
}

const MODELS: &str = r#"{"object":"list","data":[{"id":"qwen/qwen3-coder"},{"id":"text-embedding-3-small"},{"id":"moonshotai/kimi-k2"}]}"#;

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

async fn providers(handle: &Handle, events: &mut UnboundedReceiver<Event>) -> Vec<ProviderStatus> {
    handle.send(Command::Providers);
    let seen = until(events, |e| matches!(e, Event::Providers { .. })).await;
    let Some(Event::Providers { providers, .. }) = seen.last() else { unreachable!() };
    providers.clone()
}

async fn tested(events: &mut UnboundedReceiver<Event>, id: &str) -> ProviderTest {
    let seen = until(events, |e| matches!(e, Event::ProviderTested { id: i, test } if i == id && *test != ProviderTest::Testing)).await;
    let Some(Event::ProviderTested { test, .. }) = seen.last() else { unreachable!() };
    test.clone()
}

/// What a screen sees, as text: the key is never in it.
fn shown(events: &[Event]) -> String {
    events.iter().map(|e| serde_json::to_string(e).unwrap()).collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn a_provider_added_from_a_screen_is_kept_listed_and_removed_and_its_key_never_comes_back() {
    let (codex, _, _) = fake_codex("");
    let home = scratch("home");
    let (base, seen) = server(200, MODELS).await;
    let (handle, mut events) = runtime::start(config(&codex, &home));
    assert!(providers(&handle, &mut events).await.is_empty());

    handle.send(Command::AddProvider { preset: "other".into(), base_url: Some(base.clone()), key: Some(SecretValue(KEY.into())) });
    let added = until(&mut events, |e| matches!(e, Event::Providers { providers, .. } if !providers.is_empty())).await;
    let Some(Event::Providers { providers: list, codex: true, .. }) = added.last() else { panic!("{added:#?}") };
    let id = list[0].id.clone();
    assert!(id.starts_with("other-127-0-0-1-"), "{id}");
    assert_eq!((list[0].key, list[0].removable, list[0].base_url.as_str()), (ProviderKey::Saved, true, base.as_str()));
    // Listed at once: its models a member can work with, by the ids a member is set to.
    assert_eq!(tested(&mut events, &id).await, ProviderTest::Ok { count: 2 });
    let after = until(&mut events, |e| matches!(e, Event::Providers { .. })).await;
    let Some(Event::Providers { providers: list, .. }) = after.last() else { unreachable!() };
    let models: Vec<&str> = list[0].models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(models, [format!("@{id}/qwen/qwen3-coder"), format!("@{id}/moonshotai/kimi-k2")]);
    let request = seen.lock().unwrap()[0].clone();
    assert!(request.starts_with("GET /v1/models ") && request.to_ascii_lowercase().contains(&format!("authorization: bearer {}", KEY.to_ascii_lowercase())), "{request}");
    // The key: in a file only the person can read, never in what screens are told.
    use std::os::unix::fs::PermissionsExt as _;
    let key_file = home.join("keys").join(&id);
    assert_eq!(std::fs::read_to_string(&key_file).unwrap(), KEY);
    assert_eq!(std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!std::fs::read_to_string(home.join("providers.json")).unwrap().contains(KEY));
    assert!(!shown(&added).contains(KEY) && !shown(&after).contains(KEY));

    handle.send(Command::RemoveProvider { id: id.clone() });
    let gone = until(&mut events, |e| matches!(e, Event::Providers { providers, .. } if providers.is_empty())).await;
    assert!(!shown(&gone).contains(KEY));
    assert!(!key_file.exists());
}

#[tokio::test]
async fn a_provider_that_refuses_the_key_or_isnt_there_says_so_in_plain_words() {
    let (codex, _, _) = fake_codex("");
    let home = scratch("home");
    let (refusing, _) = server(401, r#"{"error":{"message":"invalid api key"}}"#).await;
    let (handle, mut events) = runtime::start(config(&codex, &home));
    handle.send(Command::AddProvider { preset: "other".into(), base_url: Some(refusing.clone()), key: Some(SecretValue(KEY.into())) });
    let id = until(&mut events, |e| matches!(e, Event::Providers { providers, .. } if !providers.is_empty())).await;
    let Some(Event::Providers { providers, .. }) = id.last() else { unreachable!() };
    let id = providers[0].id.clone();
    let ProviderTest::Failed { why, problem } = tested(&mut events, &id).await else { panic!() };
    assert!(why.contains("didn't accept the key") && !why.contains(KEY), "{why}");
    // And as a problem, for each screen to say in its own language.
    assert_eq!(problem, Some(ProviderProblem::Unauthorized));
    // Nothing listening there: it can't be reached, and says where it looked.
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/v1", listener.local_addr().unwrap())
    };
    handle.send(Command::AddProvider { preset: "lmstudio".into(), base_url: Some(closed.clone()), key: None });
    let ProviderTest::Failed { why, problem } = tested(&mut events, "lmstudio").await else { panic!() };
    assert_eq!(problem, Some(ProviderProblem::Network));
    assert!(why.contains("Couldn't reach LM Studio") && why.contains(&closed), "{why}");
    // What can't be added says why, before anything is kept.
    handle.send(Command::AddProvider { preset: "groq".into(), base_url: None, key: None });
    let ProviderTest::Failed { why, problem } = tested(&mut events, "groq").await else { panic!() };
    assert_eq!(problem, Some(ProviderProblem::NoKey));
    assert!(why.contains("Groq needs an API key"), "{why}");
    assert!(!home.join("keys").join("groq").exists());
}

#[tokio::test]
async fn a_nebius_key_saved_before_is_the_nebius_entry() {
    let (codex, _, _) = fake_codex("");
    let home = scratch("home");
    equipe_core::nemotron::save_key(&home, "sk-nebius-from-before-1").unwrap();
    let (handle, mut events) = runtime::start(config(&codex, &home));
    handle.send(Command::Providers);
    let seen = until(&mut events, |e| matches!(e, Event::Providers { .. })).await;
    let Some(Event::Providers { providers, .. }) = seen.last() else { unreachable!() };
    let nebius = providers.iter().find(|p| p.id == "nebius").expect("its entry");
    assert_eq!((nebius.name.as_str(), nebius.key, nebius.base_url.as_str()), ("Nebius Token Factory", ProviderKey::Saved, equipe_core::nemotron::DEFAULT_BASE_URL));
    // Forgotten from the old card: off the list too.
    handle.send(Command::SetNebiusKey { key: None });
    until(&mut events, |e| matches!(e, Event::Providers { providers, .. } if providers.iter().all(|p| p.id != "nebius"))).await;
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path).unwrap_or_default().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[tokio::test]
async fn a_member_set_to_a_providers_model_runs_on_it_through_codexs_agent_with_its_key_by_the_environment_only() {
    let (codex, log, args) = fake_codex("FAKE_CODEX_SIGNED_OUT=1");
    let home = scratch("home");
    let (base, _) = server(200, MODELS).await;
    let id = equipe_core::model_providers::add(&home, "other", Some(&base), Some(KEY)).unwrap();
    let model = equipe_core::model_providers::model_ref(&id, "qwen/qwen3-coder");
    let (handle, mut events) = runtime::start(config(&codex, &home));
    let spec = SessionSpec { engine: None, model: Some(model.clone()), access: Access::ReadOnly, cwd: scratch("cwd"), role: None, squad: None };
    handle.send(Command::Start { session: 1, spec });
    let started = until(&mut events, |e| matches!(e, Event::SessionStarted { .. } | Event::Error { .. })).await;
    let Some(Event::SessionStarted { engine: Engine::Codex, model: Some(on), .. }) = started.last() else { panic!("{started:#?}") };
    assert_eq!(on, &model);
    // Said plainly: on what, and what it can't do there yet.
    let notices = until(&mut events, |e| matches!(e, Event::Notice { text, .. } if text.contains("subagents"))).await;
    let texts: Vec<&str> = notices.iter().filter_map(|e| if let Event::Notice { text, .. } = e { Some(text.as_str()) } else { None }).collect();
    assert!(texts.iter().any(|t| t.contains("qwen/qwen3-coder") && t.contains("127.0.0.1")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("no subagents or web search") && t.contains("can't look at images")), "{texts:?}");

    handle.send(Command::Submit { session: 1, text: "hello".into(), about: None });
    let ran = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(matches!(ran.last(), Some(Event::TurnEnded { outcome: TurnOutcome::Completed, .. })), "{ran:#?}");
    assert!(!ran.iter().any(|e| matches!(e, Event::PlanUsage { .. })), "billed per token: no plan");
    let run = lines(&args).into_iter().rfind(|r| r["args"][0] == "app-server").expect("an app-server ran the turn");
    let argv: Vec<String> = run["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_owned()).collect();
    let codex_id = equipe_core::model_providers::codex_id(&id);
    let var = format!("EQUIPE_{}_API_KEY", id.to_ascii_uppercase().replace('-', "_"));
    assert!(argv.iter().any(|a| a == &format!("model_provider=\"{codex_id}\"")), "{argv:?}");
    assert!(argv.iter().any(|a| a == &format!("model_providers.{codex_id}.env_key=\"{var}\"")), "{argv:?}");
    assert!(argv.iter().any(|a| a.starts_with(&format!("model_providers.{codex_id}.base_url=\"http://127.0.0.1:"))), "through equipe's relay: {argv:?}");
    assert!(argv.iter().any(|a| a == "features.multi_agent=false"), "plain: no subagents");
    assert!(run["keys"].as_array().unwrap().iter().any(|k| k == var.as_str()), "the key reaches it by its environment: {run}");
    assert!(!argv.iter().any(|a| a.contains(KEY)), "never by its command line");
    // The provider is asked for the model by its own id.
    let start = lines(&log).into_iter().rfind(|m| m["method"] == "thread/start" || m["method"] == "turn/start").unwrap();
    assert_eq!(start["params"]["model"], "qwen/qwen3-coder", "{start}");
}

/// A stand-in `claude` that is signed out, and records the environment and
/// command line each turn runs with (the keys it sees, never printed).
fn recording_claude(log: &Path) -> PathBuf {
    let bin = scratch("bin").join("claude");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "auth" ]; then echo '{{"loggedIn":false}}'; exit 0; fi
{{
  echo "ARGS $*"
  env | grep -E '^(ANTHROPIC_|CLAUDE_CODE_SUBAGENT_MODEL)' | sed 's/^/ENV /'
}} >> '{}'
cat <<DONE
{{"type":"system","subtype":"init","model":"m","session_id":"sess-1"}}
{{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{{"input_tokens":1,"output_tokens":1}}}}
DONE
"#,
        log.display()
    );
    write_script(&bin, &script);
    bin
}

#[tokio::test]
async fn an_anthropic_compatible_providers_member_runs_on_claude_code_with_its_endpoint_and_key_and_no_claude_sign_in() {
    let (codex, _, _) = fake_codex("FAKE_CODEX_SIGNED_OUT=1");
    let home = scratch("home");
    let log = scratch("claude-log").join("turns.log");
    let (base, seen) = server(200, r#"{"data":[{"id":"glm-4.6"},{"id":"glm-4.5-air"}],"has_more":false}"#).await;
    let root = base.trim_end_matches("/v1").to_owned();
    let id = equipe_core::model_providers::add(&home, "anthropic-other", Some(&root), Some(KEY)).unwrap();
    assert!(id.starts_with("anthropic-other-127-0-0-1-"), "{id}");
    let model = equipe_core::model_providers::model_ref(&id, "glm-4.6");
    let mut cfg = config(&codex, &home);
    cfg.claude_binary = recording_claude(&log).to_string_lossy().into_owned();
    let (handle, mut events) = runtime::start(cfg);

    // A screen sees it: Claude Code's engine, its models, a default, and the presets to offer.
    handle.send(Command::Providers);
    let tested = until(&mut events, |e| matches!(e, Event::ProviderTested { test: ProviderTest::Ok { .. }, .. })).await;
    let listed = until(&mut events, |e| matches!(e, Event::Providers { providers, .. } if providers.iter().any(|p| !p.models.is_empty()))).await;
    let Some(Event::Providers { providers: list, claude, presets, .. }) = listed.last() else { panic!("{listed:#?}") };
    assert!(*claude, "the stand-in claude is there");
    assert_eq!((list[0].engine, list[0].default_model.as_deref()), (Some(Engine::Claude), Some(format!("@{id}/glm-4.6").as_str())));
    assert!(presets.iter().any(|p| p.id == "anthropic" && p.engine == Some(Engine::Claude)) && presets.iter().any(|p| p.id == "openrouter" && p.engine == Some(Engine::Codex)));
    assert!(!shown(&tested).contains(KEY) && !shown(&listed).contains(KEY));
    let request = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(request.starts_with("get /v1/models?limit=1000 ") && request.contains(&format!("x-api-key: {}", KEY.to_ascii_lowercase())) && request.contains("anthropic-version: "), "{request}");

    let spec = SessionSpec { engine: None, model: Some(model.clone()), access: Access::ReadOnly, cwd: scratch("cwd"), role: None, squad: None };
    handle.send(Command::Start { session: 1, spec });
    let started = until(&mut events, |e| matches!(e, Event::SessionStarted { .. } | Event::Error { .. })).await;
    let Some(Event::SessionStarted { engine: Engine::Claude, .. }) = started.last() else { panic!("{started:#?}") };
    handle.send(Command::Submit { session: 1, text: "hello".into(), about: None });
    let ran = until(&mut events, |e| matches!(e, Event::TurnEnded { .. })).await;
    assert!(matches!(ran.last(), Some(Event::TurnEnded { outcome: TurnOutcome::Completed, .. })), "{ran:#?}");
    let recorded = std::fs::read_to_string(&log).unwrap();
    let args = recorded.lines().find(|l| l.starts_with("ARGS ")).unwrap();
    assert!(args.contains("--model glm-4.6") && !args.contains('@') && !args.contains(KEY), "by its own id, key never on the command line: {args}");
    for want in [
        format!("ENV ANTHROPIC_BASE_URL={root}"),
        format!("ENV ANTHROPIC_API_KEY={KEY}"),
        format!("ENV ANTHROPIC_AUTH_TOKEN={KEY}"),
        "ENV ANTHROPIC_DEFAULT_HAIKU_MODEL=glm-4.6".to_owned(),
        "ENV ANTHROPIC_SMALL_FAST_MODEL=glm-4.6".to_owned(),
    ] {
        assert!(recorded.lines().any(|l| l == want), "{want} in {}", recorded.replace(KEY, "[key]"));
    }
    assert!(!shown(&ran).contains(KEY));
}

#[tokio::test]
async fn a_member_set_to_a_provider_that_isnt_connected_says_how_to_connect_it() {
    let (codex, _, _) = fake_codex("FAKE_CODEX_SIGNED_OUT=1");
    let (handle, mut events) = runtime::start(config(&codex, &scratch("home")));
    let spec = SessionSpec { engine: None, model: Some("@groq/llama-3.3-70b-versatile".into()), access: Access::ReadOnly, cwd: scratch("cwd"), role: None, squad: None };
    handle.send(Command::Start { session: 1, spec });
    let failed = until(&mut events, |e| matches!(e, Event::SessionStarted { .. } | Event::Error { .. })).await;
    let Some(Event::Error { message, .. }) = failed.last() else { panic!("{failed:#?}") };
    assert!(message.contains("Groq isn't connected") && message.contains("Settings"), "{message}");
}

/// LIVE, by hand only: Nebius Token Factory's models listed the way a
/// screen's Test lists them, with the key in the file
/// `EQUIPE_LIVE_NEBIUS_KEY_FILE` names — saved on a home of its own, never
/// printed. `cargo test -p equipe-core --test integration -- providers::live_ --ignored`
#[tokio::test]
#[ignore = "reaches Nebius Token Factory with a real key"]
async fn live_nebius_lists_its_models_through_the_provider_list() {
    let Ok(file) = std::env::var("EQUIPE_LIVE_NEBIUS_KEY_FILE") else { return };
    let home = scratch("live");
    let text = std::fs::read_to_string(file).unwrap();
    // The file may keep it as `NEBIUS_API_KEY=…`; only the key is saved.
    let key = text
        .lines()
        .map(|l| l.trim().trim_start_matches("export ").trim_start_matches("NEBIUS_API_KEY=").trim_matches('"').to_owned())
        .find(|k| !k.is_empty() && !k.starts_with('#'))
        .unwrap_or_default();
    assert!(equipe_core::model_providers::add(&home, "nebius", None, Some(&key)).is_ok(), "the key file holds a key");
    let cfg = equipe_core::model_providers::config(&home, "nebius", |_| None).unwrap();
    let models = equipe_core::model_providers::list(&cfg, "nebius").await.map_err(|e| e.kind()).unwrap();
    println!("nebius: {} models, first: {:?}", models.len(), models.iter().take(3).collect::<Vec<_>>());
    assert!(!models.is_empty());
    let _ = std::fs::remove_dir_all(&home);
}
