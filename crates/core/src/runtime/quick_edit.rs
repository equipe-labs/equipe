//! The quick-edit lane in the runtime (`crate::quick_edit`): on a hosted team
//! whose switch is on (the default), a message the person sends to the PM's conversation
//! that is routed as a small visible edit is taken by the lane instead of
//! the PM. The builder's steps show in that conversation as they happen, its
//! reply is said there, the change lands on main and goes live at once
//! (`go_live`, without the usual quiet time). A question it asks is said the
//! same way, and the person's next message there is its answer. A request it
//! hands over goes to the PM as it would have, with the builder's note in the
//! PM's briefing; the person's message is not shown twice.
//!
//! Routing ([`route`]): code turns away what is plainly no edit at once; the
//! rest is put to a small model off the loop, with every project of the squad
//! (it names the one meant; only a squad of one project, or a project on the
//! screen, needs no name). While it answers (about half a second, never more
//! than [`route::ROUTER_TIMEOUT`]) the message waits unshown, and what the
//! person says meanwhile waits behind it, taken in as it came (once) and kept
//! with the project and screen it was said from; then the message is shown
//! once, by the lane or by the PM's path exactly as it would have been, and
//! what waited follows in order. Before the lane starts, everything that let
//! it is looked at again: the switch, the conversation, the very project
//! (its folder, not only its name), and that it is free.
//!
//! A project is free for the lane when the person hasn't paused it (no pause
//! in force for it, `crate::stops`), no engineer is building on it (no code
//! ticket under way on it, one without a project counting as on the squad's
//! first) and its state could be read: a failed read is a no. Its name must
//! be the squad's only one alike in case. While the lane works on a project,
//! no code ticket of it starts; and right before the change lands on main,
//! the builder's deploy asks the runtime once more ([`Note::MayLand`]).
//!
//! On for hosted teams unless the team's machine turns it off
//! (`quick_edit::Switch`, `quick_edit::HOSTED_DEFAULT`); nothing here runs for
//! anyone else. Messages the person sends while the lane works
//! wait for it, then go their own way.

use super::*;
use crate::quick_edit::{self as qe, agent, record, route, tools};

/// The lane's state in the runtime.
#[derive(Default)]
pub(super) struct Lanes {
    /// The request under way, by squad: one at a time per squad.
    running: HashMap<String, Running>,
    /// A message the router is reading, by squad.
    routing: HashMap<String, Routing>,
    /// The last routing's number: a router's answer is for the routing it was asked in.
    generation: u64,
    /// A question the builder asked in a conversation, waiting for the answer.
    asked: HashMap<SessionId, Asked>,
    /// What the person said meanwhile, in that conversation, in order.
    queued: HashMap<SessionId, Vec<Waiting>>,
    /// A message already shown in its conversation, handed to the PM after: not shown again.
    pub(super) shown: HashSet<(SessionId, String)>,
    /// Projects (squad, key) whose next landing goes live without waiting.
    pub(super) now: HashSet<(String, String)>,
}

/// A message said while the lane routed or worked, as it came in: already
/// taken in (`Runtime::person_said` and the rest), it is only delivered later.
pub(super) struct Waiting {
    /// Sent with `Command::SubmitLater`.
    later: bool,
    text: String,
    /// The project it was said about, as it was then (`None`: the whole squad).
    about: Option<String>,
    /// Said from the person's phone.
    phone: bool,
}

struct Running {
    session: SessionId,
    project: PathBuf,
}

struct Routing {
    session: SessionId,
    generation: u64,
}

struct Asked {
    at: u64,
    ask: String,
    question: String,
    /// The project the request was on: the answer goes on there.
    project: PathBuf,
}

/// How long the builder's question waits for its answer.
const ANSWER_WAIT: u64 = 30 * 60;

/// News from a request under way.
pub(super) enum Note {
    Step { session: SessionId, step: agent::Step },
    Done(Box<Finished>),
    Routed(Box<Routed>),
    /// The builder's deploy asks whether its change may land on `project` now.
    MayLand { squad: String, project: PathBuf, reply: oneshot::Sender<Result<(), String>> },
}

