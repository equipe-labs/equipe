//! The lane's loop: one conversation with the model over the Messages API,
//! through the same gateway hosted Claude Code uses (`ANTHROPIC_BASE_URL` and
//! the team's key), so every call is billed per request and kept in the ledger
//! with who it was for (`x-equipe-*` headers, as `cost_levers` sends them).
//!
//! The model asks for tools; code runs them ([`super::tools`]) and answers.
//! The turn ends when the change is deployed and said, when the builder asks
//! the person something, when it hands the request over, or when a guard
//! stops it: the same call made [`GUARD_NOTE`] times gets a note to change
//! course, [`GUARD_STOP`] times ends the turn as a hand-off; so does running
//! out of calls ([`Settings::max_calls`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::tools::{Checked, Done, Tools};
use super::{Prices, SONNET_5_5, Tokens, project, prompt};

/// Where the model is reached, and as whom.
#[derive(Clone)]
pub struct Gateway {
    pub base_url: String,
    pub key: String,
    /// Sent with every call: who it is for (`x-equipe-*`), never a prompt or a path.
    pub headers: Vec<(String, String)>,
}

impl std::fmt::Debug for Gateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gateway").field("base_url", &self.base_url).field("headers", &self.headers).finish_non_exhaustive()
    }
}

impl Gateway {
    /// [`Gateway::from_env`], else the settings a hosted team's machine keeps
    /// for its daemon (`~/.equipe-ai.env`, written by the platform), read for
    /// this process only: a command run by hand on the machine reaches the
    /// model the way the team's daemon does.
    pub fn from_env_or_machine(home_dir: Option<&std::path::Path>) -> Option<Gateway> {
        if let Some(g) = Gateway::from_env() {
            return Some(g);
        }
        let text = std::fs::read_to_string(home_dir?.join(".equipe-ai.env")).ok()?;
        let get = |k: &str| text.lines().find_map(|l| l.trim().strip_prefix(&format!("{k}="))).map(|v| v.trim().trim_matches('"').to_owned()).filter(|v| !v.is_empty());
        let key = get("ANTHROPIC_API_KEY").or_else(|| get("ANTHROPIC_AUTH_TOKEN"))?;
        let base_url = get("ANTHROPIC_BASE_URL").unwrap_or_else(|| "https://api.anthropic.com".into());
        Some(Gateway { base_url: base_url.trim_end_matches('/').to_owned(), key, headers: Vec::new() })
    }

    /// Who a call is for, as the gateway keeps it in the ledger (`x-equipe-*`,
    /// short plain values only): the lane's builder, its kind of turn, the
    /// conversation, the cache lifetime of its prefix, the project and the engine.
    pub fn tagged(mut self, project: &str, conv: &str) -> Gateway {
        self.headers = vec![
            ("x-equipe-member".into(), "builder".into()),
            ("x-equipe-role".into(), "engineer".into()),
            ("x-equipe-turn".into(), "quick_edit".into()),
            ("x-equipe-conv".into(), conv_tag(conv)),
            ("x-equipe-ttl".into(), prompt::PREFIX_TTL.into()),
            ("x-equipe-engine".into(), env!("CARGO_PKG_VERSION").into()),
        ];
        self.headers.extend(app_tag(project));
        self
    }

    /// The router's call (`super::route::classify`), kept in the ledger beside
    /// the lane's own (the same builder and role) as its own kind of turn, for
    /// work the person asked for; the project when one is known.
    pub fn for_router(mut self, project: Option<&str>, conv: &str) -> Gateway {
        self.headers = vec![
            ("x-equipe-member".into(), "builder".into()),
            ("x-equipe-role".into(), "engineer".into()),
            ("x-equipe-turn".into(), super::route::ROUTER_TURN.into()),
            ("x-equipe-work".into(), crate::work_kind::WorkKind::Asked.code().into()),
            ("x-equipe-conv".into(), conv_tag(conv)),
            ("x-equipe-engine".into(), env!("CARGO_PKG_VERSION").into()),
        ];
        self.headers.extend(project.and_then(app_tag));
        self
    }

    /// The machine's gateway as hosted Claude Code reaches it: `ANTHROPIC_BASE_URL`
    /// and `ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN`). `None` without a key.
    pub fn from_env() -> Option<Gateway> {
        let key = std::env::var("ANTHROPIC_API_KEY").ok().filter(|k| !k.trim().is_empty()).or_else(|| std::env::var("ANTHROPIC_AUTH_TOKEN").ok().filter(|k| !k.trim().is_empty()))?;
        let base_url = std::env::var("ANTHROPIC_BASE_URL").ok().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| "https://api.anthropic.com".into());
        Some(Gateway { base_url: base_url.trim_end_matches('/').to_owned(), key: key.trim().to_owned(), headers: Vec::new() })
    }
}

