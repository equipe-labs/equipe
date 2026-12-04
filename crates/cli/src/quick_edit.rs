//! `equipe quick-edit`: the quick-edit lane by hand (`equipe_core::quick_edit`).
//!
//! - `route <words>`: where a message would go.
//! - `sizes --dir <project> <words>`: the prompt's layers, measured before any call.
//! - `run --dir <project> <words>`: the lane on a project, for real; `--keep-main`
//!   leaves the change on its branch instead of landing it.
//! - `eval`: the five graded scenarios, each run `--runs` times on a fresh copy of
//!   the studio site; a line per run in `runs.jsonl` and a summary in `report.md`.
//!
//! The model is reached as the team's daemon reaches it: `ANTHROPIC_BASE_URL`
//! and its key from the environment, else the machine's `~/.equipe-ai.env`.

use std::path::{Path, PathBuf};

use clap::Subcommand;
use equipe_core::quick_edit::{self as qe, agent, record, route, scenarios, tools};
use serde::Serialize;

#[derive(Subcommand, Debug)]
pub enum QuickEditAction {
    /// Where a message would go: the lane, or the fuller path and why
    Route { words: Vec<String> },
    /// The prompt's layers for a request on a project, estimated, with no model call
    Sizes {
        #[arg(long)]
        dir: PathBuf,
        words: Vec<String>,
    },
    /// Run the lane on a project
    Run {
        #[arg(long)]
        dir: PathBuf,
        /// Commit on the request's branch only; main is left as it is
        #[arg(long)]
        keep_main: bool,
        words: Vec<String>,
    },
    /// Run the graded scenarios
    Eval {
        /// Scenario names, comma-separated (default: all five)
        #[arg(long)]
        scenarios: Option<String>,
        /// Runs of each
        #[arg(long, default_value_t = 3)]
        runs: u32,
        /// Where the runs and the report go (default: a new folder under the system's temporary one)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Stop once the runs together cost this much, in USD
        #[arg(long, default_value_t = 5.0)]
        budget: f64,
    },
}

pub async fn run(action: QuickEditAction) -> Result<(), String> {
    match action {
        QuickEditAction::Route { words } => {
            println!("{:?}", route::route(&words.join(" "), 0));
            Ok(())
        }
        QuickEditAction::Sizes { dir, words } => {
            let ask = words.join(" ");
            let layer = qe::project::layer(&dir, &ask);
            let est = qe::project::estimate_tokens;
            let fixed = est(&qe::prompt::fixed_prefix_text());
            let (stable, files) = (est(&layer.stable), est(&layer.request));
            println!("fixed prefix: ~{fixed} tokens\nproject (memo, tokens, map): ~{stable} tokens\nthis request's files: ~{files} tokens ({})\nfirst call in all: ~{} tokens", layer.picked.join(", "), fixed + stable + files + est(&ask));
            Ok(())
        }
        QuickEditAction::Run { dir, keep_main, words } => {
            let ask = words.join(" ");
            let gw = gateway("run")?;
            let repo = equipe_core::worktree::repo_root(&dir)?;
            let home = equipe_providers::credentials::equipe_home();
            let id = stamp_id();
            let land = if keep_main { tools::Land::Branch } else { tools::Land::Main };
            let (r2, h2, i2) = (repo.clone(), home.clone(), id.clone());
            let ws = tokio::task::spawn_blocking(move || tools::Workspace::cut(&r2, &h2, &i2, land)).await.map_err(|e| e.to_string())??;
            let settings = agent::Settings::default();
            let (out, tools) = agent::run(&gw.tagged(&equipe_core::board::project_name(&repo), &id), &settings, tools::Tools::new(ws), &ask, None, |s| eprintln!("  {s:?}")).await;
            let rec = record::Record::of(&id, now(), "cli", &equipe_core::board::project_name(&repo), &ask, &out, &settings.model, &settings.effort);
            println!("{}", serde_json::to_string_pretty(&serde_json::json!({"ending": out.ending, "record": rec})).unwrap_or_default());
            if !keep_main {
                tools.ws.remove();
            }
            Ok(())
        }
        QuickEditAction::Eval { scenarios: names, runs, out, budget } => eval(names, runs, out, budget).await,
    }
}

