//! Every [`Command`] the wire knows, pinned as the person's or as shared.
//!
//! `person_only` is an exhaustive match, so a new command can't compile
//! without being placed. That alone doesn't stop a command from being moved
//! between the arms. This test is the second key: each command is written
//! here as the JSON a process would send the daemon's socket, in one of two
//! lists, and the test fails when
//!
//! - a command the wire knows is in neither list (or in both), read from
//!   serde's own list of the enum's tags, so a new command must be placed
//!   here too, on purpose;
//! - a command's classification differs from its list, so moving an
//!   approval, an acceptance, a merge, a setting, a secret or an account
//!   command to the shared side shows up in this file's diff.

use std::collections::BTreeSet;

use equipe_core::permissions::person_only;
use equipe_core::protocol::Command;
use serde_json::{json, Value};

/// What only the person may send: a member's own process is refused these.
fn the_persons() -> Vec<Value> {
    vec![
        // Accepting, merging, keeping or sending back work, and its proposals.
        json!({ "type": "accept", "squad": "a", "ticket": 1 }),
        json!({ "type": "merge", "squad": "a", "ticket": 1, "push": true }),
        json!({ "type": "keep_on_branch", "squad": "a", "ticket": 1 }),
        json!({ "type": "reopen", "squad": "a", "ticket": 1, "note": "n" }),
        json!({ "type": "resume", "squad": "a", "ticket": 1, "note": "n" }),
        json!({ "type": "requeue", "squad": "a", "ticket": 1, "operation": "x" }),
        json!({ "type": "cancel", "squad": "a", "ticket": 1 }),
        json!({ "type": "propose_accept", "squad": "a", "session": 1, "verdict": "accept", "tickets": [1] }),
        json!({ "type": "confirm_accept", "squad": "a", "id": 1, "tickets": [] }),
        json!({ "type": "decline_accept", "squad": "a", "id": 1 }),
        // Deciding in words.
        json!({ "type": "say", "squad": "a", "session": 1, "text": "yes" }),
        json!({ "type": "set_words_all", "squad": "a", "on": true }),
        json!({ "type": "undo_words", "squad": "a", "id": 1 }),
        json!({ "type": "clear_words_log", "squad": "a" }),
        // The squad's folder.
        json!({ "type": "undo_home_change", "squad": "a", "session": 1, "change": "c" }),
        json!({ "type": "keep_doc_copy", "squad": "a", "session": 1, "keep": "/h/docs/a.md" }),
        // What the phone sent, judged by what it wraps.
        json!({ "type": "on_phone", "command": { "type": "accept", "squad": "a", "ticket": 1 } }),
        // Approvals, answers and proposals.
        json!({ "type": "decide", "squad": "a", "approval": 1, "decision": "allow" }),
        json!({ "type": "answer_questions", "squad": "a", "id": 1, "answers": [] }),
        json!({ "type": "dismiss_questions", "squad": "a", "id": 1 }),
        json!({ "type": "approve_team_change", "squad": "a", "id": 1 }),
        json!({ "type": "decline_team_change", "squad": "a", "id": 1 }),
        json!({ "type": "approve_routine", "squad": "a", "id": 1 }),
        json!({ "type": "decline_routine", "squad": "a", "id": 1 }),
        json!({ "type": "apply_engine_proposal", "squad": "a", "id": 1 }),
        json!({ "type": "dismiss_engine_proposal", "squad": "a", "id": 1 }),
        json!({ "type": "undo_engine_proposal", "squad": "a", "id": 1 }),
        json!({ "type": "move_engine", "squad": "a", "engine": "codex" }),
        // The person's board.
        json!({ "type": "create_ticket", "squad": "a", "draft": { "title": "t" } }),
        json!({ "type": "stop_work", "squad": "a" }),
        json!({ "type": "lift_stop", "squad": "a", "stop": 1 }),
        json!({ "type": "undo_stop", "squad": "a", "stop": 1 }),
        json!({ "type": "edit_ticket", "squad": "a", "ticket": 1, "changes": {} }),
        json!({ "type": "edit_tickets", "squad": "a", "tickets": [1], "changes": {} }),
        json!({ "type": "move_ticket", "squad": "a", "ticket": 1 }),
        json!({ "type": "comment_ticket", "squad": "a", "ticket": 1, "text": "t" }),
        json!({ "type": "use_design_variant", "squad": "a", "designer": 1, "page": "Home" }),
        json!({ "type": "restore_design", "squad": "a", "commit": "abc" }),
        // What widens what members may do, or changes how they run.
        json!({ "type": "set_mode", "squad": "a", "member": null, "mode": null }),
        json!({ "type": "set_pm_accepts", "squad": "a", "on": true }),
        json!({ "type": "set_autonomy", "squad": "a", "kind": "money", "level": "just_do" }),
        json!({ "type": "set_autonomy_window", "squad": "a", "minutes": 5 }),
        json!({ "type": "set_autonomy_mode", "squad": "a", "mode": "full" }),
        json!({ "type": "allow_kind", "squad": "a", "approval": 1, "days": 7 }),
        json!({ "type": "revoke_allowance", "squad": "a", "id": 1 }),
        json!({ "type": "reopen_auto_pick", "squad": "a", "set": 1 }),
        json!({ "type": "set_self_land", "squad": "a", "on": true }),
        json!({ "type": "revert_landed", "squad": "a", "ticket": 1 }),
        json!({ "type": "set_engine_switching", "squad": "a", "mode": "auto" }),
        json!({ "type": "set_subagents_at_once", "squad": "a", "at_once": 4 }),
        json!({ "type": "set_parallel", "squad": "a", "parallel": {} }),
        json!({ "type": "set_model_choice", "squad": "a", "choice": "best" }),
        json!({ "type": "set_ticket_tier", "squad": "a", "ticket": 1, "tier": null, "pinned": false }),
        json!({ "type": "set_ticket_model", "squad": "a", "ticket": 1, "model": null }),
        json!({ "type": "set_design_reviewer", "squad": "a", "reviewer": "other" }),
        json!({ "type": "scale", "squad": "a", "extra": 2 }),
        json!({ "type": "set_idle_wake", "squad": "a", "hours": 1 }),
        json!({ "type": "set_notify", "squad": "a", "settings": {} }),
        json!({ "type": "set_resting", "squad": "a", "member": "qa", "resting": true }),
        json!({ "type": "watch_ticket", "squad": "a", "ticket": 1, "watch": true }),
        json!({ "type": "set_model", "session": 1, "model": "m" }),
        json!({ "type": "set_role_model", "squad": "a", "default": { "role": "qa", "engine": "claude" } }),
        json!({ "type": "set_effort", "session": 1, "effort": "high" }),
        json!({ "type": "disallow", "squad": "a", "rule": "Bash(rm:*)" }),
        json!({ "type": "set_signal_on", "squad": "a", "project": "web", "name": "s", "on": true }),
        json!({ "type": "desktop", "open": true }),
        json!({ "type": "desktop_check" }),
        json!({ "type": "desktop_auto", "action": "retry" }),
        json!({ "type": "desktop_locked", "on": true }),
        // Projects, HQ, the squad itself and its routines.
        json!({ "type": "add_project", "squad": "a", "path": "/r" }),
        json!({ "type": "set_aside", "squad": "a", "apps": ["old-site"] }),
        json!({ "type": "remove_project", "squad": "a", "path": "/r" }),
        json!({ "type": "set_hq", "squad": "a", "path": null }),
        json!({ "type": "delete_squad", "squad": "a" }),
        json!({ "type": "save_routine", "squad": "a", "routine": { "id": 0, "title": "t", "prompt": "p", "when": { "every": "daily", "hour": 9, "minute": 0 } } }),
        json!({ "type": "delete_routine", "squad": "a", "id": 1 }),
        json!({ "type": "run_routine", "squad": "a", "id": 1 }),
        // Credentials and accounts.
        json!({ "type": "save_login", "draft": { "site": "s", "username": "u" } }),
        json!({ "type": "delete_login", "id": 1 }),
        json!({ "type": "forget_login_allowance", "id": 1, "who": "qa" }),
        json!({ "type": "allow_login", "id": 1, "who": "qa" }),
        json!({ "type": "set_login_auto", "id": 1, "auto": true }),
        json!({ "type": "set_login_autopilot", "id": 1, "autopilot": {} }),
        json!({ "type": "set_login_totp", "id": 1, "secret": null }),
        json!({ "type": "scan_login_totp", "id": 1 }),
        json!({ "type": "register_login_passkey", "id": 1 }),
        json!({ "type": "forget_login_passkey", "id": 1 }),
        json!({ "type": "save_mailbox", "mailbox": null }),
        json!({ "type": "set_sms_codes", "on": true }),
        json!({ "type": "set_keep_alive", "hours": 1 }),
        json!({ "type": "save_cli_login", "draft": { "kind": "gh_token", "name": "n" } }),
        json!({ "type": "delete_cli_login", "id": 1 }),
        json!({ "type": "set_login_scope", "id": 1, "squads": [] }),
        json!({ "type": "forget_never_offer", "site": "s" }),
        json!({ "type": "dismiss_login_offer", "id": 1, "never": true }),
        json!({ "type": "save_browser_profile", "profile": { "name": "p" } }),
        json!({ "type": "delete_browser_profile", "name": "p" }),
        json!({ "type": "save_secret", "squad": "a", "id": 1, "values": [] }),
        json!({ "type": "dismiss_secret", "squad": "a", "id": 1 }),
        json!({ "type": "submit_cli_sign_in_code", "squad": "a", "id": 1, "code": "c" }),
        json!({ "type": "restart_cli_sign_in", "squad": "a", "id": 1 }),
        json!({ "type": "cancel_cli_sign_in", "squad": "a", "id": 1 }),
        json!({ "type": "fill_verification_code", "squad": "a", "id": 1 }),
        json!({ "type": "type_verification_code", "squad": "a", "id": 1 }),
        json!({ "type": "connect_gmail" }),
        json!({ "type": "disconnect_gmail" }),
        json!({ "type": "request_service_key", "squad": "a", "service": "s" }),
        json!({ "type": "add_mcp_server", "squad": "a", "server": { "name": "n" } }),
        json!({ "type": "remove_mcp_server", "squad": "a", "name": "n" }),
        json!({ "type": "set_mcp_server_enabled", "squad": "a", "name": "n", "on": true }),
        json!({ "type": "sign_in_mcp_server", "squad": "a", "name": "n" }),
        json!({ "type": "check_mcp_servers", "squad": "a" }),
        json!({ "type": "squad_secrets" }),
        json!({ "type": "set_squad_secret_projects", "squad": "a", "name": "k", "projects": [], "any_project": true }),
        json!({ "type": "delete_squad_secret", "squad": "a", "name": "k" }),
        json!({ "type": "reveal_squad_secret", "squad": "a", "name": "k", "ask": 1 }),
        json!({ "type": "set_nebius_key" }),
        json!({ "type": "add_provider", "preset": "p" }),
        json!({ "type": "remove_provider", "id": "p" }),
        json!({ "type": "sign_in", "engine": "codex" }),
        json!({ "type": "sign_in_cancel", "engine": "codex" }),
        json!({ "type": "sign_in_code", "engine": "codex", "code": "c" }),
        json!({ "type": "sign_out", "engine": "codex" }),
        json!({ "type": "sign_out_after_turns", "engine": "codex" }),
        json!({ "type": "sign_out_cancel", "engine": "codex" }),
        json!({ "type": "install_engine", "engine": "codex" }),
        json!({ "type": "move_into_login" }),
        // Pairing a phone.
        json!({ "type": "pair_start" }),
        json!({ "type": "pair_answer", "approve": true }),
        json!({ "type": "pair_cancel" }),
        json!({ "type": "devices" }),
        json!({ "type": "unpair", "device": "d" }),
        // The shared Chrome's sign-outs, side chats, calls and references.
        json!({ "type": "browser_sign_out", "site": "s" }),
        json!({ "type": "start_side_chat", "session": 1, "side": 2, "passage": "p" }),
        json!({ "type": "side_chat_submit", "session": 1, "side": 2, "passage": "p", "text": "t" }),
        json!({ "type": "close_side_chat", "side": 2 }),
        json!({ "type": "call_start", "squad": "a" }),
        json!({ "type": "call_utterance", "squad": "a", "call": "c", "text": "t" }),
        json!({ "type": "call_end", "squad": "a", "call": "c" }),
        json!({ "type": "keep_reference", "squad": "a", "card": { "picture": "p", "title": "t", "site": "s", "link": "l", "kind": "screen" } }),
        json!({ "type": "try_reference", "squad": "a", "card": { "picture": "p", "title": "t", "site": "s", "link": "l", "kind": "screen" } }),
    ]
}