/// A conversation's tag: its first eight hex digits.
fn conv_tag(conv: &str) -> String {
    conv.chars().filter(char::is_ascii_hexdigit).take(8).collect()
}

/// The project as the ledger keeps it: lower case, letters, digits and dashes, at most 30.
fn app_tag(project: &str) -> Option<(String, String)> {
    let app: String = project.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>().trim_matches('-').chars().take(30).collect();
    let app = app.trim_end_matches('-');
    (!app.is_empty()).then(|| ("x-equipe-app".into(), app.to_owned()))
}

/// How the loop runs.
#[derive(Debug, Clone)]
pub struct Settings {
    pub model: String,
    pub effort: String,
    pub max_calls: usize,
    pub max_tokens: u32,
    pub prices: Prices,
}

impl Default for Settings {
    fn default() -> Self {
        let effort = std::env::var(super::EFFORT_ENV).ok().filter(|e| matches!(e.as_str(), "low" | "medium" | "high")).unwrap_or_else(|| super::DEFAULT_EFFORT.into());
        Settings { model: super::MODEL.into(), effort, max_calls: 24, max_tokens: 8_000, prices: SONNET_5_5 }
    }
}

/// The same call this many times: a note to change course.
pub const GUARD_NOTE: u32 = 3;
/// This many: the turn ends, handed over.
pub const GUARD_STOP: u32 = 6;

/// How the request ended.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ending {
    /// Live, and what the builder said to the person.
    Deployed { reply: String, summary: String, commit: String, files: Vec<String> },
    /// Answered with nothing to change (it was so already, or a question about the page).
    Replied { reply: String },
    /// A question for the person.
    Asked { question: String, options: Vec<String> },
    /// To the fuller path.
    HandedOff { note: String, reason: String },
    /// The model couldn't be reached, or refused.
    Failed { why: String },
}

/// One model call, as measured.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CallStat {
    pub tokens: Tokens,
    pub secs: f64,
}

/// A request's run, start to end.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub ending: Ending,
    pub calls: Vec<CallStat>,
    pub tokens: Tokens,
    pub cost: f64,
    pub wall_secs: f64,
    pub checks: Vec<Checked>,
    /// The files the project layer showed.
    pub picked: Vec<String>,
    /// Estimated tokens of the fixed prefix, the project's stable part and this request's files.
    pub sizes: Sizes,
    pub picture: Option<PathBuf>,
    /// The tool calls, by name, in order.
    pub tools: Vec<String>,
    /// What the guard did: `note:<tool>` or `stop:<tool>`.
    pub guarded: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Sizes {
    pub fixed_prefix: u64,
    pub project: u64,
    pub request_files: u64,
}

/// What a screen shows while the lane works.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Tool { name: String, target: Option<String> },
    ToolDone { name: String, target: Option<String>, ok: bool },
}

/// The name a screen shows for one of the lane's tools: Claude Code's, where there is one.
pub fn shown_name(tool: &str) -> &'static str {
    match tool {
        "read_file" => "Read",
        "search" => "Grep",
        "edit_file" => "Edit",
        "write_file" => "Write",
        "shell" => "Bash",
        "check" => "Check",
        "preview" => "Preview",
        "deploy" => "Deploy",
        "ask" => "Ask",
        "hand_off" => "Hand off",
        _ => "Tool",
    }
}

