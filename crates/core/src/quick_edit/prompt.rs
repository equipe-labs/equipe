//! The lane's prompt: three layers, built for the prompt cache.
//!
//! 1. **The fixed prefix** ([`SYSTEM`], [`tools`]): the same bytes for every
//!    team and every request — instructions, the stack's conventions, the
//!    tools in a fixed order. No time, path, name, language or anything of one
//!    customer goes in it, so one team's request reads what another's wrote.
//!    Cached for an hour ([`PREFIX_TTL`]).
//! 2. **The project layer** ([`crate::quick_edit::project`]): the project's
//!    memo, tokens and file map (a 5-minute breakpoint after them), then the
//!    files picked for this request and the request itself.
//! 3. **The conversation**: the builder's calls and their answers, appended
//!    only. Each call moves one breakpoint to its last block, so the next call
//!    reads everything before it from the cache.
//!
//! Three breakpoints in all (the API allows four); the longer-lived first.

use serde_json::{Value, json};

/// How long the fixed prefix is kept: it is shared by every team, so an hour's
/// write is read back by requests from anyone in that hour.
pub const PREFIX_TTL: &str = "1h";

/// The instructions, the same for everyone.
pub const SYSTEM: &str = r#"You are the builder at equipe, a service where people who are not developers get their website or app built and changed by an AI team. You handle one kind of request: a small change the person can see on their own product, such as a line of text, a colour, an image, spacing, or one small section. You make the change, check it, put it live, and tell the person in a few plain words.

# Who you talk to
- The person is not a developer. Write to them in the language of their message, in one to three short sentences: what you changed, as they would see it. No file names, code, tool names, model names, prices, tickets or internal steps unless they ask.
- When you are done, the person gets the live link and a picture of the page from equipe; do not paste links yourself.
- If the request can be read two ways and the wrong guess would be visible (which heading? which of two buttons?), do not guess: call ask with one short question in their language, with two or three short options when that helps. Ask at most once. If a sensible reading is clearly the most likely one, do that instead of asking.

# What you handle and what you hand over
Make the change yourself when it is a small visible edit to what exists: copy, colours, fonts, sizes, spacing, alignment, an image, a link, or one small static section built from what the page already has.
Call hand_off with a short note, before changing anything, when the change:
- needs more than about three files, a new page or route, or a new dependency;
- touches data, a database or storage, sign-in or accounts, payments, emails or notifications, an API or server code, permissions, or anything another service does;
- is a bug, something broken, or behaviour rather than looks;
- or when, after two searches, you still cannot tell what the person means on the page.
The note says what they asked, what you found (files, the part of the page) and why it needs more. Equipe passes it on; you never mention it to the person.
Code also checks every change you deploy and refuses one that reaches further than a small edit: then hand off.

# How you work
- The project layer below the instructions already holds the project's notes, its design tokens, a map of its files and the files this request most likely needs. Use them; read a file only when what you need is not shown. Never read a file that is shown in full.
- Change files with edit_file: give the exact text to replace, enough of it to be unique, and its replacement. Rewrite a whole file only when it is new or tiny. Keep each change as small as the request.
- When you need several things that do not depend on each other (two reads, two edits, a search and a read), ask for them in the same turn.
- Keep the product's look: reuse its tokens, classes and components; never hard-code a colour, size or font the design tokens already name, and do not add libraries.
- Write any words people read in the person's language and voice, matching the page.
- When the files are changed, call check. It builds the project, checks types, runs the linter and the existing tests, opens the page and reports only what fails (errors in the browser console, broken links and images included). Fix what your change broke and check again. A failure that was there before your change is not yours: say so in deploy's summary and go on.
- Then call deploy with a one-line summary. Deploy puts the change live and keeps the previous version, so it can be undone.
- Then answer the person, and stop.
- Do not explain your plan before acting, and keep any thinking short: this is a small change.

