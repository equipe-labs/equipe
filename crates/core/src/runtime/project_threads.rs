//! One lead conversation per project, wired in (`crate::project_sessions`, `docs/project-sessions.md`).
//!
//! Under the per-team switch the lead's desk keeps an engine conversation per project and one for Home (`thread`
//! `None`). Before each desk turn the conversation of the project the turn is about — the transcript's last mark, which
//! a message, a memo and a turn equipe opens itself all set first — becomes the current one ([`Runtime::enter_desk_thread`]);
//! the others wait in `threads`, resumed when their project's turn comes. A project's conversation then gets only that
//! project's context, files, memory and tool results ([`Runtime::desk_scope`], [`Runtime::scope_call`]); Home sees the
//! other projects only through the overview equipe writes for it.

use super::*;
use crate::project_sessions::{self, Scope};

impl Runtime {
    /// Whether `squad`'s lead keeps one conversation per project.
    pub(super) fn project_sessions_on(&self, squad: &str) -> bool {
        let said = self.journals.get(squad).and_then(Journal::project_sessions);
        project_sessions::on(said.as_deref())
    }

    /// The squad of session `id` when it is the lead at its desk (its own conversation, a lane of it, or one the
    /// person opened) under the switch.
    fn switched_desk(&self, id: SessionId) -> Option<String> {
        let s = self.sessions.get(&id)?;
        if !s.is_pm() || s.work.is_some() || s.run_of.is_some() {
            return None;
        }
        s.squad.clone().filter(|q| self.project_sessions_on(q))
    }

    /// What the lead's desk conversation `id` is about under the switch: `Some(Some(project))`, `Some(None)` for
    /// Home; `None` when the switch is off or `id` is no lead desk.
    pub(super) fn desk_thread(&self, id: SessionId) -> Option<Option<String>> {
        self.switched_desk(id)?;
        Some(self.sessions.get(&id)?.thread.clone())
    }

    /// The scope of `project`'s conversation in `squad`: every other project's names, work and folders, archived
    /// ones included.
    pub(super) fn project_scope(&mut self, squad: &str, project: &str) -> Scope {
        let tickets = self.tickets(squad);
        let paths = self.projects(squad);
        let mut list = project_sessions::projects_of(&paths, &tickets);
        for gone in self.aside.get(squad).cloned().unwrap_or_default() {
            if !list.iter().any(|p| p.name == gone || p.apps.contains(&gone)) {
                list.push(project_sessions::Project { name: gone, apps: Vec::new(), path: None });
            }
        }
        Scope::new(project, &list, &tickets)
    }

    /// [`Runtime::project_scope`] from what is open already, for a caller that only reads.
    pub(super) fn project_scope_cached(&self, squad: &str, project: &str) -> Option<Scope> {
        let tickets = self.journals.get(squad)?.board().ok()?;
        let mut list = project_sessions::projects_of(&self.projects_cached(squad), &tickets);
        for gone in self.aside.get(squad).cloned().unwrap_or_default() {
            if !list.iter().any(|p| p.name == gone || p.apps.contains(&gone)) {
                list.push(project_sessions::Project { name: gone, apps: Vec::new(), path: None });
            }
        }
        Some(Scope::new(project, &list, &tickets))
    }

    /// The one name a project's conversation goes by: a chat names a project by its app name, news and a piece of
    /// work's start by its folder's — both are the same conversation.
    pub(super) fn thread_key(&mut self, squad: &str, key: &str) -> String {
        let tickets = self.tickets(squad);
        let paths = self.projects(squad);
        project_sessions::projects_of(&paths, &tickets)
            .into_iter()
            .find(|p| p.name == key || p.apps.iter().any(|a| a == key))
            .map_or_else(|| key.to_owned(), |p| p.apps.first().cloned().unwrap_or(p.name))
    }

    /// The scope of the lead's desk conversation `id` when it is about one project under the switch.
    pub(super) fn desk_scope(&mut self, id: SessionId) -> Option<Scope> {
        let squad = self.switched_desk(id)?;
        let project = self.sessions.get(&id)?.thread.clone()?;
        Some(self.project_scope(&squad, &project))
    }

    /// The lines of `id`'s transcript its own conversation may be told again (a fresh conversation's hand-off, a
    /// summary, a guess at what the person says next): under the switch, those of the project it is about only.
    pub(super) fn conversation_lines(&self, id: SessionId) -> Vec<Entry> {
        let Some(s) = self.sessions.get(&id) else { return Vec::new() };
        match self.desk_thread(id) {
            Some(thread) => project_sessions::entries_for(s.transcript.entries(), thread.as_deref()),
            None => s.transcript.entries().to_vec(),
        }
    }

