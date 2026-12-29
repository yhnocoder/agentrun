use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::{Adapter, Failure, Invocation, Launch, Version, display_path};
use crate::cli::{NetworkMode, RunArgs, Runtime};
use crate::image::Image;
use crate::json::{first_line, joined_text, last_in_file, optional_string, string};
use crate::network::{HostRule, PORT_PLACEHOLDER, ProxyEndpoint};
use crate::output::{Record, SandboxKind, Scope, SubagentStatus, SubagentUse, TokenCounts, Usage};
use crate::session::Session;
use crate::transcript::{Transcript, find_file};

pub(crate) const MIN_VERSION: Version = Version(2, 1, 288);
pub(crate) const SERVICE_HOST: &str = "api.anthropic.com";
const CONFIG_DIR_VARIABLE: &str = "CLAUDE_CONFIG_DIR";
const CONFIG_HOME_SUBDIR: &str = ".claude";
const LOGIN_FILE: &str = ".credentials.json";
const PROJECTS_SUBDIR: &str = "projects";
const TOOLS: [&str; 7] = ["Read", "Edit", "Write", "Glob", "Grep", "Bash", "Task"];
const ALLOWED_WITHOUT_SANDBOX: [&str; 6] = ["Read", "Edit", "Write", "Glob", "Grep", "Task"];
const ALLOWED_WITH_SANDBOX: [&str; 4] = ["Read", "Glob", "Grep", "Bash"];
const PATH_TOOLS: [&str; 2] = ["Edit", "Write"];
const PATTERN_CHARACTERS: [char; 7] = ['\\', '*', '?', '[', ']', '{', '}'];
const WEB_FETCH_TOOL: &str = "WebFetch";
const WEB_SEARCH_TOOL: &str = "WebSearch";
const SOCAT_LISTEN_VARIABLE: &str = "SOCAT_DEFAULT_LISTEN_IP";
const SOCAT_LISTEN_IPV4: &str = "4";
const AUTO_MEMORY_VARIABLE: &str = "CLAUDE_CODE_DISABLE_AUTO_MEMORY";
const AUTO_MEMORY_DISABLED: &str = "1";
const AUTO_MEMORY_SUBDIR: &str = "claude-memory";
const SAVED_TOTAL: &str = "cost-state";
const SAVED_CALL: &str = "assistant";
const SUBAGENT_TOOL: &str = "Task";
const SUBAGENT_TOOL_NAMES: [&str; 2] = ["Agent", "Task"];
const HANDBACK_TOOL: &str = "SubagentHandback";
const SYNTHETIC_MODEL: &str = "<synthetic>";
const DEFAULT_SUBAGENT_KIND: &str = "general-purpose";
const NO_RESULT_DETAIL: &str = "runtime exited with code 0 without a result event";
const TOOL_USE_ERROR_TAG: &str = "<tool_use_error>";
const SETTINGS_DENIALS: [&str; 2] = [
    "denied by your permission settings",
    "Read deny rule in your permission settings",
];

#[derive(Default)]
pub struct ClaudeCode {
    cwd: PathBuf,
    no_subagents: bool,
    prompt_echoed: bool,
    subagents: HashSet<String>,
    denied: HashSet<String>,
    pending_usages: Vec<PendingUsage>,
    call_ids: HashMap<Option<String>, String>,
    last_result: Option<LastResult>,
    resumed: bool,
    earlier: Option<Reported>,
    session_id: String,
    saving: Saving,
}

#[derive(Default, PartialEq, Eq)]
enum Saving {
    #[default]
    Off,
    FromProjects(PathBuf),
    InPlace,
}

struct LastResult {
    is_error: bool,
    text: Option<String>,
    reported: Option<Reported>,
    this_run_only: bool,
    later_calls: Vec<PendingUsage>,
    subagent_call_continued: bool,
}

struct Reported {
    by_model: Vec<(String, TokenCounts)>,
    total_cost_usd: Option<f64>,
}

impl Reported {
    fn read(models: &Value, total_cost_usd: &Value) -> Option<Reported> {
        Some(Reported {
            by_model: models
                .as_object()?
                .iter()
                .map(|(model, usage)| (model.clone(), model_usage_counts(usage)))
                .collect(),
            total_cost_usd: total_cost_usd.as_f64(),
        })
    }

    fn since(&self, earlier: &Reported) -> Option<Reported> {
        let cost = |total_cost_usd| TokenCounts {
            cost_usd: total_cost_usd,
            ..TokenCounts::default()
        };
        let mut by_model = self.by_model.clone();
        for (model, before) in &earlier.by_model {
            let (_, now) = by_model.iter_mut().find(|(name, _)| name == model)?;
            *now = now.since(before)?;
        }
        by_model.retain(|(_, counts)| counts.total() > 0);
        Some(Reported {
            by_model,
            total_cost_usd: cost(self.total_cost_usd)
                .since(&cost(earlier.total_cost_usd))?
                .cost_usd,
        })
    }
}

impl LastResult {
    fn note_call(&mut self, new_call: bool, call: &PendingUsage) {
        let known = self
            .later_calls
            .iter_mut()
            .find(|later| later.message_id == call.message_id);
        match known {
            Some(later) => *later = call.clone(),
            None if new_call => self.later_calls.push(call.clone()),
            None => self.subagent_call_continued |= call.parent.is_some(),
        }
    }

    fn run_usage(&self) -> Option<Usage> {
        let reported = self.reported.as_ref()?;
        let models = reported
            .by_model
            .iter()
            .map(|(model, counts)| (Some(model.as_str()), counts));
        let later = self
            .later_calls
            .iter()
            .map(|call| (call.model.as_deref(), &call.counts));
        let mut usage = Usage::sum(models.chain(later));
        if !self.later_calls.is_empty() {
            usage.totals.cost_usd = None;
            for counts in usage.by_model.values_mut() {
                counts.cost_usd = None;
            }
        } else if !reported.by_model.is_empty() && reported.total_cost_usd.is_some() {
            usage.totals.cost_usd = reported.total_cost_usd;
        }
        Some(usage)
    }
}

#[derive(Clone)]
struct PendingUsage {
    parent: Option<String>,
    message_id: String,
    model: Option<String>,
    counts: TokenCounts,
}

#[derive(Serialize)]
struct PromptLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    message: PromptMessage<'a>,
}

