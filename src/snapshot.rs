//! Parse Playwright MCP accessibility snapshots into useful candidates.

use std::cmp::Reverse;

const MAX_CANDIDATES: usize = 80;

/// ARIA roles a browser agent can usefully act on.
const INTERACTIVE_ROLES: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "tab",
    "switch",
    "slider",
    "spinbutton",
    "treeitem",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub reference: String,
    pub role: String,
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

impl Snapshot {
    /// Rank candidates by goal-token overlap first, preserving snapshot order
    /// among equal scores.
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

pub fn parse(text: &str) -> Snapshot {
    let mut url = None;
    let mut title = None;
    let mut candidates: Vec<Candidate> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(value) = line.strip_prefix("- Page URL:") {
            url = Some(value.trim().to_owned());
            continue;
        }
        if let Some(value) = line.strip_prefix("- Page Title:") {
            title = Some(value.trim().to_owned());
            continue;
        }
        if line.contains("[disabled]") || line.contains("[aria-disabled]") {
            continue;
        }
        let Some(reference) = extract_ref(line) else {
            continue;
        };
        if candidates.len() >= MAX_CANDIDATES
            || candidates
                .iter()
                .any(|candidate| candidate.reference == reference)
        {
            continue;
        }
        let Some(prefix) = line.find("[ref=").and_then(|index| line.get(..index)) else {
            continue;
        };
        let cleaned = prefix.trim().trim_start_matches('-').trim();
        let (role, label) = match cleaned.split_once(char::is_whitespace) {
            Some((role, rest)) => (role.to_ascii_lowercase(), rest.trim().to_owned()),
            None => (cleaned.to_ascii_lowercase(), String::new()),
        };
        if !INTERACTIVE_ROLES.contains(&role.as_str()) {
            continue;
        }
        candidates.push(Candidate {
            reference,
            role,
            label,
        });
    }
    Snapshot {
        url,
        title,
        candidates,
        text: text.to_owned(),
    }
}

/// Extract `[ref=...]` only outside quoted labels, so text in a label can
/// never spoof a click target.
fn extract_ref(line: &str) -> Option<String> {
    let outside = strip_quoted(line);
    let start = outside.find("[ref=")? + "[ref=".len();
    let rest = outside.get(start..)?;
    let end = rest.find(']')?;
    let reference = rest.get(..end)?.trim();
    if reference.is_empty() {
        return None;
    }
    if !reference
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(reference.to_owned())
}

fn strip_quoted(line: &str) -> String {
    let mut outside = String::with_capacity(line.len());
    let mut quoted = false;
    let mut escaped = false;
    for ch in line.chars() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
                outside.push(' ');
            }
        } else if ch == '"' {
            quoted = true;
        } else {
            outside.push(ch);
        }
    }
    outside
}

/// Compact an accessibility snapshot into readable page text: drop raw URL
/// lines, YAML fences, protocol markers, and bracket attributes (refs, boxes,
/// cursor, levels) that are already represented by the candidate list.
pub fn compact_text(text: &str) -> String {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("```")
            || line.starts_with("### ")
            || line.starts_with("- Page URL:")
            || line.starts_with("- Page Title:")
            || line.starts_with("- /url:")
            || line.starts_with("/url:")
        {
            continue;
        }
        let cleaned = strip_brackets(line);
        let cleaned = cleaned.trim().trim_start_matches('-').trim();
        if cleaned.is_empty() {
            continue;
        }
        let bare = cleaned.trim_end_matches(':').trim();
        if matches!(bare, "generic" | "none" | "presentation" | "group") {
            continue;
        }
        lines.push(cleaned.to_owned());
    }
    lines.join("\n")
}

fn strip_brackets(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut depth = 0_usize;
    for ch in line.chars() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str("\n[truncated]");
    truncated
}

pub fn page_state_text(text: &str, max_chars: usize) -> String {
    truncate(&compact_text(text), max_chars)
}

pub fn is_text_input(role: &str) -> bool {
    let role = role.to_ascii_lowercase();
    role.contains("textbox")
        || role.contains("searchbox")
        || role.contains("combobox")
        || role == "text"
}
