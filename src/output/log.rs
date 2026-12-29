use serde::Serialize;

use super::event::{Body, DeliveryStatus, EndStatus, Event, SubagentEnd, UsageReport};
use super::usage::RunUsage;
use crate::cli::Runtime;

#[derive(Serialize)]
#[serde(untagged)]
enum Logged<'a> {
    Start {
        runtime: Runtime,
        model: &'a Option<String>,
    },
    ToolStart {
        id: &'a str,
        parent: &'a Option<String>,
        name: &'a str,
    },
    Tool {
        id: &'a str,
        parent: &'a Option<String>,
        name: &'a str,
        duration_ms: u64,
        denied: bool,
        error: Option<bool>,
    },
    SubagentStart {
        id: &'a str,
        parent: &'a Option<String>,
        number: u64,
        kind: &'a str,
        model: &'a Option<String>,
    },
    SubagentEnd(&'a SubagentEnd),
    Usage(&'a UsageReport),
    End {
        status: EndStatus,
        exit_code: Option<i32>,
        duration_ms: u64,
        delivery: Option<LoggedDelivery>,
        usage: &'a RunUsage,
    },
}

#[derive(Serialize)]
struct LoggedDelivery {
    status: DeliveryStatus,
    expected: usize,
    ready: usize,
}

pub fn log_line(event: &Event) -> Option<String> {
    let logged = match &event.body {
        Body::Start(start) => Logged::Start {
            runtime: start.runtime,
            model: &start.model,
        },
        Body::ToolStart(tool) => Logged::ToolStart {
            id: &tool.id,
            parent: &tool.parent,
            name: &tool.name,
        },
        Body::Tool(tool) => Logged::Tool {
            id: &tool.id,
            parent: &tool.parent,
            name: &tool.name,
            duration_ms: tool.duration_ms,
            denied: tool.denied,
            error: tool.error,
        },
        Body::SubagentStart(start) => Logged::SubagentStart {
            id: &start.id,
            parent: &start.parent,
            number: start.number,
            kind: &start.kind,
            model: &start.model,
        },
        Body::SubagentEnd(end) => Logged::SubagentEnd(end),
        Body::Usage(usage) => Logged::Usage(usage),
        Body::End(end) => Logged::End {
            status: end.status,
            exit_code: end.exit_code,
            duration_ms: end.duration_ms,
            delivery: end.delivery.as_ref().map(|delivery| LoggedDelivery {
                status: delivery.status,
                expected: delivery.expected,
                ready: delivery.ready,
            }),
            usage: &end.usage,
        },
        Body::Prompt(_) | Body::Text(_) | Body::Network(_) => return None,
    };
    Some(event.line(&logged))
}
