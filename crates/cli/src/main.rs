//! `equipe` — the command-line entry point.
//!
//! Two engines, both on the user's own plans:
//! - **codex**: the user's installed Codex CLI, which signs itself in
//!   (`codex login`); without it, equipe's own ChatGPT sign-in, which only answers
//!   (see `equipe_providers::codex_app`).
//! - **claude**: the user's installed Claude Code, which signs itself in. equipe
//!   never sees Claude credentials (see `equipe_providers::claude_code`).

mod attach;
mod brief;
mod say;
mod call_sim;
mod clip;
mod context;
mod daemon;
mod design;
mod design_brand;
mod design_lint;
mod design_qa;
mod design_session;
mod design_taste;
mod layout_check;
mod precheck_cache;
mod quick_edit;
mod design_system;
mod desktop;
mod disk;
mod flow;
mod growth;
mod sprint;
mod health;
mod home;
mod i18n;
mod lang;
mod launchd;
mod logins;
mod notify;
mod autonomy;
mod usage;
mod mcp_servers;
mod metrics;
mod onboard;
mod open;
mod remote;
mod review;
mod secrets;
mod settings;
mod telegram;
mod telemetry;
mod tui;
mod ui;

use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::{CommandFactory as _, Parser, Subcommand, ValueEnum};
use equipe_core::protocol::{self, Command as Cmd, Event, SessionSpec, TurnOutcome, Usage};
use equipe_core::roles::Tier;
use equipe_core::runtime;
use equipe_core::t;
use equipe_providers::claude_code::{self, AuthStatus};
use equipe_providers::codex_app;
use equipe_providers::openai::{codex, login};
use equipe_providers::{AuthMethod, CredentialStore, Credentials};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(name = "equipe", version, about = "A full software squad of AI agents.")]
struct Cli {
    /// With no command: the team console, at a terminal.
    #[command(subcommand)]
    command: Option<Command>,
    /// With no command: open this squad, wherever equipe is run
    #[arg(long)]
    squad: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Engine {
    /// Your installed Codex CLI on your ChatGPT plan, signed in by Codex itself
    Codex,
    /// Your installed Claude Code, signed in by Claude Code itself
    Claude,
}

impl From<Engine> for protocol::Engine {
    fn from(engine: Engine) -> Self {
        match engine {
            Engine::Codex => protocol::Engine::Codex,
            Engine::Claude => protocol::Engine::Claude,
        }
    }
}

/// What `equipe login` signs in to: an engine, or Nebius Token Factory with a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum SignIn {
    /// Your installed Codex CLI on your ChatGPT plan, signed in by Codex itself
    Codex,
    /// Your installed Claude Code, signed in by Claude Code itself
    Claude,
    /// NVIDIA Nemotron on Nebius Token Factory: your API key, saved on this machine
    Nebius,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in to an engine (asks which at a terminal); `nebius` saves your
    /// Nebius Token Factory API key for NVIDIA Nemotron
    Login {
        #[arg(value_enum)]
        engine: Option<SignIn>,
        /// Minutes to wait for the browser (codex)
        #[arg(long, default_value_t = 10)]
        timeout: u64,
        /// Print the sign-in link instead of opening a browser (codex)
        #[arg(long)]
        no_browser: bool,
        /// Sign in again even when already signed in
        #[arg(long)]
        again: bool,
    },
    /// Forget equipe's Codex login (Claude Code manages its own)
    Logout,
    /// Show which engines are ready
    Status,
    /// Run one turn
    Try {
        prompt: String,
        /// Engine to use (default: the first one that is ready)
        #[arg(long, value_enum)]
        engine: Option<Engine>,
        /// Model id or alias (default: the engine's own default)
        #[arg(long)]
        model: Option<String>,
        /// Let the agent edit files — on a new branch, in an isolated worktree
        #[arg(long)]
        edit: bool,
    },
    /// Say something to a squad's PM, as the person would: `--attach <file>` (up to 5, 10 MB each) sends files along
    Say {
        text: Vec<String>,
        /// The squad (default: the last one used)
        #[arg(long)]
        squad: Option<String>,
        /// A file to send with it (repeat for more)
        #[arg(long = "attach")]
        attach: Vec<std::path::PathBuf>,
        /// The platform's word, not the person's: recorded as a system message
        #[arg(long)]
        system: bool,
    },
    /// Review this repository's changes with an NVIDIA Nemotron model on Nebius
    /// Token Factory (needs only NEBIUS_API_KEY): the working tree and what is
    /// staged against HEAD (new files once added), or `--base <ref>`'s commits
    Review {
        /// Review `<ref>...HEAD` instead: what the branch changed since it left `<ref>`
        #[arg(long)]
        base: Option<String>,
        /// List the NVIDIA Nemotron models your Nebius account offers
        #[arg(long)]
        models: bool,
        /// What the change should do — its acceptance criteria — for the review to check
        #[arg(long)]
        goal: Option<String>,
    },
    /// List the built-in squad roles
    Roles,
    /// Your squads and the projects each works on
    Squads,
    /// Open the squad's folder; `changes` lists what changed there, `undo [n]` takes a change back
    Home {
        /// `changes`, or `undo [n]`
        words: Vec<String>,
        /// The squad (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
    },
    /// What the squad remembers about you and the work; `changes` lists what changed there lately
    Memory {
        /// `changes`
        words: Vec<String>,
        /// The squad (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
    },
    /// Start a squad, change the folders one works on, delete one, or set how far its members go without you: `new <name> [folder]`, `add <folder>`, `remove <project>`, `delete <name>`, `autonomy [set <kind> <level> | window <min> | revoke <id>]`
    Squad {
        words: Vec<String>,
        /// The squad to change (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
        /// Only check the folder and say what would happen
        #[arg(long)]
        dry_run: bool,
        /// Delete without asking (`delete`)
        #[arg(long, short)]
        yes: bool,
        /// Delete it for good now, keeping nothing to restore (`delete`)
        #[arg(long)]
        purge: bool,
    },
    /// Apps where a member's send waits for your yes: `add|remove <app>`, `reset`
    SendApps {
        words: Vec<String>,
        /// The squad (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
    },
    /// How fast the squad works: `full` or `balanced`, with `--per-member` and `--per-engine` caps for full speed (no words: show it)
    Speed {
        /// `full` (as many tickets at once as the caps allow) or `balanced` (fewer as a plan runs low)
        mode: Option<String>,
        /// Full speed's tickets per member at once, 1 through 12
        #[arg(long = "per-member")]
        per_member: Option<u32>,
        /// Full speed's tickets per engine at once, 1 through 32
        #[arg(long = "per-engine")]
        per_engine: Option<u32>,
        /// The squad (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
    },
    /// Check a member's tool call before its engine runs it: Claude Code's
    /// hook, the call's JSON on stdin (equipe sets this up for its members)
    #[command(hide = true)]
    Hook {
        /// The member's working directory: never refused
        #[arg(long, required_unless_present_any = ["side_chat", "images"])]
        work: Option<std::path::PathBuf>,
        /// A folder the member only reads in this work
        #[arg(long = "read-only")]
        read_only: Vec<std::path::PathBuf>,
        /// A side chat's call: refused unless it only reads files or the web
        #[arg(long = "side-chat")]
        side_chat: bool,
        /// A picture it already read isn't read again: the lane's temporary folder, where each session's state is kept
        #[arg(long)]
        images: Option<std::path::PathBuf>,
    },
    /// Connect outside MCP servers to the squad's members: `add`, `list`,
    /// `remove`, `login` (without one, equipe serves a member's board tools
    /// over MCP: it starts that for its engines)
    #[command(subcommand_negates_reqs = true, args_conflicts_with_subcommands = true)]
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
        /// `equipe` (the board), `desktop` or `phone`
        #[arg(long, default_value = "equipe", hide = true)]
        server: String,
        #[arg(long, hide = true, required = true)]
        squad: Option<String>,
        #[arg(long, hide = true, required = true)]
        member: Option<String>,
        #[arg(long, hide = true, required = true)]
        role: Option<String>,
        #[arg(long, hide = true, required = true)]
        home: Option<std::path::PathBuf>,
        /// The member's engine has no subagents of its own: equipe's helpers too
        #[arg(long, hide = true)]
        helpers: bool,
        /// A designer on brand work: its reference tools (`design_tools`) too
        #[arg(long, hide = true)]
        branding: bool,
        /// A light design QA session: only its few tools (`design_qa`, `design_review`, `qa_pictures`, `comment`)
        #[arg(long, hide = true)]
        qa_lite: bool,
        /// A lane whose everyday board tools load up front, not behind the engine's tool search (`cost_levers::Lever::ToolsLoaded`)
        #[arg(long, hide = true)]
        preload: bool,
        /// The ticket run this server serves (`session:ticket:generation`):
        /// every call says it, and the daemon takes a call that changes the
        /// ticket only from the run that holds it now
        #[arg(long, hide = true)]
        run: Option<String>,
        /// The lead's conversation about one project (`project_sessions`): every call is pinned to it, and it may hand
        /// another project's part over (`hand_over`)
        #[arg(long, hide = true)]
        project: Option<String>,
    },
    /// Sign in to sites in a browser, for the squad to work in as you
    Browser {
        /// Where to start (default: a page of sites squads often need) — or
        /// `handoff panel|window`: where a member's sign-in opens (the
        /// automated browser in the app's panel, or a normal Chrome window) —
        /// or `profile [<Chrome profile>]`: which of equipe's Chrome profiles
        /// (which Google account) members work in
        url: Option<String>,
        /// With `handoff`: `panel` or `window`; with `profile`: the profile
        /// (no value: show it)
        value: Option<String>,
        /// Forget every sign-in: members have no browser until you sign in again
        #[arg(long)]
        forget: bool,
        /// How many browsers may be open at once (no number: show it)
        #[arg(long, num_args = 0..=1)]
        max: Option<Option<String>>,
    },
    /// Members working this Mac's desktop apps (experimental, macOS)
    Desktop {
        #[command(subcommand)]
        action: Option<DesktopAction>,
    },
    /// Send this Mac's clipboard image to the equipe console on another machine
    SendImage {
        /// The machine, as ssh knows it (`abel-macmini`, `me@host`)
        host: String,
    },
    /// On the Mac you type on: make ⌃⇧V in iTerm2 paste the clipboard's
    /// screenshot into equipe, here or over SSH
    PasteSetup {
        /// Give ⌃⇧V back to iTerm2
        #[arg(long)]
        remove: bool,
    },
    /// Open a shared link (`equipe://open/…` or `https://equipe.app/o/#…`) in the desktop app
    Open {
        /// The link, as copied from equipe or a chat
        link: String,
        /// Only print the link in its `equipe://` form
        #[arg(long)]
        print: bool,
    },
    /// Pair a phone running the equipe app with this machine
    Pair,
    /// The phones paired with this machine
    Devices {
        #[command(subcommand)]
        action: Option<DevicesAction>,
    },
    /// A demo daemon for app store reviewers: a scripted squad and a code that never expires
    #[command(hide = true)]
    Demo {
        #[command(subcommand)]
        action: DemoAction,
    },
    /// Your squads from Telegram: requests, reviews and replies on your phone
    Telegram {
        #[command(subcommand)]
        action: Option<TelegramAction>,
    },
    /// Connect a screen on another machine to the daemon here, over SSH:
    /// `ssh <host> equipe attach --stdio`
    Attach {
        /// Carry the daemon's protocol on standard input and output
        #[arg(long)]
        stdio: bool,
        /// Fail when the daemon isn't running instead of starting it
        #[arg(long)]
        no_start: bool,
    },
    /// Keep a file a screen on another machine streams on standard input
    /// (`ssh <host> equipe receive …`): prints where it was kept
    #[command(hide = true)]
    Receive {
        /// The file's name where it came from (only a tidied stem and its extension are kept)
        #[arg(long)]
        name: String,
        /// Exactly how many bytes follow
        #[arg(long)]
        size: u64,
        /// image, video, pdf or file
        #[arg(long, default_value = "file")]
        kind: String,
    },
    /// Write a release's notes for people from its pull requests (the release
    /// workflow runs it): `release-notes.md` for the GitHub release and
    /// `release-notes.json`, the latest releases' notes, for the app
    #[command(hide = true)]
    ReleaseNotes {
        /// The version being released (`0.103.139`)
        #[arg(long)]
        version: String,
        /// The pull requests it brings: a JSON array of `gh pr view --json number,title,body,labels`
        #[arg(long)]
        prs: std::path::PathBuf,
        /// The previous release's `release-notes.json`, when it has one
        #[arg(long)]
        previous: Option<std::path::PathBuf>,
        /// Where to write the two files
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// Update equipe to the latest release
    Update,
    /// Show the language equipe speaks to you, or pick one for every screen:
    /// en, de, es, fr, ja, ko, zh-Hans, zh-Hant — or auto, the system's
    Lang {
        /// A language's code, or `auto`
        lang: Option<String>,
    },
    /// Anonymous usage events, only with your yes: `on`, `off`, or `status`
    /// (what is sent: docs/TELEMETRY.md)
    Telemetry {
        /// `on`, `off` or `status`
        action: Option<String>,
    },
    /// How much room the disk has, what uses it, and what to do about it:
    /// `clean` gives back what equipe may remove, after your yes; `debug
    /// lines|off|full` sets how lean members' Rust builds are
    Disk {
        /// `clean`, or `debug [lines|off|full]`
        words: Vec<String>,
        /// The squad, for `debug` (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
        /// Clean without asking
        #[arg(long, short)]
        yes: bool,
    },
    /// How equipe keeps what members read short: fresh sessions for long
    /// conversations, caps on very long tool answers, a look at obsolete
    /// tickets before they start — all on; turn each off per squad
    #[command(name = "context-config")]
    ContextConfig(context::ContextConfigArgs),
    /// The background daemon the team lives in
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Sign-ins members' browsers needed you for: `stats` (per site, by cause)
    Logins {
        #[command(subcommand)]
        action: logins::LoginsAction,
    },
    /// The growth loop: `run` reads the squad's product data now for recommendation cards; `list` shows the cards and what they did
    Growth {
        #[command(subcommand)]
        action: growth::GrowthAction,
    },
    /// The sprint loop: `show` this sprint, what the last taught and the next proposed; `end` reviews it now; `set` its cadence and budget
    Sprint {
        #[command(subcommand)]
        action: sprint::SprintAction,
    },
    /// A squad's product analytics: `query` asks its PostHog connection one read-only HogQL SELECT through the daemon
    Metrics {
        #[command(subcommand)]
        action: metrics::MetricsAction,
    },
    /// The keys, tokens and passwords members obtained and equipe keeps: `list`, `show <name>`, `delete <name>`
    Secrets {
        #[command(subcommand)]
        action: secrets::SecretsAction,
    },
    /// Where the squad's tokens went and what looks wasted: by day, member and kind, with waste signals
    Usage(usage::UsageArgs),
    /// What the squad's self-watch finds now: stalled tickets, an idle squad and what it waits on, main not pushed or not live, what waits on you, tickets going in circles; `budget` sets how many tokens one ticket may use
    Health(health::HealthArgs),
    /// How long requests take: request → first work → first merge → production, tickets and hand-offs per request, meta-ticket share, queue wait
    Flow(flow::FlowArgs),
    /// How notifications escalate what stays a bottleneck, and quiet hours: `show`, or `set <key> <value>`
    Notify(notify::NotifyArgs),
    /// What an AWS CLI profile's credential_process runs (login autopilot sets it up)
    #[command(hide = true)]
    Credential { kind: String, name: String },
    /// The quick-edit lane by hand: route a message, measure its prompt, run it on a project, run its graded scenarios
    #[command(hide = true)]
    QuickEdit {
        #[command(subcommand)]
        action: quick_edit::QuickEditAction,
    },
    /// The PM's briefs: a second opinion on one from the other engine
    Brief {
        #[command(subcommand)]
        action: brief::BriefAction,
    },
    /// The designer's tools: init, check, lint, second-look, specimen, render, shoot, diff, critique, audit, direction, kept, flows, refs, palette, type, component
    Design {
        #[command(subcommand)]
        action: design::DesignAction,
    },
    /// A call (voice radio) without a daemon: type what you'd say, see where it goes
    CallSim {
        /// The squad's name, only as a label
        #[arg(long, default_value = "demo")]
        squad: String,
        /// Route by word rules only, without the model
        #[arg(long)]
        no_llm: bool,
    },
}

