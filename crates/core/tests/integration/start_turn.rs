//! What a turn starts with, pinned whole: the engine's command line, its MCP
//! servers, its settings and the environment equipe adds, for the turns that
//! matter most — a plain conversation, the PM and a member at their desks, a
//! member on a ticket in each mode, a reviewer, a member on Codex — and what
//! holds a turn back before any engine runs. `Runtime::start_turn_with` builds
//! all of it in one long function; these pins say what it does now, so a
//! change to its shape that changes none of its behaviour passes, and one that
//! changes behaviour shows exactly what.
//!
//! Each shape is kept in `tests/fixtures/start_turn/<name>.txt`, paths in it
//! written as `<home>`, `<site>`, `<tmp>` and the like. Charters are pinned
//! elsewhere (`members_without_phone.rs` and the roles' own tests): here a
//! charter is only `<charter>` and the sentence that says which language to
//! write in, and a prompt only the first line of each of its paragraphs.
//! `EQUIPE_BLESS_TURN_SHAPES=1` writes the files again — only for a
//! change a turn *should* see, said in review.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::time::Duration;

use equipe_core::protocol::rpc::{ToolCall, ToolResult};
use equipe_core::protocol::{Access, Command, Engine, Event, Mode, PlanUsage, PlanWindow, SessionSpec};
use equipe_core::runtime::{self, Config, Handle};
use equipe_core::squads;
use equipe_providers::CredentialStore;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A fresh directory, its own however many tests run at once.
fn scratch(name: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("equipe-turn-shape-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A turn that answers `ok` the way Claude Code streams it, as conversation `sess-1`.
const ANSWERS: &str = r#"cat <<EOF
{"type":"system","subtype":"init","model":"claude-test","session_id":"sess-1"}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}}
{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":3,"output_tokens":1}}
EOF"#;

/// A stand-in `claude`, signed in, that keeps each turn whole — its arguments,
/// its prompt (Claude Code's stream-json on stdin) and its environment — in a
/// folder of its own under the second path, numbered in the order turns began.
fn recording_claude() -> (PathBuf, PathBuf) {
    let bin = scratch("bin").join("claude");
    let calls = scratch("calls");
    let keep = r#"import json, os, sys
dir, kept, line = sys.argv[1], sys.argv[2], sys.stdin.readline()
env = dict(kv.split("=", 1) for kv in open(kept).read().split("\0") if "=" in kv)
os.remove(kept)
said = json.loads(line)["message"]["content"] if line.strip() else None
prompt = said if said is None or isinstance(said, str) else json.dumps(said, sort_keys=True)
n = 0
while True:
    try:
        os.mkdir(os.path.join(dir, "call-%03d" % n)); break
    except FileExistsError:
        n += 1
at = os.path.join(dir, "call-%03d" % n)
json.dump({"args": sys.argv[3:], "prompt": prompt, "env": env}, open(at + "/.turn", "w"))
os.rename(at + "/.turn", at + "/turn.json")"#;
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ]; then echo '{{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}}'; exit 0; fi\n\
env -0 > '{dir}/.env.$$'\npython3 -c '{keep}' '{dir}' '{dir}/.env.$$' \"$@\"\n{ANSWERS}\n",
        keep = keep.replace('\'', "'\\''"),
        dir = calls.display()
    );
    write_script(&bin, &script);
    (bin, calls)
}

/// One turn as the stand-in kept it.
#[derive(Debug, Clone)]
struct Turn {
    args: Vec<String>,
    prompt: Option<String>,
    env: BTreeMap<String, String>,
}

impl Turn {
    fn arg(&self, flag: &str) -> Option<&str> {
        self.args.iter().position(|a| a == flag).and_then(|i| self.args.get(i + 1)).map(String::as_str)
    }

    /// Every argument after `flag` up to the next flag: Claude Code's tool lists.
    fn list(&self, flag: &str) -> Vec<&str> {
        let Some(at) = self.args.iter().position(|a| a == flag) else { return Vec::new() };
        self.args[at + 1..].iter().take_while(|a| !a.starts_with("--")).map(String::as_str).collect()
    }
}

