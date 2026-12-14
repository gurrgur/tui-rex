use crate::rex::transport::Socket;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use ghostty_vt::{Terminal, snapshot};
use serde_json::Value;
use std::time::Duration;
use tokio_tungstenite::tungstenite::{Bytes, Message};

pub const TERMINAL_DATA_PROTOCOL: &str = "rex.data.terminal.v1";
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
pub const MAX_SNAPSHOT_BYTES: usize = 256 * 1024 * 1024;
const SNAPSHOT_MAGIC: &[u8; 10] = b"GHOSTSNP\x01\x00";
const SNAPSHOT_TAG_FINISH: u16 = 6;
const SNAPSHOT_TAG_KITTY_IMAGE: u16 = 9;

/// Server rejection code from a `0x82 || u8` data handshake frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandshakeRejected(pub u8);

impl HandshakeRejected {
    /// Whether retrying once with a fresh `data.connect` ticket can recover.
    ///
    /// On Rex servers, `0x01` means unknown/used/expired/revoked ticket (retryable with a fresh
    /// ticket), whereas `0x07` is a subprotocol mismatch (fatal).
    pub fn can_retry_with_fresh_ticket(self) -> bool {
        self.0 != 0x07
    }
}

impl std::fmt::Display for HandshakeRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Rex rejected data handshake (reason 0x{:02x})", self.0)
    }
}

impl std::error::Error for HandshakeRejected {}

#[derive(Debug)]
pub struct DataClosed {
    pub code: Option<u16>,
    pub reason: String,
}

impl DataClosed {
    /// WebSocket close 1008 ("policy violation") after handshake indicates the block does not
    /// provide this data ref; do not tight-loop reconnect.
    pub fn is_terminal_ref_error(&self) -> bool {
        self.code == Some(1008)
    }
}

impl std::fmt::Display for DataClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "data connection closed ({:?}): {}",
            self.code, self.reason
        )
    }
}

impl std::error::Error for DataClosed {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Welcome {
    pub token: [u8; 16],
    pub retention_ms: u32,
    pub nonce: u64,
}

pub async fn handshake(socket: &mut Socket, ticket: &str) -> Result<Welcome> {
    let ticket = URL_SAFE_NO_PAD
        .decode(ticket)
        .context("invalid base64url data ticket")?;
    ensure!(ticket.len() == 16, "invalid data ticket length");
    let mut msg = Vec::with_capacity(17);
    msg.push(0x01);
    msg.extend_from_slice(&ticket);
    exchange_handshake(socket, msg).await
}

pub async fn resume(socket: &mut Socket, token: &[u8; 16], offset: u64) -> Result<Welcome> {
    let mut msg = Vec::with_capacity(25);
    msg.push(0x02);
    msg.extend_from_slice(token);
    msg.extend_from_slice(&offset.to_le_bytes());
    exchange_handshake(socket, msg).await
}

async fn exchange_handshake(socket: &mut Socket, message: Vec<u8>) -> Result<Welcome> {
    socket.send(Message::Binary(message.into())).await?;
    let bytes = tokio::time::timeout(HANDSHAKE_TIMEOUT, next_binary(socket))
        .await
        .context("Rex data handshake timed out")??;
    parse_welcome(&bytes)
}

pub fn parse_welcome(bytes: &[u8]) -> Result<Welcome> {
    if bytes.first() == Some(&0x82) {
        return Err(HandshakeRejected(*bytes.get(1).unwrap_or(&0)).into());
    }
    ensure!(
        bytes.len() == 32 && bytes[0] == 0x81,
        "invalid data WELCOME frame (len={}, tag={:?})",
        bytes.len(),
        bytes.first()
    );
    let token: [u8; 16] = bytes[1..17].try_into()?;
    let retention_ms = u32::from_le_bytes(bytes[20..24].try_into()?);
    let nonce = u64::from_le_bytes(bytes[24..32].try_into()?);
    ensure!(nonce != 0, "invalid zero channel nonce in WELCOME");
    Ok(Welcome {
        token,
        retention_ms,
        nonce,
    })
}

pub async fn next_binary(socket: &mut Socket) -> Result<Bytes> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Binary(bytes))) => return Ok(bytes),
            Some(Ok(Message::Close(frame))) => {
                return Err(DataClosed {
                    code: frame.as_ref().map(|f| f.code.into()),
                    reason: frame.map(|f| f.reason.to_string()).unwrap_or_default(),
                }
                .into());
            }
            Some(Ok(Message::Ping(payload))) => {
                let _ = socket.send(Message::Pong(payload)).await;
            }
            Some(Ok(_)) => socket.flush().await?,
            Some(Err(err)) => return Err(err.into()),
            None => bail!("data connection ended"),
        }
    }
}