#[derive(Subcommand)]
enum DevicesAction {
    /// Forget a device: it can't reach this machine any more
    Remove {
        /// Its name, as `equipe devices` lists it
        name: String,
    },
}

#[derive(Subcommand)]
enum DemoAction {
    /// Run it in the foreground: its own relay registration and squad, no agent
    Serve {
        /// Where it keeps its registration, code and phones (default: $EQUIPE_HOME/demo)
        #[arg(long)]
        home: Option<std::path::PathBuf>,
    },
    /// Show its pairing code: the QR and the address
    Code {
        #[arg(long)]
        home: Option<std::path::PathBuf>,
    },
    /// Forget every demo phone and start the script over
    Reset {
        /// Also make a new code; the old one stops working
        #[arg(long)]
        new_code: bool,
        #[arg(long)]
        home: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum DesktopAction {
    /// Install the desktop helper and check what it needs: permissions, the GUI session
    Setup {
        /// Sign the helper with this identity ("Developer ID Application: …"), or `self`
        /// for a certificate made on this Mac (the default)
        #[arg(long)]
        sign: Option<String>,
    },
    /// What the desktop helper has and lacks, changing nothing
    Status,
    /// Let a member work the desktop (everyone does by default once Accessibility is on)
    On {
        /// The member (or --everyone)
        member: Option<String>,
        /// The whole squad again, after `equipe desktop off --everyone`
        #[arg(long)]
        everyone: bool,
        /// Accepted for older scripts; no longer needed
        #[arg(long, hide = true)]
        experimental: bool,
        #[arg(long)]
        squad: Option<String>,
    },
    /// Take the desktop back from a member, or from the whole squad
    Off {
        /// The member (or --everyone)
        member: Option<String>,
        /// Everyone on the squad (members turned on by name keep it)
        #[arg(long)]
        everyone: bool,
        #[arg(long)]
        squad: Option<String>,
    },
    /// Whether members may act in apps through the accessibility tree while the screen is locked
    Locked {
        /// on or off (prints the current setting when left out)
        state: Option<String>,
    },
    /// Stop the helper and remove it
    Remove,
    /// Run the helper (what its LaunchAgent starts)
    #[command(hide = true)]
    Serve {
        #[arg(long)]
        home: std::path::PathBuf,
    },
}

#[derive(Subcommand)]
enum TelegramAction {
    /// Connect a bot of your own, paired with your Telegram account
    Setup,
    /// Disconnect it
    Off,
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Start it in the background (equipe does this on its own when needed)
    Start,
    /// Stop it. Open sessions resume when it starts again
    Stop,
    /// Stop it and start this build
    Restart {
        /// Wait until no member is mid-turn and no request waits for you
        #[arg(long)]
        when_idle: bool,
    },
    /// Whether it is running
    Status,
    /// Run it as a login service: up after a restart, back after a crash
    Install,
    /// Stop running it as a login service
    Uninstall,
    /// Serve in the foreground (what `start` runs)
    #[command(hide = true)]
    Run,
}

/// TLS for the relay's WebSocket (`equipe daemon`, `pair`, `demo serve`):
/// rustls picks its crypto from the process when it isn't told, and a build
/// with both ring and aws-lc-rs in it (the workspace's, with the desktop
/// app's) can't choose — it panicked on the first `wss://` connect. Say it
/// once, before anything opens a connection. reqwest names its own.
fn install_tls() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Asked before each of a member's calls: answered at once, nothing else started.
    if let Some(Command::Hook { work, read_only, side_chat, images }) = &cli.command {
        return hook(work.as_deref(), read_only, *side_chat, images.as_deref());
    }
    // Before any thread: opened from Finder, the app's equipe (and the daemon
    // it starts) has launchd's bare PATH, where no member's tool is found.
    equipe_providers::tools_path::widen(runs_long(&cli));
    tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("start the async runtime").block_on(run(cli))
}

/// `equipe release-notes`: this release's notes from its pull requests, at
/// the head of the previous feed (`equipe_core::release_notes`).
fn release_notes(version: &str, prs: &std::path::Path, previous: Option<&std::path::Path>, out: &std::path::Path) -> Result<(), String> {
    use equipe_core::release_notes as notes;
    let read = |path: &std::path::Path| std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
    let prs: Vec<notes::Pr> = serde_json::from_str(&read(prs)?).map_err(|e| format!("the pull requests: {e}"))?;
    // A previous feed that can't be read starts a new one: the notes still go out.
    let feed = previous.and_then(|p| read(p).ok()).and_then(|text| serde_json::from_str::<notes::Feed>(&text).ok()).unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let date: String = equipe_core::quality::live::date_of(now).chars().take(10).collect();
    let release = notes::Release { version: version.trim_start_matches('v').to_owned(), date, notes: notes::notes_of(&prs) };
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    std::fs::write(out.join("release-notes.md"), notes::markdown(&release)).map_err(|e| e.to_string())?;
    let feed = notes::add(feed, release);
    let json = serde_json::to_string_pretty(&feed).map_err(|e| e.to_string())?;
    std::fs::write(out.join(notes::FILE), json + "\n").map_err(|e| e.to_string())?;
    Ok(())
}

/// Claude Code's `PreToolUse` hook for a member: equipe's guard's answer to
/// the call on stdin — a refusal, or nothing for the engine's own rules to
/// decide. A call it can't read is let through: the guard only refuses.
fn hook(work: Option<&std::path::Path>, read_only: &[std::path::PathBuf], side_chat: bool, images: Option<&std::path::Path>) -> ExitCode {
    let mut input = String::new();
    if std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).is_err() {
        return ExitCode::SUCCESS;
    }
    let Ok(call) = serde_json::from_str::<serde_json::Value>(&input) else {
        return ExitCode::SUCCESS;
    };
    let answer = match work {
        _ if side_chat => equipe_core::guard::side_chat_answer(&call),
        _ if images.is_some() => images.and_then(|dir| equipe_core::image_repeat::answer(&call, dir).or_else(|| equipe_core::read_repeat::answer(&call, dir))),
        Some(work) => equipe_core::guard::answer(&call, work, read_only),
        None => None,
    };
    if let Some(answer) = answer {
        println!("{answer}");
    }
    ExitCode::SUCCESS
}

/// Whether this command is, or sets up, the daemon: worth asking the login
/// shell for the person's PATH, which the daemon and its service keep.
fn runs_long(cli: &Cli) -> bool {
    matches!(
        cli.command,
        Some(Command::Daemon { action: DaemonAction::Run | DaemonAction::Start | DaemonAction::Restart { .. } | DaemonAction::Install })
    )
}

