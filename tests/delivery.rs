#[allow(dead_code)]
mod support;

use serde_json::{Value, json};
use support::env::Env;

const EXPECT: &str = r#"{"files":["notes/a.md","b.md"]}"#;

fn env(script: &str) -> Env {
    let env = Env::with("claude", &format!("#!/bin/sh\nmkdir -p notes\n{script}\n"));
    std::fs::write(env.root().join("expect.json"), EXPECT).unwrap();
    env
}

fn both_inputs(script: &str, check: impl Fn(u8, &Value)) {
    let manifest = env(script);
    let path = manifest.root().join("expect.json");
    for (env, expect) in [(env(script), EXPECT), (manifest, path.to_str().unwrap())] {
        let outcome = env.run_in_process("claude-code", &[], &["--expect", expect], false);
        check(outcome.code, &outcome.end());
    }
}

#[test]
fn all_files_delivered() {
    both_inputs("echo a > notes/a.md; echo b > b.md", |code, end| {
        assert_eq!((code, &end["status"]), (0, &json!("finished")));
        assert_eq!(
            end["delivery"],
            json!({"status": "passed", "expected": 2, "ready": 2, "errors": [], "unchanged": []})
        );
    });
}

#[test]
fn missing_and_empty_files_fail_a_finished_run_and_keep_the_runtime_exit_code() {
    both_inputs(": > b.md", |code, end| {
        assert_eq!((code, &end["status"]), (1, &json!("failed")));
        assert_eq!(end["exit_code"], 0);
        assert_eq!(end["detail"], "delivery incomplete");
        assert_eq!(
            end["delivery"],
            json!({"status": "failed", "expected": 2, "ready": 0, "errors": [
                {"path": "notes/a.md", "reason": "missing"},
                {"path": "b.md", "reason": "empty"}
            ], "unchanged": []})
        );
    });
}

#[test]
fn a_failed_runtime_keeps_its_own_failure_and_the_delivery_is_still_checked() {
    both_inputs(
        "echo a > notes/a.md; echo broken >&2; exit 7",
        |code, end| {
            assert_eq!((code, &end["status"]), (1, &json!("failed")));
            assert_eq!(end["exit_code"], 7);
            assert_eq!(end["detail"], "broken");
            assert_eq!(end["delivery"]["status"], "failed");
            assert_eq!(end["delivery"]["ready"], 1);
        },
    );
}

#[test]
fn a_timeout_still_reports_the_delivery() {
    let env = env("echo a > notes/a.md; echo b > b.md; exec sleep 20");
    let extra = ["--expect", EXPECT, "--timeout", "2"];
    let outcome = env.run_in_process("claude-code", &[], &extra, false);
    let end = outcome.end();
    assert_eq!((outcome.code, &end["status"]), (3, &json!("timeout")));
    assert_eq!(end["delivery"]["status"], "passed");
}

#[test]
fn files_left_from_an_earlier_run_are_reported_as_unchanged() {
    let env = env("echo new > b.md");
    std::fs::create_dir(env.work().join("notes")).unwrap();
    std::fs::write(env.work().join("notes/a.md"), "old").unwrap();
    std::fs::write(env.work().join("b.md"), "old").unwrap();
    let extra = ["--expect", EXPECT, "--format", "text"];
    let outcome = env.run_in_process("claude-code", &[], &extra, false);
    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    assert!(
        outcome
            .stdout
            .contains("\n[check] 2/2 files ready  unchanged: notes/a.md\n[end] finished "),
        "{}",
        outcome.stdout
    );
}

#[test]
fn an_invalid_manifest_is_rejected_before_the_runtime_starts() {
    let env = env("touch started");
    let missing = env.root().join("none.json");
    for expect in [
        r#"{"file":["a.md"]}"#,
        r#"{"files":["../a.md"]}"#,
        missing.to_str().unwrap(),
    ] {
        for extra in [
            vec!["--expect", expect],
            vec!["--expect", expect, "--dry-run"],
        ] {
            let outcome = env.run_in_process("claude-code", &[], &extra, false);
            let end = outcome.end();
            assert_eq!((outcome.code, &end["status"]), (2, &json!("rejected")));
            assert!(end["detail"].as_str().unwrap().starts_with("--expect"));
            assert_eq!(end["delivery"], Value::Null);
        }
    }
    assert!(!env.work().join("started").exists());
}

#[test]
fn a_file_agentrun_writes_itself_cannot_be_expected() {
    let env = env("touch started");
    let own = env.work().join("own.jsonl");
    for option in ["--raw", "--event-log"] {
        let extra = [
            "--expect",
            r#"{"files":["own.jsonl"]}"#,
            option,
            own.to_str().unwrap(),
        ];
        let outcome = env.run_in_process("claude-code", &[], &extra, false);
        assert_eq!(outcome.code, 2);
        assert_eq!(
            outcome.end()["detail"],
            format!(r#"--expect: "own.jsonl" is the file agentrun writes for {option}"#)
        );
        assert!(!own.exists());
    }
    assert!(!env.work().join("started").exists());
}

#[test]
fn without_expect_the_delivery_is_null_and_text_has_no_check_line() {
    let env = env("true");
    let outcome = env.run_in_process("claude-code", &[], &[], false);
    assert_eq!(outcome.code, 0);
    assert_eq!(outcome.end()["delivery"], Value::Null);
    let outcome = env.run_in_process("claude-code", &[], &["--format", "text"], false);
    assert!(!outcome.stdout.contains("[check]"), "{}", outcome.stdout);
}
