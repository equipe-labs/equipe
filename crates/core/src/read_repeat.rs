//! A text file a member already read, not read again while it is unchanged.
//! What `Read` returned stays in Claude Code's context for the rest of the
//! conversation, so reading the same range of the same bytes again only adds
//! it a second time. The same `PreToolUse` hook as [`crate::image_repeat`]
//! (`equipe hook --images <dir>`) answers for files that aren't images: a
//! refusal for an exact repeat.
//!
//! - What is remembered: one marker file per read, named by the SHA-256 of the
//!   canonical path, the range asked for (`offset`, `limit`, `pages`), the
//!   file's own bytes and its modification time, in a folder per session and
//!   agent (named by the SHA-256 of both) under the lane's temporary folder, so
//!   it goes with the lane ([`crate::disk::clear_lane_tmp`]). A file changed by
//!   anything (an edit, a command) has other bytes and is read; so is one only
//!   touched (a formatter that wrote the same bytes), since Claude Code's `Edit`
//!   then asks for a fresh `Read`. Another range of it is another read. One file per read, not one per
//!   session: Claude Code asks about parallel reads at once, and no ask can
//!   undo another's.
//! - Per agent: a subagent shares its parent's session id but starts with an
//!   empty context, so each `agent_id` (and the main conversation, which has
//!   none) keeps its own reads.
//! - Never in the way: the second ask in a row for the same read goes through.
//!   A conversation that was compacted may no longer hold it, and a member that
//!   really needs it again must be able to get it. Small files are let through
//!   (a refusal costs a model round trip, more than they would), and so are big
//!   ones (the hook must stay quick). A whole-file read of a file over Claude
//!   Code's own read limit is let through too: that `Read` fails, and the hook
//!   runs before it, so it must not be remembered as read.
//! - Fails open: a file that can't be read, isn't a plain file, an id that
//!   isn't a name, a state folder that can't be written, input that isn't
//!   understood: the read goes on as it would have.
//! - Counted: each refusal adds a line to the session's count file, and the
//!   total goes in the log when the lane's folder is cleared ([`saved`]).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::image_repeat::{MATCHER, is_image, sha};

/// Where, under a lane's temporary folder, the sessions' state is kept.
pub const STATE_DIR: &str = ".equipe-reads";

/// A file smaller than this is let through: refusing it costs a model round
/// trip, more than reading it again.
const MIN_BYTES: u64 = 2048;

/// A file bigger than this is let through unhashed: the hook must stay quick.
const MAX_BYTES: u64 = 10 * 1024 * 1024;

/// A read with no range (`offset`, `limit`, `pages`) of a file bigger than
/// this is let through unremembered: Claude Code's `Read` refuses such a file
/// (256 KiB) after this hook has run, so nothing reached the context.
const UNRANGED_MAX_BYTES: u64 = 256 * 1024;

const SEEN: &str = "seen";
const WARNED: &str = "warned";

/// What the member is told when it reads again what it already read.
pub const REPEAT_REFUSED: &str = "You already read this file with the same range earlier in this conversation, and \
it has not changed since; that content is still in your context. Look back at it instead. Only if you truly can't \
see it any more (the conversation was compacted), read it again: the next read goes through.";

/// A session or agent id usable in a file name, or `None` for anything that could leave the folder.
fn name(id: &str) -> Option<&str> {
    let ok = !id.is_empty() && id.len() <= 100 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then_some(id)
}

