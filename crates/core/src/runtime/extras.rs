//! Extra work waits while credits run low. The PM marks work the product can
//! go live and be used without as extra (`Ticket::extra`); while the platform
//! says credits run low and the person has not said to keep everything going
//! (`/v1/credits` `extras: "hold"`), extra work that hasn't started stays on
//! the board, unstarted, and what is needed goes first. Work under way is
//! never stopped. The PM is told once when extra work starts waiting and
//! once when it may go again.

use super::*;

/// What the PM is told when extra work starts waiting.
pub(crate) const EXTRAS_WAIT: &str = "Credits are running low and the person hasn't said to keep everything going: work marked extra \
waits, unstarted, and what is needed to go live goes first. Don't start extra work or ask about it now; the app asks the person \
whether to finish the essentials first. Never tell them what any work cost.";

/// What the PM is told when extra work may go again.
pub(crate) const EXTRAS_GO: &str = "Extra work may start again: credits are no longer low, or the person said to keep everything going.";

/// `tickets` without the extra work not yet started, when `hold`.
pub(crate) fn without_waiting_extras(tickets: &mut Vec<Ticket>, hold: bool) -> bool {
    if !hold {
        return false;
    }
    let before = tickets.len();
    tickets.retain(|t| !(t.extra && t.status == TicketStatus::Todo));
    tickets.len() != before
}

impl Runtime {
    /// Before a dispatch: extra work not yet started waits while the platform
    /// says so. Unknown (no platform, no answer yet): nothing waits.
    pub(super) fn hold_extras_when_low(&mut self, squad: &str, tickets: &mut Vec<Ticket>) {
        let hold = crate::sprint::platform::Platform::discover()
            .and_then(|p| crate::sprint::platform::cloud_facts_cached(&p))
            .and_then(|c| c.extras_held)
            .unwrap_or(false);
        self.apply_extras_hold(squad, tickets, hold);
    }

    /// [`Self::hold_extras_when_low`] with the platform's word given: holds,
    /// and tells the PM when that changes.
    pub(super) fn apply_extras_hold(&mut self, squad: &str, tickets: &mut Vec<Ticket>, hold: bool) {
        let held = without_waiting_extras(tickets, hold);
        let told = self.extras_waiting.contains(squad);
        if held && !told {
            self.extras_waiting.insert(squad.to_owned());
            self.brief_pm(squad, EXTRAS_WAIT.to_owned(), None);
        } else if !hold && told {
            self.extras_waiting.remove(squad);
            self.brief_pm(squad, EXTRAS_GO.to_owned(), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(id: TicketId, extra: bool, status: TicketStatus) -> Ticket {
        let mut t: Ticket = serde_json::from_value(serde_json::json!({
            "id": id, "title": format!("T{id}"), "body": "", "status": "todo", "kind": "code", "created_by": "pm", "depends_on": [], "asks": [],
        }))
        .unwrap();
        t.extra = extra;
        t.status = status;
        t
    }

    #[test]
    fn extra_work_not_started_waits_only_while_held() {
        let board = vec![
            ticket(1, false, TicketStatus::Todo),
            ticket(2, true, TicketStatus::Todo),
            ticket(3, true, TicketStatus::InProgress),
        ];
        let mut free = board.clone();
        assert!(!without_waiting_extras(&mut free, false));
        assert_eq!(free.len(), 3, "nothing waits unless the platform says so");
        let mut held = board;
        assert!(without_waiting_extras(&mut held, true));
        assert_eq!(held.iter().map(|t| t.id).collect::<Vec<_>>(), [1, 3], "needed work goes; extra work under way is never stopped");
    }

    #[test]
    fn what_the_pm_is_told_has_no_cost_and_no_ticket_words_for_the_person() {
        for line in [EXTRAS_WAIT, EXTRAS_GO] {
            assert!(!line.contains('$') && !line.contains("T-"), "{line}");
        }
        assert!(EXTRAS_WAIT.contains("Never tell them what any work cost"));
    }
}