/// Incremental `GHOSTSNP` decoder whose active viewport is already decoded and live, while
/// scrollback pages and Kitty images are restored one record at a time via [`Self::step`].
pub struct PendingSnapshot {
    decoder: Option<snapshot::Decoder<'static>>,
    expected_end: usize,
    total_images: usize,
    decoded_images: usize,
}

impl PendingSnapshot {
    pub fn terminal(&self) -> Option<&Terminal> {
        self.decoder.as_ref()?.terminal()
    }

    pub fn terminal_mut(&mut self) -> Option<&mut Terminal> {
        self.decoder.as_mut()?.terminal_mut()
    }

    /// `(decoded_images, total_images)` while Kitty images are still loading; `None` if the
    /// snapshot carries no images.
    pub fn image_progress(&self) -> Option<(usize, usize)> {
        (self.total_images > 0).then_some((self.decoded_images, self.total_images))
    }

    /// Decode one trailing record (scrollback page or Kitty image). Returns `Ok(Some(terminal))`
    /// once the validated `FINISH` boundary is reached, or `Ok(None)` when more records remain.
    pub fn step(&mut self) -> Result<Option<Terminal>> {
        let Some(decoder) = self.decoder.as_mut() else {
            return Ok(None);
        };
        let prev_gen = decoder
            .terminal()
            .and_then(|t| t.kitty_graphics().ok())
            .and_then(|g| g.generation().ok())
            .unwrap_or(0);
        if decoder.next_record()? {
            let next_gen = decoder
                .terminal()
                .and_then(|t| t.kitty_graphics().ok())
                .and_then(|g| g.generation().ok())
                .unwrap_or(prev_gen);
            if next_gen != prev_gen && self.decoded_images < self.total_images {
                self.decoded_images += 1;
            }
            return Ok(None);
        }
        ensure!(
            decoder.source_offset()? == Some(self.expected_end),
            "snapshot decoder stopped before FINISH boundary"
        );
        let terminal = self
            .decoder
            .take()
            .and_then(snapshot::Decoder::into_terminal)
            .context("snapshot decoder returned no terminal")?;
        Ok(Some(terminal))
    }

    /// Finish decoding all remaining records synchronously (for tests).
    pub fn finish_all(mut self) -> Result<Terminal> {
        loop {
            if let Some(t) = self.step()? {
                return Ok(t);
            }
        }
    }
}

/// Buffers a `GHOSTSNP\x01\x00` snapshot across arbitrary WebSocket frames, locates the `FINISH`
/// record (tag 6), decodes the renderable prefix immediately via `Decoder::ready()`, and returns a
/// [`PendingSnapshot`] so remaining scrollback pages and Kitty images can decode lazily.
#[derive(Default)]
pub struct SnapshotBuffer {
    bytes: Vec<u8>,
    scan: usize,
    image_records: usize,
}

impl SnapshotBuffer {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Option<(PendingSnapshot, Vec<u8>)>> {
        ensure!(
            self.bytes.len().saturating_add(chunk.len()) <= MAX_SNAPSHOT_BYTES,
            "snapshot exceeds 256 MiB limit"
        );
        self.bytes.extend_from_slice(chunk);

        if self.scan == 0 {
            if self.bytes.len() < SNAPSHOT_MAGIC.len() {
                return Ok(None);
            }
            ensure!(
                &self.bytes[..SNAPSHOT_MAGIC.len()] == SNAPSHOT_MAGIC,
                "unsupported Ghostty snapshot envelope"
            );
            self.scan = SNAPSHOT_MAGIC.len();
        }