/// Every turn kept so far, oldest first.
fn turns(dir: &Path) -> Vec<Turn> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path().join("turn.json")).filter(|p| p.is_file()).collect();
    found.sort();
    found
        .iter()
        .map(|f| {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(f).unwrap()).unwrap();
            Turn {
                args: v["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_owned()).collect(),
                prompt: v["prompt"].as_str().map(str::to_owned),
                env: v["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned())).collect(),
            }
        })
        .collect()
}

/// The `n`th turn, waited for: a turn's process starts a moment after the event that asks for it.
async fn turn_no(dir: &Path, n: usize) -> Turn {
    for _ in 0..600 {
        if let Some(turn) = turns(dir).get(n) {
            return turn.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no turn {n}: {} kept", turns(dir).len());
}

fn config(claude: &Path, home: &Path) -> Config {
    Config {
        store: CredentialStore::new(home),
        home: home.to_owned(),
        client_version: "test".into(),
        claude_binary: claude.to_string_lossy().into_owned(),
        // No Codex CLI: the person's own must never run in a test.
        codex_binary: "/nonexistent/codex".into(),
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

/// A config whose members get equipe's tools (its MCP server, its guard, its permission prompts).
fn with_tools(claude: &Path, home: &Path) -> Config {
    Config { equipe_binary: Some("/opt/equipe".into()), ..config(claude, home) }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Process::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// A git project called `name`, one commit on `main`.
fn project(name: &str) -> PathBuf {
    let dir = scratch(name).join(name);
    std::fs::create_dir_all(&dir).unwrap();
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

fn plain(cwd: &Path) -> SessionSpec {
    SessionSpec { engine: None, model: None, access: Access::ReadOnly, cwd: cwd.to_owned(), role: None, squad: None }
}

/// A member of the squad `acme`, joining from `cwd`.
fn member(cwd: &Path, role: &str) -> SessionSpec {
    SessionSpec { role: Some(role.into()), squad: Some("acme".into()), ..plain(cwd) }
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

async fn add(handle: &Handle, events: &mut UnboundedReceiver<Event>, id: u64, spec: SessionSpec) {
    handle.send(Command::Start { session: id, spec });
    until(events, |e| matches!(e, Event::SessionStarted { session, .. } if *session == id)).await;
}

/// Say `text` to session `id` and wait for its turn to end.
async fn say(handle: &Handle, events: &mut UnboundedReceiver<Event>, id: u64, text: &str) {
    handle.send(Command::Submit { session: id, text: text.into(), about: None });
    until(events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == id)).await;
}

async fn tool(handle: &Handle, member: &str, name: &str, arguments: Value) -> ToolResult {
    handle.tool(ToolCall { run: None, squad: "acme".into(), member: member.into(), name: name.into(), arguments }).await
}

/// The PM puts T-1 on the board for `owner` (session 2); the first turn of its run, once ended.
async fn first_ticket_turn(handle: &Handle, events: &mut UnboundedReceiver<Event>, calls: &Path, owner: &str) -> Turn {
    let before = turns(calls).len();
    let made = tool(handle, "pm", "create_ticket", json!({ "title": "Hero", "body": "Make the hero section.", "owner": owner })).await;
    assert!(!made.is_error, "{made:?}");
    let seen = until(events, |e| matches!(e, Event::RunOpened { of: 2, .. })).await;
    let run = seen.iter().rev().find_map(|e| if let Event::RunOpened { session, of: 2, .. } = e { Some(*session) } else { None }).unwrap();
    until(events, |e| matches!(e, Event::TurnEnded { session, .. } if *session == run)).await;
    turn_no(calls, before).await
}

// ── the shape: what a turn is given, with this run's paths named ──

/// Paths of this test, each written as its name in a shape.
struct Names(Vec<(String, String)>);

impl Names {
    fn new(named: &[(&str, &Path)]) -> Self {
        let mut pairs = Vec::new();
        let mut put = |path: &Path, name: &str| {
            for form in [path.to_path_buf(), path.canonicalize().unwrap_or_else(|_| path.to_path_buf())] {
                let text = form.to_string_lossy().trim_end_matches('/').to_owned();
                if !text.is_empty() && !pairs.iter().any(|(p, _): &(String, String)| *p == text) {
                    pairs.push((text, format!("<{name}>")));
                }
            }
        };
        for (name, path) in named {
            put(path, name);
        }
        put(&std::env::temp_dir(), "tmp");
        // Where the host's own Claude Code setup is, whose personal CLAUDE.md a member never loads.
        let config = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()).map(std::path::PathBuf::from).or_else(|| ["HOME", "USERPROFILE"].iter().find_map(|k| std::env::var_os(k).filter(|h| !h.is_empty())).map(|h| Path::new(&h).join(".claude")));
        if let Some(config) = config {
            put(&config, "claude-config");
        }
        // The longest first: a project inside the temporary folder is the project's.
        pairs.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        Names(pairs)
    }

    /// `text` with this test's paths named and what differs from run to run made opaque.
    fn apply(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for (path, name) in &self.0 {
            out = out.replace(path, name);
        }
        opaque(&out)
    }
}

/// `text` with what changes from run to run written as what it is: a clock
/// time `<hh:mm>`, a long number (a run's session) `<n>`, and a hash (a
/// worktree's, a skills folder's, a rules version's) `<id>`.
fn opaque(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let digits = word.chars().filter(char::is_ascii_digit).count();
        let hex = word.strip_prefix('v').unwrap_or(word);
        let all_hex = hex.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
        if word.len() >= 10 && digits == word.len() {
            out.push_str("<n>");
        } else if hex.len() >= 7 && all_hex && (after_ticket(out) || (digits > 0 && digits < hex.len())) {
            // A ticket worktree's middle part is the time it was made, in hex:
            // from 2029 some of those are all digits, so it goes by where it is.
            out.push_str("<id>");
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    // Clock times: two digits, a colon, two digits, standing alone.
    let chars: Vec<char> = out.chars().collect();
    let mut timed = String::with_capacity(out.len());
    let mut i = 0;
    while i < chars.len() {
        let alone = |at: usize| chars.get(at).is_none_or(|c| !c.is_ascii_alphanumeric());
        if i + 5 <= chars.len()
            && chars[i].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
            && chars[i + 2] == ':'
            && chars[i + 3].is_ascii_digit()
            && chars[i + 4].is_ascii_digit()
            && (i == 0 || alone(i - 1))
            && alone(i + 5)
        {
            timed.push_str("<hh:mm>");
            i += 5;
        } else {
            timed.push(chars[i]);
            i += 1;
        }
    }
    timed
}

/// Whether `out` ends with a ticket worktree's first part, `t<digits>-`
/// (`t84-<time>-2`), standing alone.
fn after_ticket(out: &str) -> bool {
    let Some(rest) = out.strip_suffix('-') else { return false };
    let number = rest.trim_end_matches(|c: char| c.is_ascii_digit());
    number.len() < rest.len()
        && number.strip_suffix('t').is_some_and(|before| before.chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric()))
}

#[test]
fn a_ticket_worktrees_time_is_opaque_even_when_its_hex_is_all_digits() {
    // 2026's, and 2029-07-18's (`0x70000000`), which has no letter.
    assert_eq!(opaque("worktrees/t1-6a1b2c3d-1/x"), "worktrees/t1-<id>-1/x");
    assert_eq!(opaque("worktrees/t84-70000000-12/x"), "worktrees/t84-<id>-12/x");
    // Only there: a word that merely ends in `t<digits>` keeps its number.
    assert_eq!(opaque("at1-70000000"), "at1-70000000");
}

/// A prompt as the paragraphs it is made of, each by its first line (cut
/// short): the order of the blocks in front of the person's words, and which
/// they are, without pinning again the words members are told (their own
/// pinned-prompt tests do that).
fn paragraphs(prompt: &str, names: &Names) -> String {
    prompt
        .split("\n\n")
        .map(|p| {
            let first = p.lines().next().unwrap_or_default();
            let cut: String = first.chars().take(72).collect();
            let more = cut.len() < first.len() || p.lines().nth(1).is_some();
            format!("{}{}\n", names.apply(&cut), if more { " …" } else { "" })
        })
        .collect()
}

/// JSON with every object's keys sorted and its paths named, one value a line.
fn json_lines(value: &Value, names: &Names, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for k in keys {
                match &map[k.as_str()] {
                    v @ (Value::Object(_) | Value::Array(_)) => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        json_lines(v, names, indent + 1, out);
                    }
                    v => out.push_str(&format!("{pad}{k}: {}\n", names.apply(&v.to_string()))),
                }
            }
        }
        Value::Array(items) if items.is_empty() => out.push_str(&format!("{pad}[]\n")),
        Value::Array(items) => {
            for item in items {
                match item {
                    v @ (Value::Object(_) | Value::Array(_)) => {
                        out.push_str(&format!("{pad}-\n"));
                        json_lines(v, names, indent + 1, out);
                    }
                    v => out.push_str(&format!("{pad}- {}\n", names.apply(&v.to_string()))),
                }
            }
        }
        v => out.push_str(&format!("{pad}{}\n", names.apply(&v.to_string()))),
    }
}

/// The sentence of a charter that says which language to write for the person in.
fn language_line(charter: &str) -> String {
    let at = charter.find("The person writes in").or_else(|| charter.find("Write for the person in the language")).expect("a language line");
    let rest = &charter[at..];
    let end = rest.find(". ").map_or(rest.len(), |i| i + 1);
    rest[..end].split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Environment the turn's process has that this test's doesn't, or has otherwise:
/// what equipe adds for the turn, where this test's has none of equipe's own
/// kinds of keys ([`ran_apart`]).
fn added_env(turn: &Turn) -> BTreeMap<String, String> {
    let ours: BTreeMap<String, String> = std::env::vars().collect();
    turn.env
        .iter()
        // `PATH` gets the engine's tool folders, which differ by machine; the shell's own bookkeeping.
        .filter(|(k, _)| !matches!(k.as_str(), "PATH" | "PWD" | "OLDPWD" | "SHLVL" | "_" | "__CF_USER_TEXT_ENCODING"))
        .filter(|(k, v)| ours.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// A Claude Code turn written out to compare: each flag and its value in
/// order, JSON values key by key, the prompt, and the environment added.
fn shape(turn: &Turn, names: &Names) -> String {
    let mut out = String::from("## args\n");
    let mut args = turn.args.iter().peekable();
    while let Some(a) = args.next() {
        // Claude Code's tool lists take every argument up to the next flag.
        if matches!(a.as_str(), "--allowedTools" | "--disallowedTools") {
            out.push_str(&format!("{a}\n"));
            while let Some(rule) = args.next_if(|v| !v.starts_with("--")) {
                out.push_str(&format!("    - {}\n", names.apply(rule)));
            }
            continue;
        }
        let value = args.next_if(|v| !v.starts_with("--"));
        match (a.as_str(), value) {
            ("--append-system-prompt", Some(charter)) => {
                out.push_str(&format!("{a} <charter>\n    language: {}\n", language_line(charter)));
            }
            ("--settings" | "--mcp-config", Some(v)) => {
                out.push_str(&format!("{a}\n"));
                json_lines(&serde_json::from_str(v).unwrap(), names, 2, &mut out);
            }
            (_, Some(v)) => out.push_str(&format!("{a} {}\n", names.apply(v))),
            (_, None) => out.push_str(&format!("{a}\n")),
        }
    }
    out.push_str("## prompt\n");
    out.push_str(&paragraphs(turn.prompt.as_deref().unwrap_or("(none)"), names));
    out.push_str("## env\n");
    for (k, v) in added_env(turn) {
        out.push_str(&format!("{k}={}\n", names.apply(&v)));
    }
    out
}

/// Whether this test ran in a process of its own instead, one whose environment
/// has none of the keys of the kinds equipe sets for a turn. A shell that
/// already has one with the value equipe gives it (CI's `CARGO_INCREMENTAL=0`,
/// a member's `EQUIPE_MEMBER`, a Claude Code session's `CLAUDE_CODE_*`) would
/// pass it to the turn as its own, and the turn's environment can't tell the
/// two apart: [`added_env`] would leave out what equipe sets. Only where the
/// pins compare (macOS); the turn's own folders (`CARGO_TARGET_DIR`, `TMPDIR`)
/// are never a shell's, so they stay.
fn ran_apart() -> bool {
    const APART: &str = "EQUIPE_TURN_SHAPE_APART";
    let equipes = |k: &str| {
        k != "EQUIPE_BLESS_TURN_SHAPES"
            && (["EQUIPE_", "CLAUDE_CODE_", "CARGO_PROFILE_"].iter().any(|p| k.starts_with(p)) || k == "CARGO_INCREMENTAL")
    };
    let shells: Vec<String> = std::env::vars().map(|(k, _)| k).filter(|k| equipes(k)).collect();
    if !cfg!(target_os = "macos") || shells.is_empty() || std::env::var_os(APART).is_some() {
        return false;
    }
    let test = std::thread::current().name().expect("libtest names a test's thread after it").to_owned();
    let mut again = Process::new(std::env::current_exe().unwrap());
    again.args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"]).env(APART, "1");
    for k in &shells {
        again.env_remove(k);
    }
    let out = again.output().unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && said.contains("1 passed"), "`{test}` without {shells:?} in its environment:\n{said}");
    true
}

/// `now` is what `tests/fixtures/start_turn/<name>.txt` holds, or the file is written with
/// `EQUIPE_BLESS_TURN_SHAPES=1`. Pinned on macOS, where they were written: a
/// Linux machine starts some turns otherwise (no desktop, a hosted team's
/// sandbox), and the assertions beside each pin hold everywhere.
fn pinned(name: &str, now: &str) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/start_turn").join(format!("{name}.txt"));
    if std::env::var_os("EQUIPE_BLESS_TURN_SHAPES").is_some() {
        equipe_core::bless::here(env!("CARGO_MANIFEST_DIR"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, now).unwrap();
        return;
    }
    let was = std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("{} is pinned (EQUIPE_BLESS_TURN_SHAPES=1 writes it); now:\n{now}", path.display()));
    if was != now {
        let changed: Vec<String> = was
            .lines()
            .map(Some)
            .chain(std::iter::repeat(None))
            .zip(now.lines().map(Some).chain(std::iter::repeat(None)))
            .take_while(|(a, b)| a.is_some() || b.is_some())
            .enumerate()
            .filter(|(_, (a, b))| a != b)
            .take(12)
            .map(|(i, (a, b))| format!("line {}: was {:?}\n         now {:?}", i + 1, a.unwrap_or("(none)"), b.unwrap_or("(none)")))
            .collect();
        panic!("the turn `{name}` starts otherwise than it did (EQUIPE_BLESS_TURN_SHAPES=1 writes it, for a change it should see):\n{}\n\nnow:\n{now}", changed.join("\n"));
    }
}

// ── plain conversations (`equipe try`) ──

#[tokio::test]
async fn a_plain_conversations_first_turn_is_fresh_and_its_second_resumes_it_with_nothing_of_a_members() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let (home, cwd) = (scratch("home"), scratch("cwd"));
    let names = Names::new(&[("home", &home), ("cwd", &cwd)]);
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, plain(&cwd)).await;
    say(&handle, &mut events, 1, "what is here?").await;
    say(&handle, &mut events, 1, "and now?").await;

    let (first, second) = (turn_no(&calls, 0).await, turn_no(&calls, 1).await);
    assert_eq!(first.arg("--resume"), None, "the first turn opens a conversation");
    assert_eq!(second.arg("--resume"), Some("sess-1"), "the second goes on in the one the first opened");
    // No member: no charter, no board, no guard, no member's environment.
    for turn in [&first, &second] {
        assert_eq!(turn.arg("--append-system-prompt"), None);
        assert_eq!(turn.arg("--mcp-config"), None);
        assert!(!turn.env.contains_key("EQUIPE_MEMBER"), "{:?}", turn.env.keys());
    }
    pinned("plain.first", &shape(&first, &names));
    pinned("plain.second", &shape(&second, &names));
}

// ── at the desk ──

#[tokio::test]
async fn the_pms_desk_turn_without_equipes_binary_has_its_charter_and_memory_and_no_board() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let site = project("site");
    let home = squad_home(&[&site]);
    let names = Names::new(&[("home", &home), ("site", &site)]);
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    say(&handle, &mut events, 1, "plan the site").await;

    let turn = turn_no(&calls, 0).await;
    assert!(turn.arg("--append-system-prompt").is_some_and(|c| c.starts_with("You are pm, the product manager (PM)")));
    assert_eq!(turn.arg("--mcp-config"), None, "no binary, no board tools");
    pinned("pm_desk.bare", &shape(&turn, &names));
}

