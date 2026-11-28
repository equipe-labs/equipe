//! Build ahead while the person is asked: the way a squad that runs on its own
//! for a non-developer works when something only the person can give is
//! missing — an outside account (Stripe, PayPal, a calendar, a social
//! account), a fact (prices, hours, a name), a decision, photos.
//!
//! Seen in production: a hosted team's frontend engineer checked that the
//! business had not connected Stripe yet and put its whole "let players pay
//! when they book" ticket down as waiting, with nothing built ("once it's
//! connected I'll set the prices, add the checkout, test and redeploy"); the
//! PM had even written "if it's still not ready, hand it back". The founder
//! had to say by hand that Stripe was not a blocker.
//!
//! Now:
//! - every member of such a squad is told the rule ([`RULE`]): ask once,
//!   right away; build everything else, the waiting piece behind its switch
//!   or a marked placeholder; finish it the moment it arrives, check it, and
//!   tell the person in one line;
//! - `block_on_person` for connecting an outside business account is refused
//!   where the squad has equipe's platform tools, which carry `ask_to_connect`
//!   (one Connect card) and switch the payment step on before it is connected
//!   ([`account_ask`]);
//! - a fact card the PM put to the person, once answered, comes back to the
//!   PM with the members working on placeholders for facts, so each swaps
//!   them at once ([`placeholders_line`]).
//!
//! Pure rules, tested here; the runtime applies them (`runtime.rs`
//! `block_on_person`, `runtime/decide.rs`).

use equipe_protocol::TicketId;

/// `text` cut to `max` characters, with an ellipsis when cut.
fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max { text.to_owned() } else { format!("{}…", text.chars().take(max).collect::<String>().trim_end()) }
}

/// The rule every member of a squad that runs on its own is given.
pub const RULE: &str = "Build ahead while the person is asked. When work needs something only the person can give — an \
outside account (payments, a calendar, a social account), a sign-in, a decision, a fact (prices, hours, a name), photos — \
never stop the work for it and never wait idle: (1) ask once, right away — an account with `ask_to_connect` where you have \
it, a fact or a choice only they can make with an open `ask_decision` question — and never ask again for what is already \
asked, nor write \"tell us when it's done\"; (2) build everything else now, the waiting piece in behind its switch (the \
payment step with `enable_payments` and the ready-made checkout, which says \"opens soon\" until they connect) or as a \
plausible placeholder marked in the code (`data-placeholder`, `TODO(person)`), never a visible \"[placeholder]\"; (3) the \
moment it arrives — equipe's note that it is connected, or their answer — finish the waiting piece at once, check it \
yourself, and tell the person in one line with the link: \"Stripe is connected: bookings now take payment. Here is the live \
page.\" Put a ticket down for the person only when the missing input truly gates everything on it.";

/// …and the PM, who writes the tickets and hands the answers on.
pub const RULE_PM: &str = "Never write a ticket that waits for the person (\"wait until they connect Stripe\", \"if it isn't \
ready, hand it back\"): write it to build the whole thing now, the missing piece behind its switch or a marked placeholder. \
When the person answers a fact card, hand each member on placeholders what they said, at once, so they swap them.";

/// Google sign-in and calendars for the product, built as the product's own
/// app in the person's own Google account by the platform's `google_setup`
/// (equipe-cloud docs/managed-google.md, 2026-11-28). The person sees at most
/// one Connect card, one sign-in and the line that it is live.
pub const GOOGLE: &str = "Google sign-in or Google Calendar for the product (signing in with Google, visitors' calendars, \
sending invites), where you have `google_setup`: after the product's first deploy (before it the app doesn't exist), run \
`google_setup` {app, features} and do exactly what its answer says, calling it again after each step until it says `live`. `needs_grant`: one `ask_to_connect` card, key \"google_build\", then \
wait for the note that it is connected. `needs_domain`: one plain line offering one domain with its price. `waiting`: call it \
again in a few minutes. `browser`: `show_my_browser` once at its sign-in address for the person to sign in, then every console \
click is yours, the secret only through DOWNLOAD JSON and `set_auth_client` {from_downloads: true}, then `google_setup` \
{submitted: true}. `live`: tell the person \"Google sign-in is live on <domain>\" with a screenshot of its consent screen. For \
visitors' calendars, `calendar` {app, enable: true} as well. The calendar is the Google account the person signs in with on \
the Connect card: never ask which email or account to use. Never hand-roll OAuth, keep tokens, type a password or read a \
secret. Never ask the person for a Cloud project, a client id, a secret, scopes or a domain proof, and don't bring up Google's \
review or \"unverified\" unless they ask; then: \"Google is reviewing your app; until then visitors see one extra step and up to \
100 people can connect calendars. It goes away by itself.\"";