async fn run(cli: Cli) -> ExitCode {
    install_tls();
    // The helper's copy of equipe holds the person's desktop permissions: it
    // runs the helper and nothing else.
    if desktop::is_helper_copy() && !matches!(cli.command, Some(Command::Desktop { action: Some(DesktopAction::Serve { .. }) })) {
        eprintln!("This is equipe's desktop helper; it only runs as `desktop serve`.");
        return ExitCode::FAILURE;
    }
    let app = App {
        store: CredentialStore::default_location(),
        client: reqwest::Client::new(),
    };

    let Some(command) = cli.command else {
        // The team console needs a person at a terminal; scripts get the help.
        if !(ui::interactive() && std::io::stdout().is_terminal()) {
            let _ = Cli::command().print_help();
            return ExitCode::SUCCESS;
        }
        let cwd = match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(err) => {
                eprintln!("{}", ui::err().fail_line(&err.to_string()));
                return ExitCode::FAILURE;
            }
        };
        let start = match onboard::squad_for(&cwd, cli.squad.clone()).await {
            Ok(start) => start,
            Err(err) => {
                eprintln!("{}", ui::err().fail_line(&err));
                let hint = if err == t!("onboard.no_engine") { "equipe login" } else { "equipe squads" };
                eprintln!("  {}", ui::err().hint(hint));
                return ExitCode::FAILURE;
            }
        };
        return match tui::run(cwd, start).await {
            Ok(summary) => {
                tui::print_summary(&summary);
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("{}", ui::err().fail_line(&t!("main.tui_stopped", err = err)));
                ExitCode::FAILURE
            }
        };
    };

    let outcome = match command {
        Command::Login { engine: Some(SignIn::Nebius), .. } => login_nebius(),
        Command::Login { engine, timeout, no_browser, again } => {
            let engine = engine.map(|e| if e == SignIn::Claude { Engine::Claude } else { Engine::Codex });
            app.login(engine, timeout, no_browser, again).await
        }
        Command::Logout => app.logout(),
        Command::Status => app.status().await,
        Command::Try { prompt, engine, model, edit } => app.run_try(&prompt, engine, model.as_deref(), edit).await,
        Command::Say { text, squad, attach, system } => {
            match squad.or_else(|| equipe_core::squads::default_squad(&equipe_providers::credentials::equipe_home())) {
                Some(squad) => say::command(say::Say { squad, text: text.join(" "), attach, system }).await.map_err(Failure::new),
                None => Err(Failure::new(t!("say.no_squad"))),
            }
        }
        Command::Review { base, models, goal } => review::command(base, models, goal).await,
        Command::Daemon { action } => daemon_command(action).await,
        Command::Design { action } => design::command(action).await.map_err(Failure::new),
        Command::Brief { action } => brief::command(action).await.map_err(Failure::new),
        Command::Logins { action } => logins::command(action).map_err(Failure::new),
        Command::Metrics { action } => metrics::command(action).await.map_err(Failure::new),
        Command::Growth { action } => growth::command(action).await.map_err(Failure::new),
        Command::Sprint { action } => sprint::command(action).await.map_err(Failure::new),
        Command::Secrets { action } => secrets::command(action).map_err(Failure::new),
        Command::Usage(args) => usage::command(args).map_err(Failure::new),
        Command::Flow(args) => flow::command(args).map_err(Failure::new),
        Command::Health(args) => health::command(args).map_err(Failure::new),
        Command::Notify(args) => notify::command(args).map_err(Failure::new),
        Command::Credential { kind, name } => logins::credential(&kind, &name).map_err(Failure::new),
        Command::CallSim { squad, no_llm } => call_sim::run(squad, no_llm).await.map_err(Failure::new),
        Command::Disk { words, squad, yes } => disk::command(&words, squad, yes).await.map_err(Failure::new),
        Command::ContextConfig(args) => context::command(args).map_err(Failure::new),
        Command::Update => update().await,
        Command::Open { link, print } => open::command(&link, print).map_err(Failure::new),
        Command::Lang { lang } => match lang::command(&equipe_providers::credentials::equipe_home(), lang.as_deref()) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                Ok(())
            }
            Err(why) => Err(Failure::new(why)),
        },
        Command::Telemetry { action } => match telemetry::command(&equipe_providers::credentials::equipe_home(), action.as_deref()) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                Ok(())
            }
            Err(why) => Err(Failure::new(why)),
        },
        Command::Attach { stdio: true, no_start } => attach::stdio(no_start).await,
        Command::Attach { stdio: false, .. } => return attach::usage(),
        Command::ReleaseNotes { version, prs, previous, out } => match release_notes(&version, &prs, previous.as_deref(), &out) {
            Ok(()) => Ok(()),
            Err(why) => Err(Failure::new(why)),
        },
        Command::Receive { name, size, kind } => {
            use equipe_core::protocol::rpc::UploadKind as K;
            let kind = match kind.as_str() {
                "image" => K::Image,
                "video" => K::Video,
                "pdf" => K::Pdf,
                _ => K::File,
            };
            let home = equipe_providers::credentials::equipe_home();
            match equipe_core::gateway::receive_upload(&home, &name, Some(kind), size, std::io::stdin().lock()) {
                Ok(path) => {
                    println!("{}", path.display());
                    Ok(())
                }
                Err(why) => Err(Failure::new(why)),
            }
        }
        Command::SendImage { host } => match clip::send_image(&host) {
            Ok(()) => {
                println!("{}", ui::out().ok_line(&t!("main.image_sent", host = host)));
                Ok(())
            }
            Err(why) => Err(Failure::new(why)),
        },
        Command::PasteSetup { remove } => {
            let ran = std::process::Command::new("sh").arg("-c").arg(clip::PASTE_SETUP).arg("sh").args(remove.then_some("--remove")).status();
            match ran {
                Ok(status) if status.success() => Ok(()),
                Ok(_) => Err(Failure::new(t!("main.paste_setup_unfinished"))),
                Err(err) => Err(Failure::new(t!("main.sh_failed", err = err))),
            }
        }
        Command::Pair | Command::Devices { .. } => {
            let said = match command {
                Command::Pair => remote::cli::pair().await,
                Command::Devices { action: Some(DevicesAction::Remove { name }) } => remote::cli::remove(&name).await,
                _ => remote::cli::list().await,
            };
            match said {
                Ok(text) => {
                    println!("{}", ui::out().ok_line(&text));
                    Ok(())
                }
                Err(why) => Err(Failure::new(why)),
            }
        }
        Command::Demo { action } => {
            let said = match action {
                DemoAction::Serve { home } => remote::link::serve_demo(remote::demo::home(home), VERSION.to_owned()).await.map(|()| String::new()),
                DemoAction::Code { home } => remote::cli::demo_code(&remote::demo::home(home)),
                DemoAction::Reset { new_code, home } => remote::cli::demo_reset(&remote::demo::home(home), new_code).await,
            };
            match said {
                Ok(text) => {
                    println!("{}", ui::out().ok_line(&text));
                    Ok(())
                }
                Err(why) => Err(Failure::new(why)),
            }
        }
        Command::Telegram { action } => {
            let home = equipe_providers::credentials::equipe_home();
            let said = match action {
                None => Ok(telegram::status(&home)),
                Some(TelegramAction::Setup) => telegram::setup(&home).await,
                Some(TelegramAction::Off) => telegram::off(&home),
            };
            match said {
                Ok(text) => {
                    println!("{}", ui::out().ok_line(&text));
                    Ok(())
                }
                Err(why) => Err(Failure::new(why)),
            }
        }
        // A member's command: the window would hold its turn until closed.
        Command::Browser { .. } if equipe_core::guard::run_by_member(std::env::var_os(equipe_core::guard::MEMBER_ENV)) => {
            eprintln!("{}", equipe_core::guard::BROWSER_REFUSED);
            return ExitCode::FAILURE;
        }
        Command::Browser { url: Some(word), value, .. } if word == "handoff" => browser_handoff(value.as_deref()),
        Command::Browser { url: Some(word), value, .. } if word == "profile" => browser_profile(value.as_deref()),
        Command::Browser { max: Some(n), .. } => match settings::browser_max(&equipe_providers::credentials::equipe_home(), n.as_deref()) {
            Ok(line) => {
                println!("  {line}");
                Ok(())
            }
            Err(why) => Err(Failure::new(why)),
        },
        Command::Browser { url, forget, .. } => sign_in(url, forget).await,
        // `delete <name>`: asked first at a terminal; through the daemon when it runs.
        Command::Squad { words, yes, purge, .. } if words.first().is_some_and(|w| w == "delete") => match words.as_slice() {
            [_, name] => match settings::delete_squad(&equipe_providers::credentials::equipe_home(), &daemon::socket(), name, yes, purge).await {
                Ok(lines) => {
                    for line in lines {
                        println!("  {line}");
                    }
                    Ok(())
                }
                Err(why) => Err(Failure::new(why)),
            },
            _ => Err(Failure::new(t!("squad.delete_usage"))),
        },
        // `autonomy …`: how far the squad's members go without you.
        Command::Squad { words, squad, .. } if words.first().is_some_and(|w| w == "autonomy") => {
            let home = equipe_providers::credentials::equipe_home();
            let cwd = std::env::current_dir().unwrap_or_default();
            let rest: Vec<&str> = words.iter().skip(1).map(String::as_str).collect();
            match home::squad_for(&home, &cwd, squad) {
                None => Err(Failure::new(t!("design.qa.no_squad"))),
                Some(current) => match autonomy::command(&home, &daemon::socket(), &current, &rest).await {
                    Ok(lines) => {
                        for line in lines {
                            println!("  {line}");
                        }
                        Ok(())
                    }
                    Err(why) => Err(Failure::new(why)),
                },
            }
        }
        Command::Squad { words, squad, dry_run, .. } => {
            let home = equipe_providers::credentials::equipe_home();
            let cwd = std::env::current_dir().unwrap_or_default();
            let current = home::squad_for(&home, &cwd, squad);
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            match settings::squad(&home, &cwd, current, &words, dry_run) {
                Ok(lines) => {
                    for line in lines {
                        println!("  {line}");
                    }
                    Ok(())
                }
                Err(why) => Err(Failure::new(why)),
            }
        }
        Command::SendApps { words, squad } => {
            let home = equipe_providers::credentials::equipe_home();
            let cwd = std::env::current_dir().unwrap_or_default();
            match home::squad_for(&home, &cwd, squad) {
                None => Err(Failure::new("No squad yet. Run equipe to start one.")),
                Some(squad) => match settings::send_apps(&home, &squad, &words.join(" ")) {
                    Ok(line) => {
                        println!("  {line}");
                        Ok(())
                    }
                    Err(why) => Err(Failure::new(why)),
                },
            }
        }
        Command::Speed { mode, per_member, per_engine, squad } => {
            let home = equipe_providers::credentials::equipe_home();
            let cwd = std::env::current_dir().unwrap_or_default();
            match home::squad_for(&home, &cwd, squad) {
                None => Err(Failure::new(t!("main.no_squad"))),
                Some(squad) => match settings::speed(&home, &daemon::socket(), &squad, mode.as_deref(), per_member, per_engine).await {
                    Ok(line) => {
                        println!("  {line}");
                        Ok(())
                    }
                    Err(why) => Err(Failure::new(why)),
                },
            }
        }
        Command::Mcp { action: Some(action), .. } => mcp_action(action).await,
        Command::Mcp { action: None, server, squad: Some(squad), member: Some(member), role: Some(role), home: Some(home), helpers, branding, qa_lite, preload, run, project } => {
            let run = run.as_deref().and_then(protocol::rpc::RunKey::parse);
            serve_mcp(&server, squad, member, role, home, McpFlags { helpers, branding, qa_lite, preload, run, project }).await
        }
        Command::Mcp { .. } => Err(Failure::new(t!("mcp.usage"))),
        // Answered in `main`, before anything starts.
        Command::Hook { .. } => Ok(()),
        Command::QuickEdit { action } => quick_edit::run(action).await.map_err(Failure::new),
        Command::Desktop { action } => desktop::run(action.map(|a| match a {
            DesktopAction::Setup { sign } => desktop::Action::Setup { sign },
            DesktopAction::Status => desktop::Action::Status,
            DesktopAction::On { member, everyone, experimental: _, squad } => desktop::Action::On { member, everyone, squad },
            DesktopAction::Off { member, everyone, squad } => desktop::Action::Off { member, everyone, squad },
            DesktopAction::Locked { state } => desktop::Action::Locked { state },
            DesktopAction::Remove => desktop::Action::Remove,
            DesktopAction::Serve { home } => desktop::Action::Serve { home },
        }))
        .await
        .map_err(Failure::new),
        Command::Home { words, squad } => {
            let home = equipe_providers::credentials::equipe_home();
            let cwd = std::env::current_dir().unwrap_or_default();
            match home::squad_for(&home, &cwd, squad) {
                None => Err(Failure::new(t!("main.no_squad"))),
                Some(squad) => {
                    let words: Vec<&str> = words.iter().map(String::as_str).collect();
                    match home::run(&home::dir(&home, &squad), &words) {
                        Ok(lines) => {
                            let p = ui::out();
                            for line in lines {
                                println!("  {line}");
                            }
                            if words.is_empty() {
                                println!("  {}", p.hint("equipe home changes · equipe home undo [n]"));
                            }
                            Ok(())
                        }
                        Err(why) => Err(Failure::new(why)),
                    }
                }
            }
        }
        Command::Memory { words, squad } => {
            let home = equipe_providers::credentials::equipe_home();
            let cwd = std::env::current_dir().unwrap_or_default();
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            match home::squad_for(&home, &cwd, squad).map(|squad| home::memory(&home::dir(&home, &squad), &words)) {
                None => Err(Failure::new(t!("main.no_squad"))),
                Some(Err(why)) => Err(Failure::new(why)),
                Some(Ok(lines)) => {
                    for line in lines {
                        println!("  {line}");
                    }
                    if words.is_empty() {
                        println!("  {}", ui::out().hint(t!("main.memory_hint")));
                    }
                    Ok(())
                }
            }
        }
        Command::Squads => {
            let p = ui::out();
            let squads = equipe_core::squads::list(&equipe_providers::credentials::equipe_home());
            println!("{}\n", p.kicker(t!("main.squads_kicker")));
            if squads.is_empty() {
                println!("{}", p.note(2, t!("main.squads_none")));
            }
            for squad in squads {
                println!("  {}  {}", p.bold(&squad.name), p.dim(&home::dir(&equipe_providers::credentials::equipe_home(), &squad.name).display().to_string()));
                for project in squad.projects {
                    println!("{}", p.row("", &format!("{}  {}", equipe_core::board::project_name(&project), p.dim(&project.display().to_string()))));
                }
            }
            Ok(())
        }
        Command::Roles => {
            let p = ui::out();
            println!("{}\n", p.kicker(t!("main.roles_kicker")));
            for role in equipe_core::ROLES {
                println!("  {}  {}", p.bold(&format!("{:<9}", role.id)), ui::wrap(crate::i18n::role_summary(&role), 13, 13, ui::width()));
                let work = if role.edits { t!("main.role_edits") } else { t!("main.role_reads") };
                let model = match role.tier {
                    Tier::Top => t!("main.tier_top"),
                    Tier::Upper => t!("main.tier_upper"),
                    Tier::Mid => t!("main.tier_mid"),
                };
                println!("{}", p.row("", &p.dim(&format!("{work} · {model}"))));
            }
            println!("  {}  {}", p.bold(&format!("{:<9}", "custom")), ui::wrap(t!("main.role_custom"), 13, 13, ui::width()));
            println!("{}", p.row("", &p.dim(t!("main.role_custom_detail"))));
            println!("\n  {}", p.hint(t!("main.roles_hint")));
            Ok(())
        }
    };

    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let p = ui::err();
            eprintln!("\n{}", p.fail_line(&failure.message));
            if let Some(next) = failure.next {
                eprintln!("  {}", p.hint(&next));
            }
            ExitCode::FAILURE
        }
    }
}