#[tokio::test]
async fn the_pms_desk_turns_tell_the_standing_rules_once_per_conversation_and_resume_it() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let site = project("site");
    let home = squad_home(&[&site]);
    let names = Names::new(&[("home", &home), ("site", &site)]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    say(&handle, &mut events, 1, "plan the site").await;
    say(&handle, &mut events, 1, "and the app?").await;

    let (first, second) = (turn_no(&calls, 0).await, turn_no(&calls, 1).await);
    let (p1, p2) = (first.prompt.clone().unwrap(), second.prompt.clone().unwrap());
    // Blocks in front of the person's words, the words last.
    assert!(p1.ends_with("plan the site") && p1.len() > "plan the site".len(), "{p1}");
    // Told once: the second turn of the same conversation hears only the person.
    assert!(p2.ends_with("and the app?"), "{p2}");
    assert!(p2.len() < p1.len(), "the rules aren't said again unchanged:\n{p2}");
    assert_eq!((first.arg("--resume"), second.arg("--resume")), (None, Some("sess-1")));
    // A member's process says whose it is: what only the person may do refuses it (`person_only`).
    assert_eq!(first.env.get("EQUIPE_MEMBER").map(String::as_str), Some("pm"));
    // And runs in UTC: this machine's time zone is where equipe runs, never the person's.
    assert_eq!(first.env.get("TZ").map(String::as_str), Some("UTC"));
    pinned("pm_desk.first", &shape(&first, &names));
    pinned("pm_desk.second", &shape(&second, &names));
}