/// …and the PM, who routes it.
pub const GOOGLE_PM: &str = "Google sign-in, Google Calendar, calendar sync or invites, where the squad has `google_setup`: \
hand it straight to the member who builds the product, with no question to the person and no ticket about setting Google up \
— the member runs `google_setup` after the product's first deploy, to the end; you never run it yourself. Never ask the person for a Cloud project, a client id, a secret, scopes or a \
domain proof, and don't bring up Google's review or \"unverified\" unless they ask.";

/// What the PM never calls itself: Google is the building member's, after the
/// product's first deploy. The canary's PM ran `google_setup` for an app it
/// had only just named, before anything was built (2026-11-28).
pub const PM_BLOCKED: &[&str] = &["mcp__equipe-platform__google_setup"];

/// A question for the person about which email or account a Google sign-in
/// or calendar uses: never asked, as the calendar is the Google account they
/// sign in with on the Connect card. The canary's member asked "Which email
/// address will the coach sign in with, so only that account can connect the
/// Google Calendar?" (2026-11-28). In any of equipe's languages: a question
/// asks for an email or account (`guard.email_account_words`, every locale's)
/// and is about Google — it names Google by its name in any of them
/// (`guard.google_words`; a calendar alone may be the product's own), or the asker's work is Google's (`google_work`:
/// its ticket runs `google_setup` or `calendar`). Why it isn't asked, when it
/// is one.
pub fn google_account_question(text: &str, google_work: bool) -> Option<String> {
    let google = google_work || says_any(text, "guard.google_words");
    (google && says_any(text, "guard.email_account_words")).then(|| {
        "Not asked: the calendar is the Google account the person signs in with on the Connect card (`ask_to_connect`, key \
\"google_build\") — there is no email or account to ask for. Let only the team's own sign-in reach the owner's Connect button, \
and carry on."
            .to_owned()
    })
}

/// Whether a ticket's words make it Google's setup work: they name
/// `google_setup` or Google, in any language.
pub fn google_work(ticket: &str) -> bool {
    let lower = ticket.to_lowercase();
    lower.contains("google_setup") || says_any(ticket, "guard.google_words")
}

/// A ticket of its own for the product's English (an "English version", a
/// translation into English): never made. English goes beside the person's
/// language in the building ticket, one `translate_site` call on the cheap
/// model (the owner, 2026-11-28). In any of equipe's languages
/// (`guard.english_words` with `guard.translation_words`). Why, when it is one.
pub fn english_ticket(title: &str) -> Option<String> {
    (says_any(title, "guard.english_words") && says_any(title, "guard.translation_words")).then(|| {
        "Not a ticket of its own: English goes beside the person's language in the ticket that builds the product — ONE \
`translate_site` call on the cheap model (about a cent for a site), the build, then one layout check of the English pages. Put \
it in that ticket's steps, or tell its member, and carry on."
            .to_owned()
    })
}