pub(super) struct Finished {
    squad: String,
    session: SessionId,
    id: String,
    project: PathBuf,
    ask: String,
    outcome: Option<agent::Outcome>,
    error: Option<String>,
    effort: String,
    /// The builder's question and the person's answer, when this went on from one.
    earlier: Option<String>,
}

/// A message the router read, and what it said.
pub(super) struct Routed {
    squad: String,
    session: SessionId,
    generation: u64,
    /// As it was said (the platform's notes in it too).
    text: String,
    /// The person's own words in it.
    words: String,
    /// The project it was said about, as it was then (`None`: the whole squad).
    about: Option<String>,
    /// Said from the person's phone.
    phone: bool,
    id: String,
    /// The projects the router was shown, as folders, in the order of their names.
    candidates: Vec<PathBuf>,
    /// Whether the person's earlier quick edits on its project were looked at already (its project was known).
    followed: bool,
    routed: route::Classified,
}

impl Runtime {
    /// Whether the lane routes or works in conversation `id` now: what is said there waits behind it.
    pub(super) fn quick_holds(&self, id: SessionId) -> bool {
        let Some(squad) = self.sessions.get(&id).and_then(|s| s.squad.as_deref()) else { return false };
        self.quick.running.get(squad).is_some_and(|r| r.session == id) || self.quick.routing.get(squad).is_some_and(|r| r.session == id)
    }

    /// Conversation `id` closed, or opened anew: nothing the lane held for it
    /// carries over (a message being routed, what waited, a question asked).
    pub(super) fn quick_forget(&mut self, id: SessionId) {
        self.quick.routing.retain(|_, r| r.session != id);
        let dropped = self.quick.queued.remove(&id).map_or(0, |q| q.len());
        self.quick.asked.remove(&id);
        self.quick.shown.retain(|(s, _)| *s != id);
        if dropped > 0 {
            crate::daemon_log!("equipe: conversation {id} closed with {dropped} messages waiting for the quick-edit lane; dropped");
        }
    }

    /// Keep what the person said in `id` until the lane is done there; taken in already.
    pub(super) fn quick_wait(&mut self, id: SessionId, text: String, later: bool) {
        let about = self.looking_at(id);
        let phone = self.on_phone;
        self.quick.queued.entry(id).or_default().push(Waiting { later, text, about, phone });
    }