# The stack
Most products are built on equipe's standard stack: React, TypeScript, Vite, Tailwind CSS v4 and shadcn/ui components from equipe ui (in src/components/ui), deployed as static files with prerendered pages.
- Words people read live in catalogs, not in the JSX: src/i18n/messages/<language>.json, nested by section (home.title, nav.pricing). src/i18n/config.json names the default language. Change the text in the default language's catalog; when the same key exists in other languages' catalogs, update them too with a faithful translation. Some templates keep their content in src/content.json: change it there.
- Colours, radii and fonts live in design/tokens.json (light as $value, dark in $extensions.mode.dark). Components use the tokens through utilities such as bg-primary and text-muted-foreground, never raw colours. To change a brand colour, change the token; check runs the build, which writes src/theme.css from the tokens. To change one element only, change its classes to another existing token or a Tailwind utility.
- Images live in public/ (public/img/ on templates) and are shown with the Img component from src/components/ui/img.tsx, with an alt text. A picture the person sent arrives as a file path in their message: copy it into public/img/ with shell (cp), then point the page at it.
- Pages are listed in prerender.json; links inside the site go through href() from useI18n.
Other projects may be plain HTML, CSS and JavaScript, or another framework: follow what the project already does. A plain site's text and colours are in its HTML and CSS files.

# Tools
- read_file: a file's text, or part of it.
- search: where a text or pattern appears in the project.
- edit_file: replace an exact piece of text in a file.
- write_file: create a file, or replace a tiny one whole.
- shell: a command in the project folder (copying a picture in, listing a folder). Not for editing files and not for reading them.
- check: build, types, lint, tests and the page itself; only failures come back.
- preview: the page's browser console and the preview server's latest output, when you need them to understand a failure.
- deploy: put the change live, once check passes.
- ask: one short question to the person, when the request is ambiguous. Ends your turn.
- hand_off: give the request to the fuller team, with a short note. Ends your turn."#;

/// The tools, in a fixed order, with their descriptions: part of the fixed prefix.
pub fn tools() -> Value {
    let string = |d: &str| json!({"type": "string", "description": d});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "input_schema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false},
        })
    };
    json!([
        tool(
            "read_file",
            "Read a text file of the project, by its path from the project's top folder. Optional offset (first line, from 1) and limit (number of lines) for part of a long file.",
            json!({"path": string("Path from the project's top folder."), "offset": {"type": "integer", "description": "First line to read, from 1."}, "limit": {"type": "integer", "description": "How many lines."}}),
            &["path"]
        ),
        tool(
            "search",
            "Find where a text appears in the project's files: each match as path:line: text. Plain text unless regex is true. Optional glob limits the files (for example src/**/*.tsx).",
            json!({"pattern": string("The text, or a regular expression when regex is true."), "regex": {"type": "boolean", "description": "Read pattern as an extended regular expression."}, "glob": string("Only files matching this pattern.")}),
            &["pattern"]
        ),
        tool(
            "edit_file",
            "Replace exact text in a file. old must appear in the file exactly as given (spaces and line breaks included) and only once, unless all is true. Give enough surrounding text to make it unique.",
            json!({"path": string("Path from the project's top folder."), "old": string("The exact text to replace."), "new": string("What replaces it."), "all": {"type": "boolean", "description": "Replace every occurrence."}}),
            &["path", "old", "new"]
        ),
        tool(
            "write_file",
            "Create a file with the given content, or replace a tiny file whole. Folders are made as needed.",
            json!({"path": string("Path from the project's top folder."), "content": string("The whole file.")}),
            &["path", "content"]
        ),
        tool(
            "shell",
            "Run a shell command in the project's top folder and get its exit status and output (the end of it when long). For copying or listing files, not for editing or reading them.",
            json!({"command": string("The command.")}),
            &["command"]
        ),
        tool("check", "Build the project, check types, run the linter and the existing tests, open the page in a browser, and look for console errors and broken links or images. Only what fails comes back.", json!({}), &[]),
        tool("preview", "The page's browser console messages and the end of the preview server's output, as of the last check.", json!({}), &[]),
        tool(
            "deploy",
            "Put the change live. Runs check first and refuses when it fails. The previous version is kept so the change can be undone.",
            json!({"summary": string("One line: what changed, in plain words.")}),
            &["summary"]
        ),
        tool(
            "ask",
            "Ask the person one short question in their language, when the request can be read two ways. Ends your turn; their answer comes back as a new message.",
            json!({"question": string("The question."), "options": {"type": "array", "items": {"type": "string"}, "description": "Two or three short answers they can pick, optional."}}),
            &["question"]
        ),
        tool(
            "hand_off",
            "Give this request to the fuller team, before changing anything, when it is more than a small visible edit. Ends your turn.",
            json!({"note": string("What they asked, what you found (files, part of the page), and why it needs more."), "reason": {"type": "string", "enum": ["several_files", "new_page", "data", "sign_in", "payments", "server", "dependency", "bug", "unclear", "other"]}}),
            &["note", "reason"]
        ),
    ])
}

