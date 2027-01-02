//! Binary wire protocol and bootstrap framing for `chan __pty-shim` sidecars.
//!
//! Framing layout: `u8 tag` + `u32 le len` + `payload[len]`. Any frame whose
//! declared length exceeds [`MAX_FRAME_BYTES`] is rejected before allocation.
//!
//! Forward-compatibility contract: the leading binary prefix of `0x01 Hello`
//! (`version`, `library_id`, `tenant_id`, `session_id`, `incarnation`,
//! `shim_pid`, `shim_creation_time`) and the 4-byte LE payload of `0x0E Close`
//! are frozen across protocol versions so a newer controller can always inspect
//! identity and close an incompatible shim cleanly without unlinking live
//! endpoints.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const SIDECAR_PROTOCOL_VERSION: u16 = 1;
/// Hard ceiling for any wire frame payload (1 MiB).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Ceiling for raw byte payloads in `0x03 Replay` and `0x04 Output` (64 KiB).
pub const MAX_DATA_CHUNK_BYTES: usize = 64 * 1024;
/// Ceiling for JSON metadata carried in `Hello` and `UpdateMeta` (256 KiB).
pub const MAX_META_JSON_BYTES: usize = 256 * 1024;
/// Ceiling for length-prefixed JSON bootstrap messages on stdin/stdout (512 KiB).
pub const MAX_BOOTSTRAP_BYTES: usize = 512 * 1024;

pub const DEFAULT_ORPHAN_TTL_SECS: u64 = 15 * 60;
pub const DEFAULT_EXIT_GRACE_SECS: u64 = 30;

// Wire frame tags.
pub const TAG_HELLO: u8 = 0x01;
pub const TAG_ATTACH: u8 = 0x02;
pub const TAG_REPLAY: u8 = 0x03;
pub const TAG_OUTPUT: u8 = 0x04;
pub const TAG_PTY_META: u8 = 0x05;
pub const TAG_INPUT: u8 = 0x06;
pub const TAG_INPUT_SEQUENCE: u8 = 0x07;
pub const TAG_PROGRAM_STATUS_REPLY: u8 = 0x08;
pub const TAG_RESIZE: u8 = 0x09;
pub const TAG_REDRAW: u8 = 0x0A;
pub const TAG_UPDATE_META: u8 = 0x0B;
pub const TAG_DETACH: u8 = 0x0C;
pub const TAG_DETACH_ACK: u8 = 0x0D;
pub const TAG_CLOSE: u8 = 0x0E;
pub const TAG_EXIT: u8 = 0x0F;
pub const TAG_ERROR: u8 = 0x10;
pub const TAG_REPLAY_END: u8 = 0x11;
pub const TAG_RESIZE_ACK: u8 = 0x12;

// Structured protocol error codes carried in `0x10 Error`.
pub const ERR_UNSUPPORTED_VERSION: u16 = 1;
pub const ERR_STALE_EPOCH: u16 = 2;
pub const ERR_CURSOR_PAST_TAIL: u16 = 3;
pub const ERR_RESIZE_FAILED: u16 = 4;
pub const ERR_BAD_FRAME: u16 = 5;
pub const ERR_LAPPED: u16 = 6;
pub const ERR_NOT_ATTACHED: u16 = 7;
pub const ERR_IO: u16 = 8;
pub const ERR_CLOSE_TIMEOUT: u16 = 9;
pub const ERR_INPUT_QUEUE_FULL: u16 = 10;

/// Child exit status reported by `__pty-shim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShimExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_name: Option<String>,
}

/// Frozen leading identity prefix of `0x01 Hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloPrefix {
    pub version: u16,
    pub library_id: String,
    pub tenant_id: String,
    pub session_id: String,
    pub incarnation: String,
    pub shim_pid: u32,
    pub shim_creation_time: u64,
}

