//! MCP 2026-07-28 decision-model server with Playwright-driven browsing.

mod browse;
mod browser;
mod client;
mod model;
mod snapshot;

use anyhow::{Context, Result, bail};
use browse::{BrowseArgs, BrowseOutput};
use clap::Parser;
use client::{DecisionClient, ModelSpec, Provider};
use model::{Answer, CheckOutput, ChoiceOutput, DecisionOutput, Question, ScoreOutput, State};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{Implementation, ProtocolVersion, ServerCapabilities, ServerConfig};
use rmcp::service::QuitReason;
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing_subscriber::EnvFilter;

const SUPPORTED_VERSIONS: &[ProtocolVersion] = &[ProtocolVersion::V_2026_07_28];

#[derive(Debug, Parser)]
#[command(
    name = "decision-mcp",
    version,
    about = "MCP 2026-07-28 decision-model server with Playwright-driven browsing"
)]
struct Cli {
    /// Provider endpoint as NAME=URL (repeatable, e.g. venice=https://api.venice.ai/api/v1/decisions)
    #[arg(long = "provider", value_name = "NAME=URL")]
    providers: Vec<String>,
    /// Environment variable holding the bearer key for provider NAME=VAR (repeatable)
    #[arg(long = "key-env", value_name = "NAME=VAR")]
    key_envs: Vec<String>,
    /// Default decision model as PROVIDER/MODEL when a tool call omits model
    #[arg(long = "default-model", value_name = "PROVIDER/MODEL")]
    default_model: Option<String>,
    /// Command used to spawn the legacy Playwright MCP server
    #[arg(
        long = "playwright",
        value_name = "COMMAND",
        default_value = "playwright-mcp"
    )]
    playwright: String,
    /// Decision model context window in tokens used to size the page state
    #[arg(
        long = "context-tokens",
        value_name = "TOKENS",
        default_value_t = 32_000
    )]
    context_tokens: u64,
}

impl Cli {
    fn providers(&self) -> Result<BTreeMap<String, Provider>> {
        let urls = parse_pairs(&self.providers, "--provider")?;
        let key_envs = parse_pairs(&self.key_envs, "--key-env")?;
        let mut providers = BTreeMap::new();
        for (name, url) in &urls {
            let key_env = key_envs
                .get(name)
                .with_context(|| format!("missing --key-env for provider {name}"))?;
            providers.insert(
                name.clone(),
                Provider {
                    url: url.clone(),
                    key_env: key_env.clone(),
                },
            );
        }
        for name in key_envs.keys() {
            if !urls.contains_key(name) {
                bail!("--key-env for unknown provider {name}");
            }
        }
        Ok(providers)
    }
}

fn parse_pairs(values: &[String], flag: &str) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for value in values {
        let Some((name, rest)) = value.split_once('=') else {
            bail!("{flag} expects NAME=VALUE, got {value:?}");
        };
        let name = name.trim();
        let rest = rest.trim();
        if name.is_empty() || rest.is_empty() {
            bail!("{flag} expects NAME=VALUE, got {value:?}");
        }
        if map.insert(name.to_owned(), rest.to_owned()).is_some() {
            bail!("duplicate {flag} for {name}");
        }
    }
    Ok(map)
}

