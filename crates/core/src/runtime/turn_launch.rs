//! A turn on its engine, once [`Runtime::start_turn_with`] has planned it:
//! one struct per engine holding everything its turn needs, owned, and an
//! async `run` that drives the engine and reports back to the loop
//! ([`Internal`]) — its activity as events, its end as [`TurnDone`].
//!
//! - [`CodexCliTurn`]: the person's own Codex CLI (`codex app-server`), an
//!   agent with tools in the worktree.
//! - [`ResponsesTurn`]: Codex over OpenAI's Responses API, with no tools and
//!   no conversation of its own.
//! - [`ClaudeTurn`]: Claude Code.
//!
//! Each runs on a task of its own (`tokio::spawn(turn.run(internal))`); the
//! controls the loop keeps (steering, stop, wind-down) are the other ends of
//! the channels each holds.

use super::*;
use super::turn_plan::ClaudeTools;

/// What Codex asks goes to the person as Claude Code's permission prompts do:
/// as an approval of `asker`'s, for `run`. With nobody to ask, it is declined.
pub(super) async fn forward_codex_asks(mut ask_rx: UnboundedReceiver<codex_app::Ask>, asker: Option<MemberRef>, run: Option<equipe_protocol::rpc::RunKey>, forward: UnboundedSender<Internal>) {
    while let Some(ask) = ask_rx.recv().await {
        let Some(who) = &asker else {
            let _ = ask.answer.send(false);
            continue;
        };
        let (tx, rx) = oneshot::channel();
        let arguments = json!({ "tool_name": ask.tool, "input": ask.input });
        let call = ToolCall { squad: who.squad.clone(), member: who.member.clone(), name: permissions::APPROVE_TOOL.into(), arguments, run };
        let _ = forward.send(Internal::Ask(call, tx));
        let answer = ask.answer;
        tokio::spawn(async move {
            let allowed = rx.await.ok().and_then(|r| serde_json::from_str::<Value>(&r.text).ok()).is_some_and(|v| v["behavior"] == "allow");
            let _ = answer.send(allowed);
        });
    }
}

/// A turn on the person's own Codex CLI.
pub(super) struct CodexCliTurn {
    pub id: SessionId,
    pub binary: String,
    pub lang: crate::i18n::Lang,
    pub cwd: PathBuf,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access: claude_code::Access,
    pub resume: Option<String>,
    pub charter: Option<String>,
    pub servers: Option<Value>,
    pub writable: Vec<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Token Factory, or the provider the model names; `None`: OpenAI.
    pub provider: Option<codex_app::Provider>,
    /// The provider's name, to say in a failure, when it isn't Token Factory.
    pub provider_name: Option<String>,
    /// On NVIDIA's Token Factory: billed per token, no plan or limits.
    pub nebius: bool,
    /// The squad's cap on subagents at once.
    pub subagents: Option<u32>,
    pub compact_at: Option<u64>,
    /// Where a checking member's disposable copy of the project goes (`crate::check_copy`).
    pub copy_at: Option<PathBuf>,
    /// A model to go to when this one is refused.
    pub fallback: Option<codex_app::Fallback>,
    /// Refused as possibly unintended activity: the packet a fresh thread opens with.
    pub refused_retry: Option<String>,
    /// The member's name, when Claude is open to carry on after a refusal.
    pub claude_instead: Option<String>,
    /// The person's changes to the squad's folder, saved first.
    pub saved_first: Option<oneshot::Receiver<()>>,
    /// A browser just started may still be loading.
    pub browser: Option<u16>,
    /// Who its engine works for (`crate::engine_bind`).
    pub bind_as: Option<MemberRef>,
    pub steering: UnboundedReceiver<String>,
    /// What equipe itself says into the turn: a change to a copy's source undone.
    pub say_in_turn: UnboundedSender<String>,
    pub asks: UnboundedSender<codex_app::Ask>,
    pub stop: oneshot::Receiver<()>,
    pub stop_subagent: UnboundedReceiver<String>,
    pub ticket: Option<TicketId>,
}

