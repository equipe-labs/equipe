//! Which prompt profile a turn runs in (`cost_levers::Profile`), decided once as it starts and before anything of the
//! turn changes ([`Runtime::lean_start`]): whether lean is wanted, whether a lean conversation that no longer may stay
//! lean is handed off first, and whether the turn can run at all — a turn that can't safely carry its role's
//! instructions, or whose conversation's profile can't be told, waits ([`Runtime::hold_lean`]) and is tried again
//! ([`Runtime::release_lean_held`]). What the turn then runs in is [`Runtime::turn_profile`]. Everything the turn sends —
//! its charter, its environment, its message, its ledger tag — follows that one decision.

use super::*;
use crate::cost_levers::{Kept, LeanRole, Profile, Step};
use crate::role_instructions::Found;

/// Lean, for a turn: its role, and the role's instructions as read for it (`Found::Text` or `Found::Absent`).
pub(super) struct LeanPlan {
    pub role: LeanRole,
    pub found: Found,
}

/// What [`Runtime::lean_start`] settled for a turn about to start.
#[derive(Default)]
pub(super) struct LeanStart {
    /// Lean for a new conversation: wanted, and its role's instructions carried.
    pub fresh: Option<LeanPlan>,
    /// Lean for the conversation it resumes: it began lean and goes on so — as wanted, or while its hand-off waits.
    pub resumed: Option<LeanPlan>,
    /// The packet a new conversation opens with: from a hand-off made now, or one an earlier start left.
    pub opening: Option<String>,
    /// Its conversation may be lean and something open waits in it: it is not started over now, by the person's
    /// request or for room (`refresh_desk`) — the request is kept for when that is settled.
    pub keep_conversation: bool,
}

impl LeanStart {
    /// The plan for the turn as it runs: a new conversation's or a resumed one's.
    pub fn plan(&self, resuming: bool) -> Option<&LeanPlan> {
        if resuming { self.resumed.as_ref() } else { self.fresh.as_ref() }
    }
}

/// Whose new conversation a hand-off waits for, in the journal (`Journal::hand_off_lean`).
pub(super) fn handoff_owner(id: SessionId, ticket: Option<TicketId>) -> String {
    match ticket {
        Some(t) => format!("ticket:{t}"),
        None => format!("desk:{id}"),
    }
}

/// A conversation's profile as kept, and whether it lost what lean needs.
struct KeptNow {
    kept: Kept,
    unfit: bool,
}

impl Runtime {
    /// Session `id`'s lean role, when lean is wanted for its turn: eligible (`cost_levers::lean_role_for`) and its
    /// switch on. Its member's squad and role id with it.
    fn lean_wanted(&self, id: SessionId) -> Option<LeanRole> {
        // A read-only helper's review run has a short charter of its own (`crate::helper_agents`), never lean's.
        if self.helper_of(id).is_some() {
            return None;
        }
        let s = self.sessions.get(&id)?;
        let member = s.member.as_ref()?;
        let squad = s.squad.as_deref()?;
        // The model the turn will ask for, as its launch picks it: on another provider's endpoint it isn't the gateway's.
        let chose = self.journals.get(squad).is_some_and(|j| j.person_models().contains(&member.name));
        let model = cost_levers::direct_pm_model(true, s.is_pm() && s.work.is_none(), chose).map(str::to_owned).or_else(|| s.model.clone());
        let on_provider = model.as_deref().is_some_and(|m| self.on_provider(m).is_some());
        let facts = cost_levers::LeanFacts {
            role: &member.role,
            on_ticket: s.work.is_some(),
            lite: s.work.as_ref().is_some_and(|w| w.lite),
            direct: true,
            claude: s.engine == Engine::Claude,
            gateway: !on_provider && on_claude_gateway(&[]),
            member_tools: has_tools(s) && self.config.equipe_binary.is_some(),
            direct_builder_lane: direct_builder_lane(s),
        };
        cost_levers::lean_role_for(&facts).filter(|r| r.lever().on())
    }

