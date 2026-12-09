//! A role's standing instructions (`members/<role>/instructions/CLAUDE.md`,
//! [`crate::journal::member_instructions_dir`]) as a lean turn carries them.
//!
//! On the full profile Claude Code loads the file itself, from the folder
//! added to the turn. A lean turn turns Claude Code's own `CLAUDE.md` loading
//! off (`CLAUDE_CODE_DISABLE_CLAUDE_MDS`, [`crate::cost_levers::direct_lane_env`]),
//! and that switch wins over the added folder's opt-in (checked on 2.1.340): so
//! equipe reads the file and puts it, exactly as written, in the turn's own
//! message ([`block`]), every lean turn — a resumed or compacted conversation
//! never loses it.
//!
//! Only a file equipe can read whole and safely, from inside its own role's
//! instructions folder, is carried that way. What comes of the rest:
//!
//! - one that relies on Claude Code's own loading (an `@import`) but is
//!   otherwise sound: [`Found::Native`] — the turn runs on the full profile,
//!   where Claude Code reads it from that same folder;
//! - one that can't be trusted or read whole — a folder or file that links
//!   anywhere outside `members/<role>/instructions` (another role's folder
//!   included), a FIFO, unreadable, not UTF-8, longer than one message:
//!   [`Found::Rejected`], with its path and why. Never taken for "no
//!   instructions" and never handed to Claude Code instead: the member's turn
//!   waits, and the person is told what to fix ([`Rejected::said`]).

use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

/// The longest file a lean turn carries in its message, in bytes.
pub const MAX_BYTES: u64 = 64 * 1024;

/// A role's instructions file, as found for a lean turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// None written (no file, or only blank).
    Absent,
    /// The file's exact text.
    Text(String),
    /// Sound, but it relies on Claude Code's own loading: the turn runs full, where Claude Code reads it.
    Native(&'static str),
    /// It can't be carried, nor handed to Claude Code: the turn waits until it is fixed.
    Rejected(Rejected),
}

/// A role's instructions file a turn can't safely carry: where, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub path: PathBuf,
    pub why: String,
}

impl Rejected {
    /// What the person is told: the file and what to fix.
    pub fn said(&self) -> String {
        format!("{} — {}", self.path.display(), self.why)
    }
}

impl Found {
    /// Whether a lean turn can carry it.
    pub fn carried(&self) -> bool {
        matches!(self, Found::Absent | Found::Text(_))
    }
}

/// `role`'s instructions in `squad`, read for a lean turn.
pub fn read(home: &Path, squad: &str, role: &str) -> Found {
    let dir = crate::journal::member_instructions_dir(home, squad, role);
    let file = dir.join("CLAUDE.md");
    let reject = |why: String| Found::Rejected(Rejected { path: file.clone(), why });
    let mut parts = Path::new(role).components();
    if !matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None)) {
        return reject("the role's id isn't a plain name".into());
    }
    let members = crate::journal::squad_dir(home, squad).join("members");
    // The trust root is the role's own instructions folder, as a real folder: every folder on the way there is one —
    // not a link, even to somewhere else in the squad (another role's folder would be read as this role's).
    for step in [members.clone(), members.join(role), dir.clone()] {
        match std::fs::symlink_metadata(&step) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Found::Absent,
            Err(e) => return reject(format!("the folder {} can't be read ({})", step.display(), e.kind())),
            Ok(m) if m.file_type().is_symlink() => return reject(format!("the folder {} is a link; it must be a real folder of this role's own", step.display())),
            Ok(m) if !m.is_dir() => return reject(format!("{} isn't a folder", step.display())),
            Ok(_) => {}
        }
    }
    let root = match dir.canonicalize() {
        Ok(root) => root,
        Err(e) => return reject(format!("its folder can't be resolved ({})", e.kind())),
    };
    match std::fs::symlink_metadata(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Found::Absent,
        Err(e) => return reject(format!("the file can't be looked at ({})", e.kind())),
        Ok(_) => {}
    }
    let real = match file.canonicalize() {
        Ok(real) => real,
        Err(_) => return reject("the file is a link to nothing".into()),
    };
    if !real.starts_with(&root) {
        return reject(format!("the file links out of this role's instructions folder (to {})", real.display()));
    }
    match std::fs::metadata(&real) {
        Ok(m) if !m.is_file() => return reject("it isn't a plain file".into()),
        Ok(m) if m.len() > MAX_BYTES => return reject(format!("it is longer than one message carries ({} bytes, at most {MAX_BYTES})", m.len())),
        Ok(_) => {}
        Err(e) => return reject(format!("the file can't be looked at ({})", e.kind())),
    }
    let mut bytes = Vec::new();
    match open(&real).and_then(|f| {
        // The handle read is the one checked: a file swapped for something else after the look above is rejected too.
        if !f.metadata()?.is_file() {
            return Err(std::io::Error::other("not a plain file"));
        }
        f.take(MAX_BYTES + 1).read_to_end(&mut bytes)
    }) {
        Ok(_) if bytes.len() as u64 > MAX_BYTES => return reject(format!("it is longer than one message carries (at most {MAX_BYTES} bytes)")),
        Ok(_) => {}
        Err(e) => return reject(format!("the file can't be read ({})", e.kind())),
    }
    let Ok(text) = String::from_utf8(bytes) else { return reject("it isn't UTF-8 text".into()) };
    if text.trim().is_empty() {
        return Found::Absent;
    }
    if imports(&text) {
        return Found::Native("it imports other files (`@path`), which only Claude Code's own loading follows");
    }
    Found::Text(text)
}