        while self.bytes.len() >= self.scan + 10 {
            let header = &self.bytes[self.scan..self.scan + 10];
            let tag = u16::from_le_bytes(header[0..2].try_into()?);
            let len = u32::from_le_bytes(header[2..6].try_into()?) as usize;
            ensure!(
                len <= MAX_SNAPSHOT_BYTES - self.scan - 10,
                "snapshot record exceeds limit"
            );
            let end = self.scan + 10 + len;
            if end > self.bytes.len() {
                return Ok(None);
            }
            if tag == SNAPSHOT_TAG_KITTY_IMAGE {
                self.image_records += 1;
            }
            self.scan = end;
            if tag == SNAPSHOT_TAG_FINISH {
                let rest = self.bytes[end..].to_vec();
                let mut snap_bytes = std::mem::take(&mut self.bytes);
                snap_bytes.truncate(end);
                let total_images = self.image_records;
                self.scan = 0;
                self.image_records = 0;

                let mut decoder = snapshot::Decoder::new(std::io::Cursor::new(snap_bytes))?;
                let _ = decoder.ready()?;
                return Ok(Some((
                    PendingSnapshot {
                        decoder: Some(decoder),
                        expected_end: end,
                        total_images,
                        decoded_images: 0,
                    },
                    rest,
                )));
            }
        }
        Ok(None)
    }
}

/// Piece emitted by [`ApcParser`], borrowed directly from input slices where contiguous.
pub enum Chunk<'a> {
    Output(&'a [u8]),
    Metadata(Value),
}

/// Splits raw VT output from nonce-matched Rex APC frames (`\x1b_rex1;<nonce>;<json>\x1b\\`).
/// Retains partial escape prefixes across WebSocket frame boundaries.
pub struct ApcParser {
    prefix: Vec<u8>,
    pending: Vec<u8>,
}

impl ApcParser {
    const LIMIT: usize = 1024 * 1024;

    pub fn new(nonce: u64) -> Self {
        Self {
            prefix: format!("\x1b_rex1;{nonce};").into_bytes(),
            pending: Vec::new(),
        }
    }