    /// The profile engine conversation `handle` of `squad` began with, as kept: no row is a conversation begun before
    /// profiles were kept (full); a row read whole that names no profile this build knows is `Unknown` (handed off).
    /// `Err`: it couldn't be read at all — the journal not open, the row not readable — and nothing is decided on it,
    /// on any team: the turn waits, its conversation where it is.
    fn kept_now(&mut self, squad: &str, handle: &str) -> Result<KeptNow, String> {
        match self.journal(squad).map(|j| j.engine_profile(handle)) {
            Some(Ok(None)) => Ok(KeptNow { kept: Kept::Legacy, unfit: false }),
            Some(Ok(Some(row))) => Ok(KeptNow { kept: Profile::read(&row.code, row.version).map_or(Kept::Unknown, Kept::Known), unfit: row.unfit }),
            Some(Err(err)) => Err(err.to_string()),
            None => Err("the squad's journal couldn't be opened".into()),
        }
    }

    /// The conversation session `id`'s turn would resume, its squad and its ticket: Claude Code's only.
    fn resumable(&self, id: SessionId) -> Option<(String, String, Option<TicketId>)> {
        let s = self.sessions.get(&id)?;
        if s.engine != Engine::Claude || s.member.is_none() {
            return None;
        }
        let handle = match &s.work {
            Some(w) => w.claude_session.clone(),
            None => s.claude_session.clone(),
        }?;
        Some((handle, s.squad.clone()?, s.work.as_ref().map(|w| w.ticket)))
    }