/// `equipe mcp`: a member's board tools, as a stdio MCP server. Every call goes
/// to the daemon, which decides; stdout carries only the protocol.
#[allow(clippy::too_many_arguments)]
/// How `equipe mcp` serves the board, as its flags say.
struct McpFlags {
    helpers: bool,
    branding: bool,
    qa_lite: bool,
    preload: bool,
    /// The ticket run it serves.
    run: Option<protocol::rpc::RunKey>,
    /// The lead's conversation about one project it serves (`project_sessions`).
    project: Option<String>,
}

async fn serve_mcp(server: &str, squad: String, member: String, role: String, home: std::path::PathBuf, flags: McpFlags) -> CmdResult {
    use equipe_core::mcp::{self, Step};
    let McpFlags { helpers, branding, qa_lite, preload, run, project } = flags;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

    let socket = equipe_core::gateway::socket_path(&home);
    let desktop = server == equipe_core::runtime::DESKTOP_SERVER;
    let phone = server == equipe_core::phone::SERVER;
    let (info, tools) = if desktop {
        (mcp::DESKTOP, equipe_desktop_control::tools::tools())
    } else if phone {
        (mcp::PHONE, equipe_core::phone::tools())
    } else if qa_lite {
        (mcp::BOARD, equipe_core::board::lite_tools())
    } else {
        let mut tools = equipe_core::helpers::with_board(&role, helpers);
        if branding && role == "designer" {
            tools.push(equipe_core::board::design_tools_tool());
        }
        if preload {
            equipe_core::cost_levers::mark_preloaded(&role, &mut tools);
        }
        // The lead's conversation about one project hands another project's part over, never answers it in place.
        if project.is_some() {
            tools.push(equipe_core::project_sessions::hand_over_tool());
        }
        (mcp::BOARD, tools)
    };
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    while let Ok(Some(line)) = lines.next_line().await {
        let reply = match mcp::handle_for(&info, &line, &tools, VERSION) {
            Step::Reply(reply) => reply,
            // A designer's reference tools run here, outside its engine's sandbox.
            Step::Call { id, name, arguments } if !desktop && !phone && name == equipe_core::board::DESIGN_TOOLS => {
                let result = design_taste::from_board(&socket, &home, &squad, &member, run, &arguments).await;
                mcp::call_reply(id, &capped(&home, &squad, &name, result))
            }
            // Pictures a light design QA session asks for: found by the daemon, rendered here when they must be.
            Step::Call { id, name, arguments } if qa_lite && name == equipe_core::board::QA_PICTURES => {
                let result = design_qa::pictures_from_board(&socket, &squad, &member, run, &arguments).await;
                mcp::call_reply(id, &capped(&home, &squad, &name, result))
            }
            // The design system's checks run here, outside the member's engine's sandbox.
            Step::Call { id, name, arguments } if !desktop && !phone && name == equipe_core::board::SYSTEM_TOOLS => {
                let result = design_system::from_board(&socket, &home, &squad, &member, run, &arguments).await;
                mcp::call_reply(id, &capped(&home, &squad, &name, result))
            }
            Step::Call { id, name, mut arguments } => {
                let tool = name.clone();
                // A project's conversation: every call says which project, over whatever the call itself said.
                if let (Some(project), false, false) = (&project, desktop, phone) {
                    if !arguments.is_object() {
                        arguments = serde_json::json!({});
                    }
                    arguments[equipe_core::project_sessions::PINNED_ARG] = serde_json::Value::String(project.clone());
                }
                let call = protocol::rpc::ToolCall { squad: squad.clone(), member: member.clone(), name, arguments, run };
                let result = if desktop {
                    equipe_core::gateway::call_desktop(&socket, &call).await
                } else if phone {
                    equipe_core::gateway::call_phone(&socket, &call).await
                } else {
                    equipe_core::gateway::call_tool(&socket, &call).await
                };
                let result = result.unwrap_or_else(|err| {
                    protocol::rpc::ToolResult { text: format!("equipe's daemon didn't answer: {err}"), is_error: true, image: None }
                });
                mcp::call_reply(id, &capped(&home, &squad, &tool, result))
            }
            Step::Nothing => continue,
        };
        let mut text = reply.to_string();
        text.push('\n');
        if out.write_all(text.as_bytes()).await.is_err() || out.flush().await.is_err() {
            break;
        }
    }
    Ok(())
}

/// A tool's answer as its engine gets it: one past `tool_cap::MAX_TOOL_CHARS`
/// is cut, with what to call to see the rest — unless the squad turned that off
/// (`equipe context-config --tool-caps off`). Every answer is re-read on each
/// later model call, so one huge one is paid for over and over.
fn capped(home: &std::path::Path, squad: &str, tool: &str, mut result: protocol::rpc::ToolResult) -> protocol::rpc::ToolResult {
    // Bytes are never fewer than characters: a short answer costs no look at the setting.
    if result.text.len() > equipe_core::tool_cap::MAX_TOOL_CHARS {
        let on = equipe_core::journal::Journal::for_squad(home, squad).map(|j| j.context_tool_caps()).unwrap_or(true);
        if on {
            result.text = equipe_core::tool_cap::capped(tool, &result.text);
        }
    }
    result
}

/// `equipe browser`: a browser window for the person to sign in (or sign up)
/// where the squad should work. What they sign in to is kept as Playwright
/// storage state; members start their own browsers from it.
/// `equipe browser handoff [panel|window]`: where a member's sign-in opens.
fn browser_handoff(value: Option<&str>) -> CmdResult {
    use equipe_core::window_handoff::{self as handoff, Mode};
    let home = equipe_providers::credentials::equipe_home();
    let line = match value {
        None => match handoff::mode(&home, handoff::default_mode()) {
            Mode::Window => t!("main.browser_handoff_window"),
            Mode::Panel => t!("main.browser_handoff_panel"),
        },
        Some(word) => {
            let Some(mode) = Mode::parse(word) else { return Err(Failure::new(t!("main.browser_handoff_usage"))) };
            handoff::set_mode(&home, mode).map_err(|err| Failure::new(err.to_string()))?;
            match mode {
                Mode::Window => t!("main.browser_handoff_set_window"),
                Mode::Panel => t!("main.browser_handoff_set_panel"),
            }
        }
    };
    println!("  {line}");
    Ok(())
}

/// `equipe browser profile [<name>]`: the Chrome profiles of equipe's
/// browser, the Google account signed in to each (masked) and the one members
/// work in; with a name, members work in that one from the browser's next start.
fn browser_profile(value: Option<&str>) -> CmdResult {
    use equipe_core::browser;
    let home = equipe_providers::credentials::equipe_home();
    let dir = browser::host_profile(&home);
    if let Some(name) = value {
        browser::choose_chrome_profile(&dir, name).map_err(Failure::new)?;
        println!("  {}", t!("main.browser_profile_set", profile = name));
        return Ok(());
    }
    let profiles = browser::chrome_profiles(&dir);
    if profiles.is_empty() {
        println!("  {}", t!("main.browser_profile_none"));
        return Ok(());
    }
    let pinned = browser::pinned_profile(&dir);
    for p in profiles {
        let mark = if p.dir == pinned { "▸" } else { " " };
        let account = p.account.unwrap_or_else(|| t!("main.browser_profile_no_account").to_owned());
        let managed = if p.managed { format!(" · {}", t!("main.browser_profile_managed")) } else { String::new() };
        println!("  {mark} {} — {account}{managed}", p.dir);
    }
    Ok(())
}

async fn sign_in(url: Option<String>, forget: bool) -> CmdResult {
    use equipe_core::browser;
    let p = ui::out();
    let home = equipe_providers::credentials::equipe_home();
    let state = browser::state_file(&home);
    if forget {
        let _ = std::fs::remove_file(&state);
        println!("{}", p.ok_line(t!("main.browser_forgot")));
        return Ok(());
    }
    // Members share one Chrome, run by the daemon: the person signs in there,
    // once — Google too — and every member works signed in.
    // The same way in as the app's "Sign in to a site": the daemon opens the page where the person is.
    let target = url.as_deref().map(|u| equipe_core::signin::resolve(u).unwrap_or_else(|| u.to_owned())).unwrap_or_else(start_page);
    if daemon::ensure_running().await.is_ok()
        && let Some(opened) = equipe_core::gateway::sign_in(&daemon::socket(), &target).await.unwrap_or(None)
    {
        println!("{}\n", p.kicker(t!("main.browser_kicker")));
        if opened.window {
            println!("{}", p.note(2, t!("main.browser_chrome_1")));
            println!("{}", p.note(2, t!("main.browser_chrome_2")));
            println!("{}", p.note(2, t!("main.browser_chrome_3")));
            if std::env::var_os("SSH_CONNECTION").is_some() {
                println!("\n{}", p.note(2, t!("main.browser_ssh_chrome")));
            }
        } else {
            println!("{}", p.note(2, t!("main.browser_panel_1")));
            println!("{}", p.note(2, t!("main.browser_panel_2")));
        }
        return Ok(());
    }
    let npx = browser::find_npx().ok_or_else(|| Failure::new(t!("main.no_node")).next("brew install node"))?;
    let dir = state.parent().expect("the state file has a folder");
    std::fs::create_dir_all(dir).map_err(|err| Failure::new(t!("main.mkdir_failed", dir = dir.display(), err = err)))?;
    let _ = std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));

    println!("{}\n", p.kicker(t!("main.browser_kicker")));
    println!("{}", p.note(2, t!("main.browser_open_1")));
    println!("{}", p.note(2, t!("main.browser_open_2")));
    println!("{}", p.note(2, t!("main.browser_open_3")));
    println!("{}", p.note(2, t!("main.browser_open_4")));
    println!("{}", p.note(2, t!("main.browser_open_5")));
    if std::env::var_os("SSH_CONNECTION").is_some() {
        println!("\n{}", p.note(2, t!("main.browser_ssh")));
    }
    // Chrome as an ordinary browser, not an automated one: Google refuses to sign
    // anyone in to the latter.
    let mut open = std::process::Command::new(npx);
    open.args(["-y", "-p", browser::PLAYWRIGHT_PACKAGE, "node"])
        .arg(browser::sign_in_script(&home))
        .arg(&state)
        .arg(target);
    let status = open.status().map_err(|err| Failure::new(t!("main.browser_open_failed", err = err)))?;
    let _ = std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    if !status.success() {
        return Err(Failure::new(t!("main.browser_error")).next("equipe browser"));
    }
    let sites = browser::sites(&std::fs::read_to_string(&state).unwrap_or_default());
    println!();
    if sites.is_empty() {
        println!("{}", p.note(2, t!("main.browser_nothing")));
    } else {
        println!("{}", p.ok_line(&t!("main.browser_sites", sites = sites.join(", "))));
        println!("{}", p.note(2, t!("main.browser_forget_hint")));
    }
    Ok(())
}

/// The page the sign-in window opens on: a few sites squads often need.
fn start_page() -> String {
    let sites = equipe_core::signin::COMMON_SITES;
    let links: String = sites.iter().map(|(name, url)| format!("<li><a href='{url}'>{name}</a></li>")).collect();
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>equipe · {title}</title>\
<body style='font:16px -apple-system,system-ui,sans-serif;max-width:560px;margin:64px auto;line-height:1.6;color:#111'>\
<h1 style='font-size:22px'>equipe<span style='color:#8f9aa8'>.</span> {heading}</h1>\
<p>{intro}</p><ul>{links}</ul><p style='color:#666'>{members}</p><p style='color:#666'>{google}</p>",
        title = t!("main.page_title"),
        heading = t!("main.page_heading"),
        intro = t!("main.page_intro"),
        members = t!("main.page_members"),
        google = t!("main.page_google"),
    );
    let encoded: String = html
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b".-_~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    format!("data:text/html,{encoded}")
}

/// Where every release's install script lives; it also updates.
const INSTALL_SCRIPT: &str = "https://github.com/equipe-labs/equipe/releases/latest/download/install.sh";

