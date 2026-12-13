use crate::ui::terminal::sanitize_label;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

pub const MIN_PROMPT_API: u32 = 17;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RexPrompt {
    pub host_id: String,
    pub call_id: String,
    pub action: Option<String>,
    pub title: String,
    pub placeholder: Option<String>,
    pub value: Option<String>,
    pub confirm: Option<String>,
    pub kind: RexPromptKind,
    pub timeout_ms: u64,
    pub deadline: Instant,
    /// Optional rejection message from a server re-offer.
    pub rejection: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RexPromptKind {
    Input,
    Pick {
        multiple: bool,
        allow_other: bool,
        items: Vec<RexPromptItem>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RexPromptItem {
    /// Opaque server ID; never display or mutate.
    pub id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub detail: Option<String>,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RexPromptAnswer {
    Text(String),
    Ids(Vec<String>),
    Cancelled,
}

impl RexPromptAnswer {
    pub fn to_reply_result(&self) -> Value {
        match self {
            Self::Text(text) => json!({ "text": text }),
            Self::Ids(ids) => json!({ "ids": ids }),
            Self::Cancelled => json!({ "cancelled": true }),
        }
    }
}

#[derive(Deserialize)]
struct WirePromptFields {
    kind: String,
    title: String,
    placeholder: Option<String>,
    value: Option<String>,
    confirm: Option<String>,
}

#[derive(Deserialize)]
struct WirePickFields {
    #[serde(default)]
    multiple: bool,
    #[serde(default)]
    allow_other: bool,
    items: Option<Vec<WirePickItem>>,
}

#[derive(Deserialize)]
struct WirePickItem {
    id: String,
    title: String,
    subtitle: Option<String>,
    detail: Option<String>,
    #[serde(default)]
    selected: bool,
}

fn clean_opt(s: Option<String>, max_cols: usize) -> Option<String> {
    s.map(|v| sanitize_label(&v, max_cols))
        .filter(|v| !v.is_empty())
}

/// Parse a Rex `client_prompt_requested` event payload (API >= 17).
/// Returns `None` if the prompt kind or schema is unsupported, in which case the caller should
/// reply `error: { code: "not_supported" }` rather than cancelling across other devices.
pub fn parse_prompt_requested(payload: &Value, received: Instant) -> Option<RexPrompt> {
    let call_id = payload["call_id"].as_str()?.trim();
    if call_id.is_empty() {
        return None;
    }
    let timeout_ms = payload["timeout_ms"]
        .as_u64()
        .or_else(|| payload["timeout_ms"].as_i64().map(|_| 0))?
        .clamp(1_000, 3_660_000);
    let body = &payload["prompt"];
    let fields = WirePromptFields::deserialize(body).ok()?;
    if fields
        .value
        .as_ref()
        .is_some_and(|s| s.chars().take(4097).count() > 4096)
    {
        return None;
    }
    let kind = match fields.kind.as_str() {
        "input" => RexPromptKind::Input,
        "pick" => {
            if body["items"]
                .as_array()
                .is_some_and(|items| items.len() > 2000)
            {
                return None;
            }
            let pick = WirePickFields::deserialize(body).ok()?;
            let items = pick.items.unwrap_or_default();
            let mut seen_ids = HashSet::with_capacity(items.len());
            for item in &items {
                if item.id.is_empty() || item.id.len() > 1024 || !seen_ids.insert(item.id.as_str())
                {
                    return None;
                }
            }
            RexPromptKind::Pick {
                multiple: pick.multiple,
                allow_other: !pick.multiple && pick.allow_other,
                items: items
                    .into_iter()
                    .map(|item| RexPromptItem {
                        id: item.id,
                        title: sanitize_label(&item.title, 120),
                        subtitle: clean_opt(item.subtitle, 120),
                        detail: clean_opt(item.detail, 32),
                        selected: pick.multiple && item.selected,
                    })
                    .collect(),
            }
        }
        _ => return None,
    };

    let title = clean_opt(Some(fields.title), 100).unwrap_or_else(|| "Prompt".to_owned());
    let rejection = clean_opt(payload["message"].as_str().map(str::to_owned), 120);

    Some(RexPrompt {
        host_id: String::new(),
        call_id: call_id.to_owned(),
        action: clean_opt(payload["action"].as_str().map(str::to_owned), 60),
        title,
        placeholder: clean_opt(fields.placeholder, 80),
        value: fields.value.map(|s| sanitize_label(&s, 4096)),
        confirm: clean_opt(fields.confirm, 24).filter(|s| !s.eq_ignore_ascii_case("cancel")),
        kind,
        timeout_ms,
        deadline: received + Duration::from_millis(timeout_ms),
        rejection,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_input_and_pick_prompts_and_rejects_unknown_kind() {
        let now = Instant::now();
        let input = json!({
            "call_id": "call-1",
            "timeout_ms": 30000,
            "action": "git.branch",
            "prompt": {
                "kind": "input",
                "title": "New branch name",
                "placeholder": "feat/...",
                "value": "main"
            }
        });
        let p = parse_prompt_requested(&input, now).unwrap();
        assert_eq!(p.call_id, "call-1");
        assert_eq!(p.kind, RexPromptKind::Input);
        assert_eq!(p.value.as_deref(), Some("main"));

        let pick = json!({
            "call_id": "call-2",
            "timeout_ms": 15000,
            "prompt": {
                "kind": "pick",
                "title": "Choose targets",
                "multiple": true,
                "items": [
                    { "id": "a", "title": "Alpha", "selected": true },
                    { "id": "b", "title": "Beta", "subtitle": "secondary" }
                ]
            }
        });
        let p2 = parse_prompt_requested(&pick, now).unwrap();
        match p2.kind {
            RexPromptKind::Pick {
                multiple, items, ..
            } => {
                assert!(multiple);
                assert_eq!(items.len(), 2);
                assert!(items[0].selected);
                assert!(!items[1].selected);
            }
            _ => panic!("expected Pick"),
        }

        let unknown = json!({
            "call_id": "call-3",
            "timeout_ms": 15000,
            "prompt": { "kind": "password_magic", "title": "Secret" }
        });
        assert!(parse_prompt_requested(&unknown, now).is_none());
    }
}