    /// Whether the lane takes the person's `text`, said in conversation `id`:
    /// it is then under way (or being routed, or waiting behind a request under
    /// way), and nothing else is to be done with it now. `Runtime::said_about`
    /// as the message left it.
    pub(super) fn quick_edit_takes(&mut self, id: SessionId, text: &str) -> bool {
        let Some(s) = self.sessions.get(&id) else { return false };
        if !s.is_pm() || s.work.is_some() {
            return false;
        }
        let Some(squad) = s.squad.clone() else { return false };
        // A request under way, or a message being routed: what is said meanwhile in its conversation waits behind it.
        if self.quick_holds(id) {
            self.quick_wait(id, text.to_owned(), false);
            return true;
        }
        if self.quick.running.contains_key(&squad) || self.quick.routing.contains_key(&squad) {
            return false;
        }
        let busy = s.is_working() || s.is_preparing();
        if !crate::cost_levers::credits_profile() || busy || quick_switch() == qe::Switch::Off {
            // Not the lane's now: a question its builder asked here is no longer waiting for this answer.
            self.quick.asked.remove(&id);
            return false;
        }
        let switch = quick_switch();
        let words: String = split_said(text, &self.system_said).into_iter().filter(|(system, _)| !system).map(|(_, part)| part).collect::<Vec<_>>().join("\n\n");
        let projects = match self.quick_projects(&squad) {
            Ok(p) if !alike_names(&p) => p,
            Ok(_) => {
                crate::daemon_log!("equipe: {squad}: two projects go by one name: the quick-edit lane leaves the message to the PM");
                self.quick.asked.remove(&id);
                return false;
            }
            Err(e) => {
                crate::daemon_log!("equipe: {squad}: the quick-edit lane couldn't read the squad's projects ({e}); the PM's");
                self.quick.asked.remove(&id);
                return false;
            }
        };
        let now = now_secs();
        // The answer to the builder's question: the request goes on where it was, not routed again.
        if let Some(a) = self.quick.asked.remove(&id).filter(|a| now.saturating_sub(a.at) < ANSWER_WAIT) {
            let free = projects.contains(&a.project) && self.quick_blocked(&squad, &a.project).is_none();
            let gw = agent::Gateway::from_env();
            let (Some(gw), true) = (gw, free) else {
                // Not the lane's any more: the PM has it, and what it answers.
                if let Some(s) = self.sessions.get_mut(&id) {
                    s.briefing.push(format!(
                        "equipe's quick-edit builder asked the person about their request (\"{}\"): {} Their next message answers it; the request is yours now.",
                        clip(&a.ask, 200),
                        clip(&a.question, 300)
                    ));
                }
                return false;
            };
            let name = board::project_name(&a.project);
            self.quick_follow_up(&squad, &a.project, &name, &words);
            let earlier = format!("You asked the person: {}\nThey answered: {}", a.question, words.trim());
            self.publish_said(id, text, false);
            self.quick_start(gw, id, squad, a.project, request_id(), a.ask, Some(earlier));
            return true;
        }
        if route::precheck(&words, self.attachments_in(&words)) != route::Route::Quick {
            return false;
        }
        // Which project: the one on the screen, else the squad's only one; with several and none on the
        // screen, the router is shown them all and must name one. Whether it is free is looked at once
        // it is known: a project left out could make another the only one shown.
        let looking_at = self.looking_at(id);
        let known = match &looking_at {
            Some(n) => match projects.iter().find(|p| board::project_name(p) == *n) {
                Some(p) => Some(p.clone()),
                None => return false,
            },
            None if projects.len() == 1 => projects.first().cloned(),
            None => None,
        };
        let candidates: Vec<PathBuf> = match &known {
            Some(project) => vec![project.clone()],
            None => projects,
        };
        // None of them free: nothing the router could pick (the call saved). One known and not free: the same.
        let free: Vec<Option<&'static str>> = candidates.iter().map(|p| self.quick_blocked(&squad, p)).collect();
        if let Some(why) = free.iter().copied().flatten().next().filter(|_| free.iter().all(Option::is_some)) {
            crate::daemon_log!("equipe: {squad}: the quick-edit lane leaves a message to the PM ({why})");
            return false;
        }
        if let Some(project) = &known {
            self.quick_follow_up(&squad, project, &board::project_name(project), &words);
        }
        let router = route::Router::read();
        if router == route::Router::Keywords && (known.is_none() || route::route(&words, 0) != route::Route::Quick) {
            return false;
        }
        let rid = request_id();
        // The comparison group is picked before the router is asked: its requests cost nothing to route.
        match switch.pick(qe::roll(&words)) {
            Some(true) => {}
            Some(false) => {
                let name = known.as_deref().map(board::project_name).unwrap_or_default();
                let _ = record::append(&self.config.home, &record::Record::control(&rid, now, &squad, &name, &words));
                return false;
            }
            None => return false,
        }
        let Some(gw) = agent::Gateway::from_env() else { return false };
        if router == route::Router::Keywords {
            let Some(project) = known else { return false };
            self.publish_said(id, text, false);
            self.quick_start(gw, id, squad, project, rid, words, None);
            return true;
        }
        // To the router, off the loop: the message waits unshown until it answers.
        let ask = route::Ask {
            projects: candidates.iter().map(|p| board::project_name(p)).collect(),
            looking_at: known.as_ref().and(looking_at),
            message: words.clone(),
        };
        let gw = gw.for_router(known.as_deref().map(board::project_name).as_deref(), &rid);
        self.quick.generation += 1;
        let generation = self.quick.generation;
        self.quick.routing.insert(squad.clone(), Routing { session: id, generation });
        let pending = Routed {
            squad,
            session: id,
            generation,
            text: text.to_owned(),
            words,
            about: self.looking_at(id),
            phone: self.on_phone,
            id: rid,
            candidates,
            followed: known.is_some(),
            routed: route::Classified { verdict: route::Verdict::Fuller("router_pending"), tokens: qe::Tokens::default(), secs: 0.0 },
        };
        let internal = self.internal.clone();
        tokio::spawn(async move {
            let routed = route::classify(&gw, &ask, route::ROUTER_TIMEOUT).await;
            let _ = internal.send(Internal::QuickEdit(Note::Routed(Box::new(Routed { routed, ..pending }))));
        });
        true
    }

