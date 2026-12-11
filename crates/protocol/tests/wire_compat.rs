//! The wire between the daemon and its screens, held to what older peers
//! send and read.
//!
//! Screens (desktop, phone, terminal) and daemons ship on their own clocks,
//! so either side may be older. Two promises keep them talking, and this file
//! pins both at the level of whole messages:
//!
//! - **Backward:** what an older peer sends, without the fields added since,
//!   still parses. Each payload here is minimal: only what an early daemon or
//!   screen wrote.
//! - **Forward:** what this build sends still carries the tags and fields an
//!   older peer relies on, with the same JSON types. Adding fields is free;
//!   renaming, dropping or retyping one of these is a wire break
//!   (`rpc::PROTOCOL`) and fails here first.

use equipe_protocol::rpc::{
    features, Hello, HelloParams, JournalAudit, JournalAuditAsk, JournalLandedAudit, JournalStopAudit, JournalTurn, JournalTurns,
    JournalTurnsAsk,
};
use equipe_protocol::{
    Access, Command, Decision, Engine, Entry, Event, Mode, SessionInfo, SessionState, Snapshot, Ticket, TicketKind,
    TicketStatus, TurnOutcome,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

fn parse<T: DeserializeOwned>(value: Value) -> T {
    let text = value.to_string();
    serde_json::from_value(value).unwrap_or_else(|e| panic!("an older peer's message no longer parses: {e}\n{text}"))
}

fn wire<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serializes")
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `value` has each named field, of one of the JSON types given.
fn holds(value: &Value, contract: &[(&str, &[&str])]) {
    let object = value.as_object().unwrap_or_else(|| panic!("not an object: {value}"));
    for (field, types) in contract {
        let found = object.get(*field).unwrap_or_else(|| panic!("`{field}` is gone from the wire: {value}"));
        assert!(types.contains(&json_type(found)), "`{field}` is now {}, not {types:?}: {value}", json_type(found));
    }
}

/// A ticket as an early daemon wrote it: none of the fields added since.
fn an_early_ticket() -> Value {
    json!({
        "id": 7,
        "title": "Sign-in page",
        "body": "Email and password; done when it signs in.",
        "status": "in_progress",
        "owner": "frontend",
        "assignee": "frontend",
        "project": "/repo/web",
        "depends_on": [3],
        "branch": "equipe/frontend-t7",
        "created_by": "you",
        "note": null
    })
}

/// A member's session as an early daemon wrote it.
fn an_early_session() -> Value {
    json!({
        "session": 11,
        "project": "/repo/web",
        "engine": "claude",
        "model": "opus",
        "access": "edit_files",
        "workspace": { "branch": "equipe/frontend-t7", "base": "abc123", "path": "/h/worktrees/web/t7" },
        "state": "working",
        "title": "Sign-in page",
        "tokens": 1200,
        "recent": [{ "kind": "user", "text": "Build the sign-in page" }, { "kind": "reply", "text": "On it." }]
    })
}

#[test]
fn an_older_daemons_hello_and_snapshot_still_read() {
    let hello: Hello = parse(json!({
        "version": "0.1.0",
        "snapshot": {
            "squad": "acme",
            "sessions": [an_early_session()],
            "tickets": [an_early_ticket()],
            "approvals": [{
                "id": 1, "session": 11, "member": "frontend", "ticket": 7,
                "tool": "Bash", "action": "npm install", "reason": null
            }]
        }
    }));
    let snapshot = hello.snapshot;
    assert_eq!(snapshot.squad, "acme");
    let session = &snapshot.sessions[0];
    assert_eq!((session.session, session.engine, session.access, session.state), (11, Engine::Claude, Access::EditFiles, SessionState::Working));
    assert_eq!(session.member, None, "an early session has no member");
    assert!(session.recent_at.is_empty() && session.subagents.is_empty() && session.run.is_none());
    let ticket = &snapshot.tickets[0];
    assert_eq!((ticket.id, ticket.status, ticket.kind), (7, TicketStatus::InProgress, TicketKind::default()));
    assert!(ticket.execution.is_none() && ticket.asks.is_empty() && ticket.updated_at.is_none() && !ticket.landing);
    assert_eq!(snapshot.approvals[0].ask, None, "no autonomy policy before there was one");
    // What the newer fields read as when an older daemon leaves them out.
    assert_eq!(snapshot.mode, Mode::default());
    assert!(snapshot.words.is_none(), "None, not empty: a screen sends `submit`, not `say`");
    assert!(snapshot.autonomy.is_none() && snapshot.next_wake_at.is_none() && !snapshot.pm_accepts);
}

#[test]
fn an_older_daemons_hello_has_no_features() {
    let hello: Hello = parse(json!({
        "version": "0.103.0",
        "snapshot": { "squad": "acme", "sessions": [], "tickets": [], "approvals": [] }
    }));
    assert_eq!(hello.features, Vec::<String>::new(), "a daemon from before `features` lists none");
}

#[test]
fn a_hello_without_features_leaves_the_field_off_the_wire() {
    let sent = wire(&Hello { version: "0.103.0".into(), snapshot: Snapshot::default(), features: Vec::new() });
    assert!(sent.get("features").is_none(), "an empty list is left off, as an older daemon sent it: {sent}");
}

#[test]
fn a_hellos_features_go_over_the_wire_by_name_and_come_back() {
    let hello = Hello { version: "0.104.0".into(), snapshot: Snapshot::default(), features: features::all() };
    let sent = wire(&hello);
    assert_eq!(sent["features"], json!(["journal_rpc", "role_instructions", "deploy_qa_evidence", "read_while_asked", "set_aside"]));
    assert_eq!(parse::<Hello>(sent), hello);
    // A name this build doesn't know still reads: a newer daemon may list more.
    let newer: Hello = parse(json!({
        "version": "9.0.0",
        "snapshot": { "squad": "acme", "sessions": [], "tickets": [], "approvals": [] },
        "features": ["journal_rpc", "from_the_future"]
    }));
    assert_eq!(newer.features, ["journal_rpc", "from_the_future"]);
}

#[test]
fn an_older_daemons_conversation_lines_still_read() {
    let lines: Vec<Entry> = parse(json!([
        { "kind": "user", "text": "hi" },
        { "kind": "reply", "text": "hello" },
        { "kind": "system", "text": "a member handed in" },
        { "kind": "tool", "tool": "Bash", "target": "npm test" },
        { "kind": "note", "text": "Moved to its branch" },
        { "kind": "error", "message": "It stopped", "next": null },
        { "kind": "member_note", "from": { "role": "qa", "name": "qa" }, "text": "Done", "at": 1, "session": 12 },
        { "kind": "landed", "branch": "equipe/frontend-t7", "stat": "3 files" },
        { "kind": "plan", "steps": [] },
        { "kind": "thread", "project": null }
    ]));
    assert_eq!(lines.len(), 10);
    assert!(matches!(&lines[3], Entry::Tool { outcome: None, label: None, background: false, .. }));
    assert!(matches!(&lines[4], Entry::Note { undo: None, .. }));
    assert!(matches!(&lines[6], Entry::MemberNote { choices, ticket: None, .. } if choices.is_empty()));
}

#[test]
fn an_older_daemons_events_still_read() {
    let events: Vec<Event> = parse(json!([
        { "type": "session_started", "session": 11, "project": "/repo/web", "engine": "codex", "model": null, "workspace": null },
        { "type": "ticket_changed", "squad": "acme", "ticket": an_early_ticket() },
        { "type": "text_delta", "session": 11, "text": "On" },
        { "type": "tool_use", "session": 11, "tool": "Bash", "target": "npm test" },
        { "type": "tool_result", "session": 11, "tool": "Bash", "target": null, "outcome": { "ok": true } },
        { "type": "turn_ended", "session": 11, "outcome": "completed", "usage": null },
        { "type": "notice", "session": 11, "text": "Paused" },
        { "type": "error", "session": null, "message": "No such squad", "next": null },
        { "type": "approval_requested", "squad": "acme", "approval": {
            "id": 1, "session": 11, "member": "frontend", "ticket": null, "tool": "Bash", "action": "git push", "reason": null
        } },
        { "type": "approval_resolved", "squad": "acme", "approval": 1, "decision": "deny" },
        { "type": "plan_usage", "usage": { "five_hour": { "used_percent": 40, "resets_at": 1760000000 }, "seven_day": null } },
        { "type": "session_closed", "session": 11 }
    ]));
    assert!(matches!(&events[0], Event::SessionStarted { member: None, squad: None, engine: Engine::Codex, .. }));
    assert!(matches!(&events[3], Event::ToolUse { label: None, background: false, .. }));
    assert!(matches!(&events[5], Event::TurnEnded { outcome: TurnOutcome::Completed, usage: None, .. }));
    assert!(matches!(&events[6], Event::Notice { undo: None, .. }));
    assert!(matches!(&events[9], Event::ApprovalResolved { decision: Decision::Deny, .. }));
    assert!(matches!(&events[10], Event::PlanUsage { engine: Engine::Claude, .. }), "an older daemon's plan is Claude's");
}

#[test]
fn an_older_screens_commands_still_read() {
    let hello: HelloParams = parse(json!({ "version": "0.1.0", "squad": "acme" }));
    assert_eq!(hello.lang, None);
    let commands: Vec<Command> = parse(json!([
        { "type": "start", "session": 1, "spec": { "engine": null, "model": null, "access": "read_only", "cwd": "/r" } },
        { "type": "submit", "session": 1, "text": "hi" },
        { "type": "decide", "squad": "acme", "approval": 1, "decision": "always" },
        { "type": "accept", "squad": "acme", "ticket": 7 },
        { "type": "merge", "squad": "acme", "ticket": 7, "push": false },
        { "type": "requeue", "squad": "acme", "ticket": 7, "operation": "op" },
        { "type": "create_ticket", "squad": "acme", "draft": { "title": "Fix the footer" } },
        { "type": "move_engine", "squad": "acme", "engine": "codex" },
        { "type": "delete_squad", "squad": "acme" },
        { "type": "desktop_check" },
        { "type": "on_phone", "command": { "type": "accept", "squad": "acme", "ticket": 7 } }
    ]));
    assert!(matches!(&commands[1], Command::Submit { about: None, .. }));
    assert!(matches!(&commands[2], Command::Decide { words: None, said: None, decision: Decision::Always, .. }));
    assert!(matches!(&commands[5], Command::Requeue { how, .. } if *how == Default::default()));
    assert!(matches!(&commands[7], Command::MoveEngine { members, model: None, effort: None, now: false, .. } if members.is_empty()));
    assert!(matches!(&commands[8], Command::DeleteSquad { purge: false, .. }));
    assert!(matches!(&commands[9], Command::DesktopCheck { guide: false }));
}

#[test]
fn a_snapshot_keeps_the_fields_older_screens_read() {
    let snapshot: Snapshot = parse(json!({
        "squad": "acme", "sessions": [an_early_session()], "tickets": [an_early_ticket()], "approvals": []
    }));
    let sent = wire(&Hello { version: "0.103.0".into(), snapshot, features: Vec::new() });
    holds(&sent, &[("version", &["string"]), ("snapshot", &["object"])]);
    let snapshot = &sent["snapshot"];
    holds(
        snapshot,
        &[
            ("squad", &["string"]),
            ("projects", &["array"]),
            ("sessions", &["array"]),
            ("tickets", &["array"]),
            ("mode", &["string"]),
            ("approvals", &["array"]),
            ("scale", &["number", "null"]),
            ("suggestions_off", &["bool"]),
            ("plan", &["object", "null"]),
            ("plans", &["array"]),
            ("pm_accepts", &["bool"]),
            ("desktop", &["object"]),
        ],
    );
    // A snapshot with nothing new to say says nothing an older screen doesn't know.
    for newer in ["words", "autonomy", "next_wake_at", "allowed", "browsers_shown", "engine_switching"] {
        assert!(snapshot.get(newer).is_none(), "`{newer}` is written when unset: {snapshot}");
    }
}

#[test]
fn a_session_keeps_the_fields_older_screens_read() {
    let session: SessionInfo = parse(an_early_session());
    let sent = wire(&session);
    holds(
        &sent,
        &[
            ("session", &["number"]),
            ("project", &["string"]),
            ("member", &["object", "null"]),
            ("engine", &["string"]),
            ("model", &["string", "null"]),
            ("access", &["string"]),
            ("workspace", &["object", "null"]),
            ("state", &["string"]),
            ("title", &["string", "null"]),
            ("tokens", &["number"]),
            ("recent", &["array"]),
            ("queued", &["array"]),
            ("steering", &["array"]),
        ],
    );
    holds(&sent["workspace"], &[("branch", &["string"]), ("base", &["string"]), ("path", &["string"])]);
    assert_eq!((sent["engine"].as_str(), sent["access"].as_str(), sent["state"].as_str()), (Some("claude"), Some("edit_files"), Some("working")));
    assert_eq!(sent["recent"][0], json!({ "kind": "user", "text": "Build the sign-in page" }));
}

#[test]
fn a_ticket_keeps_the_fields_older_screens_read() {
    let ticket: Ticket = parse(an_early_ticket());
    let sent = wire(&ticket);
    holds(
        &sent,
        &[
            ("id", &["number"]),
            ("title", &["string"]),
            ("body", &["string"]),
            ("status", &["string"]),
            ("kind", &["string"]),
            ("owner", &["string", "null"]),
            ("assignee", &["string", "null"]),
            ("project", &["string", "null"]),
            ("depends_on", &["array"]),
            ("branch", &["string", "null"]),
            ("worktree", &["string", "null"]),
            ("merged", &["bool", "null"]),
            ("created_by", &["string"]),
            ("note", &["string", "null"]),
        ],
    );
    assert_eq!(sent["status"], "in_progress");
    for newer in ["label", "execution", "off_main", "landing", "asks", "remaining", "images", "priority", "rank", "updated_at", "summary"] {
        assert!(sent.get(newer).is_none(), "`{newer}` is written when unset: {sent}");
    }
}

#[test]
fn ticket_statuses_and_the_words_screens_switch_on_keep_their_spelling() {
    let statuses = [
        (TicketStatus::Proposed, "proposed"),
        (TicketStatus::Idea, "idea"),
        (TicketStatus::Todo, "todo"),
        (TicketStatus::InProgress, "in_progress"),
        (TicketStatus::Waiting, "waiting"),
        (TicketStatus::Review, "review"),
        (TicketStatus::Done, "done"),
        (TicketStatus::Cancelled, "cancelled"),
    ];
    for (status, spelled) in statuses {
        assert_eq!(wire(&status), json!(spelled));
        assert_eq!(parse::<TicketStatus>(json!(spelled)), status);
    }
    assert_eq!(wire(&[Engine::Claude, Engine::Codex]), json!(["claude", "codex"]));
    assert_eq!(wire(&[Access::ReadOnly, Access::EditFiles]), json!(["read_only", "edit_files"]));
    assert_eq!(wire(&[Decision::Allow, Decision::Always, Decision::Deny]), json!(["allow", "always", "deny"]));
    assert_eq!(
        wire(&[TurnOutcome::Completed, TurnOutcome::Incomplete, TurnOutcome::Interrupted, TurnOutcome::Failed]),
        json!(["completed", "incomplete", "interrupted", "failed"])
    );
    assert_eq!(wire(&[SessionState::Ready, SessionState::Working]), json!(["ready", "working"]));
}

#[test]
fn messages_keep_their_tags_and_fields() {
    // Commands are tagged by `type`, as every screen sends them.
    let commands = [
        (Command::Submit { session: 1, text: "hi".into(), about: None }, json!({ "type": "submit", "session": 1, "text": "hi" })),
        (Command::Accept { squad: "acme".into(), ticket: 7 }, json!({ "type": "accept", "squad": "acme", "ticket": 7 })),
        (Command::Merge { squad: "acme".into(), ticket: 7, push: true }, json!({ "type": "merge", "squad": "acme", "ticket": 7, "push": true })),
        (
            Command::Decide { squad: "acme".into(), approval: 1, decision: Decision::Allow, words: None, said: None },
            json!({ "type": "decide", "squad": "acme", "approval": 1, "decision": "allow" }),
        ),
        (Command::Interrupt { session: 1 }, json!({ "type": "interrupt", "session": 1 })),
        (
            Command::OnPhone { command: Box::new(Command::Interrupt { session: 1 }) },
            json!({ "type": "on_phone", "command": { "type": "interrupt", "session": 1 } }),
        ),
    ];
    for (command, expected) in commands {
        assert_eq!(wire(&command), expected);
    }
    // Events are tagged by `type` too.
    let events = [
        (Event::TextDelta { session: 1, text: "On".into() }, json!({ "type": "text_delta", "session": 1, "text": "On" })),
        (
            Event::TurnEnded { session: 1, outcome: TurnOutcome::Interrupted, usage: None },
            json!({ "type": "turn_ended", "session": 1, "outcome": "interrupted", "usage": null }),
        ),
        (
            Event::ToolUse { session: 1, tool: "Bash".into(), target: Some("ls".into()), label: None, background: false },
            json!({ "type": "tool_use", "session": 1, "tool": "Bash", "target": "ls" }),
        ),
        (
            Event::Error { session: None, message: "No such squad".into(), next: None },
            json!({ "type": "error", "session": null, "message": "No such squad", "next": null }),
        ),
        (
            Event::ApprovalResolved { squad: "acme".into(), approval: 1, decision: Decision::Deny },
            json!({ "type": "approval_resolved", "squad": "acme", "approval": 1, "decision": "deny" }),
        ),
        (Event::SessionClosed { session: 1 }, json!({ "type": "session_closed", "session": 1 })),
    ];
    for (event, expected) in events {
        assert_eq!(wire(&event), expected);
    }
    // A ticket's change carries the whole ticket, with its contract.
    let changed = wire(&Event::TicketChanged { squad: "acme".into(), ticket: parse(an_early_ticket()) });
    holds(&changed, &[("type", &["string"]), ("squad", &["string"]), ("ticket", &["object"])]);
    assert_eq!(changed["type"], "ticket_changed");
    holds(&changed["ticket"], &[("id", &["number"]), ("status", &["string"]), ("title", &["string"])]);
    // Conversation lines are tagged by `kind`.
    let lines = [
        (Entry::User { text: "hi".into(), kept: Vec::new() }, json!({ "kind": "user", "text": "hi" })),
        (Entry::Reply { text: "hello".into() }, json!({ "kind": "reply", "text": "hello" })),
        (Entry::Note { text: "n".into(), undo: None }, json!({ "kind": "note", "text": "n" })),
        (Entry::Error { message: "m".into(), next: None }, json!({ "kind": "error", "message": "m", "next": null })),
        (Entry::Thread { project: Some("web".into()) }, json!({ "kind": "thread", "project": "web" })),
    ];
    for (line, expected) in lines {
        assert_eq!(wire(&line), expected);
    }
}

#[test]
fn journal_reads_take_a_bare_squad_and_answers_without_the_optional_fields() {
    // Backward: a client that names only the squad reads from the start, with the default page.
    let turns: JournalTurnsAsk = parse(json!({ "squad": "acme" }));
    assert_eq!((turns.after_rowid, turns.limit, turns.ended_before), (0, 500, None));
    let audit: JournalAuditAsk = parse(json!({ "squad": "acme" }));
    assert_eq!((audit.after_stop_id, audit.after_event_at, audit.since_min_at, audit.limit), (0, 0, None, 200));
    // An answer without the optional fields (no cursor lookup, no ticket, no words) still reads.
    let answer: JournalTurns = parse(json!({
        "max_rowid": 3,
        "rows": [{ "rowid": 3, "engine": "", "model": "", "began": 1, "ended": 2,
                   "input": 0, "output": 0, "cache_write": 0, "cache_write_long": 0, "cache_read": 0 }]
    }));
    assert_eq!((answer.rows[0].ticket, answer.max_rowid_before), (None, None));
    let audited: JournalAudit = parse(json!({
        "stops": [{ "id": 1, "by": "designer", "since": 5, "words": "stop" }],
        "landed": [{ "ticket": 2, "at": 6, "by": "engineer", "title": "Checkout" }]
    }));
    assert_eq!((audited.stops[0].request, audited.stops[0].cancelled.len(), audited.stops[0].user_message.as_deref()), (None, 0, None));
    assert_eq!(parse::<JournalAudit>(json!({})), JournalAudit::default(), "fields added later default");
}

#[test]
fn journal_reads_keep_their_fields_and_types() {
    let ask = wire(&JournalTurnsAsk { squad: "acme".into(), after_rowid: 9, limit: 100, ended_before: None });
    assert_eq!(ask, json!({ "squad": "acme", "after_rowid": 9, "limit": 100 }));
    let lookup = wire(&JournalTurnsAsk { squad: "acme".into(), after_rowid: 0, limit: 500, ended_before: Some(1_700_000_000) });
    assert_eq!(lookup["ended_before"], 1_700_000_000u64);
    let turn = JournalTurn {
        rowid: 4,
        engine: "claude".into(),
        model: "opus".into(),
        ticket: Some(7),
        began: 10,
        ended: 20,
        input: 1,
        output: 2,
        cache_write: 3,
        cache_write_long: 4,
        cache_read: 5,
    };
    let answer = wire(&JournalTurns { max_rowid: 4, rows: vec![turn.clone()], max_rowid_before: None });
    holds(&answer, &[("max_rowid", &["number"]), ("rows", &["array"])]);
    assert!(answer.get("max_rowid_before").is_none(), "only with a cursor lookup: {answer}");
    assert_eq!(
        answer["rows"][0],
        json!({ "rowid": 4, "engine": "claude", "model": "opus", "ticket": 7, "began": 10, "ended": 20,
                "input": 1, "output": 2, "cache_write": 3, "cache_write_long": 4, "cache_read": 5 })
    );
    assert!(wire(&JournalTurn { ticket: None, ..turn }).get("ticket").is_none(), "a desk turn names no ticket");
    assert_eq!(wire(&JournalTurns { max_rowid: 4, rows: Vec::new(), max_rowid_before: Some(2) })["max_rowid_before"], 2);

    let ask = wire(&JournalAuditAsk { squad: "acme".into(), after_stop_id: 3, after_event_at: 50, since_min_at: Some(40), limit: 20 });
    assert_eq!(ask, json!({ "squad": "acme", "after_stop_id": 3, "after_event_at": 50, "since_min_at": 40, "limit": 20 }));
    let audit = wire(&JournalAudit {
        stops: vec![JournalStopAudit {
            id: 4,
            by: "designer".into(),
            since: 100,
            words: "stop the gallery".into(),
            request: Some(7),
            cancelled: vec![40, 41],
            titles: vec!["Polish the gallery".into(), String::new()],
            user_message: Some("stop it".into()),
        }],
        landed: vec![JournalLandedAudit { ticket: 2, at: 120, by: "engineer".into(), title: "Checkout".into() }],
    });
    assert_eq!(
        audit,
        json!({
            "stops": [{ "id": 4, "by": "designer", "since": 100, "words": "stop the gallery", "request": 7,
                        "cancelled": [40, 41], "titles": ["Polish the gallery", ""], "user_message": "stop it" }],
            "landed": [{ "ticket": 2, "at": 120, "by": "engineer", "title": "Checkout" }]
        })
    );
    let bare = wire(&JournalStopAudit { id: 1, by: "pm".into(), since: 1, words: "w".into(), ..JournalStopAudit::default() });
    assert_eq!(bare, json!({ "id": 1, "by": "pm", "since": 1, "words": "w", "cancelled": [], "titles": [] }));
}