#[tokio::test]
async fn a_members_desk_turn_reads_every_project_writes_only_the_squads_home_and_asks_the_person_for_more() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let (site, app) = (project("site"), project("app"));
    let home = squad_home(&[&site, &app]);
    let names = Names::new(&[("home", &home), ("site", &site), ("app", &app)]);
    let (handle, mut events) = runtime::start(with_tools(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "frontend")).await;
    say(&handle, &mut events, 1, "what's in app?").await;

    let turn = turn_no(&calls, 0).await;
    assert_eq!(turn.arg("--permission-prompt-tool"), Some("mcp__equipe__approve"), "anything more asks the person");
    assert_eq!(turn.env.get("EQUIPE_MEMBER").map(String::as_str), Some("frontend"));
    pinned("member_desk", &shape(&turn, &names));
}

#[tokio::test]
async fn a_charter_says_to_write_in_the_screens_language_until_the_person_has_written() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let site = project("site");
    let home = squad_home(&[&site]);
    let names = Names::new(&[("home", &home), ("site", &site)]);
    let (handle, mut events) = runtime::start(Config { lang: equipe_core::i18n::Lang::Ja, ..config(&claude, &home) });
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    // Too short to tell a language from: the screen's stands.
    say(&handle, &mut events, 1, "ok").await;

    let turn = turn_no(&calls, 0).await;
    let charter = turn.arg("--append-system-prompt").unwrap();
    assert!(language_line(charter).contains("in Japanese, the language of their screen"), "{}", language_line(charter));
    pinned("pm_desk.screen_language", &shape(&turn, &names));
}

