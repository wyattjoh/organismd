//! Which errors an App's invocations ended in (ADR 0036): a type for each and,
//! for some, a cleaned message, counted per App and hour within fixed bounds.
//!
//! Both are the App's text. A type is shown only when it looks like a class
//! name, and a message is cleaned of what is likely to be private before it
//! leaves the decoder. Cleaning is best effort: a bare word stays.

use std::borrow::Cow;
use std::collections::BTreeMap;

/// The type of what is counted together: a type not shown, and what is past a
/// bound.
pub const OTHER: &str = "other";
/// The type of an error whose only sign is its status.
pub const HTTP_5XX: &str = "HTTP 5xx";

/// How much of a message is looked at, and how much of it is kept.
const MAX_INPUT_BYTES: usize = 1024;
pub const MAX_MESSAGE_CHARS: usize = 120;
const MAX_TYPE_BYTES: usize = 40;
/// How many types and messages of an App are told apart in one hour.
const TYPES_PER_HOUR: usize = 20;
const MESSAGES_PER_HOUR: usize = 50;
/// What an entry takes beside its own text, by [`Errors::bytes`]'s estimate.
const ENTRY_BYTES: usize = 64;

/// workerd's outcomes that are no `ok`.
const OUTCOMES: [&str; 13] = [
    "exception",
    "exceededCpu",
    "exceededMemory",
    "exceededWallTime",
    "canceled",
    "responseStreamDisconnected",
    "loadShed",
    "killSwitch",
    "daemonDown",
    "scriptNotFound",
    "internalError",
    "aborted",
    "unknown",
];

/// What one invocation failed with, cleaned.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub kind: Box<str>,
    /// Empty when there is none.
    pub message: Box<str>,
}

/// A class name of letters ending in `Error` or `Exception`, as JavaScript's
/// and the DOM's own are, or [`OTHER`]: a type is App code's to set, to any
/// text at all.
pub fn type_name(raw: &[u8]) -> &str {
    let class = raw.len() <= MAX_TYPE_BYTES
        && raw.first().is_some_and(u8::is_ascii_uppercase)
        && raw.iter().all(u8::is_ascii_alphabetic)
        && (raw.ends_with(b"Error") || raw.ends_with(b"Exception"));
    match std::str::from_utf8(raw) {
        Ok(name) if class => name,
        _ => OTHER,
    }
}

/// workerd's name for an outcome, or [`OTHER`] for one not listed.
pub fn outcome_name(raw: &[u8]) -> &'static str {
    let mut known = OUTCOMES.into_iter();
    known.find(|name| name.as_bytes() == raw).unwrap_or(OTHER)
}

/// Whether `kind` is a type [`Errors`] may hold, as one read back is checked.
fn is_kind(kind: &str) -> bool {
    kind == HTTP_5XX || OUTCOMES.contains(&kind) || type_name(kind.as_bytes()) == kind
}

/// A control character, or one that reorders or hides the text around it.
pub fn is_unprintable(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}')
}

/// `message` with what a terminal would act on escaped.
pub fn printable(message: &str) -> String {
    let escape = |c: char| match is_unprintable(c) {
        true => c.escape_default().to_string(),
        false => c.to_string(),
    };
    message.chars().map(escape).collect()
}

/// The character that ends a quotation `open` begins.
fn closing(open: char) -> Option<char> {
    Some(match open {
        '"' | '\'' | '`' | '＂' | '＇' => open,
        '“' => '”',
        '‘' => '’',
        '”' | '’' => open,
        '„' => '“',
        '‚' => '‘',
        '«' => '»',
        '»' => '«',
        '‹' => '›',
        '›' => '‹',
        '「' => '」',
        '『' => '』',
        '《' => '》',
        '❛' => '❜',
        '❝' => '❞',
        '〝' => '〞',
        '′' | '″' => open,
        _ => return None,
    })
}

