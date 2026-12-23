//! Playwright browsing loop driven by a decision model.

use crate::browser::{PlaywrightSession, back, click, extract, navigate, scroll, type_text};
use crate::client::DecisionClient;
use crate::model::{Answer, NoulCriteria, Question};
use crate::snapshot::{Snapshot, is_text_input, truncate};
use anyhow::{Context, Result, bail};
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

const DEFAULT_MAX_STEPS: u64 = 10;
const MAX_STEPS_LIMIT: u64 = 30;
const DEFAULT_MAX_SECONDS: u64 = 120;
const MAX_SECONDS_LIMIT: u64 = 3600;
const DEFAULT_MAX_CHARS: usize = 16_000;
const CHARS_PER_TOKEN: u64 = 3;
const STATE_SAFETY_TOKENS: u64 = 256;
const MAX_OPTIONS: usize = 240;
const GOAL_THRESHOLD: f64 = 0.85;
const STUCK_THRESHOLD: f64 = 0.85;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowseArgs {
    /// Concrete, verifiable goal for the browser.
    pub task: String,
    /// URL to open first; omit to use the current page.
    pub start_url: Option<String>,
    /// Decision model as provider/model; defaults to --default-model.
    pub model: Option<String>,
    /// Literal strings the model may type into fields (search queries, logins).
    #[serde(default)]
    pub texts: Vec<String>,
    /// Step cap (default 10, max 30).
    pub max_steps: Option<u64>,
    /// Time budget in seconds (default 120, max 3600).
    pub max_seconds: Option<u64>,
    /// Final page text cap (default 16000).
    pub max_chars: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowseStatus {
    Done,
    GoalAchieved,
    Stuck,
    MaxSteps,
    Timeout,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowseOutput {
    pub status: BrowseStatus,
    pub ok: bool,
    pub goal_confirmed: bool,
    pub model: String,
    pub steps: Vec<BrowseStep>,
    pub final_url: Option<String>,
    pub title: Option<String>,
    pub page: String,
    pub usage: BrowseUsage,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowseStep {
    pub step: u64,
    pub action: String,
    pub confidence: f64,
    pub goal_reached: f64,
    pub stuck: f64,
    pub outcome: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BrowseUsage {
    pub decision_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Serialize)]
struct BrowseState {
    task: String,
    url: Option<String>,
    title: Option<String>,
    page_text: String,
    candidates: Vec<CandidateState>,
}

#[derive(Debug, Serialize)]
struct CandidateState {
    #[serde(rename = "ref")]
    reference: String,
    role: String,
    label: String,
    description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Click(String),
    Type {
        reference: String,
        text_index: usize,
        submit: bool,
    },
    Back,
    Scroll,
    Done,
}

enum BrowseError {
    Browser(anyhow::Error),
    Other(anyhow::Error),
}

impl BrowseError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Browser(error) | Self::Other(error) => error,
        }
    }
}

impl From<anyhow::Error> for BrowseError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

pub async fn run(
    client: &DecisionClient,
    browser: &Mutex<Option<PlaywrightSession>>,
    playwright: &str,
    context_tokens: u64,
    args: BrowseArgs,
) -> Result<BrowseOutput> {
    let mut guard = browser.lock().await;
    if guard.is_none() {
        *guard = Some(PlaywrightSession::spawn(playwright).await?);
    }
    let peer = guard
        .as_ref()
        .map(PlaywrightSession::peer)
        .context("Playwright session unavailable")?;
    let result = run_inner(client, peer, context_tokens, &args).await;
    if matches!(result, Err(BrowseError::Browser(_))) {
        // Drop the dead child so the next browse call respawns it.
        *guard = None;
    }
    result.map_err(BrowseError::into_anyhow)
}

