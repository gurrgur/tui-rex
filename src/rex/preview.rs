//! Loads the text shown in "Go to Pane" for panes that have no live stream.
//!
//! Requests go out detached and are awaited alongside everything else in the host loop, so a slow
//! server delays the preview but never typing or pane output.

use crate::rex::transport::{ControlClient, parse_detached_response};
use rexrs::api::{
    BlockMethod,
    terminal::{Area, BlobRead, BlobReadResponse, Format, FormatResponse},
};
use serde_json::json;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// `terminal.format` honours `area` from this revision on. Older servers return everything.
pub const MIN_FORMAT_AREA_API: u32 = 37;
/// The most a reply may hold. It counts JSON escapes, so replies can be shorter than expected.
const MAX_REPLY_BYTES: i64 = 983_040;
const FIRST_BYTES: i64 = 32 * 1024;
const TAIL_BYTES: i64 = 32 * 1024;
const MAX_LINES: usize = 100;
/// Skips panes the selection only passes over.
const DELAY: Duration = Duration::from_millis(80);
const REFRESH: Duration = Duration::from_secs(1);
/// After a failed load.
const RETRY: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(5);

/// The end of a pane's screen as plain text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanePreview {
    pub block_id: String,
    pub lines: Vec<String>,
}

/// Something `PreviewLoader::advance` has to act on.
pub enum PreviewEvent {
    /// Time to ask for the target's screen.
    Due,
    /// A reply, or `None` when it didn't come.
    Reply(Option<String>),
}

struct Pending {
    rx: oneshot::Receiver<String>,
    deadline: Instant,
    step: Step,
}

#[derive(Clone, Copy)]
enum Step {
    Screen,
    /// The end of a result too long for one reply.
    Tail {
        id: u64,
        offset: i64,
        tries: u8,
    },
}

#[derive(Default)]
pub struct PreviewLoader {
    /// `(session, block)`.
    target: Option<(String, String)>,
    due: Option<Instant>,
    pending: Option<Pending>,
    loaded: bool,
}

impl PreviewLoader {
    /// Load `target` from now on, or stop. Forgets any reply still on its way.
    pub fn set_target(&mut self, target: Option<(String, String)>) {
        *self = Self {
            due: target.is_some().then(|| Instant::now() + DELAY),
            target,
            ..Self::default()
        };
    }

    /// Wait for the next thing to do. Cancel-safe; never resolves without a target.
    pub async fn next(&mut self) -> PreviewEvent {
        if let Some(p) = &mut self.pending {
            let reply = tokio::time::timeout_at(p.deadline.into(), &mut p.rx).await;
            return PreviewEvent::Reply(reply.ok().and_then(Result::ok));
        }
        match self.due {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
        PreviewEvent::Due
    }

    /// Handle an event from `next`; returns the preview once a load finishes.
    pub async fn advance(
        &mut self,
        event: PreviewEvent,
        client: &mut ControlClient,
        api_revision: u32,
    ) -> Option<PanePreview> {
        let step = self.pending.take().map(|p| p.step);
        self.due = None;
        let text = match (event, step) {
            (PreviewEvent::Due, _) => {
                let mut req = Format::new();
                req.format = Some("text".to_owned());
                req.trim = Some(true);
                req.max_bytes = Some(FIRST_BYTES);
                if api_revision >= MIN_FORMAT_AREA_API {
                    req.area = Some(Area::new().from(json!({ "tag": "active", "x": 0, "y": 0 })));
                }
                self.send(client, req, Step::Screen).await;
                None
            }
            (PreviewEvent::Reply(reply), Some(Step::Screen)) => {
                match parse::<FormatResponse>(reply) {
                    Some(FormatResponse {
                        content,
                        id: Some(id),
                        total: Some(total),
                        ..
                    }) if total > content.len() as i64 => {
                        // The screen is at the end.
                        let offset = (total - TAIL_BYTES).max(0);
                        self.send_tail(client, id, offset, 0).await;
                        None
                    }
                    reply => reply.map(|r| r.content),
                }
            }
            (PreviewEvent::Reply(reply), Some(Step::Tail { id, offset, tries })) => {
                match parse::<BlobReadResponse>(reply) {
                    // It may start in the middle of a line, or even of a character.
                    Some(r) if offset > 0 => Some(
                        r.data
                            .split_once('\n')
                            .map_or(r.data.clone(), |(_, t)| t.to_owned()),
                    ),
                    Some(r) => Some(r.data),
                    // The offset may be inside a character, which has at most four bytes.
                    None if offset > 0 && tries < 3 => {
                        self.send_tail(client, id, offset - 1, tries + 1).await;
                        None
                    }
                    None => None,
                }
            }
            (PreviewEvent::Reply(_), None) => None,
        };
        if self.pending.is_some() {
            return None;
        }
        // Older servers render the whole scrollback for each request: load once.
        if text.is_none() {
            self.due = Some(Instant::now() + RETRY);
        } else if api_revision >= MIN_FORMAT_AREA_API {
            self.due = Some(Instant::now() + REFRESH);
        }
        // A pane that can't be read is empty rather than loading forever, but a failed refresh
        // keeps what is shown.
        if text.is_none() && self.loaded {
            return None;
        }
        self.loaded = true;
        let (_, block_id) = self.target.clone()?;
        Some(PanePreview {
            block_id,
            lines: last_lines(&text.unwrap_or_default()),
        })
    }
}

impl PreviewLoader {
    async fn send_tail(&mut self, client: &mut ControlClient, id: u64, offset: i64, tries: u8) {
        let req = BlobRead::new()
            .id(id)
            .offset(offset)
            .max_bytes(MAX_REPLY_BYTES);
        self.send(client, req, Step::Tail { id, offset, tries })
            .await;
    }

    async fn send<M: BlockMethod>(&mut self, client: &mut ControlClient, req: M, step: Step) {
        let Some((session_id, block_id)) = &self.target else {
            return;
        };
        let req = req.on(session_id, block_id);
        // A failed send means the connection is gone, which the host loop notices itself.
        if let Ok(rx) = client.transport().detach(M::NAME, req).await {
            self.pending = Some(Pending {
                rx,
                deadline: Instant::now() + TIMEOUT,
                step,
            });
        }
    }
}

fn parse<T: serde::de::DeserializeOwned>(reply: Option<String>) -> Option<T> {
    parse_detached_response(&reply?).ok()
}

fn last_lines(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = lines.len().saturating_sub(MAX_LINES);
    lines[start..].iter().map(|l| (*l).to_owned()).collect()
}
