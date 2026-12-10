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
//! rest is put to a small model off the loop. While it answers (about half a
//! second, never more than [`route::ROUTER_TIMEOUT`]) the message waits
//! unshown, and what the person says meanwhile waits behind it; then the
//! message is shown once, by the lane or by the PM's path exactly as it would
//! have been, and what waited follows in order. Before the lane starts,
//! everything that let it is looked at again: the PM still free, the project
//! still there, not paused, and no engineer building on it.
//!
//! A project the person paused (a pause in force for it, `crate::stops`) or
//! one an engineer is building on (a code ticket under way on it) is never
//! the lane's: the lane would land on main beside, or despite, that work.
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
    /// A message the router is reading, by squad: the conversation it was said in.
    routing: HashMap<String, SessionId>,
    /// A question the builder asked in a conversation, waiting for the answer.
    asked: HashMap<SessionId, Asked>,
    /// What the person said meanwhile, in that conversation, in order.
    queued: HashMap<SessionId, Vec<Waiting>>,
    /// A message already shown in its conversation, handed to the PM after: not shown again.
    pub(super) shown: HashSet<(SessionId, String)>,
    /// Projects (squad, key) whose next landing goes live without waiting.
    pub(super) now: HashSet<(String, String)>,
}

/// A message said while the lane worked, and the project its screen showed (as `Command::Submit` has it).
type Waiting = (String, Option<Option<String>>);

struct Running {
    session: SessionId,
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
    /// As it was said (the platform's notes in it too).
    text: String,
    /// The person's own words in it.
    words: String,
    /// The project it was said about, as `Command::Submit` left it (`Runtime::said_about`).
    about: Option<Option<String>>,
    id: String,
    /// Whether the person's earlier quick edits on its project were looked at already (its project was known).
    followed: bool,
    routed: route::Classified,
}

