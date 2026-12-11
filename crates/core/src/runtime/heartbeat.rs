//! The squad's heartbeat (`crate::heartbeat`): routines the PM proposes,
//! kept while they wait for the person — in memory only, like a change to
//! the team — and turned on only by the person's click, as their own
//! [`Command::SaveRoutine`] would; and the PM woken once over a board left
//! empty, at most once a day, unless the person turned that off.

use equipe_protocol::routines::RoutineProposal;

use super::*;
use crate::heartbeat as rules;

impl Runtime {
    /// `squad`'s proposed routines waiting for the person, oldest first.
    pub(super) fn routine_proposals(&mut self, squad: &str) -> &mut Vec<RoutineProposal> {
        self.routine_proposals.entry(squad.to_owned()).or_default()
    }

    /// `propose_routine`: checked, kept, and shown; the PM told the person
    /// decides on a card.
    pub(super) fn propose_routine(&mut self, squad: &str, member: &str, id: SessionId, args: &Value) -> Result<String, String> {
        if !self.sessions.get(&id).is_some_and(Session::is_pm) {
            return Err("Only the PM proposes routines. Tell the PM what should come regularly, and it proposes it to the person.".into());
        }
        let kept = self.routines(squad);
        let waiting = self.routine_proposals(squad).clone();
        // Its time is the person's, never this machine's: kept in local time, as routines run.
        let person = self.notify_settings(squad).utc_offset_secs;
        let (routine, reason) = rules::check(args, &kept, &waiting, MAX_ROUTINES, person, crate::escalation::local_utc_offset(now_secs()))?;
        let title = routine.title.clone();
        let proposal = RoutineProposal { id: equipe_protocol::new_session_id(), routine, reason, by: member.to_owned(), session: id, proposed_at: now_secs() };
        self.routine_proposals(squad).push(proposal.clone());
        self.publish(Event::RoutineProposed { squad: squad.to_owned(), proposal });
        Ok(format!(
            "\"{title}\" is on a card in front of the person: one click turns it on. You are told what they decide; \
don't ask them in words meanwhile."
        ))
    }

    fn take_routine_proposal(&mut self, squad: &str, id: u64) -> Option<RoutineProposal> {
        let waiting = self.routine_proposals(squad);
        let at = waiting.iter().position(|p| p.id == id)?;
        Some(waiting.remove(at))
    }

    /// The person's yes: saved as their own `SaveRoutine` saves it, the card
    /// closed everywhere, and the PM told. Decided already: nothing more.
    pub(super) fn approve_routine(&mut self, squad: &str, id: u64) {
        let Some(proposal) = self.take_routine_proposal(squad, id) else { return };
        let title = proposal.routine.title.clone();
        let before = self.routines(squad).len();
        self.save_routine(squad, proposal.routine);
        let saved = self.routines(squad).len() > before;
        self.publish(Event::RoutineProposalClosed { squad: squad.to_owned(), id, approved: saved });
        if saved {
            let line = format!("The person turned on your routine \"{title}\": it comes to you on its schedule as a [Routine · {title}] message.");
            let shown = say!(self, "news.routine_on", title = title);
            self.brief_pm(squad, line, Some(shown));
        }
    }

    /// The person's no: nothing is saved; the PM is told, not to propose it again.
    pub(super) fn decline_routine(&mut self, squad: &str, id: u64) {
        let Some(proposal) = self.take_routine_proposal(squad, id) else { return };
        let title = proposal.routine.title;
        self.publish(Event::RoutineProposalClosed { squad: squad.to_owned(), id, approved: false });
        let line = format!("The person declined your routine \"{title}\". Don't propose it again unless they ask.");
        let shown = say!(self, "news.routine_declined", title = title);
        self.brief_pm(squad, line, Some(shown));
    }

    /// How `squad` escalates what stays a bottleneck: its own settings, else the person's default.
    pub(super) fn notify_settings(&self, squad: &str) -> equipe_protocol::importance::NotifySettings {
        crate::escalation::effective(&self.config.home, self.journals.get(squad).and_then(Journal::notify_settings))
    }