/// The hook's answer for one call (Claude Code's JSON on stdin): a refusal when
/// this agent of this session already read this range of these bytes, else
/// `None` — never an approval.
pub fn answer(call: &Value, dir: &Path) -> Option<Value> {
    if call.get("tool_name").and_then(Value::as_str)? != MATCHER {
        return None;
    }
    let session = name(call.get("session_id").and_then(Value::as_str)?)?;
    let agent = match call.get("agent_id") {
        None | Some(Value::Null) => None,
        Some(id) => Some(name(id.as_str()?)?),
    };
    let input = call.get("tool_input")?;
    let path = input.get("file_path").and_then(Value::as_str)?;
    let cwd = call.get("cwd").and_then(Value::as_str).map(PathBuf::from);
    let path = match (Path::new(path).is_absolute(), cwd) {
        (true, _) => PathBuf::from(path),
        (false, Some(cwd)) => cwd.join(path),
        (false, None) => return None,
    };
    if is_image(&path) {
        return None;
    }
    let ranged = ["offset", "limit", "pages"].iter().any(|k| input.get(*k).is_some_and(|v| !v.is_null()));
    let meta = std::fs::metadata(&path).ok()?;
    let max = if ranged { MAX_BYTES } else { UNRANGED_MAX_BYTES };
    if !meta.is_file() || !(MIN_BYTES..=max).contains(&meta.len()) {
        return None;
    }
    let content = sha(&std::fs::read(&path).ok()?);
    let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default();
    let path = path.canonicalize().unwrap_or(path);
    let range = |k: &str| input.get(k).map_or_else(|| "null".to_owned(), Value::to_string);
    let key = sha(
        format!("{}\0{}\0{}\0{}\0{content}\0{}.{}", path.to_string_lossy(), range("offset"), range("limit"), range("pages"), modified.as_secs(), modified.subsec_nanos())
            .as_bytes(),
    );
    let scope = dir.join(STATE_DIR).join(scope_name(session, agent));
    if repeated(&scope.join(key))? {
        count(&scope);
        return Some(json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": REPEAT_REFUSED } }));
    }
    None
}

/// The folder name of one conversation's reads: the SHA-256 of the session id
/// and the agent (`None` for the main conversation), framed as JSON so no two
/// pairs share it, a subagent called `main` included.
fn scope_name(session: &str, agent: Option<&str>) -> String {
    sha(json!([session, agent.is_some(), agent.unwrap_or_default()]).to_string().as_bytes())
}

/// Whether the read whose marker is `marker` should be refused, and the marker
/// after: a first sight is remembered, a second refused once (marked warned),
/// and the ask after that goes through and is remembered as seen again.
/// `None` when the state can't be kept.
fn repeated(marker: &Path) -> Option<bool> {
    let refuse = std::fs::read_to_string(marker).is_ok_and(|s| s.trim() == SEEN);
    std::fs::create_dir_all(marker.parent()?).ok()?;
    std::fs::write(marker, if refuse { WARNED } else { SEEN }).ok()?;
    Some(refuse)
}

fn count(scope: &Path) {
    let mut name = scope.as_os_str().to_owned();
    name.push(".blocked");
    if let Ok(mut out) = std::fs::OpenOptions::new().create(true).append(true).open(name) {
        let _ = out.write_all(b"1\n");
    }
}

/// How many repeated reads the lane folder `dir` saved, over all its sessions'
/// agents, as a line for the log; `None` when there were none.
pub fn saved(dir: &Path) -> Option<String> {
    let mut blocked = 0usize;
    let mut scopes = 0usize;
    for entry in std::fs::read_dir(dir.join(STATE_DIR)).ok()?.flatten() {
        if entry.file_name().to_string_lossy().ends_with(".blocked") {
            blocked += std::fs::read_to_string(entry.path()).map_or(0, |s| s.lines().count());
            scopes += 1;
        }
    }
    (blocked > 0).then(|| format!("saved {blocked} repeated file read{} in {scopes} conversation{}", if blocked == 1 { "" } else { "s" }, if scopes == 1 { "" } else { "s" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("equipe-read-repeat-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A text file of `len` bytes of `fill`.
    fn text(dir: &Path, name: &str, fill: u8, len: usize) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![fill; len]).unwrap();
        path
    }

    fn call(session: &str, input: Value) -> Value {
        json!({ "session_id": session, "tool_name": "Read", "tool_input": input, "cwd": "/" })
    }

    fn read(session: &str, file: &Path) -> Value {
        call(session, json!({ "file_path": file }))
    }

    fn denied(answer: Option<Value>) -> bool {
        answer.is_some_and(|a| a["hookSpecificOutput"]["permissionDecision"] == "deny" && a["hookSpecificOutput"]["permissionDecisionReason"] == REPEAT_REFUSED)
    }

    #[test]
    fn the_first_read_goes_through_an_exact_repeat_is_refused_and_the_next_ask_goes_through() {
        let dir = scratch("repeat");
        let file = text(&dir, "a.rs", b'a', 4096);
        assert!(answer(&read("s1", &file), &dir).is_none(), "the first read");
        assert!(denied(answer(&read("s1", &file), &dir)), "the same bytes again");
        assert!(answer(&read("s1", &file), &dir).is_none(), "asked again at once: a compacted conversation may have lost it");
        assert!(denied(answer(&read("s1", &file), &dir)), "then refused again");
        assert_eq!(saved(&dir).unwrap(), "saved 2 repeated file reads in 1 conversation");
    }

    #[test]
    fn each_range_is_its_own_read() {
        let dir = scratch("ranges");
        let file = text(&dir, "a.pdf", b'a', 4096);
        let slices = [
            json!({ "file_path": file }),
            json!({ "file_path": file, "offset": 10 }),
            json!({ "file_path": file, "offset": 10, "limit": 20 }),
            json!({ "file_path": file, "limit": 20 }),
            json!({ "file_path": file, "pages": "1-3" }),
            json!({ "file_path": file, "pages": "4" }),
        ];
        for input in &slices {
            assert!(answer(&call("s1", input.clone()), &dir).is_none(), "first read of {input}");
        }
        for input in &slices {
            assert!(denied(answer(&call("s1", input.clone()), &dir)), "exact repeat of {input}");
        }
    }

    #[test]
    fn a_changed_file_is_read_at_once_even_at_the_same_length() {
        let dir = scratch("changed");
        // One modification time throughout: only the bytes change.
        let write = |fill| {
            let file = text(&dir, "a.md", fill, 4096);
            std::fs::File::options().write(true).open(&file).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)).unwrap();
            file
        };
        let file = write(b'a');
        assert!(answer(&read("s1", &file), &dir).is_none());
        write(b'b');
        assert!(answer(&read("s1", &file), &dir).is_none(), "other bytes, same length");
        assert!(denied(answer(&read("s1", &file), &dir)));
        write(b'a');
        assert!(denied(answer(&read("s1", &file), &dir)), "back to bytes and time already read");
        text(&dir, "a.md", b'a', 4096);
        assert!(answer(&read("s1", &file), &dir).is_none(), "the same bytes written again at another time");
    }

    #[test]
    fn each_agent_and_session_keeps_its_own_reads() {
        let dir = scratch("agents");
        let file = text(&dir, "a.ts", b'a', 4096);
        let by = |agent: &str| json!({ "session_id": "s1", "agent_id": agent, "tool_name": "Read", "tool_input": { "file_path": file }, "cwd": "/" });
        assert!(answer(&read("s1", &file), &dir).is_none(), "the main conversation reads it");
        assert!(answer(&by("sub-1"), &dir).is_none(), "a subagent starts with an empty context");
        assert!(answer(&by("sub-2"), &dir).is_none(), "and so does another");
        assert!(denied(answer(&by("sub-1"), &dir)), "the same subagent again");
        assert!(denied(answer(&read("s1", &file), &dir)), "the main conversation again");
        assert!(answer(&read("s2", &file), &dir).is_none(), "another session has not seen it");
        assert_eq!(saved(&dir).unwrap(), "saved 2 repeated file reads in 2 conversations");
    }

    #[test]
    fn images_small_and_big_files_are_always_read() {
        let dir = scratch("skipped");
        let files = [
            text(&dir, "a.png", b'a', 4096),
            text(&dir, "a.JPEG", b'a', 4096),
            text(&dir, "a.WebP", b'a', 4096),
            text(&dir, "small.txt", b'a', usize::try_from(MIN_BYTES).unwrap() - 1),
            text(&dir, "big.txt", b'a', usize::try_from(MAX_BYTES).unwrap() + 1),
        ];
        for file in &files {
            for _ in 0..3 {
                assert!(answer(&read("s1", file), &dir).is_none(), "{}", file.display());
            }
        }
        let edge = text(&dir, "edge.txt", b'a', usize::try_from(MIN_BYTES).unwrap());
        assert!(answer(&read("s1", &edge), &dir).is_none());
        assert!(denied(answer(&read("s1", &edge), &dir)), "exactly the smallest size counted");
        assert_eq!(saved(&dir).unwrap(), "saved 1 repeated file read in 1 conversation");
    }

    #[test]
    fn a_whole_file_read_over_claude_codes_limit_is_let_through_and_a_slice_of_it_is_counted() {
        let dir = scratch("unranged");
        let file = text(&dir, "big.log", b'a', 300 * 1024);
        for _ in 0..3 {
            assert!(answer(&read("s1", &file), &dir).is_none(), "Read itself refuses it: never remembered as read");
        }
        let slice = call("s1", json!({ "file_path": file, "offset": 1, "limit": 50 }));
        assert!(answer(&slice, &dir).is_none(), "the first read of a slice");
        assert!(denied(answer(&slice, &dir)), "the same slice again");
        let edge = text(&dir, "edge.log", b'a', usize::try_from(UNRANGED_MAX_BYTES).unwrap());
        assert!(answer(&read("s1", &edge), &dir).is_none());
        assert!(denied(answer(&read("s1", &edge), &dir)), "exactly Claude Code's limit is still read whole");
    }

    #[test]
    fn a_touched_file_with_the_same_bytes_is_read_at_once() {
        let dir = scratch("touched");
        let file = text(&dir, "a.rs", b'a', 4096);
        let at = |secs| std::fs::File::options().write(true).open(&file).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
        at(1_700_000_000);
        assert!(answer(&read("s1", &file), &dir).is_none());
        at(1_700_000_060);
        assert!(answer(&read("s1", &file), &dir).is_none(), "a formatter rewrote the same bytes: Edit asks for a fresh Read");
        assert!(denied(answer(&read("s1", &file), &dir)), "then an exact repeat again");
    }

    #[test]
    fn no_two_conversations_share_a_folder() {
        let dir = scratch("scopes");
        let file = text(&dir, "a.rs", b'a', 4096);
        let by = |session: &str, agent: Option<&str>| {
            let mut c = read(session, &file);
            if let Some(agent) = agent {
                c["agent_id"] = json!(agent);
            }
            c
        };
        assert!(answer(&by("a--b", Some("c")), &dir).is_none());
        assert!(answer(&by("a", Some("b--c")), &dir).is_none(), "the same name joined with dashes is another conversation");
        assert!(answer(&by("s1", None), &dir).is_none());
        assert!(answer(&by("s1", Some("main")), &dir).is_none(), "a subagent called main is not the main conversation");
        assert_ne!(scope_name("a--b", Some("c")), scope_name("a", Some("b--c")));
        assert_ne!(scope_name("s1", None), scope_name("s1", Some("main")));
        assert_ne!(scope_name("s1", None), scope_name("s1", Some("")));
    }

    #[test]
    fn errors_let_the_read_through() {
        let dir = scratch("errors");
        let file = text(&dir, "a.txt", b'a', 4096);
        let twice = |c: &Value, d: &Path| (0..2).all(|_| answer(c, d).is_none());
        assert!(twice(&read("s1", &dir.join("missing.txt")), &dir), "a file that isn't there");
        assert!(twice(&read("s1", &dir), &dir), "a folder");
        assert!(twice(&read("../x", &file), &dir), "a session id that is not a name");
        let bad_agent = json!({ "session_id": "s1", "agent_id": "../x", "tool_name": "Read", "tool_input": { "file_path": file }, "cwd": "/" });
        assert!(twice(&bad_agent, &dir), "an agent id that is not a name");
        assert!(twice(&json!({ "tool_name": "Read" }), &dir), "no input");
        assert!(twice(&json!({ "tool_name": "Read", "tool_input": { "file_path": file } }), &dir), "no session");
        assert!(twice(&json!({ "session_id": "s1", "tool_name": "Read", "tool_input": { "file_path": "a.txt" } }), &dir), "a relative path with no cwd");
        assert!(twice(&json!({ "session_id": "s1", "tool_name": "Edit", "tool_input": { "file_path": file } }), &dir), "another tool");
        // A state folder that can't be made: a file stands where it should be.
        let blocked = scratch("errors-state");
        std::fs::write(blocked.join(STATE_DIR), b"in the way").unwrap();
        assert!(twice(&read("s1", &file), &blocked), "nothing is remembered, nothing refused");
        assert!(saved(&dir).is_none());
    }

    #[test]
    fn a_relative_path_is_the_same_file_as_its_canonical_one() {
        let dir = scratch("relative");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let file = text(&dir.join("src"), "lib.rs", b'a', 4096);
        // The temporary folder may stand behind a link (macOS's /var): the cwd as given, the path resolved.
        let relative = json!({ "session_id": "s1", "tool_name": "Read", "tool_input": { "file_path": "./src/lib.rs" }, "cwd": dir });
        assert!(answer(&relative, &dir).is_none());
        assert!(denied(answer(&read("s1", &file.canonicalize().unwrap()), &dir)));
    }
}
