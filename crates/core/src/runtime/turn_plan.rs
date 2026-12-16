//! What a turn is given, worked out from what is already known about it — no
//! engine, process, file or loop state touched. [`Runtime::start_turn_with`]
//! gathers the facts (the session, its squad's settings, the browser it got)
//! and asks these for the parts of the turn they decide:
//!
//! - [`framed_prompt`]: the prompt as sent, with what goes in front of the
//!   person's message — a fresh conversation's opening, an engine move's brief,
//!   where the person looks from — and [`measure_message`] for the PM's
//!   per-block context accounting.
//! - [`with_server_notes`]: the charter, told of the squad's outside MCP
//!   servers it has, those it doesn't this turn, and the design-library search.
//! - [`Servers`]: equipe's MCP servers and the squad's outside ones, written
//!   once for Claude Code's `--mcp-config` and once for Codex's thread config.
//! - [`env`]: the environment equipe adds to the engine's process.
//! - [`ask_tools`], [`fenced`], [`deny_rules`], [`private_paths`] and
//!   [`claude_tools`]: what a Claude Code turn may do without asking, what
//!   asks, what is refused, and the operating system's fence around it.

use super::*;
use crate::squad_mcp::{Credential, McpServer};

/// The prompt as sent: `composed` (the person's message behind the blocks the
/// conversation is told, [`turn_context`]) with, outermost first, where the
/// person looks from (`screens`), an engine move's `brief` and a fresh
/// conversation's `opening`.
pub(super) fn framed_prompt(composed: String, opening: Option<String>, brief: Option<String>, screens: Option<String>) -> String {
    let prompt = match opening {
        Some(opening) => format!("{opening}\n\n{composed}"),
        None => composed,
    };
    let prompt = match brief {
        Some(brief) => format!("{brief}\n\n{prompt}"),
        None => prompt,
    };
    match screens {
        Some(note) => format!("[equipe: {note}]\n\n{prompt}"),
        None => prompt,
    }
}

/// The person's message and a fresh conversation's opening, measured beside
/// the blocks a turn carries — only when it carries any.
pub(super) fn measure_message(parts: &mut Vec<turn_context::Measure>, body: &str, opening: Option<&str>) {
    if parts.is_empty() {
        return;
    }
    parts.push(turn_context::Measure { key: "message", full: body.len(), sent: body.len() });
    if let Some(opening) = opening {
        parts.push(turn_context::Measure { key: "opening", full: opening.len(), sent: opening.len() });
    }
}

/// A member's charter, told of its outside servers only when it has some
/// (nobody else's charter changes), of those it would have but doesn't this
/// turn and why, so it never guesses, and — for the PM — what its
/// design-library search is for.
pub(super) fn with_server_notes(charter: String, outside: &[(McpServer, Credential)], unavailable: &[(McpServer, String)], role: &str) -> String {
    let servers: Vec<&McpServer> = outside.iter().map(|(server, _)| server).collect();
    let charter = match crate::squad_mcp::charter_note(&servers) {
        Some(note) => format!("{charter}\n\n{note}"),
        None => charter,
    };
    let charter = match super::squad_mcp::unavailable_note(unavailable) {
        Some(note) => format!("{charter}\n\n{note}"),
        None => charter,
    };
    match crate::squad_mcp::reference_note(&servers, role) {
        Some(note) => format!("{charter} {note}"),
        None => charter,
    }
}

/// A Claude Code `--mcp-config` whose board server marks the lane's everyday tools to load up front
/// (`equipe mcp --preload`, [`crate::cost_levers::Lever::ToolsLoaded`]); unchanged if it can't be read.
pub(super) fn with_preload(config: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(config) else { return config.to_owned() };
    match v["mcpServers"][MCP_SERVER]["args"].as_array_mut() {
        Some(args) => {
            args.push(json!("--preload"));
            v.to_string()
        }
        None => config.to_owned(),
    }
}

/// The MCP servers a member with the board's tools gets this turn: equipe's
/// own (the board, and the browser, desktop, design and phone where it has
/// them) and the squad's outside servers, through equipe's proxy.
pub(super) struct Servers<'a> {
    /// The `equipe` binary that serves the board, desktop and phone.
    pub binary: &'a Path,
    pub squad: &'a str,
    pub member: &'a Member,
    /// equipe's home, passed to each server it runs.
    pub home: &'a Path,
    /// A designer on brand work: its reference tools too.
    pub branding: bool,
    /// A light design QA session: the board's few tools.
    pub lite: bool,
    /// Which run the servers serve, on every call (`RunKey::arg`).
    pub run: Option<&'a str>,
    /// The member's own browser's port.
    pub browser: Option<u16>,
    /// A browser in each other profile's Chrome, beside its own.
    pub profile_browsers: &'a [(browser::BrowserProfile, u16)],
    pub desktop: bool,
    /// equipe-design's binary, for a designer.
    pub design: Option<&'a Path>,
    pub phone: bool,
    /// The squad's outside servers for this member, each with who holds its credential.
    pub outside: &'a [(McpServer, Credential)],
    /// The lead's conversation about one project (`crate::project_sessions`): its board server pins every call to it.
    pub project: Option<&'a str>,
}