    /// The person sets how the squad escalates ([`Command::SetNotify`]): kept for the squad, told to the screens.
    pub(super) fn set_notify(&mut self, squad: &str, settings: equipe_protocol::importance::NotifySettings) {
        let Some(journal) = self.journal(squad) else { return };
        if let Err(err) = journal.set_notify_settings(&settings) {
            crate::daemon_log!("equipe: {squad}: the notification settings weren't kept: {err}");
            return;
        }
        self.publish(Event::NotifyChanged { squad: squad.to_owned(), settings });
    }

    /// Each minute: what stays a bottleneck is told — once per level, never
    /// in quiet hours, never past the hourly cap ([`crate::escalation`]) — to
    /// every screen and paired phone; and the PM brings the longest-held up
    /// to the person first in conversation.
    pub(super) async fn tell_escalations(&mut self, squad: &str) {
        let settings = self.notify_settings(squad);
        let tickets = self.tickets(squad);
        let asks = self.waiting_asks(squad);
        let pm_accepts = self.journals.get(squad).is_none_or(Journal::pm_accepts);
        let now = now_secs();
        let items = crate::escalation::items_of(&crate::importance::waiting_list(&tickets, &asks, pm_accepts), now);
        let notices = self.escalation.entry(squad.to_owned()).or_default().step(now, &items, &settings);
        for notice in notices {
            // Told with its next message, not with a turn of its own: the line says to bring it up
            // in its next message to the person, and a turn spent reading it does nothing.
            if let (Some(_), Some(line)) = (self.pm_of(squad), crate::escalation::pm_line(&notice)) {
                self.brief_pm(squad, line, None);
            }
            self.publish(Event::Escalated { squad: squad.to_owned(), notice });
        }
    }

    /// The person's word, in a conversation of `session`'s squad: the board isn't idle.
    pub(super) fn note_person_active(&mut self, session: SessionId) {
        let Some(squad) = self.sessions.get(&session).and_then(|s| s.squad.clone()) else { return };
        if let Some(Err(err)) = self.journal(&squad).map(|j| j.set_active_at(now_secs())) {
            crate::daemon_log!("equipe: {squad}: when the person was last here wasn't kept: {err}");
        }
    }

    /// The person sets how long an empty board waits before the PM is woken
    /// (0: never); a board already quiet that long wakes it now.
    pub(super) async fn set_idle_wake(&mut self, squad: &str, hours: u32) {
        let Some(journal) = self.journal(squad) else { return };
        if let Err(err) = journal.set_idle_wake_hours(hours) {
            crate::daemon_log!("equipe: {squad}: the idle wake wasn't kept: {err}");
        }
        self.wake_if_idle(squad).await;
        self.publish(Event::IdleWakeChanged { squad: squad.to_owned(), hours });
    }

    /// Each minute: every squad whose board lies empty and quiet wakes its PM;
    /// one whose board is light and whose person kept ideas asks it about them.
    pub(super) async fn wake_idle_pms(&mut self) {
        let squads: Vec<String> = self.journals.keys().cloned().collect();
        // What this pass hands a PM goes in one wake when it ends, not one turn per notice.
        self.pm_batch = Some(Vec::new());
        self.wake_idle_pms_pass(squads).await;
        for (squad, pm, text) in merge_wakes(self.pm_batch.take().unwrap_or_default()) {
            self.hand_to_pm_now(&squad, pm, text).await;
        }
    }

    async fn wake_idle_pms_pass(&mut self, squads: Vec<String>) {
        for squad in squads {
            self.remind_of_reviews(&squad).await;
            self.tell_escalations(&squad).await;
            self.tell_waiting_on_person(&squad).await;
            self.watch_cloud_live(&squad).await;
            self.tell_request_news(&squad);
            self.surface_uncovered(&squad).await;
            self.tell_decided(&squad);
            self.digest_landed(&squad);
            // A squad that builds directly spends no model turn the person didn't ask for on an empty board, old
            // waits or kept ideas (`cost_levers::direct`): what waits on the person still reaches them through the
            // escalations above, read with the PM's next turn, and a routine the person turned on still runs.
            if !crate::cost_levers::direct() {
                self.ask_about_stale_waits(&squad).await;
                if !self.wake_if_idle(&squad).await {
                    self.ask_about_ideas(&squad).await;
                }
            }
        }
    }