fn gateway(what: &str) -> Result<agent::Gateway, String> {
    agent::Gateway::from_env_or_machine(std::env::var_os("HOME").map(PathBuf::from).as_deref())
        .ok_or_else(|| format!("No model key to {what} with: set ANTHROPIC_API_KEY (and ANTHROPIC_BASE_URL for equipe's gateway), or run this on a team machine."))
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Eight hex digits from the clock: a request's id, and its conversation's tag.
fn stamp_id() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{:08x}", (n ^ (n >> 32)) as u32)
}

/// One graded run, as `runs.jsonl` keeps it.
#[derive(Debug, Serialize)]
struct EvalRun {
    scenario: String,
    attempt: u32,
    pass: bool,
    points: Vec<scenarios::Point>,
    ending: agent::Ending,
    reply: String,
    record: record::Record,
    first_call_prompt: u64,
    later_call_prompt_mean: f64,
}

async fn eval(names: Option<String>, runs: u32, out: Option<PathBuf>, budget: f64) -> Result<(), String> {
    let gw = gateway("evaluate")?;
    let picked: Vec<scenarios::Scenario> = match names {
        Some(n) => n.split(',').map(|s| scenarios::by_name(s.trim()).ok_or_else(|| format!("no scenario {s}"))).collect::<Result<_, _>>()?,
        None => scenarios::SCENARIOS.to_vec(),
    };
    let out = out.unwrap_or_else(|| std::env::temp_dir().join(format!("equipe-quick-eval-{}", stamp_id())));
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let settings = agent::Settings::default();
    let home = equipe_providers::credentials::equipe_home();
    let kit = Some(home.join("design-kit")).filter(|k| k.join("node_modules/playwright").is_dir());
    let mut all: Vec<EvalRun> = Vec::new();
    let mut spent = 0.0;
    'runs: for attempt in 1..=runs {
        for s in &picked {
            if spent >= budget {
                eprintln!("  budget of ${budget:.2} reached: stopping");
                break 'runs;
            }
            let id = stamp_id();
            let root = out.join(format!("{}-{attempt}", s.name));
            let site = root.join("site");
            let work_home = root.join("home");
            let (site2, home2, id2, kit2) = (site.clone(), work_home.clone(), id.clone(), kit.clone());
            let ws = tokio::task::spawn_blocking(move || -> Result<tools::Workspace, String> {
                scenarios::setup(&site2)?;
                let mut ws = tools::Workspace::cut(&site2, &home2, &id2, tools::Land::Main)?;
                ws.kit = kit2;
                Ok(ws)
            })
            .await
            .map_err(|e| e.to_string())??;
            eprintln!("== {} #{attempt}", s.name);
            let (o, tools) = agent::run(&gw.clone().tagged("quick-eval", &id), &settings, tools::Tools::new(ws), s.ask, None, |step| eprintln!("  {step:?}")).await;
            let reply = match &o.ending {
                agent::Ending::Deployed { reply, .. } | agent::Ending::Replied { reply } => reply.clone(),
                agent::Ending::Asked { question, .. } => question.clone(),
                _ => String::new(),
            };
            let (s2, site3, reply2) = (*s, site.clone(), reply.clone());
            let points = tokio::task::spawn_blocking(move || scenarios::grade(&s2, &site3, Some(&reply2))).await.map_err(|e| e.to_string())?;
            tools.ws.remove();
            let deployed = matches!(o.ending, agent::Ending::Deployed { .. });
            let rec = record::Record::of(&id, now(), "eval", "studio", s.ask, &o, &settings.model, &settings.effort);
            let prompts: Vec<u64> = o.calls.iter().map(|c| c.tokens.prompt()).collect();
            let later: Vec<u64> = prompts.iter().skip(1).copied().collect();
            let run = EvalRun {
                scenario: s.name.into(),
                attempt,
                pass: deployed && points.iter().all(|p| p.ok),
                points,
                ending: o.ending.clone(),
                reply,
                first_call_prompt: prompts.first().copied().unwrap_or(0),
                later_call_prompt_mean: if later.is_empty() { 0.0 } else { later.iter().sum::<u64>() as f64 / later.len() as f64 },
                record: rec,
            };
            spent += o.cost;
            eprintln!("  {} · ${:.4} · {} calls · {:.0}s · cache read {:.0}%", if run.pass { "pass" } else { "FAIL" }, o.cost, o.calls.len(), o.wall_secs, o.tokens.read_share() * 100.0);
            append_line(&out.join("runs.jsonl"), &run)?;
            all.push(run);
        }
    }
    let report = report(&all, &settings);
    std::fs::write(out.join("report.md"), &report).map_err(|e| e.to_string())?;
    println!("{report}\nruns: {}", out.join("runs.jsonl").display());
    Ok(())
}