/// Whether the apostrophe at `at` is part of a word, as in `can't`.
fn contraction(text: &[char], at: usize) -> bool {
    if !matches!(text[at], '\'' | '’') || at == 0 || !text[at - 1].is_alphabetic() {
        return false;
    }
    let rest = &text[at + 1..];
    ["s", "t", "d", "m", "re", "ve", "ll"].iter().any(|suffix| {
        let length = suffix.len();
        rest.len() >= length
            && rest.iter().zip(suffix.chars()).all(|(&c, s)| c == s)
            && rest.get(length).is_none_or(|c| !c.is_alphanumeric())
    })
}

/// A word with what in it is likely private replaced, keeping the punctuation
/// around it.
fn word(word: &str) -> Cow<'_, str> {
    let punctuation = |c: char| "()[]{}<>,.;:!?=".contains(c);
    let core = word.trim_matches(punctuation);
    if core.is_empty() {
        return Cow::Borrowed(word);
    }
    let digit = core.chars().any(char::is_numeric);
    let separators = |c: char| matches!(c, '.' | ',' | '-' | '+' | '_' | '%');
    let switches = (core.chars().zip(core.chars().skip(1)))
        .filter(|(a, b)| a.is_lowercase() && b.is_uppercase())
        .count();
    // Hex of letters alone, on its own or joined to more by punctuation.
    let hex = (core.split(|c: char| !c.is_ascii_alphanumeric()))
        .any(|run| run.len() >= 8 && run.bytes().all(|b| b.is_ascii_hexdigit()));
    let secret_like = hex
        || core.is_ascii()
            && (core.len() > 32
                || (core.len() >= 16 && (core.contains(['_', '-', '+']) || switches >= 4)));
    let placeholder = if word.contains("://") || core.starts_with("www.") {
        "<url>"
    } else if core.contains(['@', '＠']) {
        "<email>"
    } else if core.contains(['/', '\\']) {
        "<path>"
    } else if digit && core.chars().all(|c| c.is_numeric() || separators(c)) {
        "<number>"
    } else if digit {
        "<id>"
    } else if core.contains(['=', ':']) {
        "<value>"
    } else if secret_like {
        "<id>"
    } else {
        return Cow::Borrowed(word);
    };
    let before = word.len() - word.trim_start_matches(punctuation).len();
    let (before, rest) = word.split_at(before);
    let after = &rest[core.len()..];
    Cow::Owned(format!("{before}{placeholder}{after}"))
}

/// The message `raw` with quoted text, URLs, emails, identifiers, paths and
/// numbers replaced, on one line of at most [`MAX_MESSAGE_CHARS`] characters.
/// It looks at the first [`MAX_INPUT_BYTES`] alone, and at each character of
/// them a fixed number of times.
pub fn message(raw: &[u8]) -> String {
    let cut = raw.len() > MAX_INPUT_BYTES;
    let text = String::from_utf8_lossy(&raw[..raw.len().min(MAX_INPUT_BYTES)]);
    let text: Vec<char> = text.chars().collect();
    let (mut cleaned, mut held, mut space) = (String::new(), String::new(), false);
    let push = |cleaned: &mut String, space: &mut bool, piece: &str| {
        if std::mem::take(space) && !cleaned.is_empty() {
            cleaned.push(' ');
        }
        cleaned.push_str(piece);
    };
    // Whether what follows touches a quotation.
    let (mut at, mut glued) = (0, false);
    let flush = |held: &str, glued: bool| match glued && held.contains(char::is_alphanumeric) {
        // Where one quotation ends and another begins is a guess, so what
        // touches the end of one goes with it.
        true => Cow::Borrowed("<text>"),
        false => word(held).into_owned().into(),
    };
    while at < text.len() {
        let c = text[at];
        let quote = closing(c).filter(|_| !contraction(&text, at));
        if quote.is_none() && !c.is_whitespace() && !is_unprintable(c) {
            held.push(c);
            at += 1;
            continue;
        }
        if !held.is_empty() {
            push(&mut cleaned, &mut space, &flush(&held, glued));
            held.clear();
        }
        at += 1;
        let Some(close) = quote else {
            (space, glued) = (true, false);
            continue;
        };
        // A mark with a letter or a digit right after it is inside the
        // quotation, not its end. Once one is, as JSON quoted in a message
        // has them, or a mark is escaped, or the end found looks like JSON
        // going on, which mark closes what can't be told: all that follows
        // goes.
        while at < text.len() {
            if text[at] == close && !contraction(&text, at) {
                match text.get(at + 1) {
                    Some(&c) if c.is_alphanumeric() || ":,}]".contains(c) => at = text.len(),
                    _ => break,
                }
            } else if text[at] == '\\' {
                at += match text.get(at + 1) == Some(&close) {
                    true => text.len(),
                    false => 2,
                };
            } else {
                at += 1;
            }
        }
        at = at.saturating_add(1);
        glued = true;
        push(&mut cleaned, &mut space, "<text>");
    }
    // The last word of a message that was cut may be half of something that
    // would have been recognised whole.
    if !held.is_empty() && !cut {
        push(&mut cleaned, &mut space, &flush(&held, glued));
    }
    let mut cleaned: String = cleaned.chars().take(MAX_MESSAGE_CHARS).collect();
    cleaned.truncate(cleaned.trim_end().len());
    cleaned
}