// ── on a ticket ──

/// A squad on `site` with a PM (1) and a `role` (2), its mode `mode`.
async fn squad_in(mode: Mode, claude: &Path, role: &str) -> (Handle, UnboundedReceiver<Event>, Names) {
    let site = project("site");
    let home = squad_home(&[&site]);
    let names = Names::new(&[("home", &home), ("site", &site)]);
    let (handle, mut events) = runtime::start(with_tools(claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    add(&handle, &mut events, 2, member(&site, role)).await;
    if mode != Mode::default() {
        handle.send(Command::SetMode { squad: "acme".into(), member: None, mode: Some(mode) });
        until(&mut events, |e| matches!(e, Event::ModeChanged { member: None, .. })).await;
    }
    (handle, events, names)
}

#[tokio::test]
async fn in_auto_a_members_ticket_turn_is_fenced_in_its_worktree_with_its_own_build_and_temporary_folders() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let (handle, mut events, names) = squad_in(Mode::Auto, &claude, "frontend").await;
    let turn = first_ticket_turn(&handle, &mut events, &calls, "frontend").await;
    let settings: Value = serde_json::from_str(turn.arg("--settings").unwrap()).unwrap();
    assert_eq!(settings["sandbox"]["enabled"], true, "fenced in by the operating system");
    assert!(turn.env.contains_key("CARGO_TARGET_DIR") && turn.env.contains_key("TMPDIR"), "{:?}", added_env(&turn).keys());
    pinned("ticket.auto", &shape(&turn, &names));
}

#[tokio::test]
async fn read_only_a_members_ticket_turn_only_reads_and_asks_nothing() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let (handle, mut events, names) = squad_in(Mode::ReadOnly, &claude, "frontend").await;
    let turn = first_ticket_turn(&handle, &mut events, &calls, "frontend").await;
    assert_eq!(turn.arg("--permission-mode"), Some("dontAsk"));
    assert_eq!(turn.arg("--permission-prompt-tool"), None);
    pinned("ticket.read_only", &shape(&turn, &names));
}