/// Run the request `ask` on `tools`' checkout. `earlier`: what was said
/// before in this request (the builder's question and the person's answer).
pub async fn run(gw: &Gateway, settings: &Settings, mut tools: Tools, ask: &str, earlier: Option<&str>, mut on_step: impl FnMut(Step) + Send) -> (Outcome, Tools) {
    let started = Instant::now();
    let dir = tools.ws.dir.clone();
    let ask_owned = ask.to_owned();
    let layer = tokio::task::spawn_blocking(move || project::layer(&dir, &ask_owned)).await.unwrap_or_default();
    let sizes = Sizes {
        fixed_prefix: project::estimate_tokens(&prompt::fixed_prefix_text()),
        project: project::estimate_tokens(&layer.stable),
        request_files: project::estimate_tokens(&layer.request),
    };
    let mut messages = vec![prompt::first_message(&layer.stable, &layer.request, ask, earlier)];
    // Never after a redirect: the key would go with it. Without such a client, no call at all.
    let client = reqwest::Client::builder().timeout(Duration::from_secs(300)).redirect(reqwest::redirect::Policy::none()).build();
    let mut out = Outcome {
        ending: Ending::Failed { why: "no call made".into() },
        calls: Vec::new(),
        tokens: Tokens::default(),
        cost: 0.0,
        wall_secs: 0.0,
        checks: Vec::new(),
        picked: layer.picked.clone(),
        sizes,
        picture: None,
        tools: Vec::new(),
        guarded: Vec::new(),
    };
    let client = match client {
        Ok(c) => c,
        Err(e) => {
            out.ending = Ending::Failed { why: format!("the model's client couldn't be made: {e}") };
            out.wall_secs = started.elapsed().as_secs_f64();
            return (out, tools);
        }
    };
    let mut seen: HashMap<String, u32> = HashMap::new();
    let mut deployed: Option<(String, String, Vec<String>)> = None;
    let mut nudged = false;
    let ending = 'turn: loop {
        if out.calls.len() >= settings.max_calls {
            break Ending::HandedOff { note: format!("The quick-edit builder used its {} calls without finishing.", settings.max_calls), reason: "other".into() };
        }
        let body = prompt::body(&settings.model, &settings.effort, settings.max_tokens, &messages);
        let call_started = Instant::now();
        let answer = match post(&client, gw, &body).await {
            Ok(a) => a,
            Err(why) => break Ending::Failed { why },
        };
        let tokens = answer.get("usage").map(Tokens::of_usage).unwrap_or_default();
        out.tokens.add(tokens);
        out.calls.push(CallStat { tokens, secs: call_started.elapsed().as_secs_f64() });
        let content = answer.get("content").cloned().unwrap_or_else(|| json!([]));
        let stop = answer.get("stop_reason").and_then(Value::as_str).unwrap_or_default().to_owned();
        messages.push(json!({"role": "assistant", "content": content.clone()}));
        let text: String = content.as_array().into_iter().flatten().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n").trim().to_owned();
        match stop.as_str() {
            "refusal" => break Ending::HandedOff { note: "The quick-edit builder's model declined this request.".into(), reason: "other".into() },
            "tool_use" => {}
            "end_turn" | "stop_sequence" | "max_tokens" => {
                if let Some((summary, commit, files)) = deployed.take() {
                    break Ending::Deployed { reply: text, summary, commit, files };
                }
                let changed = !super::tools::changed_files(&tools.ws.dir, &tools.ws.base).is_empty();
                if !changed && stop != "max_tokens" {
                    break Ending::Replied { reply: text };
                }
                if nudged {
                    break Ending::HandedOff { note: "The quick-edit builder stopped before deploying its change.".into(), reason: "other".into() };
                }
                nudged = true;
                messages.push(json!({"role": "user", "content": [{"type": "text", "text": "Your change is not live yet. Call check and deploy, or hand_off if it needs more than a quick edit."}]}));
                continue;
            }
            other => break Ending::Failed { why: format!("the model stopped: {other}") },
        }
        // The tools it asked for, in order; their answers in one message.
        let calls: Vec<(String, String, Value)> = content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
            .map(|b| (b.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(), b.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(), b.get("input").cloned().unwrap_or(json!({}))))
            .collect();
        let mut results = Vec::new();
        for (id, name, input) in calls {
            out.tools.push(name.clone());
            let key = format!("{name}:{input}");
            let n = seen.entry(key).or_insert(0);
            *n += 1;
            let count = *n;
            if count >= GUARD_STOP {
                out.guarded.push(format!("stop:{name}"));
                break 'turn Ending::HandedOff { note: format!("The quick-edit builder repeated the same {name} call {count} times."), reason: "other".into() };
            }
            let target = target_of(&name, &input);
            on_step(Step::Tool { name: shown_name(&name).into(), target: target.clone() });
            let (back, done) = tokio::task::spawn_blocking(move || {
                let done = tools.call(&name, &input);
                (tools, (name, done))
            })
            .await
            .expect("a tool call never panics");
            tools = back;
            let (name, done) = done;
            let (mut text, error) = match done {
                Done::Answer { text, error } => (text, error),
                Done::Deployed { summary, commit, files } => {
                    deployed = Some((summary, commit, files));
                    ("Deployed: the change goes live in about a minute, and the previous version is kept. Now tell the person what changed, in their language, in one to three short sentences.".to_owned(), false)
                }
                Done::Asked { question, options } => {
                    on_step(Step::ToolDone { name: shown_name(&name).into(), target, ok: true });
                    break 'turn Ending::Asked { question, options };
                }
                Done::HandedOff { note, reason } => {
                    on_step(Step::ToolDone { name: shown_name(&name).into(), target, ok: true });
                    break 'turn Ending::HandedOff { note, reason };
                }
            };
            on_step(Step::ToolDone { name: shown_name(&name).into(), target, ok: !error });
            if count >= GUARD_NOTE {
                out.guarded.push(format!("note:{name}"));
                text.push_str(&format!("\n\n[You have made this exact call {count} times. Doing it again won't change the answer: take another approach, or call hand_off.]"));
            }
            let mut result = json!({"type": "tool_result", "tool_use_id": id, "content": text});
            if error {
                result["is_error"] = json!(true);
            }
            results.push(result);
        }
        messages.push(json!({"role": "user", "content": results}));
    };
    out.ending = ending;
    out.cost = out.tokens.cost(settings.prices);
    out.wall_secs = started.elapsed().as_secs_f64();
    out.checks = tools.checks.clone();
    out.picture = tools.last.as_ref().and_then(|r| r.picture.clone());
    (out, tools)
}

