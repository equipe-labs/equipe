//! Work handed in that cannot work for the product's users until one setup step is done (Google's app for a
//! calendar, a payment account, a domain): `submit_for_review`'s `blocked_on_setup`. The capability is built, behind
//! a "coming soon" page or its switch, but it is not live for the people who use the product. Everything that tells
//! the person about that work says so: the request reads "not live yet" (`crate::requests::Shipped::blocked`), the PM
//! is refused a reply that calls it live (`reply_guard` facts), and the hand-in's words for the person carry what the
//! product's users see today and the one step that unblocks it. (A paying team, 2026-12-15: "Meet creation untested,
//! Google app not ready" was reported to the person as live.)

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The hand-in argument.
pub const ARG: &str = "blocked_on_setup";
/// The PM's `update_ticket` argument that says the step is done: the work counts as live again.
pub const DONE_ARG: &str = "setup_done";
/// The ticket event kept when it is handed in so.
pub const EVENT: &str = "blocked on setup";
/// The request part's not-live code (`request.why.blocked_on_setup`).
pub const WHY: &str = "blocked_on_setup";

/// What a hand-in is blocked on: the one step, and what the product's users see meanwhile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupWait {
    /// The one step that unblocks it, in the person's language ("the Google app setup finishes").
    pub step: String,
    /// What the people who use the product see today ("a “coming soon” page").
    pub users_see: String,
}

/// The schema of [`ARG`] on `submit_for_review`.
pub fn schema() -> Value {
    json!({
        "type": "object",
        "description": "Give it whenever a capability you built can't work for the product's users yet because one setup step isn't done (Google's app for calendars isn't ready, a payment account isn't connected) or it is untested for that reason. It is then never reported as live: the person is told what their users see today and the one step that unblocks it. In the person's language. Users' actions are \"the people who use it\" or \"the organizer\", never \"you\".",
        "properties": {
            "step": { "type": "string", "description": "The one step that unblocks it, plainly: \"the Google app setup finishes\"." },
            "users_see": { "type": "string", "description": "What the people who use the product see today instead: \"a “coming soon” page where Meet links will be\"." },
        },
        "required": ["step", "users_see"],
    })
}

/// [`ARG`] from a hand-in: `Ok(None)` when left out; an error when half given.
pub fn parse(args: &Value) -> Result<Option<SetupWait>, String> {
    let Some(v) = args.get(ARG).filter(|v| !v.is_null()) else { return Ok(None) };
    let get = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(|s| s.chars().take(240).collect::<String>());
    match (get("step"), get("users_see")) {
        (Some(step), Some(users_see)) => Ok(Some(SetupWait { step, users_see })),
        _ => Err(format!("Not handed in: `{ARG}` needs both `step` (the one step that unblocks it) and `users_see` (what the people who use the product see today).")),
    }
}

/// The line under the hand-in's record for the PM.
pub fn pm_note(w: &SetupWait) -> String {
    format!(
        "\n\nBlocked on setup: {step}. The product's users see today: {see}. This is NOT live for them: never say it is. Tell the person what their users see today and that one step (theirs to do, or the team's), in plain words; actions the product's users take are \"the people who use it\" or \"the organizer\", never \"you\". Once the step is done, check it works and update_ticket {{id, {DONE_ARG}: true}}.",
        step = w.step,
        see = w.users_see,
    )
}

/// The reason the PM's reply guard gives for it (`reply_guard::Facts::not_live`).
pub fn guard_reason(w: &SetupWait) -> String {
    format!("it waits on one setup step ({}): the product's users see {} today — say that and the one step, never that it is live", w.step, w.users_see)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hand_in_blocked_on_setup_names_the_step_and_what_users_see_both_or_neither() {
        assert_eq!(parse(&json!({"summary": "x"})).unwrap(), None);
        let w = parse(&json!({ARG: {"step": "the Google app setup finishes", "users_see": "a “coming soon” page"}})).unwrap().unwrap();
        assert_eq!(w.step, "the Google app setup finishes");
        assert!(parse(&json!({ARG: {"step": "the Google app setup finishes"}})).unwrap_err().contains("users_see"));
        assert!(parse(&json!({ARG: {"step": " ", "users_see": "x"}})).is_err());
        let note = pm_note(&w);
        assert!(note.contains("NOT live") && note.contains("never \"you\"") && note.contains(DONE_ARG), "{note}");
        assert!(guard_reason(&w).contains("never that it is live"));
        let s = schema();
        assert_eq!(s["required"], json!(["step", "users_see"]));
        assert!(s["description"].as_str().unwrap().contains("never \"you\""));
    }
}