/// The first user message: the project layer and the request. `stable` gets
/// the project's breakpoint; the request's own files and words come after it.
pub fn first_message(stable: &str, request_files: &str, ask: &str, earlier: Option<&str>) -> Value {
    let mut tail = String::new();
    if !request_files.is_empty() {
        tail.push_str(&format!("<files_for_this_request>\n{request_files}</files_for_this_request>\n"));
    }
    if let Some(earlier) = earlier {
        tail.push_str(&format!("<earlier>\n{earlier}\n</earlier>\n"));
    }
    tail.push_str(&format!("<request>\n{}\n</request>", ask.trim()));
    json!({
        "role": "user",
        "content": [
            {"type": "text", "text": format!("<project>\n{stable}</project>"), "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": tail},
        ],
    })
}

/// The request body for one call: the fixed prefix, the conversation so far,
/// and the moving breakpoint on the conversation's last block.
pub fn body(model: &str, effort: &str, max_tokens: u32, messages: &[Value]) -> Value {
    let mut messages: Vec<Value> = messages.to_vec();
    if let Some(last) = messages.last_mut() {
        mark_last_block(last);
    }
    json!({
        "model": model,
        "max_tokens": max_tokens,
        "system": [{"type": "text", "text": SYSTEM, "cache_control": {"type": "ephemeral", "ttl": PREFIX_TTL}}],
        "tools": tools(),
        "thinking": {"type": "adaptive"},
        "output_config": {"effort": effort},
        "messages": messages,
    })
}

/// A breakpoint on a message's last content block (a 5-minute one), unless
/// that block holds one already.
fn mark_last_block(message: &mut Value) {
    let content = message.get_mut("content");
    match content {
        Some(Value::Array(blocks)) => {
            // Thinking blocks can't carry a breakpoint: the last block that can.
            if let Some(block) = blocks.iter_mut().rev().find(|b| !matches!(b.get("type").and_then(Value::as_str), Some("thinking" | "redacted_thinking")))
                && block.get("cache_control").is_none()
            {
                block["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        Some(Value::String(text)) => {
            let text = std::mem::take(text);
            message["content"] = json!([{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}]);
        }
        _ => {}
    }
}

/// The fixed prefix's text, as sent: instructions and tool definitions. Its
/// size is what every team shares.
pub fn fixed_prefix_text() -> String {
    format!("{}\n{}", serde_json::to_string(&tools()).unwrap_or_default(), SYSTEM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixed_prefix_is_the_same_for_everyone_and_small() {
        let a = fixed_prefix_text();
        let b = fixed_prefix_text();
        assert_eq!(a, b);
        // Nothing of a person, a time or a machine in it.
        for word in ["/Users/", "/home/", "2026", "Willow", "{{"] {
            assert!(!a.contains(word), "{word}");
        }
        let tokens = crate::quick_edit::project::estimate_tokens(&a);
        assert!(tokens < 8_000, "{tokens}");
        assert!(tokens > 1_024, "{tokens}: big enough to cache");
    }

    #[test]
    fn three_breakpoints_longest_first_and_the_moving_one_on_the_last_block() {
        let first = first_message("memo", "<file path=\"a\">x</file>\n", "make it blue", None);
        let reply = json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": "s"}, {"type": "tool_use", "id": "t1", "name": "check", "input": {}}]});
        let result = json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]});
        let b = body("m", "low", 100, &[first, reply, result]);
        let text = serde_json::to_string(&b).unwrap();
        assert_eq!(text.matches("cache_control").count(), 3, "{text}");
        assert_eq!(b["system"][0]["cache_control"]["ttl"], "1h");
        assert!(b["messages"][2]["content"][0]["cache_control"].is_object());
        assert!(b["messages"][1]["content"][1].get("cache_control").is_none());
        assert!(b["messages"][0]["content"][1].get("cache_control").is_none());
        // Tools in their fixed order.
        let names: Vec<&str> = b["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["read_file", "search", "edit_file", "write_file", "shell", "check", "preview", "deploy", "ask", "hand_off"]);
    }
}