/// Version-1 body following [`HelloPrefix`] inside `0x01 Hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloBody {
    pub child_pid: Option<u32>,
    pub child_creation_time: u64,
    pub rows: u16,
    pub cols: u16,
    #[serde(default)]
    pub px_w: u16,
    #[serde(default)]
    pub px_h: u16,
    pub exited: Option<ShimExit>,
    pub pty_seq_head: u64,
    pub pty_seq_tail: u64,
    pub fg_pgrp: Option<u32>,
    pub echo: Option<bool>,
    #[serde(default)]
    pub alt_screen: bool,
    #[serde(default)]
    pub private_modes: Vec<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vt_tail: Vec<u8>,
    #[serde(default)]
    pub meta_json: String,
}

/// Full `0x01 Hello` frame sent by `__pty-shim` immediately after peer auth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloFrame {
    pub prefix: HelloPrefix,
    pub body: HelloBody,
}

/// Bootstrap specification sent privately from parent to `__pty-shim` over
/// stdin (never argv), then closed before the shim runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnSpec {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub rows: u16,
    pub cols: u16,
    pub px_w: u16,
    pub px_h: u16,
    pub endpoint: String,
    pub library_id: String,
    pub tenant_id: String,
    pub session_id: String,
    pub incarnation: String,
    pub ring_bytes: usize,
    pub orphan_ttl_secs: u64,
    pub exit_grace_secs: u64,
    pub initial_meta_json: String,
}

/// Bootstrap acknowledgement written once by `__pty-shim` to stdout before
/// closing stdout and detaching into its IPC loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ShimReady {
    Ok {
        shim_pid: u32,
        shim_creation_time: u64,
        child_pid: Option<u32>,
        child_creation_time: u64,
    },
    Err {
        message: String,
    },
}

