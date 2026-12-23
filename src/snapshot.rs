//! Structured page state extracted from the DOM.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::cmp::Reverse;
use std::collections::BTreeSet;

const MAX_CANDIDATES: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Candidate {
    #[serde(rename = "ref")]
    pub reference: String,
    pub role: String,
    #[serde(default)]
    pub label: String,
}

impl Candidate {
    pub fn description(&self) -> String {
        if self.label.is_empty() {
            self.role.clone()
        } else {
            format!("{} {}", self.role, self.label)
        }
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub url: Option<String>,
    pub title: Option<String>,
    pub candidates: Vec<Candidate>,
    pub text: String,
}

#[derive(Debug, Deserialize)]
struct RawSnapshot {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    candidates: Vec<Candidate>,
}

impl Snapshot {
    /// Parse the JSON object returned by the in-page DOM extractor.
    /// Playwright wraps `browser_evaluate` output in markdown sections, so
    /// fall back to parsing the first JSON value after the opening brace.
    pub fn from_dom_json(text: &str) -> Result<Self> {
        let trimmed = text.trim();
        let raw = if let Ok(raw) = serde_json::from_str::<RawSnapshot>(trimmed) {
            raw
        } else {
            let start = trimmed
                .find('{')
                .context("DOM extraction result did not contain JSON")?;
            let slice = trimmed
                .get(start..)
                .context("DOM extraction JSON start was invalid")?;
            let mut deserializer = serde_json::Deserializer::from_str(slice);
            RawSnapshot::deserialize(&mut deserializer)
                .context("DOM extraction result was not valid JSON")?
        };
        let mut seen = BTreeSet::new();
        let candidates = raw
            .candidates
            .into_iter()
            .filter_map(normalize)
            .filter(|candidate| seen.insert(candidate.reference.clone()))
            .take(MAX_CANDIDATES)
            .collect();
        Ok(Self {
            url: Some(raw.url).filter(|url| !url.trim().is_empty()),
            title: Some(raw.title).filter(|title| !title.trim().is_empty()),
            candidates,
            text: raw.text,
        })
    }

    /// Rank candidates by goal-token overlap first, preserving DOM order among
    /// equal scores.
    pub fn rank_for(&mut self, goal: &str) {
        let tokens: Vec<String> = goal
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| word.len() >= 3)
            .map(str::to_owned)
            .collect();
        if tokens.is_empty() {
            return;
        }
        self.candidates.sort_by_key(|candidate| {
            let description = candidate.description().to_lowercase();
            let score = tokens
                .iter()
                .filter(|token| description.contains(token.as_str()))
                .count();
            Reverse(score)
        });
    }
}

fn normalize(mut candidate: Candidate) -> Option<Candidate> {
    candidate.reference = candidate.reference.trim().to_owned();
    candidate.role = candidate.role.trim().to_ascii_lowercase();
    candidate.label = candidate
        .label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let label_chars: String = candidate.label.chars().take(120).collect();
    candidate.label = label_chars;
    if candidate.reference.is_empty()
        || candidate.role.is_empty()
        || !candidate
            .reference
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(candidate)
}

pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str("\n[truncated]");
    truncated
}

pub fn is_text_input(role: &str) -> bool {
    let role = role.to_ascii_lowercase();
    role.contains("textbox") || role.contains("searchbox") || role.contains("combobox")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dom_json_from_playwright_section_wrapper() {
        let wrapped = "### Result\n{\n  \"url\": \"https://example.test/\",\n  \"title\": \"Home\",\n  \"text\": \"Hello\",\n  \"candidates\": [{\"ref\": \"d1\", \"role\": \"button\", \"label\": \"Sign in\"}]\n}\n### Ran Playwright code\n```js\nawait page.evaluate(`() => { return {a: 1}; }`);\n```";
        let snapshot = Snapshot::from_dom_json(wrapped).expect("parse wrapped result");
        assert_eq!(snapshot.url.as_deref(), Some("https://example.test/"));
        assert_eq!(snapshot.candidates.len(), 1);
        assert_eq!(
            snapshot
                .candidates
                .first()
                .map(|candidate| candidate.reference.as_str()),
            Some("d1")
        );
    }
}
