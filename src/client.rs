//! Generic System One decision-model client configured with providers.

use crate::model::{DecisionOutput, DecisionResponse, Question};
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// One configured decision endpoint and the env var holding its bearer key.
#[derive(Debug, Clone)]
pub struct Provider {
    pub url: String,
    pub key_env: String,
}

/// Decision model reference as `<provider>/<model-id>`.
#[derive(Debug, Clone)]
pub struct ModelSpec {
    pub provider: String,
    pub model: String,
}

impl ModelSpec {
    pub fn parse(spec: &str) -> Result<Self> {
        let spec = spec.trim();
        let Some((provider, model)) = spec.split_once('/') else {
            bail!("model must be <provider>/<model>, got {spec:?}");
        };
        let provider = provider.trim();
        let model = model.trim();
        if provider.is_empty() || model.is_empty() {
            bail!("model must be <provider>/<model>, got {spec:?}");
        }
        Ok(Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
        })
    }

    pub fn qualified(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

#[derive(Debug, Serialize)]
struct DecisionRequest<S: Serialize> {
    model: String,
    state: S,
    questions: BTreeMap<String, Question>,
}

#[derive(Debug, Clone)]
pub struct DecisionClient {
    http: Client,
    providers: BTreeMap<String, Provider>,
    default_model: Option<ModelSpec>,
}

impl DecisionClient {
    pub fn new(
        providers: BTreeMap<String, Provider>,
        default_model: Option<ModelSpec>,
    ) -> Result<Self> {
        let http = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build HTTP client")?;
        Ok(Self {
            http,
            providers,
            default_model,
        })
    }

    /// Resolve the tool's `model` argument, falling back to `--default-model`.
    pub fn resolve_model(&self, option: Option<&str>) -> Result<ModelSpec> {
        match option.map(str::trim) {
            Some(model) if !model.is_empty() => ModelSpec::parse(model),
            _ => self
                .default_model
                .clone()
                .context("model is required (or pass --default-model)"),
        }
    }

    pub async fn decide<S: Serialize>(
        &self,
        spec: &ModelSpec,
        state: S,
        questions: BTreeMap<String, Question>,
    ) -> Result<DecisionOutput> {
        let provider = self
            .providers
            .get(&spec.provider)
            .with_context(|| format!("unknown decision provider {:?}", spec.provider))?;
        let key = std::env::var(&provider.key_env)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .with_context(|| {
                format!(
                    "provider {}: key environment variable {} is not set",
                    spec.provider, provider.key_env
                )
            })?;

        let request = DecisionRequest {
            model: spec.model.clone(),
            state,
            questions,
        };
        let started = Instant::now();
        let response = self
            .http
            .post(&provider.url)
            .bearer_auth(key)
            .json(&request)
            .send()
            .await
            .with_context(|| format!("decision request to {} failed", spec.provider))?;
        let status = response.status();
        let text = response.text().await.context("read decision response")?;
        if !status.is_success() {
            bail!(
                "decision endpoint returned HTTP {status} for {}: {}",
                spec.provider,
                text.chars().take(300).collect::<String>()
            );
        }
        let response: DecisionResponse =
            serde_json::from_str(&text).context("decision response was not valid JSON")?;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(DecisionOutput {
            provider: spec.provider.clone(),
            latency_ms,
            model: response.model,
            answers: response.answers,
            usage: response.usage,
        })
    }
}