impl Servers<'_> {
    /// equipe's proxy for the squad's outside servers, which holds no credential (the daemon adds it).
    fn proxy(&self) -> crate::squad_mcp::ProxyCommand {
        crate::squad_mcp::ProxyCommand { binary: self.binary.to_path_buf(), squad: self.squad.to_owned(), member: self.member.name.clone(), home: self.home.to_path_buf() }
    }

    /// Claude Code's `--mcp-config`: every server, its tools allowed or asked
    /// by the turn's permission rules ([`claude_tools`]).
    pub(super) fn claude_config(&self) -> String {
        let Self { binary, squad, member: m, home, .. } = *self;
        let mut servers = json!({ MCP_SERVER: {
            "type": "stdio",
            "command": binary,
            "args": ["mcp", "--squad", squad, "--member", m.name, "--role", m.role, "--home", home],
        }});
        if self.branding && let Some(args) = servers[MCP_SERVER]["args"].as_array_mut() {
            args.push(json!("--branding"));
        }
        if self.lite && let Some(args) = servers[MCP_SERVER]["args"].as_array_mut() {
            args.push(json!("--qa-lite"));
        }
        if let Some(run) = self.run && let Some(args) = servers[MCP_SERVER]["args"].as_array_mut() {
            args.extend([json!("--run"), json!(run)]);
        }
        if let Some(project) = self.project && let Some(args) = servers[MCP_SERVER]["args"].as_array_mut() {
            args.extend([json!("--project"), json!(project)]);
        }
        if let Some(port) = self.browser {
            servers[browser::SERVER] = browser::entry(port);
        }
        for (profile, port) in self.profile_browsers {
            servers[browser::server_name(Some(&profile.name))] = browser::entry(*port);
        }
        if self.desktop {
            servers[DESKTOP_SERVER] = json!({
                "type": "stdio",
                "command": binary,
                "args": ["mcp", "--server", DESKTOP_SERVER, "--squad", squad, "--member", m.name, "--role", m.role, "--home", home],
            });
            if let Some(run) = self.run && let Some(args) = servers[DESKTOP_SERVER]["args"].as_array_mut() {
                args.extend([json!("--run"), json!(run)]);
            }
        }
        if let Some(design) = self.design {
            servers[DESIGN_SERVER] = json!({ "type": "stdio", "command": design, "args": ["mcp"] });
        }
        if self.phone {
            servers[crate::phone::SERVER] = json!({
                "type": "stdio",
                "command": binary,
                "args": ["mcp", "--server", crate::phone::SERVER, "--squad", squad, "--member", m.name, "--role", m.role, "--home", home],
            });
            if let Some(run) = self.run && let Some(args) = servers[crate::phone::SERVER]["args"].as_array_mut() {
                args.extend([json!("--run"), json!(run)]);
            }
        }
        // The engine-signed fallback by address.
        let proxy = self.proxy();
        for (server, credential) in self.outside {
            servers[server.name.as_str()] = crate::squad_mcp::claude_entry(server, credential, &proxy);
        }
        json!({ "mcpServers": servers }).to_string()
    }

    /// Codex's servers, as Claude Code gets them: the board's tools never ask;
    /// the browser's, the desktop's, design's and outside servers' ask unless
    /// `mode` lets them run. `helped`: equipe's helpers stand in for subagents.
    pub(super) fn codex(&self, mode: Mode, helped: bool) -> Value {
        let Self { binary, squad, member: m, home, lite, run, .. } = *self;
        let runs_freely = matches!(mode, Mode::Auto | Mode::Full);
        let browses_freely = self.browser.is_some() && runs_freely;
        let args = |server: Option<&str>| {
            let mut args: Vec<String> = vec!["mcp".into()];
            if let Some(server) = server {
                args.extend(["--server".into(), server.into()]);
            }
            args.extend(["--squad", squad, "--member", &m.name, "--role", &m.role, "--home"].map(str::to_owned));
            args.push(home.to_string_lossy().into_owned());
            if lite && server.is_none() {
                args.push("--qa-lite".to_owned());
            }
            if let Some(run) = run {
                args.extend(["--run".to_owned(), run.to_owned()]);
            }
            if let (Some(project), None) = (self.project, server) {
                args.extend(["--project".to_owned(), project.to_owned()]);
            }
            args
        };
        let mut servers = json!({ MCP_SERVER: codex_app::mcp_server(binary, &args(None), true) });
        // No subagents of its own: equipe's helpers, on the board's server.
        if helped {
            super::helping::offer(&mut servers[MCP_SERVER]);
        }
        // A call that waits on the person (`ask_person`, `sign_in`)
        // holds the turn until they answer, as Claude Code's does.
        servers[MCP_SERVER]["tool_timeout_sec"] = json!(board_call_timeout_secs());
        if let Some(port) = self.browser {
            servers[browser::SERVER] = codex_app::mcp_http_server(&format!("http://localhost:{port}/mcp"), browses_freely);
        }
        for (profile, port) in self.profile_browsers {
            servers[browser::server_name(Some(&profile.name))] = codex_app::mcp_http_server(&format!("http://localhost:{port}/mcp"), browses_freely);
        }
        if self.desktop {
            let mut server = codex_app::mcp_server(binary, &args(Some(DESKTOP_SERVER)), runs_freely);
            // What may send in the person's name waits for their yes.
            server["tool_timeout_sec"] = json!(person_call_timeout_secs());
            servers[DESKTOP_SERVER] = server;
        }
        if let Some(design) = self.design {
            servers[DESIGN_SERVER] = codex_app::mcp_server(design, &["mcp".to_owned()], runs_freely);
        }
        // Only the ticket's own device: approved in every mode it is offered in.
        // Booting one takes a minute or two, and installing its tools
        // waits for the person's yes: past Codex's default wait.
        if self.phone {
            let mut server = codex_app::mcp_server(binary, &args(Some(crate::phone::SERVER)), true);
            server["tool_timeout_sec"] = json!(person_call_timeout_secs());
            servers[crate::phone::SERVER] = server;
        }
        // The fallback: by address, Codex finding its own sign-in.
        let proxy = self.proxy();
        for (server, credential) in self.outside {
            servers[server.name.as_str()] = crate::squad_mcp::codex_entry(server, runs_freely, credential, &proxy);
        }
        servers
    }
}