#[derive(Clone)]
struct DecisionServer {
    client: DecisionClient,
    browser: Arc<Mutex<Option<browser::PlaywrightSession>>>,
    playwright: String,
    context_tokens: u64,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AskArgs {
    /// Content to evaluate: plain text, a JSON object, or a JSON array.
    state: State,
    /// Map of question id to typed question.
    questions: BTreeMap<String, Question>,
    /// Decision model as provider/model; defaults to --default-model.
    model: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CheckArgs {
    /// Content to evaluate: plain text, a JSON object, or a JSON array.
    state: State,
    /// A yes/no question about the state.
    question: String,
    /// Decision model as provider/model; defaults to --default-model.
    model: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ChooseArgs {
    /// Content to evaluate: plain text, a JSON object, or a JSON array.
    state: State,
    /// What to decide.
    instructions: String,
    /// Options to choose from (unique, 2 to 255).
    #[schemars(length(min = 2, max = 255))]
    options: Vec<String>,
    /// Decision model as provider/model; defaults to --default-model.
    model: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ScoreArgs {
    /// Content to evaluate: plain text, a JSON object, or a JSON array.
    state: State,
    /// What to score.
    instructions: String,
    /// Ordered rubric levels, low to high (2 to 10).
    #[schemars(length(min = 2, max = 10))]
    levels: Vec<String>,
    /// Decision model as provider/model; defaults to --default-model.
    model: Option<String>,
}

impl DecisionServer {
    fn new(cli: &Cli) -> Result<Self> {
        let providers = cli.providers()?;
        let default_model = cli
            .default_model
            .as_deref()
            .map(ModelSpec::parse)
            .transpose()?;
        Ok(Self {
            client: DecisionClient::new(providers, default_model)?,
            browser: Arc::new(Mutex::new(None)),
            playwright: cli.playwright.clone(),
            context_tokens: cli.context_tokens.max(2_000),
            tool_router: Self::tool_router(),
        })
    }
}

#[tool_router]
impl DecisionServer {
    #[tool(
        description = "Send a state plus a map of typed questions (noul, choice, score) to a decision model in one parallel call."
    )]
    async fn ask(
        &self,
        Parameters(args): Parameters<AskArgs>,
    ) -> Result<Json<DecisionOutput>, String> {
        self.ask_impl(args)
            .await
            .map(Json)
            .map_err(|error| tool_error(&error))
    }

    #[tool(
        description = "Ask a yes/no question about a state; returns the probability it is true (noul)."
    )]
    async fn check(
        &self,
        Parameters(args): Parameters<CheckArgs>,
    ) -> Result<Json<CheckOutput>, String> {
        self.check_impl(args)
            .await
            .map(Json)
            .map_err(|error| tool_error(&error))
    }

    #[tool(
        description = "Pick one option from a fixed set; returns the choice, per-option probabilities and confidence."
    )]
    async fn choose(
        &self,
        Parameters(args): Parameters<ChooseArgs>,
    ) -> Result<Json<ChoiceOutput>, String> {
        self.choose_impl(args)
            .await
            .map(Json)
            .map_err(|error| tool_error(&error))
    }

    #[tool(
        description = "Score a state against an ordered rubric; returns the weighted score, level probabilities and confidence."
    )]
    async fn score(
        &self,
        Parameters(args): Parameters<ScoreArgs>,
    ) -> Result<Json<ScoreOutput>, String> {
        self.score_impl(args)
            .await
            .map(Json)
            .map_err(|error| tool_error(&error))
    }

    #[tool(
        description = "Drive Playwright toward a task; a decision model picks each click/type/back/done step with no LLM tokens per step. Returns a trace and the final page."
    )]
    async fn browse(
        &self,
        Parameters(args): Parameters<BrowseArgs>,
    ) -> Result<Json<BrowseOutput>, String> {
        browse::run(
            &self.client,
            &self.browser,
            &self.playwright,
            self.context_tokens,
            args,
        )
        .await
        .map(Json)
        .map_err(|error| tool_error(&error))
    }
}

impl DecisionServer {
    async fn ask_impl(&self, args: AskArgs) -> Result<DecisionOutput> {
        if args.questions.is_empty() {
            bail!("questions must not be empty");
        }
        let spec = self.client.resolve_model(args.model.as_deref())?;
        self.client.decide(&spec, args.state, args.questions).await
    }

