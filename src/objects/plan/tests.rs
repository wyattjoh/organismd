use std::io::{BufReader, Cursor};

use serde_json::json;

use super::*;
use crate::objects::check::{Object, check};
use crate::objects::{End, FORMAT};

const SOURCE: &str = "cells:v1:4:shop:Room";
const TARGET: &str = "cells:v1:4:mail:Room";
const ROOM: &str = include_str!("../fixtures/room.ndjson");

const KEEP: Options = Options {
    names: false,
    skip_unnamed: false,
    replace: false,
    check: false,
};
const NAMED: Options = Options {
    names: true,
    ..KEEP
};
const SKIP: Options = Options {
    skip_unnamed: true,
    ..NAMED
};

fn id(key: &str, name: &str) -> Id {
    Ids::new(key).of_name(name)
}

/// A file that holds the objects of `names`.
fn holding(names: &[&str]) -> Checked {
    let objects = names.iter().map(|name| Object {
        id: id(SOURCE, name),
        offset: 0,
        bytes: 1,
        rows: 0,
        keys: 0,
        alarm: None,
        text: 0,
        indexes: 0,
        large: Box::default(),
    });
    Checked {
        header: Header {
            format: FORMAT,
            class: "Room".into(),
            unique_key: SOURCE.into(),
            sqlite: true,
            compatibility_date: "2026-03-01".into(),
            compatibility_flags: Vec::new(),
            workerd: "1.20261229.1".into(),
            objects: names.len() as u64,
        },
        end: End {
            objects: names.len() as u64,
            rows: 0,
            keys: 0,
            sha256: "ab".repeat(32),
        },
        objects: objects.collect(),
        largest: 0,
        schema: 0,
        entries: 0,
    }
}

/// As the command writes it.
fn name_line(name: &str) -> String {
    format!("{{\"control\":\"name\",\"name\":{}}}\n", json!(name))
}

fn names(list: &[&str]) -> Names {
    let mut names = Names::default();
    for name in list {
        names.add(name_line(name).as_bytes()).unwrap();
    }
    names
}

fn planned(file: &[&str], list: &[&str], options: &Options) -> Plan {
    plan(&holding(file), Some(&names(list)), TARGET, options).unwrap()
}

fn reason(failed: Failed) -> String {
    match failed {
        Failed::Refused(reason) => reason,
        Failed::Read(error) => panic!("{error}"),
    }
}

fn refused(names: Option<&Names>, key: &str, options: &Options) -> String {
    reason(plan(&holding(&["a", "b"]), names, key, options).unwrap_err())
}

#[test]
fn under_its_own_key_every_object_keeps_its_id() {
    let file = holding(&["b", "a"]);
    for names in [None, Some(&Names::default())] {
        let plan = plan(&file, names, SOURCE, &KEEP).unwrap();
        let targets: Vec<_> = (plan.targets.iter())
            .map(|target| (target.object, target.id, target.name.as_deref()))
            .collect();
        let expected = [(0, id(SOURCE, "b"), None), (1, id(SOURCE, "a"), None)];
        assert_eq!(targets, expected);
        assert!(plan.refusals.is_empty() && plan.unnamed.is_empty());
    }
}

#[test]
fn another_key_is_refused_without_names() {
    let reason = refused(None, TARGET, &KEEP);
    for part in [SOURCE, TARGET, "--names"] {
        assert!(reason.contains(part), "{reason}");
    }
    let mut header = holding(&[]).header;
    assert_eq!(same_key(&header, SOURCE), Ok(()));
    header.unique_key = "\x1b[2J".repeat(10_000);
    let reason = same_key(&header, SOURCE).unwrap_err();
    assert!(reason.len() < 1000 && !reason.contains('\x1b'), "{reason}");
}

