//! The blocks in front of a member's message, said once per conversation and
//! then only as they change ([`turn_context`]), and what each of a PM's
//! turns carried, kept block by block for `equipe usage --pm-context`.

use super::*;

impl Runtime {
    /// `parts` in front of `body` for session `id`'s turn, as its
    /// conversation has been told them so far — whole in a fresh one — and
    /// what each weighed.
    pub(super) fn compose_turn(&mut self, id: SessionId, parts: &[turn_context::Part], body: &str) -> (String, Vec<turn_context::Measure>) {
        let Some(s) = self.sessions.get_mut(&id) else {
            return (turn_context::full(parts, body), Vec::new());
        };
        // The conversation the turn goes on in: its engine session, or the history it carries.
        let (handle, carried) = match &s.work {
            Some(w) => (w.claude_session.clone(), !w.history.is_empty()),
            None => (s.claude_session.clone(), !s.history.is_empty()),
        };
        s.told.begin(handle.as_deref(), handle.is_none() && !carried);
        turn_context::compose(&mut s.told, parts, body)
    }

    /// A PM's desk turn's blocks, its charter's parts beside them, kept in
    /// the squad's journal and said in the daemon's log. `memory`: the part of
    /// `charter` that is the squad's memory index; `None` where the charter
    /// doesn't carry it — a lean turn says it in its message, counted there
    /// (`lean_context`, beside `role_instructions`) — so it is never counted twice.
    pub(super) fn keep_turn_context(&self, id: SessionId, parts: &[turn_context::Measure], charter: Option<&str>, memory: Option<&str>) {
        let Some(s) = self.sessions.get(&id).filter(|s| s.is_pm() && s.work.is_none()) else { return };
        let Some(squad) = s.squad.as_deref() else { return };
        let mut rows: Vec<(&str, usize, usize)> = parts.iter().map(|m| (m.key, m.full, m.sent)).collect();
        if let Some(charter) = charter {
            // The charter is sent with every call; its memory apart.
            let memory = memory.map_or(0, str::len);
            let rest = charter.len().saturating_sub(memory);
            rows.extend([("charter", rest, rest), ("charter.memory", memory, memory)].into_iter().filter(|(_, n, _)| *n > 0));
        }
        let (full, sent): (usize, usize) = rows.iter().filter(|(k, ..)| !k.starts_with("charter")).fold((0, 0), |(f, s), (_, a, b)| (f + a, s + b));
        crate::daemon_log!(
            "equipe: {squad}: PM turn context: {} of {} chars in front of the message sent ({})",
            sent,
            full,
            rows.iter().map(|(k, f, s)| if f == s { format!("{k} {s}") } else { format!("{k} {s}/{f}") }).collect::<Vec<_>>().join(", ")
        );
        if let Some(journal) = self.journals.get(squad) {
            let _ = journal.record_turn_context(id, &rows);
        }
    }

    /// Member `id`'s turn goes on in engine conversation `resume` with `charter`: when that conversation's
    /// charter changed since its last turn, the daemon's log says so. Claude Code keeps the system prompt a
    /// conversation began with when it is resumed (checked 2026-12-01, 2.1.329–2.1.332): the change reaches the
    /// member only after a compaction or in a fresh conversation, and costs no prompt cache meanwhile. Anything a
    /// member must know at once goes in front of its message ([`turn_context`]). A fresh conversation only starts a print.
    pub(super) fn note_charter(&self, id: SessionId, resume: Option<&str>, charter: Option<&str>) {
        let Some(charter) = charter else { return };
        let print = crate::wake_gate::Print::default().str(charter).finish();
        let Ok(mut prints) = self.charter_prints.lock() else { return };
        let before = prints.insert(id, (resume.map(str::to_owned), print, charter.len()));
        if let (Some(resume), Some((Some(was), old, len))) = (resume, before)
            && was == resume
            && old != print
            && let Some(s) = self.sessions.get(&id)
        {
            crate::daemon_log!(
                "equipe: {}: {}'s charter changed within one conversation ({len} → {} chars): it applies after a compaction or in a fresh conversation",
                s.squad.as_deref().unwrap_or("-"),
                s.name().unwrap_or("-"),
                charter.len()
            );
        }
    }
}