    async fn check_impl(&self, args: CheckArgs) -> Result<CheckOutput> {
        let spec = self.client.resolve_model(args.model.as_deref())?;
        let questions = BTreeMap::from([(
            "answer".to_owned(),
            Question::Noul {
                instructions: args.question,
                criteria: None,
            },
        )]);
        let output = self.client.decide(&spec, args.state, questions).await?;
        let noul = match output.answers.get("answer") {
            Some(Answer::Noul { noul }) => *noul,
            _ => bail!("decision response missing noul answer"),
        };
        Ok(CheckOutput {
            provider: output.provider,
            latency_ms: output.latency_ms,
            model: output.model,
            noul,
            usage: output.usage,
        })
    }

    async fn choose_impl(&self, args: ChooseArgs) -> Result<ChoiceOutput> {
        if args.options.len() < 2 || args.options.len() > 255 {
            bail!("options must have between 2 and 255 entries");
        }
        let unique: std::collections::BTreeSet<&String> = args.options.iter().collect();
        if unique.len() != args.options.len() {
            bail!("options must be unique");
        }
        let spec = self.client.resolve_model(args.model.as_deref())?;
        let criteria = args
            .options
            .into_iter()
            .map(|option| (option, None))
            .collect();
        let questions = BTreeMap::from([(
            "answer".to_owned(),
            Question::Choice {
                instructions: args.instructions,
                criteria,
            },
        )]);
        let output = self.client.decide(&spec, args.state, questions).await?;
        let (choice, probabilities, confidence) = match output.answers.get("answer") {
            Some(Answer::Choice {
                choice,
                probabilities,
                confidence,
            }) => (choice.clone(), probabilities.clone(), *confidence),
            _ => bail!("decision response missing choice answer"),
        };
        Ok(ChoiceOutput {
            provider: output.provider,
            latency_ms: output.latency_ms,
            model: output.model,
            choice,
            probabilities,
            confidence,
            usage: output.usage,
        })
    }

    async fn score_impl(&self, args: ScoreArgs) -> Result<ScoreOutput> {
        if !(2..=10).contains(&args.levels.len()) {
            bail!("levels must have between 2 and 10 entries");
        }
        let spec = self.client.resolve_model(args.model.as_deref())?;
        let questions = BTreeMap::from([(
            "answer".to_owned(),
            Question::Score {
                instructions: args.instructions,
                criteria: args.levels,
            },
        )]);
        let output = self.client.decide(&spec, args.state, questions).await?;
        let (score, legend, probabilities, confidence) = match output.answers.get("answer") {
            Some(Answer::Score {
                score,
                legend,
                probabilities,
                confidence,
            }) => (score, legend.clone(), probabilities.clone(), *confidence),
            _ => bail!("decision response missing score answer"),
        };
        Ok(ScoreOutput {
            provider: output.provider,
            latency_ms: output.latency_ms,
            model: output.model,
            score: *score,
            legend,
            probabilities,
            confidence,
            usage: output.usage,
        })
    }
}

#[tool_handler(router = self.tool_router)]
#[allow(clippy::unused_async_trait_impl)]
impl ServerHandler for DecisionServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "decision-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Typed decision models over configured System One providers, and Playwright browsing driven by them.",
            )
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_VERSIONS)
    }
}

fn tool_error(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    init_tracing();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("decision-mcp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(io::stderr)
        .init();
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let server = DecisionServer::new(&cli)?;
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .context("serve MCP")?;
    let cancel = service.cancellation_token();
    let mut task = tokio::spawn(async move { service.waiting().await });
    tokio::select! {
        result = &mut task => wait_result(result),
        result = shutdown_signal() => {
            result.context("signal handler")?;
            cancel.cancel();
            wait_result(task.await)
        }
    }
}

fn wait_result(
    result: std::result::Result<
        std::result::Result<QuitReason, tokio::task::JoinError>,
        tokio::task::JoinError,
    >,
) -> Result<()> {
    match result {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) | Err(error) => Err(error.into()),
    }
}

async fn shutdown_signal() -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
        _ = hangup.recv() => {}
    }
    Ok(())
}