/// `equipe update`: the latest release over this binary, by the same script
/// that installs it. Homebrew installs are pointed back to Homebrew.
async fn update() -> CmdResult {
    let p = ui::out();
    let exe = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .map_err(|err| Failure::new(t!("main.where_installed_err", err = err)))?;
    if update_by_homebrew(&exe) {
        println!("{}", p.note(0, t!("main.homebrew")));
        println!("  {}", p.hint("brew upgrade equipe"));
        return Ok(());
    }
    let dir = exe.parent().ok_or_else(|| Failure::new(t!("main.where_installed")))?;
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("curl -fsSL {INSTALL_SCRIPT} | sh"))
        .env("EQUIPE_INSTALL_DIR", dir)
        .env("EQUIPE_NO_MODIFY_PATH", "1")
        .status()
        .map_err(|err| Failure::new(t!("main.installer_failed", err = err)))?;
    if status.success() {
        // The squad keeps running the old build until the daemon restarts.
        if equipe_core::gateway::is_running(&daemon::socket()).await {
            println!("{}", p.note(2, t!("main.old_build")));
            println!("  {}", p.hint("equipe daemon restart --when-idle"));
        }
        Ok(())
    } else {
        Err(Failure::new(t!("main.update_failed")).next(format!("curl -fsSL {INSTALL_SCRIPT} | sh")))
    }
}

fn update_by_homebrew(exe: &std::path::Path) -> bool {
    let path = exe.to_string_lossy();
    path.contains("/Cellar/") || path.contains("/homebrew/") || path.contains("/linuxbrew/")
}