async fn run_inner(
    client: &DecisionClient,
    peer: &rmcp::Peer<rmcp::RoleClient>,
    context_tokens: u64,
    args: &BrowseArgs,
) -> std::result::Result<BrowseOutput, BrowseError> {
    let task = args.task.trim();
    if task.is_empty() {
        return Err(anyhow::anyhow!("task must not be empty").into());
    }
    let spec = client.resolve_model(args.model.as_deref())?;
    let start_url = args
        .start_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty());
    let max_steps = args
        .max_steps
        .unwrap_or(DEFAULT_MAX_STEPS)
        .clamp(1, MAX_STEPS_LIMIT);
    let max_seconds = args
        .max_seconds
        .unwrap_or(DEFAULT_MAX_SECONDS)
        .clamp(1, MAX_SECONDS_LIMIT);
    let max_chars = args.max_chars.unwrap_or(DEFAULT_MAX_CHARS).max(1);
    let deadline = Instant::now() + Duration::from_secs(max_seconds);

    if let Some(url) = start_url {
        navigate(peer, url).await.map_err(BrowseError::Browser)?;
    }
    let mut snapshot = extract(peer).await.map_err(BrowseError::Browser)?;

    let mut status = BrowseStatus::MaxSteps;
    let mut steps = Vec::new();
    let mut usage = BrowseUsage {
        decision_calls: 0,
        input_tokens: 0,
        output_tokens: 0,
    };
    let mut last_goal = 0.0;

    for step_index in 1..=max_steps {
        if Instant::now() >= deadline {
            status = BrowseStatus::Timeout;
            break;
        }
        let mut snap = snapshot.clone();
        snap.rank_for(task);
        let questions = build_questions(task, &snap, &args.texts);
        let state = build_state(task, &snap, context_tokens, &questions);
        let decision = client
            .decide(&spec, state, questions)
            .await
            .map_err(BrowseError::Other)?;
        usage.decision_calls += 1;
        if let Some(tokens) = decision.usage {
            usage.input_tokens += tokens.input_tokens;
            usage.output_tokens += tokens.output_tokens;
        }
        let (raw_action, confidence) = action_answer(&decision.answers)?;
        let goal_reached = noul_answer(&decision.answers, "goal")?;
        let stuck = noul_answer(&decision.answers, "stuck")?;
        last_goal = goal_reached;
        let action = parse_action(&raw_action)?;

        let stop_status = if action == Action::Done {
            Some(BrowseStatus::Done)
        } else if stuck >= STUCK_THRESHOLD {
            Some(BrowseStatus::Stuck)
        } else if goal_reached >= GOAL_THRESHOLD {
            Some(BrowseStatus::GoalAchieved)
        } else {
            None
        };

        let outcome = if stop_status.is_none() {
            let outcome = execute_action(peer, &snap, &args.texts, &action).await;
            snapshot = extract(peer).await.map_err(BrowseError::Browser)?;
            outcome
        } else {
            String::from("ok")
        };

        steps.push(BrowseStep {
            step: step_index,
            action: raw_action,
            confidence,
            goal_reached,
            stuck,
            outcome,
        });
        if let Some(next_status) = stop_status {
            status = next_status;
            break;
        }
    }

    let ok = matches!(status, BrowseStatus::Done | BrowseStatus::GoalAchieved);
    let goal_confirmed = last_goal >= GOAL_THRESHOLD;
    Ok(BrowseOutput {
        status,
        ok,
        goal_confirmed,
        model: spec.qualified(),
        steps,
        final_url: snapshot.url.clone(),
        title: snapshot.title.clone(),
        page: truncate(&format_page(&snapshot), max_chars),
        usage,
    })
}

fn format_page(snapshot: &Snapshot) -> String {
    let mut out = String::new();
    if let Some(url) = &snapshot.url {
        out.push_str("URL: ");
        out.push_str(url);
        out.push('\n');
    }
    if let Some(title) = &snapshot.title {
        out.push_str("Title: ");
        out.push_str(title);
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&snapshot.text);
    out
}

async fn execute_action(
    peer: &rmcp::Peer<rmcp::RoleClient>,
    snapshot: &Snapshot,
    texts: &[String],
    action: &Action,
) -> String {
    let candidate = |reference: &str| {
        snapshot
            .candidates
            .iter()
            .find(|candidate| candidate.reference == reference)
    };
    let result = match action {
        Action::Click(reference) => match candidate(reference) {
            Some(candidate) => click(peer, reference, candidate.description()).await,
            None => Err(anyhow::anyhow!(
                "decision chose unknown element ref {reference}"
            )),
        },
        Action::Type {
            reference,
            text_index,
            submit,
        } => {
            let text = texts.get(*text_index);
            match (text, candidate(reference)) {
                (Some(text), Some(candidate)) => {
                    type_text(peer, reference, candidate.description(), text, *submit).await
                }
                (None, _) => Err(anyhow::anyhow!("unknown text index {text_index}")),
                (_, None) => Err(anyhow::anyhow!(
                    "decision chose unknown element ref {reference}"
                )),
            }
        }
        Action::Back => back(peer).await,
        Action::Scroll => scroll(peer).await,
        Action::Done => Ok(()),
    };
    match result {
        Ok(()) => String::from("ok"),
        Err(error) => format!("error: {error:#}"),
    }
}