#[test]
fn names_lead_each_object_to_its_id_under_the_other_key() {
    for key in [TARGET, SOURCE] {
        let names = names(&["", "é", "a"]);
        let plan = plan(&holding(&["a", "", "é"]), Some(&names), key, &NAMED).unwrap();
        let expected = ["a", "", "é"].iter().enumerate();
        let expected: Vec<_> = expected
            .map(|(object, name)| Target {
                object,
                id: id(key, name),
                name: Some((*name).into()),
            })
            .collect();
        assert_eq!(plan.targets, expected);
        assert!(plan.refusals.is_empty() && plan.unnamed.is_empty());
    }
}

#[test]
fn a_name_that_leads_to_nothing_is_refused_even_when_skipping() {
    for options in [NAMED, SKIP] {
        let plan = planned(&["a"], &["x y", "a"], &options);
        let expected = Refusal {
            reason: Reason::UnknownName,
            id: None,
            name: Some("x y".into()),
            message: "the file holds no object of the name \"x y\"".into(),
        };
        assert_eq!(plan.refusals, [expected]);
    }
}

#[test]
fn objects_without_a_name_are_listed_and_refused_unless_skipped() {
    let file = ["a", "b", "c"];
    let unnamed = [id(SOURCE, "a"), id(SOURCE, "c")];
    let plan = planned(&file, &["b"], &NAMED);
    assert_eq!(plan.unnamed, unnamed);
    let refusals: Vec<_> = (plan.refusals.iter())
        .map(|refusal| (refusal.reason, refusal.id))
        .collect();
    assert_eq!(refusals, unnamed.map(|id| (Reason::Unnamed, Some(id))));
    assert!(plan.refusals[0].message.contains("--skip-unnamed"));

    let plan = planned(&file, &["b"], &SKIP);
    assert_eq!(plan.unnamed, unnamed);
    assert!(plan.refusals.is_empty());
    assert_eq!(plan.targets.len(), 1);
    assert_eq!(plan.targets[0].object, 1);
}

#[test]
fn a_list_that_is_empty_or_not_asked_for_is_refused() {
    for none in [None, Some(&Names::default())] {
        for options in [NAMED, SKIP] {
            assert_eq!(
                refused(none, TARGET, &options),
                "the list of names is empty"
            );
        }
    }
    let reason = refused(Some(&names(&["a", "b"])), SOURCE, &KEEP);
    assert!(reason.contains("names come with it"), "{reason}");
}

#[test]
fn a_name_given_twice_is_refused_however_it_is_written() {
    let escaped = r#"{"control":"name","name":"\u0061"}"#.to_owned() + "\n";
    for line in [name_line("a"), escaped] {
        let mut names = names(&["a", "b"]);
        names.add(line.as_bytes()).unwrap();
        let reason = refused(Some(&names), TARGET, &SKIP);
        assert_eq!(reason, "the name \"a\" is given twice");
    }
    // Two that only look alike are two names.
    let plan = planned(&["é", "e\u{301}"], &["e\u{301}", "é"], &NAMED);
    assert_eq!(plan.targets.len(), 2);
    assert!(plan.refusals.is_empty());
}

#[test]
fn an_unpaired_surrogate_is_a_name_of_its_own() {
    let mut names = Names::default();
    for escape in [r"\ud800", r"a\uDFFFb", r"\ufffd", r"\ud83d\ude00"] {
        let line = format!("{{\"control\":\"name\",\"name\":\"{escape}\"}}\n");
        names.add(line.as_bytes()).unwrap();
    }
    let read: Vec<_> = names.iter().collect();
    let expected: [&[u8]; 4] = [
        b"\xed\xa0\x80",
        b"a\xed\xbf\xbfb",
        "\u{fffd}".as_bytes(),
        "😀".as_bytes(),
    ];
    assert_eq!(read, expected);
    let shown: Vec<_> = names.iter().map(readable).collect();
    assert_eq!(shown, ["\u{fffd}", "a\u{fffd}b", "\u{fffd}", "😀"]);

    let mut file = holding(&["", "", "", ""]);
    for (object, name) in file.objects.iter_mut().zip(expected) {
        object.id = Ids::new(SOURCE).of_name(name);
    }
    let plan = plan(&file, Some(&names), TARGET, &NAMED).unwrap();
    assert!(plan.refusals.is_empty());
    for (target, name) in plan.targets.iter().zip(expected) {
        assert_eq!(target.id, Ids::new(TARGET).of_name(name));
    }
}

