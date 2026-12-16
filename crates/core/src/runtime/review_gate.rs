//! Independent review before a builder's work lands (`crate::review_gate`
//! has the rules): when an engineer's code change is ready, the squad's
//! security reviewer and QA each get a review ticket of their own — a fresh
//! run that never saw it built — and the change waits in review for their
//! verdicts. A pass from each lets it go on to landing as before; a
//! `changes` sends it back to its engineer with the findings. At most
//! [`ROUNDS`] rounds, and a later round only for the reviewers that sent it
//! back: then it goes on to the PM with what is still open.
//!
//! The platform's `qa_check` is watched as members run it (and the verdict a
//! `deploy_site` carries for the version it put up): its last answer
//! is kept on the ticket, a builder that deployed its work can't hand it in
//! until it passes, and the PM can't accept work whose last check failed.

use super::*;
use crate::review_gate::{self, GateSeen, QaSeen, ROUNDS, Reviewer};

/// The ticket event kept when its product's first version went live mid-turn and the person was told.
const FIRST_LIVE: &str = "first live";

/// The ticket event of a judgment asked for, with the reviews the change gets if none comes (after [`FALLBACK`]).
const JUDGMENT_ASKED: &str = "review judgment asked";
const FALLBACK: &str = "with no judgment: ";
/// The ticket event of the reviews a judged change got, written once every one of them is on record: until then a
/// restart brings the change back to [`Runtime::judgment_lost`].
const JUDGMENT_DECIDED: &str = "reviews decided";

/// The platform's review judgment of a change (`crate::review_judge`), as the runtime holds it.
pub(super) enum JudgeState {
    /// Asked for: the change waits. `prompt` is what [`Runtime::work_ready`] was given, to go on with when it comes;
    /// `asked` tells this ask's answer from an earlier one's (the change handed in again meanwhile).
    Pending { prompt: Option<String>, asked: u64 },
    /// Come back.
    Done(crate::review_judge::Judgment),
}

impl Runtime {
    /// Whether `squad` has someone to review as `reviewer`: a member in that role — or, with one writing agent on
    /// (`crate::helper_agents::wanted`), always: the review runs as a read-only helper in its builder's lanes.
    fn has_reviewer(&self, squad: &str, reviewer: Reviewer) -> bool {
        crate::helper_agents::wanted() || self.team(squad).iter().any(|(_, _, role)| roles::canonical(role) == reviewer.role())
    }

    /// Whether review ticket `review` is a read-only helper's (`crate::helper_agents::is_helper_review`), and which.
    pub(super) fn helper_review(&self, squad: &str, review: TicketId) -> Option<Reviewer> {
        let journal = self.journals.get(squad)?;
        let reviewer = Reviewer::parse(&journal.independent_review(review)?.reviewer)?;
        let ticket = journal.ticket(review).ok().flatten()?;
        crate::helper_agents::is_helper_review(&ticket, reviewer).then_some(reviewer)
    }

    /// Whether `squad` works with equipe's platform (a cloud team): `qa_check` is there.
    pub(super) fn on_platform(&self, squad: &str) -> bool {
        self.mcp_servers_of(squad).iter().any(|s| s.name == crate::build_ahead::PLATFORM_SERVER)
    }

    /// The role of the member who built `ticket`.
    fn builder_role(&self, squad: &str, ticket: &Ticket) -> String {
        let who = ticket.assignee.as_deref().or(ticket.owner.as_deref()).unwrap_or_default();
        self.team(squad).into_iter().find(|(_, name, _)| name == who).map_or_else(|| board::role_of(who).to_owned(), |(_, _, role)| role)
    }

