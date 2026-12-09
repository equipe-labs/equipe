//! Which prompt profile a turn runs in (`cost_levers::Profile`), decided once as it starts: whether lean is wanted
//! ([`Runtime::lean_plan`]), whether a lean conversation that no longer may stay lean is handed off first
//! ([`Runtime::lean_handoff`]), and what the turn then runs in ([`Runtime::turn_profile`]). Everything the turn sends —
//! its charter, its environment, its message, its ledger tag — follows that one decision.

use super::*;
use crate::cost_levers::{Kept, LeanRole, Profile, Step};
use crate::role_instructions::Found;

/// Lean, wanted for a turn: its role, eligible and switched on, and the role's instructions as read for it.
pub(super) struct LeanPlan {
    pub role: LeanRole,
    pub found: Found,
}

/// Whose new conversation a hand-off waits for, in the journal (`Journal::hand_off_lean`).
pub(super) fn handoff_owner(id: SessionId, ticket: Option<TicketId>) -> String {
    match ticket {
        Some(t) => format!("ticket:{t}"),
        None => format!("desk:{id}"),
    }
}

impl Runtime {
    /// Whether session `id`'s turn wants the lean profile: its role eligible (`cost_levers::lean_role_for`), its
    /// switch on, nothing lost mid-way, and its role's instructions readable whole and safely — one that isn't keeps
    /// the turn full, where Claude Code reads it as before, and the log says why.
    pub(super) fn lean_plan(&self, id: SessionId) -> Option<LeanPlan> {
        if !cost_levers::direct() {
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
        let role = cost_levers::lean_role_for(&facts).filter(|r| r.lever().on())?;
        if self.lean_unfit.contains(&id) {
            return None;
        }
        let found = crate::role_instructions::read(&self.config.home, squad, &member.role);
        match &found {
            Found::NeedsNative(why) => crate::daemon_log!("equipe: {squad}: {}'s turn stays on the full prompt: its role's instructions need Claude Code's own loading ({why})", member.name),
            Found::Refused(why) => crate::daemon_log!("equipe: {squad}: {}'s turn stays on the full prompt: its role's instructions can't be carried — {why}. Fix the role's instructions file.", member.name),
            Found::Absent | Found::Text(_) => {}
        }
        found.carried().then_some(LeanPlan { role, found })
    }

    /// The profile engine conversation `handle` of `squad` began with, as kept.
    pub(super) fn kept_profile(&mut self, squad: &str, handle: &str) -> Kept {
        match self.journal(squad).map(|j| j.engine_profile(handle)) {
            Some(Ok(None)) => Kept::Legacy,
            Some(Ok(Some((code, version)))) => Profile::read(&code, version).map_or(Kept::Unknown, Kept::Known),
            // Unreadable: not taken for full (it may be lean) — handed off, the way an unknown profile is.
            Some(Err(_)) | None => Kept::Unknown,
        }
    }

    /// The conversation session `id`'s turn would resume, and its squad: Claude Code's only.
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

    /// As session `id`'s turn starts: a lean conversation lean no longer holds for (`plan`: what is wanted now) is not
    /// resumed under a full charter it would never see — Claude Code keeps the one it began with — but handed off,
    /// once, to a fresh conversation, the way a conversation at its context budget is: its handle forgotten, its
    /// profile row gone and the packet it opens with kept, in one write, so a failed start or a daemon stop opens the
    /// next fresh turn with the same packet ([`Self::pending_handoff`]). Nothing is handed off while something open
    /// waits in the conversation (an approval, a hand-in: `rotation_blocked`) — the person's yes is never rebuilt from
    /// a summary; the conversation goes on as it is meanwhile. The packet to open with, or `None`.
    pub(super) fn lean_handoff(&mut self, id: SessionId, plan: Option<&LeanPlan>, prompt: &str) -> Option<String> {
        let (handle, squad, ticket) = self.resumable(id)?;
        if profile_step_for(self.kept_profile(&squad, &handle), plan) != Step::HandOff {
            return None;
        }
        if self.rotation_blocked(id, &squad) {
            crate::daemon_log!("equipe: {squad}: a lean conversation waits on something open; it goes on as it is and is handed off once that is settled");
            return None;
        }
        let used = self.sessions.get(&id).map_or(0, |s| if s.work.is_some() { s.context.map_or(0, |(u, _)| u) } else { s.desk_context.map_or(0, |(u, _)| u) });
        let (packet, name, _) = self.rotation_packet(id, &squad, prompt, used)?;
        let owner = handoff_owner(id, ticket);
        let marker = ticket.is_none().then(|| cost_levers::fresh_turn_key(id));
        let kept = self.journal(&squad).map(|j| j.hand_off_lean(&owner, &handle, ticket.is_none().then_some(id), ticket, marker.as_deref().map(|m| (m, now_secs())), &packet));
        if !matches!(kept, Some(Ok(()))) {
            // Not kept: nothing changed, and the conversation goes on as it is; the next turn tries again.
            crate::daemon_log!("equipe: {squad}: {name}'s lean conversation couldn't be handed off: {:?}", kept.map(|k| k.err()));
            return None;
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
                }
            }
        }
        if let Some(t) = ticket
            && let Some(j) = self.journal(&squad)
        {
            let _ = j.ticket_event(t, "equipe", "context refreshed", &format!("{name}'s conversation goes on in a fresh session, opened with a packet"));
        }
        crate::daemon_log!("equipe: {squad}: {name}'s lean conversation is handed off to a fresh one");
        let shown = say!(self, "notice.context_rotated");
        self.publish(Event::Notice { undo: None, session: id, text: shown });
        self.compaction_ended(id, None);
        Some(packet)
    }

    /// The packet an earlier hand-off left for session `id`'s fresh conversation, while none has been named yet: a
    /// start that failed, or a daemon stopped before the engine named it, opens the next fresh turn with it again.
    pub(super) fn pending_handoff(&mut self, id: SessionId) -> Option<String> {
        let s = self.sessions.get(&id)?;
        if s.engine != Engine::Claude || s.member.is_none() {
            return None;
        }
        let handle = match &s.work {
            Some(w) => w.claude_session.as_ref(),
            None => s.claude_session.as_ref(),
        };
        if handle.is_some() {
            return None;
        }
        let owner = handoff_owner(id, s.work.as_ref().map(|w| w.ticket));
        let squad = s.squad.clone()?;
        self.journal(&squad)?.lean_handoff(&owner).ok().flatten()
    }

    /// The profile session `id`'s turn runs in, once any hand-off is done: a new conversation takes what `plan`
    /// wants; a resumed one keeps what it began with — lean only when it began lean (a hand-off put off meanwhile
    /// included: the conversation is lean whatever is asked), full otherwise.
    pub(super) fn turn_profile(&mut self, id: SessionId, plan: Option<&LeanPlan>) -> Profile {
        let kept = match self.resumable(id) {
            Some((handle, squad, _)) => self.kept_profile(&squad, &handle),
            None => Kept::Fresh,
        };
        match profile_step_for(kept, plan) {
            Step::Go(profile) => profile,
            Step::HandOff => match kept {
                Kept::Known(lean @ Profile::Lean(_)) => lean,
                _ => Profile::Full,
            },
        }
    }
}

fn profile_step_for(kept: Kept, plan: Option<&LeanPlan>) -> Step {
    cost_levers::profile_step(kept, plan.map(|p| p.role))
}