#[test]
fn name_lines_are_read_up_to_the_file_however_it_is_buffered() {
    let lines = name_line("a\nb") + &name_line("") + &name_line("é");
    let all = format!("{lines}{ROOM}");
    for capacity in [1, 2, 10, 11, 12, 64, 1 << 20] {
        let mut file = BufReader::with_capacity(capacity, Cursor::new(&all));
        let names = Names::read(&mut file).unwrap();
        let read: Vec<_> = names.iter().collect();
        assert_eq!(read, ["a\nb", "", "é"].map(str::as_bytes), "{capacity}");
        assert_eq!(file.stream_position().unwrap(), lines.len() as u64);
        let checked = check(&mut file).unwrap();
        let header = ROOM.find('\n').unwrap() as u64 + 1;
        assert_eq!(checked.objects[0].offset, header);
    }
    for rest in [ROOM, "", "x", "{\"kind\":\"end\"}\n"] {
        let mut file = Cursor::new(rest);
        assert!(Names::read(&mut file).unwrap().is_empty());
        assert_eq!(file.position(), 0);
    }
}

#[test]
fn a_line_that_holds_no_name_is_refused() {
    for (line, expected) in [
        (
            r#"{"control":"progress","name":"a"}"#,
            r#"it holds "progress""#,
        ),
        (r#"{"control":1,"name":"a"}"#, "a string should be"),
        (r#"{"control":"name","name":null}"#, "a string should be"),
        (r#"{"control":"name"}"#, r#""name" is missing"#),
        (
            r#"{"control":"name","name":"a","id":1}"#,
            r#"unknown field "id""#,
        ),
        (r#"{"control":"name","name":"a","name":"b"}"#, "there twice"),
        (r#"{"control":"name","name":"a"} x"#, "it can't be read"),
    ] {
        not_a_name(&format!("{line}\n"), expected);
    }
    for line in [r#"{"control":"name","name":"a"}"#, r#"{"control":"na"#] {
        not_a_name(line, "it is cut");
    }
    let mut line = name_line("").into_bytes();
    line.splice(26..26, *b"\xff");
    let reason = reason(Names::default().add(&line).unwrap_err());
    assert_eq!(reason, "name line 1: it isn't UTF-8");
}

/// Checks that `line`, after a name, is refused for `expected`.
fn not_a_name(line: &str, expected: &str) {
    let lines = name_line("a") + line;
    let reason = reason(Names::read(&mut Cursor::new(lines)).unwrap_err());
    assert!(reason.starts_with("name line 2: "), "{reason}");
    assert!(
        reason.contains(expected),
        "{expected:?} isn't in {reason:?}"
    );
}

#[test]
fn the_names_are_limited_in_length_number_and_size() {
    let long = "x".repeat(MAX_CONTROL - name_line("").len());
    let plan = planned(&[&long], &[&long], &NAMED);
    assert!(plan.refusals.is_empty());
    let over = name_line(&(long + "x"));
    for line in [over.clone(), over.repeat(2), over.replace('\n', "xx")] {
        let reason = reason(Names::read(&mut Cursor::new(line)).unwrap_err());
        assert_eq!(reason, "name line 1: it is over 65536 bytes");
    }

    let mut names = names(&["ab", "cd"]);
    let mut add = |name, max, max_text| {
        (names.add_within(name_line(name).as_bytes(), max, max_text)).map_err(reason)
    };
    assert!(add("e", 2, 9).unwrap_err().ends_with("over 2 names"));
    let over = add("e", 3, 4).unwrap_err();
    assert!(over.ends_with("over 4 bytes together"), "{over}");
    add("e", 3, 5).unwrap();

    let mut full = Names {
        text: Vec::new(),
        ends: vec![0; MAX_OBJECTS as usize - 1],
    };
    full.add(name_line("a").as_bytes()).unwrap();
    let over = reason(full.add(name_line("b").as_bytes()).unwrap_err());
    assert!(over.ends_with("over 1000000 names"), "{over}");
    let mut full = Names {
        text: vec![0; MAX_TEXT - 1],
        ends: Vec::new(),
    };
    full.add(name_line("a").as_bytes()).unwrap();
    let over = reason(full.add(name_line("b").as_bytes()).unwrap_err());
    assert!(over.ends_with("over 268435456 bytes together"), "{over}");
}

#[test]
fn a_target_is_small_and_refusals_are_counted_past_the_limit() {
    assert!(size_of::<Target>() <= 56, "{}", size_of::<Target>());

    let file: Vec<String> = (0..1500).map(|number| number.to_string()).collect();
    let file: Vec<&str> = file.iter().map(String::as_str).collect();
    let plan = planned(&file, &["x", "0"], &NAMED);
    assert_eq!(plan.unnamed.len(), 1499);
    assert_eq!((plan.refusals.len(), plan.more_refusals), (1000, 500));
    assert_eq!(plan.refusals[0].reason, Reason::UnknownName);
}

#[test]
fn a_refusal_is_short_and_printable() {
    let name = "\u{202e}é".repeat(10_000);
    let plan = planned(&["a"], &[&name, "a"], &NAMED);
    let made = Refusal::new(Reason::HoldsData, None, Some(&name), &name);
    for refusal in [&plan.refusals[0], &made] {
        let shown = refusal.name.as_deref().unwrap();
        assert!(shown.chars().count() <= MAX_NAME + 1);
        assert!(refusal.message.chars().count() <= MAX_REASON + 1);
        assert!(!(shown.to_owned() + &refusal.message).contains('\u{202e}'));
    }
}

#[test]
fn a_refusal_is_written_as_the_command_reads_it() {
    for (reason, written) in [
        (Reason::HoldsData, "holdsData"),
        (Reason::UnknownName, "unknownName"),
        (Reason::Unnamed, "unnamed"),
        (Reason::Schema, "schema"),
        (Reason::Value, "value"),
    ] {
        let refusal = Refusal::new(reason, Some(id(SOURCE, "a")), None, "why");
        let id = id(SOURCE, "a").to_string();
        let expected = json!({"reason": written, "id": id, "name": null, "message": "why"});
        assert_eq!(json!(refusal), expected);
    }
}

#[test]
fn only_the_same_import_has_the_same_digest() {
    let objects = ["a", "b", "c"];
    let digest = |file: &Checked, list: &[&str], key: &str, options: &Options| {
        let names = names(list);
        plan(file, Some(&names), key, options).unwrap().digest
    };
    let file = holding(&objects);
    let first = digest(&file, &objects, TARGET, &SKIP);
    assert_eq!(first.len(), 64);
    assert_eq!(digest(&file, &["c", "a", "b"], TARGET, &SKIP), first);
    // Neither changes what is written.
    let checking = Options {
        check: true,
        ..NAMED
    };
    assert_eq!(digest(&file, &objects, TARGET, &checking), first);

    let mut other = holding(&objects);
    other.end.sha256 = "ac".repeat(32);
    let replace = Options {
        replace: true,
        ..SKIP
    };
    // The same targets in another class.
    let targets = planned(&objects, &objects, &SKIP).targets;
    let mut all = vec![
        first,
        digest(&other, &objects, TARGET, &SKIP),
        digest(&file, &objects, SOURCE, &SKIP),
        digest(&file, &objects, TARGET, &replace),
        digest(&file, &["a", "b"], TARGET, &SKIP),
        digest(&file, &["a", "c"], TARGET, &SKIP),
        super::digest(&file, SOURCE, &targets, false),
    ];
    let count = all.len();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), count);

    // With every object under its own ID, names change nothing.
    let kept = plan(&file, None, SOURCE, &KEEP).unwrap().digest;
    assert_eq!(digest(&file, &objects, SOURCE, &NAMED), kept);
}