#[derive(Serialize)]
struct PromptMessage<'a> {
    role: &'static str,
    content: PromptContent<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum PromptContent<'a> {
    Text(&'a str),
    Blocks(Vec<PromptBlock<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum PromptBlock<'a> {
    Image { source: ImageSource },
    Text { text: &'a str },
}

#[derive(Serialize)]
struct ImageSource {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: &'static str,
    data: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Settings<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    permissions: Option<PermissionSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_memory_directory: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sandbox: Option<SandboxSettings<'a>>,
}

#[derive(Serialize)]
struct PermissionSettings {
    deny: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SandboxSettings<'a> {
    enabled: bool,
    fail_if_unavailable: bool,
    auto_allow_bash_if_sandboxed: bool,
    allow_unsandboxed_commands: bool,
    filesystem: FilesystemSettings<'a>,
    network: NetworkSettings,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FilesystemSettings<'a> {
    allow_write: [&'a str; 2],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    deny_read: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkSettings {
    allowed_domains: [&'static str; 0],
    #[serde(skip_serializing_if = "Option::is_none")]
    http_proxy_port: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    socks_proxy_port: Option<Value>,
}

impl ClaudeCode {
    pub fn new() -> ClaudeCode {
        ClaudeCode::default()
    }

    fn translate_assistant(&mut self, line: &Value) -> Vec<Record> {
        let message = &line["message"];
        let parent = optional_string(&line["parent_tool_use_id"]);
        let synthetic = message["model"].as_str() == Some(SYNTHETIC_MODEL);
        let mut records = Vec::new();
        if !synthetic {
            records.extend(self.note_usage(parent.clone(), message));
        }
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => records.push(Record::Text {
                    parent: parent.clone(),
                    text: string(&block["text"]),
                }),
                Some("tool_use") if !synthetic => {
                    records.extend(self.tool_use(parent.clone(), block));
                }
                _ => {}
            }
        }
        records
    }

    fn note_usage(&mut self, parent: Option<String>, message: &Value) -> Vec<Record> {
        let message_id = string(&message["id"]);
        let model = optional_string(&message["model"]);
        let counts = counts(&message["usage"]);
        let new_call = self.call_ids.get(&parent) != Some(&message_id);
        let call = PendingUsage {
            parent: parent.clone(),
            message_id: message_id.clone(),
            model,
            counts,
        };
        if let Some(result) = &mut self.last_result {
            result.note_call(new_call, &call);
        }
        let mut records = Vec::new();
        match self
            .pending_usages
            .iter_mut()
            .find(|pending| pending.parent == parent)
        {
            Some(pending) => {
                if pending.message_id != message_id {
                    records.push(usage_record(pending));
                }
                *pending = call;
            }
            None => self.pending_usages.push(call),
        }
        if new_call {
            self.call_ids.insert(parent.clone(), message_id);
            records.push(Record::CallStart {
                parent: parent.clone(),
            });
        }
        records.push(Record::CallUsage { parent, counts });
        records
    }

    fn flush_usages(&mut self) -> Vec<Record> {
        self.pending_usages
            .drain(..)
            .map(|pending| usage_record(&pending))
            .collect()
    }

    fn tool_use(&mut self, parent: Option<String>, block: &Value) -> Option<Record> {
        let id = string(&block["id"]);
        let name = string(&block["name"]);
        let input = &block["input"];
        if SUBAGENT_TOOL_NAMES.contains(&name.as_str()) {
            self.subagents.insert(id.clone());
            return Some(Record::SubagentStart {
                id,
                parent,
                kind: input["subagent_type"]
                    .as_str()
                    .unwrap_or(DEFAULT_SUBAGENT_KIND)
                    .to_string(),
                model: optional_string(&input["model"]),
                description: first_line(input["description"].as_str().unwrap_or_default())
                    .to_string(),
            });
        }
        if name == HANDBACK_TOOL {
            return None;
        }
        let summary = tool_summary(&name, input, &self.cwd);
        Some(Record::ToolStart {
            id,
            parent,
            name,
            summary,
        })
    }

    fn translate_user(&mut self, line: &Value) -> Vec<Record> {
        if line["isReplay"] == Value::Bool(true) {
            if self.prompt_echoed {
                return Vec::new();
            }
            self.prompt_echoed = true;
            return vec![Record::PromptEcho {
                text: joined_text(&line["message"]["content"]),
            }];
        }
        let mut records = Vec::new();
        for block in line["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_result")
        {
            let id = string(&block["tool_use_id"]);
            let is_error = block["is_error"] == Value::Bool(true);
            if self.subagents.contains(&id) {
                if line["tool_use_result"]["status"] == "async_launched" {
                    continue;
                }
                let status = if is_error {
                    SubagentStatus::Failed
                } else {
                    SubagentStatus::Finished
                };
                records.extend(self.flush_usages());
                records.push(Record::SubagentEnd { id, status });
            } else {
                let denied = self.denied.contains(&id) || denied_by_settings(block);
                records.push(Record::ToolEnd {
                    id,
                    denied,
                    error: Some(is_error),
                });
            }
        }
        records
    }

    fn translate_system(&mut self, line: &Value) -> Vec<Record> {
        match line["subtype"].as_str() {
            Some("init") => {
                let has_subagent_tool = line["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(|tool| tool == SUBAGENT_TOOL));
                if self.no_subagents && has_subagent_tool {
                    vec![Record::Debug(format!(
                        "subagents: {SUBAGENT_TOOL} is in the tool list despite --no-subagents"
                    ))]
                } else {
                    Vec::new()
                }
            }
            Some("permission_denied") => {
                self.denied.insert(string(&line["tool_use_id"]));
                Vec::new()
            }
            Some("task_notification") => {
                let id = string(&line["tool_use_id"]);
                if !self.subagents.contains(&id) {
                    return Vec::new();
                }
                let status = if line["status"] == "completed" {
                    SubagentStatus::Finished
                } else {
                    SubagentStatus::Failed
                };
                let mut records = self.flush_usages();
                records.push(Record::SubagentEnd { id, status });
                records
            }
            _ => Vec::new(),
        }
    }
}

impl Adapter for ClaudeCode {
    fn runtime(&self) -> Runtime {
        Runtime::ClaudeCode
    }

    fn check_args(&self, _args: &RunArgs) -> Result<(), String> {
        Ok(())
    }

    fn launch(&mut self, executable: &Path, invocation: &Invocation) -> Result<Launch, String> {
        self.cwd = invocation.cwd.clone();
        self.no_subagents = invocation.args.no_subagents;
        self.session_id = match &invocation.resume {
            Some(saved) => saved.id.clone(),
            None => Uuid::new_v4().to_string(),
        };
        self.resumed = invocation.resume.is_some();
        self.earlier = invocation.resume.as_ref().and_then(|saved| {
            last_in_file(&saved.file, &[SAVED_TOTAL, SAVED_CALL], |line| {
                match line["type"].as_str() {
                    Some(SAVED_TOTAL) => {
                        Some(Reported::read(&line["modelUsage"], &line["totalCostUSD"]))
                    }
                    Some(SAVED_CALL) => Some(None),
                    _ => None,
                }
            })
            .flatten()
        });
        self.saving = match (&invocation.args.session_dir, &invocation.resume) {
            (None, _) => Saving::Off,
            (Some(_), Some(_)) => Saving::InPlace,
            (Some(_), None) => invocation
                .session
                .runtime_dir(&invocation.cwd, CONFIG_DIR_VARIABLE, CONFIG_HOME_SUBDIR)
                .map(|dir| Saving::FromProjects(dir.join(PROJECTS_SUBDIR)))
                .unwrap_or(Saving::Off),
        };
        let sandboxed = invocation.sandbox.runs();
        let cwd = invocation.cwd.to_string_lossy();
        let tempdir = invocation.tempdir.to_string_lossy();
        let memory_dir = invocation.tempdir.join(AUTO_MEMORY_SUBDIR);
        let mut tools: Vec<&str> = TOOLS.to_vec();
        let mut allowed: Vec<String> = if sandboxed {
            let mut rules: Vec<String> = ALLOWED_WITH_SANDBOX
                .iter()
                .map(|tool| tool.to_string())
                .collect();
            for dir in [&cwd, &tempdir] {
                for tool in PATH_TOOLS {
                    rules.push(path_rule(tool, dir, "/**"));
                }
            }
            rules.push(SUBAGENT_TOOL.to_string());
            rules
        } else {
            ALLOWED_WITHOUT_SANDBOX
                .iter()
                .map(|tool| tool.to_string())
                .collect()
        };
        if invocation.args.no_subagents {
            tools.retain(|tool| *tool != SUBAGENT_TOOL);
            allowed.retain(|tool| tool != SUBAGENT_TOOL);
        }
        match invocation.args.network {
            NetworkMode::None => {}
            NetworkMode::Full => {
                tools.extend([WEB_FETCH_TOOL, WEB_SEARCH_TOOL]);
                allowed.extend([WEB_FETCH_TOOL.to_string(), WEB_SEARCH_TOOL.to_string()]);
            }
            NetworkMode::Custom => {
                tools.push(WEB_FETCH_TOOL);
                allowed.extend(invocation.allow_hosts.iter().map(domain_rule));
            }
        }
        let mut argv = vec![
            executable.to_string_lossy().into_owned(),
            "-p".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--replay-user-messages".to_string(),
            "--permission-mode".to_string(),
            if sandboxed { "dontAsk" } else { "auto" }.to_string(),
            "--setting-sources".to_string(),
            String::new(),
            "--strict-mcp-config".to_string(),
        ];
        if self.saving == Saving::Off {
            argv.push("--no-session-persistence".to_string());
        }
        match &invocation.resume {
            Some(saved) => {
                argv.push("--resume".to_string());
                argv.push(saved.file.to_string_lossy().into_owned());
            }
            None => {
                argv.push("--session-id".to_string());
                argv.push(self.session_id.clone());
            }
        }
        argv.extend([
            "--tools".to_string(),
            tools.join(","),
            "--allowedTools".to_string(),
            allowed.join(","),
        ]);
        let denied = denied_paths(&invocation.denied_reads);
        let sandbox = sandboxed.then(|| {
            sandbox_settings(
                &cwd,
                &tempdir,
                &denied,
                invocation.proxy.as_ref().map(proxy_port),
            )
        });
        if sandbox.is_some() || !denied.is_empty() {
            argv.push("--settings".to_string());
            argv.push(settings(&denied, &memory_dir.to_string_lossy(), sandbox));
        }
        if let Some(model) = &invocation.args.model {
            argv.push("--model".to_string());
            argv.push(model.clone());
        }
        if let Some(effort) = &invocation.args.effort {
            argv.push("--effort".to_string());
            argv.push(effort.clone());
        }
        argv.extend(invocation.args.runtime_args.iter().cloned());
        let mut env = vec![(
            OsString::from(AUTO_MEMORY_VARIABLE),
            OsString::from(AUTO_MEMORY_DISABLED),
        )];
        if sandboxed {
            env.push((
                OsString::from(SOCAT_LISTEN_VARIABLE),
                OsString::from(SOCAT_LISTEN_IPV4),
            ));
        }
        Ok(Launch {
            argv,
            stdin: prompt_line(&invocation.prompt, &invocation.images),
            env,
            wrapped: SandboxKind::None,
            private_dirs: Vec::new(),
        })
    }

    fn echoes_prompt(&self) -> bool {
        true
    }

    fn translate(&mut self, line: &Value) -> Vec<Record> {
        match line["type"].as_str() {
            Some("assistant") => self.translate_assistant(line),
            Some("user") => self.translate_user(line),
            Some("system") => self.translate_system(line),
            Some("result") => {
                let reported = Reported::read(&line["modelUsage"], &line["total_cost_usd"]);
                let own = match (&reported, &self.earlier) {
                    (Some(total), Some(earlier)) => total.since(earlier),
                    _ => None,
                };
                self.last_result = Some(LastResult {
                    is_error: line["is_error"] == Value::Bool(true),
                    text: optional_string(&line["result"]),
                    this_run_only: !self.resumed || own.is_some(),
                    reported: own.or(reported),
                    later_calls: Vec::new(),
                    subagent_call_continued: false,
                });
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn after_exit(&mut self) -> Vec<Record> {
        let mut records = self.flush_usages();
        if let Some(result) = &self.last_result {
            if let Some(text) = &result.text {
                records.push(Record::Result { text: text.clone() });
            }
            records.extend(result.run_usage().map(Record::RunUsage));
        }
        records
    }

    fn coverage(&self) -> (Scope, SubagentUse) {
        let scope = match &self.last_result {
            Some(result)
                if result.reported.is_some()
                    && result.this_run_only
                    && result.later_calls.is_empty()
                    && !result.subagent_call_continued =>
            {
                Scope::All
            }
            _ => Scope::Unknown,
        };
        (scope, SubagentUse::seen(!self.subagents.is_empty()))
    }

    fn failure(&self, exit_code: Option<i32>) -> Option<Failure> {
        match &self.last_result {
            Some(result) if result.is_error => Some(Failure::from_detail(
                result.text.clone().unwrap_or_default(),
            )),
            _ if exit_code != Some(0) => Some(Failure::Unexplained),
            None => Some(Failure::Message(NO_RESULT_DETAIL.to_string())),
            Some(_) => None,
        }
    }

    fn transcript(&self) -> Option<Transcript> {
        let (entries, emptied_dir) = match &self.saving {
            Saving::Off => return None,
            Saving::InPlace => (Vec::new(), None),
            Saving::FromProjects(projects) => {
                let file = std::fs::read_dir(projects)
                    .ok()?
                    .flatten()
                    .find_map(|entry| find_file(&entry.path(), &self.session_id))?;
                let dir = file.with_file_name(&self.session_id);
                let project = file.parent().map(Path::to_path_buf);
                let mut entries = vec![file];
                if std::fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
                    entries.push(dir);
                }
                (entries, project)
            }
        };
        Some(Transcript {
            id: self.session_id.clone(),
            entries,
            emptied_dir,
        })
    }
}

fn path_rule(tool: &str, path: &str, suffix: &str) -> String {
    let relative = path.strip_prefix('/').unwrap_or(path);
    let mut escaped = String::with_capacity(relative.len());
    for character in relative.chars() {
        if PATTERN_CHARACTERS.contains(&character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    format!("{tool}(//{escaped}{suffix})")
}

fn domain_rule(rule: &HostRule) -> String {
    format!("{WEB_FETCH_TOOL}(domain:{})", rule.pattern())
}

fn proxy_port(proxy: &ProxyEndpoint) -> Value {
    match proxy.port {
        Some(port) => Value::from(port),
        None => Value::from(PORT_PLACEHOLDER),
    }
}

pub(crate) fn login_file(session: &Session, cwd: &Path) -> Option<PathBuf> {
    session
        .runtime_dir(cwd, CONFIG_DIR_VARIABLE, CONFIG_HOME_SUBDIR)
        .map(|dir| dir.join(LOGIN_FILE))
}

pub(crate) fn history_paths(session: &Session, cwd: &Path) -> Vec<PathBuf> {
    session
        .runtime_dir(cwd, CONFIG_DIR_VARIABLE, CONFIG_HOME_SUBDIR)
        .map(|dir| dir.join(PROJECTS_SUBDIR))
        .into_iter()
        .collect()
}

fn denied_by_settings(block: &Value) -> bool {
    let text = joined_text(&block["content"]);
    block["is_error"] == Value::Bool(true)
        && text.starts_with(TOOL_USE_ERROR_TAG)
        && SETTINGS_DENIALS.iter().any(|denial| text.contains(denial))
}

fn denied_paths(denied_reads: &[PathBuf]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for path in denied_reads {
        let real = std::fs::canonicalize(path).ok();
        for path in std::iter::once(path).chain(real.as_ref()) {
            let text = path.to_string_lossy().into_owned();
            if !paths.contains(&text) {
                paths.push(text);
            }
        }
    }
    paths
}

fn read_rules(denied: &[String]) -> Vec<String> {
    denied
        .iter()
        .flat_map(|path| [path_rule("Read", path, ""), path_rule("Read", path, "/**")])
        .collect()
}

fn settings(denied: &[String], memory_dir: &str, sandbox: Option<SandboxSettings>) -> String {
    serde_json::to_string(&Settings {
        permissions: (!denied.is_empty()).then(|| PermissionSettings {
            deny: read_rules(denied),
        }),
        auto_memory_directory: sandbox.is_some().then_some(memory_dir),
        sandbox,
    })
    .expect("settings serialize")
}

fn sandbox_settings<'a>(
    cwd: &'a str,
    tempdir: &'a str,
    denied: &[String],
    proxy_port: Option<Value>,
) -> SandboxSettings<'a> {
    SandboxSettings {
        enabled: true,
        fail_if_unavailable: true,
        auto_allow_bash_if_sandboxed: true,
        allow_unsandboxed_commands: false,
        filesystem: FilesystemSettings {
            allow_write: [cwd, tempdir],
            deny_read: denied.to_vec(),
        },
        network: NetworkSettings {
            allowed_domains: [],
            http_proxy_port: proxy_port.clone(),
            socks_proxy_port: proxy_port,
        },
    }
}

fn prompt_line(prompt: &str, images: &[Image]) -> Vec<u8> {
    let content = if images.is_empty() {
        PromptContent::Text(prompt)
    } else {
        let mut blocks: Vec<PromptBlock> = images
            .iter()
            .map(|image| PromptBlock::Image {
                source: ImageSource {
                    kind: "base64",
                    media_type: image.kind.media_type(),
                    data: STANDARD.encode(&image.bytes),
                },
            })
            .collect();
        blocks.push(PromptBlock::Text { text: prompt });
        PromptContent::Blocks(blocks)
    };
    let mut line = serde_json::to_vec(&PromptLine {
        kind: "user",
        message: PromptMessage {
            role: "user",
            content,
        },
    })
    .expect("prompt serializes");
    line.push(b'\n');
    line
}

fn tool_summary(name: &str, input: &Value, cwd: &Path) -> String {
    let value = match name {
        "Bash" => input["command"]
            .as_str()
            .map(|command| first_line(command).to_string()),
        "Read" | "Edit" | "Write" => input["file_path"]
            .as_str()
            .map(|path| display_path(Path::new(path), cwd)),
        "Glob" | "Grep" => input["pattern"].as_str().map(str::to_string),
        "WebFetch" => input["url"].as_str().map(str::to_string),
        _ => None,
    };
    match value {
        Some(value) => format!("{name}: {value}"),
        None => name.to_string(),
    }
}

fn usage_record(pending: &PendingUsage) -> Record {
    Record::Usage {
        parent: pending.parent.clone(),
        model: pending.model.clone(),
        counts: pending.counts,
    }
}

fn counts(usage: &Value) -> TokenCounts {
    TokenCounts {
        input_tokens: usage["input_tokens"].as_u64(),
        output_tokens: usage["output_tokens"].as_u64(),
        cache_read_tokens: usage["cache_read_input_tokens"].as_u64(),
        cache_write_tokens: usage["cache_creation_input_tokens"].as_u64(),
        cost_usd: None,
    }
}

fn model_usage_counts(usage: &Value) -> TokenCounts {
    TokenCounts {
        input_tokens: usage["inputTokens"].as_u64(),
        output_tokens: usage["outputTokens"].as_u64(),
        cache_read_tokens: usage["cacheReadInputTokens"].as_u64(),
        cache_write_tokens: usage["cacheCreationInputTokens"].as_u64(),
        cost_usd: usage["costUSD"].as_f64(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::cli::{SandboxMode, parse_run};
    use crate::image::ImageKind;
    use crate::network;
    use crate::sandbox::{Sandbox, Wrapper};
    use crate::session::Session;

    fn invocation(sandboxed: bool, extra: &[&str]) -> Invocation {
        let mut args = vec!["agentrun", "claude-code", "--prompt", "hi"];
        args.extend(extra);
        let (runtime, args) = parse_run(&args);
        let wrapper = if sandboxed {
            Wrapper::Bubblewrap {
                bwrap: PathBuf::from("/usr/bin/bwrap"),
                socat: PathBuf::from("/usr/bin/socat"),
            }
        } else {
            Wrapper::None
        };
        Invocation {
            sandbox: Sandbox::new(SandboxMode::On, wrapper),
            tempdir: PathBuf::from("/tmp/agentrun-abc"),
            ..Invocation::new(
                runtime,
                args,
                PathBuf::from("/work/repo"),
                "hi".to_string(),
                Session::assemble(runtime, &[], &[], &[], &[]),
            )
        }
    }

    fn launch(sandboxed: bool, extra: &[&str]) -> Launch {
        ClaudeCode::new()
            .launch(Path::new("/usr/bin/claude"), &invocation(sandboxed, extra))
            .unwrap()
    }

    fn argv_without_session_id(launch: &Launch) -> Vec<String> {
        let mut argv = launch.argv.clone();
        let index = argv.iter().position(|arg| arg == "--session-id").unwrap();
        argv.remove(index + 1);
        argv
    }

    const FIXED_ARGS: [&str; 15] = [
        "/usr/bin/claude",
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
        "--replay-user-messages",
        "--permission-mode",
        "dontAsk",
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--session-id",
    ];

    #[test]
    fn sandboxed_arguments_use_dont_ask_rules_and_settings() {
        let launch = launch(true, &[]);
        let mut expected: Vec<String> = FIXED_ARGS.iter().map(|arg| arg.to_string()).collect();
        expected.extend([
            "--tools".to_string(),
            "Read,Edit,Write,Glob,Grep,Bash,Task".to_string(),
            "--allowedTools".to_string(),
            "Read,Glob,Grep,Bash,Edit(//work/repo/**),Write(//work/repo/**),Edit(//tmp/agentrun-abc/**),Write(//tmp/agentrun-abc/**),Task".to_string(),
            "--settings".to_string(),
            r#"{"autoMemoryDirectory":"/tmp/agentrun-abc/claude-memory","sandbox":{"enabled":true,"failIfUnavailable":true,"autoAllowBashIfSandboxed":true,"allowUnsandboxedCommands":false,"filesystem":{"allowWrite":["/work/repo","/tmp/agentrun-abc"]},"network":{"allowedDomains":[]}}}"#.to_string(),
        ]);
        assert_eq!(argv_without_session_id(&launch), expected);
    }

    fn settings_of(launch: &Launch) -> Value {
        let index = launch
            .argv
            .iter()
            .position(|arg| arg == "--settings")
            .unwrap();
        serde_json::from_str(&launch.argv[index + 1]).unwrap()
    }

    #[test]
    fn denied_reads_become_read_rules_and_sandbox_deny_read() {
        let root = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(root.path()).unwrap();
        std::fs::create_dir(real.join("ssh")).unwrap();
        std::os::unix::fs::symlink(real.join("ssh"), real.join("link")).unwrap();
        let denied = vec![real.join("link"), PathBuf::from("/nonexistent/.netrc")];
        let link = real.join("link").to_string_lossy().into_owned();
        let ssh = real.join("ssh").to_string_lossy().into_owned();
        let rule = |path: &str, suffix: &str| format!("Read(/{path}{suffix})");
        let rules = json!([
            rule(&link, ""),
            rule(&link, "/**"),
            rule(&ssh, ""),
            rule(&ssh, "/**"),
            "Read(//nonexistent/.netrc)",
            "Read(//nonexistent/.netrc/**)",
        ]);
        for sandboxed in [true, false] {
            let invocation = Invocation {
                denied_reads: denied.clone(),
                ..invocation(sandboxed, &[])
            };
            let launch = ClaudeCode::new()
                .launch(Path::new("/usr/bin/claude"), &invocation)
                .unwrap();
            let settings = settings_of(&launch);
            assert_eq!(settings["permissions"]["deny"], rules, "{settings}");
            if sandboxed {
                assert_eq!(
                    settings["sandbox"]["filesystem"]["denyRead"],
                    json!([link, ssh, "/nonexistent/.netrc"])
                );
            } else {
                assert_eq!(settings.get("sandbox"), None, "{settings}");
            }
        }
    }

    #[test]
    fn path_rules_escape_pattern_characters() {
        let invocation = Invocation {
            cwd: PathBuf::from("/work/w[1]"),
            denied_reads: vec![PathBuf::from("/data/a*b{c}?\\d")],
            ..invocation(true, &[])
        };
        let launch = ClaudeCode::new()
            .launch(Path::new("/usr/bin/claude"), &invocation)
            .unwrap();
        let index = launch
            .argv
            .iter()
            .position(|arg| arg == "--allowedTools")
            .unwrap();
        assert!(
            launch.argv[index + 1].contains(r"Edit(//work/w\[1\]/**),Write(//work/w\[1\]/**)"),
            "{}",
            launch.argv[index + 1]
        );
        assert_eq!(
            settings_of(&launch)["permissions"]["deny"],
            json!([
                r"Read(//data/a\*b\{c\}\?\\d)",
                r"Read(//data/a\*b\{c\}\?\\d/**)"
            ])
        );
    }

    #[test]
    fn unsandboxed_arguments_use_auto_without_settings() {
        let launch = launch(false, &[]);
        let argv = argv_without_session_id(&launch);
        assert_eq!(argv[9], "auto");
        assert_eq!(
            argv[15..],
            [
                "--tools",
                "Read,Edit,Write,Glob,Grep,Bash,Task",
                "--allowedTools",
                "Read,Edit,Write,Glob,Grep,Task",
            ]
        );
        assert!(!argv.contains(&"--settings".to_string()));
    }

    fn proxied(sandboxed: bool, port: Option<u16>, extra: &[&str]) -> Launch {
        let mut invocation = invocation(sandboxed, extra);
        invocation.allow_hosts =
            network::check_usage(invocation.args.network, &invocation.args.allow_host).unwrap();
        invocation.proxy = port.map(|port| ProxyEndpoint {
            port: Some(port),
            socket: PathBuf::from("/tmp/agentrun-abc/proxy.sock"),
        });
        if extra.contains(&"--dry-run") && sandboxed && invocation.args.network != NetworkMode::None
        {
            invocation.proxy = Some(ProxyEndpoint {
                port: None,
                socket: PathBuf::from("/tmp/agentrun-abc/proxy.sock"),
            });
        }
        ClaudeCode::new()
            .launch(Path::new("/usr/bin/claude"), &invocation)
            .unwrap()
    }

    const SOCAT_IPV4: (&str, &str) = ("SOCAT_DEFAULT_LISTEN_IP", "4");
    const NO_AUTO_MEMORY: (&str, &str) = ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");

    fn has_env(launch: &Launch, pair: (&str, &str)) -> bool {
        launch
            .env
            .contains(&(OsString::from(pair.0), OsString::from(pair.1)))
    }

    #[test]
    fn full_network_adds_web_tools_and_points_the_sandbox_at_the_proxy() {
        let launch = proxied(true, Some(41234), &["--network", "full"]);
        let argv = argv_without_session_id(&launch);
        assert_eq!(
            argv[16],
            "Read,Edit,Write,Glob,Grep,Bash,Task,WebFetch,WebSearch"
        );
        assert_eq!(
            argv[18],
            "Read,Glob,Grep,Bash,Edit(//work/repo/**),Write(//work/repo/**),Edit(//tmp/agentrun-abc/**),Write(//tmp/agentrun-abc/**),Task,WebFetch,WebSearch"
        );
        assert!(
            argv[20].ends_with(
                r#""network":{"allowedDomains":[],"httpProxyPort":41234,"socksProxyPort":41234}}}"#
            ),
            "{}",
            argv[20]
        );
        assert!(has_env(&launch, SOCAT_IPV4));
        let open = proxied(false, None, &["--network", "full"]);
        let argv = argv_without_session_id(&open);
        assert_eq!(
            argv[16],
            "Read,Edit,Write,Glob,Grep,Bash,Task,WebFetch,WebSearch"
        );
        assert_eq!(
            argv[18],
            "Read,Edit,Write,Glob,Grep,Task,WebFetch,WebSearch"
        );
        assert!(!has_env(&open, SOCAT_IPV4));
        assert_eq!(
            open.env,
            vec![(
                OsString::from("CLAUDE_CODE_DISABLE_AUTO_MEMORY"),
                OsString::from("1")
            )]
        );
    }

    #[test]
    fn custom_network_allows_web_fetch_per_host_without_ports() {
        let launch = proxied(
            true,
            Some(5000),
            &[
                "--network",
                "custom",
                "--allow-host",
                "Example.com:8443",
                "--allow-host",
                "*.github.com",
            ],
        );
        let argv = argv_without_session_id(&launch);
        assert_eq!(argv[16], "Read,Edit,Write,Glob,Grep,Bash,Task,WebFetch");
        assert!(
            argv[18].ends_with(",Task,WebFetch(domain:example.com),WebFetch(domain:*.github.com)"),
            "{}",
            argv[18]
        );
        assert!(
            argv[20].contains(r#""httpProxyPort":5000,"socksProxyPort":5000"#),
            "{}",
            argv[20]
        );
        assert!(has_env(&launch, SOCAT_IPV4));
    }

    #[test]
    fn no_network_keeps_the_sandbox_settings_and_still_sets_the_socat_family() {
        let launch = proxied(true, None, &[]);
        let argv = argv_without_session_id(&launch);
        assert!(
            argv[20].ends_with(r#""network":{"allowedDomains":[]}}}"#),
            "{}",
            argv[20]
        );
        assert_eq!(
            launch.env,
            vec![
                (
                    OsString::from("CLAUDE_CODE_DISABLE_AUTO_MEMORY"),
                    OsString::from("1")
                ),
                (
                    OsString::from("SOCAT_DEFAULT_LISTEN_IP"),
                    OsString::from("4")
                ),
            ]
        );
    }

    #[test]
    fn auto_memory_is_off_and_its_directory_is_in_the_session_tempdir() {
        assert!(has_env(&launch(true, &[]), NO_AUTO_MEMORY));
        assert!(has_env(&launch(false, &[]), NO_AUTO_MEMORY));
        let argv = argv_without_session_id(&launch(true, &[]));
        let settings: Value = serde_json::from_str(argv.last().unwrap()).unwrap();
        assert_eq!(
            settings["autoMemoryDirectory"],
            "/tmp/agentrun-abc/claude-memory"
        );
    }

    #[test]
    fn dry_run_with_network_writes_the_port_placeholder() {
        let launch = proxied(true, None, &["--network", "full", "--dry-run"]);
        let argv = argv_without_session_id(&launch);
        assert!(
            argv[20].ends_with(
                r#""network":{"allowedDomains":[],"httpProxyPort":"<proxy port>","socksProxyPort":"<proxy port>"}}}"#
            ),
            "{}",
            argv[20]
        );
    }

    #[test]
    fn no_subagents_removes_task_from_both_lists() {
        let sandboxed = argv_without_session_id(&launch(true, &["--no-subagents"]));
        assert_eq!(sandboxed[16], "Read,Edit,Write,Glob,Grep,Bash");
        assert_eq!(
            sandboxed[18],
            "Read,Glob,Grep,Bash,Edit(//work/repo/**),Write(//work/repo/**),Edit(//tmp/agentrun-abc/**),Write(//tmp/agentrun-abc/**)"
        );
        let open = argv_without_session_id(&launch(false, &["--no-subagents"]));
        assert_eq!(open[16], "Read,Edit,Write,Glob,Grep,Bash");
        assert_eq!(open[18], "Read,Edit,Write,Glob,Grep");
    }

    #[test]
    fn model_effort_and_caller_arguments_come_last_without_the_limits() {
        let launch = launch(
            false,
            &[
                "--model",
                "sonnet",
                "--effort",
                "high",
                "--max-turns",
                "7",
                "--max-tokens",
                "100",
                "--",
                "--include-partial-messages",
                "--x",
            ],
        );
        let argv = argv_without_session_id(&launch);
        assert_eq!(
            argv[19..],
            [
                "--model",
                "sonnet",
                "--effort",
                "high",
                "--include-partial-messages",
                "--x",
            ]
        );
    }

    #[test]
    fn stdin_is_one_json_line_with_the_prompt_as_is() {
        let prompt = "line \"one\"\n第二行 \\ 'q'\t\n";
        let mut invocation = invocation(false, &[]);
        invocation.prompt = prompt.to_string();
        let launch = ClaudeCode::new()
            .launch(Path::new("/usr/bin/claude"), &invocation)
            .unwrap();
        let text = String::from_utf8(launch.stdin).unwrap();
        assert_eq!(
            text,
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"line \\\"one\\\"\\n第二行 \\\\ 'q'\\t\\n\"}}\n"
        );
        let parsed: Value = serde_json::from_str(text.trim_end()).unwrap();
        assert_eq!(parsed["message"]["content"], prompt);
    }

    #[test]
    fn stdin_puts_the_images_as_base64_blocks_before_the_prompt_text() {
        let mut invocation = invocation(true, &[]);
        invocation.images = vec![
            Image {
                given: "a.png".to_string(),
                kind: ImageKind::Png,
                bytes: b"png".to_vec(),
            },
            Image {
                given: "b.gif".to_string(),
                kind: ImageKind::Gif,
                bytes: b"gif!".to_vec(),
            },
        ];
        let launch = ClaudeCode::new()
            .launch(Path::new("/usr/bin/claude"), &invocation)
            .unwrap();
        let text = String::from_utf8(launch.stdin).unwrap();
        assert_eq!(text.matches('\n').count(), 1);
        let parsed: Value = serde_json::from_str(text.trim_end()).unwrap();
        assert_eq!(
            parsed,
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "cG5n"}},
                {"type": "image", "source": {"type": "base64", "media_type": "image/gif", "data": "Z2lmIQ=="}},
                {"type": "text", "text": "hi"}
            ]}})
        );
    }

    #[test]
    fn summary_per_tool_and_path_rules() {
        let cwd = Path::new("/a/b");
        let cases = [
            (
                "Bash",
                json!({"command": "cargo test\necho done"}),
                "Bash: cargo test",
            ),
            (
                "Read",
                json!({"file_path": "/a/b/src/main.rs"}),
                "Read: src/main.rs",
            ),
            (
                "Edit",
                json!({"file_path": "/a/bc/x.rs"}),
                "Edit: /a/bc/x.rs",
            ),
            (
                "Write",
                json!({"file_path": "/etc/hosts"}),
                "Write: /etc/hosts",
            ),
            ("Write", json!({"file_path": "/a/b"}), "Write: ."),
            ("Glob", json!({"pattern": "**/*.rs"}), "Glob: **/*.rs"),
            ("Grep", json!({"pattern": "fn main"}), "Grep: fn main"),
            (
                "WebFetch",
                json!({"url": "https://example.com/"}),
                "WebFetch: https://example.com/",
            ),
            ("Skill", json!({"skill": "x"}), "Skill"),
            ("Bash", json!({}), "Bash"),
            ("Read", json!({"file_path": 3}), "Read"),
        ];
        for (name, input, expected) in cases {
            assert_eq!(tool_summary(name, &input, cwd), expected, "{name} {input}");
        }
    }

    fn assistant(parent: Option<&str>, id: &str, model: &str, block: Value, output: u64) -> Value {
        json!({
            "type": "assistant",
            "parent_tool_use_id": parent,
            "message": {
                "id": id,
                "model": model,
                "content": [block],
                "usage": {"input_tokens": 1, "output_tokens": output, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 3}
            }
        })
    }

    fn usage(parent: Option<&str>, output: u64) -> Record {
        Record::Usage {
            parent: parent.map(str::to_string),
            model: Some("claude-sonnet-5-5".to_string()),
            counts: TokenCounts {
                input_tokens: Some(1),
                output_tokens: Some(output),
                cache_read_tokens: Some(2),
                cache_write_tokens: Some(3),
                cost_usd: None,
            },
        }
    }

    fn call(parent: Option<&str>) -> Record {
        Record::CallStart {
            parent: parent.map(str::to_string),
        }
    }

    fn call_usage(parent: Option<&str>, output: u64) -> Record {
        let Record::Usage { parent, counts, .. } = usage(parent, output) else {
            unreachable!("usage returns a usage record")
        };
        Record::CallUsage { parent, counts }
    }

    fn without_call_usage(records: Vec<Record>) -> Vec<Record> {
        records
            .into_iter()
            .filter(|record| !matches!(record, Record::CallUsage { .. }))
            .collect()
    }

    #[test]
    fn same_message_id_outputs_one_usage_with_the_last_values() {
        let mut adapter = ClaudeCode::new();
        let thinking = json!({"type": "thinking", "thinking": ""});
        let text = json!({"type": "text", "text": "hi"});
        assert_eq!(
            adapter.translate(&assistant(None, "m1", "claude-sonnet-5-5", thinking, 5)),
            vec![call(None), call_usage(None, 5)]
        );
        assert_eq!(
            adapter.translate(&assistant(None, "m1", "claude-sonnet-5-5", text.clone(), 9)),
            vec![
                call_usage(None, 9),
                Record::Text {
                    parent: None,
                    text: "hi".to_string()
                }
            ]
        );
        assert_eq!(
            adapter.translate(&assistant(None, "m2", "claude-sonnet-5-5", text.clone(), 1)),
            vec![
                usage(None, 9),
                call(None),
                call_usage(None, 1),
                Record::Text {
                    parent: None,
                    text: "hi".to_string()
                }
            ]
        );
        assert_eq!(
            adapter.translate(&assistant(None, "s1", SYNTHETIC_MODEL, text, 0)),
            vec![Record::Text {
                parent: None,
                text: "hi".to_string()
            }]
        );
        assert_eq!(adapter.after_exit(), vec![usage(None, 1)]);
        assert_eq!(adapter.after_exit(), vec![]);
    }

    #[test]
    fn usage_is_merged_per_parent_and_flushed_before_subagent_end() {
        let mut adapter = ClaudeCode::new();
        let agent = |id: &str| json!({"type": "tool_use", "id": id, "name": "Agent", "input": {"description": "look\nmore", "subagent_type": "Explore", "model": "haiku"}});
        let text = json!({"type": "text", "text": "t"});
        let records = without_call_usage(adapter.translate(&assistant(
            None,
            "m1",
            "claude-sonnet-5-5",
            agent("A"),
            1,
        )));
        assert_eq!(
            records,
            vec![
                call(None),
                Record::SubagentStart {
                    id: "A".to_string(),
                    parent: None,
                    kind: "Explore".to_string(),
                    model: Some("haiku".to_string()),
                    description: "look".to_string(),
                }
            ]
        );
        let records = without_call_usage(adapter.translate(&assistant(
            None,
            "m1",
            "claude-sonnet-5-5",
            agent("B"),
            2,
        )));
        assert_eq!(records.len(), 1);
        assert_eq!(
            without_call_usage(adapter.translate(&assistant(
                Some("A"),
                "a1",
                "claude-sonnet-5-5",
                text.clone(),
                3
            ))),
            vec![
                call(Some("A")),
                Record::Text {
                    parent: Some("A".to_string()),
                    text: "t".to_string()
                }
            ]
        );
        assert_eq!(
            without_call_usage(adapter.translate(&assistant(
                Some("B"),
                "b1",
                "claude-sonnet-5-5",
                text.clone(),
                4
            ))),
            vec![
                call(Some("B")),
                Record::Text {
                    parent: Some("B".to_string()),
                    text: "t".to_string()
                }
            ]
        );
        assert_eq!(
            without_call_usage(adapter.translate(&assistant(
                Some("A"),
                "a1",
                "claude-sonnet-5-5",
                text,
                5
            ))),
            vec![Record::Text {
                parent: Some("A".to_string()),
                text: "t".to_string()
            }]
        );
        let notification = json!({"type": "system", "subtype": "task_notification", "tool_use_id": "A", "status": "completed"});
        assert_eq!(
            adapter.translate(&notification),
            vec![
                usage(None, 2),
                usage(Some("A"), 5),
                usage(Some("B"), 4),
                Record::SubagentEnd {
                    id: "A".to_string(),
                    status: SubagentStatus::Finished
                }
            ]
        );
        let bash_notification = json!({"type": "system", "subtype": "task_notification", "tool_use_id": "bash-task", "status": "completed"});
        assert_eq!(adapter.translate(&bash_notification), vec![]);
        let launched = json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "B"}]}, "tool_use_result": {"status": "async_launched"}});
        assert_eq!(adapter.translate(&launched), vec![]);
        let failed = json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "B", "is_error": true}]}});
        assert_eq!(
            adapter.translate(&failed),
            vec![Record::SubagentEnd {
                id: "B".to_string(),
                status: SubagentStatus::Failed
            }]
        );
        assert_eq!(
            without_call_usage(adapter.translate(&assistant(
                None,
                "m1",
                "claude-sonnet-5-5",
                agent("C"),
                6
            ))),
            vec![Record::SubagentStart {
                id: "C".to_string(),
                parent: None,
                kind: "Explore".to_string(),
                model: Some("haiku".to_string()),
                description: "look".to_string(),
            }]
        );
    }

    #[test]
    fn denied_tools_prompt_echo_and_init_debug_line() {
        let mut adapter = ClaudeCode::new();
        adapter.no_subagents = true;
        let init = json!({"type": "system", "subtype": "init", "tools": ["Task", "Bash"]});
        assert_eq!(
            adapter.translate(&init),
            vec![Record::Debug(
                "subagents: Task is in the tool list despite --no-subagents".to_string()
            )]
        );
        let replay = json!({"type": "user", "isReplay": true, "message": {"role": "user", "content": "do it"}});
        assert_eq!(
            adapter.translate(&replay),
            vec![Record::PromptEcho {
                text: "do it".to_string()
            }]
        );
        assert_eq!(adapter.translate(&replay), vec![]);
        let denied = json!({"type": "system", "subtype": "permission_denied", "tool_use_id": "t1"});
        assert_eq!(adapter.translate(&denied), vec![]);
        let result = |id: &str| json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "is_error": true}]}});
        assert_eq!(
            adapter.translate(&result("t1")),
            vec![Record::ToolEnd {
                id: "t1".to_string(),
                denied: true,
                error: Some(true),
            }]
        );
        assert_eq!(
            adapter.translate(&result("t2")),
            vec![Record::ToolEnd {
                id: "t2".to_string(),
                denied: false,
                error: Some(true),
            }]
        );
        let succeeded = json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t3"}]}});
        assert_eq!(
            adapter.translate(&succeeded),
            vec![Record::ToolEnd {
                id: "t3".to_string(),
                denied: false,
                error: Some(false),
            }]
        );
        let results = [
            (
                "<tool_use_error>File is in a directory that is denied by your permission settings.</tool_use_error>",
                true,
            ),
            (
                "<tool_use_error>File is covered by a Read deny rule in your permission settings and cannot be written.</tool_use_error>",
                true,
            ),
            (
                "Exit code 1\nFile is in a directory that is denied by your permission settings.",
                false,
            ),
        ];
        for (content, denied) in results {
            let result = json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t4", "is_error": true, "content": content}]}});
            assert_eq!(
                adapter.translate(&result),
                vec![Record::ToolEnd {
                    id: "t4".to_string(),
                    denied,
                    error: Some(true),
                }],
                "{content}"
            );
        }
        let handback = assistant(
            Some("A"),
            "m",
            "claude-sonnet-5-5",
            json!({"type": "tool_use", "id": "h", "name": "SubagentHandback", "input": {}}),
            1,
        );
        assert_eq!(
            without_call_usage(adapter.translate(&handback)),
            vec![call(Some("A"))]
        );
    }

    #[test]
    fn a_resumed_run_reports_only_its_own_usage() {
        let total = |models: Value, cost: f64| json!({"type": "result", "result": "r", "modelUsage": models, "total_cost_usd": cost});
        let model = |input: u64, cost: f64| json!({"inputTokens": input, "costUSD": cost});
        let saved = json!({"m1": model(100, 0.5), "m2": model(10, 0.25)});
        let usage = |saved: &Value, result: &Value| {
            let mut adapter = ClaudeCode::new();
            adapter.resumed = true;
            adapter.earlier = Reported::read(saved, &json!(0.75));
            adapter.translate(result);
            let (scope, _) = adapter.coverage();
            match adapter.after_exit().pop() {
                Some(Record::RunUsage(usage)) => (usage, scope),
                other => panic!("{other:?}"),
            }
        };
        let both = total(json!({"m1": model(140, 0.75), "m2": model(10, 0.25)}), 1.0);
        let (resumed, scope) = usage(&saved, &both);
        assert_eq!(scope, Scope::All);
        assert_eq!(resumed.totals.input_tokens, Some(40));
        assert_eq!(resumed.totals.cost_usd, Some(0.25));
        assert!(!resumed.by_model.contains_key("m2"));
        let smaller = total(json!({"m1": model(40, 0.25)}), 0.25);
        for (saved, result, input) in [(&saved, &smaller, 40), (&Value::Null, &both, 150)] {
            let (unknown, scope) = usage(saved, result);
            assert_eq!(scope, Scope::Unknown);
            assert_eq!(unknown.totals.input_tokens, Some(input));
        }
    }

    #[test]
    fn the_earlier_total_is_read_from_the_saved_session_unless_calls_follow_it() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("s.jsonl");
        let call = r#"{"type":"assistant","message":{"id":"m"}}"#;
        let total = r#"{"type":"cost-state","sessionId":"27a3","totalCostUSD":0.25,"totalAPIDuration":882,"modelUsage":{"m1":{"inputTokens":60,"outputTokens":30,"thinkingTokens":26,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"costUSD":0.25}}}"#;
        for (saved, input, scope) in [
            (format!("{call}\n{total}\n"), 40, Scope::All),
            (format!("{call}\n{total}\n{call}\n"), 100, Scope::Unknown),
            (format!("{call}\n"), 100, Scope::Unknown),
        ] {
            std::fs::write(&file, saved).unwrap();
            let mut invocation =
                invocation(false, &["--session-dir", "/saved", "--resume", SAVED_ID]);
            invocation.resume = Some(saved_session(&file));
            let mut adapter = ClaudeCode::new();
            adapter
                .launch(Path::new("/usr/bin/claude"), &invocation)
                .unwrap();
            adapter.translate(
                &json!({"type": "result", "result": "r", "total_cost_usd": 0.5, "modelUsage": {
                    "m1": {"inputTokens": 100, "outputTokens": 40, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0, "costUSD": 0.5}
                }}),
            );
            assert_eq!(adapter.coverage().0, scope);
            let Some(Record::RunUsage(usage)) = adapter.after_exit().pop() else {
                panic!("no usage");
            };
            assert_eq!(usage.totals.input_tokens, Some(input));
        }
    }

    #[test]
    fn result_gives_result_text_and_run_usage() {
        let mut adapter = ClaudeCode::new();
        let first =
            json!({"type": "result", "is_error": false, "result": "early", "modelUsage": {}});
        let last = json!({"type": "result", "is_error": false, "result": "final", "total_cost_usd": 0.75, "modelUsage": {
            "claude-sonnet-5-5": {"inputTokens": 1, "outputTokens": 2, "cacheReadInputTokens": 3, "cacheCreationInputTokens": 4, "costUSD": 0.5},
            "claude-haiku-4-5": {"inputTokens": 10, "outputTokens": 20, "costUSD": 0.25}
        }});
        assert_eq!(adapter.translate(&first), vec![]);
        assert_eq!(adapter.translate(&last), vec![]);
        let records = adapter.after_exit();
        assert_eq!(
            records[0],
            Record::Result {
                text: "final".to_string()
            }
        );
        let Record::RunUsage(usage) = &records[1] else {
            panic!("{records:?}");
        };
        assert_eq!(usage.totals.input_tokens, Some(11));
        assert_eq!(usage.totals.output_tokens, Some(22));
        assert_eq!(usage.totals.cache_read_tokens, Some(3));
        assert_eq!(usage.totals.cache_write_tokens, Some(4));
        assert_eq!(usage.by_model["claude-haiku-4-5"].cache_read_tokens, None);
        assert_eq!(usage.totals.cost_usd, Some(0.75));
        assert_eq!(usage.by_model["claude-sonnet-5-5"].cost_usd, Some(0.5));
        assert_eq!(usage.by_model["claude-haiku-4-5"].cost_usd, Some(0.25));
        assert_eq!(records.len(), 2);
    }

    #[test]
    fn run_cost_is_the_reported_total_unless_no_model_was_called() {
        let cost = |result: Value| {
            let mut adapter = ClaudeCode::new();
            adapter.translate(&result);
            match adapter.after_exit().pop() {
                Some(Record::RunUsage(usage)) => usage.totals.cost_usd,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            cost(
                json!({"type": "result", "total_cost_usd": 0.3, "modelUsage": {
                    "m": {"inputTokens": 1, "costUSD": 0.25}
                }})
            ),
            Some(0.3)
        );
        assert_eq!(
            cost(
                json!({"type": "result", "modelUsage": {"m": {"inputTokens": 1, "costUSD": 0.25}}})
            ),
            Some(0.25)
        );
        assert_eq!(
            cost(json!({"type": "result", "modelUsage": {"m": {"inputTokens": 1}}})),
            None
        );
        assert_eq!(
            cost(json!({"type": "result", "total_cost_usd": 0, "modelUsage": {}})),
            None
        );
    }

    #[test]
    fn calls_after_the_last_result_are_added_and_leave_the_cost_unknown() {
        let result = |input: u64, cost: f64| {
            json!({"type": "result", "result": "r", "total_cost_usd": cost, "modelUsage": {
                "m1": {"inputTokens": input, "outputTokens": 50, "costUSD": cost}
            }})
        };
        let text = json!({"type": "text", "text": "t"});
        let run_usage = |adapter: &mut ClaudeCode| match adapter.after_exit().pop() {
            Some(Record::RunUsage(usage)) => usage,
            other => panic!("{other:?}"),
        };
        let mut adapter = ClaudeCode::new();
        assert_eq!(adapter.coverage().0, Scope::Unknown);
        adapter.translate(&assistant(None, "before", "m1", text.clone(), 1));
        adapter.translate(&result(100, 0.25));
        adapter.translate(&assistant(None, "before", "m1", text.clone(), 2));
        assert_eq!(adapter.coverage(), (Scope::All, SubagentUse::None));
        let usage = run_usage(&mut adapter);
        assert_eq!(usage.totals.input_tokens, Some(100));
        assert_eq!(usage.totals.cost_usd, Some(0.25));

        adapter.translate(&assistant(Some("S"), "a", "m1", text.clone(), 3));
        adapter.translate(&assistant(Some("S"), "a", "m1", text.clone(), 5));
        adapter.translate(&assistant(Some("S"), "b", "m2", text, 7));
        assert_eq!(adapter.coverage().0, Scope::Unknown);
        let usage = run_usage(&mut adapter);
        assert_eq!(usage.totals.input_tokens, Some(102));
        assert_eq!(usage.totals.output_tokens, Some(62));
        assert_eq!(usage.totals.cost_usd, None);
        assert_eq!(usage.by_model["m1"].output_tokens, Some(55));
        assert_eq!(usage.by_model["m1"].cost_usd, None);
        assert_eq!(usage.by_model["m2"].output_tokens, Some(7));

        adapter.translate(&result(200, 0.5));
        assert_eq!(adapter.coverage().0, Scope::All);
        adapter.translate(&assistant(
            Some("S"),
            "b",
            "m2",
            json!({"type": "text", "text": "t"}),
            8,
        ));
        assert_eq!(adapter.coverage().0, Scope::Unknown);
        let usage = run_usage(&mut adapter);
        assert_eq!(usage.totals.input_tokens, Some(200));
        assert_eq!(usage.totals.cost_usd, Some(0.5));
        assert!(!usage.by_model.contains_key("m2"));
    }

    #[test]
    fn failure_cases_in_order() {
        let mut adapter = ClaudeCode::new();
        assert_eq!(
            adapter.failure(Some(0)),
            Some(Failure::Message(NO_RESULT_DETAIL.to_string()))
        );
        assert_eq!(adapter.failure(Some(1)), Some(Failure::Unexplained));
        assert_eq!(adapter.failure(None), Some(Failure::Unexplained));
        adapter.translate(&json!({"type": "result", "is_error": false, "result": "ok"}));
        assert_eq!(adapter.failure(Some(0)), None);
        assert_eq!(adapter.failure(Some(2)), Some(Failure::Unexplained));
        adapter.translate(&json!({"type": "result", "is_error": true, "result": "bad model"}));
        assert_eq!(
            adapter.failure(Some(0)),
            Some(Failure::Message("bad model".to_string()))
        );
        assert_eq!(
            adapter.failure(Some(1)),
            Some(Failure::Message("bad model".to_string()))
        );
        adapter.translate(&json!({"type": "result", "is_error": true}));
        assert_eq!(adapter.failure(Some(0)), Some(Failure::Unexplained));
        adapter.translate(&json!({"type": "result", "is_error": true, "result": ""}));
        assert_eq!(adapter.failure(Some(0)), Some(Failure::Unexplained));
    }

    const SAVED_ID: &str = "0199a1b2-c3d4-4e5f-8a9b-0c1d2e3f4a5b";

    fn saved_session(file: &Path) -> crate::transcript::Saved {
        crate::transcript::Saved {
            id: SAVED_ID.to_string(),
            file: file.to_path_buf(),
        }
    }

    #[test]
    fn session_dir_keeps_the_session_and_resume_passes_the_saved_file() {
        let root = tempfile::tempdir().unwrap();
        let (adapter, configured) = with_config_dir(root.path(), &["--session-dir", "/saved"]);
        let new = ClaudeCode::new()
            .launch(Path::new("/usr/bin/claude"), &configured)
            .unwrap();
        assert!(adapter.saving != Saving::Off);
        assert!(!new.argv.contains(&"--no-session-persistence".to_string()));
        assert!(new.argv.contains(&"--session-id".to_string()));
        assert!(!new.argv.contains(&"--resume".to_string()));

        let without_config = launch(false, &["--session-dir", "/saved"]);
        assert!(
            without_config
                .argv
                .contains(&"--no-session-persistence".to_string())
        );

        let file = PathBuf::from(format!("/saved/claude-code/{SAVED_ID}.jsonl"));
        let mut invocation = invocation(false, &["--session-dir", "/saved", "--resume", SAVED_ID]);
        invocation.resume = Some(saved_session(&file));
        let resumed = ClaudeCode::new()
            .launch(Path::new("/usr/bin/claude"), &invocation)
            .unwrap();
        let index = resumed
            .argv
            .iter()
            .position(|arg| arg == "--resume")
            .unwrap();
        assert_eq!(resumed.argv[index + 1], file.to_string_lossy());
        assert!(!resumed.argv.contains(&"--session-id".to_string()));
        assert!(
            !resumed
                .argv
                .contains(&"--no-session-persistence".to_string())
        );
    }

    fn with_config_dir(config: &Path, extra: &[&str]) -> (ClaudeCode, Invocation) {
        let mut invocation = invocation(false, extra);
        invocation.session = Session::assemble(
            Runtime::ClaudeCode,
            &[(
                OsString::from("CLAUDE_CONFIG_DIR"),
                config.as_os_str().to_owned(),
            )],
            &[],
            &[],
            &[],
        );
        let mut adapter = ClaudeCode::new();
        adapter
            .launch(Path::new("/usr/bin/claude"), &invocation)
            .unwrap();
        (adapter, invocation)
    }

    #[test]
    fn transcript_of_a_new_session_comes_from_the_config_projects_dir() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let (adapter, _) = with_config_dir(&config, &["--session-dir", "/saved"]);
        assert_eq!(adapter.transcript(), None);
        let project = config.join("projects/-work-repo");
        std::fs::create_dir_all(project.join(&adapter.session_id).join("subagents")).unwrap();
        let file = project.join(format!("{}.jsonl", adapter.session_id));
        std::fs::write(&file, "{}\n").unwrap();
        std::fs::create_dir_all(config.join("projects/-other")).unwrap();
        assert_eq!(
            adapter.transcript(),
            Some(Transcript {
                id: adapter.session_id.clone(),
                entries: vec![file.clone(), project.join(&adapter.session_id)],
                emptied_dir: Some(project.clone()),
            })
        );
        let subagents = project.join(&adapter.session_id);
        std::fs::rename(&subagents, root.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(root.path().join("elsewhere"), &subagents).unwrap();
        assert_eq!(
            adapter.transcript().map(|transcript| transcript.entries),
            Some(vec![file])
        );

        let (unsaved, _) = with_config_dir(&config, &[]);
        assert_eq!(unsaved.transcript(), None);
    }

    #[test]
    fn transcript_of_a_resumed_session_is_already_in_place() {
        let file = PathBuf::from(format!("/saved/claude-code/{SAVED_ID}.jsonl"));
        let mut invocation = invocation(false, &["--session-dir", "/saved", "--resume", SAVED_ID]);
        invocation.resume = Some(saved_session(&file));
        let mut adapter = ClaudeCode::new();
        adapter
            .launch(Path::new("/usr/bin/claude"), &invocation)
            .unwrap();
        assert_eq!(
            adapter.transcript(),
            Some(Transcript {
                id: SAVED_ID.to_string(),
                entries: Vec::new(),
                emptied_dir: None,
            })
        );
    }
}
