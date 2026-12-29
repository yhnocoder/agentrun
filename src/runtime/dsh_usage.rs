use std::fs::File;
use std::io::{BufRead, BufReader};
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
    let mut found = false;
    for project in subdirectories(sessions)? {
        for session in subdirectories(&project)? {
            if session.file_name().is_some_and(|name| name == main) {
                continue;
            }
            let session = read_session(&session)?;
            usage.calls.extend(session.calls);
            usage.unfinished |= session.unfinished;
            found = true;
        }
    }
    found.then_some(usage)
}

fn read_session(session: &Path) -> Option<SubagentUsage> {
    if !has_plain_log(session) {
        return None;
    }
    let mut lines = BufReader::new(File::open(session.join(PLAIN_LOG)).ok()?)
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.ok()?).ok());
    let header = lines.next()??;
    if header["version"] != LOG_VERSION || header["origin"] != SUBAGENT_ORIGIN {
        return None;
    }
    let mut in_copied_history = header["isSeeded"] == true;
    let mut usage = SubagentUsage::default();
    for line in lines {
        let line = line?;
        let data = &line["data"];
        match line["type"].as_str()? {
            END_OF_COPIED_HISTORY => in_copied_history = false,
            _ if in_copied_history => {}
            TURN_START => usage.unfinished = true,
            TURN_END => usage.unfinished = false,
            MODEL_CALL => {
                if !data["usage"].is_object() {
                    return None;
                }
                let model = optional_string(&data["message"]["source"]["model"]);
                usage.calls.push((model, counts(&data["usage"])));
            }
            _ if data["usage"].is_object() => return None,
            _ => {}
        }
    }
    (!in_copied_history).then_some(usage)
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
        let turn = |calls: &[Value]| [&[event(TURN_START)], calls, &[event(TURN_END)]].concat();
        let new = [
            vec![header(4, "subagent", false)],
            turn(&[call(1), call(2)]),
        ]
        .concat();
        let fork = [
            vec![header(4, "subagent", true)],
            turn(&[call(100)]),
            vec![event(END_OF_COPIED_HISTORY)],
            turn(&[call(3)]),
        ]
        .concat();
        write(sessions, "new", &new);
        write(sessions, "fork", &fork);
        let usage = read(sessions, MAIN).unwrap();
        assert_eq!(inputs(&usage), [Some(1), Some(2), Some(3)]);
        assert_eq!(usage.calls[0].0.as_deref(), Some("m"));
        assert!(!usage.unfinished);
        write(
            sessions,
            "stopped",
            &[header(4, "subagent", false), event(TURN_START), call(4)],
        );
        let usage = read(sessions, MAIN).unwrap();
        assert_eq!(inputs(&usage).last(), Some(&Some(4)));
        assert!(usage.unfinished);
    }

    #[test]
    fn a_log_that_is_not_understood_gives_no_usage() {
        let subagent = header(4, "subagent", false);
        for lines in [
            vec![],
            vec![header(5, "subagent", false), call(1)],
            vec![header(4, "other", false), call(1)],
            vec![header(4, "subagent", true), call(1)],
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
    fn a_truncated_line_a_link_and_a_compressed_log_give_no_usage() {
        let root = tempfile::tempdir().unwrap();
        let good = [header(4, "subagent", false), call(1)];
        let dir = write(root.path(), "s", &good);
        let log = dir.join(PLAIN_LOG);
        let text = std::fs::read_to_string(&log).unwrap();
        std::fs::write(&log, &text[..text.len() - 5]).unwrap();
        assert_eq!(read(root.path(), MAIN), None);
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