    /// As session `id`'s turn is about to start, before anything of it changes: what the lean profile asks of it.
    /// Whether a new conversation may begin lean (`cost_levers::direct`, its switch, its role) is one question; what
    /// becomes of a conversation that began lean is another, answered on every team — one where lean no longer holds
    /// (switched off, or the team no longer builds directly) is never resumed under a full charter it would never see.
    /// `Err(why)`: the turn can't safely run now and waits ([`Self::hold_lean`]) —
    ///
    /// - its role's instructions can't be read safely (`Found::Rejected`) while lean is wanted, or while a conversation
    ///   that began lean is in play: never run without them, nor handed to Claude Code's own loading;
    /// - its conversation began lean (or its profile can't be told) and lean no longer holds for it, but it can't be
    ///   handed off now — something open waits in it (`rotation_blocked`: an approval, a question, a hand-in, kept on
    ///   its own conversation) — and going on lean meanwhile would drop its instructions or its skills;
    /// - on a team that builds directly, the squad's journal can't be opened, a hand-off couldn't be written, or the
    ///   packet an earlier one left couldn't be read.
    ///
    /// Otherwise a lean conversation lean no longer holds for is handed off now, once, to a fresh conversation — full,
    /// when it is handed off for having lost its skills.
    pub(super) fn lean_start(&mut self, id: SessionId, body: &str) -> Result<LeanStart, String> {
        let direct = cost_levers::direct();
        let Some(s) = self.sessions.get(&id) else { return Ok(LeanStart::default()) };
        let (Some(member), Some(squad)) = (s.member.as_ref(), s.squad.clone()) else { return Ok(LeanStart::default()) };
        if s.engine != Engine::Claude {
            return Ok(LeanStart::default());
        }
        let (name, role_id) = (member.name.clone(), member.role.clone());
        let refresh_asked = s.work.is_none() && s.refresh.is_some();
        if self.journal(&squad).is_none() {
            let resuming = self.resumable(id).is_some();
            return match without_journal(direct, resuming) {
                Some(why) => Err(why),
                None => Ok(LeanStart::default()),
            };
        }
        let wanted = if direct { self.lean_wanted(id) } else { None };
        let resumable = self.resumable(id);
        let kept = match resumable.as_ref() {
            Some((handle, squad, _)) => match self.kept_now(squad, handle) {
                Ok(kept) => Some(kept),
                Err(err) => {
                    crate::daemon_log!("equipe: {squad}: {name}'s conversation's profile couldn't be read: {err}");
                    return Err(format!("its conversation's profile couldn't be read ({err}); it waits where it is and is tried again"));
                }
            },
            None => None,
        };
        let kept_lean = match kept.as_ref().map(|k| &k.kept) {
            Some(Kept::Known(Profile::Lean(r))) => Some(*r),
            _ => None,
        };
        let unknown = matches!(kept.as_ref().map(|k| &k.kept), Some(Kept::Unknown));
        let unfit = kept.as_ref().is_some_and(|k| k.unfit);
        // A conversation that may be lean, with something open in it, stays where it is: not started over, by the
        // person's request or for room, until that is settled — the request is kept. One that lost its skills isn't
        // started over either: it is handed off, to a full conversation (`hand_off`, which takes the request too).
        let may_be_lean = kept_lean.is_some() || unknown;
        let blocked = may_be_lean && self.rotation_blocked(id, &squad);
        let in_play = may_be_lean;
        let resumable = resumable.filter(|_| blocked || unfit || !refresh_asked);
        let found = (wanted.is_some() || in_play).then(|| crate::role_instructions::read(&self.config.home, &squad, &role_id));
        let plan = |role: LeanRole| found.clone().filter(Found::carried).map(|found| LeanPlan { role, found });
        if let Some(Found::Rejected(r)) = &found {
            return Err(format!("its role's instructions can't be used safely: {}", r.said()));
        }
        if let Some(Found::Native(why)) = &found {
            crate::daemon_log!("equipe: {squad}: {name}'s role's instructions need Claude Code's own loading ({why}): not lean");
        }
        let Some((handle, _, ticket)) = resumable else {
            // A new conversation: lean when wanted and carried — full when a hand-off says so — opened with the
            // packet an earlier hand-off left.
            let pending = match self.pending_handoff(id) {
                Ok(pending) => pending,
                Err(err) if direct => return Err(format!("the summary its conversation is to go on from couldn't be read ({err}); it is tried again")),
                Err(err) => {
                    crate::daemon_log!("equipe: {squad}: {name}'s hand-off packet couldn't be read: {err}");
                    None
                }
            };
            let force_full = pending.as_ref().is_some_and(|(_, full)| *full);
            return Ok(LeanStart { fresh: wanted.filter(|_| !force_full).and_then(plan), resumed: None, opening: pending.map(|(p, _)| p), keep_conversation: false });
        };
        let KeptNow { kept, .. } = kept.unwrap_or(KeptNow { kept: Kept::Unknown, unfit: false });
        // A lean conversation that lost its skills, or can't carry its role's instructions now, goes on no further.
        let step = match cost_levers::profile_step(kept, wanted) {
            Step::Go(Profile::Lean(_)) if unfit || !found.as_ref().is_some_and(Found::carried) => Step::HandOff,
            step => step,
        };
        match step {
            Step::Go(Profile::Full) => Ok(LeanStart { fresh: wanted.and_then(plan), keep_conversation: blocked, ..LeanStart::default() }),
            Step::Go(Profile::Lean(r)) => Ok(LeanStart { fresh: wanted.and_then(plan), resumed: plan(r), opening: None, keep_conversation: blocked }),
            // Lean goes on meanwhile only where lean still may run: not once its skills were lost, nor on a team that
            // no longer builds directly.
            Step::HandOff if blocked => match kept_lean.filter(|_| !unfit && direct).and_then(plan) {
                // Something open waits in it: it goes on lean, its instructions carried, and is handed off once that is
                // settled. Its skills are written below; if they can't be, the turn waits (`lean_skills_lost`).
                Some(resumed) => {
                    crate::daemon_log!("equipe: {squad}: {name}'s lean conversation waits on something open; it goes on lean and is handed off once that is settled");
                    Ok(LeanStart { fresh: None, resumed: Some(resumed), opening: None, keep_conversation: true })
                }
                None if kept_lean.is_some() => Err(match &found {
                    _ if unfit => "its skills couldn't be written, so its lean conversation goes on no further, and it can't move to a new one while something waits on you; it is tried again".to_owned(),
                    _ if !direct => "this team no longer builds directly, so its lean conversation goes on no further, and it can't move to a new one while something waits on you; it is tried again".to_owned(),
                    Some(Found::Native(_)) => "its role's instructions now import other files (`@path`), which its lean conversation can't load, and it can't move to a new conversation while something waits on you. Take the import out of the role's instructions file, or wait until what is open is settled elsewhere".to_owned(),
                    _ => "its conversation can't carry its role's instructions, and can't move to a new one while something waits on you".to_owned(),
                }),
                None => Err("its conversation's profile can't be told, and it can't move to a new conversation while something waits on you; it is tried again".to_owned()),
            },
            Step::HandOff => {
                let opening = self.hand_off(id, &squad, &handle, ticket, body, unfit)?;
                Ok(LeanStart { fresh: wanted.filter(|_| !unfit).and_then(plan), resumed: None, opening: Some(opening), keep_conversation: false })
            }
        }
    }

