//! The scripted tool that other tests rely on must itself keep to its script.

#[path = "support/fake_agent.rs"]
mod fake_agent;

use fake_agent::FakeAgent;
use serde_json::json;
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run(fake: &FakeAgent, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(fake.program())
        .args(args)
        .current_dir(fake.dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // The program may be gone already.
    let _ = stdin.write_all(input.as_bytes());
    drop(stdin);
    child.wait_with_output().unwrap()
}

#[test]
fn arguments_choose_the_part_and_once_counts_starts() {
    let fake = FakeAgent::new(&[
        json!({"raw": "other"}),
        json!({"args": ["--version"]}),
        json!({"raw": "1.2.3"}),
        json!({"args": ["exec", "--json"], "once": true}),
        json!({"exit": 5}),
        json!({"args": ["exec", "--json"]}),
        json!({"read_text": true}),
        json!({"raw": "second"}),
    ]);
    let said = |out: &Output| String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(said(&run(&fake, &["--version"], "")), "1.2.3\n");
    assert_eq!(said(&run(&fake, &["login"], "")), "other\n");
    let first = run(&fake, &["exec", "--json", "-"], "one");
    assert_eq!(first.status.code(), Some(5));
    let second = run(&fake, &["exec", "--json", "-"], "two\nlines");
    assert_eq!(
        (said(&second).as_str(), second.status.code()),
        ("second\n", Some(0))
    );
    assert_eq!(fake.texts(), ["two\nlines"]);
    assert_eq!(fake.starts().len(), 4);
    assert_eq!(fake.off_script(), Vec::<String>::new());
}

#[test]
fn a_wrong_message_ends_the_conversation_visibly() {
    let fake = FakeAgent::new(&[
        json!({"expect": {"method": "a"}, "as": "first"}),
        json!({"expect": {"method": "c"}, "skip_others": true}),
        json!({"send": {"first": "$first/id", "last": "$last/params/list/1", "price": "$5"}}),
        json!({"expect": {"method": "d"}}),
        json!({"note": "never reached"}),
    ]);
    let input = concat!(
        "{\"id\":1,\"method\":\"a\"}\n",
        "{\"id\":2,\"method\":\"b\"}\n",
        "{\"id\":3,\"method\":\"c\",\"params\":{\"list\":[1,\"two\"]}}\n",
        "{\"id\":4,\"method\":\"x\"}\n",
    );
    let out = run(&fake, &[], input);
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer, json!({"first": 1, "last": "two", "price": "$5"}));
    assert_eq!(out.status.code(), Some(97));
    assert!(String::from_utf8_lossy(&out.stderr).contains("expected"));
    assert_eq!(fake.off_script().len(), 1);
    assert_eq!(fake.received().len(), 4);
    assert_eq!(fake.notes(), Vec::<String>::new());
}
