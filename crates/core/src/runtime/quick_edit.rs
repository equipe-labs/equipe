//! The quick-edit lane in the runtime (`crate::quick_edit`): on a hosted team
//! whose switch is on (the default), a message the person sends to the PM's conversation
//! that code routes as a small visible edit is taken by the lane instead of
//! the PM. The builder's steps show in that conversation as they happen, its
//! reply is said there, the change lands on main and goes live at once
//! (`go_live`, without the usual quiet time). A question it asks is said the
//! same way, and the person's next message there is its answer. A request it
//! hands over goes to the PM as it would have, with the builder's note in the
//! PM's briefing; the person's message is not shown twice.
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
}

/// How long the builder's question waits for its answer.
const ANSWER_WAIT: u64 = 30 * 60;

/// News from a request under way.
pub(super) enum Note {
    Step { session: SessionId, step: agent::Step },
    Done(Box<Finished>),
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

impl Runtime {
    /// Whether the lane takes the person's `text`, said in conversation `id`:
    /// it is then shown there and under way, and nothing else is to be done with it.
    pub(super) fn quick_edit_takes(&mut self, id: SessionId, text: &str, about: Option<Option<String>>) -> bool {
        if !crate::cost_levers::credits_profile() {
            return false;
        }
        let Some(s) = self.sessions.get(&id) else { return false };
        if !s.is_pm() || s.work.is_some() {
            return false;
        }
        let Some(squad) = s.squad.clone() else { return false };
        if let Some(r) = self.quick.running.get(&squad) {
            if r.session == id {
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
        // Which project: the one the message is about, else the squad's only one.
        let name = self.looking_at(id);
        let projects = self.projects(&squad);
        let project = match &name {
            Some(n) => projects.iter().find(|p| board::project_name(p) == *n).cloned(),
            None if projects.len() == 1 => projects.first().cloned(),
            None => None,
        };
        let Some(project) = project else { return false };
        let project_name = board::project_name(&project);
        self.quick_follow_up(&squad, &project, &project_name, &words);
        let now = now_secs();
        let earlier = self.quick.asked.remove(&id).filter(|a| now.saturating_sub(a.at) < ANSWER_WAIT);
        let rid = request_id();
        let (ask, earlier_words) = match &earlier {
            Some(a) => (a.ask.clone(), Some(format!("You asked the person: {}\nThey answered: {}", a.question, words.trim()))),
            None => {
                let attachments = self.attachments_in(&words);
                if route::route(&words, attachments) != route::Route::Quick {
                    return false;
                }
                match switch.pick(qe::roll(&words)) {
                    Some(true) => {}
                    Some(false) => {
                        let _ = record::append(&self.config.home, &record::Record::control(&rid, now, &squad, &project_name, &words));
                        return false;
                    }
                    None => return false,
                }
                (words.clone(), None)
            }
        };
        let Some(gw) = agent::Gateway::from_env() else { return false };
        // Taken: said in the conversation, and under way.
        self.publish_said(id, text, false);
        self.quick.running.insert(squad.clone(), Running { session: id });
        crate::daemon_log!("equipe: {squad}: the quick-edit lane takes a request on {project_name} ({rid})");
        let settings = agent::Settings::default();
        let effort = settings.effort.clone();
        let (internal, home) = (self.internal.clone(), self.config.home.clone());
        tokio::spawn(async move {
            let (p2, h2, r2) = (project.clone(), home.clone(), rid.clone());
            let cut = tokio::task::spawn_blocking(move || tools::Workspace::cut(&p2, &h2, &r2, tools::Land::Main)).await.unwrap_or_else(|e| Err(e.to_string()));
            let mut done = Finished { squad, session: id, id: rid.clone(), project, ask: ask.clone(), outcome: None, error: None, effort, earlier: earlier_words.clone() };
            match cut {
                Err(e) => done.error = Some(e),
                Ok(ws) => {
                    let steps = internal.clone();
                    let gw = gw.tagged(&project_name, &rid);
                    let (out, tools) = agent::run(&gw, &settings, tools::Tools::new(ws), &ask, earlier_words.as_deref(), move |step| {
                        let _ = steps.send(Internal::QuickEdit(Note::Step { session: id, step }));
                    })
                    .await;
                    let _ = tokio::task::spawn_blocking(move || tools.ws.remove()).await;
                    done.outcome = Some(out);
                }
            }
            let _ = internal.send(Internal::QuickEdit(Note::Done(Box::new(done))));
        });
        true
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
                self.quick.asked.insert(session, Asked { at: now_secs(), ask: ask.clone(), question });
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