#[tokio::test]
async fn in_ask_a_members_ticket_turn_asks_the_person_for_every_change() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let (handle, mut events, names) = squad_in(Mode::Ask, &claude, "frontend").await;
    let turn = first_ticket_turn(&handle, &mut events, &calls, "frontend").await;
    assert_eq!(turn.arg("--permission-mode"), Some("manual"));
    pinned("ticket.ask", &shape(&turn, &names));
}

#[tokio::test]
async fn in_full_a_members_ticket_turn_runs_unfenced_and_still_meets_the_blocklist() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let (handle, mut events, names) = squad_in(Mode::Full, &claude, "frontend").await;
    let turn = first_ticket_turn(&handle, &mut events, &calls, "frontend").await;
    let blocked = turn.list("--disallowedTools");
    assert!(blocked.contains(&"Bash(sudo:*)"), "the blocklist holds in every mode: {blocked:?}");
    pinned("ticket.full", &shape(&turn, &names));
}

#[tokio::test]
async fn a_reviewers_ticket_turn_may_fetch_the_products_pages_and_never_publish_push_or_read_secrets() {
    if ran_apart() {
        return;
    }
    let (claude, calls) = recording_claude();
    let (handle, mut events, names) = squad_in(Mode::Auto, &claude, "qa").await;
    let turn = first_ticket_turn(&handle, &mut events, &calls, "qa").await;
    let blocked = turn.list("--disallowedTools");
    assert!(blocked.iter().any(|r| r.contains("git push")), "a reviewer never pushes: {blocked:?}");
    pinned("ticket.reviewer", &shape(&turn, &names));
}