/// Adds `count` to the entry `key` of `entries`, unless it is a new one past
/// `most` or past the `room` left for memory, which it takes `cost` of. Says
/// whether it was added, and whether memory was what had no room for it.
fn add<K: Ord>(
    entries: &mut BTreeMap<K, u32>,
    key: K,
    count: u32,
    (most, cost): (usize, usize),
    room: &mut usize,
) -> Result<(), bool> {
    if let Some(held) = entries.get_mut(&key) {
        *held = held.saturating_add(count);
        return Ok(());
    }
    if entries.len() >= most {
        return Err(false);
    }
    *room = room.checked_sub(cost).ok_or(true)?;
    entries.insert(key, count);
    Ok(())
}

/// The errors of one App in one hour, or of a stored minute or hour.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Errors {
    types: BTreeMap<Box<str>, u32>,
    /// By type and message.
    messages: BTreeMap<(Box<str>, Box<str>), u32>,
    other_types: u32,
    other_messages: u32,
}

impl Errors {
    /// Counts `count` errors of type `kind`, each with `message` unless that
    /// is empty, taking at most `room` bytes more. False when memory had no
    /// room to tell them apart: they are counted under [`OTHER`] then.
    pub fn record(&mut self, kind: &str, message: &str, room: &mut usize) -> bool {
        let (kind, fitted) = self.add_type(kind, 1, room);
        (message.is_empty() || self.add_message(kind, message, 1, room)) && fitted
    }