    /// The router answered about a message: to the lane if everything that let
    /// it still holds, else to the PM as it would have gone. Shown once, either way,
    /// from the project and screen it was said from; then what was said meanwhile, in order.
    async fn quick_edit_routed(&mut self, routed: Routed) {
        let Routed { squad, session, generation, text, words, about, phone, id, candidates, followed, routed } = routed;
        let current = self.quick.routing.get(&squad).is_some_and(|r| r.session == session && r.generation == generation);
        // Asked for a conversation closed since (perhaps opened again under its number): not this one's to show or do.
        if !current {
            crate::daemon_log!("equipe: {squad}: the quick-edit router ({id}) answered for a conversation closed since; its message is dropped");
            return;
        }
        self.quick.routing.remove(&squad);
        // The conversation closed meanwhile, or is no longer this squad's PM desk: nowhere to show it or what waited.
        let alive = self.sessions.get(&session).is_some_and(|s| s.squad.as_deref() == Some(squad.as_str()) && s.is_pm() && s.work.is_none());
        if !alive {
            let dropped = self.quick.queued.remove(&session).map_or(0, |q| q.len());
            self.quick.asked.remove(&session);
            crate::daemon_log!("equipe: {squad}: the quick-edit router ({id}) answered for a conversation that is gone; its message and {dropped} waiting are dropped");
            return;
        }
        let taken = match &routed.verdict {
            route::Verdict::Quick { project } => match candidates.iter().find(|p| board::project_name(p) == *project) {
                Some(p) => self.quick_still_free(session, &squad, p),
                None => Err("router_project"),
            },
            route::Verdict::Fuller(why) => Err(*why),
        };
        let gw = agent::Gateway::from_env();
        crate::daemon_log!(
            "equipe: {squad}: the quick-edit router ({id}, {:.2}s, {} tokens in, {} out): {}",
            routed.secs,
            routed.tokens.prompt(),
            routed.tokens.output,
            match &taken {
                Ok(p) => format!("the lane's, on {}", board::project_name(p)),
                Err(why) => format!("the PM's ({why})"),
            }
        );
        // As it was said: the project it was about, the screen it came from.
        let screen = std::mem::replace(&mut self.on_phone, phone);
        self.note_screen(session);
        self.said_about = Some(about);
        match (taken, gw) {
            (Ok(project), Some(gw)) => {
                self.publish_said(session, &text, false);
                if !followed {
                    self.quick_follow_up(&squad, &project, &board::project_name(&project), &words);
                }
                self.quick_start(gw, session, squad, project, id, words, None);
            }
            _ => self.submit_to_pm(session, text).await,
        }
        self.said_about = None;
        self.on_phone = screen;
        self.quick_deliver_waiting(session).await;
    }

    /// What the person said in `id` while the lane held it, delivered in order
    /// as it would have been then, unless the lane holds it again (one of them
    /// routed): the rest wait on.
    async fn quick_deliver_waiting(&mut self, id: SessionId) {
        let mut waiting = self.quick.queued.remove(&id).unwrap_or_default().into_iter();
        while let Some(w) = waiting.next() {
            if self.quick_holds(id) {
                let mut rest = vec![w];
                rest.extend(waiting);
                rest.extend(self.quick.queued.remove(&id).unwrap_or_default());
                self.quick.queued.insert(id, rest);
                return;
            }
            let screen = std::mem::replace(&mut self.on_phone, w.phone);
            self.note_screen(id);
            self.said_about = Some(w.about);
            if w.later {
                self.submit_later(id, w.text).await;
            } else if !self.quick_edit_takes(id, &w.text) {
                self.submit_to_pm(id, w.text).await;
            }
            self.said_about = None;
            self.on_phone = screen;
        }
    }

