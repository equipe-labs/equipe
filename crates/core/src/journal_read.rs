//! Reads of a squad's journal for clients outside equipe, over the daemon's
//! socket (`rpc::JOURNAL_TURNS`, `rpc::JOURNAL_AUDIT`): turn rows with their
//! token counts, and what members did on their own — work they stopped,
//! tickets they landed themselves — each after a cursor, so a client reads on
//! from where it left off without opening `squad.db` itself.
//!
//! The journal is opened read-only, as `crate::usage` opens it: no schema
//! work, no row written (SQLite may still make the `-wal`/`-shm` files of a
//! journal whose daemon connection is closed), and never for a squad being
//! deleted. Each answer is read in one snapshot. The daemon's own words and rules (who the person
//! is, which ticket event a member's own landing is) are its constants here,
//! never copies a client has to keep in step.

use std::path::Path;

use equipe_protocol::rpc::{JournalAudit, JournalAuditAsk, JournalLandedAudit, JournalStopAudit, JournalTurn, JournalTurns, JournalTurnsAsk};
use equipe_protocol::TicketId;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};

use crate::lead_time::{PERSON, SELF_LANDED};
use crate::usage::{has_column, has_table};

/// How far before a stop the person's message it likely answered is looked
/// for, in seconds.
pub const USER_MESSAGE_WINDOW: u64 = 15 * 60;