/// All wire frames exchanged over the authenticated sidecar IPC stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarFrame {
    Hello(Box<HelloFrame>),
    Attach {
        version: u16,
        epoch: u64,
        since_pty_seq: u64,
    },
    Replay {
        pty_seq_start: u64,
        bytes: Vec<u8>,
    },
    ReplayEnd {
        pty_seq_end: u64,
        lossy: bool,
        alt_screen: bool,
        private_modes: Vec<u16>,
        vt_tail: Vec<u8>,
    },
    Output {
        pty_seq_start: u64,
        bytes: Vec<u8>,
    },
    PtyMeta {
        fg_pgrp: Option<u32>,
        echo: Option<bool>,
    },
    Input(Vec<u8>),
    InputSequence {
        gap_ms: u32,
        parts: Vec<Vec<u8>>,
    },
    ProgramStatusReply(Vec<u8>),
    Resize {
        rows: u16,
        cols: u16,
        px_w: u16,
        px_h: u16,
    },
    ResizeAck {
        rows: u16,
        cols: u16,
        px_w: u16,
        px_h: u16,
    },
    Redraw,
    UpdateMeta(String),
    Detach,
    DetachAck,
    Close {
        grace_ms: u32,
    },
    Exit(ShimExit),
    Error {
        code: u16,
        message: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct ReplayEndWire {
    pty_seq_end: u64,
    lossy: bool,
    alt_screen: bool,
    private_modes: Vec<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    vt_tail: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PtyMetaWire {
    fg_pgrp: Option<u32>,
    echo: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
struct InputSequenceWire {
    gap_ms: u32,
    parts: Vec<Vec<u8>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ErrorWire {
    code: u16,
    message: String,
}

fn push_str(buf: &mut Vec<u8>, s: &str) -> io::Result<()> {
    let len = u32::try_from(s.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "string exceeds u32"))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

fn read_u16(slice: &mut &[u8]) -> io::Result<u16> {
    if slice.len() < 2 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated u16"));
    }
    let bytes = [slice[0], slice[1]];
    *slice = &slice[2..];
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32(slice: &mut &[u8]) -> io::Result<u32> {
    if slice.len() < 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated u32"));
    }
    let bytes = [slice[0], slice[1], slice[2], slice[3]];
    *slice = &slice[4..];
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(slice: &mut &[u8]) -> io::Result<u64> {
    if slice.len() < 8 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated u64"));
    }
    let bytes = [
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ];
    *slice = &slice[8..];
    Ok(u64::from_le_bytes(bytes))
}

fn read_str(slice: &mut &[u8]) -> io::Result<String> {
    let len = read_u32(slice)? as usize;
    if slice.len() < len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated string",
        ));
    }
    let (head, rest) = slice.split_at(len);
    *slice = rest;
    String::from_utf8(head.to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf-8 in frame"))
}

/// Decode only the frozen leading identity prefix of a `0x01 Hello` payload,
/// ignoring any trailing version-specific body bytes.
pub fn decode_hello_prefix(mut payload: &[u8]) -> io::Result<(HelloPrefix, &[u8])> {
    let version = read_u16(&mut payload)?;
    let library_id = read_str(&mut payload)?;
    let tenant_id = read_str(&mut payload)?;
    let session_id = read_str(&mut payload)?;
    let incarnation = read_str(&mut payload)?;
    let shim_pid = read_u32(&mut payload)?;
    let shim_creation_time = read_u64(&mut payload)?;
    Ok((
        HelloPrefix {
            version,
            library_id,
            tenant_id,
            session_id,
            incarnation,
            shim_pid,
            shim_creation_time,
        },
        payload,
    ))
}

/// Encode a single [`SidecarFrame`] into `tag(1) + len_le(4) + payload`.
pub fn encode_frame(frame: &SidecarFrame) -> io::Result<Vec<u8>> {
    let (tag, payload) = match frame {
        SidecarFrame::Hello(hello) => {
            if hello.body.meta_json.len() > MAX_META_JSON_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Hello meta_json exceeds budget",
                ));
            }
            let mut buf = Vec::new();
            buf.extend_from_slice(&hello.prefix.version.to_le_bytes());
            push_str(&mut buf, &hello.prefix.library_id)?;
            push_str(&mut buf, &hello.prefix.tenant_id)?;
            push_str(&mut buf, &hello.prefix.session_id)?;
            push_str(&mut buf, &hello.prefix.incarnation)?;
            buf.extend_from_slice(&hello.prefix.shim_pid.to_le_bytes());
            buf.extend_from_slice(&hello.prefix.shim_creation_time.to_le_bytes());
            let body = serde_json::to_vec(&hello.body)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            buf.extend_from_slice(&body);
            (TAG_HELLO, buf)
        }
        SidecarFrame::Attach {
            version,
            epoch,
            since_pty_seq,
        } => {
            let mut buf = Vec::with_capacity(18);
            buf.extend_from_slice(&version.to_le_bytes());
            buf.extend_from_slice(&epoch.to_le_bytes());
            buf.extend_from_slice(&since_pty_seq.to_le_bytes());
            (TAG_ATTACH, buf)
        }
        SidecarFrame::Replay {
            pty_seq_start,
            bytes,
        } => {
            if bytes.len() > MAX_DATA_CHUNK_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Replay chunk exceeds MAX_DATA_CHUNK_BYTES",
                ));
            }
            let mut buf = Vec::with_capacity(8 + bytes.len());
            buf.extend_from_slice(&pty_seq_start.to_le_bytes());
            buf.extend_from_slice(bytes);
            (TAG_REPLAY, buf)
        }
        SidecarFrame::ReplayEnd {
            pty_seq_end,
            lossy,
            alt_screen,
            private_modes,
            vt_tail,
        } => {
            let body = serde_json::to_vec(&ReplayEndWire {
                pty_seq_end: *pty_seq_end,
                lossy: *lossy,
                alt_screen: *alt_screen,
                private_modes: private_modes.clone(),
                vt_tail: vt_tail.clone(),
            })
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            (TAG_REPLAY_END, body)
        }
        SidecarFrame::Output {
            pty_seq_start,
            bytes,
        } => {
            if bytes.len() > MAX_DATA_CHUNK_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Output chunk exceeds MAX_DATA_CHUNK_BYTES",
                ));
            }
            let mut buf = Vec::with_capacity(8 + bytes.len());
            buf.extend_from_slice(&pty_seq_start.to_le_bytes());
            buf.extend_from_slice(bytes);
            (TAG_OUTPUT, buf)
        }
        SidecarFrame::PtyMeta { fg_pgrp, echo } => {
            let body = serde_json::to_vec(&PtyMetaWire {
                fg_pgrp: *fg_pgrp,
                echo: *echo,
            })
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            (TAG_PTY_META, body)
        }
        SidecarFrame::Input(bytes) => (TAG_INPUT, bytes.clone()),
        SidecarFrame::InputSequence { gap_ms, parts } => {
            let body = serde_json::to_vec(&InputSequenceWire {
                gap_ms: *gap_ms,
                parts: parts.clone(),
            })
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            (TAG_INPUT_SEQUENCE, body)
        }
        SidecarFrame::ProgramStatusReply(bytes) => (TAG_PROGRAM_STATUS_REPLY, bytes.clone()),
        SidecarFrame::Resize {
            rows,
            cols,
            px_w,
            px_h,
        } => {
            let mut buf = Vec::with_capacity(8);
            buf.extend_from_slice(&rows.to_le_bytes());
            buf.extend_from_slice(&cols.to_le_bytes());
            buf.extend_from_slice(&px_w.to_le_bytes());
            buf.extend_from_slice(&px_h.to_le_bytes());
            (TAG_RESIZE, buf)
        }
        SidecarFrame::ResizeAck {
            rows,
            cols,
            px_w,
            px_h,
        } => {
            let mut buf = Vec::with_capacity(8);
            buf.extend_from_slice(&rows.to_le_bytes());
            buf.extend_from_slice(&cols.to_le_bytes());
            buf.extend_from_slice(&px_w.to_le_bytes());
            buf.extend_from_slice(&px_h.to_le_bytes());
            (TAG_RESIZE_ACK, buf)
        }
        SidecarFrame::Redraw => (TAG_REDRAW, Vec::new()),
        SidecarFrame::UpdateMeta(meta_json) => {
            if meta_json.len() > MAX_META_JSON_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "UpdateMeta payload exceeds MAX_META_JSON_BYTES",
                ));
            }
            (TAG_UPDATE_META, meta_json.as_bytes().to_vec())
        }
        SidecarFrame::Detach => (TAG_DETACH, Vec::new()),
        SidecarFrame::DetachAck => (TAG_DETACH_ACK, Vec::new()),
        SidecarFrame::Close { grace_ms } => (TAG_CLOSE, grace_ms.to_le_bytes().to_vec()),
        SidecarFrame::Exit(exit) => {
            let body = serde_json::to_vec(exit)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            (TAG_EXIT, body)
        }
        SidecarFrame::Error { code, message } => {
            let body = serde_json::to_vec(&ErrorWire {
                code: *code,
                message: message.clone(),
            })
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            (TAG_ERROR, body)
        }
    };

    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "frame payload {} exceeds MAX_FRAME_BYTES ({MAX_FRAME_BYTES})",
                payload.len()
            ),
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame length overflow"))?;
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(tag);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode a frame payload given its validated `tag` and `payload` slice.
pub fn decode_frame(tag: u8, payload: &[u8]) -> io::Result<SidecarFrame> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame payload exceeds MAX_FRAME_BYTES",
        ));
    }
    match tag {
        TAG_HELLO => {
            let (prefix, rest) = decode_hello_prefix(payload)?;
            let body: HelloBody = serde_json::from_slice(rest)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if body.meta_json.len() > MAX_META_JSON_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Hello meta_json exceeds MAX_META_JSON_BYTES",
                ));
            }
            Ok(SidecarFrame::Hello(Box::new(HelloFrame { prefix, body })))
        }
        TAG_ATTACH => {
            let mut slice = payload;
            let version = read_u16(&mut slice)?;
            let epoch = read_u64(&mut slice)?;
            let since_pty_seq = read_u64(&mut slice)?;
            if !slice.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes in Attach frame",
                ));
            }
            Ok(SidecarFrame::Attach {
                version,
                epoch,
                since_pty_seq,
            })
        }
        TAG_REPLAY => {
            let mut slice = payload;
            let pty_seq_start = read_u64(&mut slice)?;
            if slice.len() > MAX_DATA_CHUNK_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Replay chunk exceeds MAX_DATA_CHUNK_BYTES",
                ));
            }
            Ok(SidecarFrame::Replay {
                pty_seq_start,
                bytes: slice.to_vec(),
            })
        }
        TAG_REPLAY_END => {
            let wire: ReplayEndWire = serde_json::from_slice(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(SidecarFrame::ReplayEnd {
                pty_seq_end: wire.pty_seq_end,
                lossy: wire.lossy,
                alt_screen: wire.alt_screen,
                private_modes: wire.private_modes,
                vt_tail: wire.vt_tail,
            })
        }
        TAG_OUTPUT => {
            let mut slice = payload;
            let pty_seq_start = read_u64(&mut slice)?;
            if slice.len() > MAX_DATA_CHUNK_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Output chunk exceeds MAX_DATA_CHUNK_BYTES",
                ));
            }
            Ok(SidecarFrame::Output {
                pty_seq_start,
                bytes: slice.to_vec(),
            })
        }
        TAG_PTY_META => {
            let wire: PtyMetaWire = serde_json::from_slice(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(SidecarFrame::PtyMeta {
                fg_pgrp: wire.fg_pgrp,
                echo: wire.echo,
            })
        }
        TAG_INPUT => Ok(SidecarFrame::Input(payload.to_vec())),
        TAG_INPUT_SEQUENCE => {
            let wire: InputSequenceWire = serde_json::from_slice(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(SidecarFrame::InputSequence {
                gap_ms: wire.gap_ms,
                parts: wire.parts,
            })
        }
        TAG_PROGRAM_STATUS_REPLY => Ok(SidecarFrame::ProgramStatusReply(payload.to_vec())),
        TAG_RESIZE => {
            let mut slice = payload;
            let rows = read_u16(&mut slice)?;
            let cols = read_u16(&mut slice)?;
            let px_w = read_u16(&mut slice)?;
            let px_h = read_u16(&mut slice)?;
            if !slice.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes in Resize frame",
                ));
            }
            Ok(SidecarFrame::Resize {
                rows,
                cols,
                px_w,
                px_h,
            })
        }
        TAG_RESIZE_ACK => {
            let mut slice = payload;
            let rows = read_u16(&mut slice)?;
            let cols = read_u16(&mut slice)?;
            let px_w = read_u16(&mut slice)?;
            let px_h = read_u16(&mut slice)?;
            if !slice.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes in ResizeAck frame",
                ));
            }
            Ok(SidecarFrame::ResizeAck {
                rows,
                cols,
                px_w,
                px_h,
            })
        }
        TAG_REDRAW => {
            if !payload.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes in Redraw frame",
                ));
            }
            Ok(SidecarFrame::Redraw)
        }
        TAG_UPDATE_META => {
            if payload.len() > MAX_META_JSON_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "UpdateMeta payload exceeds MAX_META_JSON_BYTES",
                ));
            }
            let text = String::from_utf8(payload.to_vec())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf-8"))?;
            Ok(SidecarFrame::UpdateMeta(text))
        }
        TAG_DETACH => {
            if !payload.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes in Detach frame",
                ));
            }
            Ok(SidecarFrame::Detach)
        }
        TAG_DETACH_ACK => {
            if !payload.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes in DetachAck frame",
                ));
            }
            Ok(SidecarFrame::DetachAck)
        }
        TAG_CLOSE => {
            let mut slice = payload;
            let grace_ms = read_u32(&mut slice)?;
            if !slice.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing bytes in Close frame",
                ));
            }
            Ok(SidecarFrame::Close { grace_ms })
        }
        TAG_EXIT => {
            let exit: ShimExit = serde_json::from_slice(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(SidecarFrame::Exit(exit))
        }
        TAG_ERROR => {
            let wire: ErrorWire = serde_json::from_slice(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(SidecarFrame::Error {
                code: wire.code,
                message: wire.message,
            })
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown sidecar frame tag 0x{other:02x}"),
        )),
    }
}