    /// `project` of `squad`, when the lane may still take a request on it
    /// from conversation `id` now: else why not.
    fn quick_still_free(&mut self, id: SessionId, squad: &str, project: &Path) -> Result<PathBuf, &'static str> {
        if !crate::cost_levers::credits_profile() || quick_switch() == qe::Switch::Off {
            return Err("switched_off");
        }
        let free = self.sessions.get(&id).is_some_and(|s| s.is_pm() && s.work.is_none() && !s.is_working() && !s.is_preparing());
        if !free || self.quick.running.contains_key(squad) {
            return Err("busy");
        }
        let projects = self.quick_projects(squad).map_err(|_| "unknown")?;
        if alike_names(&projects) {
            return Err("ambiguous");
        }
        let project = projects.into_iter().find(|p| p == project).ok_or("gone")?;
        match self.quick_blocked(squad, &project) {
            Some(why) => Err(why),
            None => Ok(project),
        }
    }

    /// The squad's projects, or why they couldn't be read.
    fn quick_projects(&mut self, squad: &str) -> Result<Vec<PathBuf>, String> {
        self.journal(squad).ok_or("the squad's journal couldn't be opened")?.projects().map_err(|e| e.to_string())
    }

    /// Why the lane may not take a request on `project` now, if it may not:
    /// the person paused it (`held`), an engineer builds on it (`busy_project`),
    /// or that couldn't be read (`unknown`).
    fn quick_blocked(&mut self, squad: &str, project: &Path) -> Option<&'static str> {
        match self.quick_project_state(squad, project) {
            Ok(why) => why,
            Err(e) => {
                crate::daemon_log!("equipe: {squad}: whether {} is free for the quick-edit lane couldn't be read: {e}", board::project_name(project));
                Some("unknown")
            }
        }
    }

    /// `held`, `busy_project` or nothing, read from the journal: an error when it can't be.
    fn quick_project_state(&mut self, squad: &str, project: &Path) -> Result<Option<&'static str>, String> {
        let name = board::project_name(project);
        let on_it = |p: &Path| p == project || board::project_name(p) == name;
        // A run at work on it now.
        let at_work = self.sessions.values().any(|s| s.squad.as_deref() == Some(squad) && s.work.as_ref().is_some_and(|w| w.kind == TicketKind::Code && on_it(&w.project)));
        let journal = self.journal(squad).ok_or("the squad's journal couldn't be opened")?;
        let stops = journal.stops().in_force_checked().map_err(|e| e.to_string())?;
        if crate::stops::pause_for(&stops, Some(&name)).is_some() {
            return Ok(Some("held"));
        }
        // A code ticket on it under way (its run between turns, or not back yet after a restart);
        // one that names no project works on the squad's first, as its run does.
        let first = journal.projects().map_err(|e| e.to_string())?.into_iter().next();
        let board = journal.board().map_err(|e| e.to_string())?;
        let under_way = board.iter().any(|t| t.kind == TicketKind::Code && t.status == TicketStatus::InProgress && t.project.as_deref().or(first.as_deref()).is_some_and(on_it));
        Ok((at_work || under_way).then_some("busy_project"))
    }

    /// Before a dispatch: no code ticket starts on a project the lane is changing.
    pub(super) fn hold_for_quick_edit(&self, squad: &str, tickets: &mut Vec<Ticket>) {
        let Some(running) = self.quick.running.get(squad) else { return };
        let first = self.projects_cached(squad).into_iter().next();
        tickets.retain(|t| !(t.kind == TicketKind::Code && t.status == TicketStatus::Todo && t.project.as_ref().or(first.as_ref()) == Some(&running.project)));
    }

    /// The builder's deploy asks whether its change may land on `project` now.
    fn quick_may_land(&mut self, squad: &str, project: &Path) -> Result<(), String> {
        let projects = self.quick_projects(squad).map_err(|e| format!("the squad's projects couldn't be read ({e})"))?;
        if !projects.iter().any(|p| p == project) {
            return Err("the project is no longer the squad's".into());
        }
        match self.quick_project_state(squad, project) {
            Ok(None) => Ok(()),
            Ok(Some("held")) => Err("the person paused this project's work".into()),
            Ok(Some(_)) => Err("an engineer is building on this project now".into()),
            Err(e) => Err(format!("whether the project is free couldn't be read ({e})")),
        }
    }

    /// The lane takes `ask` on `project`, said in conversation `id`, as request `rid`: under way, off the loop.
    #[allow(clippy::too_many_arguments)]
    fn quick_start(&mut self, gw: agent::Gateway, id: SessionId, squad: String, project: PathBuf, rid: String, ask: String, earlier: Option<String>) {
        let project_name = board::project_name(&project);
        self.quick.running.insert(squad.clone(), Running { session: id, project: project.clone() });
        crate::daemon_log!("equipe: {squad}: the quick-edit lane takes a request on {project_name} ({rid})");
        let settings = agent::Settings::default();
        let effort = settings.effort.clone();
        let (internal, home) = (self.internal.clone(), self.config.home.clone());
        // Asked from the deploy, off the loop: the runtime answers between its other work.
        let (asks, gate_squad, gate_project) = (internal.clone(), squad.clone(), project.clone());
        let gate: tools::Gate = Box::new(move || {
            let (reply, answer) = oneshot::channel();
            let note = Note::MayLand { squad: gate_squad.clone(), project: gate_project.clone(), reply };
            if asks.send(Internal::QuickEdit(note)).is_err() {
                return Err("equipe is stopping".into());
            }
            answer.blocking_recv().unwrap_or_else(|_| Err("equipe didn't answer".into()))
        });
        tokio::spawn(async move {
            let (p2, h2, r2) = (project.clone(), home.clone(), rid.clone());
            let cut = tokio::task::spawn_blocking(move || tools::Workspace::cut(&p2, &h2, &r2, tools::Land::Main)).await.unwrap_or_else(|e| Err(e.to_string()));
            let mut done = Finished { squad, session: id, id: rid.clone(), project, ask: ask.clone(), outcome: None, error: None, effort, earlier: earlier.clone() };
            match cut {
                Err(e) => done.error = Some(e),
                Ok(ws) => {
                    let steps = internal.clone();
                    let gw = gw.tagged(&project_name, &rid);
                    let mut builder = tools::Tools::new(ws);
                    builder.gate = Some(gate);
                    let (out, tools) = agent::run(&gw, &settings, builder, &ask, earlier.as_deref(), move |step| {
                        let _ = steps.send(Internal::QuickEdit(Note::Step { session: id, step }));
                    })
                    .await;
                    let _ = tokio::task::spawn_blocking(move || tools.ws.remove()).await;
                    done.outcome = Some(out);
                }
            }
            let _ = internal.send(Internal::QuickEdit(Note::Done(Box::new(done))));
        });
    }

    /// How many files came with the person's words that are not pictures.
    fn attachments_in(&self, words: &str) -> usize {
        let uploads = crate::gateway::uploads_dir(&self.config.home);
        let uploads = uploads.to_string_lossy();
        words
            .split_whitespace()
            .filter(|w| w.contains(uploads.as_ref()))
            .filter(|w| !["png", "jpg", "jpeg", "webp", "gif", "svg"].iter().any(|e| w.to_ascii_lowercase().trim_end_matches([')', ']', '.', ',']).ends_with(e)))
            .count()
    }

    /// The person wrote about `project`: the lane's changes to it in the day
    /// before are marked asked again, or undone, or neither. Off the loop.
    fn quick_follow_up(&self, squad: &str, project: &Path, name: &str, words: &str) {
        let home = self.config.home.clone();
        if !record::path(&home).exists() {
            return;
        }
        let (squad, repo, name, words) = (squad.to_owned(), project.to_owned(), name.to_owned(), words.to_owned());
        tokio::task::spawn_blocking(move || {
            record::follow_up(&home, &squad, &name, &words, now_secs(), |c| record::undone(&repo, c));
        });
    }

    pub(super) async fn quick_edit_note(&mut self, note: Note) {
        match note {
            Note::Step { session, step } => match step {
                agent::Step::Tool { name, target } => self.publish(Event::ToolUse { session, tool: name, target, label: None, background: false }),
                agent::Step::ToolDone { name, target, ok } => {
                    let outcome = equipe_protocol::ToolOutcome { ok, ..Default::default() };
                    self.publish(Event::ToolResult { session, tool: name, target, outcome });
                }
            },
            Note::Done(done) => self.quick_edit_done(*done).await,
            Note::Routed(routed) => self.quick_edit_routed(*routed).await,
            Note::MayLand { squad, project, reply } => {
                let may = self.quick_may_land(&squad, &project);
                if let Err(why) = &may {
                    crate::daemon_log!("equipe: {squad}: a quick edit on {} doesn't land: {why}", board::project_name(&project));
                }
                let _ = reply.send(may);
            }
        }
    }

    async fn quick_edit_done(&mut self, done: Finished) {
        let Finished { squad, session, id, project, ask, outcome, error, effort, earlier } = done;
        self.quick.running.remove(&squad);
        // Code tickets on the project waited for the lane: they may start now.
        let _ = self.internal.send(Internal::Dispatch);
        let name = board::project_name(&project);
        let outcome = match (outcome, error) {
            (Some(o), _) => o,
            (None, why) => agent::Outcome {
                ending: agent::Ending::Failed { why: why.unwrap_or_default() },
                calls: Vec::new(),
                tokens: qe::Tokens::default(),
                cost: 0.0,
                wall_secs: 0.0,
                checks: Vec::new(),
                picked: Vec::new(),
                sizes: agent::Sizes::default(),
                picture: None,
                tools: Vec::new(),
                guarded: Vec::new(),
            },
        };
        let rec = record::Record::of(&id, now_secs(), &squad, &name, &ask, &outcome, qe::MODEL, &effort);
        if let Err(e) = record::append(&self.config.home, &rec) {
            crate::daemon_log!("equipe: {squad}: a quick edit's record wasn't kept: {e}");
        }
        crate::daemon_log!("equipe: {squad}: quick edit {id} on {name}: {} in {} calls, ${:.4}, {:.0}s", rec.ending, rec.calls, rec.cost_usd, rec.wall_secs);
        match outcome.ending {
            agent::Ending::Deployed { reply, summary, files, .. } => {
                let mut text = reply;
                if let Some(picture) = &outcome.picture {
                    text.push_str(&format!("\n\n![]({})", picture.display()));
                }
                self.quick_say(session, text);
                self.brief_pm(
                    &squad,
                    format!("The person asked for a small change on {name} (\"{}\"); equipe's quick-edit builder made it ({summary}; {}), it is on main and going live, and they were told. Nothing to do unless they ask for more.", clip(&ask, 200), files.join(", ")),
                    None,
                );
                self.quick.now.insert((squad.clone(), super::deploys::key_of(&project)));
                self.go_live_landed(&squad, project, None);
            }
            agent::Ending::Replied { reply } => self.quick_say(session, reply),
            agent::Ending::Asked { question, options } => {
                let mut text = question.clone();
                for o in &options {
                    text.push_str(&format!("\n- {o}"));
                }
                self.quick_say(session, text);
                self.quick.asked.insert(session, Asked { at: now_secs(), ask: ask.clone(), question, project });
            }
            agent::Ending::HandedOff { note, reason } => {
                let answered = earlier.is_some();
                // Code's own refusal for security files (never the builder's words): kept whole, its files and the
                // review it needs; only what is free text is cut short.
                let (kept, note) = match reason.as_str() {
                    tools::SECURITY => (Some(hand_off_note(&note, &reason)), earlier),
                    _ => (None, Some(match &earlier {
                        Some(e) => format!("{note}\n{e}"),
                        None => note,
                    })),
                };
                self.quick_hand_over(session, &ask, kept, note, answered).await;
            }
            agent::Ending::Failed { why } => {
                crate::daemon_log!("equipe: {squad}: quick edit {id} failed: {}", clip(&why, 300));
                self.quick_hand_over(session, &ask, None, earlier, false).await;
            }
        }
        // What they said meanwhile goes its own way now.
        self.quick_deliver_waiting(session).await;
    }

    /// The builder's words in the conversation, as a reply.
    fn quick_say(&mut self, session: SessionId, text: String) {
        if !text.trim().is_empty() {
            self.publish(Event::TextDelta { session, text });
        }
        self.publish(Event::TurnEnded { session, outcome: TurnOutcome::Completed, usage: None });
    }

    /// The request to the PM, as it would have gone, the builder's note in its briefing:
    /// `kept` whole (what code found, the PM must read all of), `note` cut short (free text).
    /// `answered`: the request was said earlier, and the person's message now
    /// was their answer (in the note): the request goes to the PM as a note too.
    async fn quick_hand_over(&mut self, session: SessionId, ask: &str, kept: Option<String>, note: Option<String>, answered: bool) {
        if let Some(s) = self.sessions.get_mut(&session) {
            s.briefing.push(hand_over_briefing(kept.as_deref(), note.as_deref()));
        }
        let ask = if answered { format!("(The person's request, said earlier: {ask})") } else { ask.to_owned() };
        self.quick.shown.insert((session, ask.clone()));
        self.submit(session, ask).await;
    }
}