fn build_state(
    task: &str,
    snapshot: &Snapshot,
    context_tokens: u64,
    questions: &BTreeMap<String, Question>,
) -> BrowseState {
    let mut state = BrowseState {
        task: task.to_owned(),
        url: snapshot.url.clone(),
        title: snapshot.title.clone(),
        page_text: String::new(),
        candidates: snapshot
            .candidates
            .iter()
            .map(|candidate| CandidateState {
                reference: candidate.reference.clone(),
                role: candidate.role.clone(),
                label: candidate.label.clone(),
                description: candidate.description(),
            })
            .collect(),
    };
    let state_chars = serde_json::to_string(&state).map_or(0, |text| text.chars().count());
    let question_chars = serde_json::to_string(questions).map_or(0, |text| text.chars().count());
    let overhead_tokens = u64::try_from(state_chars.saturating_add(question_chars))
        .unwrap_or(u64::MAX)
        .div_ceil(CHARS_PER_TOKEN);
    let available_tokens = context_tokens
        .saturating_sub(overhead_tokens)
        .saturating_sub(STATE_SAFETY_TOKENS);
    let page_chars =
        usize::try_from(available_tokens.saturating_mul(CHARS_PER_TOKEN)).unwrap_or(usize::MAX);
    state.page_text = truncate(&snapshot.text, page_chars);
    state
}

fn parse_action(raw: &str) -> Result<Action> {
    if raw == "done" {
        return Ok(Action::Done);
    }
    if raw == "back" {
        return Ok(Action::Back);
    }
    if raw == "scroll" {
        return Ok(Action::Scroll);
    }
    if let Some(reference) = raw.strip_prefix("click_") {
        if reference.is_empty() {
            bail!("malformed click action {raw:?}");
        }
        return Ok(Action::Click(reference.to_owned()));
    }
    if let Some(rest) = raw.strip_prefix("type_") {
        return parse_typed_action(rest, false, raw);
    }
    if let Some(rest) = raw.strip_prefix("submit_") {
        return parse_typed_action(rest, true, raw);
    }
    bail!("decision chose unsupported action {raw:?}")
}

fn parse_typed_action(rest: &str, submit: bool, raw: &str) -> Result<Action> {
    let (reference, index) = rest
        .rsplit_once('_')
        .with_context(|| format!("malformed type action {raw:?}"))?;
    if reference.is_empty() {
        bail!("malformed type action {raw:?}");
    }
    let text_index = index
        .parse::<usize>()
        .with_context(|| format!("malformed type action index in {raw:?}"))?;
    Ok(Action::Type {
        reference: reference.to_owned(),
        text_index,
        submit,
    })
}

fn action_answer(answers: &BTreeMap<String, Answer>) -> Result<(String, f64)> {
    match answers.get("action") {
        Some(Answer::Choice {
            choice, confidence, ..
        }) => Ok((choice.clone(), confidence.unwrap_or(0.0))),
        _ => bail!("decision response missing choice answer for action"),
    }
}

fn noul_answer(answers: &BTreeMap<String, Answer>, key: &str) -> Result<f64> {
    match answers.get(key) {
        Some(Answer::Noul { noul }) => Ok(*noul),
        _ => bail!("decision response missing noul answer for {key}"),
    }
}

fn build_questions(
    task: &str,
    snapshot: &Snapshot,
    texts: &[String],
) -> BTreeMap<String, Question> {
    let mut options: Vec<(String, Option<String>)> = Vec::new();
    for candidate in &snapshot.candidates {
        if options.len() + 3 >= MAX_OPTIONS {
            break;
        }
        options.push((
            format!("click_{}", candidate.reference),
            Some(format!("Click {}", candidate.description())),
        ));
        if is_text_input(&candidate.role) {
            for (index, text) in texts.iter().enumerate() {
                if options.len() + 5 >= MAX_OPTIONS {
                    break;
                }
                let description = format!("Type {text:?} into {}", candidate.description());
                options.push((
                    format!("type_{}_{index}", candidate.reference),
                    Some(description.clone()),
                ));
                options.push((
                    format!("submit_{}_{index}", candidate.reference),
                    Some(format!("{description} and press Enter")),
                ));
            }
        }
    }
    options.push((
        "scroll".to_owned(),
        Some("Scroll down to see more of the page".to_owned()),
    ));
    options.push((
        "back".to_owned(),
        Some("Go back to the previous page".to_owned()),
    ));
    options.push((
        "done".to_owned(),
        Some("The task is already complete on this page".to_owned()),
    ));

    BTreeMap::from([
        (
            "action".to_owned(),
            Question::Choice {
                instructions: format!(
                    "Pick the single next browser action toward the task: {task}"
                ),
                criteria: options.into_iter().collect(),
            },
        ),
        (
            "goal".to_owned(),
            Question::Noul {
                instructions: format!(
                    "Is the task fully achieved by the current page? Only answer true if every requested value or outcome is actually visible in page_text, not merely if the right page is open. Task: {task}"
                ),
                criteria: Some(NoulCriteria {
                    r#true: Some("Every requested value or outcome is visible in page_text".to_owned()),
                    r#false: Some(
                        "A requested value or outcome is missing from page_text".to_owned(),
                    ),
                }),
            },
        ),
        (
            "stuck".to_owned(),
            Question::Noul {
                instructions: "Is the browser stuck and unable to make progress on this page with the available actions?".to_owned(),
                criteria: None,
            },
        ),
    ])
}