impl CodexCliTurn {
    pub(super) async fn run(self, internal: UnboundedSender<Internal>) {
        let Self {
            id,
            binary,
            lang,
            cwd,
            prompt,
            model,
            effort,
            access,
            resume,
            charter,
            servers,
            writable,
            env,
            provider,
            provider_name,
            nebius,
            subagents,
            compact_at,
            copy_at,
            fallback,
            refused_retry,
            claude_instead,
            saved_first,
            browser,
            bind_as,
            steering: steer_rx,
            say_in_turn,
            asks: ask_tx,
            stop: stop_rx,
            stop_subagent: stop_sub_rx,
            ticket,
        } = self;
        let emit = |event| {
            let _ = internal.send(Internal::Event(Box::new(event)));
        };
        let mut streamed = false;
        let mut retried = false;
        // equipe's framing of a design session's turn goes as a developer message, the
        // person's words as theirs: OpenAI's safety check reads instructions in the
        // person's message that they didn't write as possibly unintended activity.
        let (asked, framing) = crate::design::session::framing_apart(&prompt);
        // A checking turn in its copy, told where it is; where no copy can be
        // made (no git, no copy-on-write), read-only as before.
        let mut cwd = cwd;
        let mut copy = None;
        if let Some(at) = copy_at {
            let project = cwd.clone();
            match tokio::task::spawn_blocking(move || crate::check_copy::prepare(&project, &at)).await {
                Ok(Ok(made)) => copy = Some(made),
                Ok(Err(why)) => crate::daemon_log!("equipe: session {id} checks read-only in {}: no copy ({why})", cwd.display()),
                Err(_) => {}
            }
        }
        let framing = match (&copy, framing) {
            (Some(made), framing) => {
                let note = crate::check_copy::framing(made, &cwd);
                Some(framing.map_or_else(|| note.clone(), |f| format!("{f}\n\n{note}")))
            }
            (None, framing) => framing,
        };
        if let Some(made) = &copy {
            cwd = made.cwd.clone();
        }
        // Its source checked as the turn goes, after each tool that could
        // write: a change undone at once, and the member told in the turn.
        let (poke, mut poked) = mpsc::unbounded_channel::<()>();
        let checker = copy.as_ref().map(|made| {
            let (root, internal) = (made.root.clone(), internal.clone());
            tokio::spawn(async move {
                while poked.recv().await.is_some() {
                    while poked.try_recv().is_ok() {}
                    let at = root.clone();
                    if let Ok(Ok(undone)) = tokio::task::spawn_blocking(move || crate::check_copy::undo_changes(&at)).await
                        && !undone.is_empty()
                    {
                        crate::daemon_log!("equipe: session {id} changed its copy's source; undone: {}", undone.join(", "));
                        let _ = say_in_turn.send(crate::check_copy::undone_note(&undone));
                        let text = crate::i18n::core(lang).fill("notice.check_copy_undone", &[("files", crate::check_copy::listed(&undone))]);
                        let _ = internal.send(Internal::Event(Box::new(Event::Notice { undo: None, session: id, text })));
                    }
                }
            })
        });
        let poke = checker.is_some().then_some(poke);
        let request = codex_app::TurnRequest {
            prompt: &asked,
            model: model.as_deref(),
            effort: effort.as_deref(),
            access,
            resume: resume.as_deref(),
            fork: false,
            fresh_prompt: None,
            web_search: false,
            instructions: charter.as_deref(),
            framing: framing.as_deref(),
            mcp_servers: servers.as_ref(),
            writable: &writable,
            checks: copy.is_some(),
            env: &env,
            provider: provider.as_ref(),
            subagents,
            compact_at,
        };
        // The person's changes to the squad's folder saved first (off the loop): what it writes is its own.
        if let Some(saved) = saved_first {
            let _ = saved.await;
        }
        if let Some(port) = browser {
            browser::ready(port, Duration::from_secs(90)).await;
        }
        let controls = codex_app::Controls { steering: Some(steer_rx), asks: Some(ask_tx), stop: Some(stop_rx), stop_subagent: Some(stop_sub_rx), fallback, refused_retry, ..Default::default() };
        let mut bound: Option<crate::engine_bind::Bound> = None;
        let mut spent_told = 0u64;
        let outcome = codex_app::run_turn_with(&binary, &cwd, request, controls, |activity| {
            if matches!(activity, Activity::Text(_)) {
                streamed = true;
            }
            if let (Some(poke), Activity::ToolDone(done)) = (&poke, &activity)
                && crate::check_copy::may_write(&done.name)
            {
                let _ = poke.send(());
            }
            match activity {
                // Said as it happens, in the person's words: the turn goes on afresh.
                Activity::RefusedRetried => {
                    retried = true;
                    crate::daemon_log!("equipe: OpenAI refused a turn of session {id} as possibly unintended activity; asked again in a fresh thread");
                    emit(Event::Notice { undo: None, session: id, text: crate::i18n::core(lang).get("notice.codex_refused_retry").to_owned() });
                }
                // Token Factory bills per token: no plan, no limits to show.
                Activity::Limits(_) if nebius => {}
                Activity::Limits(limits) => {
                    let _ = internal.send(Internal::CodexLimits(Some(limits)));
                }
                Activity::Engine { pid } => {
                    if let Some(member) = &bind_as {
                        bound = Some(crate::engine_bind::bind(pid, member.clone()));
                    }
                    let _ = internal.send(Internal::EngineStarted { session: id, pid });
                }
                Activity::SubagentHeard { id: sub } => {
                    let _ = internal.send(Internal::SubagentHeard { session: id, id: sub });
                }
                Activity::Settled(why) => {
                    let _ = internal.send(Internal::TurnSettled { session: id, why });
                }
                Activity::ModelRefused { model, instead } => {
                    let _ = internal.send(Internal::CodexModelRefused { session: id, model, instead: Some(instead) });
                }
                // The turn's running total, now and then: a ticket's budget holds mid-turn.
                Activity::Spent(tokens) => {
                    if tokens >= spent_told + SPENT_STEP {
                        spent_told = tokens;
                        let _ = internal.send(Internal::TurnSpent { session: id, tokens });
                    }
                }
                activity => {
                    evidence_in(&internal, id, &activity);
                    if let Some(event) = activity_event(id, activity) {
                        emit(event);
                    }
                }
            }
        })
        .await;
        // The engine is gone: nothing is bound to it any more.
        drop(bound);
        // Its copy's source looked at once more, the checks under way done first:
        // a change made at the very end is undone too, and the person told.
        drop(poke);
        if let Some(checker) = checker {
            let _ = checker.await;
        }
        if let Some(made) = &copy {
            let root = made.root.clone();
            if let Ok(Ok(undone)) = tokio::task::spawn_blocking(move || crate::check_copy::undo_changes(&root)).await
                && !undone.is_empty()
            {
                crate::daemon_log!("equipe: session {id} changed its copy's source at its turn's end; undone: {}", undone.join(", "));
                let text = crate::i18n::core(lang).fill("notice.check_copy_undone", &[("files", crate::check_copy::listed(&undone))]);
                emit(Event::Notice { undo: None, session: id, text });
            }
        }
        // Refused with nothing to fall back on: said before the turn's end, so its
        // failure is never taken for the engine's limit.
        if let Err(equipe_providers::Error::Backend { message, code }) = &outcome
            && let Some(refused) = codex_app::refused_model(message, code.as_deref())
            && !nebius
        {
            let refused = if refused.is_empty() { model.clone().unwrap_or_default() } else { refused };
            let _ = internal.send(Internal::CodexModelRefused { session: id, model: refused, instead: None });
        }
        // On Token Factory: what was asked of it, for the log — never the key or the text.
        if let (true, Ok(turn)) = (nebius, &outcome) {
            crate::daemon_log!("{}", nebius_log(model.as_deref().unwrap_or_default(), turn));
        }
        // Stopped: the turn's end was said already, and what follows it done.
        if outcome.as_ref().is_ok_and(|turn| turn.result.status == "interrupted") {
            return;
        }
        let thread = outcome.as_ref().ok().and_then(|turn| turn.thread_id.clone());
        // Refused by OpenAI's safety check, in the person's words — with Claude to carry on
        // on, when the member could — never the provider's raw line alone.
        if let Err(equipe_providers::Error::Backend { message, code }) = &outcome
            && !nebius
            && codex_app::refused_as_unintended(message, code.as_deref())
        {
            let (message, next) = refused_words(lang, message, retried, claude_instead.as_deref());
            crate::daemon_log!("equipe: OpenAI refused a turn of session {id} as possibly unintended activity{}", if retried { ", again in a fresh thread" } else { "" });
            emit(Event::Error { session: Some(id), message, next });
            emit(Event::TurnEnded { session: id, outcome: TurnOutcome::Failed, usage: None });
            let _ = internal.send(Internal::Done(TurnDone { session: id, prompt, reply: None, claude_session: thread, ticket, fresh_mark: None, began: None, handoff: false, resumed: None, strict: false }));
            return;
        }
        let result = outcome.map(|turn| turn.result).map_err(|err| if nebius { nebius_failure(err, provider_name.as_deref(), lang) } else { codex_cli_failure(err, lang) });
        let lost = !nebius && matches!(&result, Err((_, next)) if crate::engine_auth::lost_by(*next) == Some(Engine::Codex));
        let reply = finish_turn(&emit, id, result, streamed);
        if lost {
            let _ = internal.send(Internal::SignInLost { engine: Engine::Codex, session: id, prompt: prompt.clone() });
        }
        let _ = internal.send(Internal::Done(TurnDone { session: id, prompt, reply, claude_session: thread, ticket, fresh_mark: None, began: None, handoff: false, resumed: None, strict: false }));
    }
}