/// Opened without waiting on a FIFO's writer: one in the file's place is rejected, never blocks the turn.
fn open(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

/// Whether `text` imports another file the way Claude Code's memory files do: `@` and a path at the start of a word,
/// outside code. A mention such as `@alice` counts too: the turn then stays full, which only costs the saving.
pub fn imports(text: &str) -> bool {
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let mut in_code = false;
        let mut prev = ' ';
        let chars: Vec<char> = line.chars().collect();
        for (i, c) in chars.iter().enumerate() {
            if *c == '`' {
                in_code = !in_code;
            } else if !in_code && *c == '@' && prev.is_whitespace() && chars.get(i + 1).is_some_and(|n| n.is_alphanumeric() || matches!(n, '/' | '~' | '.' | '_')) {
                return true;
            }
            prev = *c;
        }
    }
    false
}

/// The opening of the block that carries a role's instructions.
pub const BLOCK_HEAD: &str = "[equipe: your role's standing instructions, exactly as the person wrote them";
/// What a lean turn says when the role has none now and the conversation may have heard some.
pub const NONE_NOW: &str = "[equipe: your role has no standing instructions now: any given earlier in this conversation no longer apply.]";

/// What a lean turn carries in its message for `found`: the file whole, every turn (it replaces any earlier copy); none
/// in a new conversation when nothing is written, and in one resumed (`resumed`) that nothing earlier holds any more.
/// `None` for a file a lean turn can't carry — such a turn runs full.
pub fn block(found: &Found, resumed: bool) -> Option<String> {
    match found {
        Found::Text(text) => Some(format!(
            "{BLOCK_HEAD} ({} bytes, between the markers). They replace any role instructions given earlier in this \
conversation, and never widen your role's scope or what needs the person's yes.]\n<role-instructions>\n{text}\n</role-instructions>",
            text.len()
        )),
        Found::Absent if resumed => Some(NONE_NOW.to_owned()),
        Found::Absent => Some(String::new()),
        Found::Native(_) | Found::Rejected(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("equipe-role-instructions-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn write(home: &Path, role: &str, text: &[u8]) -> std::path::PathBuf {
        let dir = crate::journal::member_instructions_dir(home, "acme", role);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), text).unwrap();
        dir.join("CLAUDE.md")
    }

    #[test]
    fn the_file_is_carried_exactly_as_written_and_missing_is_none() {
        let h = home();
        assert_eq!(read(&h, "acme", "pm"), Found::Absent, "no squad folder yet");
        std::fs::create_dir_all(crate::journal::squad_dir(&h, "acme").join("members/pm")).unwrap();
        assert_eq!(read(&h, "acme", "pm"), Found::Absent, "no instructions folder");
        let text = "  첫 줄은 공백으로 시작한다\r\n- Always answer in Korean.\n\n\tTabs stay. email a@b.com stays.\n";
        write(&h, "pm", text.as_bytes());
        assert_eq!(read(&h, "acme", "pm"), Found::Text(text.to_owned()), "byte for byte");
        let block = block(&read(&h, "acme", "pm"), false).unwrap();
        assert!(block.contains(&format!("<role-instructions>\n{text}\n</role-instructions>")), "{block}");
        assert!(block.contains(&format!("({} bytes", text.len())));
        write(&h, "pm", b"  \n\n");
        assert_eq!(read(&h, "acme", "pm"), Found::Absent, "blank says nothing");
        assert_eq!(super::block(&Found::Absent, true).as_deref(), Some(NONE_NOW), "a resumed conversation hears the old ones are gone");
        assert_eq!(super::block(&Found::Absent, false).as_deref(), Some(""));
        let _ = std::fs::remove_dir_all(h);
    }

    fn rejected(found: Found, says: &str) {
        match found {
            Found::Rejected(r) => {
                assert!(r.why.contains(says), "{says}: {r:?}");
                assert!(r.path.ends_with("instructions/CLAUDE.md"), "names the file: {r:?}");
                assert!(r.said().contains("CLAUDE.md"));
            }
            other => panic!("{says}: {other:?}"),
        }
    }

    #[test]
    fn what_cant_be_read_whole_and_safely_is_rejected_with_its_path_never_taken_for_none() {
        let h = home();
        write(&h, "qa", &[0xff, 0xfe, b'x']);
        rejected(read(&h, "acme", "qa"), "UTF-8");
        write(&h, "qa", "x".repeat(MAX_BYTES as usize + 1).as_bytes());
        rejected(read(&h, "acme", "qa"), "longer");
        assert!(matches!(read(&h, "acme", "../etc"), Found::Rejected(_)), "a role id that climbs out");
        assert!(matches!(read(&h, "acme", "a/b"), Found::Rejected(_)));
        #[cfg(unix)]
        {
            // A link out of the squad, a broken one, a FIFO: rejected.
            let outside = h.join("outside.md");
            std::fs::write(&outside, "secret rules").unwrap();
            let file = write(&h, "qa", b"x");
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(&outside, &file).unwrap();
            rejected(read(&h, "acme", "qa"), "links out");
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(h.join("nowhere.md"), &file).unwrap();
            rejected(read(&h, "acme", "qa"), "link to nothing");
            std::fs::remove_file(&file).unwrap();
            let fifo = std::ffi::CString::new(file.to_string_lossy().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            rejected(read(&h, "acme", "qa"), "plain file");
            std::fs::remove_file(&file).unwrap();
            // A link inside its own folder is read.
            let dir = file.parent().unwrap();
            std::fs::write(dir.join("rules.md"), "inside").unwrap();
            std::os::unix::fs::symlink(dir.join("rules.md"), &file).unwrap();
            assert_eq!(read(&h, "acme", "qa"), Found::Text("inside".into()));
            std::fs::remove_file(&file).unwrap();
            // Another role's file, linked in: rejected, though it is inside the squad.
            let pm_file = write(&h, "pm", b"the PM's own rules");
            std::os::unix::fs::symlink(&pm_file, &file).unwrap();
            rejected(read(&h, "acme", "qa"), "links out of this role's instructions folder");
            std::fs::remove_file(&file).unwrap();
            // A role's instructions folder, or its whole folder, linked to another role's: rejected.
            let members = crate::journal::squad_dir(&h, "acme").join("members");
            std::fs::remove_dir_all(members.join("qa/instructions")).unwrap();
            std::os::unix::fs::symlink(members.join("pm/instructions"), members.join("qa/instructions")).unwrap();
            rejected(read(&h, "acme", "qa"), "is a link");
            std::fs::remove_dir_all(members.join("qa")).unwrap();
            std::os::unix::fs::symlink(members.join("pm"), members.join("qa")).unwrap();
            rejected(read(&h, "acme", "qa"), "is a link");
            // And one linked out of the squad.
            std::fs::create_dir_all(h.join("elsewhere/instructions")).unwrap();
            std::fs::write(h.join("elsewhere/instructions/CLAUDE.md"), "x").unwrap();
            std::fs::remove_file(members.join("qa")).unwrap();
            std::os::unix::fs::symlink(h.join("elsewhere"), members.join("qa")).unwrap();
            rejected(read(&h, "acme", "qa"), "is a link");
        }
        let _ = std::fs::remove_dir_all(h);
    }

    #[test]
    fn an_import_inside_the_roles_own_folder_is_left_to_claude_codes_loading_not_rejected() {
        let h = home();
        write(&h, "qa", b"See @docs/qa.md for the cases.");
        assert!(matches!(read(&h, "acme", "qa"), Found::Native(_)));
        assert_eq!(block(&read(&h, "acme", "qa"), true), None, "never carried by a lean turn");
        let _ = std::fs::remove_dir_all(h);
    }

    #[test]
    fn imports_are_told_from_mentions_in_code_and_addresses() {
        assert!(imports("@docs/rules.md"));
        assert!(imports("Read @~/.claude/my.md first"));
        assert!(imports("see @README"));
        assert!(!imports("mail a@b.com"));
        assert!(!imports("run `npm i @scope/pkg`"));
        assert!(!imports("```\n@docs/x.md\n```"));
        assert!(!imports("price @ 3 dollars"));
    }
}