    /// Before a turn of the lead at its desk (its own conversation, or a lane that carries it while the lead is on a
    /// ticket): under the switch, the conversation of the project the turn is about becomes the current one. The
    /// first time, the one conversation it had for every project is retired: each project's conversation then starts
    /// fresh, opened with its own earlier lines ([`Runtime::thread_seed`]). The conversations not current wait in the
    /// lead's own `threads`.
    pub(super) fn enter_desk_thread(&mut self, id: SessionId) {
        let Some(s) = self.sessions.get(&id) else { return };
        if !s.is_pm() || s.kept || s.run_of.is_some() || s.work.is_some() || s.is_working() {
            return;
        }
        let owner = s.lane.as_ref().map_or(id, |(main, _)| *main);
        let Some(squad) = s.squad.clone() else { return };
        let on = self.project_sessions_on(&squad);
        let split = self.journals.get(&squad).is_some_and(|j| j.project_sessions_split(owner));
        if !on {
            // Off again: the next time it is on, whatever was said meanwhile in one conversation is retired again.
            if split && let Some(journal) = self.journal(&squad) {
                let _ = journal.set_project_sessions_split(owner, false);
            }
            return;
        }
        let target = self.sessions.get(&id).and_then(|s| scope::current(s.transcript.entries())).flatten();
        let target = target.map(|t| self.thread_key(&squad, &t));
        if !split {
            // The one conversation it had for every project goes: no project's conversation may resume it.
            for at in [id, owner] {
                if let Some(s) = self.sessions.get_mut(&at) {
                    if at == id {
                        s.claude_session = None;
                        s.history.clear();
                        s.desk_context = None;
                        s.context = None;
                        s.told.forget();
                        s.thread = target.clone();
                    }
                    s.threads.clear();
                }
            }
            crate::daemon_log!("equipe: {squad}: the lead now keeps one conversation per project; its shared conversation is retired");
            if let Some(journal) = journal_for(&mut self.journals, &self.config.home, &squad) {
                let _ = journal.set_project_sessions_split(owner, true);
                if owner == id {
                    let _ = journal.clear_engine_session(id);
                }
            }
            self.persist_threads(owner);
            return;
        }
        let Some(s) = self.sessions.get_mut(&id) else { return };
        if s.thread == target {
            return;
        }
        let out = DeskThread {
            claude_session: s.claude_session.take(),
            history: std::mem::take(&mut s.history),
            desk_context: s.desk_context.take(),
            told: std::mem::take(&mut s.told),
        };
        let left = std::mem::replace(&mut s.thread, target.clone());
        let back = {
            let Some(o) = self.sessions.get_mut(&owner) else { return };
            if out.claude_session.is_some() || !out.history.is_empty() {
                o.threads.insert(left, out);
            }
            o.threads.remove(&target).unwrap_or_default()
        };
        let Some(s) = self.sessions.get_mut(&id) else { return };
        s.claude_session = back.claude_session;
        s.history = back.history;
        s.desk_context = back.desk_context;
        s.context = back.desk_context;
        s.told = back.told;
        let engine_session = s.claude_session.clone();
        if owner == id
            && let Some(journal) = journal_for(&mut self.journals, &self.config.home, &squad)
        {
            let _ = match &engine_session {
                Some(handle) => journal.set_engine_session(id, handle),
                None => journal.clear_engine_session(id),
            };
        }
        self.persist_threads(owner);
    }

    /// What a fresh conversation of the lead's desk opens with under the switch: its own project's (or Home's)
    /// earlier lines, latest last — never another project's. `None` when it resumes one, or nothing was said there.
    pub(super) fn thread_seed(&self, id: SessionId) -> Option<String> {
        let thread = self.desk_thread(id)?;
        let s = self.sessions.get(&id)?;
        if s.claude_session.is_some() || !s.history.is_empty() {
            return None;
        }
        let entries = s.transcript.entries();
        // The message this turn answers is in the transcript already: it follows the seed, not in it twice.
        let upto = match entries.last() {
            Some(Entry::User { .. }) => entries.len() - 1,
            _ => entries.len(),
        };
        project_sessions::seed(&entries[..upto], thread.as_deref())
    }

    /// Held notes for the lead's turn about `about` under the switch: those of this conversation now, every other
    /// project's kept for its own turn — and of those read now, none that says anything of another project.
    pub(super) fn held_for_thread(&mut self, id: SessionId, about: Option<&str>) -> Option<Vec<String>> {
        let squad = self.switched_desk(id)?;
        let tickets = self.tickets(&squad);
        let project_of = |t: TicketId| tickets.iter().find(|x| x.id == t).and_then(project_sessions::ticket_project);
        let lines = std::mem::take(&mut self.sessions.get_mut(&id)?.briefing);
        let (now, later): (Vec<String>, Vec<String>) = match about {
            Some(p) => turn_context::briefing_for(lines, Some(p), project_of),
            // Home reads what names no project or several; a line about one project waits for that project's turn.
            None => lines.into_iter().partition(|l| turn_context::projects_named(l, project_of).len() != 1),
        };
        if let Some(s) = self.sessions.get_mut(&id) {
            s.briefing = later;
        }
        let now = match about {
            Some(p) => self.project_scope(&squad, p).keep_lines(now),
            None => now,
        };
        Some(now)
    }

