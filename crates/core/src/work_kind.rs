//! What a model turn is for, as the ledger tells it (`x-equipe-work`;
//! docs/SUGGEST-FIRST.md): work a person asked for, a quality check on work
//! (tests, design QA, independent reviews, a hand-in read), an outage response
//! (a failure, the site down or erroring, main red), or work nobody asked for.
//! The platform keeps the tag on each ledger line, so a report can tell checks
//! from the person's own work and from the team's own ideas — and so the
//! owner can decide how checks are billed. Only a label: nothing runs or is
//! charged differently by it.
//!
//! Plain functions over what the daemon knows of the turn; the runtime adds
//! the header next to its other `x-equipe-*` tags.

use equipe_protocol::title::TicketLabel;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkKind {
    Asked,
    Check,
    Outage,
    Unasked,
}

impl WorkKind {
    /// Its value on the wire (the platform accepts exactly these).
    pub fn code(self) -> &'static str {
        match self {
            WorkKind::Asked => "asked",
            WorkKind::Check => "check",
            WorkKind::Outage => "outage",
            WorkKind::Unasked => "unasked",
        }
    }

    /// The header line.
    pub fn header(self) -> String {
        format!("x-equipe-work: {}", self.code())
    }
}

/// What a turn on a ticket is for. `asked`: the ticket serves one of the
/// person's requests (or they opened it); `review`: it is an independent
/// review or a design QA of another ticket; `by`: who opened it.
pub fn of_ticket(asked: bool, review: bool, by: &str, title: &str, label: Option<TicketLabel>) -> WorkKind {
    if outage_title(title) {
        return WorkKind::Outage;
    }
    // A review or design QA of other work is a check even when it joined that work's request: its cost must not read
    // as the person's own asked work.
    if review {
        return WorkKind::Check;
    }
    if asked || by == "you" {
        return WorkKind::Asked;
    }
    if label == Some(TicketLabel::Check) || by == "equipe" {
        return WorkKind::Check;
    }
    WorkKind::Unasked
}

/// The titles equipe's monitors and checks open for something broken: the
/// site down or erroring (platform health alerts), main red (`main_red`).
fn outage_title(title: &str) -> bool {
    let t = title.trim_start();
    t.starts_with("Site down:") || t.starts_with("Fix errors on \"") || t.to_ascii_lowercase().starts_with("main is red")
}

/// What a turn with no ticket is for. `pm`: the PM's; `woken`: nobody spoke
/// (a wake), `cause` its [`crate::cost_levers::wake_cause`]; `note`: a
/// platform note started it (a monitor, the weekly ask). Anyone else's turn
/// off the board is the person talking to them.
pub fn of_turn(pm: bool, woken: bool, note: bool, cause: &str) -> WorkKind {
    if !pm {
        return WorkKind::Asked;
    }
    if woken {
        return match cause {
            "failure" => WorkKind::Outage,
            "hand_in" | "review" | "ready_to_accept" | "landed" | "first_live" => WorkKind::Check,
            _ => WorkKind::Unasked,
        };
    }
    if note { WorkKind::Unasked } else { WorkKind::Asked }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_turn_is_asked_a_check_an_outage_or_unasked() {
        assert_eq!(of_ticket(true, false, "pm", "Booking page", Some(TicketLabel::Feature)), WorkKind::Asked);
        assert_eq!(of_ticket(false, false, "you", "My own idea", None), WorkKind::Asked);
        assert_eq!(of_ticket(false, true, "equipe", "Test run: the booking page", None), WorkKind::Check);
        assert_eq!(of_ticket(true, true, "equipe", "Design QA: T-4", None), WorkKind::Check, "a check of asked work is a check, even on its request");
        assert_eq!(of_ticket(false, false, "equipe", "Design QA: T-4", None), WorkKind::Check);
        assert_eq!(of_ticket(false, false, "qa", "Verify the form", Some(TicketLabel::Check)), WorkKind::Check);
        assert_eq!(of_ticket(false, false, "backend", "Site down: \"shop\" is not answering", None), WorkKind::Outage);
        assert_eq!(of_ticket(false, false, "equipe", "Main is red: npm test", None), WorkKind::Outage);
        assert_eq!(of_ticket(false, false, "pm", "Speed up \"shop\": score 62, goal 90", None), WorkKind::Unasked);
        assert_eq!(of_ticket(false, false, "designer", "Restyle the header", Some(TicketLabel::Design)), WorkKind::Unasked);
    }

    #[test]
    fn a_turn_off_the_board_by_who_and_why() {
        assert_eq!(of_turn(true, false, false, "other"), WorkKind::Asked, "the person talking to the PM");
        assert_eq!(of_turn(true, false, true, "other"), WorkKind::Unasked, "a monitor's or the weekly loop's note");
        assert_eq!(of_turn(true, true, false, "failure"), WorkKind::Outage);
        assert_eq!(of_turn(true, true, false, "hand_in"), WorkKind::Check);
        assert_eq!(of_turn(true, true, false, "self_watch"), WorkKind::Unasked);
        assert_eq!(of_turn(true, true, false, "routine"), WorkKind::Unasked);
        assert_eq!(of_turn(false, false, false, "other"), WorkKind::Asked, "a member's desk");
        assert_eq!(WorkKind::Check.header(), "x-equipe-work: check");
    }
}
