//! `equipe hook --images <dir>`, the one `PreToolUse` hook Claude Code runs
//! before each `Read`: it answers for a repeated image and for a repeated
//! unchanged text file alike, in one process.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_equipe");

fn hook(dir: &Path, file: &Path) -> String {
    let call = serde_json::json!({ "session_id": "s1", "tool_name": "Read", "tool_input": { "file_path": file }, "cwd": "/" });
    let mut child = Command::new(BIN).args(["hook", "--images"]).arg(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(call.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

fn denied(answer: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(answer).is_ok_and(|a| a["hookSpecificOutput"]["permissionDecision"] == "deny")
}

#[test]
fn the_images_hook_refuses_a_repeated_image_and_a_repeated_text_file() {
    let dir = std::env::temp_dir().join(format!("equipe-hook-images-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let shot: PathBuf = dir.join("a.png");
    std::fs::write(&shot, b"pixels").unwrap();
    let text = dir.join("a.rs");
    std::fs::write(&text, vec![b'a'; 4096]).unwrap();
    for file in [&shot, &text] {
        assert!(hook(&dir, file).trim().is_empty(), "the first read of {}", file.display());
        assert!(denied(&hook(&dir, file)), "the repeat of {}", file.display());
    }
    let _ = std::fs::remove_dir_all(&dir);
}