    /// Where the PM accepts, handed-in work it left waiting past a couple of
    /// hours is brought up to it — in one message, each ticket at most every
    /// few hours, as a routine is handed to it (after its turn if one runs).
    /// A hand-in's own wake can be missed mid-turn; work shouldn't wait days.
    async fn remind_of_reviews(&mut self, squad: &str) {
        if !self.journal(squad).is_some_and(Journal::pm_accepts) {
            return;
        }
        let Some(pm) = self.pm_of(squad) else { return };
        let pm_name = self.sessions.get(&pm).and_then(|s| s.name().map(str::to_owned)).unwrap_or_default();
        let tickets = self.tickets(squad);
        let on_cards: Vec<TicketId> = self.accepts.get(squad).map(|cards| cards.iter().flat_map(|p| p.tickets.iter().copied()).collect()).unwrap_or_default();
        let now = now_secs();
        let nudged = self.review_nudged.entry(squad.to_owned()).or_default();
        nudged.retain(|id, _| tickets.iter().any(|t| t.id == *id && t.status == TicketStatus::Review));
        let due = crate::accept::stale_reviews(&tickets, &pm_name, &on_cards, nudged, now);
        if due.is_empty() {
            return;
        }
        for (id, _) in &due {
            nudged.insert(*id, now);
        }
        crate::daemon_log!("equipe: {squad}: {} handed-in tickets wait past {}h; the PM is reminded", due.len(), crate::accept::REVIEW_NUDGE_AFTER / 3600);
        self.hand_to_pm(squad, pm, crate::accept::stale_review_message(&due)).await;
    }

    /// Tickets left waiting on the person for days are brought up to the PM
    /// — all of them in one message, at most once a day, as a routine is
    /// handed to it — for it to ask the person whether each is still needed
    /// or can be closed. A wait nobody answers shouldn't sit for weeks.
    async fn ask_about_stale_waits(&mut self, squad: &str) {
        let Some(asked_at) = self.journal(squad).map(Journal::stale_waits_asked_at) else { return };
        let now = now_secs();
        let stale = rules::stale_waits(&self.tickets(squad), now);
        if !rules::stale_waits_due(stale.len(), asked_at, now) {
            return;
        }
        let Some(pm) = self.pm_of(squad) else { return };
        if let Some(Err(err)) = self.journal(squad).map(|j| j.set_stale_waits_asked_at(now)) {
            crate::daemon_log!("equipe: {squad}: the stale waits' ask wasn't kept: {err}");
            return;
        }
        crate::daemon_log!("equipe: {squad}: {} tickets wait on the person past {} days; the PM is asked to check them", stale.len(), rules::STALE_WAIT_AFTER / 86_400);
        self.hand_to_pm(squad, pm, rules::stale_waits_message(&stale)).await;
    }

    /// The PM asked, at most every few days, whether one of the person's
    /// ideas has its time now — as a routine is handed to it. `true`: it was.
    async fn ask_about_ideas(&mut self, squad: &str) -> bool {
        let Some((hours, woken_at)) = self.journal(squad).map(|j| (j.idle_wake_hours(), j.ideas_woken_at())) else {
            return false;
        };
        let tickets = self.tickets(squad);
        let now = now_secs();
        let ideas = rules::kept_ideas(&tickets, now);
        let open = rules::open_tickets(&tickets);
        if !rules::ideas_due(hours, ideas.len(), open, rules::waiting_proposals(&tickets), woken_at, now) {
            return false;
        }
        let Some(pm) = self.pm_of(squad) else { return false };
        if let Some(Err(err)) = self.journal(squad).map(|j| j.set_ideas_woken_at(now)) {
            crate::daemon_log!("equipe: {squad}: the ideas' look wasn't kept: {err}");
            return false;
        }
        crate::daemon_log!("equipe: {squad}: the board is light and {} ideas wait; the PM is asked about them", ideas.len());
        let text = rules::ideas_message(&ideas, open);
        self.hand_to_pm(squad, pm, text).await;
        true
    }