/// Eight hex digits: a request's id, and its conversation's tag in the ledger.
fn request_id() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{:08x}", (n ^ (n >> 32)) as u32)
}

/// The PM's briefing line for a request the lane handed over: `kept` whole, `note` at most 600 characters.
fn hand_over_briefing(kept: Option<&str>, note: Option<&str>) -> String {
    let said: Vec<String> = kept.map(str::to_owned).into_iter().chain(note.map(|n| clip(n, 600))).collect();
    if said.is_empty() {
        "equipe's quick-edit builder couldn't take the person's next message; it is yours as usual".to_owned()
    } else {
        format!("equipe's quick-edit builder looked at the person's next message first and handed it to you: {}", said.join("\n"))
    }
}

/// The builder's note to the PM, as the PM is to read it: a change refused for
/// touching security-sensitive files says so first, and that it needs a security review.
fn hand_off_note(note: &str, reason: &str) -> String {
    if reason == "security" {
        format!("Security-sensitive files were touched, so this was not deployed: it needs the full path with an independent security review before it lands. {note}")
    } else {
        note.to_owned()
    }
}

/// The lane's switch on this machine, read now.
fn quick_switch() -> qe::Switch {
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    qe::Switch::read(home_dir.as_deref(), qe::HOSTED_DEFAULT)
}