    /// A lean conversation lean no longer holds for is not resumed under a full charter it would never see — Claude
    /// Code keeps the one it began with — but handed off, once, to a fresh conversation, the way a conversation at its
    /// context budget is: its handle forgotten, its profile row gone and the packet it opens with kept, in one write,
    /// so a failed start or a daemon stop opens the next fresh turn with the same packet ([`Self::pending_handoff`]).
    /// `force_full`: the new conversation begins full, whatever is wanted then (it lost what lean needs). The packet;
    /// `Err` when it couldn't be written (nothing changed: the turn waits and tries again).
    fn hand_off(&mut self, id: SessionId, squad: &str, handle: &str, ticket: Option<TicketId>, body: &str, force_full: bool) -> Result<String, String> {
        let used = self.sessions.get(&id).map_or(0, |s| if s.work.is_some() { s.context.map_or(0, |(u, _)| u) } else { s.desk_context.map_or(0, |(u, _)| u) });
        let Some((packet, name, _)) = self.rotation_packet(id, squad, body, used) else {
            return Err("its conversation's summary couldn't be made; it is tried again".into());
        };
        let owner = handoff_owner(id, ticket);
        let marker = ticket.is_none().then(|| cost_levers::fresh_turn_key(id));
        let kept = match self.journal(squad) {
            Some(j) => j.hand_off_lean(&owner, handle, ticket.is_none().then_some(id), ticket, marker.as_deref().map(|m| (m, now_secs())), &packet, force_full).map_err(|e| e.to_string()),
            None => Err("the squad's journal isn't open".into()),
        };
        if let Err(err) = kept {
            crate::daemon_log!("equipe: {squad}: {name}'s lean conversation couldn't be handed off: {err}");
            return Err(format!("its conversation couldn't be moved to a new one ({err}); it is tried again"));
        }
        self.compaction_began(id, compact::By::Equipe, CompactTrigger::Auto);
        if let Some(s) = self.sessions.get_mut(&id) {
            s.context = None;
            match s.work.as_mut() {
                Some(w) => {
                    w.claude_session = None;
                    w.history.clear();
                }
                None => {
                    s.claude_session = None;
                    s.history.clear();
                    s.desk_context = None;
                    // A request to start over is met: this is a new conversation.
                    s.refresh = None;
                }
            }
        }
        if let Some(t) = ticket
            && let Some(j) = self.journal(squad)
        {
            let _ = j.ticket_event(t, "equipe", "context refreshed", &format!("{name}'s conversation goes on in a fresh session, opened with a packet"));
        }
        crate::daemon_log!("equipe: {squad}: {name}'s lean conversation is handed off to a fresh one");
        let shown = say!(self, "notice.context_rotated");
        self.publish(Event::Notice { undo: None, session: id, text: shown });
        self.compaction_ended(id, None);
        Ok(packet)
    }

    /// The packet an earlier hand-off left for session `id`'s new conversation, while none has been named, and
    /// whether that conversation begins full: a start that failed, or a daemon stopped before the engine named it,
    /// opens the next fresh turn with it again. A read that fails — the journal not open included — is not taken for
    /// none: the turn would go on without it.
    fn pending_handoff(&mut self, id: SessionId) -> Result<Option<(String, bool)>, String> {
        let Some(s) = self.sessions.get(&id) else { return Ok(None) };
        let owner = handoff_owner(id, s.work.as_ref().map(|w| w.ticket));
        let Some(squad) = s.squad.clone() else { return Ok(None) };
        match self.journal(&squad) {
            Some(j) => j.lean_handoff(&owner).map_err(|e| e.to_string()),
            None => Err("the squad's journal couldn't be opened".into()),
        }
    }

    /// The profile session `id`'s turn runs in, once its conversation is chosen (a desk refreshed or rotated meanwhile
    /// starts a new one): a new conversation is lean when `start` found it so; a resumed one only when it began lean
    /// and goes on so — a conversation begun full stays full.
    pub(super) fn turn_profile(&self, id: SessionId, start: &LeanStart) -> Profile {
        let resuming = self.resumable(id).is_some();
        start.plan(resuming).map_or(Profile::Full, |p| Profile::Lean(p.role))
    }