/// Not the person's alone: session plumbing, the person's own messages,
/// screen state, reads and lists.
fn shared() -> Vec<Value> {
    vec![
        json!({ "type": "start", "session": 1, "spec": { "engine": null, "model": null, "access": "read_only", "cwd": "/r" } }),
        json!({ "type": "submit", "session": 1, "text": "hi" }),
        json!({ "type": "submit_later", "session": 1, "text": "hi" }),
        json!({ "type": "interrupt", "session": 1 }),
        json!({ "type": "close", "session": 1 }),
        json!({ "type": "ticket_history", "squad": "a", "ticket": 1 }),
        json!({ "type": "hand_over", "squad": "a", "session": 1 }),
        json!({ "type": "refresh", "session": 1, "summary": false }),
        json!({ "type": "focus", "squad": "a", "project": null }),
        json!({ "type": "new_conversation", "squad": "a", "session": 1, "project": null }),
        json!({ "type": "move_conversation", "session": 1, "project": null }),
        json!({ "type": "rename_conversation", "squad": "a", "session": 1, "title": "t" }),
        json!({ "type": "close_conversation", "session": 1 }),
        json!({ "type": "pin_conversation", "session": 1, "pinned": true }),
        json!({ "type": "set_auto_put_away", "squad": "a", "on": true }),
        json!({ "type": "reopen_conversation", "squad": "a", "session": 1 }),
        json!({ "type": "unqueue", "session": 1, "text": "t" }),
        json!({ "type": "send_now", "session": 1 }),
        json!({ "type": "stop_command", "session": 1 }),
        json!({ "type": "stop_subagent", "session": 1, "id": "s" }),
        json!({ "type": "suggestions", "squad": "a", "on": true }),
        json!({ "type": "show_browser", "squad": "a", "member": null, "show": true }),
        json!({ "type": "watch_browser", "squad": "a", "session": null }),
        json!({ "type": "browser_nav", "page": 1, "action": "reload", "url": null }),
        json!({ "type": "browser_new_tab", "url": null }),
        json!({ "type": "browser_close_tab", "page": 1 }),
        json!({ "type": "browser_control", "lane": "l", "take": true }),
        json!({ "type": "browser_cookies", "lane": "l" }),
        json!({ "type": "browser_dialog", "page": 1, "accept": true, "text": null }),
        json!({ "type": "browser_pop_out", "page": 1, "bounds": null }),
        json!({ "type": "browser_sign_in", "url": "https://example.com" }),
        json!({ "type": "browser_account", "site": "s" }),
        json!({ "type": "language", "lang": "en" }),
        json!({ "type": "logins" }),
        json!({ "type": "autopilot" }),
        json!({ "type": "login_insights", "days": 7 }),
        json!({ "type": "words_log", "squad": "a" }),
        json!({ "type": "browser_profiles" }),
        json!({ "type": "models", "engine": "claude" }),
        json!({ "type": "providers" }),
        json!({ "type": "test_provider", "id": "p" }),
        json!({ "type": "engines" }),
        json!({ "type": "check_engine", "engine": "claude" }),
        json!({ "type": "show_engine_setup", "squad": "a" }),
        json!({ "type": "disk_scan" }),
        json!({ "type": "plan_use", "engine": "claude", "span": "week" }),
        json!({ "type": "disk_clean", "ids": [] }),
        json!({ "type": "disk_run", "id": "x" }),
        json!({ "type": "design", "squad": "a" }),
        json!({ "type": "project_docs", "squad": "a" }),
        json!({ "type": "search_docs", "squad": "a", "query": "q" }),
        json!({ "type": "design_versions", "squad": "a" }),
        json!({ "type": "design_refs", "squad": "a" }),
        json!({ "type": "design_results", "squad": "a" }),
        json!({ "type": "taste", "squad": "a", "change": { "do": "add", "text": "t" } }),
        json!({ "type": "taste_signals", "squad": "a", "signals": [] }),
        json!({ "type": "live_preview", "squad": "a", "url": "http://localhost:3000", "open": true }),
        json!({ "type": "start_design_session", "squad": "a", "page": "Home", "from": { "kind": "design_screen" } }),
        json!({ "type": "end_design_session", "squad": "a", "designer": 1 }),
    ]
}