    /// A call from the lead's conversation about one project, under the switch: the project's scope, or why the call
    /// is refused — it names another project's work or another project. A code ticket made with no project is made in
    /// this one. The project equipe's board server pinned the call to (`equipe mcp --project`) is taken off first.
    pub(super) fn scope_call(&mut self, call: &mut ToolCall) -> Result<Option<Scope>, String> {
        let pinned = call.arguments.as_object_mut().and_then(|a| a.remove(project_sessions::PINNED_ARG)).and_then(|v| v.as_str().map(str::to_owned));
        if call.name == permissions::APPROVE_TOOL {
            return Ok(None);
        }
        let Some(id) = self.caller_id(call) else { return Ok(None) };
        let Some(squad) = self.switched_desk(id) else { return Ok(None) };
        let project = match pinned {
            Some(p) => Some(p),
            None => self.sessions.get(&id).and_then(|s| s.thread.clone()),
        };
        let Some(project) = project else { return Ok(None) };
        let scope = self.project_scope(&squad, &project);
        let args = &call.arguments;
        let mut named: Vec<TicketId> = Vec::new();
        let id_is_ticket = call.name != crate::helpers::HELPER_RESULT && call.name != board::WITHDRAW_DECISION;
        for key in ["ticket", "tickets", "depends_on", "fixes", "parent", "ticket_id"].into_iter().chain(id_is_ticket.then_some("id")) {
            named.extend(board::arg_ids(args, key).unwrap_or_default());
        }
        if let Some(items) = args.get("items").and_then(Value::as_array) {
            named.extend(items.iter().filter_map(|i| board::arg_id(i, "id")));
        }
        if let Some(t) = named.into_iter().find(|t| scope.is_foreign(*t)) {
            return Err(format!(
                "T-{t} is not this project's: this conversation sees and changes {project} only. If the person wants something done there, \
use `{}` with that project's name and a short note, and say in one line where it went.",
                project_sessions::HAND_OVER
            ));
        }
        // A hand-over names the other project: that is what it is for.
        for key in ["project", "app"].into_iter().filter(|_| call.name != project_sessions::HAND_OVER) {
            if let Some(name) = board::arg_str(args, key).filter(|n| scope.names_another(n) || scope.in_another(n)) {
                return Err(format!(
                    "{name} is another project: this conversation works on {project} only. Use `{}` to hand that part over, and say in one line where it went.",
                    project_sessions::HAND_OVER
                ));
            }
        }
        if call.name == board::CREATE_TICKET
            && board::arg_str(&call.arguments, "project").is_none_or(|p| p.trim().is_empty())
            && let Some(path) = &scope.path
            && let Some(args) = call.arguments.as_object_mut()
        {
            args.insert("project".into(), Value::String(board::project_name(path)));
        }
        Ok(Some(scope))
    }

    /// `hand_over`: another project's part of what the person asked, left as a note for that project's conversation
    /// (read in its next turn), and one line in this chat saying where it went. Never done here.
    pub(super) fn hand_over_to_project(&mut self, call: &ToolCall, scope: Option<&Scope>) -> Result<String, String> {
        let squad = call.squad.clone();
        let to = board::arg_str(&call.arguments, "project").map(str::trim).filter(|p| !p.is_empty()).ok_or("Which project? Give its name.")?.to_owned();
        let note = board::arg_str(&call.arguments, "note").map(str::trim).filter(|n| !n.is_empty()).ok_or("What should that project do? Give a short note.")?.to_owned();
        let paths = self.projects(&squad);
        let tickets = self.tickets(&squad);
        let list = project_sessions::projects_of(&paths, &tickets);
        let Some(target) = list.iter().find(|p| p.name.eq_ignore_ascii_case(&to) || p.apps.iter().any(|a| a.eq_ignore_ascii_case(&to))) else {
            return Err(format!("No project called {to}."));
        };
        let key = target.apps.first().cloned().unwrap_or_else(|| target.name.clone());
        if scope.is_some_and(|s| s.project == key || s.project == target.name) {
            return Err("That is this project: do it here.".into());
        }
        // The note as that project's conversation may read it: nothing of any project but its own.
        let theirs = self.project_scope(&squad, &key);
        let note = theirs.scrub(&note);
        let Some(pm) = self.pm_of(&squad) else { return Err("This team has no lead.".into()) };
        if let Some(s) = self.sessions.get_mut(&pm) {
            s.briefing.push(project_sessions::hand_over_line(&key, &note));
        }
        self.save_waiting(pm);
        if let Some(id) = self.caller_id(call) {
            let text = say!(self, "notice.handed_over", project = target.name.clone());
            self.publish(Event::Notice { undo: None, session: id, text });
        }
        Ok(format!(
            "Handed over: {}'s conversation reads your note the next time its chat is used. Say one short line here that the other part is in {}; do not do it here.",
            target.name, target.name
        ))
    }
}