/// The journal of `squad` under `home`, opened read-only; why not when the
/// name isn't a squad's or the squad has no journal.
pub fn open(home: &Path, squad: &str) -> Result<Connection, String> {
    // A squad being deleted is gone: opening its journal would make its
    // `-wal`/`-shm` again in a folder on its way out.
    if !crate::squads::valid_name(squad) || crate::squads::is_gone(home, squad) {
        return Err(format!("no squad named {squad:?}"));
    }
    let db = crate::journal::squad_dir(home, squad).join("squad.db");
    if !db.is_file() {
        return Err(format!("no squad named {squad:?}"));
    }
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| format!("{}: {e}", db.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    Ok(conn)
}

fn secs(n: i64) -> u64 {
    n.max(0) as u64
}

fn ticket_id(n: Option<i64>) -> Option<TicketId> {
    n.and_then(|n| TicketId::try_from(n).ok())
}

/// The columns a member's turn keeps what it used in, each read as NULL
/// from a journal the daemon hasn't given it yet.
const TURN_USE: [&str; 7] = ["engine", "model", "input", "output", "cache_write", "cache_write_long", "cache_read"];

/// A title's first line, trimmed.
fn first_line(title: &str) -> String {
    title.lines().next().unwrap_or_default().trim().to_owned()
}

/// The turns after `ask`'s cursor, oldest first — or, asked with
/// `ended_before`, only where reading from that time starts.
pub fn turns(conn: &Connection, ask: &JournalTurnsAsk) -> rusqlite::Result<JournalTurns> {
    // One snapshot: the last row and the rows read with it agree.
    let _snapshot = conn.unchecked_transaction()?;
    if !has_table(conn, "turns") {
        return Ok(JournalTurns { max_rowid_before: ask.ended_before.map(|_| 0), ..JournalTurns::default() });
    }
    let max_rowid: i64 = conn.query_row("SELECT COALESCE(MAX(rowid), 0) FROM turns", [], |r| r.get(0))?;
    if let Some(before) = ask.ended_before {
        let before = before.min(i64::MAX as u64) as i64;
        let max_rowid_before: i64 = conn.query_row("SELECT COALESCE(MAX(rowid), 0) FROM turns WHERE ended < ?1", [before], |r| r.get(0))?;
        return Ok(JournalTurns { max_rowid, rows: Vec::new(), max_rowid_before: Some(max_rowid_before) });
    }
    // Counts and engine are NULL on rows from before they were kept, and
    // their columns missing from a journal the daemon hasn't opened since.
    let [engine, model, input, output, cache_write, cache_write_long, cache_read] = TURN_USE.map(|c| if has_column(conn, "turns", c) { c } else { "NULL" });
    let mut stmt = conn.prepare(&format!(
        "SELECT rowid, COALESCE({engine}, ''), COALESCE({model}, ''), ticket, began, ended,
                COALESCE({input}, 0), COALESCE({output}, 0), COALESCE({cache_write}, 0), COALESCE({cache_write_long}, 0), COALESCE({cache_read}, 0)
         FROM turns WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
    ))?;
    let rows = stmt
        .query_map(params![ask.after_rowid, ask.limit()], |r| {
            Ok(JournalTurn {
                rowid: r.get(0)?,
                engine: r.get(1)?,
                model: r.get(2)?,
                ticket: ticket_id(r.get(3)?),
                began: secs(r.get(4)?),
                ended: secs(r.get(5)?),
                input: secs(r.get(6)?),
                output: secs(r.get(7)?),
                cache_write: secs(r.get(8)?),
                cache_write_long: secs(r.get(9)?),
                cache_read: secs(r.get(10)?),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(JournalTurns { max_rowid, rows, max_rowid_before: None })
}

/// What members did on their own after `ask`'s cursors, oldest first.
pub fn audit(conn: &Connection, ask: &JournalAuditAsk) -> rusqlite::Result<JournalAudit> {
    // One snapshot: stops, their titles and the person's words agree.
    let _snapshot = conn.unchecked_transaction()?;
    Ok(JournalAudit { stops: member_stops(conn, ask)?, landed: self_landed(conn, ask)? })
}

/// The kinds of work members (not the person) stopped, lifted or not.
fn member_stops(conn: &Connection, ask: &JournalAuditAsk) -> rusqlite::Result<Vec<JournalStopAudit>> {
    if !has_table(conn, "stops") {
        return Ok(Vec::new());
    }
    let since_min = ask.since_min_at.unwrap_or(0).min(i64::MAX as u64) as i64;
    let mut stmt = conn.prepare(
        "SELECT id, by, since, words, request, cancelled FROM stops
         WHERE by <> ?1 AND id > ?2 AND since >= ?3 ORDER BY id LIMIT ?4",
    )?;
    let rows = stmt
        .query_map(params![PERSON, ask.after_stop_id, since_min, ask.limit()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, String>(5)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(id, by, since, words, request, cancelled)| {
            let since = secs(since);
            let cancelled: Vec<TicketId> = cancelled.split(',').filter_map(|n| n.trim().parse().ok()).collect();
            let titles = cancelled.iter().map(|t| title_of(conn, *t)).collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(JournalStopAudit {
                id,
                by,
                since,
                words,
                request: request.and_then(|n| u64::try_from(n).ok()),
                cancelled,
                titles,
                user_message: user_message_before(conn, since)?,
            })
        })
        .collect()
}

/// A ticket's title, its first line; empty when it isn't on the board.
fn title_of(conn: &Connection, ticket: TicketId) -> rusqlite::Result<String> {
    let title: Option<String> = conn.query_row("SELECT title FROM tickets WHERE id = ?1", [ticket], |r| r.get(0)).optional()?;
    Ok(title.as_deref().map(first_line).unwrap_or_default())
}

/// The person's newest message in [`USER_MESSAGE_WINDOW`] up to `at`: their
/// own words, a turn the engine's harness said in their place
/// (`<task-notification>`, `<system-reminder>`) passed over.
fn user_message_before(conn: &Connection, at: u64) -> rusqlite::Result<Option<String>> {
    let to = at.min(i64::MAX as u64) as i64;
    let from = at.saturating_sub(USER_MESSAGE_WINDOW).min(i64::MAX as u64) as i64;
    // Narrowed by SQLite, then read exactly: a reply quoting the words doesn't count.
    let mut stmt = conn.prepare(
        r#"SELECT body FROM entries WHERE at >= ?1 AND at <= ?2 AND body LIKE '%"kind":"user"%' ORDER BY at DESC, seq DESC"#,
    )?;
    let mut bodies = stmt.query(params![from, to])?;
    while let Some(row) = bodies.next()? {
        let body: String = row.get(0)?;
        if let Ok(equipe_protocol::Entry::User { text, .. }) = serde_json::from_str(&body)
            && let Some(words) = equipe_protocol::harness::words(&text)
        {
            return Ok(Some(words.into_owned()));
        }
    }
    Ok(None)
}

/// The tickets members landed themselves ([`SELF_LANDED`]) after the cursor.
/// A full answer ends with every landing already kept in its last second, so
/// the next one, read after that second, misses none of those; a landing
/// kept later in that same second is past the cursor (see
/// [`JournalAuditAsk::after_event_at`]). A row whose ticket isn't a ticket
/// number is passed over.
fn self_landed(conn: &Connection, ask: &JournalAuditAsk) -> rusqlite::Result<Vec<JournalLandedAudit>> {
    struct Row {
        ticket: i64,
        at: i64,
        by: String,
        title: String,
        seq: i64,
    }
    let after = ask.after_event_at.min(i64::MAX as u64) as i64;
    let limit = ask.limit();
    let select = "SELECT e.ticket, e.at, e.by, COALESCE(t.title, ''), e.seq FROM ticket_events e LEFT JOIN tickets t ON t.id = e.ticket WHERE e.kind = ?1";
    let read = |r: &rusqlite::Row| -> rusqlite::Result<Row> { Ok(Row { ticket: r.get(0)?, at: r.get(1)?, by: r.get(2)?, title: r.get(3)?, seq: r.get(4)? }) };
    let mut stmt = conn.prepare(&format!("{select} AND e.at > ?2 ORDER BY e.at, e.ticket, e.seq LIMIT ?3"))?;
    let mut rows = stmt.query_map(params![SELF_LANDED, after, limit], read)?.collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.len() == limit as usize
        && let Some(last) = rows.last().map(|l| (l.at, l.ticket, l.seq))
    {
        let mut rest = conn.prepare(&format!("{select} AND e.at = ?2 AND (e.ticket > ?3 OR (e.ticket = ?3 AND e.seq > ?4)) ORDER BY e.ticket, e.seq"))?;
        let more = rest.query_map(params![SELF_LANDED, last.0, last.1, last.2], read)?.collect::<rusqlite::Result<Vec<_>>>()?;
        rows.extend(more);
    }
    Ok(rows
        .into_iter()
        .filter_map(|r| Some(JournalLandedAudit { ticket: TicketId::try_from(r.ticket).ok()?, at: secs(r.at), by: r.by, title: first_line(&r.title) }))
        .collect())
}

/// [`turns`], for the squad `squad` under `home`.
pub fn turns_of(home: &Path, ask: &JournalTurnsAsk) -> Result<JournalTurns, String> {
    turns(&open(home, &ask.squad)?, ask).map_err(|e| e.to_string())
}

/// [`audit`], for the squad `squad` under `home`.
pub fn audit_of(home: &Path, ask: &JournalAuditAsk) -> Result<JournalAudit, String> {
    audit(&open(home, &ask.squad)?, ask).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use equipe_protocol::requests::Stop;

    fn scratch(name: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("eq-journal-read-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A home with squad `acme`'s journal as the daemon makes it, and a
    /// connection to write its rows with.
    fn squad(name: &str) -> (std::path::PathBuf, Connection) {
        let home = scratch(name);
        drop(Journal::for_squad(&home, "acme").unwrap());
        let conn = Connection::open(crate::journal::squad_dir(&home, "acme").join("squad.db")).unwrap();
        (home, conn)
    }

    fn turns_ask(after_rowid: i64, limit: u32) -> JournalTurnsAsk {
        JournalTurnsAsk { squad: "acme".into(), after_rowid, limit, ended_before: None }
    }

    fn audit_ask(after_stop_id: i64, after_event_at: u64, limit: u32) -> JournalAuditAsk {
        JournalAuditAsk { squad: "acme".into(), after_stop_id, after_event_at, since_min_at: None, limit }
    }

    fn turn(conn: &Connection, ticket: Option<i64>, began: i64, ended: i64, input: i64) {
        conn.execute(
            "INSERT INTO turns (member, role, ticket, began, ended, outcome, tokens, engine, model, input, output, cache_write, cache_write_long, cache_read)
             VALUES ('eng', 'engineer', ?1, ?2, ?3, 'done', 0, 'claude', 'opus', ?4, 2, 3, 4, 5)",
            params![ticket, began, ended, input],
        )
        .unwrap();
    }

    fn ticket(conn: &Connection, id: i64, title: &str) {
        conn.execute(
            "INSERT INTO tickets (id, title, body, status, created_by, created_at, updated_at) VALUES (?1, ?2, '', 'done', 'pm', 0, 0)",
            params![id, title],
        )
        .unwrap();
    }

    fn event(conn: &Connection, ticket: i64, seq: i64, at: i64, by: &str, kind: &str) {
        conn.execute("INSERT INTO ticket_events (ticket, seq, at, by, kind, text) VALUES (?1, ?2, ?3, ?4, ?5, '')", params![ticket, seq, at, by, kind]).unwrap();
    }

    fn said(conn: &Connection, session: i64, seq: i64, at: i64, entry: &equipe_protocol::Entry) {
        conn.execute("INSERT INTO entries (session, seq, at, body) VALUES (?1, ?2, ?3, ?4)", params![session, seq, at, serde_json::to_string(entry).unwrap()]).unwrap();
    }

    fn stop(by: &str, since: u64, cancelled: Vec<TicketId>) -> Stop {
        Stop { id: 0, words: format!("stop it, {by}"), terms: Vec::new(), paths: Vec::new(), request: None, tickets: Vec::new(), by: by.into(), since, cancelled, refused: 0, all: false, keep: Vec::new(), app: None, kinds: Vec::new(), except: Vec::new() }
    }

    #[test]
    fn an_empty_journal_reads_as_nothing_yet() {
        let (home, _conn) = squad("empty");
        assert_eq!(turns_of(&home, &turns_ask(0, 500)).unwrap(), JournalTurns::default());
        let before = turns_of(&home, &JournalTurnsAsk { ended_before: Some(1_000), ..turns_ask(0, 500) }).unwrap();
        assert_eq!((before.max_rowid, before.max_rowid_before), (0, Some(0)));
        assert_eq!(audit_of(&home, &audit_ask(0, 0, 200)).unwrap(), JournalAudit::default());
    }

    #[test]
    fn a_name_that_isnt_a_squads_is_refused_and_nothing_is_made() {
        let (home, _conn) = squad("unknown");
        for name in ["nope", "../acme", "", "Acme"] {
            let why = turns_of(&home, &JournalTurnsAsk { squad: name.into(), ..turns_ask(0, 1) }).unwrap_err();
            assert!(why.contains("no squad named"), "{name}: {why}");
            assert!(audit_of(&home, &JournalAuditAsk { squad: name.into(), ..audit_ask(0, 0, 1) }).is_err());
        }
        assert!(!crate::journal::squad_dir(&home, "nope").exists(), "a read makes no squad");
    }

    #[test]
    fn turns_are_read_on_from_a_cursor_in_pages_up_to_the_last_row() {
        let (home, conn) = squad("turns");
        for i in 0..5 {
            turn(&conn, Some(i + 1), 100 + i * 10, 105 + i * 10, 10 + i);
        }
        let first = turns_of(&home, &turns_ask(0, 2)).unwrap();
        assert_eq!(first.max_rowid, 5);
        assert_eq!(first.rows.iter().map(|r| r.rowid).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(
            first.rows[0],
            JournalTurn { rowid: 1, engine: "claude".into(), model: "opus".into(), ticket: Some(1), began: 100, ended: 105, input: 10, output: 2, cache_write: 3, cache_write_long: 4, cache_read: 5 }
        );
        let next = turns_of(&home, &turns_ask(2, 2)).unwrap();
        assert_eq!(next.rows.iter().map(|r| r.rowid).collect::<Vec<_>>(), [3, 4]);
        let last = turns_of(&home, &turns_ask(4, 2)).unwrap();
        assert_eq!((last.rows.len(), last.rows[0].rowid, last.max_rowid), (1, 5, 5));
        assert!(turns_of(&home, &turns_ask(5, 2)).unwrap().rows.is_empty(), "caught up");
        // The limit is taken into its bounds: 0 still reads one, a huge one at most 1000.
        assert_eq!(turns_of(&home, &turns_ask(0, 0)).unwrap().rows.len(), 1);
        assert_eq!(turns_ask(0, 50_000).limit(), 1000);
        assert_eq!(turns_of(&home, &turns_ask(0, 50_000)).unwrap().rows.len(), 5);
    }

    #[test]
    fn where_reading_from_a_time_starts_is_the_last_turn_that_ended_before_it() {
        let (home, conn) = squad("before");
        turn(&conn, None, 100, 110, 1);
        turn(&conn, None, 120, 130, 1);
        turn(&conn, None, 140, 150, 1);
        let at = |t: u64| turns_of(&home, &JournalTurnsAsk { ended_before: Some(t), ..turns_ask(0, 500) }).unwrap();
        let found = at(140);
        assert_eq!((found.max_rowid, found.max_rowid_before), (3, Some(2)));
        assert!(found.rows.is_empty(), "a cursor lookup carries no rows");
        assert_eq!(at(130).max_rowid_before, Some(1), "ended at 130 isn't before 130");
        assert_eq!(at(50).max_rowid_before, Some(0));
        assert_eq!(at(u64::MAX).max_rowid_before, Some(3));
    }

    #[test]
    fn a_turn_from_before_counts_were_kept_reads_as_zeros() {
        let (home, conn) = squad("legacy");
        conn.execute("INSERT INTO turns (member, role, ticket, began, ended, outcome, tokens) VALUES ('pm', 'pm', NULL, 10, 20, 'done', 7)", []).unwrap();
        let rows = turns_of(&home, &turns_ask(0, 500)).unwrap().rows;
        assert_eq!(rows, [JournalTurn { rowid: 1, began: 10, ended: 20, ..JournalTurn::default() }]);
    }

    #[test]
    fn a_journal_the_daemon_hasnt_given_the_counts_yet_reads_as_zeros() {
        let home = scratch("premigration");
        let db = crate::journal::squad_dir(&home, "acme").join("squad.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        {
            // The turns table as it first was, and one that gained some counts but not the long cache.
            let old = Connection::open(&db).unwrap();
            old.execute_batch(
                "CREATE TABLE turns (member TEXT NOT NULL, role TEXT NOT NULL, ticket INTEGER, began INTEGER NOT NULL, ended INTEGER NOT NULL, outcome TEXT NOT NULL, tokens INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO turns VALUES ('pm', 'pm', 3, 10, 20, 'completed', 50);",
            )
            .unwrap();
        }
        let rows = turns_of(&home, &turns_ask(0, 500)).unwrap().rows;
        assert_eq!(rows, [JournalTurn { rowid: 1, ticket: Some(3), began: 10, ended: 20, ..JournalTurn::default() }]);
        Connection::open(&db).unwrap().execute_batch("ALTER TABLE turns ADD COLUMN input INTEGER; UPDATE turns SET input = 9;").unwrap();
        let rows = turns_of(&home, &turns_ask(0, 500)).unwrap().rows;
        assert_eq!(rows, [JournalTurn { rowid: 1, ticket: Some(3), began: 10, ended: 20, input: 9, ..JournalTurn::default() }]);
    }

    #[test]
    fn the_persons_words_pass_over_what_the_harness_said_in_their_place() {
        let (home, conn) = squad("harness");
        let at = 10_000;
        let journal = Journal::open(&crate::journal::squad_dir(&home, "acme").join("squad.db")).unwrap();
        journal.stops().create(&stop("designer", at, Vec::new())).unwrap();
        let user = |text: &str| equipe_protocol::Entry::User { text: text.into(), kept: Vec::new() };
        said(&conn, 1, 1, at as i64 - 300, &user("<system-reminder>be brief</system-reminder>\nstop the gallery work"));
        said(&conn, 1, 2, at as i64 - 100, &user("<task-notification><task-id>b1</task-id><status>completed</status></task-notification>\nRead the output file to retrieve the result: /tmp/out"));
        said(&conn, 1, 3, at as i64 - 50, &user("<system-reminder>a todo list</system-reminder>"));
        let read = audit_of(&home, &audit_ask(0, 0, 200)).unwrap();
        assert_eq!(read.stops[0].user_message.as_deref(), Some("stop the gallery work"));
    }

    #[test]
    fn a_members_stop_comes_with_what_it_cancelled_and_the_persons_words_before_it() {
        let (home, conn) = squad("stops");
        ticket(&conn, 40, "Polish the gallery\nmore lines of the title");
        ticket(&conn, 41, "  Gallery dark mode  ");
        let at = 10_000;
        let journal = Journal::open(&crate::journal::squad_dir(&home, "acme").join("squad.db")).unwrap();
        let mine = journal.stops().create(&stop("you", at - 50, vec![40])).unwrap();
        let theirs = journal.stops().create(&Stop { request: Some(7), ..stop("designer", at, vec![40, 41, 99]) }).unwrap();
        let earlier = journal.stops().create(&stop("pm", 100, Vec::new())).unwrap();
        journal.stops().lift(earlier, 200).unwrap();
        // The person's words: the newest in the window wins; older, a reply, or after the stop don't.
        let user = |text: &str| equipe_protocol::Entry::User { text: text.into(), kept: Vec::new() };
        said(&conn, 1, 1, at as i64 - USER_MESSAGE_WINDOW as i64 - 1, &user("too early"));
        said(&conn, 1, 2, at as i64 - 300, &user("stop the gallery work"));
        said(&conn, 1, 3, at as i64 - 200, &user("and its dark mode too"));
        said(&conn, 1, 4, at as i64 - 100, &equipe_protocol::Entry::Reply { text: r#"you said "kind":"user" — stopping"#.into() });
        said(&conn, 1, 5, at as i64 + 1, &user("after it"));

        let read = audit_of(&home, &audit_ask(0, 0, 200)).unwrap();
        assert!(read.stops.iter().all(|s| s.id != mine as i64), "the person's own stops aren't a member's doing");
        let ids: Vec<i64> = read.stops.iter().map(|s| s.id).collect();
        assert_eq!(ids, [theirs as i64, earlier as i64], "lifted or not, oldest first");
        assert_eq!(
            read.stops[0],
            JournalStopAudit {
                id: theirs as i64,
                by: "designer".into(),
                since: at,
                words: "stop it, designer".into(),
                request: Some(7),
                cancelled: vec![40, 41, 99],
                titles: vec!["Polish the gallery".into(), "Gallery dark mode".into(), String::new()],
                user_message: Some("and its dark mode too".into()),
            }
        );
        assert_eq!(read.stops[1].user_message, None);
        // Read on after a stop, and only those since a time.
        assert_eq!(audit_of(&home, &audit_ask(theirs as i64, 0, 200)).unwrap().stops.iter().map(|s| s.id).collect::<Vec<_>>(), [earlier as i64]);
        let since = audit_of(&home, &JournalAuditAsk { since_min_at: Some(at), ..audit_ask(0, 0, 200) }).unwrap();
        assert_eq!(since.stops.iter().map(|s| s.id).collect::<Vec<_>>(), [theirs as i64]);
        assert_eq!(audit_of(&home, &audit_ask(0, 0, 1)).unwrap().stops.len(), 1);
    }

    #[test]
    fn self_landed_tickets_are_read_on_from_a_time_without_splitting_a_second() {
        let (home, conn) = squad("landed");
        ticket(&conn, 1, "Sign-in page\nsecond line");
        ticket(&conn, 2, "Checkout");
        ticket(&conn, 3, "Search");
        event(&conn, 1, 1, 100, "engineer", "accepted by the PM");
        event(&conn, 1, 2, 110, "engineer", SELF_LANDED);
        event(&conn, 2, 1, 120, "engineer-2", SELF_LANDED);
        event(&conn, 3, 1, 120, "designer", SELF_LANDED);
        event(&conn, 9, 1, 130, "engineer", SELF_LANDED);

        let all = audit_of(&home, &audit_ask(0, 0, 200)).unwrap().landed;
        assert_eq!(
            all,
            [
                JournalLandedAudit { ticket: 1, at: 110, by: "engineer".into(), title: "Sign-in page".into() },
                JournalLandedAudit { ticket: 2, at: 120, by: "engineer-2".into(), title: "Checkout".into() },
                JournalLandedAudit { ticket: 3, at: 120, by: "designer".into(), title: "Search".into() },
                JournalLandedAudit { ticket: 9, at: 130, by: "engineer".into(), title: String::new() },
            ]
        );
        assert_eq!(audit_of(&home, &audit_ask(0, 110, 200)).unwrap().landed.iter().map(|l| l.ticket).collect::<Vec<_>>(), [2, 3, 9]);
        // A page of two ending inside second 120 takes the rest of it, so reading on after 120 misses nothing.
        let page = audit_of(&home, &audit_ask(0, 0, 2)).unwrap().landed;
        assert_eq!(page.iter().map(|l| l.ticket).collect::<Vec<_>>(), [1, 2, 3]);
        let next = audit_of(&home, &audit_ask(0, page.last().unwrap().at, 2)).unwrap().landed;
        assert_eq!(next.iter().map(|l| l.ticket).collect::<Vec<_>>(), [9]);
        // A row whose ticket isn't a ticket number is passed over, the rest still read.
        event(&conn, i64::from(u32::MAX) + 1, 1, 140, "engineer", SELF_LANDED);
        event(&conn, -1, 1, 140, "engineer", SELF_LANDED);
        assert_eq!(audit_of(&home, &audit_ask(0, 120, 200)).unwrap().landed.iter().map(|l| l.ticket).collect::<Vec<_>>(), [9]);
    }

    #[test]
    fn a_squad_being_deleted_is_not_read() {
        let (home, _conn) = squad("going");
        crate::squads::mark_going(&home, "acme", true);
        let why = turns_of(&home, &turns_ask(0, 1));
        crate::squads::mark_going(&home, "acme", false);
        assert!(why.unwrap_err().contains("no squad named"));
        assert!(turns_of(&home, &turns_ask(0, 1)).is_ok());
    }

    #[test]
    fn reading_writes_nothing_to_the_journal() {
        let (home, conn) = squad("readonly");
        turn(&conn, None, 1, 2, 3);
        drop(conn);
        let db = crate::journal::squad_dir(&home, "acme").join("squad.db");
        let before = std::fs::read(&db).unwrap();
        let read = open(&home, "acme").unwrap();
        turns(&read, &turns_ask(0, 10)).unwrap();
        audit(&read, &audit_ask(0, 0, 10)).unwrap();
        assert!(read.execute("DELETE FROM turns", []).is_err(), "opened read-only");
        drop(read);
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }
}