/// Whether two of `projects` go by one name, alike but for case: the router's
/// answer, or the screen's, couldn't tell them apart.
fn alike_names(projects: &[PathBuf]) -> bool {
    let mut names: Vec<String> = projects.iter().map(|p| board::project_name(p).trim().to_lowercase()).collect();
    names.sort();
    names.windows(2).any(|w| w[0] == w[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_alike_but_for_case_or_spaces_are_one_name() {
        let p = |n: &str| PathBuf::from(format!("/nowhere/qe-alike/{n}"));
        assert!(alike_names(&[p("cafe"), p("cafe ")]));
        assert!(alike_names(&[p("Cafe"), p("cafe")]));
        assert!(!alike_names(&[p("cafe"), p("bakery")]));
    }

    #[test]
    fn a_security_refusal_reaches_the_pm_whole_and_only_free_text_is_cut_short() {
        let deep = format!("src/{}useradmin.ts", "nested-folder-level/".repeat(40));
        let kept = hand_off_note(&format!("Not deployed: it changes {deep} (security: admin). Changed: {deep}."), "security");
        let long = "x".repeat(2000);
        let line = hand_over_briefing(Some(&kept), Some(&long));
        assert!(line.contains(&kept), "kept whole");
        assert!(line.contains(&format!("Changed: {deep}.")), "the deep path whole, to its file name: {line}");
        assert!(line.chars().count() < kept.chars().count() + 700, "the free text cut short");
        assert!(hand_over_briefing(None, Some(&long)).chars().count() < 800);
        assert!(hand_over_briefing(None, None).contains("yours as usual"));
    }

    #[test]
    fn a_security_hand_off_tells_the_pm_it_needs_a_security_review() {
        let note = hand_off_note("Not deployed: it changes src/useradmin.ts (security: admin).", "security");
        assert!(note.starts_with("Security-sensitive files were touched") && note.contains("independent security review") && note.contains("src/useradmin.ts"), "{note}");
        assert_eq!(hand_off_note("The footer is built by the server.", "server"), "The footer is built by the server.");
    }
}