    /// `ticket` is ready to land: held while its independent reviews run,
    /// or started now when it needs them. `true` while it is held.
    pub(super) fn hold_for_review(&mut self, squad: &str, ticket: TicketId) -> bool {
        self.settle_dropped_reviews(squad, ticket);
        let Some(found) = self.find_ticket(squad, ticket) else { return false };
        let Some(journal) = self.journal(squad) else { return false };
        let rows = journal.independent_reviews(ticket);
        let round = rows.iter().map(|r| r.round).max().unwrap_or(0);
        let current: Vec<&crate::journal::IndependentReview> = rows.iter().filter(|r| r.round == round).collect();
        if current.iter().any(|r| r.verdict.is_none()) {
            return true;
        }
        let sent_back: Vec<Reviewer> = current.iter().filter(|r| r.verdict.as_deref() == Some("changes")).filter_map(|r| Reviewer::parse(&r.reviewer)).collect();
        if round > 0 && sent_back.is_empty() {
            return false;
        }
        if round >= ROUNDS {
            // Its rounds are spent: on to the PM with what is still open, never round and round.
            let open: Vec<String> = current.iter().filter(|r| r.verdict.as_deref() == Some("changes")).map(|r| format!("{}: {}", r.reviewer, r.findings.as_deref().unwrap_or_default().lines().next().unwrap_or_default())).collect();
            let line = format!(
                "T-{ticket}'s reviews ran their {ROUNDS} rounds; its engineer worked on what they found and it goes on without a third. What the last round raised: {}. Check those before it lands, and tell the person plainly what is left, if anything.",
                open.join("; ")
            );
            self.brief_pm(squad, line, None);
            return false;
        }
        let who: Vec<Reviewer> = if round == 0 {
            let changed = self.handed_in_files.get(&(squad.to_owned(), ticket)).cloned().unwrap_or_default();
            let role = self.builder_role(squad, &found);
            let flows = self.flows_seen.get(&(squad.to_owned(), ticket)).copied();
            let cheap = crate::cost_levers::cheap_builder();
            let mut who = review_gate::candidates(&role, found.kind, &changed, cheap, flows.as_ref(), |r| self.has_reviewer(squad, r));
            if crate::cost_levers::direct() && !who.is_empty() {
                // Building directly: equipe's checks decide, and a model review is added only where it earns its cost.
                let escalated = found.model.as_ref().is_some_and(|m| m.escalations > 0);
                let unjudged = crate::review_judge::Judgment::Unjudged(String::new());
                let mut ask = review_gate::LeanAsk {
                    title: &found.title,
                    body: &found.body,
                    changed: &changed,
                    platform: self.on_platform(squad),
                    flows: flows.as_ref(),
                    escalated,
                    small: crate::tiers::tiny_change(&found.title),
                    cheap,
                    judgment: None,
                };
                // The platform's judgment, where the team asks for one and it could change a review: asked once, the
                // change waits for it; none to be had (lost on a restart, no platform) is unjudged, and reviewed.
                let judged = if crate::cost_levers::review_judge() && crate::review_judge::wanted(&who, &ask) {
                    let came = match self.review_judgments.get(&(squad.to_owned(), ticket)) {
                        Some(JudgeState::Pending { .. }) => return true,
                        Some(JudgeState::Done(j)) => Some(j.clone()),
                        None => None,
                    };
                    match came {
                        Some(j) => Some(j),
                        None => {
                            // The reviews it gets with no judgment, kept with the ask: what a restart that loses the
                            // wait starts (`Self::judgment_lost`), the same as an error would.
                            ask.judgment = Some(&unjudged);
                            let fallback = review_gate::lean(&who, &ask);
                            ask.judgment = None;
                            match self.ask_for_judgment(squad, &found, &changed, flows.as_ref(), &fallback) {
                                Ok(()) => return true,
                                Err(why) => {
                                    let lost = crate::review_judge::Judgment::Unjudged(why.to_owned());
                                    self.note_judgment(squad, ticket, &lost);
                                    Some(lost)
                                }
                            }
                        }
                    }
                } else {
                    // Not asked for this hand-in: its worktree is not kept for it.
                    self.judge_sandboxes.remove(&(squad.to_owned(), ticket));
                    None
                };
                ask.judgment = judged.as_ref();
                let kept = review_gate::lean(&who, &ask);
                let left: Vec<&str> = who.iter().filter(|r| !kept.contains(r)).map(|r| r.what()).collect();
                if !left.is_empty() {
                    let why = review_gate::skipped_why(&ask);
                    let line = format!("no separate {}: {why}; equipe's checks decide", left.join(" or "));
                    if let Some(journal) = self.journal(squad) {
                        let _ = journal.ticket_event(ticket, "equipe", "reviews skipped", &line);
                    }
                    crate::daemon_log!("equipe: {squad}: T-{ticket}: {line}");
                }
                who = kept;
            } else if who.contains(&Reviewer::Qa) && self.on_platform(squad) {
                // On the platform the change's flows are checked by scripts (`qa_check` runs its acceptance scenarios):
                // QA's own run is only for what a script cannot settle (`review_gate::qa_reason`).
                match review_gate::qa_reason(&found.title, &found.body, &changed, flows.as_ref()) {
                    Some(why) => crate::daemon_log!("equipe: {squad}: T-{ticket} gets QA's own run: {why}"),
                    None => {
                        who.retain(|r| *r != Reviewer::Qa);
                        let f = flows.unwrap_or_default();
                        let line = format!("{} scenario(s) passed by script at phone and desktop width, with no console error or failed request: no separate QA run", f.scenarios);
                        if let Some(journal) = self.journal(squad) {
                            let _ = journal.ticket_event(ticket, "equipe", "QA by script", &line);
                        }
                        crate::daemon_log!("equipe: {squad}: T-{ticket}: {line}");
                    }
                }
            }
            who
        } else {
            sent_back
        };
        if who.is_empty() {
            if round == 0 {
                self.note_decided(squad, ticket, &[]);
            }
            return false;
        }
        let started = self.start_reviews(squad, &found, &who, round + 1);
        if round == 0 {
            self.note_decided(squad, ticket, &who);
        }
        started
    }