// ── on Codex ──

/// The stand-in `codex app-server` (the providers' `tests/fake-codex`), keeping what it is sent.
fn fake_codex() -> (PathBuf, PathBuf) {
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../providers/tests/fake-codex/codex").canonicalize().unwrap();
    let log = scratch("log").join("sent.jsonl");
    let bin = scratch("bin").join("codex");
    write_script(&bin, &format!("#!/bin/sh\nFAKE_CODEX_LOG='{}' exec '{}' \"$@\"\n", log.display(), fake.display()));
    (bin, log)
}

/// What the stand-in Codex was sent by `method`, in order.
fn sent(log: &Path, method: &str) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|m| m["method"] == method)
        .map(|m| m["params"].clone())
        .collect()
}

#[tokio::test]
async fn a_codex_members_desk_turn_gets_equipes_servers_only_and_its_charter_as_developer_instructions() {
    if ran_apart() {
        return;
    }
    let (codex, log) = fake_codex();
    let site = project("site");
    let home = squad_home(&[&site]);
    let names = Names::new(&[("home", &home), ("site", &site)]);
    // A `claude` that isn't signed in: only Codex is ready.
    let claude = scratch("bin").join("claude");
    write_script(&claude, "#!/bin/sh\necho '{\"loggedIn\":false}'\n");
    let config = Config { codex_binary: codex.to_string_lossy().into_owned(), ..with_tools(&claude, &home) };
    let (handle, mut events) = runtime::start(config);
    add(&handle, &mut events, 1, SessionSpec { engine: Some(Engine::Codex), ..member(&site, "backend") }).await;
    say(&handle, &mut events, 1, "what is here?").await;

    let mut thread = sent(&log, "thread/start").into_iter().next().expect("a thread");
    let charter = thread["developerInstructions"].as_str().unwrap().to_owned();
    assert!(charter.starts_with("You are backend"), "{charter}");
    thread["developerInstructions"] = json!(format!("<charter> language: {}", language_line(&charter)));
    let mut turn = sent(&log, "turn/start").into_iter().next().expect("a turn");
    let asked = turn["input"][0]["text"].as_str().unwrap().to_owned();
    assert!(asked.ends_with("what is here?"), "{asked}");
    turn["input"][0]["text"] = json!(paragraphs(&asked, &names));
    let mut out = String::from("## thread/start\n");
    json_lines(&thread, &names, 1, &mut out);
    out.push_str("## turn/start\n");
    json_lines(&turn, &names, 1, &mut out);
    pinned("codex_desk", &out);
}