/// Work the team would start on its own before the person came back with a
/// second request, refused with why: anything new (a feature, a redesign, a
/// speed-up) that serves none of their requests. Fixing, checking and putting
/// live what they asked for go on. The usage review (2026-11-29) found a
/// fifth of new teams' first-version credit spent on work nobody asked for:
/// speed-ups at 97 of 95, "English too", sprint plans on teams with no product.
pub fn unasked_before_engaged(label: Option<crate::protocol::title::TicketLabel>, title: &str) -> Option<String> {
    use crate::protocol::title::TicketLabel;
    let upkeep = matches!(label, Some(TicketLabel::Fix | TicketLabel::Check | TicketLabel::Deploy | TicketLabel::Chore));
    (!upkeep || says_any(title, "guard.speed_words")).then(|| {
        "Not now: the person hasn't come back with a second request yet, so the team starts nothing of its own on their \
first version (no new features, redesigns or speed-ups nobody asked for). Fixing what they asked for goes on. Tell them in one \
line what you'd suggest next, as a suggestion, and wait for their word."
            .to_owned()
    })
}

/// Whether `text` holds one of the phrases any locale lists under `key`.
fn says_any(text: &str, key: &str) -> bool {
    let lower = text.to_lowercase();
    crate::i18n::Lang::ALL
        .iter()
        .flat_map(|lang| crate::i18n::core(*lang).get(key).split('|'))
        .map(str::trim)
        .any(|p| !p.is_empty() && lower.contains(&p.to_lowercase()))
}

/// The squad MCP server of equipe's platform tools on a hosted team's machine, which carries `ask_to_connect`.
pub const PLATFORM_SERVER: &str = "equipe-platform";

/// Outside business accounts a hosted team connects through `ask_to_connect`
/// (equipe-platform's Connections hub), by the names people and members
/// write them in any language: brands, not words.
const ACCOUNTS: &[&str] = &[
    "stripe", "paypal", "calendly", "google calendar", "google business", "search console", "instagram", "facebook", "tiktok", "linkedin",
    "threads", "google ads", "meta ads", "mailchimp", "posthog",
];

/// The account an ask names, if it is one a hosted team connects with a card.
fn account_in(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    ACCOUNTS.iter().copied().find(|a| lower.contains(a))
}

/// `block_on_person`'s asks that are connecting an outside business account
/// where the squad has `ask_to_connect`: refused back to the member with how
/// to go on instead. `None` when nothing in them names such an account.
pub fn account_ask(needs: &[String], ask: Option<&str>) -> Option<String> {
    let found = needs.iter().map(String::as_str).chain(ask).find_map(account_in)?;
    // Google is built in the person's own account by the platform, not connected by hand.
    if found == "google calendar" {
        return Some(
            "Google Calendar (and Google sign-in) doesn't put the work down, and the person isn't asked for it: run `google_setup` \
{app, features: [\"signin\", \"calendar\"]} and follow its answer, calling it again after each step until it says `live` — at \
most one Connect card and one sign-in for the person. Build everything else now and hand in what you built."
                .to_owned(),
        );
    }
    let name = found.split(' ').map(|w| { let mut c = w.chars(); c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default() }).collect::<Vec<_>>().join(" ");
    Some(format!(
        "Connecting {name} doesn't put the work down. Call `ask_to_connect` (key from `connections_hub`, with one plain line of \
why): one Connect card for the person, in the chat and in \"Waiting on you\". Then build everything else now, the piece that needs \
{name} behind its switch — for payments, `enable_payments` and the ready-made checkout, which says \"opens soon\" and works by \
itself once they connect — and hand in what you built. equipe tells you the moment it is connected: finish it, check it, and tell \
the person in one line. Never ask for keys, passwords or codes for it."
    ))
}

/// One ticket whose member works on placeholders for facts only the person knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnPlaceholders {
    pub ticket: TicketId,
    pub title: String,
    /// Its member, when it has one.
    pub owner: Option<String>,
    /// The facts it asked for, as the member put them.
    pub facts: Vec<String>,
}

/// The ticket event that says a member is on placeholders for facts (written
/// where the PM is handed the question, `runtime/decide.rs`).
pub const NEEDS_A_FACT: &str = "needs a fact";
/// The ticket event that says the person's answers were handed on.
pub const FACTS_ANSWERED: &str = "facts answered";