fn append_line<T: Serialize>(path: &Path, v: &T) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| e.to_string())?;
    writeln!(f, "{}", serde_json::to_string(v).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

fn report(all: &[EvalRun], settings: &agent::Settings) -> String {
    let mut s = format!("# Quick-edit lane: graded scenarios\n\nModel {} at effort {}. Costs at list prices; the customer is charged cost / 0.7.\n\n", settings.model, settings.effort);
    s.push_str("| scenario | runs | pass | mean cost | max cost | mean charge | mean time | calls | first call prompt | later calls prompt | cache read |\n|---|---|---|---|---|---|---|---|---|---|---|\n");
    let mut names: Vec<&str> = all.iter().map(|r| r.scenario.as_str()).collect();
    names.dedup();
    names.sort();
    names.dedup();
    let mut rows: Vec<(&str, Vec<&EvalRun>)> = names.iter().map(|n| (*n, all.iter().filter(|r| r.scenario == *n).collect())).collect();
    rows.push(("all", all.iter().collect()));
    for (name, runs) in rows {
        if runs.is_empty() {
            continue;
        }
        let n = runs.len() as f64;
        let mean = |f: &dyn Fn(&EvalRun) -> f64| runs.iter().map(|r| f(r)).sum::<f64>() / n;
        let max_cost = runs.iter().map(|r| r.record.cost_usd).fold(0.0, f64::max);
        let mut tokens = qe::Tokens::default();
        for r in &runs {
            tokens.add(r.record.tokens);
        }
        s.push_str(&format!(
            "| {name} | {} | {}/{} | ${:.4} | ${:.4} | ${:.4} | {:.0}s | {:.1} | {:.0} | {:.0} | {:.0}% |\n",
            runs.len(),
            runs.iter().filter(|r| r.pass).count(),
            runs.len(),
            mean(&|r| r.record.cost_usd),
            max_cost,
            mean(&|r| r.record.charge_usd),
            mean(&|r| r.record.wall_secs),
            mean(&|r| r.record.calls as f64),
            mean(&|r| r.first_call_prompt as f64),
            mean(&|r| r.later_call_prompt_mean),
            tokens.read_share() * 100.0,
        ));
    }
    let failed: Vec<String> = all
        .iter()
        .filter(|r| !r.pass)
        .map(|r| format!("- {} #{}: {:?}; {}", r.scenario, r.attempt, r.record.ending, r.points.iter().filter(|p| !p.ok).map(|p| format!("{} ({})", p.name, p.detail)).collect::<Vec<_>>().join("; ")))
        .collect();
    if !failed.is_empty() {
        s.push_str(&format!("\n## Runs that failed\n\n{}\n", failed.join("\n")));
    }
    s
}
