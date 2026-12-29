#[allow(dead_code)]
mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::env::Env;

const SECRET: &str = "SECRET";

const PARALLEL: &str = r#"#!/bin/sh
echo SECRET > SECRET.md
echo SECRET >&2
cat <<'EOF'
{"record":"tool_start","id":"t1","parent":null,"name":"Bash","summary":"Bash: cat /SECRET"}
{"record":"subagent_start","id":"s1","parent":null,"kind":"Explore","model":"haiku","description":"SECRET"}
{"record":"tool_start","id":"t2","parent":"s1","name":"Read","summary":"Read: SECRET.md"}
{"record":"text","parent":null,"text":"SECRET"}
{"record":"tool_end","id":"t2","denied":false,"error":false}
{"record":"usage","parent":"s1","model":"m","input_tokens":3,"output_tokens":4,"cache_read_tokens":0,"cache_write_tokens":0}
{"record":"subagent_end","id":"s1","status":"finished"}
{"record":"tool_end","id":"t1","denied":true}
{"record":"result","text":"SECRET"}
{"record":"fail","detail":"SECRET"}
EOF
"#;

fn logged(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn log_has_the_listed_fields_only() {
    let env = Env::with("claude", PARALLEL);
    let log = env.root().join("SECRET.jsonl");
    std::fs::write(&log, "old content\n").unwrap();
    let outcome = env.run_in_process(
        "claude-code",
        &[],
        &[
            "--format",
            "text",
            "--event-log",
            log.to_str().unwrap(),
            "--env",
            "NAME_SECRET=SECRET",
            "--expect",
            r#"{"files":["SECRET.md","SECRET-2.md"]}"#,
            "--",
            "--SECRET",
        ],
        false,
    );
    assert_eq!(outcome.code, 1, "{}", outcome.stdout);
    assert!(outcome.stdout.contains(SECRET));
    let content = std::fs::read_to_string(&log).unwrap();
    assert!(!content.contains(SECRET), "{content}");
    let events = logged(&log);
    for event in &events {
        assert_eq!(event["schema"], 1);
        assert!(event["time"].is_string());
        if ["tool", "subagent_end", "end"].contains(&event["type"].as_str().unwrap()) {
            assert!(event["duration_ms"].is_u64(), "{event}");
        }
    }
    let events: Vec<Value> = events.into_iter().map(support::without_timing).collect();
    let counts = |input, output| json!({"input_tokens": input, "output_tokens": output, "cache_read_tokens": 0, "cache_write_tokens": 0, "cost_usd": null});
    let with = |mut base: Value, fields: Value| {
        base.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        base
    };
    let by_model = json!({"by_model": {"m": counts(3, 4)}});
    assert_eq!(
        events,
        [
            json!({"schema": 1, "type": "start", "runtime": "claude-code", "model": null}),
            json!({"schema": 1, "type": "tool_start", "id": "t1", "parent": null, "name": "Bash"}),
            json!({"schema": 1, "type": "subagent_start", "id": "s1", "parent": null, "number": 1, "kind": "Explore", "model": "haiku"}),
            json!({"schema": 1, "type": "tool_start", "id": "t2", "parent": "s1", "name": "Read"}),
            json!({"schema": 1, "type": "tool", "id": "t2", "parent": "s1", "name": "Read", "denied": false, "error": false}),
            with(
                json!({"schema": 1, "type": "usage", "parent": "s1", "model": "m", "context_tokens": 3}),
                counts(3, 4)
            ),
            json!({"schema": 1, "type": "subagent_end", "id": "s1", "status": "finished", "usage": with(counts(3, 4), by_model.clone())}),
            json!({"schema": 1, "type": "tool", "id": "t1", "parent": null, "name": "Bash", "denied": true, "error": false}),
            json!({"schema": 1, "type": "end", "status": "failed", "exit_code": 0,
            "delivery": {"status": "failed", "expected": 2, "ready": 1},
            "usage": with(
                with(counts(3, 4), by_model),
                json!({"coverage": {"tokens": "all", "cost": null, "subagents": "none"}})
            )}),
        ]
    );
}

#[test]
fn log_is_readable_after_agentrun_is_killed() {
    let env = Env::with(
        "claude",
        concat!(
            "#!/bin/sh\ncat <<'EOF'\n",
            r#"{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","model":"m","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"sleep 5"}}]}}"#,
            "\nEOF\nexec sleep 5\n"
        ),
    );
    let log = env.root().join("log.jsonl");
    let mut child = env
        .command(&[
            "claude-code",
            "--sandbox",
            "off",
            "--cwd",
            "work",
            "--event-log",
            "log.jsonl",
            "--prompt",
            "hi",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&log).is_ok_and(|text| text.contains("tool_start")) {
        assert!(Instant::now() < deadline, "no tool_start in the log");
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let events = logged(&log);
    assert_eq!(events.last().unwrap()["type"], "tool_start");
    assert_eq!(events.last().unwrap()["id"], "t1");
}

#[test]
fn rejected_and_dry_runs_write_no_log() {
    let env = Env::with("claude", "#!/bin/sh\n");
    let log = env.root().join("log.jsonl");
    let log = log.to_str().unwrap();
    for extra in [
        vec!["--event-log", log, "--dry-run"],
        vec!["--event-log", log, "--allow-host", "x"],
    ] {
        env.run_in_process("claude-code", &[], &extra, false);
        assert!(!Path::new(log).exists(), "{extra:?}");
    }
    let missing = env.root().join("none/log.jsonl");
    let extra = ["--event-log", missing.to_str().unwrap()];
    let outcome = env.run_in_process("claude-code", &[], &extra, false);
    assert_eq!(outcome.code, 2);
    let detail = outcome.end()["detail"].as_str().unwrap().to_string();
    assert!(detail.starts_with("cannot create event log "), "{detail}");
}

#[test]
fn the_raw_file_cannot_be_the_event_log() {
    let env = Env::with("claude", "#!/bin/sh\n");
    let log = env.root().join("log.jsonl");
    let rejected = |same: &Path| {
        let extra = [
            "--event-log",
            log.to_str().unwrap(),
            "--raw",
            same.to_str().unwrap(),
        ];
        let outcome = env.run_in_process("claude-code", &[], &extra, false);
        assert_eq!(outcome.code, 2);
        assert_eq!(
            outcome.end()["detail"],
            "--raw and --event-log name the same file"
        );
    };
    rejected(&env.root().join("./log.jsonl"));
    assert!(!log.exists());
    std::fs::write(&log, "older\n").unwrap();
    let linked = env.root().join("linked.jsonl");
    std::fs::hard_link(&log, &linked).unwrap();
    rejected(&linked);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "older\n");
}

#[test]
fn a_run_rejected_while_setting_up_keeps_the_older_log() {
    let env = Env::with("codex", "#!/bin/sh\n");
    let log = env.root().join("log.jsonl");
    std::fs::write(&log, "older\n").unwrap();
    let output = env
        .command(&[
            "codex",
            "--sandbox",
            "off",
            "--event-log",
            "log.jsonl",
            "--prompt",
            "hi",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("codex login file"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "older\n");
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_write_is_reported_once_and_does_not_change_the_result() {
    let env = Env::with("claude", PARALLEL);
    let run = |extra: &[&str]| env.run_in_process("claude-code", &[], extra, false);
    let plain = run(&[]);
    let full = run(&["--event-log", "/dev/full"]);
    assert_eq!(full.code, plain.code);
    assert_eq!(full.stripped(), plain.stripped());
    assert_eq!(
        full.stderr.matches("cannot write the event log").count(),
        1,
        "{}",
        full.stderr
    );
}

#[test]
fn a_log_inside_the_working_directory_gets_a_note() {
    if !support::sandbox_available() {
        eprintln!("skipped: the sandbox is not available");
        return;
    }
    let env = Env::with("claude", "#!/bin/sh\n");
    let run = |log: &Path| {
        let extra = [
            "--sandbox",
            "on",
            "--format",
            "text",
            "--event-log",
            log.to_str().unwrap(),
        ];
        env.run_in_process("pi", &[], &extra, false).stdout
    };
    env.install("pi", "#!/bin/sh\n");
    let inside = env.work().join("log.jsonl");
    let note = format!(
        "[note] --event-log {} is inside the working directory. The agent can change the event log\n",
        inside.display()
    );
    let stdout = run(&inside);
    assert!(stdout.starts_with(&note), "{stdout}");
    let stdout = run(&env.root().join("log.jsonl"));
    assert!(!stdout.contains("[note]"), "{stdout}");
}