    pub fn feed_with(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(Chunk<'_>) -> Result<()>,
    ) -> Result<()> {
        self.feed_with_dyn(bytes, &mut emit)
    }

    fn feed_with_dyn(
        &mut self,
        bytes: &[u8],
        emit: &mut dyn FnMut(Chunk<'_>) -> Result<()>,
    ) -> Result<()> {
        let mut cursor = bytes;
        loop {
            if self.pending.is_empty() {
                let Some(esc_pos) = cursor.iter().position(|&b| b == 0x1b) else {
                    if !cursor.is_empty() {
                        emit(Chunk::Output(cursor))?;
                    }
                    return Ok(());
                };
                if esc_pos > 0 {
                    emit(Chunk::Output(&cursor[..esc_pos]))?;
                }
                cursor = &cursor[esc_pos..];
                if cursor.len() >= self.prefix.len() {
                    if cursor.starts_with(&self.prefix) {
                        if let Some(st_rel) = find_st(&cursor[self.prefix.len()..]) {
                            let body = &cursor[self.prefix.len()..self.prefix.len() + st_rel];
                            let value: Value = serde_json::from_slice(body)
                                .context("invalid JSON in Rex APC metadata")?;
                            emit(Chunk::Metadata(value))?;
                            cursor = &cursor[self.prefix.len() + st_rel + 2..];
                            continue;
                        }
                        ensure!(
                            cursor.len() <= Self::LIMIT,
                            "Rex APC exceeded 1 MiB limit without terminator"
                        );
                        self.pending.extend_from_slice(cursor);
                        return Ok(());
                    } else {
                        emit(Chunk::Output(&cursor[..1]))?;
                        cursor = &cursor[1..];
                        continue;
                    }
                } else if self.prefix.starts_with(cursor) {
                    self.pending.extend_from_slice(cursor);
                    return Ok(());
                } else {
                    emit(Chunk::Output(&cursor[..1]))?;
                    cursor = &cursor[1..];
                    continue;
                }
            } else {
                // Continue matching buffered partial prefix or APC body.
                if self.pending.len() < self.prefix.len() {
                    let needed = self.prefix.len() - self.pending.len();
                    let take = needed.min(cursor.len());
                    self.pending.extend_from_slice(&cursor[..take]);
                    cursor = &cursor[take..];
                    if !self.prefix.starts_with(&self.pending)
                        && !self.pending.starts_with(&self.prefix)
                    {
                        let flushed = std::mem::take(&mut self.pending);
                        // First byte wasn't a Rex APC; emit it and re-scan the rest cleanly.
                        emit(Chunk::Output(&flushed[..1]))?;
                        self.feed_with_dyn(&flushed[1..], emit)?;
                        continue;
                    }
                    if self.pending.len() < self.prefix.len() {
                        return Ok(());
                    }
                }
                // Prefix fully matched; look for ST (`\x1b\\`).
                let search_from = self.pending.len().saturating_sub(1).max(self.prefix.len());
                self.pending.extend_from_slice(cursor);
                if let Some(st_rel) = find_st(&self.pending[search_from..]) {
                    let st_idx = search_from + st_rel;
                    let body = &self.pending[self.prefix.len()..st_idx];
                    let value: Value =
                        serde_json::from_slice(body).context("invalid JSON in Rex APC metadata")?;
                    let tail = self.pending[st_idx + 2..].to_vec();
                    self.pending.clear();
                    emit(Chunk::Metadata(value))?;
                    if !tail.is_empty() {
                        self.feed_with_dyn(&tail, emit)?;
                    }
                    return Ok(());
                }
                ensure!(
                    self.pending.len() <= Self::LIMIT,
                    "Rex APC exceeded 1 MiB limit without terminator"
                );
                return Ok(());
            }
        }
    }
}

fn find_st(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|w| w == b"\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_and_reject_parsing() {
        let mut frame = vec![0x81];
        frame.extend_from_slice(&[7u8; 16]);
        frame.extend_from_slice(&[0u8; 3]);
        frame.extend_from_slice(&30_000u32.to_le_bytes());
        frame.extend_from_slice(&42u64.to_le_bytes());
        let w = parse_welcome(&frame).unwrap();
        assert_eq!(w.token, [7u8; 16]);
        assert_eq!(w.retention_ms, 30_000);
        assert_eq!(w.nonce, 42);

        let err = parse_welcome(&[0x82, 0x01]).unwrap_err();
        let rej = err.downcast_ref::<HandshakeRejected>().unwrap();
        assert!(rej.can_retry_with_fresh_ticket());

        let err2 = parse_welcome(&[0x82, 0x07]).unwrap_err();
        let rej2 = err2.downcast_ref::<HandshakeRejected>().unwrap();
        assert!(!rej2.can_retry_with_fresh_ticket());
    }

    #[test]
    fn apc_parser_splits_across_arbitrary_boundaries_and_ignores_wrong_nonce() {
        let mut parser = ApcParser::new(99);
        let input = b"hi\x1b_rex1;99;{\"type\":\"resize\",\"cols\":80,\"rows\":24}\x1b\\mid\x1b_rex1;77;{\"type\":\"fake\"}\x1b\\end";
        let mut outputs = Vec::new();
        let mut metas = Vec::new();
        for byte in input.chunks(3) {
            parser
                .feed_with(byte, |chunk| {
                    match chunk {
                        Chunk::Output(o) => outputs.extend_from_slice(o),
                        Chunk::Metadata(v) => metas.push(v),
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(
            String::from_utf8(outputs).unwrap(),
            "himid\x1b_rex1;77;{\"type\":\"fake\"}\x1b\\end"
        );
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0]["type"], "resize");
        assert_eq!(metas[0]["cols"], 80);
    }

    #[test]
    fn snapshot_buffer_roundtrips_real_ghostty_snapshot_in_small_chunks() {
        let mut term = Terminal::new(ghostty_vt::terminal::Options {
            cols: 20,
            rows: 5,
            max_scrollback: 100,
        })
        .unwrap();
        term.vt_write(b"hello rex");
        let encoded = snapshot::encode(&term).unwrap();
        let mut wire = encoded.as_ref().to_vec();
        wire.extend_from_slice(b"tail-bytes");

        let mut buf = SnapshotBuffer::default();
        let mut decoded = None;
        let mut remaining = Vec::new();
        for chunk in wire.chunks(7) {
            if decoded.is_some() {
                remaining.extend_from_slice(chunk);
            } else if let Some((t, rest)) = buf.push(chunk).unwrap() {
                decoded = Some(t);
                remaining.extend_from_slice(&rest);
            }
        }
        let restored = decoded.expect("snapshot must decode").finish_all().unwrap();
        assert_eq!(restored.cols().unwrap(), 20);
        assert_eq!(restored.rows().unwrap(), 5);
        assert_eq!(remaining, b"tail-bytes");
    }

    #[test]
    fn snapshot_buffer_rejects_bad_magic() {
        let mut buf = SnapshotBuffer::default();
        assert!(buf.push(b"NOTGHOSTSN").is_err());
    }
}