fn command(fixture: &Value) -> Command {
    serde_json::from_value(fixture.clone()).unwrap_or_else(|e| panic!("{fixture} doesn't parse: {e}"))
}

fn tag(fixture: &Value) -> &str {
    fixture["type"].as_str().expect("every fixture has a type")
}

/// Every tag [`Command`] has on the wire, as serde itself lists them when
/// asked for one it doesn't know.
fn every_tag() -> BTreeSet<String> {
    let error = serde_json::from_value::<Command>(json!({ "type": "__not_a_command__" })).unwrap_err().to_string();
    let (_, expected) = error.split_once("expected one of").unwrap_or_else(|| panic!("serde's message changed: {error}"));
    let tags: BTreeSet<String> = expected.split('`').skip(1).step_by(2).map(str::to_owned).collect();
    assert!(tags.len() > 150, "read too few tags from serde's message: {error}");
    tags
}

#[test]
fn every_command_on_the_wire_is_placed_once_as_the_persons_or_as_shared() {
    let mut placed = BTreeSet::new();
    for fixture in the_persons().iter().chain(&shared()) {
        assert!(placed.insert(tag(fixture).to_owned()), "listed twice: {}", tag(fixture));
    }
    let every = every_tag();
    let unplaced: Vec<_> = every.difference(&placed).collect();
    let unknown: Vec<_> = placed.difference(&every).collect();
    assert!(unplaced.is_empty(), "new commands: place each in `the_persons` or `shared`: {unplaced:?}");
    assert!(unknown.is_empty(), "listed, but not a command any more: {unknown:?}");
}

#[test]
fn a_members_process_can_send_none_of_the_persons_commands() {
    for fixture in the_persons() {
        assert!(person_only(&command(&fixture)), "the person's, now shared: {}", tag(&fixture));
    }
}

#[test]
fn shared_commands_stay_open_to_the_persons_own_screens() {
    for fixture in shared() {
        assert!(!person_only(&command(&fixture)), "shared, now the person's: {}", tag(&fixture));
    }
}

#[test]
fn what_the_phone_wraps_is_judged_by_what_it_wraps() {
    for (fixture, persons) in the_persons().into_iter().map(|f| (f, true)).chain(shared().into_iter().map(|f| (f, false))) {
        let wrapped = json!({ "type": "on_phone", "command": fixture });
        assert_eq!(person_only(&command(&wrapped)), persons, "wrapped: {}", tag(&fixture));
    }
}