/// Who a member's commands run for, said in their environment.
pub(super) struct MemberEnv<'a> {
    pub name: &'a str,
    pub engine: Engine,
    pub session: SessionId,
    pub squad: Option<&'a str>,
    pub ticket: Option<TicketId>,
    /// Who reviews its design work this turn, and why, as JSON — when it has a squad.
    pub reviewer: Option<String>,
}

/// What [`env`] adds to the engine's environment, as gathered for this turn.
#[derive(Default)]
pub(super) struct EnvParts<'a> {
    /// The member's own build folder.
    pub builds: Option<&'a Path>,
    /// The lane's own temporary folder.
    pub scratch: Option<&'a Path>,
    /// The squad's debug-info setting for Rust builds, where it has one.
    pub build_debug: Option<&'static str>,
    /// The person's kept values and the keys the member asked for, a member's only.
    pub kept: Vec<(String, String)>,
    pub member: Option<MemberEnv<'a>>,
    pub subagents: Option<roles::Subagents>,
    /// The squad's cap on subagents at once, where it set one.
    pub at_once: Option<u32>,
}

/// The environment equipe adds to a turn's engine, in this order (a later
/// value of a name wins): the member's build folder and its lane's temporary
/// folder, lean Rust builds, the person's kept values, whose run it is, and
/// Claude Code's cap on subagents. The context window's own setting
/// ([`super::hygiene::window_for`]) follows it.
pub(super) fn env(parts: EnvParts) -> Vec<(String, String)> {
    let EnvParts { builds, scratch, build_debug, kept, member, subagents, at_once } = parts;
    // A member builds in one place of its own, whichever ticket it is on: a
    // Rust build is gigabytes, and one in every ticket's worktree filled the disk.
    let mut env: Vec<(String, String)> = builds.iter().map(|d| ("CARGO_TARGET_DIR".to_owned(), d.to_string_lossy().into_owned())).collect();
    // Its own temporary folder too, one per lane ([`disk::clear_ticket_tmp`]).
    if let Some(dir) = scratch {
        env.extend(crate::disk::lane_tmp_env(dir));
    }
    // No incremental state: it was most of a member's build folder (up to
    // 11 GB of one), for faster rebuilds of what it changes, and the disk
    // ran out for it.
    if builds.is_some() {
        env.push(("CARGO_INCREMENTAL".to_owned(), "0".to_owned()));
    }
    // Leaner Rust builds unless the squad says otherwise: debug info is most of a target's size.
    if builds.is_some()
        && let Some(debug) = build_debug
    {
        env.push(("CARGO_PROFILE_DEV_DEBUG".to_owned(), debug.to_owned()));
    }
    // The person's kept values for members' commands (login autopilot):
    // in the environment of this run only, never in a file or a prompt.
    env.extend(kept);
    // A member's commands know they are a member's: `equipe browser` refuses there.
    if let Some(m) = member {
        env.push((guard::MEMBER_ENV.to_owned(), m.name.to_owned()));
        env.push(guard::member_tz());
        // And whose run they are, which outlives the shell that started them (`leftovers::orphans`).
        if let Some(squad) = m.squad {
            env.push((crate::leftovers::RUN_ENV.to_owned(), crate::leftovers::run_tag(squad, m.session, m.ticket.map(u64::from))));
        }
        // And which ticket it is on, for the tools it runs: equipe cloud's platform tools record it on
        // what they start (an A/B test), so cancelling the ticket stops it.
        if let Some(ticket) = m.ticket {
            env.push(cost_levers::ticket_env(u64::from(ticket)));
        }
        // And on which engine, for what they run outside its sandbox (`equipe design second-look`).
        env.push((crate::design::critique::MEMBER_ENGINE_ENV.to_owned(), crate::design::critique::member_engine_value(m.engine).to_owned()));
        // And who reviews its design work this turn, and why (`equipe design critique`, `second-look`).
        if let Some(reviewer) = m.reviewer {
            env.push((crate::design::reviewer::REVIEWER_ENV.to_owned(), reviewer));
        }
    }
    // Claude Code's cap on subagents at once, where the squad set it;
    // Codex's goes in its thread's config (`codex_app::TurnRequest::subagents`).
    if let (Some(sub), Some(at_once)) = (subagents.filter(|s| s.engine == Engine::Claude), at_once) {
        debug_assert_eq!(sub.at_once, at_once);
        env.push((CLAUDE_SUBAGENTS_ENV.to_owned(), at_once.to_string()));
    }
    env
}

/// The tools that ask the person each time: code run in the browser's own
/// process is outside any sandbox, so in Auto the person sees the code and
/// says yes; in Full it runs. On a hosted team's machine, which is the
/// sandbox, it runs.
pub(super) fn ask_tools(browser: bool, mode: Mode, sandbox_machine: bool, profile_browsers: &[(browser::BrowserProfile, u16)]) -> Vec<String> {
    if browser && mode == Mode::Auto && !sandbox_machine {
        std::iter::once(permissions::BROWSER_CODE.to_owned())
            .chain(profile_browsers.iter().map(|(p, _)| format!("mcp__{}__browser_run_code_unsafe", browser::server_name(Some(&p.name)))))
            .collect()
    } else {
        Vec::new()
    }
}