// ── what holds a turn back ──

/// A plan's usage with both windows starting over well after the test ends.
fn usage(percent: u8) -> PlanUsage {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    PlanUsage {
        five_hour: Some(PlanWindow { used_percent: percent, resets_at: now + 3 * 3600 }),
        seven_day: Some(PlanWindow { used_percent: percent.min(50), resets_at: now + 4 * 24 * 3600 }),
    }
}

#[tokio::test]
async fn a_desk_turn_on_an_engine_out_of_its_limit_runs_nothing_and_goes_with_all_it_was_asked_once_there_is_room() {
    let (claude, calls) = recording_claude();
    let site = project("site");
    let home = squad_home(&[&site]);
    let (handle, mut events) = runtime::start(config(&claude, &home));
    add(&handle, &mut events, 1, member(&site, "pm")).await;
    handle.usage_read(Engine::Claude, usage(100));
    // Read before anything is said: the snapshot answers after the reading was taken in.
    let _ = handle.snapshot("acme").await;
    handle.send(Command::Submit { session: 1, text: "plan the site".into(), about: None });
    handle.send(Command::Submit { session: 1, text: "and the app".into(), about: None });
    let _ = handle.snapshot("acme").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(turns(&calls).is_empty(), "no engine runs while it is out of its limit");

    // Room again, and the minute's look at what waits: one turn, with everything it was asked, in order.
    handle.usage_read(Engine::Claude, usage(10));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    handle.turn_ends_due_at(now).await;
    let turn = turn_no(&calls, 0).await;
    let prompt = turn.prompt.unwrap();
    let (a, b) = (prompt.find("plan the site").expect(&prompt), prompt.find("and the app").expect(&prompt));
    assert!(a < b, "in the order said: {prompt}");
}