    /// Returns the type the errors were counted as, and whether memory had
    /// room.
    fn add_type<'a>(&mut self, kind: &'a str, count: u32, room: &mut usize) -> (&'a str, bool) {
        let cost = (TYPES_PER_HOUR, kind.len() + ENTRY_BYTES);
        let added = match kind {
            OTHER => Err(false),
            _ => add(&mut self.types, kind.into(), count, cost, room),
        };
        match added {
            Ok(()) => (kind, true),
            Err(memory) => {
                self.other_types = self.other_types.saturating_add(count);
                (OTHER, !memory)
            }
        }
    }

    fn add_message(&mut self, kind: &str, message: &str, count: u32, room: &mut usize) -> bool {
        let cost = (MESSAGES_PER_HOUR, kind.len() + message.len() + ENTRY_BYTES);
        let key = (kind.into(), message.into());
        match add(&mut self.messages, key, count, cost, room) {
            Ok(()) => true,
            Err(memory) => {
                self.other_messages = self.other_messages.saturating_add(count);
                !memory
            }
        }
    }

    /// Adds what `other` counted. False when memory had no room for some of it
    /// to be told apart.
    pub fn merge(&mut self, other: &Self, room: &mut usize) -> bool {
        let mut whole = true;
        for (kind, &count) in &other.types {
            whole &= self.add_type(kind, count, room).1;
        }
        for ((kind, message), &count) in &other.messages {
            // Its type may have been folded, here or there.
            let kind = match self.types.contains_key(kind) {
                true => kind,
                false => OTHER,
            };
            whole &= self.add_message(kind, message, count, room);
        }
        self.other_types = self.other_types.saturating_add(other.other_types);
        self.other_messages = self.other_messages.saturating_add(other.other_messages);
        whole
    }

    /// Each type and how often, [`OTHER`] among them.
    pub fn types(&self) -> impl Iterator<Item = (&str, u32)> {
        let other = (self.other_types > 0).then_some((OTHER, self.other_types));
        let types = self.types.iter().map(|(kind, &count)| (&**kind, count));
        types.chain(other)
    }

    /// Each type, message and how often, without what was past the bounds.
    pub fn messages(&self) -> impl Iterator<Item = (&str, &str, u32)> {
        let messages = self.messages.iter();
        messages.map(|((kind, message), &count)| (&**kind, &**message, count))
    }

    /// How many errors had a message past the bounds.
    pub fn other_messages(&self) -> u32 {
        self.other_messages
    }

    /// What was stored, with anything this version would not have written
    /// left out or counted under [`OTHER`].
    pub fn restored(
        types: impl IntoIterator<Item = (String, u32)>,
        messages: impl IntoIterator<Item = (String, String, u32)>,
        (other_types, other_messages): (u32, u32),
    ) -> Self {
        let mut errors = Self {
            other_types,
            other_messages,
            ..Self::default()
        };
        let mut room = usize::MAX;
        for (kind, count) in types {
            let kind = if is_kind(&kind) { &kind } else { OTHER };
            errors.add_type(kind, count, &mut room);
        }
        for (kind, message, count) in messages {
            let fits = message.chars().count() <= MAX_MESSAGE_CHARS
                && !message.chars().any(is_unprintable);
            if fits && (kind == OTHER || errors.types.contains_key(kind.as_str())) {
                errors.add_message(&kind, &message, count, &mut room);
            }
        }
        errors
    }

    /// The estimated memory the entries take.
    pub fn bytes(&self) -> usize {
        let types = self.types.keys().map(|kind| kind.len() + ENTRY_BYTES);
        let messages =
            (self.messages.keys()).map(|(kind, message)| kind.len() + message.len() + ENTRY_BYTES);
        types.sum::<usize>() + messages.sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_loses_what_is_likely_private() {
        for (raw, cleaned) in [
            ("boom", "boom"),
            ("", ""),
            ("user 42 not found", "user <number> not found"),
            (
                "took 1,234.5 ms, -3 left",
                "took <number> ms, <number> left",
            ),
            ("after 30s (try #2).", "after <id> (try <id>)."),
            (
                "Cannot read properties of undefined (reading 'map')",
                "Cannot read properties of undefined (reading <text>)",
            ),
            (r#"bad password "hunter two""#, "bad password <text>"),
            ("no `secret` here", "no <text> here"),
            (
                "“a” ‘b’ «c» „d“ 「e」 『f』 《g》 ”h” »i«",
                "<text> <text> <text> <text> <text> <text> <text> <text> <text>",
            ),
            (r#"x="a \"b\" c" done"#, "x=<text>"),
            (r#"'C:\' swordfish 'x'"#, "<text>"),
            (r#"a "b\\" c"#, "a <text> c"),
            // A mark inside the quotation does not end it, and nothing after
            // is trusted to be outside.
            ("no user 'D'Angelo Smith' found", "no user <text>"),
            // JSON quoted in a message, as `JSON.parse` words it.
            (
                r#"bad body "{"user":"bob","pw":"swordfish"}""#,
                "bad body <text>",
            ),
            (
                r#"Unexpected token 'h', ..."bob","pw":hunter}" is not valid JSON"#,
                "Unexpected token <text>",
            ),
            (r#"bad "{"pw": hunter}" is not valid JSON"#, "bad <text>"),
            (
                r#"bad ..."b", "pw": hunter}" is not valid JSON"#,
                "bad ...<text>",
            ),
            (r#"bad "["x", hunter]" is not valid JSON"#, "bad <text>"),
            (
                "❝a❞ ❛b❜ 〝c〞 ′d′ bob＠example.com",
                "<text> <text> <text> <text> <email>",
            ),
            (
                "#deadbeef deadbeef,cafebabe deadbeef|cafebabe",
                "<id> <id> <id>",
            ),
            // Unclosed, everything after it goes.
            (r#"bad token "abc def"#, "bad token <text>"),
            ("bad token 'abc", "bad token <text>"),
            ("at `a b c", "at <text>"),
            // An apostrophe within a word opens nothing.
            (
                "can't find it, we've tried; it's the Worker's",
                "can't find it, we've tried; it's the Worker's",
            ),
            ("pass'hunter", "pass<text>"),
            ("'it's a secret' failed", "<text> failed"),
            (
                "fetch https://user:pw@host/p?q=bob failed",
                "fetch <url> failed",
            ),
            ("see www.example.com/x.", "see <url>."),
            ("mail bob.smith@example.com bounced", "mail <email> bounced"),
            (
                "row 550e8400-e29b-41d4-a716-446655440000 gone",
                "row <id> gone",
            ),
            ("hash deadbeefcafe at 0x1f", "hash <id> at <id>"),
            ("key sk_live_abcdefghijklmnop rejected", "key <id> rejected"),
            ("jwt eyJhbGciOi.eyJzdWIi.c2ln", "jwt <id>"),
            ("got abcdefghijklmnopqrstuvwxyzabcdefghij", "got <id>"),
            ("got QwErTyUiOpAsDfGh", "got <id>"),
            ("open /etc/app/secret.pem: denied", "open <path>: denied"),
            (r"open C:\Users\bob failed", "open <path> failed"),
            ("query user=bob&x=y", "query <value>"),
            ("header password:hunter", "header <value>"),
            (
                "env.DB.prepare is not a function",
                "env.DB.prepare is not a function",
            ),
            (
                "x.addEventListener failed: #<Object>",
                "x.addEventListener failed: #<Object>",
            ),
            (
                "ユーザー 太郎 が見つかりません",
                "ユーザー 太郎 が見つかりません",
            ),
            ("الرقم ٤٢ غير موجود", "الرقم <number> غير موجود"),
            (
                "line one\r\n\tline\u{1b}[31mtwo\u{202e}x\0",
                "line one line [<id> x",
            ),
            // Missed, as the operating guide says.
            ("no such user bob", "no such user bob"),
            (
                "password is hunter, host db.internal",
                "password is hunter, host db.internal",
            ),
        ] {
            assert_eq!(message(raw.as_bytes()), cleaned, "{raw:?}");
        }
    }

    #[test]
    fn messages_differing_only_in_what_is_removed_are_one() {
        for (a, b) in [
            ("order 1 failed", "order 98765 failed"),
            ("got 'a'", "got 'something else entirely'"),
            ("GET http://a/1 failed", "GET https://b/2?x=1 failed"),
            ("no a@b.co", "no someone.else@example.org"),
            (
                "id abc123 gone",
                "id 550e8400-e29b-41d4-a716-446655440000 gone",
            ),
        ] {
            assert_eq!(message(a.as_bytes()), message(b.as_bytes()), "{a} / {b}");
        }
    }

    #[test]
    fn a_message_is_cut_on_a_character() {
        let cut = message(("a ".repeat(59) + "b🎉🎉🎉").as_bytes());
        assert_eq!(cut.chars().count(), MAX_MESSAGE_CHARS);
        assert!(cut.ends_with("b🎉"), "{cut}");
        assert_eq!(message("é".repeat(200).as_bytes()).chars().count(), 120);
    }

    #[test]
    fn only_the_start_of_a_long_message_is_looked_at() {
        let junk = "a \"'\\ @/ ".repeat(1 << 17);
        assert!(junk.len() >= 1 << 20);
        assert!(message(junk.as_bytes()).chars().count() <= MAX_MESSAGE_CHARS);
        let unclosed = format!("a '{}", "x".repeat(1 << 20));
        assert_eq!(message(unclosed.as_bytes()), "a <text>");
        assert_eq!(message(&[0xff; 1 << 20]), "");
        // What the cut splits is not kept: here an email, before its `@`.
        let split = format!("'{}' bob.smith@example.com", "s".repeat(1010));
        let cleaned = message(split.as_bytes());
        assert_eq!(cleaned, "<text>");
    }

    #[test]
    fn a_type_is_shown_only_when_it_looks_like_a_class() {
        for name in [
            "Error",
            "TypeError",
            "DataCloneError",
            "DOMException",
            "PaymentError",
        ] {
            assert_eq!(type_name(name.as_bytes()), name);
        }
        let long = format!("{}Error", "A".repeat(36));
        for name in [
            "",
            "error",
            "typeError",
            "Secret token abc123",
            "Bob2Error",
            "Bob_Error",
            "ÄpfelError",
            "ErrorOfBob",
            "bob@example.com",
            &long,
        ] {
            assert_eq!(type_name(name.as_bytes()), OTHER, "{name}");
        }
        assert_eq!(outcome_name(b"exceededCpu"), "exceededCpu");
        assert_eq!(outcome_name(b"made up"), OTHER);
    }

    fn total(errors: &Errors) -> u32 {
        errors.types().map(|(_, count)| count).sum()
    }

    #[test]
    fn an_hour_tells_twenty_types_and_fifty_messages_apart() {
        let (mut errors, mut room) = (Errors::default(), usize::MAX);
        for i in 0..100 {
            let kind = format!("{}Error", "A".repeat(1 + i % 30));
            assert!(errors.record(&kind, &format!("message {i}"), &mut room));
        }
        assert!(errors.record("TypeError", "", &mut room));
        assert_eq!(total(&errors), 101);
        assert_eq!(errors.types().count(), TYPES_PER_HOUR + 1);
        assert_eq!(errors.messages().count(), MESSAGES_PER_HOUR);
        assert_eq!(errors.other_messages(), 50);
        assert_eq!(usize::MAX - room, errors.bytes());
        // Every message names a type that is listed.
        for (kind, ..) in errors.messages() {
            assert!(errors.types().any(|(listed, _)| listed == kind), "{kind}");
        }
        let mut merged = errors.clone();
        assert!(merged.merge(&errors, &mut room));
        assert_eq!((total(&merged), merged.messages().count()), (202, 50));
        assert_eq!(merged.other_messages(), 100);
    }

    #[test]
    fn without_memory_an_error_is_counted_as_other() {
        let (mut errors, mut room) = (Errors::default(), 0);
        assert!(!errors.record("TypeError", "boom", &mut room));
        assert_eq!(errors.types().collect::<Vec<_>>(), [(OTHER, 1)]);
        assert_eq!((errors.bytes(), errors.other_messages()), (0, 1));
    }

    #[test]
    fn what_is_read_back_is_checked() {
        let errors = Errors::restored(
            [
                ("TypeError".into(), 1),
                ("bob@example.com".into(), 2),
                (HTTP_5XX.into(), 3),
            ],
            [
                ("TypeError".into(), "ok".into(), 1),
                ("TypeError".into(), "two\nlines".into(), 1),
                ("TypeError".into(), "x".repeat(121), 1),
                ("bob@example.com".into(), "m".into(), 1),
            ],
            (4, 5),
        );
        let types: Vec<_> = errors.types().collect();
        assert_eq!(types, [(HTTP_5XX, 3), ("TypeError", 1), (OTHER, 6)]);
        assert_eq!(
            errors.messages().collect::<Vec<_>>(),
            [("TypeError", "ok", 1)]
        );
        assert_eq!(errors.other_messages(), 5);
    }
}