/// equipe's platform tools that still come to equipe's own gate
/// (`ask_permission`) each time, though the server's tools run on an allow
/// rule in Auto: its site deploys (`deploy_main` included) — as the squad's
/// deploy policy, a pause and the person's promised look say
/// (`crate::autonomy::DeployHold`) — and its outward tools, which always ask
/// (`crate::autonomy::platform_gated_tools`).
/// Only where a prompt tool answers (`access` edits or asks); an ask rule
/// outranks the server's allow rule. Codex asks a whole server, without the
/// tool or its input, so it is left as it is.
pub(super) fn platform_ask_tools(outside: &[(McpServer, Credential)], access: claude_code::Access) -> Vec<String> {
    let prompted = matches!(access, claude_code::Access::EditFiles | claude_code::Access::Ask);
    if prompted && outside.iter().any(|(server, _)| server.name == crate::build_ahead::PLATFORM_SERVER) {
        crate::autonomy::platform_gated_tools()
    } else {
        Vec::new()
    }
}

/// Whether the operating system fences the turn in: a member in Auto that may
/// write. What it can't do inside the fence goes to the person. A hosted
/// team's machine is the sandbox itself, with no fence inside it: what only
/// touches the machine is allowed by `sandbox_machine_allows`, and the deny
/// rules hold either way.
pub(super) fn fenced(member_rules: bool, access: claude_code::Access, mode: Mode, sandbox_machine: bool) -> bool {
    member_rules && access == claude_code::Access::EditFiles && mode == Mode::Auto && !sandbox_machine
}

/// Claude Code's deny rules for a member: directories added for reading stay
/// read-only in every mode — unless the guard is asked, which keeps them read
/// only itself (Claude Code's own rule for a directory takes `cp`'s source for
/// a write) — and no other squad's home is read at all. Every role's
/// instructions folder (`instructions`) is never edited or written, guard or not:
/// in Full mode nothing is asked, and a deny rule outranks the bypass.
pub(super) fn deny_rules(member_rules: bool, guarded: bool, add_dirs: &[PathBuf], instructions: &[PathBuf], other_homes: &[PathBuf]) -> Vec<String> {
    if !member_rules {
        return Vec::new();
    }
    let rule = |tool: &str, dir: &Path| format!("{tool}(/{}/**)", dir.display());
    let mut rules: Vec<String> = Vec::new();
    for rule in add_dirs
        .iter()
        .filter(|_| !guarded)
        .chain(instructions)
        .flat_map(|d| [rule("Edit", d), rule("Write", d)])
        .chain(other_homes.iter().flat_map(|d| [rule("Read", d), rule("Edit", d)]))
    {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    rules
}

/// What no fenced command reads: the person's browser sign-ins, equipe's
/// logins, the desktop helper's token and signing key, and other squads' homes.
pub(super) fn private_paths(home: &Path, other_homes: &[PathBuf]) -> Vec<String> {
    [home.join("browser"), home.join("credentials"), equipe_desktop_control::helper::dir(home)]
        .iter()
        .chain(other_homes)
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

/// What decides a Claude Code turn's tool rules ([`claude_tools`]).
pub(super) struct ToolsFor<'a> {
    /// A light design QA session.
    pub lite: bool,
    /// It has equipe's MCP servers (`--mcp-config`).
    pub mcp: bool,
    pub mode: Mode,
    /// It has a browser, and the mode lets it browse without asking.
    pub browses_freely: bool,
    pub profile_browsers: &'a [(browser::BrowserProfile, u16)],
    pub desktop: bool,
    pub design: bool,
    pub phone: bool,
    pub outside: &'a [(McpServer, Credential)],
    /// What the person always allows in this squad.
    pub squad_rules: Vec<String>,
    /// A member's turn: equipe's rules apply.
    pub member_rules: bool,
    /// Its skills, written as a plugin, and those offered.
    pub skill_plugin: Option<&'a (PathBuf, Vec<skills::Skill>)>,
    pub pm: bool,
    /// QA or security on its review.
    pub reviewer: bool,
    /// A read-only helper's review run (`crate::helper_agents`): no tool that edits files.
    pub helper: bool,
    pub equipe_binary: Option<&'a Path>,
}

/// A Claude Code turn's tool rules.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ClaudeTools {
    /// Its built-in tools, when it is held to a few (`--tools`).
    pub builtin: Vec<String>,
    /// What runs without asking.
    pub allowed: Vec<String>,
    /// What is refused outright.
    pub blocked: Vec<String>,
    /// What still asks from inside the fence.
    pub outward: Vec<String>,
    /// The fence's network list.
    pub domains: Vec<String>,
}