    /// `text` to the PM as a routine's would be: now, or after its turn —
    /// unless it is a status note that repeats over an unchanged board
    /// ([`crate::wake_gate`]): then counted, and read with its next turn.
    pub(super) async fn hand_to_pm(&mut self, squad: &str, pm: SessionId, text: String) {
        if self.held_back(squad, pm, &text) {
            return;
        }
        self.hand_to_pm_ungated(squad, pm, text).await;
    }

    /// [`Runtime::hand_to_pm`] past the wake gate: for a caller that asked it already.
    pub(super) async fn hand_to_pm_ungated(&mut self, squad: &str, pm: SessionId, text: String) {
        // In the heartbeat's pass: kept, to go with the rest of the pass's in one turn.
        if let Some(batch) = self.pm_batch.as_mut() {
            batch.push((squad.to_owned(), pm, text));
            return;
        }
        self.hand_to_pm_now(squad, pm, text).await;
    }

    /// Whether the wake gate holds `text` back from `squad`'s PM `pm`: when it
    /// does, the PM's briefing carries one line counting what was held, the
    /// squad's journal counts it, and no model turn starts.
    pub(super) fn held_back(&mut self, squad: &str, pm: SessionId, text: &str) -> bool {
        use crate::wake_gate::{DIGEST_PREFIX, Decision, Kind};
        let Some(kind) = Kind::of(text) else { return false };
        // News waits in its briefing (an engine back, room on the disk, a finding): the turn reads it.
        let news = self.sessions.get(&pm).is_some_and(|s| s.briefing.iter().any(|line| !line.starts_with(DIGEST_PREFIX)));
        let board = self.board_print(squad);
        let store = journal_for(&mut self.journals, &self.config.home, squad).map(|j| j as &dyn crate::wake_gate::Store);
        let Decision::Skip { digest } = self.wake_gate.check(squad, text, board, news, now_secs(), store) else { return false };
        crate::daemon_log!("equipe: {squad}: the PM's {} note repeats over an unchanged board; held back, no turn", kind.label());
        if let Some(Err(err)) = self.journal(squad).map(|j| j.count_wake_skip(kind.label())) {
            crate::daemon_log!("equipe: {squad}: the held-back wake wasn't counted: {err}");
        }
        if let Some(session) = self.sessions.get_mut(&pm) {
            session.briefing.retain(|line| !line.starts_with(DIGEST_PREFIX));
            session.briefing.push(digest);
        }
        self.save_waiting(pm);
        true
    }

    /// A fingerprint of what the PM acts on in `squad`: each ticket's status,
    /// owner and last change, and what waits on the person.
    fn board_print(&mut self, squad: &str) -> u64 {
        let tickets = self.tickets(squad);
        let mut print = crate::wake_gate::Print::default().len(tickets.len());
        for t in tickets.iter() {
            print = print.u64(u64::from(t.id)).str(t.status.label()).opt_str(t.assignee.as_deref()).opt_u64(t.updated_at);
        }
        let asks = self.waiting_asks(squad);
        print = print.len(asks.len());
        for a in &asks {
            print = print.str(&a.label).len(a.tickets.len());
            for t in &a.tickets {
                print = print.u64(u64::from(*t));
            }
            print = print.u64(a.since);
        }
        print.finish()
    }

    /// A turn of `id` starts on `body`: for a PM, what the wake gate held back
    /// was read with it; a turn that isn't one of the gate's own notes (the
    /// person, an answer, a hand-in, a failure) lets the next note through.
    pub(super) fn pm_turn_seen(&mut self, id: SessionId, body: &str) {
        let Some(session) = self.sessions.get(&id).filter(|s| s.is_pm()) else { return };
        let Some(squad) = session.squad.clone() else { return };
        let only_notes = self.pm_woken.contains(&id) && ["[equipe self-watch]", "[Waiting on the person"].iter().any(|tag| body.contains(tag));
        if only_notes {
            self.status_note_turns.insert(id);
            self.wake_gate.read(&squad);
        } else {
            self.status_note_turns.remove(&id);
            let store = journal_for(&mut self.journals, &self.config.home, &squad).map(|j| j as &dyn crate::wake_gate::Store);
            self.wake_gate.forget(&squad, now_secs(), store);
        }
    }