/// A turn of Codex over the Responses API: equipe sends the recent part of
/// the conversation each turn, never more than fits.
pub(super) struct ResponsesTurn {
    pub id: SessionId,
    pub client: reqwest::Client,
    pub cred: Credentials,
    pub version: String,
    pub prompt: String,
    pub model: String,
    pub charter: Option<String>,
    pub history: Vec<responses::Message>,
    pub effort: Option<String>,
    pub ticket: Option<TicketId>,
}

impl ResponsesTurn {
    pub(super) async fn run(self, internal: UnboundedSender<Internal>) {
        let Self { id, client, cred, version, prompt, model, charter, history, effort, ticket } = self;
        let emit = |event| {
            let _ = internal.send(Internal::Event(Box::new(event)));
        };
        let mut streamed = false;
        let request = responses::TurnRequest {
            prompt: &prompt,
            model: &model,
            instructions: charter.as_deref(),
            history: &history,
            effort: effort.as_deref(),
        };
        let result = responses::run_turn(&client, &cred, &version, request, |delta| {
            streamed = true;
            emit(Event::TextDelta { session: id, text: delta.to_owned() });
        })
        .await;
        let reply = finish_turn(&emit, id, result.map_err(codex_failure), streamed);
        let _ = internal.send(Internal::Done(TurnDone { session: id, prompt, reply, claude_session: None, ticket, fresh_mark: None, began: None, handoff: false, resumed: None, strict: false }));
    }
}