    /// A resumed lean conversation whose skills couldn't be written this turn: never run without them. Its row is
    /// marked (`Journal::mark_engine_profile_unfit`) so it is handed off at its next start — after a restart too, and
    /// never a later conversation of the same session — and this turn, nothing of it sent, starts again at once: handed
    /// off, or waiting while something open keeps it from moving.
    pub(super) fn lean_skills_lost(&mut self, id: SessionId, whole: String) {
        let Some((handle, squad, _)) = self.resumable(id) else { return };
        let marked = self.journal(&squad).map(|j| j.mark_engine_profile_unfit(&handle));
        if let Some(s) = self.sessions.get_mut(&id) {
            s.turn_began = None;
        }
        match marked {
            Some(Ok(true)) if !self.rotation_blocked(id, &squad) => {
                crate::daemon_log!("equipe: {squad}: a lean conversation's skills couldn't be written: handed off now");
                self.start_turn(id, whole);
            }
            Some(Ok(_)) => self.hold_lean(id, whole, "its skills couldn't be written, and its conversation can't move to a new one while something waits on you; it is tried again".into()),
            Some(Err(err)) => self.hold_lean(id, whole, format!("its skills couldn't be written, nor that kept ({err}); it is tried again")),
            None => self.hold_lean(id, whole, "its skills couldn't be written; it is tried again".into()),
        }
    }

    /// Session `id`'s turn, asked `whole`, waits: it runs once what keeps it is fixed ([`Self::release_lean_held`],
    /// and with the session's next message, which carries it). The person hears why once for each reason, the daemon's
    /// log too.
    pub(super) fn hold_lean(&mut self, id: SessionId, whole: String, why: String) {
        let name = self.sessions.get(&id).and_then(|s| s.name()).unwrap_or_default().to_owned();
        let squad = self.sessions.get(&id).and_then(|s| s.squad.clone()).unwrap_or_default();
        self.lean_held.entry(id).or_default().push(whole);
        if self.lean_held_why.get(&id) != Some(&why) {
            self.lean_held_why.insert(id, why.clone());
            crate::daemon_log!("equipe: {squad}: {name}'s turn waits: {why}");
            let text = say!(self, "notice.lean_held", member = name, why = why);
            self.publish(Event::Notice { undo: None, session: id, text });
        }
    }

    /// What session `id` was asked while its turns waited, to go in front of its next turn's.
    pub(super) fn take_lean_held(&mut self, id: SessionId) -> Option<String> {
        let asked = self.lean_held.remove(&id)?;
        Some(asked.into_iter().filter(|a| !a.trim().is_empty()).collect::<Vec<_>>().join("\n\n"))
    }

    /// Session `id`'s turn runs: a later wait is told again.
    pub(super) fn lean_runs(&mut self, id: SessionId) {
        self.lean_held_why.remove(&id);
    }

    /// Every turn that waited is tried again, as nothing runs for its session: one that still can't run waits on.
    pub(super) fn release_lean_held(&mut self) {
        let ids: Vec<SessionId> = self.lean_held.keys().copied().collect();
        for id in ids {
            match self.sessions.get(&id) {
                None => {
                    self.lean_held.remove(&id);
                    self.lean_held_why.remove(&id);
                }
                Some(s) if s.is_working() => {}
                Some(_) => self.start_turn(id, String::new()),
            }
        }
    }
}

/// A squad member's turn whose squad journal couldn't be opened: why it waits, or `None` when it may go on as it
/// would have (a new conversation off a team that builds directly: nothing of lean is in play). A conversation it would
/// resume may have begun lean — its profile can't be read — and on a team that builds directly every turn needs it.
fn without_journal(direct: bool, resuming: bool) -> Option<String> {
    (direct || resuming).then(|| "the squad's journal couldn't be opened, so its conversation's profile can't be read; it waits where it is and is tried again".to_owned())
}

#[cfg(test)]
mod tests {
    use super::without_journal;

    #[test]
    fn a_turn_without_its_squads_journal_waits_unless_it_starts_a_new_conversation_off_a_direct_team() {
        assert!(without_journal(false, true).is_some(), "resuming a conversation whose profile can't be read: held");
        assert!(without_journal(true, true).is_some());
        assert!(without_journal(true, false).is_some(), "a team that builds directly needs it for any turn");
        assert_eq!(without_journal(false, false), None, "a new conversation off a direct team goes on as before");
    }
}