    async fn hand_to_pm_now(&mut self, squad: &str, pm: SessionId, text: String) {
        self.pm_woken.insert(pm);
        // About several projects: it, and the PM's answer, go in the team chat.
        let tickets = self.tickets(squad);
        let project_of = |id| tickets.iter().find(|t: &&Ticket| t.id == id).and_then(|t| t.app.clone().or_else(|| t.project.as_deref().map(board::project_name)));
        // About one project's work (its tickets, or tagged `(project …)`): the turn is that project's, so the note
        // and the PM's answer go to its chat. Else, as before, the squad's home.
        let about = crate::turn_context::one_project(&text, project_of).or_else(|| self.hq(squad).map(|hq| board::project_name(&hq)));
        let text = crate::turn_context::for_its_chat(text, self.projects(squad).len(), project_of);
        self.said_about = Some(about);
        self.hand_as_platform(pm, text).await;
        self.said_about = None;
    }

    /// `text` to member `id` as equipe's own word (a nudge, a routine, a
    /// reminder): after its turn if one runs, else now. Its conversation
    /// records it as a system message — never as the person's, so no screen
    /// shows it as theirs and it is never kept as their request.
    pub(super) async fn hand_as_platform(&mut self, id: SessionId, text: String) {
        self.mark_platform_said(&text);
        match self.sessions.get(&id) {
            Some(s) if s.is_working() => self.leave_memo(id, text),
            _ => self.submit(id, text).await,
        }
    }

    /// The PM woken once over an empty, quiet board — as a routine is handed
    /// to it, after its turn if one runs. `true`: it was.
    async fn wake_if_idle(&mut self, squad: &str) -> bool {
        let Some((hours, active_at, woken_at)) = self.journal(squad).map(|j| (j.idle_wake_hours(), j.active_at(), j.idle_woken_at())) else {
            return false;
        };
        if hours == 0 {
            return false;
        }
        let tickets = self.tickets(squad);
        let now = now_secs();
        if !rules::idle_due(hours, rules::open_tickets(&tickets), rules::last_activity(&tickets, active_at), woken_at, now) {
            return false;
        }
        let Some(pm) = self.pm_of(squad) else { return false };
        if let Some(Err(err)) = self.journal(squad).map(|j| j.set_idle_woken_at(now)) {
            crate::daemon_log!("equipe: {squad}: the idle wake's time wasn't kept: {err}");
            return false;
        }
        crate::daemon_log!("equipe: {squad}: the board lay empty for {hours}h; the PM is woken");
        let ideas = rules::kept_ideas(&tickets, now);
        // The ideas are looked at in this wake: not asked about again for a while.
        if !ideas.is_empty() {
            let _ = self.journal(squad).map(|j| j.set_ideas_woken_at(now));
        }
        let text = rules::idle_message(hours, self.routines(squad).len(), &ideas);
        self.hand_to_pm(squad, pm, text).await;
        true
    }
}

/// What a pass handed the PMs, one entry per PM: the texts in the order they came, one under another.
fn merge_wakes(batch: Vec<(String, SessionId, String)>) -> Vec<(String, SessionId, String)> {
    let mut merged: Vec<(String, SessionId, String)> = Vec::new();
    for (squad, pm, text) in batch {
        match merged.iter_mut().find(|(s, p, _)| *s == squad && *p == pm) {
            Some((_, _, joined)) => {
                joined.push_str("\n\n");
                joined.push_str(&text);
            }
            None => merged.push((squad, pm, text)),
        }
    }
    merged
}

#[cfg(test)]
mod wake_tests {
    use super::*;

    #[test]
    fn a_pass_wakes_each_pm_once() {
        let batch = vec![("a".to_owned(), 1u64, "one".to_owned()), ("b".to_owned(), 2u64, "other".to_owned()), ("a".to_owned(), 1u64, "two".to_owned())];
        let merged = merge_wakes(batch);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].2, "one\n\ntwo");
        assert_eq!(merged[1].2, "other");
    }
}