/// Write one frame asynchronously and flush.
pub async fn write_frame_async<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &SidecarFrame,
) -> io::Result<()> {
    let encoded = encode_frame(frame)?;
    writer.write_all(&encoded).await?;
    writer.flush().await
}

/// Read one raw `(tag, payload)` header and body asynchronously, rejecting
/// frames over [`MAX_FRAME_BYTES`] before allocating.
pub async fn read_raw_frame_async<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header).await?;
    let tag = header[0];
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("sidecar frame length {len} exceeds MAX_FRAME_BYTES ({MAX_FRAME_BYTES})"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok((tag, payload))
}

/// Read and decode one [`SidecarFrame`] asynchronously.
pub async fn read_frame_async<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<SidecarFrame> {
    let (tag, payload) = read_raw_frame_async(reader).await?;
    decode_frame(tag, &payload)
}

/// Cancel-safe incremental frame reader for use inside `tokio::select!`.
///
/// Unlike [`read_frame_async`], which performs two `read_exact` calls and
/// discards buffered header/payload bytes if dropped mid-frame by another
/// `select!` arm, `FrameReader` preserves partial header and payload bytes
/// across cancellations and only awaits single `AsyncReadExt::read` calls
/// (which are cancel-safe in Tokio).
#[derive(Debug, Default)]
pub struct FrameReader {
    header: [u8; 5],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
    payload_len: usize,
    header_parsed: bool,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel-safe read of the next raw `(tag, payload)` frame.
    pub async fn read_raw<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<(u8, Vec<u8>)> {
        while self.header_read < 5 {
            let n = reader.read(&mut self.header[self.header_read..]).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF while reading sidecar frame header",
                ));
            }
            self.header_read += n;
        }
        if !self.header_parsed {
            let len = u32::from_le_bytes([
                self.header[1],
                self.header[2],
                self.header[3],
                self.header[4],
            ]) as usize;
            if len > MAX_FRAME_BYTES {
                self.reset();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "sidecar frame length {len} exceeds MAX_FRAME_BYTES ({MAX_FRAME_BYTES})"
                    ),
                ));
            }
            self.payload_len = len;
            self.payload = vec![0u8; len];
            self.header_parsed = true;
        }
        while self.payload_read < self.payload_len {
            let n = reader
                .read(&mut self.payload[self.payload_read..self.payload_len])
                .await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF while reading sidecar frame payload",
                ));
            }
            self.payload_read += n;
        }
        let tag = self.header[0];
        let payload = std::mem::take(&mut self.payload);
        self.reset();
        Ok((tag, payload))
    }

    /// Cancel-safe read and decode of the next [`SidecarFrame`].
    pub async fn read_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<SidecarFrame> {
        let (tag, payload) = self.read_raw(reader).await?;
        decode_frame(tag, &payload)
    }

    fn reset(&mut self) {
        self.header_read = 0;
        self.payload_read = 0;
        self.payload_len = 0;
        self.header_parsed = false;
        self.payload.clear();
    }
}