/// What a Claude Code turn may run without asking, what is refused, and the
/// fence's network rules.
pub(super) fn claude_tools(t: ToolsFor) -> ClaudeTools {
    let runs_freely = matches!(t.mode, Mode::Auto | Mode::Full);
    let mut allowed: Vec<String> = t.mcp.then(|| format!("mcp__{MCP_SERVER}")).into_iter().collect();
    if t.browses_freely {
        allowed.push(format!("mcp__{}", browser::SERVER));
        allowed.extend(t.profile_browsers.iter().map(|(p, _)| format!("mcp__{}", browser::server_name(Some(&p.name)))));
    }
    if t.desktop && runs_freely {
        allowed.push(format!("mcp__{DESKTOP_SERVER}"));
    }
    if t.design && runs_freely {
        allowed.push(format!("mcp__{DESIGN_SERVER}"));
    }
    // An outside server's tools ask in Ask, as the desktop's do; in Auto and Full they run.
    if t.mcp && runs_freely {
        allowed.extend(t.outside.iter().map(|(server, _)| crate::squad_mcp::allowed_rule(server)));
    }
    // The ticket's own simulator or emulator, nothing else: no asking.
    if t.phone {
        allowed.push(format!("mcp__{}", crate::phone::SERVER));
    }
    // What the person always allows no longer asks, and reaches its service from inside the fence.
    let outward = permissions::still_asks(&t.squad_rules);
    let mut domains: Vec<String> = permissions::ALLOWED_DOMAINS.iter().map(|d| (*d).to_owned()).collect();
    domains.extend(permissions::domains_allowed(&t.squad_rules));
    if t.member_rules {
        allowed.extend(t.squad_rules);
    }
    // Its skills, as a plugin: each opened, and its files read, without asking.
    if let Some((dir, offered)) = t.skill_plugin {
        allowed.extend(skills::allowed_tools(dir, offered));
    }
    let mut blocked: Vec<String> = if t.member_rules { permissions::BLOCKED.iter().map(|r| (*r).to_owned()).collect() } else { Vec::new() };
    // Claude Code's own question tool asks a terminal nobody watches:
    // a member with equipe's tools puts decisions with `ask_decision`.
    if t.member_rules && t.mcp {
        blocked.push(ENGINE_QUESTION_TOOL.to_owned());
    }
    // A window that holds the turn until it is closed: the guard says why first.
    if t.member_rules {
        blocked.extend(guard::deny_rules(t.equipe_binary));
    }
    // The PM routes Google to the building member; it never runs the setup itself.
    if t.pm {
        blocked.extend(crate::build_ahead::PM_BLOCKED.iter().map(|t| (*t).to_owned()));
    }
    // A reviewer verifies — tests, builds, the browser, qa_check, the product's pages — and never
    // publishes, pushes, commits or touches secrets (`review_gate::reviewer_blocked`).
    if t.reviewer {
        allowed.extend(crate::review_gate::REVIEWER_FETCH.iter().map(|r| (*r).to_owned()));
        blocked.extend(crate::review_gate::reviewer_blocked(MCP_SERVER));
    }
    // A read-only helper never has a tool that edits: left out of its run altogether, on every launch.
    if t.helper {
        blocked.extend(crate::helper_agents::NO_WRITE_TOOLS.iter().map(|t| (*t).to_owned()));
    }
    // Tools a member never uses are left out of its prompt: every call resends their descriptions.
    if t.member_rules {
        blocked.extend(cost_levers::UNUSED_TOOLS.iter().map(|t| (*t).to_owned()));
    }
    // A light design QA session looks at pictures and reads its report: nothing else.
    let builtin: Vec<String> = if t.lite { ["Read", "Glob", "Grep"].map(str::to_owned).to_vec() } else { Vec::new() };
    ClaudeTools { builtin, allowed, blocked, outward, domains }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, role: &str) -> Member {
        Member { name: name.to_owned(), role: role.to_owned() }
    }

    fn profile(name: &str) -> (browser::BrowserProfile, u16) {
        (browser::BrowserProfile { name: name.to_owned(), label: String::new() }, 9300)
    }

    fn outside(name: &str) -> (McpServer, Credential) {
        (crate::squad_mcp::server(name, Some("https://mcp.example.com/mcp"), None, None).unwrap(), Credential::Engine)
    }

    fn tools<'a>(mode: Mode) -> ToolsFor<'a> {
        ToolsFor {
            lite: false,
            mcp: true,
            mode,
            browses_freely: false,
            profile_browsers: &[],
            desktop: false,
            design: false,
            phone: false,
            outside: &[],
            squad_rules: Vec::new(),
            member_rules: true,
            skill_plugin: None,
            pm: false,
            reviewer: false,
            helper: false,
            equipe_binary: None,
        }
    }

    fn keys(env: &[(String, String)]) -> Vec<&str> {
        env.iter().map(|(k, _)| k.as_str()).collect()
    }

    #[test]
    fn the_prompt_is_framed_outermost_first() {
        let framed = framed_prompt("message".into(), Some("opening".into()), Some("brief".into()), Some("on another machine".into()));
        assert_eq!(framed, "[equipe: on another machine]\n\nbrief\n\nopening\n\nmessage");
        assert_eq!(framed_prompt("message".into(), None, None, None), "message");
        assert_eq!(framed_prompt("message".into(), None, Some("brief".into()), None), "brief\n\nmessage");
    }

    #[test]
    fn the_message_is_measured_only_beside_blocks() {
        let mut none = Vec::new();
        measure_message(&mut none, "hello", Some("opening"));
        assert!(none.is_empty(), "a turn that carries no block measures nothing");

        let mut parts = vec![turn_context::Measure { key: "rules", full: 10, sent: 0 }];
        measure_message(&mut parts, "hello", Some("an opening"));
        let measured: Vec<(&str, usize, usize)> = parts.iter().map(|m| (m.key, m.full, m.sent)).collect();
        assert_eq!(measured, [("rules", 10, 0), ("message", 5, 5), ("opening", 10, 10)]);
    }

    #[test]
    fn the_charter_hears_of_servers_only_when_there_are_any() {
        assert_eq!(with_server_notes("charter".into(), &[], &[], "pm"), "charter");
        let told = with_server_notes("charter".into(), &[outside("linear")], &[], "frontend");
        assert!(told.starts_with("charter\n\n") && told.contains("linear"), "{told}");
        let missing = with_server_notes("charter".into(), &[], &[(outside("notion").0, "needs its key".into())], "frontend");
        assert!(missing.starts_with("charter\n\nNot available this turn: `notion`"), "{missing}");
    }

    #[test]
    fn claude_and_codex_get_the_same_servers() {
        let m = member("frontend", "frontend");
        let profiles = [profile("work")];
        let outside = [outside("linear")];
        let servers = Servers {
            binary: Path::new("/opt/equipe"),
            squad: "acme",
            member: &m,
            home: Path::new("/home/equipe"),
            branding: false,
            lite: false,
            run: Some("7:3:1"),
            browser: Some(9222),
            profile_browsers: &profiles,
            desktop: true,
            design: Some(Path::new("/opt/equipe-design")),
            phone: true,
            outside: &outside,
            project: None,
        };
        let claude: Value = serde_json::from_str(&servers.claude_config()).unwrap();
        let claude: Vec<&String> = claude["mcpServers"].as_object().unwrap().keys().collect();
        let codex = servers.codex(Mode::Ask, false);
        let codex: Vec<&String> = codex.as_object().unwrap().keys().collect();
        assert_eq!(claude, codex);
        for name in [MCP_SERVER, browser::SERVER, "browser_work", DESKTOP_SERVER, DESIGN_SERVER, crate::phone::SERVER, "linear"] {
            assert!(claude.iter().any(|k| *k == name), "{name} missing from {claude:?}");
        }
    }

    #[test]
    fn a_lane_under_the_tools_lever_asks_its_board_server_to_preload() {
        let m = member("engineer", "engineer");
        let servers = Servers {
            binary: Path::new("/opt/equipe"),
            squad: "acme",
            member: &m,
            home: Path::new("/home/equipe"),
            branding: false,
            lite: false,
            run: Some("7:3:1"),
            browser: Some(9222),
            profile_browsers: &[],
            desktop: false,
            design: None,
            phone: false,
            outside: &[],
            project: None,
        };
        let plain: Value = serde_json::from_str(&servers.claude_config()).unwrap();
        let preloaded: Value = serde_json::from_str(&with_preload(&servers.claude_config())).unwrap();
        assert_eq!(preloaded[MCP_SERVER]["args"], Value::Null, "still under mcpServers");
        assert_eq!(preloaded["mcpServers"][MCP_SERVER]["args"].as_array().and_then(|a| a.last()), Some(&json!("--preload")));
        assert_eq!(preloaded["mcpServers"][browser::SERVER], plain["mcpServers"][browser::SERVER], "other servers as they were");
        assert_eq!(with_preload("not json"), "not json");
    }

    #[test]
    fn the_board_server_says_whose_run_it_serves() {
        let m = member("qa", "qa");
        let servers = Servers {
            binary: Path::new("/opt/equipe"),
            squad: "acme",
            member: &m,
            home: Path::new("/home/equipe"),
            branding: true,
            lite: true,
            run: Some("7:3:1"),
            browser: None,
            profile_browsers: &[],
            desktop: false,
            design: None,
            phone: false,
            outside: &[],
            project: None,
        };
        let claude: Value = serde_json::from_str(&servers.claude_config()).unwrap();
        assert_eq!(
            claude["mcpServers"][MCP_SERVER]["args"],
            json!(["mcp", "--squad", "acme", "--member", "qa", "--role", "qa", "--home", "/home/equipe", "--branding", "--qa-lite", "--run", "7:3:1"])
        );
        // Codex's board takes no `--branding`, and waits on the person as long as Claude Code's does.
        let codex = servers.codex(Mode::Auto, false);
        assert_eq!(codex[MCP_SERVER]["args"], json!(["mcp", "--squad", "acme", "--member", "qa", "--role", "qa", "--home", "/home/equipe", "--qa-lite", "--run", "7:3:1"]));
        assert_eq!(codex[MCP_SERVER]["tool_timeout_sec"], json!(board_call_timeout_secs()));
        // With no subagents of its own, equipe's helpers go on the board's server.
        let helped = servers.codex(Mode::Auto, true);
        assert_eq!(helped[MCP_SERVER]["args"].as_array().and_then(|a| a.last()), Some(&json!("--helpers")));
    }

    #[test]
    fn codex_asks_before_the_browser_in_ask_mode_only() {
        let m = member("frontend", "frontend");
        let servers = |browser| Servers {
            binary: Path::new("/opt/equipe"),
            squad: "acme",
            member: &m,
            home: Path::new("/home/equipe"),
            branding: false,
            lite: false,
            run: None,
            browser,
            profile_browsers: &[],
            desktop: true,
            design: None,
            phone: false,
            outside: &[],
            project: None,
        };
        let ask = servers(Some(9222)).codex(Mode::Ask, false);
        let auto = servers(Some(9222)).codex(Mode::Auto, false);
        assert_ne!(ask[browser::SERVER], auto[browser::SERVER]);
        assert_eq!(auto[browser::SERVER], codex_app::mcp_http_server("http://localhost:9222/mcp", true));
        assert_eq!(ask[DESKTOP_SERVER]["tool_timeout_sec"], json!(person_call_timeout_secs()));
        assert!(servers(None).codex(Mode::Full, false).get(browser::SERVER).is_none());
    }

    #[test]
    fn a_member_turn_says_whose_it_is() {
        let env = env(EnvParts {
            builds: Some(Path::new("/b")),
            scratch: Some(Path::new("/t")),
            build_debug: Some("line-tables-only"),
            kept: vec![("KEPT".into(), "1".into())],
            member: Some(MemberEnv { name: "frontend", engine: Engine::Claude, session: 7, squad: Some("acme"), ticket: Some(3), reviewer: Some("{}".into()) }),
            subagents: Some(roles::Subagents { engine: Engine::Claude, at_once: 2 }),
            at_once: Some(2),
        });
        assert_eq!(
            keys(&env),
            [
                "CARGO_TARGET_DIR",
                "TMPDIR",
                "TMP",
                "TEMP",
                "CARGO_INCREMENTAL",
                "CARGO_PROFILE_DEV_DEBUG",
                "KEPT",
                guard::MEMBER_ENV,
                guard::MEMBER_TZ.0,
                crate::leftovers::RUN_ENV,
                cost_levers::ticket_env(3).0.as_str(),
                crate::design::critique::MEMBER_ENGINE_ENV,
                crate::design::reviewer::REVIEWER_ENV,
                CLAUDE_SUBAGENTS_ENV,
            ]
        );
        assert!(env.contains(&(guard::MEMBER_ENV.to_owned(), "frontend".to_owned())));
        assert!(env.contains(&(guard::MEMBER_TZ.0.to_owned(), guard::MEMBER_TZ.1.to_owned())), "a member never takes the host's time zone");
        assert!(env.contains(&("CARGO_TARGET_DIR".to_owned(), "/b".to_owned())));
    }

    #[test]
    fn a_plain_conversation_gets_nothing_of_a_members() {
        let env = env(EnvParts::default());
        assert!(env.is_empty(), "{env:?}");
        // Without its own build folder, no build settings either.
        let env = super::env(EnvParts { build_debug: Some("none"), scratch: Some(Path::new("/t")), ..Default::default() });
        assert_eq!(keys(&env), ["TMPDIR", "TMP", "TEMP"]);
    }

    #[test]
    fn codex_subagents_are_not_capped_in_the_environment() {
        let env = env(EnvParts { subagents: Some(roles::Subagents { engine: Engine::Codex, at_once: 3 }), at_once: Some(3), ..Default::default() });
        assert!(env.is_empty(), "{env:?}");
    }

    #[test]
    fn browser_code_asks_in_auto_off_a_sandbox_machine() {
        let profiles = [profile("work")];
        assert_eq!(ask_tools(true, Mode::Auto, false, &profiles), [permissions::BROWSER_CODE.to_owned(), "mcp__browser_work__browser_run_code_unsafe".to_owned()]);
        assert!(ask_tools(true, Mode::Auto, true, &profiles).is_empty());
        assert!(ask_tools(true, Mode::Full, false, &profiles).is_empty());
        assert!(ask_tools(false, Mode::Auto, false, &profiles).is_empty());
    }

    #[test]
    fn the_platforms_site_deploys_and_outward_tools_come_to_equipes_gate_wherever_a_prompt_tool_answers() {
        let platform = [outside(crate::build_ahead::PLATFORM_SERVER)];
        let gated = platform_ask_tools(&platform, claude_code::Access::EditFiles);
        for name in crate::autonomy::PLATFORM_SITE_DEPLOY.iter().chain(crate::autonomy::PLATFORM_OUTWARD.iter()) {
            assert!(gated.contains(&format!("mcp__equipe-platform__{name}")), "{name}: {gated:?}");
        }
        assert!(gated.contains(&"mcp__equipe-platform__deploy_main".to_owned()), "landed main put live comes to the gate too: {gated:?}");
        assert!(!gated.iter().any(|t| t.ends_with("__generate_image") || t.ends_with("__qa_check")), "its other tools run on the allow rule");
        assert_eq!(platform_ask_tools(&platform, claude_code::Access::Ask), gated);
        // No prompt tool to answer: nothing added (a read-only turn refuses an ask; full bypasses).
        assert!(platform_ask_tools(&platform, claude_code::Access::ReadOnly).is_empty());
        assert!(platform_ask_tools(&platform, claude_code::Access::Full).is_empty());
        // Without the platform's server, nothing.
        assert!(platform_ask_tools(&[outside("mobbin")], claude_code::Access::EditFiles).is_empty());
        assert!(platform_ask_tools(&[], claude_code::Access::EditFiles).is_empty());
        // In Auto the server is allowed whole; the ask rules for its gated tools go beside that and outrank it.
        let tools = claude_tools(ToolsFor { outside: &platform, ..tools(Mode::Auto) });
        assert!(tools.allowed.contains(&"mcp__equipe-platform".to_owned()), "{:?}", tools.allowed);
    }

    #[test]
    fn only_a_member_editing_in_auto_is_fenced() {
        assert!(fenced(true, claude_code::Access::EditFiles, Mode::Auto, false));
        assert!(!fenced(true, claude_code::Access::EditFiles, Mode::Auto, true), "the machine is the sandbox");
        assert!(!fenced(true, claude_code::Access::EditFiles, Mode::Full, false));
        assert!(!fenced(true, claude_code::Access::ReadOnly, Mode::Auto, false));
        assert!(!fenced(false, claude_code::Access::EditFiles, Mode::Auto, false));
    }

    #[test]
    fn read_dirs_stay_read_only_unless_the_guard_keeps_them() {
        let add = [PathBuf::from("/home/acme")];
        let others = [PathBuf::from("/home/other")];
        assert_eq!(deny_rules(true, false, &add, &[], &others), ["Edit(//home/acme/**)", "Write(//home/acme/**)", "Read(//home/other/**)", "Edit(//home/other/**)"]);
        assert_eq!(deny_rules(true, true, &add, &[], &others), ["Read(//home/other/**)", "Edit(//home/other/**)"]);
        assert!(deny_rules(false, false, &add, &[], &others).is_empty());
    }

    #[test]
    fn every_roles_instructions_stay_unwritten_guard_or_not() {
        let pm = PathBuf::from("/eq/squads/acme/members/pm/instructions");
        let qa = PathBuf::from("/eq/squads/acme/members/qa/instructions");
        let rules = ["Edit(//eq/squads/acme/members/pm/instructions/**)", "Write(//eq/squads/acme/members/pm/instructions/**)", "Edit(//eq/squads/acme/members/qa/instructions/**)", "Write(//eq/squads/acme/members/qa/instructions/**)"];
        assert_eq!(deny_rules(true, true, std::slice::from_ref(&pm), &[pm.clone(), qa.clone()], &[]), rules);
        // Its own, added to read, isn't said twice.
        assert_eq!(deny_rules(true, false, std::slice::from_ref(&pm), &[pm.clone(), qa.clone()], &[]), rules);
        assert!(deny_rules(false, true, &[], &[pm, qa], &[]).is_empty());
    }

    #[test]
    fn no_fenced_command_reads_sign_ins_or_other_homes() {
        let private = private_paths(Path::new("/eq"), &[PathBuf::from("/eq/squads/other/home")]);
        assert_eq!(private[..2], ["/eq/browser".to_owned(), "/eq/credentials".to_owned()]);
        assert_eq!(private.last().map(String::as_str), Some("/eq/squads/other/home"));
    }

    #[test]
    fn a_member_never_asks_a_terminal_nobody_watches() {
        let t = claude_tools(tools(Mode::Auto));
        assert_eq!(t.allowed, [format!("mcp__{MCP_SERVER}")]);
        assert!(t.blocked.contains(&ENGINE_QUESTION_TOOL.to_owned()));
        assert!(t.blocked.iter().any(|r| r == "Bash(equipe browser:*)"));
        assert!(t.builtin.is_empty());
        let plain = claude_tools(ToolsFor { member_rules: false, mcp: false, ..tools(Mode::Auto) });
        assert!(plain.allowed.is_empty() && plain.blocked.is_empty(), "{plain:?}");
    }

    #[test]
    fn a_reviewer_verifies_and_never_publishes() {
        let t = claude_tools(ToolsFor { reviewer: true, ..tools(Mode::Auto) });
        for fetch in crate::review_gate::REVIEWER_FETCH {
            assert!(t.allowed.iter().any(|a| a == fetch), "{fetch}");
        }
        for refused in crate::review_gate::reviewer_blocked(MCP_SERVER) {
            assert!(t.blocked.contains(&refused), "{refused}");
        }
        let builder = claude_tools(tools(Mode::Auto));
        assert!(!builder.blocked.iter().any(|b| b == "Bash(git commit:*)"));
    }

    #[test]
    fn a_read_only_helper_has_no_tool_that_edits_and_a_member_reviewer_keeps_its_own() {
        let helper = claude_tools(ToolsFor { reviewer: true, helper: true, ..tools(Mode::Auto) });
        for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
            assert!(helper.blocked.iter().any(|b| b == tool), "{tool}");
        }
        for refused in crate::review_gate::reviewer_blocked(MCP_SERVER) {
            assert!(helper.blocked.contains(&refused), "{refused}");
        }
        // With one writing agent off nothing changes: a member reviewer's tools are what they were.
        let member = claude_tools(ToolsFor { reviewer: true, ..tools(Mode::Auto) });
        assert!(!member.blocked.iter().any(|b| b == "Edit" || b == "Write" || b == "MultiEdit"), "{:?}", member.blocked);
    }

    #[test]
    fn what_asks_in_ask_mode_runs_in_auto() {
        let profiles = [profile("work")];
        let outside = [outside("linear")];
        let with = |mode| claude_tools(ToolsFor { browses_freely: mode != Mode::Ask, profile_browsers: &profiles, desktop: true, design: true, phone: true, outside: &outside, ..tools(mode) });
        let ask = with(Mode::Ask);
        assert_eq!(ask.allowed, [format!("mcp__{MCP_SERVER}"), format!("mcp__{}", crate::phone::SERVER)]);
        let auto = with(Mode::Auto);
        assert_eq!(
            auto.allowed,
            [
                format!("mcp__{MCP_SERVER}"),
                format!("mcp__{}", browser::SERVER),
                "mcp__browser_work".to_owned(),
                format!("mcp__{DESKTOP_SERVER}"),
                format!("mcp__{DESIGN_SERVER}"),
                "mcp__linear".to_owned(),
                format!("mcp__{}", crate::phone::SERVER),
            ]
        );
    }

    #[test]
    fn the_squads_own_rules_are_a_members_only() {
        let rules = vec!["Bash(gh:*)".to_owned()];
        let member = claude_tools(ToolsFor { squad_rules: rules.clone(), ..tools(Mode::Auto) });
        assert!(member.allowed.contains(&"Bash(gh:*)".to_owned()));
        assert!(member.domains.len() >= permissions::ALLOWED_DOMAINS.len());
        let plain = claude_tools(ToolsFor { squad_rules: rules, member_rules: false, ..tools(Mode::Auto) });
        assert!(!plain.allowed.contains(&"Bash(gh:*)".to_owned()));
    }

    #[test]
    fn members_leave_unused_tools_out_and_the_pm_never_sets_up_google() {
        let member = claude_tools(tools(Mode::Auto));
        for unused in cost_levers::UNUSED_TOOLS {
            assert!(member.blocked.iter().any(|b| b == unused), "{unused}");
        }
        let plain = claude_tools(ToolsFor { member_rules: false, ..tools(Mode::Auto) });
        assert!(!plain.blocked.iter().any(|b| b == "Artifact"), "only a member's turn");
        let pm = claude_tools(ToolsFor { pm: true, ..tools(Mode::Auto) });
        for blocked in crate::build_ahead::PM_BLOCKED {
            assert!(pm.blocked.iter().any(|b| b == *blocked), "{blocked}");
        }
    }

    #[test]
    fn a_light_session_reads_and_looks_only() {
        assert_eq!(claude_tools(ToolsFor { lite: true, ..tools(Mode::Auto) }).builtin, ["Read", "Glob", "Grep"]);
    }
}
