//! Legacy stdio MCP client for the Playwright MCP child process.

use crate::snapshot::Snapshot;
use anyhow::{Context, Result, bail};
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ContentBlock, Implementation,
    ProtocolVersion,
};
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{Peer, RoleClient, ServiceExt};
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

// In-page DOM extractor: URL, title, viewport/modal text, ranked interactive
// elements tagged with stable `data-dm-ref` attributes.
const EXTRACT_SCRIPT: &str = include_str!("extract.js");

pub struct PlaywrightSession {
    _service: RunningService<RoleClient, ClientConfig>,
    peer: Peer<RoleClient>,
}

impl PlaywrightSession {
    pub async fn spawn(command_line: &str) -> Result<Self> {
        let mut words = command_line.split_whitespace();
        let program = words
            .next()
            .context("--playwright command is empty")?
            .to_owned();
        let mut command = tokio::process::Command::new(&program);
        command.args(words);

        let client_config = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("decision-mcp", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25);
        let transport = TokioChildProcess::builder(command)
            .spawn()
            .with_context(|| format!("spawn Playwright MCP ({program})"))?
            .0;
        let service = tokio::time::timeout(STARTUP_TIMEOUT, client_config.serve(transport))
            .await
            .context("Playwright MCP initialize timed out")?
            .context("Playwright MCP initialize failed")?;
        let peer = service.peer().clone();
        Ok(Self {
            _service: service,
            peer,
        })
    }

    pub fn peer(&self) -> &Peer<RoleClient> {
        &self.peer
    }
}

#[derive(Debug, Serialize)]
struct NavigateArgs {
    url: String,
}

#[derive(Debug, Serialize)]
struct EvaluateArgs {
    function: String,
}

#[derive(Debug, Serialize)]
struct ClickArgs {
    target: String,
    element: String,
}

#[derive(Debug, Serialize)]
struct TypeArgs {
    target: String,
    element: String,
    text: String,
    submit: bool,
}

#[derive(Debug, Serialize)]
struct EmptyArgs {}

async fn call_tool<T: Serialize>(
    peer: &Peer<RoleClient>,
    name: &str,
    arguments: &T,
) -> Result<String> {
    let value = serde_json::to_value(arguments)?;
    let Value::Object(arguments) = value else {
        bail!("arguments for {name} must serialize to a JSON object");
    };
    let params = CallToolRequestParams::new(name.to_owned()).with_arguments(arguments);
    let result = peer
        .call_tool(params)
        .await
        .with_context(|| format!("Playwright {name} failed"))?;
    let text = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(item) => Some(item.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if result.is_error == Some(true) {
        bail!("Playwright {name} returned an error: {text}");
    }
    Ok(text)
}

fn ref_selector(reference: &str) -> String {
    format!("[data-dm-ref=\"{reference}\"]")
}

pub async fn navigate(peer: &Peer<RoleClient>, url: &str) -> Result<()> {
    call_tool(
        peer,
        "browser_navigate",
        &NavigateArgs {
            url: url.to_owned(),
        },
    )
    .await
    .map(|_| ())
}

pub async fn extract(peer: &Peer<RoleClient>) -> Result<Snapshot> {
    let text = call_tool(
        peer,
        "browser_evaluate",
        &EvaluateArgs {
            function: EXTRACT_SCRIPT.to_owned(),
        },
    )
    .await?;
    Snapshot::from_dom_json(&text)
}

pub async fn click(peer: &Peer<RoleClient>, reference: &str, element: String) -> Result<()> {
    call_tool(
        peer,
        "browser_click",
        &ClickArgs {
            target: ref_selector(reference),
            element,
        },
    )
    .await
    .map(|_| ())
}

pub async fn type_text(
    peer: &Peer<RoleClient>,
    reference: &str,
    element: String,
    text: &str,
    submit: bool,
) -> Result<()> {
    call_tool(
        peer,
        "browser_type",
        &TypeArgs {
            target: ref_selector(reference),
            element,
            text: text.to_owned(),
            submit,
        },
    )
    .await
    .map(|_| ())
}

pub async fn back(peer: &Peer<RoleClient>) -> Result<()> {
    call_tool(peer, "browser_navigate_back", &EmptyArgs {})
        .await
        .map(|_| ())
}

pub async fn scroll(peer: &Peer<RoleClient>) -> Result<()> {
    call_tool(
        peer,
        "browser_evaluate",
        &EvaluateArgs {
            function:
                "() => { window.scrollBy(0, Math.round(window.innerHeight * 0.8)); return true; }"
                    .to_owned(),
        },
    )
    .await
    .map(|_| ())
}