    /// Ask the platform to judge `ticket`'s change, off the loop: its diff read where it was made, the request built
    /// (`crate::review_judge::request`), the answer back as [`Internal::Judged`]. `Err` when it cannot be asked: the
    /// change's worktree not kept at its hand-in (the switch turned on since, or a restart), or no platform key here.
    fn ask_for_judgment(&mut self, squad: &str, found: &Ticket, changed: &[String], flows: Option<&crate::review_gate::FlowsSeen>, fallback: &[Reviewer]) -> Result<(), &'static str> {
        let key = (squad.to_owned(), found.id);
        // Asked once a hand-in: the next ask is for the next hand-in, with its own worktree.
        let sandbox = self.judge_sandboxes.remove(&key).ok_or("its worktree was not kept at hand-in")?;
        let platform = crate::sprint::platform::Platform::discover().ok_or("no platform key")?;
        let sql = self.handed_in_sql.get(&key).cloned().unwrap_or_default();
        let (title, body, changed, open) = (found.title.clone(), found.body.clone(), changed.to_vec(), flows.map_or(0, |f| f.open));
        let (internal, squad_name, id) = (self.internal.clone(), squad.to_owned(), found.id);
        // On the record before anything is sent, so a daemon that restarts before the answer knows one was lost
        // (`Self::judgment_lost`); not recorded, not asked: the change is unjudged now and gets its reviews.
        let roles: Vec<&str> = fallback.iter().map(|r| r.role()).collect();
        let line = format!("the change waits for it; {FALLBACK}{}", roles.join(", "));
        let journal = self.journal(squad).ok_or("its ask could not be recorded")?;
        journal.ticket_event(id, "equipe", JUDGMENT_ASKED, &line).map_err(|_| "its ask could not be recorded")?;
        self.judge_asks += 1;
        let asked = self.judge_asks;
        self.review_judgments.insert(key, JudgeState::Pending { prompt: None, asked });
        crate::daemon_log!("equipe: {squad}: T-{id}: asking the platform to judge its review");
        tokio::spawn(async move {
            // One deadline from the moment the change waits: reading it and asking. Past it the change is reviewed, and
            // a read that ends later sends nothing (its future is dropped with the deadline).
            let wait = Duration::from_secs(crate::review_judge::WAIT_SECS);
            let started = std::time::Instant::now();
            let ask = async move {
                let read = tokio::task::spawn_blocking(move || {
                // The patch of the files handed in only: what main brought in by a merge is not this change's.
                let diff = sandbox.diff_of(&changed)?;
                let packages: Vec<(Option<String>, Option<String>)> = changed
                    .iter()
                    .filter(|p| p.rsplit('/').next() == Some("package.json"))
                    .map(|p| (sandbox.show(&sandbox.base, p), sandbox.show(&sandbox.branch, p)))
                    .collect();
                let deps = crate::review_judge::deps_added(&packages);
                Ok::<_, String>(crate::review_judge::request(&title, &body, &changed, &sql, &deps, open, &diff))
                })
                .await;
                match read {
                    Ok(Ok(request)) => match platform.judge_review(&request, wait.saturating_sub(started.elapsed())).await {
                        Ok((status, text)) => crate::review_judge::parse(status, &text),
                        Err(_) => crate::review_judge::Judgment::Unjudged("the platform could not be reached".into()),
                    },
                    Ok(Err(_)) | Err(_) => crate::review_judge::Judgment::Unjudged("its diff could not be read".into()),
                }
            };
            let judgment = tokio::time::timeout(wait, ask).await.unwrap_or_else(|_| crate::review_judge::Judgment::Unjudged("no answer in time".into()));
            let _ = internal.send(Internal::Judged { squad: squad_name, ticket: id, asked, judgment: Box::new(judgment) });
        });
        Ok(())
    }

    /// A judgment back: kept, on the ticket's record, and the change goes on where it waited for it.
    pub(super) fn on_judged(&mut self, squad: &str, ticket: TicketId, asked: u64, judgment: crate::review_judge::Judgment) {
        let key = (squad.to_owned(), ticket);
        // An answer for other work (the change handed in again since), or no longer waited for: dropped.
        if !matches!(self.review_judgments.get(&key), Some(JudgeState::Pending { asked: a, .. }) if *a == asked) {
            return;
        }
        let Some(JudgeState::Pending { prompt, .. }) = self.review_judgments.remove(&key) else { return };
        self.note_judgment(squad, ticket, &judgment);
        self.review_judgments.insert(key, JudgeState::Done(judgment));
        // It goes on only if it is still handed in and waiting (not cancelled, not sent back meanwhile).
        let waiting = self.find_ticket(squad, ticket).is_some_and(|t| t.status == TicketStatus::Review && t.ready_for_review());
        if let (Some(prompt), true) = (prompt, waiting) {
            self.work_ready(squad, ticket, prompt);
        }
    }

    fn note_judgment(&mut self, squad: &str, ticket: TicketId, judgment: &crate::review_judge::Judgment) {
        let (event, line) = judgment.record();
        if let Some(journal) = self.journal(squad) {
            let _ = journal.ticket_event(ticket, "equipe", event, &line);
        }
        crate::daemon_log!("equipe: {squad}: T-{ticket}: {event}: {line}");
    }

    /// The reviewers with a review of `ticket` on record.
    fn reviews_on_record(&mut self, squad: &str, ticket: TicketId) -> Vec<Reviewer> {
        self.journal(squad).map(|j| j.independent_reviews(ticket)).unwrap_or_default().iter().filter_map(|r| Reviewer::parse(&r.reviewer)).collect()
    }

    /// After a judged change's first round is decided: [`JUDGMENT_DECIDED`], once every review of `who` is on record.
    fn note_decided(&mut self, squad: &str, ticket: TicketId, who: &[Reviewer]) {
        if !matches!(self.review_judgments.get(&(squad.to_owned(), ticket)), Some(JudgeState::Done(_))) {
            return;
        }
        let on_record = self.reviews_on_record(squad, ticket);
        if !who.iter().all(|r| on_record.contains(r)) {
            return;
        }
        let roles: Vec<&str> = who.iter().map(|r| r.role()).collect();
        if let Some(journal) = self.journal(squad) {
            let _ = journal.ticket_event(ticket, "equipe", JUDGMENT_DECIDED, &roles.join(", "));
        }
    }

    /// Whether `ticket`'s judgment was asked for and what it decided is not all on record: the daemon restarted while
    /// it waited (its wait known only in memory), or before every review it decided was made, or one could not be
    /// made. Then the reviews it
    /// gets with no judgment, as kept with the ask (every reviewer where the ask kept none), are made where missing;
    /// only once all are on record is it recorded unjudged and decided. Until then every acceptance tries again.
    fn judgment_lost(&mut self, squad: &str, ticket: TicketId) -> bool {
        // Waiting is answered by `not_yet_acceptable` itself. A judgment that came back counts here too: if a review
        // it decided could not be made (a write that failed), nothing is decided on record and it is made up now.
        if matches!(self.review_judgments.get(&(squad.to_owned(), ticket)), Some(JudgeState::Pending { .. })) {
            return false;
        }
        let Some(journal) = self.journal(squad) else { return false };
        let history = journal.ticket_history(ticket).unwrap_or_default();
        let Some(at) = history.iter().rposition(|(_, kind, _)| kind == JUDGMENT_ASKED) else { return false };
        if history[at + 1..].iter().any(|(_, kind, _)| kind == JUDGMENT_DECIDED) {
            return false;
        }
        // Only a change at the gate: one still in its design review comes to the gate on its own.
        let Some(found) = self.find_ticket(squad, ticket).filter(|t| t.status == TicketStatus::Review && t.ready_for_review()) else { return false };
        let came_back = self.review_judgments.contains_key(&(squad.to_owned(), ticket));
        let kept = history[at].2.split_once(FALLBACK).map(|(_, roles)| roles.to_owned());
        let wanted = |r: Reviewer| kept.as_deref().is_none_or(|k| k.split(", ").any(|k| k == r.role()));
        let who: Vec<Reviewer> = Reviewer::ALL.into_iter().filter(|r| wanted(*r) && self.has_reviewer(squad, *r)).collect();
        let missing: Vec<Reviewer> = {
            let on_record = self.reviews_on_record(squad, ticket);
            who.iter().copied().filter(|r| !on_record.contains(r)).collect()
        };
        if !missing.is_empty() {
            self.start_reviews(squad, &found, &missing, 1);
        }
        let on_record = self.reviews_on_record(squad, ticket);
        if !who.iter().all(|r| on_record.contains(r)) {
            crate::daemon_log!("equipe: {squad}: T-{ticket}: its review judgment was lost and its reviews could not all be made yet");
            return true;
        }
        if !came_back {
            self.note_judgment(squad, ticket, &crate::review_judge::Judgment::Unjudged("lost on a restart".into()));
        }
        let roles: Vec<&str> = who.iter().map(|r| r.role()).collect();
        if let Some(journal) = self.journal(squad) {
            let _ = journal.ticket_event(ticket, "equipe", JUDGMENT_DECIDED, &roles.join(", "));
        }
        !missing.is_empty()
    }

    /// Where [`Self::work_ready`] stopped for a judgment: what to go on with once it comes.
    pub(super) fn hold_for_judgment(&mut self, squad: &str, ticket: TicketId, prompt: &str) {
        if let Some(JudgeState::Pending { prompt: held, .. }) = self.review_judgments.get_mut(&(squad.to_owned(), ticket)) {
            *held = Some(prompt.to_owned());
        }
    }

    /// `ticket`'s reviews whose own ticket is closed, or gone, with no verdict
    /// — the PM cancelled one with `update_ticket` — are settled as
    /// cancelled: a review nobody runs never holds its change. Before this,
    /// a hosted team's change (2026-11-30) stayed "in review" for hours after the PM
    /// cancelled its QA run: the PM was never woken for it and `accept_work`
    /// kept answering that its review was still running.
    fn settle_dropped_reviews(&mut self, squad: &str, ticket: TicketId) {
        let Some(journal) = self.journal(squad) else { return };
        for row in journal.independent_reviews(ticket).into_iter().filter(|r| r.verdict.is_none()) {
            let gone = journal.ticket(row.review).ok().flatten().is_none_or(|t| t.status.is_closed());
            if gone {
                let _ = journal.set_independent_verdict(row.review, "cancelled", "", "equipe");
                crate::daemon_log!("equipe: {squad}: T-{ticket}'s {} (T-{}) closed without a verdict: it no longer holds it", row.reviewer, row.review);
            }
        }
    }

    /// Review ticket `review` closed by the PM rather than by a verdict
    /// (`update_ticket` with status cancelled): settled as cancelled, and the
    /// change it checked goes on as on a verdict — landed by its member, or
    /// handed to the PM — when nothing else holds it.
    pub(super) fn review_dropped(&mut self, squad: &str, review: TicketId) {
        let Some(row) = self.journal(squad).and_then(|j| j.independent_review(review)) else { return };
        if let Some(journal) = self.journal(squad) {
            let _ = journal.set_independent_verdict(review, "cancelled", "", "pm");
        }
        let ready = self.find_ticket(squad, row.ticket).is_some_and(|t| t.status == TicketStatus::Review && t.ready_for_review());
        if ready && self.journal(squad).is_some_and(|j| j.pm_accepts()) {
            let prompt = format!(
                "[equipe: T-{} is handed in and ready for you (its {} was cancelled). Check it and accept it with `accept_work`, send it back with `comment` and `review: changes`, or — if it needs the person — put it to them with `propose_accept`.]",
                row.ticket,
                Reviewer::parse(&row.reviewer).map_or("review", Reviewer::what)
            );
            self.work_ready(squad, row.ticket, prompt);
        }
    }

    /// Review tickets for `who`, round `round`, on `builder`: `true` when any was made. With one writing agent on
    /// (`crate::helper_agents::wanted`) and the builder a member of the squad, each is a read-only helper's: held by
    /// the builder by name, so it runs as one of its lanes (a fresh conversation, read only), never a QA or security
    /// member's. Off, each goes to its reviewing role, as it always did.
    fn start_reviews(&mut self, squad: &str, builder: &Ticket, who: &[Reviewer], round: u32) -> bool {
        let engineer = builder.assignee.clone().or_else(|| builder.owner.clone()).unwrap_or_default();
        let helpers = crate::helper_agents::wanted() && !engineer.is_empty() && self.team(squad).iter().any(|(_, name, _)| *name == engineer);
        let platform = self.on_platform(squad);
        let worktree = builder.worktree.as_ref().map(|w| w.to_string_lossy().into_owned());
        let previous: Vec<String> = self
            .journal(squad)
            .map(|j| j.independent_reviews(builder.id))
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.verdict.as_deref() == Some("changes"))
            .filter_map(|r| r.findings)
            .collect();
        let mut made = Vec::new();
        for reviewer in who {
            let change = review_gate::Change { ticket: builder.id, title: &builder.title, body: &builder.body, builder: &engineer, worktree: worktree.as_deref(), branch: builder.branch.as_deref() };
            let mut body = review_gate::brief(*reviewer, &change, round, platform, review_gate::after_landing());
            // Built from the person's own design: its signature features are checked on the deployed copy.
            if *reviewer == Reviewer::Qa && builder.worktree.as_ref().is_some_and(|w| w.join("design/reference/signature.json").exists()) {
                let on = if review_gate::after_landing() { "on the preview or your own copy" } else { "on the deployed copy" };
                body.push_str(&format!("\n\nThis product is built from the person's own design: check each signature item in design/reference/signature.json works {on}; a missing one is S1."));
            }
            if round > 1 && !previous.is_empty() {
                body.push_str(&format!("\n\nWhat the last round sent back (check these, and the flows they touch — not everything again):\n{}", previous.join("\n---\n")));
                if crate::cost_levers::direct() {
                    // One review round, then the reviewer who asked for changes checks its own points only.
                    body.push_str("\n\nThis round checks only the points above: a pass when each is fixed. Anything new you happen to see goes in your findings as a note for later, not a reason to send it back.");
                }
            }
            let title = match reviewer {
                Reviewer::Security => say!(self, "ticket.review_security_title", title = builder.title),
                Reviewer::Qa => say!(self, "ticket.review_qa_title", title = builder.title),
            };
            let review = Ticket {
                extra: false,
                summary: None,
                id: 0,
                title,
                body,
                status: TicketStatus::Todo,
                kind: TicketKind::Task,
                owner: Some(if helpers { engineer.clone() } else { reviewer.role().to_owned() }),
                assignee: None,
                project: builder.project.clone(),
                depends_on: Vec::new(),
                branch: None,
                worktree: None,
                execution: None,
                merged: None,
                off_main: None,
                design_qa: None,
                landing: false,
                plan: None,
                model: None,
                flow: None,
                created_by: "equipe".to_owned(),
                note: None,
                asks: Vec::new(),
                label: helpers.then_some(crate::helper_agents::LABEL),
                remaining: Vec::new(),
                images: Vec::new(),
                updated_at: None,
                started_at: None,
                app: builder.app.clone(),
                priority: builder.priority,
                rank: 0,
            };
            let squad_dir = crate::journal::squad_dir(&self.config.home, squad);
            let Some(journal) = self.journal(squad) else { return false };
            let Ok(id) = journal.create_ticket(&review) else { continue };
            // Its own copy of the change, made off the loop: the reviewer builds, tests and runs the product there,
            // and a change to the copy never reaches the product. Told in its ticket.
            if let Some(source) = builder.worktree.clone().filter(|w| w.exists()) {
                let at = review_gate::copy_dir(&squad_dir, id);
                if let Some(mut made) = journal.ticket(id).ok().flatten() {
                    made.body.push_str(&format!(
                        "\n\nYour own copy of the change, to build, test and run it in (its tests, a dev server, the browser): `{}`. Run anything there: what you change in it never reaches the product, and the product's own folder stays read only. If it isn't there, make it yourself: `git clone --shared {} {}`, then install its dependencies. Write your notes and pictures in your own folder.",
                        at.display(),
                        source.display(),
                        at.display()
                    ));
                    let _ = journal.save_ticket(&made);
                }
                let squad_name = squad.to_owned();
                tokio::task::spawn_blocking(move || {
                    if let Some(parent) = at.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Err(why) = crate::check_copy::prepare(&source, &at) {
                        crate::daemon_log!("equipe: {squad_name}: no review copy of {} ({why})", source.display());
                    }
                });
            }
            let _ = journal.start_independent_review(id, builder.id, reviewer.code(), round);
            // It checks work for the person's request, so it goes with that request as equipe's own check: a pause of
            // the other work never holds it while the work it checks goes on (team Aman, 2026-12-02: three QA runs sat
            // unstarted for 9 hours behind a pause from 3 days before, and their changes never landed).
            if let Some(request) = journal.requests().of_ticket(builder.id) {
                let _ = journal.requests().link(request, id, Some(builder.id), equipe_protocol::requests::Link::Check, now_secs());
            }
            let by = if helpers { " (a read-only helper in its builder's lanes)" } else { "" };
            let _ = journal.ticket_event(id, "equipe", "created", &format!("{} of T-{}, round {round}{by}", reviewer.what(), builder.id));
            let _ = journal.ticket_event(builder.id, "equipe", "review asked", &format!("{} on T-{id}, round {round}", reviewer.what()));
            let made_ticket = journal.ticket(id).ok().flatten().unwrap_or(Ticket { id, ..review });
            self.publish(Event::TicketChanged { squad: squad.to_owned(), ticket: made_ticket });
            made.push(format!("{} (T-{id})", reviewer.what()));
        }
        if made.is_empty() {
            return false;
        }
        crate::daemon_log!("equipe: {squad}: T-{} waits for its independent review, round {round}: {}", builder.id, made.join(", "));
        let line = format!(
            "T-{} is held for its independent review before it lands (round {round}): {}. Nothing for you to do: it comes back to you, or lands, on their verdicts.",
            builder.id,
            made.join(", ")
        );
        self.brief_pm(squad, line, None);
        true
    }

    /// Review ticket `review` closed (its verdict in, cancelled by the PM or
    /// the person, or no longer needed): its copy of the change goes, off the
    /// loop. Never while a session still works on it. A copy left (that, a
    /// failed removal, a crash) goes on the next tidy ([`Self::tidy_lane_tmp`]).
    pub(super) fn clear_review_copy_of(&mut self, squad: &str, review: TicketId) {
        if self.worker_on(squad, review).is_some() || self.journal(squad).and_then(|j| j.independent_review(review)).is_none() {
            return;
        }
        let (home, owner, keep) = (self.config.home.clone(), squad.to_owned(), self.commands.engine_pids());
        tokio::task::spawn_blocking(move || match crate::disk::clear_review_copy(&home, &owner, review, &keep) {
            Ok(stopped) => {
                for line in stopped {
                    crate::daemon_log!("equipe: {line} (its review is over)");
                }
            }
            Err(why) => crate::daemon_log!("equipe: {owner}: {why}; the next tidy tries again"),
        });
    }

    /// The copy of the change session `id`'s review ticket checks, when it is on one.
    pub(super) fn review_copy_of(&self, squad: &str, id: SessionId) -> Option<PathBuf> {
        let ticket = self.sessions.get(&id)?.work.as_ref()?.ticket;
        self.journals.get(squad)?.independent_review(ticket)?;
        Some(review_gate::copy_dir(&crate::journal::squad_dir(&self.config.home, squad), ticket))
    }

    /// `review_verdict`: a reviewer's word on the change its review ticket checks.
    pub(super) fn finish_review(&mut self, squad: &str, id: SessionId, args: &Value) -> Result<String, String> {
        let on = self.sessions.get(&id).and_then(|s| s.work.as_ref()).map(|w| w.ticket).ok_or("You're not on a review — there is no verdict to give.")?;
        let row = self.journal(squad).and_then(|j| j.independent_review(on)).ok_or_else(|| format!("T-{on} isn't a review: hand it in with submit_for_review."))?;
        let reviewer = Reviewer::parse(&row.reviewer).ok_or("This review's kind isn't known.")?;
        let (cwd, roots) = self.picture_places(squad, id);
        let shown = crate::visuals::resolve_all(&board::arg_strs(args, "images"), &cwd, &roots, crate::visuals::HAND_IN)
            .map_err(|e| design_qa::pictures_refused(review_gate::REVIEW_VERDICT, args, &cwd, &roots, &e))?;
        crate::visuals::thumbs::warm(&self.config.home, shown.clone());
        let changed = self.handed_in_files.get(&(squad.to_owned(), row.ticket)).cloned().unwrap_or_default();
        let screens = changed.iter().any(|f| review_gate::screen_file(f));
        let platform = self.on_platform(squad);
        let work = self.sessions.get(&id).and_then(|s| s.work.as_ref()).ok_or("You're not on a ticket.")?;
        let verdict = review_gate::read(args, reviewer, shown.len(), screens, platform, work.qa.as_ref(), review_gate::after_landing())?;
        let passed = verdict.passed;
        // What QA left for after landing goes on the change's record: the deploy after landing puts it live and checks
        // the live address serves that build, and its go-live items are ticked only then (`Self::went_live`).
        if !verdict.after_landing.is_empty()
            && let Some(journal) = self.journal(squad)
        {
            let _ = journal.ticket_event(row.ticket, "equipe", review_gate::AFTER_LANDING_EVENT, &verdict.after_landing.join("; "));
        }
        let work = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()).ok_or("You're not on a ticket.")?;
        work.handed_in = Some(verdict.findings.clone());
        work.shown = shown;
        work.waiting = None;
        work.verdict = Some(design_qa::Verdict { passed, findings: verdict.findings });
        Ok(if passed {
            format!("T-{} passes your {} when this turn ends. End your turn now with a short summary.", row.ticket, reviewer.what())
        } else {
            format!("T-{} goes back to its engineer with your findings when this turn ends. End your turn now with a short summary.", row.ticket)
        })
    }

    /// Review ticket `review` finished with `verdict` by `by`: kept, and the
    /// change it checked sent back to its engineer when it found defects (a
    /// pass lets the change go on once every review of its round passed —
    /// `work_ready` asks [`Self::hold_for_review`]). The change as it now is,
    /// and its engineer; `None` when `review` is no independent review.
    pub(super) fn review_checked(&mut self, squad: &str, review: &Ticket, by: &str, verdict: &design_qa::Verdict) -> Option<(Ticket, String)> {
        let journal = self.journal(squad)?;
        let row = journal.independent_review(review.id)?;
        let reviewer = Reviewer::parse(&row.reviewer)?;
        // A helper's verdict is said as the check's, not as its builder's own (the helper runs under its name).
        let helper = crate::helper_agents::is_helper_review(review, reviewer);
        let word = if verdict.passed { "pass" } else { "changes" };
        let _ = journal.set_independent_verdict(review.id, word, &verdict.findings, by);
        let mut checked = journal.ticket(row.ticket).ok().flatten()?;
        let engineer = checked.assignee.clone().or_else(|| checked.owner.clone()).unwrap_or_default();
        let findings = verdict.findings.trim();
        // Sent back only while it still waits in review: the person may have taken it meanwhile.
        if !verdict.passed && checked.status == TicketStatus::Review {
            checked.owner = checked.assignee.take().or(checked.owner);
            checked.status = TicketStatus::Todo;
            checked.note = Some(review_gate::sent_back_note(reviewer, if helper { "a read-only helper" } else { by }, findings));
            checked.images.clear();
            let _ = journal.save_ticket(&checked);
            let _ = journal.ticket_event(checked.id, by, "review: changes", findings);
            self.publish(Event::TicketChanged { squad: squad.to_owned(), ticket: checked.clone() });
            self.after_send_back(squad, checked.id, by, equipe_protocol::tiers::SendBackReason::Correctness);
        } else {
            let _ = journal.ticket_event(checked.id, by, if verdict.passed { "review passed" } else { "review: changes (after it left review)" }, findings);
            if verdict.passed {
                for image in &review.images {
                    if !checked.images.contains(image) && checked.images.len() < crate::visuals::HAND_IN {
                        checked.images.push(image.clone());
                    }
                }
                let _ = journal.save_ticket(&checked);
                self.publish(Event::TicketChanged { squad: squad.to_owned(), ticket: checked.clone() });
            }
        }
        Some((checked, engineer))
    }

    /// Review `review` closed by the person or the PM rather than a verdict:
    /// it no longer holds the change.
    /// The change itself accepted or cancelled while its reviews run: they
    /// aren't needed any more, and their tickets close.
    pub(super) fn review_closed(&mut self, squad: &str, ticket: TicketId) {
        let open: Vec<TicketId> = {
            let Some(journal) = self.journal(squad) else { return };
            if journal.independent_review(ticket).is_some_and(|r| r.verdict.is_none()) {
                let _ = journal.set_independent_verdict(ticket, "cancelled", "", "you");
                return;
            }
            let open: Vec<TicketId> = journal.independent_reviews(ticket).into_iter().filter(|r| r.verdict.is_none()).map(|r| r.review).collect();
            for &review in &open {
                let _ = journal.set_independent_verdict(review, "cancelled", "", "you");
            }
            open
        };
        for review in open {
            match self.worker_on(squad, review) {
                Some(id) => {
                    self.stop_turn(id);
                    self.end_work(id, WorkEnd::Cancelled);
                }
                None => {
                    if let Some(found) = self.journal(squad).and_then(|j| j.ticket(review).ok().flatten()).filter(|t| !t.status.is_closed()) {
                        self.close_ticket(squad, found, TicketStatus::Cancelled);
                    }
                }
            }
        }
    }

    /// What a member's platform call told the gate ([`review_gate::gate_seen`],
    /// from its whole answer): a `qa_check` kept on its ticket and its run, a
    /// deploy noted (a check before it no longer counts) — with the checklist
    /// verdict the deploy carries for its own version, when it has one: kept
    /// as a `qa_check` would be, so a deploy that passed live needs no second check.
    pub(super) fn platform_tool_seen(&mut self, id: SessionId, seen: GateSeen) {
        let Some(session) = self.sessions.get(&id) else { return };
        let squad = session.squad.clone();
        let Some(ticket) = session.work.as_ref().map(|w| w.ticket) else { return };
        // The change itself, or the one a review checks.
        let on = squad.as_deref().and_then(|s| self.journal(s)).and_then(|j| j.independent_review(ticket)).map_or(ticket, |r| r.ticket);
        let seen = match seen {
            GateSeen::Flows(flows) => {
                if let Some(squad) = squad {
                    self.flows_seen.insert((squad, on), flows);
                }
                return;
            }
            GateSeen::Deployed(to, verdict) => {
                // A scripted run before this deploy was of another version.
                if let Some(squad) = squad.as_deref() {
                    self.flows_seen.remove(&(squad.to_owned(), on));
                }
                let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()) else { return };
                work.deployed = Some(to);
                work.qa = None;
                let Some(seen) = verdict else { return };
                seen
            }
            GateSeen::FirstLive(url) => {
                if let Some(squad) = squad {
                    self.first_live(&squad, on, &url);
                }
                return;
            }
            GateSeen::Checked(seen) => seen,
        };
        let Some(work) = self.sessions.get_mut(&id).and_then(|s| s.work.as_mut()) else { return };
        work.qa = Some(seen.clone());
        self.qa_seen_kept(squad, ticket, seen);
    }

    /// `ticket`'s product went live for the first time at `url`, its checklist passed on the live copy, while its
    /// builder goes on finishing: the PM is woken to tell the person in a line, once, rather than when the builder's
    /// turn ends (a first version used to go live about 11 minutes in and be told only after the rest of the turn).
    /// Only for the person's own request, on a hosted team.
    fn first_live(&mut self, squad: &str, ticket: TicketId, url: &str) {
        if !crate::cost_levers::credits_profile() {
            return;
        }
        let Some(journal) = self.journal(squad) else { return };
        if journal.requests().of_ticket(ticket).is_none() || journal.ticket_history(ticket).unwrap_or_default().iter().any(|(_, kind, _)| kind == FIRST_LIVE) {
            return;
        }
        let _ = journal.ticket_event(ticket, "equipe", FIRST_LIVE, url);
        crate::daemon_log!("equipe: {squad}: T-{ticket}'s first version is live and passed its checks: the PM tells the person");
        let Some(pm) = self.pm_of(squad) else { return };
        let prompt = format!(
            "[equipe: the first version of what the person asked for (T-{ticket}) is live at {url}, and its checks passed on the live \
copy. Its builder is still finishing it. Tell the person now, in one or two plain lines, that a first version is live with \
the link, and that the team is still finishing and checking it. Don't accept or change anything on the board for it.]"
        );
        let _ = self.internal.send(Internal::Wake { session: pm, prompt });
    }

    /// A checklist verdict on `ticket`'s work kept for the PM's acceptance: the
    /// change itself, or the one a review checks.
    fn qa_seen_kept(&mut self, squad: Option<String>, ticket: TicketId, seen: QaSeen) {
        let (ok, detail) = match &seen {
            QaSeen::Passed => (true, String::new()),
            QaSeen::Failed(failed) => (false, failed.join("; ")),
            QaSeen::Unavailable(_) => return,
        };
        if let Some(squad) = squad
            && let Some(journal) = self.journal(&squad)
        {
            let on = journal.independent_review(ticket).map_or(ticket, |r| r.ticket);
            let _ = journal.record_qa_check(on, ok, &detail);
        }
    }

    /// Why `tickets` can't be accepted yet: a review still running, or a last
    /// `qa_check` that failed. `None`: nothing holds them.
    pub(super) fn not_yet_acceptable(&mut self, squad: &str, tickets: &[TicketId]) -> Option<String> {
        for &t in tickets {
            self.settle_dropped_reviews(squad, t);
        }
        // Waiting for the platform's judgment of which reviews it needs: nothing is decided about it yet.
        let judging: Vec<TicketId> = tickets.iter().copied().filter(|t| matches!(self.review_judgments.get(&(squad.to_owned(), *t)), Some(JudgeState::Pending { .. }))).collect();
        let mut lost = Vec::new();
        for &t in tickets {
            if !judging.contains(&t) && self.judgment_lost(squad, t) {
                lost.push(t);
            }
        }
        let journal = self.journal(squad)?;
        let mut why = Vec::new();
        for &t in tickets {
            if judging.contains(&t) {
                why.push(format!("T-{t} waits for the judgment of which reviews it needs — it comes to you after them"));
            } else if lost.contains(&t) {
                why.push(format!("T-{t}'s reviews were not all made (its review judgment lost on a restart, or a review that could not be made), so they start now — it comes to you on their verdicts"));
            } else if journal.independent_reviews(t).iter().any(|r| r.verdict.is_none()) {
                why.push(format!("T-{t}'s independent review is still running — it comes to you on its verdict"));
            } else if let Some((false, detail)) = journal.last_qa_check(t) {
                why.push(format!("T-{t}'s last qa_check failed ({detail}) — send it back with what failed"));
            }
        }
        (!why.is_empty()).then(|| format!("Not accepted: {}.", why.join("; ")))
    }
}