/// Write a bounded length-prefixed JSON bootstrap message (`u32 le len` + JSON).
pub fn write_bootstrap_json<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let json =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if json.len() > MAX_BOOTSTRAP_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("bootstrap message exceeds MAX_BOOTSTRAP_BYTES ({MAX_BOOTSTRAP_BYTES})"),
        ));
    }
    let len = u32::try_from(json.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bootstrap length overflow"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&json)?;
    writer.flush()
}

/// Read a bounded length-prefixed JSON bootstrap message (`u32 le len` + JSON).
pub fn read_bootstrap_json<R: Read, T: DeserializeOwned>(reader: &mut R) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_BOOTSTRAP_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bootstrap message length {len} exceeds MAX_BOOTSTRAP_BYTES ({MAX_BOOTSTRAP_BYTES})"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_hello() -> HelloFrame {
        HelloFrame {
            prefix: HelloPrefix {
                version: SIDECAR_PROTOCOL_VERSION,
                library_id: "lib-0123456789abcdef".into(),
                tenant_id: "/api/ws-demo".into(),
                session_id: "0123456789abcdef0123456789abcdef".into(),
                incarnation: "fedcba9876543210".into(),
                shim_pid: 4242,
                shim_creation_time: 123_456_789,
            },
            body: HelloBody {
                child_pid: Some(4243),
                child_creation_time: 123_456_800,
                rows: 40,
                cols: 120,
                px_w: 960,
                px_h: 640,
                exited: None,
                pty_seq_head: 100,
                pty_seq_tail: 512,
                fg_pgrp: Some(4243),
                echo: Some(false),
                alt_screen: false,
                private_modes: vec![2004],
                vt_tail: Vec::new(),
                meta_json: r#"{"ok":true}"#.into(),
            },
        }
    }

    #[tokio::test]
    async fn every_frame_round_trips_over_async_stream() {
        let frames = vec![
            SidecarFrame::Hello(Box::new(sample_hello())),
            SidecarFrame::Attach {
                version: SIDECAR_PROTOCOL_VERSION,
                epoch: 7,
                since_pty_seq: 128,
            },
            SidecarFrame::Replay {
                pty_seq_start: 128,
                bytes: b"hello replay".to_vec(),
            },
            SidecarFrame::ReplayEnd {
                pty_seq_end: 140,
                lossy: true,
                alt_screen: true,
                private_modes: vec![1, 1000, 2004],
                vt_tail: b"\x1b[?20".to_vec(),
            },
            SidecarFrame::Output {
                pty_seq_start: 140,
                bytes: b"live bytes".to_vec(),
            },
            SidecarFrame::PtyMeta {
                fg_pgrp: Some(9001),
                echo: Some(true),
            },
            SidecarFrame::Input(b"ls\r".to_vec()),
            SidecarFrame::InputSequence {
                gap_ms: 15,
                parts: vec![b"a".to_vec(), b"b".to_vec()],
            },
            SidecarFrame::ProgramStatusReply(b"\x1b]7501;?\x07".to_vec()),
            SidecarFrame::Resize {
                rows: 30,
                cols: 100,
                px_w: 800,
                px_h: 480,
            },
            SidecarFrame::ResizeAck {
                rows: 30,
                cols: 100,
                px_w: 800,
                px_h: 480,
            },
            SidecarFrame::Redraw,
            SidecarFrame::UpdateMeta(r#"{"seq":42}"#.into()),
            SidecarFrame::Detach,
            SidecarFrame::DetachAck,
            SidecarFrame::Close { grace_ms: 1500 },
            SidecarFrame::Exit(ShimExit {
                code: Some(0),
                signal: None,
                signal_name: None,
            }),
            SidecarFrame::Error {
                code: ERR_STALE_EPOCH,
                message: "stale epoch".into(),
            },
        ];

        let mut wire = Vec::new();
        for frame in &frames {
            write_frame_async(&mut wire, frame).await.unwrap();
        }
        let mut cursor = std::io::Cursor::new(wire);
        for expected in frames {
            let decoded = read_frame_async(&mut cursor).await.unwrap();
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn frozen_hello_prefix_decodes_even_with_future_version_body() {
        let mut hello = sample_hello();
        hello.prefix.version = 2;
        let encoded = encode_frame(&SidecarFrame::Hello(Box::new(hello.clone()))).unwrap();
        // Replace trailing JSON body with opaque v2 bytes; frozen prefix must still decode.
        let payload = &encoded[5..];
        let (prefix, rest) = decode_hello_prefix(payload).unwrap();
        assert_eq!(prefix, hello.prefix);
        assert!(!rest.is_empty());

        let mut custom_v2 = payload[..payload.len() - rest.len()].to_vec();
        custom_v2.extend_from_slice(b"opaque-v2-binary-trailer");
        let (prefix2, rest2) = decode_hello_prefix(&custom_v2).unwrap();
        assert_eq!(prefix2, hello.prefix);
        assert_eq!(rest2, b"opaque-v2-binary-trailer");
    }

    #[test]
    fn frozen_close_frame_is_exact_four_byte_le_payload() {
        let encoded = encode_frame(&SidecarFrame::Close { grace_ms: 2500 }).unwrap();
        assert_eq!(encoded[0], TAG_CLOSE);
        assert_eq!(&encoded[1..5], &4u32.to_le_bytes());
        assert_eq!(&encoded[5..9], &2500u32.to_le_bytes());
        assert_eq!(encoded.len(), 9);
    }

    #[tokio::test]
    async fn oversize_and_corrupt_frames_are_rejected_before_allocation() {
        // Declared length > MAX_FRAME_BYTES with zero body bytes.
        let mut bad = vec![TAG_INPUT];
        bad.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        let mut cursor = std::io::Cursor::new(bad);
        let err = read_frame_async(&mut cursor).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Replay chunk > 64 KiB rejected by both encoder and decoder.
        let too_big = vec![b'x'; MAX_DATA_CHUNK_BYTES + 1];
        assert!(encode_frame(&SidecarFrame::Replay {
            pty_seq_start: 0,
            bytes: too_big.clone(),
        })
        .is_err());
        let mut raw_replay = 0u64.to_le_bytes().to_vec();
        raw_replay.extend_from_slice(&too_big);
        assert!(decode_frame(TAG_REPLAY, &raw_replay).is_err());

        // Unknown tag rejected.
        assert!(decode_frame(0xFE, &[]).is_err());
    }

    #[test]
    fn bootstrap_json_round_trips_and_enforces_bound() {
        let spec = SpawnSpec {
            argv: vec!["/bin/sh".into(), "-lc".into(), "echo hi".into()],
            cwd: PathBuf::from("/tmp"),
            env: BTreeMap::from([("CHAN".into(), "1".into())]),
            rows: 24,
            cols: 80,
            px_w: 0,
            px_h: 0,
            endpoint: "/tmp/chan-control-501/chan-pty-0123456789abcdef.sock".into(),
            library_id: "lib-1".into(),
            tenant_id: "/api/ws".into(),
            session_id: "sid-1".into(),
            incarnation: "0123456789abcdef".into(),
            ring_bytes: 2 * 1024 * 1024,
            orphan_ttl_secs: DEFAULT_ORPHAN_TTL_SECS,
            exit_grace_secs: DEFAULT_EXIT_GRACE_SECS,
            initial_meta_json: "{}".into(),
        };
        let mut buf = Vec::new();
        write_bootstrap_json(&mut buf, &spec).unwrap();
        let decoded: SpawnSpec = read_bootstrap_json(&mut buf.as_slice()).unwrap();
        assert_eq!(decoded, spec);

        let oversized_len = ((MAX_BOOTSTRAP_BYTES as u32) + 1).to_le_bytes();
        let err = read_bootstrap_json::<_, SpawnSpec>(&mut oversized_len.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn frame_reader_is_cancel_safe_across_partial_header_and_body() {
        let frames = vec![
            SidecarFrame::Input(b"hello world 0123456789".to_vec()),
            SidecarFrame::Detach,
            SidecarFrame::Resize {
                rows: 40,
                cols: 120,
                px_w: 960,
                px_h: 640,
            },
            SidecarFrame::Output {
                pty_seq_start: 42,
                bytes: vec![b'X'; 257],
            },
            SidecarFrame::DetachAck,
        ];
        let mut wire = Vec::new();
        for frame in &frames {
            wire.extend_from_slice(&encode_frame(frame).unwrap());
        }

        let (mut writer, mut reader) = tokio::io::duplex(64);
        let trickle = tokio::spawn(async move {
            // Dribble 1 byte at a time with yields so every single header and
            // body byte forces partial reads and select! cancellations.
            for chunk in wire.chunks(1) {
                writer.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }
        });

        let mut frame_reader = FrameReader::new();
        let mut decoded = Vec::new();
        let mut cancellations = 0usize;
        while decoded.len() < frames.len() {
            tokio::select! {
                res = frame_reader.read_frame(&mut reader) => {
                    decoded.push(res.expect("cancel-safe frame decode"));
                }
                _ = tokio::task::yield_now() => {
                    cancellations += 1;
                }
            }
        }
        trickle.await.unwrap();
        assert!(
            cancellations > 0,
            "expected select! to cancel mid-frame reads"
        );
        assert_eq!(decoded, frames);
    }

    #[tokio::test]
    async fn frame_reader_rejects_oversize_payload_before_allocating() {
        let oversize = (MAX_FRAME_BYTES as u32) + 1;
        let mut raw = Vec::new();
        raw.extend_from_slice(&oversize.to_le_bytes());
        raw.push(TAG_INPUT);
        let mut cursor = std::io::Cursor::new(raw);
        let mut reader = FrameReader::new();
        let err = reader.read_raw(&mut cursor).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