/// A turn on Claude Code.
pub(super) struct ClaudeTurn {
    /// Where it runs: the person's Claude Code, or a test's in memory ([`Seams::launcher`]).
    pub launcher: std::sync::Arc<dyn crate::launcher::EngineLauncher>,
    pub id: SessionId,
    pub binary: String,
    pub lang: crate::i18n::Lang,
    pub cwd: PathBuf,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access: claude_code::Access,
    pub resume: Option<String>,
    pub charter: Option<String>,
    pub memory: Option<PathBuf>,
    /// Its skills, as a plugin.
    pub plugin_dirs: Vec<PathBuf>,
    /// Directories it reads besides its own.
    pub add_dirs: Vec<PathBuf>,
    pub mcp_config: Option<String>,
    pub tools: ClaudeTools,
    pub ask_tools: Vec<String>,
    pub deny: Vec<String>,
    /// Fenced in by the operating system ([`turn_plan::fenced`]), with these.
    pub fenced: bool,
    pub private: Vec<String>,
    pub read_only: Vec<String>,
    pub writable: Vec<String>,
    /// The board's approval tool, where Claude Code asks it instead of a terminal.
    pub prompt_tool: Option<String>,
    pub env: Vec<(String, String)>,
    pub hooks: Option<Value>,
    pub compact_at: Option<u64>,
    /// The person's changes to the squad's folder, saved first.
    pub saved_first: Option<oneshot::Receiver<()>>,
    /// A browser just started may still be loading.
    pub browser: Option<u16>,
    /// Who its engine works for (`crate::engine_bind`).
    pub bind_as: Option<MemberRef>,
    pub steering: UnboundedReceiver<String>,
    /// A member's turn on a ticket, watched for guessing loops (`loop_guard`): where to say so.
    pub nudge: Option<(UnboundedSender<String>, TicketId)>,
    pub work_over: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub wind_down: oneshot::Receiver<()>,
    /// The Anthropic-compatible provider it runs on, by name.
    pub on_provider: Option<String>,
    /// On a gateway's endpoint (equipe credits, another base URL).
    pub on_gateway: bool,
    /// A ticket's worktree it writes: committed on its branch whatever ends the turn.
    pub checkpoint: Option<(Sandbox, TicketId)>,
    pub ticket: Option<TicketId>,
    /// The mark of the desk's new-conversation marker it wrote, handed back as it ends.
    pub fresh_mark: Option<u64>,
    /// The prompt profile a new conversation began with (`cost_levers::Profile`), kept with its name as it ends;
    /// `None` for a resumed one, whose profile is kept already.
    pub began: Option<crate::cost_levers::Profile>,
    /// It carried the packet a lean hand-off left (`Journal::lean_handoff`): once its conversation is named, the
    /// hand-off is over.
    pub handoff: bool,
    /// What it keeps of its conversation must be kept before it is taken up: on a team that builds directly, and for
    /// any turn of a lean conversation or a hand-off (see `Runtime`'s turn end).
    pub strict: bool,
}