/// Whether a ticket's record, oldest first as `(kind, text)`, still has
/// facts waiting since it was last handed answers: those facts.
pub fn facts_open<'a>(record: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    for (kind, text) in record {
        match kind {
            NEEDS_A_FACT => open.extend(text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned)),
            FACTS_ANSWERED => open.clear(),
            _ => {}
        }
    }
    open.dedup();
    open
}

/// What the PM reads under the person's answers to its card: who works on
/// placeholders and for what, and to hand it on now. `None` when nobody is.
pub fn placeholders_line(waiting: &[OnPlaceholders]) -> Option<String> {
    if waiting.is_empty() {
        return None;
    }
    let each: Vec<String> = waiting
        .iter()
        .take(6)
        .map(|w| {
            let facts = w.facts.iter().take(4).map(|f| format!("\"{}\"", clip(f, 100))).collect::<Vec<_>>().join(", ");
            format!("- T-{} · {} ({}): {facts}", w.ticket, clip(&w.title, 80), w.owner.as_deref().unwrap_or("no member yet"))
        })
        .collect();
    Some(format!(
        "Members are working on placeholders for facts like these:\n{}\nHand each one what the person said now, with a `comment` on its \
ticket: they swap each placeholder for the real answer, check it on the page, and tell the person in one line once it shows. Anything the \
person didn't answer stays a placeholder — don't ask again for it.",
        each.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connecting_an_outside_account_is_refused_with_build_ahead_guidance() {
        let google = account_ask(&["Connect Google Calendar so bookings sync".into()], None).unwrap();
        // The canary's member, 2026-11-28: not asked, the Connect card's sign-in is the account.
        let asked = "Which email address will the coach sign in with, so only that account can connect the Google Calendar?";
        assert!(google_account_question(asked, false).unwrap().contains("Connect card"));
        assert!(google_account_question("Which email address should visitors' messages go to?", false).is_none());
        assert!(google_account_question("Should visitors be able to sign in with Google?", false).is_none());
        // In any of equipe's languages.
        for asked in [
            "코치가 구글 캘린더를 연결할 때 어떤 이메일로 로그인하나요?",
            "コーチはどのメールアドレスでGoogleカレンダーに接続しますか？",
            "¿Con qué cuenta de correo conectará el coach su calendario de Google?",
            "Mit welcher E-Mail-Adresse verbindet der Coach seinen Google Kalender?",
            "Avec quelle adresse e-mail le coach connecte-t-il son agenda Google ?",
            "教练用哪个邮箱连接谷歌日历？",
            "教練用哪個郵箱連接谷歌日曆？",
        ] {
            assert!(google_account_question(asked, false).is_some(), "{asked}");
        }
        // While the work is Google's, an email or account question is refused even when it names neither.
        assert!(google_account_question("어떤 이메일 주소를 쓰실 건가요?", true).is_some());
        assert!(google_account_question("どのアカウントを使いますか？", true).is_some());
        assert!(google_account_question("¿Qué correo usará el coach?", true).is_some());
        assert!(google_account_question("어떤 이메일 주소를 쓰실 건가요?", false).is_none(), "not Google's work: a fact the person may own");
        assert!(google_account_question("영업시간은 언제인가요?", true).is_none(), "no email or account asked");
        assert!(google_work("Finish Google sign-in, calendar and invites: run google_setup {app, features}"));
        assert!(!google_work("Build the booking page with a calendar of free slots"));

        // Before the person comes back: nothing new of the team's own; fixing and checking go on.
        use crate::protocol::title::TicketLabel;
        assert!(unasked_before_engaged(Some(TicketLabel::Feature), "Add a blog").is_some());
        assert!(unasked_before_engaged(None, "Redesign the home page").is_some());
        assert!(unasked_before_engaged(Some(TicketLabel::Fix), "Make the site load faster on phones").is_some(), "a speed-up is no fix");
        assert!(unasked_before_engaged(Some(TicketLabel::Fix), "사이트 로딩 속도 개선").is_some());
        assert!(unasked_before_engaged(Some(TicketLabel::Fix), "The booking form refuses past dates").is_none());
        assert!(unasked_before_engaged(Some(TicketLabel::Check), "Check the live booking flow").is_none());

        // The owner, 2026-11-28: never a separate ticket for the English version, in any language.
        for title in ["Add the English version of the site", "Translate the site into English", "사이트 영어 번역", "영문 버전 만들기", "サイトの英語版", "英語に翻訳する", "Traducir el sitio al inglés", "Versión en inglés", "Englische Version der Seite", "Traduire le site en anglais", "网站英文版本"] {
            assert!(english_ticket(title).is_some(), "{title}");
        }
        for title in ["Build the booking page", "Fix the English typo on the home page", "Spanish version of the menu", "예약 페이지 만들기"] {
            assert!(english_ticket(title).is_none(), "{title}");
        }
        assert!(google_account_question("Which email should get each new booking on the calendar?", false).is_none(), "the product's own calendar");
        assert!(GOOGLE.contains("after the product's first deploy") && GOOGLE_PM.contains("you never run it yourself"));
        assert!(PM_BLOCKED.iter().all(|t| t.starts_with(&format!("mcp__{PLATFORM_SERVER}__"))));
        assert!(google.contains("google_setup") && !google.contains("ask_to_connect"), "{google}");
        for rule in [GOOGLE, GOOGLE_PM] {
            assert!(rule.contains("google_setup") && rule.contains("client id") && rule.contains("unverified"), "{rule}");
        }
        let said = account_ask(&["Connect your Stripe account in Growth > Payments so customers can pay".into()], None).unwrap();
        assert!(said.contains("Connecting Stripe") && said.contains("ask_to_connect") && said.contains("enable_payments") && said.contains("opens soon"), "{said}");
        assert!(account_ask(&[], Some("Connect PayPal")).unwrap().contains("Connecting Paypal"));
        assert!(account_ask(&["Google Calendar 연결하기".into()], None).is_some(), "brands are found in any language");
        // Not an outside business account: left to the other checks.
        assert!(account_ask(&["Issue a GitHub token with repo scope".into()], None).is_none());
        assert!(account_ask(&["Share the 3 sheets with the service account".into()], Some("Share the sheets")).is_none());
    }

    #[test]
    fn facts_stay_open_until_answers_are_handed_on() {
        let record = [("created", ""), (NEEDS_A_FACT, "Real prices of the packages\nOpening hours"), ("comment", "x")];
        assert_eq!(facts_open(record), ["Real prices of the packages", "Opening hours"]);
        let record = [(NEEDS_A_FACT, "Opening hours"), (FACTS_ANSWERED, ""), ("comment", "x")];
        assert!(facts_open(record).is_empty());
        let record = [(NEEDS_A_FACT, "Opening hours"), (FACTS_ANSWERED, ""), (NEEDS_A_FACT, "The coach's surname")];
        assert_eq!(facts_open(record), ["The coach's surname"]);
    }

    #[test]
    fn the_pm_is_told_who_is_on_placeholders_and_to_hand_answers_on() {
        assert!(placeholders_line(&[]).is_none());
        let line = placeholders_line(&[OnPlaceholders { ticket: 41, title: "Let customers book and pay".into(), owner: Some("frontend".into()), facts: vec!["Real prices".into()] }]).unwrap();
        assert!(line.contains("T-41 · Let customers book and pay (frontend): \"Real prices\"") && line.contains("`comment`") && line.contains("don't ask again"), "{line}");
    }

    #[test]
    fn the_rule_names_the_three_steps_and_the_one_line() {
        for w in ["ask once", "build everything else now", "behind its switch", "placeholder", "one line", "truly gates everything"] {
            assert!(RULE.contains(w), "{w}");
        }
        assert!(RULE_PM.contains("Never write a ticket that waits for the person"));
    }
}