/// What a step is about, for the screen: the file, the pattern, the command.
fn target_of(name: &str, input: &Value) -> Option<String> {
    let s = |k: &str| input.get(k).and_then(Value::as_str).map(|v| v.chars().take(80).collect::<String>());
    match name {
        "read_file" | "edit_file" | "write_file" => s("path"),
        "search" => s("pattern"),
        "shell" => s("command"),
        _ => None,
    }
}

/// One call to the Messages API, tried again on a limit, an overload or a
/// dropped connection, up to four times.
async fn post(client: &reqwest::Client, gw: &Gateway, body: &Value) -> Result<Value, String> {
    let url = format!("{}/v1/messages", gw.base_url);
    let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    let mut last = String::new();
    for attempt in 0..4u32 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
        }
        let mut req = client.post(&url).header("x-api-key", &gw.key).header("anthropic-version", "2023-06-01").header("content-type", "application/json");
        for (k, v) in &gw.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = match req.body(bytes.clone()).send().await {
            Ok(r) => r,
            Err(e) => {
                last = format!("the model couldn't be reached: {e}");
                continue;
            }
        };
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status == 200 {
            return serde_json::from_str(&text).map_err(|e| format!("the model's answer couldn't be read: {e}"));
        }
        let message = serde_json::from_str::<Value>(&text).ok().and_then(|v| v.pointer("/error/message").and_then(Value::as_str).map(str::to_owned)).unwrap_or_else(|| text.chars().take(300).collect());
        last = format!("HTTP {status}: {message}");
        if !matches!(status, 408 | 409 | 429 | 500 | 502 | 503 | 504 | 529) {
            break;
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gateway_is_read_from_the_environment_and_never_printed() {
        let gw = Gateway { base_url: "https://x".into(), key: "eqk_secret".into(), headers: vec![] };
        assert!(!format!("{gw:?}").contains("eqk_secret"));
    }

    /// A gateway that answers each call with the next of `answers`, and keeps what it was sent.
    fn fake_gateway(answers: Vec<Value>) -> (Gateway, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = seen.clone();
        std::thread::spawn(move || {
            for answer in answers {
                let Ok((mut s, _)) = listener.accept() else { return };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 65536];
                let body_at = loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break None;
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
                        break Some(i + 4);
                    }
                };
                if let Some(at) = body_at {
                    kept.lock().unwrap().push(serde_json::from_slice(&buf[at..]).unwrap_or(Value::Null));
                }
                let body = answer.to_string();
                let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            }
        });
        (Gateway { base_url: format!("http://127.0.0.1:{port}"), key: "k".into(), headers: vec![] }, seen)
    }

    fn answer(stop: &str, content: Value, usage: Value) -> Value {
        json!({"id": "m", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5", "stop_reason": stop, "content": content, "usage": usage})
    }

    #[tokio::test]
    async fn an_edit_is_made_checked_deployed_and_said_and_every_call_is_counted() {
        let dir = std::env::temp_dir().join(format!("qe-agent-{}", std::process::id()));
        crate::quick_edit::scenarios::setup(&dir).unwrap();
        let home = dir.with_extension("home");
        let ws = super::super::tools::Workspace::cut(&dir, &home, "t1", super::super::tools::Land::Main).unwrap();
        let ws = super::super::tools::Workspace { kit: None, ..ws };
        let usage = |w: u64, r: u64| json!({"input_tokens": 10, "cache_creation_input_tokens": w, "cache_read_input_tokens": r, "output_tokens": 50});
        let (gw, seen) = fake_gateway(vec![
            answer("tool_use", json!([{"type": "tool_use", "id": "a", "name": "edit_file", "input": {"path": "public/index.html", "old": "<h1>Willow Yoga Studio</h1>", "new": "<h1>Find your class</h1>"}}]), usage(6000, 0)),
            answer("tool_use", json!([{"type": "tool_use", "id": "b", "name": "deploy", "input": {"summary": "New heading"}}]), usage(200, 6000)),
            answer("end_turn", json!([{"type": "text", "text": "Done: the heading now says Find your class."}]), usage(150, 6200)),
        ]);
        let settings = Settings { effort: "low".into(), ..Settings::default() };
        let mut steps = Vec::new();
        let (out, tools) = run(&gw, &settings, Tools::new(ws), "Make the heading say \"Find your class\"", None, |s| steps.push(s)).await;
        let Ending::Deployed { reply, files, .. } = &out.ending else { panic!("{:?}", out.ending) };
        assert_eq!(reply, "Done: the heading now says Find your class.");
        assert_eq!(files, &vec!["public/index.html".to_owned()]);
        assert_eq!(out.calls.len(), 3);
        assert_eq!(out.tokens.cache_read, 12200);
        assert!(out.cost > 0.0);
        assert_eq!(out.tools, vec!["edit_file", "deploy"]);
        // Landed on main.
        let main_html = std::process::Command::new("git").arg("-C").arg(&dir).args(["show", "main:public/index.html"]).output().unwrap();
        assert!(String::from_utf8_lossy(&main_html.stdout).contains("Find your class"));
        // Every call sent the same fixed prefix, with the tools in order, and the conversation grew only at its end.
        let sent = seen.lock().unwrap().clone();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0]["system"], sent[2]["system"]);
        assert_eq!(sent[0]["tools"], sent[2]["tools"]);
        assert_eq!(sent[0]["model"], "claude-sonnet-5-5");
        let first = serde_json::to_string(&sent[1]["messages"][0]["content"][0]["text"]).unwrap();
        assert_eq!(first, serde_json::to_string(&sent[2]["messages"][0]["content"][0]["text"]).unwrap());
        assert!(steps.iter().any(|s| matches!(s, Step::Tool { name, .. } if name == "Edit")));
        tools.ws.remove();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn the_same_call_six_times_ends_the_turn_handed_over() {
        let dir = std::env::temp_dir().join(format!("qe-agent-loop-{}", std::process::id()));
        crate::quick_edit::scenarios::setup(&dir).unwrap();
        let home = dir.with_extension("home");
        let ws = super::super::tools::Workspace { kit: None, ..super::super::tools::Workspace::cut(&dir, &home, "t2", super::super::tools::Land::Branch).unwrap() };
        let same = answer("tool_use", json!([{"type": "tool_use", "id": "x", "name": "read_file", "input": {"path": "README.md"}}]), json!({"input_tokens": 5, "output_tokens": 5}));
        let (gw, seen) = fake_gateway(vec![same; 6]);
        let (out, tools) = run(&gw, &Settings::default(), Tools::new(ws), "Change the heading colour", None, |_| {}).await;
        assert!(matches!(out.ending, Ending::HandedOff { .. }), "{:?}", out.ending);
        assert_eq!(out.calls.len(), 6);
        assert_eq!(out.guarded, vec!["note:read_file", "note:read_file", "note:read_file", "stop:read_file"]);
        let sent = seen.lock().unwrap().clone();
        let last_results = serde_json::to_string(&sent[3]["messages"]).unwrap();
        assert!(last_results.contains("You have made this exact call 3 times"), "the third answer carries the note");
        tools.ws.remove();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn steps_show_claude_code_names_and_the_file() {
        assert_eq!(shown_name("edit_file"), "Edit");
        assert_eq!(target_of("edit_file", &json!({"path": "a.css"})).as_deref(), Some("a.css"));
        assert_eq!(target_of("check", &json!({})), None);
    }
}