impl ClaudeTurn {
    pub(super) async fn run(self, internal: UnboundedSender<Internal>) {
        let Self {
            launcher,
            id,
            binary,
            lang,
            cwd,
            prompt,
            model,
            effort,
            access,
            resume,
            charter,
            memory,
            plugin_dirs,
            add_dirs,
            mcp_config,
            tools: ClaudeTools { builtin, allowed, blocked, outward, domains },
            ask_tools,
            deny,
            fenced,
            private,
            read_only,
            writable,
            prompt_tool,
            env,
            hooks,
            compact_at,
            saved_first,
            browser,
            bind_as,
            steering: steer_rx,
            nudge,
            work_over: over,
            wind_down: wind_rx,
            on_provider,
            on_gateway,
            checkpoint,
            ticket,
            fresh_mark,
            began,
            handoff,
            strict,
        } = self;
        let emit = |event| {
            let _ = internal.send(Internal::Event(Box::new(event)));
        };
        let mut streamed = false;
        let request = claude_code::TurnRequest {
            prompt: &prompt,
            model: model.as_deref(),
            access,
            resume: resume.as_deref(),
            fork: false,
            tools: &builtin,
            charter: charter.as_deref(),
            plugin_dirs: &plugin_dirs,
            memory: memory.as_deref(),
            add_dirs: &add_dirs,
            mcp_config: mcp_config.as_deref(),
            allowed_tools: &allowed,
            disallowed_tools: &blocked,
            ask_tools: &ask_tools,
            deny: &deny,
            sandbox: fenced.then_some(claude_code::Sandbox {
                allowed_domains: &domains,
                ask: &outward,
                deny_read: &private,
                deny_write: &read_only,
                allow_write: &writable,
            }),
            prompt_tool: prompt_tool.as_deref(),
            env: &env,
            effort: effort.as_deref(),
            hooks: hooks.as_ref(),
            compact_at,
        };
        // The person's changes to the squad's folder saved first (off the loop): what it writes is its own.
        if let Some(saved) = saved_first {
            let _ = saved.await;
        }
        // A browser just started may still be loading.
        if let Some(port) = browser {
            browser::ready(port, Duration::from_secs(90)).await;
        }
        let mut plan = engines::ToldPlan::default();
        let mut bound: Option<crate::engine_bind::Bound> = None;
        let mut spent_told = 0u64;
        let mut guard = crate::loop_guard::Guard::default();
        let controls = claude_code::Controls { steering: Some(steer_rx), work_over: Some(over), wind_down: Some(wind_rx), ..Default::default() };
        let mut on_activity = |activity: Activity| {
            if matches!(activity, Activity::Text(_)) {
                streamed = true;
            }
            if let Activity::Engine { pid } = activity {
                if let Some(member) = &bind_as {
                    bound = Some(crate::engine_bind::bind(pid, member.clone()));
                }
                let _ = internal.send(Internal::EngineStarted { session: id, pid });
                return;
            }
            if let Activity::Settled(why) = activity {
                let _ = internal.send(Internal::TurnSettled { session: id, why });
                return;
            }
            // The turn's running total, now and then: a ticket's budget holds mid-turn.
            if let Activity::Spent(tokens) = activity {
                if tokens >= spent_told + SPENT_STEP {
                    spent_told = tokens;
                    let _ = internal.send(Internal::TurnSpent { session: id, tokens });
                }
                return;
            }
            if let (Activity::Tool { name, target, .. }, Some((tx, ticket))) = (&activity, &nudge)
                && let Some(said) = guard.heard(name, target.as_deref().unwrap_or(""))
            {
                let _ = tx.send(said.text.clone());
                let _ = internal.send(Internal::Guarded { session: id, ticket: *ticket, kind: said.kind, count: said.count });
            }
            if let Some(event) = plan.heard(&activity, std::time::Instant::now()).and_then(|again| activity_event(id, again)) {
                emit(event);
            }
            evidence_in(&internal, id, &activity);
            if let Some(event) = activity_event(id, activity) {
                emit(event);
            }
        };
        let outcome = launcher.run_claude_turn(&binary, &cwd, request, controls, &mut on_activity).await;
        // The engine is gone: nothing is bound to it any more.
        drop(bound);
        let claude_session = outcome.as_ref().ok().and_then(|turn| turn.session_id.clone());
        // On a provider's endpoint a refused key is the provider's, not the person's Claude sign-in.
        // On equipe credits the gateway's key is equipe's: a refusal is the gateway's, never a Claude sign-out.
        let result = outcome.map(|turn| turn.result).map_err(|err| match &on_provider {
            Some(provider) => provider_claude_failure(err, provider, lang),
            None if on_gateway => gateway_claude_failure(err, lang),
            None => claude_failure(err),
        });
        let lost = on_provider.is_none() && !on_gateway && matches!(&result, Err((_, next)) if crate::engine_auth::lost_by(*next) == Some(Engine::Claude));
        if let Some((sandbox, ticket)) = checkpoint {
            let how = if result.is_ok() { "turn ended" } else { "turn stopped" };
            let _ = tokio::task::spawn_blocking(move || checkpoint_commit(&sandbox, ticket, how)).await;
        }
        let reply = finish_turn(&emit, id, result, streamed);
        // After the error is told: the screens hear what it was, then why.
        if lost {
            let _ = internal.send(Internal::SignInLost { engine: Engine::Claude, session: id, prompt: prompt.clone() });
        }
        let _ = internal.send(Internal::Done(TurnDone { session: id, prompt, reply, claude_session, ticket, fresh_mark, began, handoff, resumed: resume.clone(), strict }));
    }
}
