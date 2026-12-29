use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::dsh::counts;
use crate::json::optional_string;
use crate::output::TokenCounts;

const PLAIN_LOG: &str = "session.v4.jsonl";
const LOG_VERSION: u64 = 4;
const SUBAGENT_ORIGIN: &str = "subagent";
const END_OF_COPIED_HISTORY: &str = "session/end-seed";
const MODEL_CALL: &str = "assistant/message";
const TURN_START: &str = "turn/start";
const TURN_END: &str = "turn/end";
const COMPLETED: &str = "completed";
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Default, PartialEq)]
pub struct SubagentUsage {
    pub calls: Vec<(Option<String>, TokenCounts)>,
    pub unfinished: bool,
}

pub fn has_plain_log(session: &Path) -> bool {
    is_file(&session.join(PLAIN_LOG))
}

pub fn read(sessions: &Path, main: &str) -> Option<SubagentUsage> {
    let mut usage = SubagentUsage::default();
    let mut remaining = MAX_TOTAL_BYTES;
    let mut found = false;
    for project in subdirectories(sessions)? {
        for session in subdirectories(&project)? {
            if session.file_name().is_some_and(|name| name == main) {
                continue;
            }
            let session = read_session(&session, &mut remaining)?;
            usage.calls.extend(session.calls);
            usage.unfinished |= session.unfinished;
            found = true;
        }
    }
    found.then_some(usage)
}

fn read_session(session: &Path, remaining: &mut u64) -> Option<SubagentUsage> {
    let path = session.join(PLAIN_LOG);
    if !is_file(&path) {
        return None;
    }
    *remaining = remaining.checked_sub(std::fs::metadata(&path).ok()?.len())?;
    let mut log = BufReader::new(File::open(&path).ok()?);
    let header: Value = serde_json::from_slice(&next_line(&mut log)?).ok()?;
    if header["version"] != LOG_VERSION || header["origin"] != SUBAGENT_ORIGIN {
        return None;
    }
    let mut own_history = header["isSeeded"] != true;
    let mut open_turn = false;
    let mut cut_short = false;
    let mut calls = Vec::new();
    loop {
        let line = next_line(&mut log)?;
        if line.is_empty() {
            break;
        }
        if !line.ends_with(b"\n") {
            cut_short = true;
            break;
        }
        let line: Value = serde_json::from_slice(&line).ok()?;
        let data = &line["data"];
        let usage = &data["usage"];
        match line["type"].as_str()? {
            END_OF_COPIED_HISTORY if data["inherited"] == true => {
                own_history = true;
                open_turn = false;
                cut_short = false;
                calls.clear();
            }
            TURN_START => open_turn = true,
            TURN_END => {
                open_turn = false;
                cut_short |= data["reason"]["kind"] != COMPLETED;
            }
            MODEL_CALL if usage.is_object() => {
                let model = optional_string(&data["message"]["source"]["model"]);
                calls.push((model, counts(usage)));
            }
            MODEL_CALL if data["interrupted"] == true => cut_short = true,
            MODEL_CALL => return None,
            _ if usage.is_object() => return None,
            _ => {}
        }
    }
    if !own_history {
        calls.clear();
    }
    Some(SubagentUsage {
        calls,
        unfinished: open_turn || cut_short || !own_history,
    })
}

fn next_line(log: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    log.take(MAX_LINE_BYTES).read_until(b'\n', &mut line).ok()?;
    ((line.len() as u64) < MAX_LINE_BYTES).then_some(line)
}

fn subdirectories(dir: &Path) -> Option<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        if entry.file_type().ok()?.is_dir() {
            found.push(entry.path());
        }
    }
    Some(found)
}

fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const MAIN: &str = "session-main";

    fn header(version: u64, origin: &str, seeded: bool) -> Value {
        json!({"type": "session", "version": version, "origin": origin, "isSeeded": seeded})
    }

    fn event(kind: &str) -> Value {
        json!({"type": kind, "data": {}})
    }

    fn turn(calls: &[Value]) -> Vec<Value> {
        let end = json!({"type": TURN_END, "data": {"turn": 1, "reason": {"kind": "completed"}}});
        [&[event(TURN_START)], calls, &[end]].concat()
    }

    fn end_of_copied_history() -> Value {
        json!({"type": END_OF_COPIED_HISTORY, "data": {"inherited": true}})
    }

    fn call(input: u64) -> Value {
        let usage = json!({"inputTokens": input, "outputTokens": 1});
        json!({"type": MODEL_CALL, "data": {
            "message": {"source": {"model": "m"}},
            "usage": usage,
            "stream": [{"chunk": {"usage": usage}}]
        }})
    }

    fn write(sessions: &Path, name: &str, lines: &[Value]) -> PathBuf {
        let dir = sessions.join("--work--").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(dir.join(PLAIN_LOG), text).unwrap();
        dir
    }

    fn inputs(usage: &SubagentUsage) -> Vec<Option<u64>> {
        let mut inputs: Vec<_> = usage
            .calls
            .iter()
            .map(|(_, counts)| counts.input_tokens)
            .collect();
        inputs.sort();
        inputs
    }

    #[test]
    fn calls_of_every_subagent_are_read_without_the_main_session_and_copied_history() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path();
        write(sessions, MAIN, &[json!("not read")]);
        assert_eq!(read(sessions, MAIN), None);
        let new = [
            vec![header(4, "subagent", false)],
            turn(&[call(1), call(2)]),
        ]
        .concat();
        let fork = [
            vec![header(4, "subagent", true)],
            turn(&[call(100)]),
            vec![event(END_OF_COPIED_HISTORY)],
            turn(&[call(200)]),
            vec![end_of_copied_history()],
            turn(&[call(300)]),
            vec![end_of_copied_history()],
            turn(&[call(3)]),
        ]
        .concat();
        write(sessions, "new", &new);
        write(sessions, "fork", &fork);
        let usage = read(sessions, MAIN).unwrap();
        assert_eq!(inputs(&usage), [Some(1), Some(2), Some(3)]);
        assert_eq!(usage.calls[0].0.as_deref(), Some("m"));
        assert!(!usage.unfinished);
    }

    #[test]
    fn a_subagent_that_was_cut_short_keeps_the_known_calls_and_is_unfinished() {
        let subagent = header(4, "subagent", false);
        let interrupted = json!({"type": MODEL_CALL, "data": {"interrupted": true}});
        let aborted = json!({"type": TURN_END, "data": {"reason": {"kind": "aborted"}}});
        let open = [event(TURN_START), call(1)];
        for (lines, known) in [
            (
                [std::slice::from_ref(&subagent), &open[..]].concat(),
                vec![Some(1)],
            ),
            (
                [
                    std::slice::from_ref(&subagent),
                    &open[..],
                    &[interrupted, aborted.clone()],
                ]
                .concat(),
                vec![Some(1)],
            ),
            (
                [
                    std::slice::from_ref(&subagent),
                    &open[..],
                    &[aborted],
                    &turn(&[call(2)]),
                ]
                .concat(),
                vec![Some(1), Some(2)],
            ),
            (
                [vec![header(4, "subagent", true)], turn(&[call(100)])].concat(),
                vec![],
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            write(root.path(), "s", &lines);
            let usage = read(root.path(), MAIN).unwrap();
            assert_eq!(inputs(&usage), known, "{lines:?}");
            assert!(usage.unfinished, "{lines:?}");
        }
        let root = tempfile::tempdir().unwrap();
        let lines = [vec![subagent], turn(&[call(1)]), turn(&[call(2)])].concat();
        let log = write(root.path(), "s", &lines).join(PLAIN_LOG);
        let text = std::fs::read_to_string(&log).unwrap();
        std::fs::write(&log, &text[..text.len() - 5]).unwrap();
        let usage = read(root.path(), MAIN).unwrap();
        assert_eq!(inputs(&usage), [Some(1), Some(2)]);
        assert!(usage.unfinished);
    }

    #[test]
    fn oversized_logs_give_no_usage() {
        let subagent = header(4, "subagent", false);
        for size in [MAX_LINE_BYTES + 1024, 100 * 1024 * MAX_LINE_BYTES] {
            let root = tempfile::tempdir().unwrap();
            let log = write(root.path(), "s", &[subagent.clone(), call(1)]).join(PLAIN_LOG);
            let file = std::fs::OpenOptions::new().write(true).open(log).unwrap();
            file.set_len(size).unwrap();
            assert_eq!(read(root.path(), MAIN), None);
        }
    }

    #[test]
    fn a_log_that_is_not_understood_gives_no_usage() {
        let subagent = header(4, "subagent", false);
        for lines in [
            vec![],
            vec![header(5, "subagent", false), call(1)],
            vec![header(4, "other", false), call(1)],
            vec![subagent.clone(), json!(1)],
            vec![subagent.clone(), event(MODEL_CALL)],
            vec![
                subagent.clone(),
                json!({"type": "x", "data": {"usage": {"inputTokens": 1}}}),
            ],
        ] {
            let root = tempfile::tempdir().unwrap();
            write(root.path(), "good", &[subagent.clone(), call(1)]);
            write(root.path(), "bad", &lines);
            assert_eq!(read(root.path(), MAIN), None, "{lines:?}");
        }
    }

    #[test]
    fn a_link_and_a_compressed_log_give_no_usage() {
        let root = tempfile::tempdir().unwrap();
        let good = [header(4, "subagent", false), call(1)];
        let dir = write(root.path(), "s", &good);
        let log = dir.join(PLAIN_LOG);
        let text = std::fs::read_to_string(&log).unwrap();
        let outside = root.path().join("outside");
        std::fs::write(&outside, &text).unwrap();
        std::fs::remove_file(&log).unwrap();
        std::os::unix::fs::symlink(&outside, &log).unwrap();
        assert_eq!(read(root.path(), MAIN), None);
        std::fs::remove_file(&log).unwrap();
        std::fs::write(dir.join(format!("{PLAIN_LOG}.zstd")), "").unwrap();
        assert_eq!(read(root.path(), MAIN), None);
    }
}