impl Runtime {
    /// Whether the lane takes the person's `text`, said in conversation `id`:
    /// it is then under way (or being routed, or waiting behind a request under
    /// way), and nothing else is to be done with it now.
    pub(super) fn quick_edit_takes(&mut self, id: SessionId, text: &str, about: Option<Option<String>>) -> bool {
        if !crate::cost_levers::credits_profile() {
            return false;
        }
        let Some(s) = self.sessions.get(&id) else { return false };
        if !s.is_pm() || s.work.is_some() {
            return false;
        }
        let Some(squad) = s.squad.clone() else { return false };
        // A request under way, or a message being routed: what is said meanwhile in its conversation waits behind it.
        let lane = self.quick.running.get(&squad).map(|r| r.session).or_else(|| self.quick.routing.get(&squad).copied());
        if let Some(lane) = lane {
            if lane == id {
                self.quick.queued.entry(id).or_default().push((text.to_owned(), about));
                return true;
            }
            return false;
        }
        let Some(s) = self.sessions.get(&id) else { return false };
        if s.is_working() || s.is_preparing() {
            return false;
        }
        let words: String = split_said(text, &self.system_said).into_iter().filter(|(system, _)| !system).map(|(_, part)| part).collect::<Vec<_>>().join("\n\n");
        let home_dir = std::env::var_os("HOME").map(PathBuf::from);
        let switch = qe::Switch::read(home_dir.as_deref(), qe::HOSTED_DEFAULT);
        if switch == qe::Switch::Off {
            return false;
        }
        let projects = self.projects(&squad);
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
        // Which project: the one the message is about, else the squad's only one; with several and
        // none on the screen, the router picks among those free for the lane.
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
            Some(project) => {
                if let Some(why) = self.quick_blocked(&squad, project) {
                    crate::daemon_log!("equipe: {squad}: the quick-edit lane leaves a message to the PM ({why})");
                    return false;
                }
                vec![project.clone()]
            }
            None => projects.into_iter().filter(|p| !self.quick_held(&squad, &board::project_name(p))).collect(),
        };
        if candidates.is_empty() {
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
        self.quick.routing.insert(squad.clone(), id);
        let pending = Routed {
            squad,
            session: id,
            text: text.to_owned(),
            words,
            about: self.said_about.clone(),
            id: rid,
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
    /// it still holds, else to the PM as it would have gone. Shown once, either way;
    /// then what was said meanwhile, in order.
    async fn quick_edit_routed(&mut self, routed: Routed) {
        let Routed { squad, session, text, words, about, id, followed, routed } = routed;
        if self.quick.routing.get(&squad) == Some(&session) {
            self.quick.routing.remove(&squad);
        }
        let taken = match &routed.verdict {
            route::Verdict::Quick { project } => self.quick_still_free(session, &squad, project),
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
        // As `Command::Submit` had it: the project the message is about.
        self.said_about = about;
        match (taken, gw) {
            (Ok(project), Some(gw)) => {
                self.publish_said(session, &text, false);
                if !followed {
                    self.quick_follow_up(&squad, &project, &board::project_name(&project), &words);
                }
                self.quick_start(gw, session, squad.clone(), project, id, words, None);
            }
            _ => self.submit_to_pm(session, text).await,
        }
        self.said_about = None;
        // What was said meanwhile goes its own way now, unless the lane took the message: it waits for the lane.
        if !self.quick.running.get(&squad).is_some_and(|r| r.session == session) {
            for (text, about) in self.quick.queued.remove(&session).unwrap_or_default() {
                Box::pin(self.handle(Command::Submit { session, text, about })).await;
            }
        }
    }

    /// The project named `name` of `squad`, when the lane may still take a
    /// request on it from conversation `id` now: else why not.
    fn quick_still_free(&mut self, id: SessionId, squad: &str, name: &str) -> Result<PathBuf, &'static str> {
        let free = self.sessions.get(&id).is_some_and(|s| s.is_pm() && s.work.is_none() && !s.is_working() && !s.is_preparing());
        if !free || self.quick.running.contains_key(squad) {
            return Err("busy");
        }
        let project = self.projects(squad).into_iter().find(|p| board::project_name(p) == name).ok_or("gone")?;
        match self.quick_blocked(squad, &project) {
            Some(why) => Err(why),
            None => Ok(project),
        }
    }

    /// Why the lane may not take a request on `project` now, if it may not:
    /// the person paused it (`held`), or an engineer builds on it (`busy_project`).
    fn quick_blocked(&mut self, squad: &str, project: &Path) -> Option<&'static str> {
        let name = board::project_name(project);
        if self.quick_held(squad, &name) {
            return Some("held");
        }
        let building = |p: &Path| board::project_name(p) == name;
        // A run at work on it now, or a code ticket on it under way (its run between turns, or not yet back after a restart).
        let at_work = self.sessions.values().any(|s| s.squad.as_deref() == Some(squad) && s.work.as_ref().is_some_and(|w| w.kind == TicketKind::Code && building(&w.project)));
        let busy = at_work || self.tickets(squad).iter().any(|t| t.kind == TicketKind::Code && t.status == TicketStatus::InProgress && t.project.as_deref().is_some_and(building));
        busy.then_some("busy_project")
    }

    /// Whether a pause in force holds `squad`'s project `name` (the team's, or that project's).
    fn quick_held(&self, squad: &str, name: &str) -> bool {
        crate::stops::pause_for(&self.stops_in_force(squad), Some(name)).is_some()
    }

    /// The lane takes `ask` on `project`, said in conversation `id`, as request `rid`: under way, off the loop.
    #[allow(clippy::too_many_arguments)]
    fn quick_start(&mut self, gw: agent::Gateway, id: SessionId, squad: String, project: PathBuf, rid: String, ask: String, earlier: Option<String>) {
        let project_name = board::project_name(&project);
        self.quick.running.insert(squad.clone(), Running { session: id });
        crate::daemon_log!("equipe: {squad}: the quick-edit lane takes a request on {project_name} ({rid})");
        let settings = agent::Settings::default();
        let effort = settings.effort.clone();
        let (internal, home) = (self.internal.clone(), self.config.home.clone());
        tokio::spawn(async move {
            let (p2, h2, r2) = (project.clone(), home.clone(), rid.clone());
            let cut = tokio::task::spawn_blocking(move || tools::Workspace::cut(&p2, &h2, &r2, tools::Land::Main)).await.unwrap_or_else(|e| Err(e.to_string()));
            let mut done = Finished { squad, session: id, id: rid.clone(), project, ask: ask.clone(), outcome: None, error: None, effort, earlier: earlier.clone() };
            match cut {
                Err(e) => done.error = Some(e),
                Ok(ws) => {
                    let steps = internal.clone();
                    let gw = gw.tagged(&project_name, &rid);
                    let (out, tools) = agent::run(&gw, &settings, tools::Tools::new(ws), &ask, earlier.as_deref(), move |step| {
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
        }
    }

    async fn quick_edit_done(&mut self, done: Finished) {
        let Finished { squad, session, id, project, ask, outcome, error, effort, earlier } = done;
        self.quick.running.remove(&squad);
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
            agent::Ending::HandedOff { note, .. } => {
                let note = match &earlier {
                    Some(e) => format!("{note}\n{e}"),
                    None => note,
                };
                self.quick_hand_over(session, &ask, Some(note), earlier.is_some()).await;
            }
            agent::Ending::Failed { why } => {
                crate::daemon_log!("equipe: {squad}: quick edit {id} failed: {}", clip(&why, 300));
                self.quick_hand_over(session, &ask, earlier, false).await;
            }
        }
        // What they said meanwhile goes its own way now.
        for (text, about) in self.quick.queued.remove(&session).unwrap_or_default() {
            Box::pin(self.handle(Command::Submit { session, text, about })).await;
        }
    }

    /// The builder's words in the conversation, as a reply.
    fn quick_say(&mut self, session: SessionId, text: String) {
        if !text.trim().is_empty() {
            self.publish(Event::TextDelta { session, text });
        }
        self.publish(Event::TurnEnded { session, outcome: TurnOutcome::Completed, usage: None });
    }

    /// The request to the PM, as it would have gone, the builder's note in its briefing.
    /// `answered`: the request was said earlier, and the person's message now
    /// was their answer (in the note): the request goes to the PM as a note too.
    async fn quick_hand_over(&mut self, session: SessionId, ask: &str, note: Option<String>, answered: bool) {
        if let Some(s) = self.sessions.get_mut(&session) {
            s.briefing.push(match &note {
                Some(n) => format!("equipe's quick-edit builder looked at the person's next message first and handed it to you: {}", clip(n, 600)),
                None => "equipe's quick-edit builder couldn't take the person's next message; it is yours as usual".to_owned(),
            });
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