/// Wait until the daemon is between turns everywhere — a restart then cuts
/// no one off. Says once who it waits for, and again when that changes.
async fn wait_until_idle(p: &ui::Painter) -> CmdResult {
    let mut said = None;
    loop {
        // A daemon that doesn't answer has nothing under way worth waiting for.
        let Ok(busy) = tokio::time::timeout(daemon::ANSWER_WAIT, equipe_core::gateway::busy(&daemon::socket())).await else {
            return Ok(());
        };
        let busy = busy.map_err(|err| Failure::new(err.to_string()))?;
        let Some(busy) = busy.filter(|b| !b.idle()) else {
            return Ok(());
        };
        let mut waiting = busy.working.clone();
        if busy.approvals > 0 {
            waiting.push(if busy.approvals == 1 {
                t!("main.requests_for_you_one", n = busy.approvals)
            } else {
                t!("main.requests_for_you_many", n = busy.approvals)
            });
        }
        let line = t!("main.waiting_for", who = waiting.join(", "));
        if said.as_ref() != Some(&line) {
            println!("{}", p.note(0, &line));
            said = Some(line);
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn daemon_command(action: DaemonAction) -> CmdResult {
    let p = ui::out();
    match action {
        DaemonAction::Run => daemon::run_foreground()
            .await
            .map_err(|err| Failure::new(t!("main.daemon_stopped_err", err = err))),
        DaemonAction::Start => match daemon::ensure_running().await {
            Ok(true) => {
                println!("{}", p.ok_line(t!("main.daemon_started")));
                Ok(())
            }
            Ok(false) => {
                println!("{}", p.ok_line(t!("main.daemon_already")));
                Ok(())
            }
            Err(err) => Err(Failure::new(err.to_string())),
        },
        DaemonAction::Stop => match daemon::stop().await {
            Ok(daemon::Stopped::Asked) => {
                println!("{}", p.ok_line(t!("main.daemon_stopped")));
                Ok(())
            }
            Ok(daemon::Stopped::Ended(pid)) => {
                println!("{}", p.ok_line(&t!("main.daemon_ended", pid = pid)));
                Ok(())
            }
            Ok(daemon::Stopped::None) => {
                println!("{}", p.note(0, t!("main.daemon_none")));
                Ok(())
            }
            Err(err) => Err(Failure::new(err.to_string())),
        },
        DaemonAction::Restart { when_idle } => {
            if when_idle {
                wait_until_idle(&p).await?;
            }
            let restarted = daemon::restart(|pid| println!("{}", p.note(0, &t!("main.daemon_ended", pid = pid))))
                .await
                .map_err(|err| Failure::new(err.to_string()))?;
            println!("{}", p.ok_line(t!("main.daemon_restarted")));
            match restarted {
                daemon::Restarted::Service(up) => {
                    let reloaded = match up.reloaded {
                        None => None,
                        Some(launchd::Why::Changed) => Some(t!("main.service_reloaded_changed")),
                        Some(launchd::Why::Refused) => Some(t!("main.service_reloaded_refused")),
                        Some(launchd::Why::NotLoaded | launchd::Why::Elsewhere) => Some(t!("main.service_reloaded")),
                    };
                    if let Some(words) = reloaded {
                        println!("{}", p.note(2, words));
                    }
                }
                daemon::Restarted::Alone => println!("{}", p.note(2, t!("main.restarted_alone"))),
            }
            // What the new daemon says of itself: bound to an SSH connection, or the Keychain closed to it.
            show_whereabouts(&p, &daemon::whereabouts().await);
            Ok(())
        }
        DaemonAction::Install => {
            if !daemon::own_home() {
                return Err(Failure::new(t!("main.service_own_home_only")));
            }
            let exe = std::env::current_exe().map_err(|err| Failure::new(err.to_string()))?;
            // The service takes over from a daemon already running — between turns.
            wait_until_idle(&p).await?;
            let _ = daemon::stop().await;
            daemon::service::install(&exe, &daemon::log_path()).await.map_err(|err| Failure::new(err.to_string()))?;
            for _ in 0..100 {
                if equipe_core::gateway::is_running(&daemon::socket()).await {
                    println!("{}", p.ok_line(t!("main.service_installed")));
                    println!("{}", p.note(2, t!("main.service_uninstall_hint")));
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(Failure::new(t!("main.service_no_answer")).next(format!("tail {}", daemon::log_path().display())))
        }
        DaemonAction::Uninstall => {
            if !daemon::own_home() {
                return Err(Failure::new(t!("main.service_own_home_only")));
            }
            if daemon::service::uninstall().map_err(|err| Failure::new(err.to_string()))? {
                println!("{}", p.ok_line(t!("main.service_removed")));
            } else {
                println!("{}", p.note(0, t!("main.service_none")));
            }
            Ok(())
        }
        DaemonAction::Status => {
            // Never waits for good: a daemon that takes the connection but answers
            // nothing is said to be so, with the way out.
            let answer = daemon::ask().await;
            let busy = match answer {
                daemon::Answer::NotRunning => {
                    println!("{}", p.note(0, t!("main.daemon_not_running")));
                    return Ok(());
                }
                daemon::Answer::Silent => {
                    let secs = daemon::ANSWER_WAIT.as_secs();
                    return Err(Failure::new(t!("main.daemon_silent", secs = secs)).next("equipe daemon restart"));
                }
                daemon::Answer::Busy(busy) => busy,
            };
            println!("{}", p.ok_line(t!("main.daemon_running")));
            println!("{}", p.row(t!("main.row_socket"), &daemon::socket().display().to_string()));
            show_whereabouts(&p, &daemon::whereabouts().await);
            if let Some(stall) = &busy.stalled {
                let since = equipe_core::watchdog::clock(stall.since);
                println!("{}", p.row(t!("main.row_stalled"), &t!("main.stalled_since", since = since, doing = stall.doing, secs = stall.secs)));
                println!("{}", p.note(2, t!("main.stalled_hint")));
                return Ok(());
            }
            let working = if busy.working.is_empty() { t!("main.nobody_working").to_owned() } else { busy.working.join(", ") };
            println!("{}", p.row(t!("main.row_working"), &working));
            println!("{}", p.row(t!("main.row_screen"), &equipe_core::i18n::label::desktop(crate::i18n::lang(), &busy.desktop, None).unwrap_or_else(|| t!("main.screen_free").into())));
            Ok(())
        }
    }
}

/// How the daemon runs — its login service's, or on its own (from an SSH
/// connection, which the Keychain is closed to) — the login service's last
/// exit when it wasn't clean, and the session it runs in, as it tells it;
/// and what to do when Claude members couldn't sign in so.
fn show_whereabouts(p: &ui::Painter, w: &daemon::Whereabouts) {
    use daemon::HowRuns;
    let how = match w.how {
        HowRuns::Trial => t!("main.runs_as_trial", mins = daemon::TRIAL_IDLE.as_secs() / 60),
        HowRuns::Service => t!("main.runs_as_service").to_owned(),
        HowRuns::Alone { ssh: true, .. } => t!("main.runs_alone_ssh").to_owned(),
        HowRuns::Alone { ssh: false, beside: true } => t!("main.runs_alone_beside").to_owned(),
        HowRuns::Alone { ssh: false, beside: false } => t!("main.runs_on_demand").to_owned(),
    };
    println!("{}", p.row(t!("main.row_runs_as"), &how));
    if let Some(code) = w.last_exit {
        let exit = if code == launchd::EX_CONFIG { t!("main.last_exit_refused").to_owned() } else { code.to_string() };
        println!("{}", p.row(t!("main.row_last_exit"), &exit));
    }
    let runs = w.runs.as_ref();
    if let Some(inside) = runs.and_then(|r| r.login_session) {
        let mut session = vec![if inside { t!("main.session_inside") } else { t!("main.session_outside") }];
        match runs.and_then(|r| r.keychain) {
            Some(true) => session.push(t!("main.keychain_open")),
            Some(false) => session.push(t!("main.keychain_locked")),
            None => {}
        }
        println!("{}", p.row(t!("main.row_session"), &session.join(" · ")));
    }
    let note = match w.how {
        HowRuns::Alone { ssh: true, beside: true } => Some(t!("main.alone_ssh_restart")),
        HowRuns::Alone { ssh: true, beside: false } => Some(t!("main.alone_ssh_install")),
        _ if runs.and_then(|r| r.login_session) == Some(false) => Some(t!("main.outside_login")),
        _ if runs.and_then(|r| r.keychain) == Some(false) => Some(t!("main.keychain_locked_note")),
        _ => None,
    };
    if let Some(note) = note {
        println!("{}", p.note(2, note));
    }
}

/// What went wrong, and the command that fixes it when there is one.
/// `equipe mcp …`: the squad's outside MCP servers.
#[derive(Subcommand)]
enum McpAction {
    /// Connect a server: a catalog name (`mobbin`), a name and its https
    /// address, or a local server with --stdio -- <command> [args]
    Add {
        /// Its name (`mobbin`, or one of your own: letters, digits, `-`, `_`)
        name: String,
        /// Its https address (left out for a catalog service)
        url: Option<String>,
        /// A local server: a command on this machine speaking MCP over stdio,
        /// given after `--`. Each member's engine runs it in the member's own
        /// environment (equipe adds no credential to it)
        #[arg(long, requires = "command", conflicts_with_all = ["url", "sse", "engine_signin"])]
        stdio: bool,
        /// The local server's command and its arguments (with --stdio)
        #[arg(last = true, requires = "stdio")]
        command: Vec<String>,
        /// The roles whose members get it, comma-separated (default: the catalog's, else every member)
        #[arg(long, value_delimiter = ',')]
        roles: Vec<String>,
        /// It speaks server-sent events rather than streamable HTTP
        #[arg(long)]
        sse: bool,
        /// Let each engine sign in itself (`claude mcp login`, `codex mcp login`)
        /// instead of equipe: only for a server that won't let other apps sign in
        #[arg(long)]
        engine_signin: bool,
        /// The squad (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
    },
    /// The squad's servers, and where each stands on each engine here
    List {
        /// Don't ask the engines where each stands
        #[arg(long)]
        no_check: bool,
        /// The squad (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
    },
    /// Take a server off the squad
    Remove {
        name: String,
        /// The squad (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
    },
    /// equipe's proxy for one server, as a member's engine runs it (stdio MCP;
    /// the daemon adds the credential)
    #[command(hide = true)]
    Proxy {
        #[arg(long)]
        squad: String,
        #[arg(long)]
        server: String,
        #[arg(long)]
        member: String,
        #[arg(long)]
        home: std::path::PathBuf,
    },
    /// Sign in to a server: equipe's own sign-in (the page opens here), or —
    /// for one connected with --engine-signin — the engine's own
    Login {
        name: String,
        /// `claude` or `codex` (default: Claude Code when it is installed)
        #[arg(long)]
        engine: Option<String>,
        /// The squad (default: the one this folder belongs to, else your first)
        #[arg(long)]
        squad: Option<String>,
    },
}

async fn mcp_action(action: McpAction) -> Result<(), Failure> {
    // The proxy speaks MCP on its standard streams: nothing else is printed.
    if let McpAction::Proxy { squad, server, member, home } = &action {
        return mcp_servers::proxy(home, squad, server, member).await.map_err(Failure::new);
    }
    let home = equipe_providers::credentials::equipe_home();
    let cwd = std::env::current_dir().unwrap_or_default();
    let named = match &action {
        McpAction::Add { squad, .. } | McpAction::List { squad, .. } | McpAction::Remove { squad, .. } | McpAction::Login { squad, .. } => squad.clone(),
        McpAction::Proxy { .. } => None,
    };
    let Some(squad) = home::squad_for(&home, &cwd, named) else {
        return Err(Failure::new(t!("main.no_squad")));
    };
    let socket = daemon::socket();
    let lines = match action {
        McpAction::Add { name, roles, stdio: true, command, .. } => mcp_servers::add_stdio(&home, &socket, &squad, &name, &command, &roles).await,
        McpAction::Add { name, url, roles, sse, engine_signin, .. } => mcp_servers::add(&home, &socket, &squad, &name, url.as_deref(), &roles, sse, engine_signin).await,
        McpAction::List { no_check, .. } => mcp_servers::list(&home, &socket, &squad, !no_check).await,
        McpAction::Proxy { .. } => Ok(Vec::new()),
        McpAction::Remove { name, .. } => mcp_servers::remove(&home, &socket, &squad, &name).await.map(|l| vec![l]),
        McpAction::Login { name, engine, .. } => mcp_servers::login(&home, &socket, &squad, &name, engine.as_deref()).await.map(|l| vec![l]),
    }
    .map_err(Failure::new)?;
    for line in lines {
        println!("  {line}");
    }
    Ok(())
}

struct Failure {
    message: String,
    next: Option<String>,
}

impl Failure {
    fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), next: None }
    }

    fn next(mut self, command: impl Into<String>) -> Self {
        self.next = Some(command.into());
        self
    }
}

impl From<equipe_providers::Error> for Failure {
    fn from(err: equipe_providers::Error) -> Self {
        let next = matches!(err, equipe_providers::Error::Unauthorized { .. }).then(|| "equipe login codex".to_owned());
        Failure { message: err.to_string(), next }
    }
}

type CmdResult = Result<(), Failure>;

struct App {
    store: CredentialStore,
    client: reqwest::Client,
}

impl App {
    // ── login ──

    async fn login(&self, engine: Option<Engine>, timeout: u64, no_browser: bool, again: bool) -> CmdResult {
        let p = ui::out();
        // Named engine: that one. No name, in a terminal: let the user choose.
        // No name and no terminal (scripts): every engine that isn't ready.
        let (engines, chosen) = match engine {
            Some(engine) => (vec![engine], false),
            None if ui::interactive() => match self.pick_engine().await {
                Some(engine) => (vec![engine], true),
                None => {
                    println!("{}", p.note(0, t!("main.cancelled")));
                    return Ok(());
                }
            },
            None => (vec![Engine::Codex, Engine::Claude], false),
        };
        for (i, engine) in engines.into_iter().enumerate() {
            if i > 0 {
                println!();
            }
            match engine {
                Engine::Codex if codex_app::find(codex_app::DEFAULT_BINARY).is_some() => match codex_app::login_status(codex_app::DEFAULT_BINARY).await {
                    Ok(Some(sign_in)) if sign_in.signed_in() && !again && !chosen => {
                        println!("{}", p.ok_line(&t!("main.codex_cli_already", how = describe_codex_login(sign_in))));
                        println!("{}", p.note(2, t!("main.codex_again")));
                    }
                    _ => self.login_codex_cli().await?,
                },
                Engine::Codex => match self.store.load("openai") {
                    Ok(Some(cred)) if !again && !chosen => {
                        let account = cred.account_id.map(|a| format!(" · {a}")).unwrap_or_default();
                        println!("{}", p.ok_line(&t!("main.codex_already", account = account)));
                        println!("{}", p.note(2, t!("main.codex_again")));
                    }
                    _ => self.login_codex(timeout, no_browser).await?,
                },
                Engine::Claude => match claude_code::auth_status(claude_code::DEFAULT_BINARY).await {
                    Ok(Some(status)) if status.logged_in && !again => {
                        println!("{}", p.ok_line(&t!("main.claude_already", how = describe_claude_login(&status))));
                        println!("{}", p.note(2, t!("main.claude_again")));
                    }
                    _ => self.login_claude().await?,
                },
            }
        }
        Ok(())
    }

    /// Ask which engine to sign in to, showing where each one stands.
    async fn pick_engine(&self) -> Option<Engine> {
        let codex_ready = match codex_app::login_status(codex_app::DEFAULT_BINARY).await {
            Ok(Some(sign_in)) => sign_in.signed_in(),
            _ => matches!(self.store.load("openai"), Ok(Some(_))),
        };
        let claude = claude_code::auth_status(claude_code::DEFAULT_BINARY).await.ok().flatten();
        let claude_ready = claude.as_ref().is_some_and(|s| s.logged_in);

        // One column per fact — engine, state, plan — so the rows compare at a glance.
        let e = ui::err();
        let state = |ready: bool, missing: &str| {
            if ready {
                format!("{} {}", e.accent("✓"), ui::pad(t!("main.signed_in"), 15))
            } else {
                format!("{} {}", e.dim("○"), ui::pad(missing, 15))
            }
        };
        let claude_plan = match &claude {
            Some(s) if s.logged_in => plan_label(s),
            _ => t!("main.your_claude").to_owned(),
        };
        let items = [
            format!("{:<13}{}{}", "codex", state(codex_ready, t!("main.not_signed_in")), e.dim(t!("main.chatgpt_plan"))),
            format!(
                "{:<13}{}{}",
                "claude code",
                state(claude_ready, if claude.is_none() { t!("main.not_installed") } else { t!("main.not_signed_in") }),
                e.dim(&claude_plan)
            ),
        ];
        // Start on the first engine that still needs a sign-in.
        let default = if !codex_ready { 0 } else if !claude_ready { 1 } else { 0 };

        eprintln!("{}  {}\n", e.wordmark(), e.dim(t!("main.sign_in")));
        let picked = dialoguer::Select::with_theme(&*ui::select_theme())
            .with_prompt(t!("main.which_engine"))
            .items(&items)
            .default(default)
            .interact_opt()
            .ok()
            .flatten()?;
        eprintln!();
        Some(if picked == 0 { Engine::Codex } else { Engine::Claude })
    }

    /// Forget the Codex credential equipe holds. Claude Code's login is not equipe's.
    fn logout(&self) -> CmdResult {
        let p = ui::out();
        let path = self.store.path("openai");
        match self.store.remove("openai") {
            Ok(true) => println!("{}", p.ok_line(t!("main.codex_signed_out"))),
            Ok(false) => println!("{}", p.note(0, t!("main.codex_wasnt_signed_in"))),
            Err(err) => return Err(Failure::new(t!("main.remove_failed", path = path.display(), err = err))),
        }
        println!("{}", p.note(2, t!("main.claude_own_login")));
        println!("\n  {}", p.hint("equipe login codex"));
        Ok(())
    }

    async fn login_codex(&self, timeout_min: u64, no_browser: bool) -> CmdResult {
        let p = ui::out();
        println!("{}  {}\n", p.wordmark(), p.dim(&format!("{} · codex", t!("main.sign_in"))));
        println!("{}", p.para(0, t!("main.codex_intro")));
        println!("{}\n", p.note(0, t!("main.codex_identity")));

        let options = login::LoginOptions {
            timeout: Duration::from_secs(timeout_min * 60),
            open_browser: !no_browser,
        };
        // The link is the fallback for every way a browser can fail to show up,
        // including "opened" in a window the user can't see. Pressing Enter prints it.
        let link: Arc<Mutex<Option<String>>> = Arc::default();
        if std::io::stdin().is_terminal() {
            let link = Arc::clone(&link);
            // A plain thread: a pending stdin read must not hold up process exit.
            std::thread::spawn(move || {
                let mut line = String::new();
                if std::io::stdin().read_line(&mut line).is_ok()
                    && let Some(url) = link.lock().ok().and_then(|l| l.clone())
                {
                    println!("\n{url}\n");
                }
            });
        }
        let cred = login::login(&self.client, &self.store, options, |url, opened| {
            if let Ok(mut slot) = link.lock() {
                *slot = Some(url.to_owned());
            }
            match opened {
                Ok(()) => {
                    println!("{}", p.ok_line(t!("main.signin_opened")));
                    println!("{}", p.note(2, t!("main.signin_not_there")));
                }
                Err(reason) => {
                    if !no_browser {
                        println!("{}", p.fail_line(&t!("main.no_browser", reason = reason)));
                    }
                    // Alone on its line and unindented, so it copies cleanly.
                    println!("{}\n", t!("main.open_link"));
                    println!("{url}\n");
                }
            }
            println!("\n{}", p.note(0, &t!("main.waiting_browser", minutes = timeout_min)));
        })
        .await
        .map_err(|err| {
            let retry = if matches!(err, equipe_providers::Error::LoginTimeout) {
                format!("equipe login codex --timeout {}", timeout_min * 2)
            } else {
                "equipe login codex".into()
            };
            Failure::new(t!("main.signin_incomplete", err = err)).next(retry)
        })?;

        let account = cred.account_id.as_deref().map(|a| format!(" · {a}")).unwrap_or_default();
        println!("\n{}", p.ok_line(&t!("main.signed_in_chatgpt", account = account)));
        println!("{}", p.row(t!("main.row_saved"), &self.store.path("openai").display().to_string()));
        println!("\n  {}", p.hint("equipe try \"hello\""));
        Ok(())
    }

    /// Sign the person's own Codex CLI in: `codex login`, in their hands. equipe
    /// never sees the token.
    async fn login_codex_cli(&self) -> CmdResult {
        let p = ui::out();
        println!("{}  {}\n", p.wordmark(), p.dim(&format!("{} · codex", t!("main.sign_in"))));
        println!("{}\n", p.para(0, t!("main.codex_cli_intro")));
        let status = tokio::process::Command::new(codex_app::DEFAULT_BINARY)
            .arg("login")
            .status()
            .await
            .map_err(|err| Failure::new(err.to_string()).next("equipe status"))?;
        if !status.success() {
            return Err(Failure::new(t!("main.codex_cli_incomplete")).next("codex login"));
        }
        println!();
        self.codex_section(&ui::out()).await;
        Ok(())
    }

    async fn login_claude(&self) -> CmdResult {
        let p = ui::out();
        println!("{}  {}\n", p.wordmark(), p.dim(&format!("{} · claude code", t!("main.sign_in"))));
        println!("{}", p.para(0, t!("main.claude_intro")));
        println!("{}\n", p.note(0, t!("main.claude_identity")));

        let status = tokio::process::Command::new(claude_code::DEFAULT_BINARY)
            .args(["auth", "login"])
            .status()
            .await
            .map_err(|_| claude_missing())?;
        if !status.success() {
            return Err(Failure::new(t!("main.claude_incomplete")).next("claude auth login"));
        }
        println!();
        self.claude_section(&ui::out()).await;
        Ok(())
    }

    // ── status ──

    async fn status(&self) -> CmdResult {
        let p = ui::out();
        println!("{}  {}\n", p.wordmark(), p.dim(&format!("v{VERSION}")));
        let codex_ready = self.codex_section(&p).await;
        println!();
        let claude_ready = self.claude_section(&p).await;
        println!();
        let nebius_ready = nebius_section(&p);

        let ready: Vec<_> = [(codex_ready, "codex"), (claude_ready, "claude"), (nebius_ready, "nemotron")]
            .into_iter()
            .filter_map(|(ok, name)| ok.then_some(name))
            .collect();
        println!();
        if ready.is_empty() {
            return Err(Failure::new(t!("main.no_engine_ready")).next("equipe login codex"));
        }
        println!("{}", p.row(t!("main.row_ready"), &p.bold(&ready.join(" · "))));
        // The Mac's screen, when a member has it, waits for it, or the person took it back.
        if let Ok(Some(busy)) = equipe_core::gateway::busy(&daemon::socket()).await
            && let Some(desktop) = equipe_core::i18n::label::desktop(crate::i18n::lang(), &busy.desktop, None)
        {
            println!("{}", p.row(t!("main.row_screen"), &desktop));
        }
        Ok(())
    }

    /// Prints the Codex section; returns whether Codex is usable. Which path
    /// equipe takes: the person's own Codex CLI (`codex app-server`), or —
    /// without it — equipe's own sign-in, which only answers.
    async fn codex_section(&self, p: &ui::Painter) -> bool {
        let binary = codex_app::DEFAULT_BINARY;
        let Some(path) = codex_app::find(binary) else {
            return self.codex_fallback_section(p).await;
        };
        println!("{}", p.section("codex", t!("main.codex_cli_section")));
        println!("{}", p.row(t!("main.row_path"), &t!("main.codex_path_cli", binary = path.display())));
        match codex_app::login_status(binary).await {
            Ok(Some(sign_in)) if sign_in.signed_in() => println!("{}", p.row(t!("main.row_login"), &p.ok(&describe_codex_login(sign_in)))),
            Ok(_) => {
                println!("{}", p.row(t!("main.row_login"), &p.fail(t!("main.codex_cli_signed_out"))));
                println!("{}", p.row("", &p.hint("equipe login codex")));
                return false;
            }
            Err(err) => {
                println!("{}", p.row(t!("main.row_login"), &p.fail(&err.to_string())));
                return false;
            }
        }
        let cwd = std::env::temp_dir();
        match codex_app::list_models(binary, &cwd).await {
            Ok(models) => {
                let shown = models.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                let more = if models.len() > 4 { ", …" } else { "" };
                println!("{}", p.row(t!("main.row_backend"), &p.ok(&t!("main.models", count = models.len(), list = p.dim(&format!("{shown}{more}"))))));
            }
            Err(err) => {
                println!("{}", p.row(t!("main.row_backend"), &p.fail(&err.to_string())));
                return false;
            }
        }
        // The plan's usage, its windows by their length (a Pro plan has no five-hour one).
        if let Ok(limits) = codex_app::read_limits(binary, &cwd).await {
            let windows: Vec<String> = limits
                .windows
                .iter()
                .map(|w| {
                    let span = match w.minutes {
                        Some(m) if m % 1440 == 0 => format!("{}d", m / 1440),
                        Some(m) if m % 60 == 0 => format!("{}h", m / 60),
                        Some(m) => format!("{m}m"),
                        None => "?".into(),
                    };
                    format!("{span} {}%", w.used_percent.round())
                })
                .collect();
            let plan = limits.plan_type.clone().unwrap_or_default();
            println!("{}", p.row(t!("main.row_usage"), &[plan, windows.join(" · ")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")));
        }
        true
    }

    /// The fallback without the Codex CLI: equipe's own sign-in, no tools.
    async fn codex_fallback_section(&self, p: &ui::Painter) -> bool {
        println!("{}", p.section("codex", t!("main.codex_section")));
        println!("{}", p.row(t!("main.row_path"), &p.dim(t!("main.codex_path_fallback"))));
        let cred = match self.codex_credentials().await {
            Ok(cred) => cred,
            Err(failure) => {
                println!("{}", p.row(t!("main.row_login"), &p.fail(&failure.message)));
                if let Some(next) = failure.next {
                    println!("{}", p.row("", &p.hint(&next)));
                }
                return false;
            }
        };
        if let Some(account) = &cred.account_id {
            println!("{}", p.row(t!("main.row_account"), account));
        }
        if let Some(residency) = &cred.residency {
            println!("{}", p.row(t!("main.row_residency"), residency));
        }
        if let Some(exp) = cred.expires {
            let left = (exp - now_secs()) / 60;
            println!("{}", p.row(t!("main.row_token"), &t!("main.token_left", minutes = left)));
        }
        match codex::list_models(&self.client, &cred, VERSION).await {
            Ok(models) => {
                let shown = models.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                let more = if models.len() > 4 { ", …" } else { "" };
                println!("{}", p.row(t!("main.row_backend"), &p.ok(&t!("main.models", count = models.len(), list = p.dim(&format!("{shown}{more}"))))));
                true
            }
            Err(err) => {
                println!("{}", p.row(t!("main.row_backend"), &p.fail(&err.to_string())));
                false
            }
        }
    }

    /// Prints the Claude Code section; returns whether Claude Code is usable.
    async fn claude_section(&self, p: &ui::Painter) -> bool {
        println!("{}", p.section("claude code", t!("main.claude_section")));
        match claude_code::auth_status(claude_code::DEFAULT_BINARY).await {
            Ok(Some(status)) if status.logged_in => {
                println!("{}", p.row(t!("main.row_login"), &p.ok(&describe_claude_login(&status))));
                true
            }
            Ok(Some(_)) => {
                println!("{}", p.row(t!("main.row_login"), &p.fail(t!("main.not_signed_in"))));
                println!("{}", p.row("", &p.hint("equipe login claude")));
                false
            }
            Ok(None) => {
                println!("{}", p.row(t!("main.row_install"), &p.fail(t!("main.claude_not_on_path"))));
                println!("{}", p.row("", &p.dim(t!("main.install_claude"))));
                false
            }
            Err(err) => {
                println!("{}", p.row(t!("main.row_login"), &p.fail(&err.to_string())));
                false
            }
        }
    }

    /// Load the Codex login and refresh it if stale.
    async fn codex_credentials(&self) -> Result<Credentials, Failure> {
        let path = self.store.path("openai");
        let cred = self
            .store
            .load("openai")
            .map_err(|err| Failure::new(t!("main.read_failed", path = path.display(), err = err)).next("equipe login codex"))?
            .filter(|c| c.method == AuthMethod::OauthSubscription)
            .ok_or_else(|| Failure::new(t!("main.not_signed_in")).next("equipe login codex"))?;
        codex::ensure_fresh(&self.client, &self.store, cred)
            .await
            .map_err(|err| Failure::new(t!("main.refresh_failed", err = err)).next("equipe login codex"))
    }

    // ── try ──

    /// One turn, as a client of the runtime: send commands, render events.
    async fn run_try(&self, prompt: &str, engine: Option<Engine>, model: Option<&str>, edit: bool) -> CmdResult {
        if prompt.trim().is_empty() {
            return Err(Failure::new(t!("main.try_needs_prompt")).next("equipe try \"summarize this repo\""));
        }
        let cwd = std::env::current_dir().map_err(|err| Failure::new(err.to_string()))?;
        let access = if edit { protocol::Access::EditFiles } else { protocol::Access::ReadOnly };
        // Nothing named: the first engine ready — for an edit, Claude Code first.
        let engine = engine.map(protocol::Engine::from);

        let (core, mut events) = runtime::start(runtime::Config::for_user(VERSION));
        const ID: protocol::SessionId = 1;
        core.send(Cmd::Start {
            session: ID,
            spec: SessionSpec { engine, model: model.map(str::to_owned), access, cwd: cwd.clone(), role: None, squad: None },
        });

        let e = ui::err();
        let p = ui::out();
        let mut printer = Printer::new(&cwd);
        let mut started = false;
        let mut failure: Option<Failure> = None;
        while let Some(event) = events.recv().await {
            match event {
                Event::SessionStarted { engine, model, workspace, .. } => {
                    started = true;
                    let model = model.map(|m| format!(" · {m}")).unwrap_or_default();
                    match &workspace {
                        Some(ws) => {
                            eprintln!("{}", e.dim(&t!("main.may_edit", engine = engine.label(), model = model)));
                            let base = &ws.base[..ws.base.len().min(7)];
                            eprintln!("{}", e.row(t!("main.row_branch"), &format!("{}  {}", e.bold(&ws.branch), e.dim(&t!("main.from_base", base = base)))));
                            eprintln!("{}\n", e.row("", &e.dim(t!("main.checkout_untouched"))));
                            printer = Printer::new(&ws.path);
                        }
                        None => eprintln!("{}\n", e.dim(&format!("{}{model}", engine.label()))),
                    }
                    core.send(Cmd::Submit { session: ID, text: prompt.to_owned(), about: None });
                }
                Event::TextDelta { text, .. } => printer.text(&text),
                Event::ToolUse { tool, target, .. } => printer.tool(&tool, target),
                Event::ModelKnown { .. } | Event::UserMessage { .. } | Event::SystemMessage { .. } | Event::Thread { .. } => {}
                // Work handed to a subagent shows as it starts and as it hands back.
                Event::SubagentStarted { what, .. } => eprintln!("{}", e.dim(&format!("  ↳ {what}"))),
                Event::SubagentEnded { .. } => eprintln!("{}", e.dim(&format!("  ↳ {}", t!("main.handed_back")))),
                Event::SubagentStep { .. } | Event::SubagentEntry { .. } | Event::SubagentStuck { .. } | Event::BrowserFrame { .. } | Event::Suggestion { .. } | Event::SteerQueued { .. } | Event::Steered { .. } | Event::LaneOpened { .. } | Event::RunOpened { .. } | Event::LaneMoved { .. } | Event::ConversationBack { .. } | Event::ConversationTitle { .. } | Event::ConversationRenameRefused { .. } | Event::ConversationPinned { .. } | Event::AutoPutAwayChanged { .. } | Event::PutAwayChanged { .. } | Event::Estimated { .. } | Event::SessionWaiting { .. } | Event::MemoWithdrawn { .. } | Event::QueueSent { .. } | Event::VisualsRendered { .. } => {}
                Event::Compacting { .. } | Event::Compacted { .. } | Event::CompactFailed { .. } => {}
                Event::ToolResult { .. } | Event::Plan { .. } | Event::Thinking { .. } | Event::CommandWatch { .. } => {}
                Event::BrowserTabs { .. } | Event::BrowserControl { .. } | Event::BrowserDialog { .. } | Event::BrowserDialogClosed { .. }
                | Event::BrowserWants { .. } | Event::BrowserWindow { .. }
                | Event::PairOffer { .. } | Event::PairAsked { .. } | Event::Paired { .. } | Event::PairEnded { .. } | Event::Devices { .. }
                | Event::DiskLevel { .. } | Event::DiskReport { .. } | Event::DiskCleaned { .. } | Event::PlanUse { .. } | Event::PlanBurn { .. } | Event::Engines { .. } | Event::Nebius { .. } | Event::Providers { .. } | Event::ProviderTested { .. } | Event::SignIn { .. } | Event::EngineAuth { .. } | Event::EngineInstall { .. } => {}
                Event::SideChatOpened { .. } | Event::SideChat { .. } | Event::SideChatClosed { .. } => {}
                Event::TurnEnded { outcome, usage, .. } => {
                    printer.end(outcome, usage);
                    core.send(Cmd::Close { session: ID });
                }
                Event::BranchLanded { branch, stat, .. } => {
                    println!("\n{}", p.ok_line(&t!("main.committed_to", branch = p.bold(&branch))));
                    for line in stat.lines() {
                        println!("  {}", p.dim(line.trim()));
                    }
                    println!();
                    println!("{}", p.row(t!("main.row_review"), &p.bold(&format!("git show {branch}"))));
                    println!("{}", p.row(t!("main.row_keep"), &p.bold(&format!("git merge {branch}"))));
                    println!("{}", p.row(t!("main.row_discard"), &p.bold(&format!("git branch -D {branch}"))));
                }
                Event::NothingChanged { .. } => println!("\n{}", p.note(0, t!("main.nothing_changed"))),
                Event::SessionClosed { .. } => break,
                // One prompt, one turn: no memos, no squad, no board.
                Event::MessageQueued { .. }
                | Event::PlanUsage { .. }
                | Event::Desktop { .. }
                | Event::DesktopReady { .. }
                | Event::Output { .. }
                | Event::Notice { .. }
                | Event::MemberNote { .. }
                | Event::WorkStarted { .. }
                | Event::WorkEnded { .. }
                | Event::TicketChanged { .. }
                | Event::RequestChanged { .. }
                | Event::StopsChanged { .. }
                | Event::DecidedChanged { .. }
                | Event::RequestNews { .. }
                | Event::CodeReviewed { .. }
                | Event::TicketHistory { .. }
                | Event::ModeChanged { .. }
                | Event::ApprovalRequested { .. }
                | Event::ApprovalResolved { .. }
                | Event::QuestionsAsked { .. }
                | Event::QuestionsClosed { .. }
                | Event::TeamChangeProposed { .. }
                | Event::TeamChangeClosed { .. }
                | Event::AcceptProposed { .. }
                | Event::AcceptClosed { .. }
                | Event::WordsLive { .. }
                | Event::WordsClosed { .. }
                | Event::WordsLog { .. }
                | Event::WordsAllChanged { .. }
                | Event::EngineProposed { .. }
                | Event::EngineProposalClosed { .. }
                | Event::EngineSwitchingChanged { .. }
                | Event::MemberMoved { .. }
                | Event::HandOver { .. }
                | Event::ProjectsChanged { .. }
                | Event::SquadDeleted { .. }
                | Event::SquadNotDeleted { .. }
                | Event::RoutinesChanged { .. }
                | Event::SprintChanged { .. }
                | Event::RoutineProposed { .. }
                | Event::RoutineProposalClosed { .. }
                | Event::IdleWakeChanged { .. }
                | Event::NotifyChanged { .. }
                | Event::Escalated { .. }
                | Event::RestingChanged { .. }
                | Event::StatusChanged { .. }
                | Event::SignalsChanged { .. }
                | Event::DeploysChanged { .. }
                | Event::Deployed { .. }
                | Event::Logins { .. }
                | Event::SquadSecrets { .. }
                | Event::SquadSecretRevealed { .. }
                | Event::Autopilot { .. }
                | Event::LoginInsights { .. }
                | Event::LoginOffered { .. }
                | Event::LoginOfferClosed { .. }
                | Event::BrowserSignIn { .. }
                | Event::BrowserAccount { .. }
                | Event::BrowserProfiles { .. }
                | Event::PmAcceptsChanged { .. }
                | Event::AutonomyChanged { .. }
                | Event::SubagentsAtOnceChanged { .. }
                | Event::ParallelChanged { .. }
                | Event::PacingChanged { .. }
                | Event::ModelChoiceChanged { .. }
                | Event::DesignReviewerChanged { .. }
                | Event::RoleModelsChanged { .. }
                | Event::Models { .. }
                | Event::SecretAsked { .. }
                | Event::SecretClosed { .. }
                | Event::CliSignInChanged { .. }
                | Event::CliSignInClosed { .. }
                | Event::McpServers { .. }
                | Event::VerificationChanged { .. }
                | Event::VerificationClosed { .. }
                | Event::MailboxConnect { .. }
                | Event::Allowed { .. }
                | Event::Design { .. }
                | Event::DesignSessionStarted { .. }
                | Event::DesignVariantUsed { .. }
                | Event::OpenTasteTuner { .. }
                | Event::ProjectDocs { .. }
                | Event::DocsFound { .. }
                | Event::CallStarted { .. }
                | Event::CallSay { .. }
                | Event::CallRoute { .. }
                | Event::CallSummary { .. }
                | Event::DocCopyKept { .. }
                | Event::DesignRefs { .. }
                | Event::DesignResults { .. }
                | Event::DesignVersions { .. } => {}
                Event::Error { message, next, .. } => {
                    failure.get_or_insert(Failure { message, next });
                    // A session that never opened won't send anything more.
                    if !started {
                        break;
                    }
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

fn plan_label(status: &AuthStatus) -> String {
    if status.uses_subscription() {
        let plan = status.subscription_type.as_deref().unwrap_or("claude.ai");
        let mut chars = plan.chars();
        let plan: String = chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default();
        t!("main.plan", plan = plan)
    } else {
        t!("main.billed_per_token").to_owned()
    }
}

/// Prints the section on NVIDIA Nemotron through Nebius Token Factory: members
/// on the Codex CLI's agent with only a Token Factory key — no sign-in. Read
/// `equipe login nebius`: the person's Nebius Token Factory key, pasted (not
/// shown) and saved on this machine, readable only by them — the daemon uses
/// it when `NEBIUS_API_KEY` isn't in its environment.
fn login_nebius() -> CmdResult {
    let p = ui::out();
    let home = equipe_providers::credentials::equipe_home();
    println!("{}", p.note(0, t!("main.nebius_login_intro")));
    let pasted = dialoguer::Password::new().with_prompt(t!("main.nebius_key_prompt")).interact().map_err(|err| Failure::new(err.to_string()))?;
    if !equipe_core::nemotron::key_is_plausible(&pasted) {
        return Err(Failure::new(t!("main.nebius_bad_key")));
    }
    equipe_core::nemotron::save_key(&home, &pasted).map_err(|err| Failure::new(err.to_string()))?;
    println!("{}", p.ok_line(&t!("main.nebius_saved", path = equipe_core::nemotron::key_path(&home).display())));
    if codex_app::find(codex_app::DEFAULT_BINARY).is_none() {
        println!("{}", p.row("", &p.hint(equipe_core::engines::installer(protocol::Engine::Codex))));
    }
    println!("{}", p.note(2, t!("main.nebius_saved_next")));
    Ok(())
}

/// off this shell's environment, which a daemon started from it has too.
/// Whether it is ready. Nothing is asked of Token Factory.
fn nebius_section(p: &ui::Painter) -> bool {
    println!("{}", p.section("nemotron", t!("main.nebius_section")));
    let cfg = equipe_core::nemotron::Config::from_env_or_saved(&equipe_providers::credentials::equipe_home()).ok();
    if let Some(cfg) = &cfg {
        let model = cfg.model.as_deref().map(|m| format!(" · {m}")).unwrap_or_default();
        println!("{}", p.row(t!("main.row_provider"), &format!("{}{model}", cfg.provider_name)));
    }
    let key = cfg.is_some();
    let codex = codex_app::find(codex_app::DEFAULT_BINARY).is_some();
    match (key, codex) {
        (true, true) => {
            println!("{}", p.row(t!("main.row_key"), &p.ok(t!("main.nebius_ready"))));
            println!("{}", p.row("", &p.hint("equipe daemon stop; equipe daemon run")));
            true
        }
        (false, _) => {
            println!("{}", p.row(t!("main.row_key"), &p.fail(t!("main.nebius_no_key"))));
            println!("{}", p.row("", &p.hint("equipe login nebius")));
            false
        }
        (true, false) => {
            println!("{}", p.row(t!("main.row_key"), &p.fail(t!("main.nebius_needs_codex"))));
            println!("{}", p.row("", &p.hint(equipe_core::engines::installer(protocol::Engine::Codex))));
            false
        }
    }
}

/// How the Codex CLI is signed in, in a few words.
fn describe_codex_login(sign_in: codex_app::SignIn) -> String {
    match sign_in {
        codex_app::SignIn::ApiKey => t!("main.codex_cli_api_key").to_owned(),
        _ => t!("main.codex_cli_chatgpt").to_owned(),
    }
}

fn describe_claude_login(status: &AuthStatus) -> String {
    if status.uses_subscription() {
        let plan = status.subscription_type.as_deref().unwrap_or("claude.ai");
        t!("main.subscription", plan = plan)
    } else {
        // Billed per token, not against a subscription — worth saying out loud.
        let how = status.auth_method.as_deref().unwrap_or(t!("main.signed_in"));
        format!("{how} · {}", t!("main.billed_per_token"))
    }
}

fn claude_missing() -> Failure {
    Failure::new(t!("main.claude_missing")).next(t!("main.claude_setup"))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Streams a turn to the terminal: the answer on stdout, what the agent is doing
/// as dim lines on stderr, so `equipe try … > answer.txt` keeps only the answer.
struct Printer {
    base: std::path::PathBuf,
    mid_line: bool,
}

impl Printer {
    fn new(base: &std::path::Path) -> Self {
        Self {
            // Canonical, so tool paths under a symlinked temp dir still shorten.
            base: base.canonicalize().unwrap_or_else(|_| base.to_owned()),
            mid_line: false,
        }
    }

    fn text(&mut self, text: &str) {
        self.mid_line = !text.ends_with('\n');
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }

    fn tool(&mut self, name: &str, target: Option<String>) {
        if self.mid_line {
            println!();
            self.mid_line = false;
        }
        let verb = tool_verb(name);
        let target = target.map(|t| self.relative(&t)).unwrap_or_default();
        let e = ui::err();
        let mark = if matches!(verb, "edit" | "write") { e.accent("✎") } else { e.dim("·") };
        let shown = match verb {
            "read" => t!("main.verb_read"),
            "edit" => t!("main.verb_edit"),
            "write" => t!("main.verb_write"),
            "run" => t!("main.verb_run"),
            "search" => t!("main.verb_search"),
            "fetch" => t!("main.verb_fetch"),
            other => other,
        };
        eprintln!("{mark} {}", e.dim(&format!("{} {target}", ui::pad(shown, 6))));
    }

    fn relative(&self, target: &str) -> String {
        let path = std::path::Path::new(target);
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        path.strip_prefix(&self.base)
            .map(|rel| rel.display().to_string())
            .unwrap_or_else(|_| target.to_owned())
    }

    /// Close the answer and print the footer.
    fn end(&mut self, outcome: TurnOutcome, usage: Option<Usage>) {
        if self.mid_line {
            println!();
            self.mid_line = false;
        }
        let e = ui::err();
        let mut footer = Vec::new();
        match outcome {
            TurnOutcome::Completed | TurnOutcome::Failed => {}
            TurnOutcome::Incomplete => footer.push(t!("main.ended_early").to_owned()),
            TurnOutcome::Interrupted => footer.push(t!("main.interrupted").to_owned()),
        }
        if let Some(usage) = usage {
            let n = |v: Option<u64>| v.map_or("?".into(), |v| v.to_string());
            footer.push(t!("main.tokens", input = n(usage.input_tokens), output = n(usage.output_tokens)));
        }
        if !footer.is_empty() {
            eprintln!("\n{}", e.dim(&footer.join(" · ")));
        }
    }
}

/// How a tool use reads in one word.
fn tool_verb(name: &str) -> &str {
    match name {
        "Read" => "read",
        "Edit" | "MultiEdit" | "NotebookEdit" => "edit",
        "Write" => "write",
        "Bash" => "run",
        "Glob" | "Grep" => "search",
        "WebFetch" | "WebSearch" => "fetch",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squad_delete_takes_a_name_and_yes_for_scripts() {
        let parsed = |args: &[&str]| match Cli::try_parse_from(args).map(|c| c.command) {
            Ok(Some(Command::Squad { words, yes, dry_run, .. })) => Some((words, yes, dry_run)),
            _ => None,
        };
        assert_eq!(parsed(&["equipe", "squad", "delete", "acme"]), Some((vec!["delete".to_owned(), "acme".to_owned()], false, false)), "asked first");
        assert_eq!(parsed(&["equipe", "squad", "delete", "acme", "--yes"]), Some((vec!["delete".to_owned(), "acme".to_owned()], true, false)));
        assert_eq!(parsed(&["equipe", "squad", "delete", "acme", "-y"]).map(|p| p.1), Some(true));
        let purge = |args: &[&str]| matches!(Cli::try_parse_from(args).map(|c| c.command), Ok(Some(Command::Squad { purge: true, .. })));
        assert!(purge(&["equipe", "squad", "delete", "acme", "--purge"]), "for good, now");
        assert!(!purge(&["equipe", "squad", "delete", "acme"]), "kept for a week unless asked");
        assert_eq!(parsed(&["equipe", "squad", "new", "acme"]).map(|p| p.1), Some(false), "the other words as ever");
    }

    #[test]
    fn mcp_add_takes_a_local_server_after_two_dashes() {
        let parsed = |args: &[&str]| match Cli::try_parse_from(args).map(|c| c.command) {
            Ok(Some(Command::Mcp { action: Some(McpAction::Add { name, url, stdio, command, squad, .. }), .. })) => Some((name, url, stdio, command, squad)),
            _ => None,
        };
        // What the cloud's setup-team.sh runs.
        let local = parsed(&["equipe", "mcp", "add", "equipe-platform", "--squad", "acme", "--stdio", "--", "node", "/home/x/server.mjs", "--flag"]).unwrap();
        assert_eq!(local, ("equipe-platform".to_owned(), None, true, vec!["node".to_owned(), "/home/x/server.mjs".to_owned(), "--flag".to_owned()], Some("acme".to_owned())));
        assert!(parsed(&["equipe", "mcp", "add", "x", "--stdio"]).is_none(), "a command is needed");
        assert!(parsed(&["equipe", "mcp", "add", "x", "--", "node"]).is_none(), "a command only with --stdio");
        assert!(parsed(&["equipe", "mcp", "add", "x", "https://x.example.com/mcp", "--stdio", "--", "node"]).is_none(), "an address or a command, not both");
        let remote = parsed(&["equipe", "mcp", "add", "docs", "https://docs.example.com/mcp"]).unwrap();
        assert_eq!((remote.1.as_deref(), remote.2, remote.3.is_empty()), (Some("https://docs.example.com/mcp"), false, true));
    }

    #[test]
    fn homebrew_installs_update_through_homebrew() {
        assert!(update_by_homebrew(std::path::Path::new("/opt/homebrew/Cellar/equipe/0.1.0/bin/equipe")));
        assert!(update_by_homebrew(std::path::Path::new("/home/linuxbrew/.linuxbrew/bin/equipe")));
        assert!(!update_by_homebrew(std::path::Path::new("/Users/me/.local/bin/equipe")));
    }

    /// The tests are built with ring as well as aws-lc-rs (a dev-dependency),
    /// as a workspace build is: rustls can't choose by itself, and a TLS
    /// client config — what the relay's `wss://` connect makes — panics
    /// unless one was installed.
    #[test]
    fn tls_is_ready_for_the_relay_with_two_crypto_providers_built_in() {
        install_tls();
        install_tls();
        let config = rustls::ClientConfig::builder().with_root_certificates(rustls::RootCertStore::empty()).with_no_client_auth();
        assert!(config.crypto_provider().cipher_suites.iter().any(|s| s.version() == &rustls::version::TLS13));
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
}
