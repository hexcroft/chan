//! The framing of an editor-session journal: a file chan-server appends one
//! frame to, and syncs, for every batch of edits it accepts, beside the
//! recovery record the journal extends.
//!
//! ```text
//! file    = magic frame*
//! magic   = "CHANJNL1"                     8 bytes
//! frame   = len check payload
//! len     = u32 little endian              payload bytes, 1 ..= PAYLOAD_LIMIT
//! check   = first 8 bytes of SHA-256(payload)
//! ```
//!
//! A payload is opaque here. A whole journal is at most [`FILE_LIMIT`]
//! bytes, every byte counted; holding it there is its writer's admission
//! and its reader's bound, and [`walk`] reads whatever it is given.
//!
//! An append that a crash cuts short leaves a torn last frame, which
//! [`walk`] tells from damage: bytes that fail where a later frame still
//! verifies, or a file that does not start as a journal. Everything here is
//! pure: no file is opened, read or written.

use sha2::{Digest, Sha256};

/// The eight bytes every journal starts with.
pub const MAGIC: [u8; 8] = *b"CHANJNL1";

/// The most payload bytes one frame carries.
pub const PAYLOAD_LIMIT: usize = 256 * 1024;

/// The most bytes a whole journal holds, the magic and every frame counted.
pub const FILE_LIMIT: usize = 256 * 1024;

/// A frame's check: the first bytes of its payload's SHA-256.
const CHECK_LEN: usize = 8;

/// A frame's bytes ahead of its payload: the payload's length, then its check.
const HEADER_LEN: usize = 4 + CHECK_LEN;

/// Why a payload cannot be framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// A frame carries at least one payload byte.
    #[error("a journal frame cannot carry an empty payload")]
    Empty,
    /// The payload is over [`PAYLOAD_LIMIT`].
    #[error("a journal frame payload of {len} bytes is over the {PAYLOAD_LIMIT} byte limit")]
    TooLarge { len: usize },
}

/// The bytes of one frame carrying `payload`, refusing an empty payload and
/// one over [`PAYLOAD_LIMIT`].
pub fn frame(payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if payload.is_empty() {
        return Err(FrameError::Empty);
    }
    if payload.len() > PAYLOAD_LIMIT {
        return Err(FrameError::TooLarge { len: payload.len() });
    }
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&check(payload));
    out.extend_from_slice(payload);
    Ok(out)
}

/// How a journal's bytes end, after the frames that verify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Every byte belongs to the magic or to a frame that verifies.
    Whole,
    /// No frame verifies after the answered ones: the bytes run out inside a
    /// frame, a length is zero, over [`PAYLOAD_LIMIT`] or past the end of the
    /// file, or a check differs and nothing after it verifies. A crash in an
    /// append leaves this, as does a file shorter than the magic that is a
    /// prefix of it, the empty file included.
    Torn,
    /// A frame fails its check and a later frame verifies, the first eight
    /// bytes are not the magic, or the file is shorter than the magic and not
    /// a prefix of it. No append that a crash cuts short leaves this.
    Damaged,
}

/// What [`walk`] reads in a journal's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Walk<'a> {
    /// The payloads of the frames that verify before the first frame that
    /// does not, in file order, each borrowed from the bytes walked.
    pub payloads: Vec<&'a [u8]>,
    /// How many bytes those frames and the magic cover: a writer that goes
    /// on appending goes on from here. Zero when the magic is not whole.
    pub covered: usize,
    /// How the bytes end after them.
    pub end: End,
}

/// Walk a journal's bytes: the payloads of the frames that verify up to the
/// first that does not, the bytes they and the magic cover, and how the file
/// ends.
///
/// A frame that fails its check is stepped over to look for a later frame
/// that verifies, which makes the file [`End::Damaged`] rather than torn; a
/// frame whose length is not valid, or runs past the file, cannot be
/// stepped over, and ends the look. Never panics, and copies no payload.
pub fn walk(bytes: &[u8]) -> Walk<'_> {
    let mut walk = Walk {
        payloads: Vec::new(),
        covered: 0,
        end: End::Torn,
    };
    let Some(head) = bytes.get(..MAGIC.len()) else {
        if !MAGIC.starts_with(bytes) {
            walk.end = End::Damaged;
        }
        return walk;
    };
    if head != MAGIC {
        walk.end = End::Damaged;
        return walk;
    }
    let mut at = MAGIC.len();
    walk.covered = at;
    while at < bytes.len() {
        match read_at(bytes, at) {
            Read::Verified { payload, next } => {
                walk.payloads.push(payload);
                at = next;
                walk.covered = at;
            }
            Read::Failed { next } => {
                if verifies_from(bytes, next) {
                    walk.end = End::Damaged;
                }
                return walk;
            }
            Read::Unreadable => return walk,
        }
    }
    walk.end = End::Whole;
    walk
}

/// What sits at one offset of a journal, read as a frame.
enum Read<'a> {
    /// A frame that verifies, and the offset after it.
    Verified { payload: &'a [u8], next: usize },
    /// A frame whose length is valid and inside the file and whose check
    /// differs, and the offset after it.
    Failed { next: usize },
    /// No frame: the bytes run out inside its header or its payload, or its
    /// length is zero or over the limit.
    Unreadable,
}

fn read_at(bytes: &[u8], at: usize) -> Read<'_> {
    let Some(header) = at
        .checked_add(HEADER_LEN)
        .and_then(|end| bytes.get(at..end))
    else {
        return Read::Unreadable;
    };
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if len == 0 || len > PAYLOAD_LIMIT {
        return Read::Unreadable;
    }
    let start = at + HEADER_LEN;
    let next = start + len;
    let Some(payload) = bytes.get(start..next) else {
        return Read::Unreadable;
    };
    if check(payload) == header[4..] {
        Read::Verified { payload, next }
    } else {
        Read::Failed { next }
    }
}

/// Whether a frame verifies at `at` or after it, stepping over each frame
/// that fails its check, up to the first that cannot be read.
fn verifies_from(bytes: &[u8], mut at: usize) -> bool {
    loop {
        match read_at(bytes, at) {
            Read::Verified { .. } => return true,
            Read::Failed { next } => at = next,
            Read::Unreadable => return false,
        }
    }
}

fn check(payload: &[u8]) -> [u8; CHECK_LEN] {
    let digest = Sha256::digest(payload);
    let mut out = [0u8; CHECK_LEN];
    out.copy_from_slice(&digest[..CHECK_LEN]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A journal of `payloads`, and the offset each frame starts at, with the
    /// file's length last.
    fn journal(payloads: &[&[u8]]) -> (Vec<u8>, Vec<usize>) {
        let mut bytes = MAGIC.to_vec();
        let mut starts = Vec::new();
        for payload in payloads {
            starts.push(bytes.len());
            bytes.extend(frame(payload).expect("frame"));
        }
        starts.push(bytes.len());
        (bytes, starts)
    }

    fn set_len(bytes: &mut [u8], frame_at: usize, len: u32) {
        bytes[frame_at..frame_at + 4].copy_from_slice(&len.to_le_bytes());
    }

    const PAYLOADS: [&[u8]; 4] = [b"first", b"second payload", b"third", b"{\"k\":\"last\"}"];

    #[test]
    fn whole_frames_walk_whole_and_a_cut_inside_the_last_is_a_torn_end_before_it() {
        let (bytes, starts) = journal(&PAYLOADS);
        let whole = walk(&bytes);
        assert_eq!(whole.end, End::Whole);
        assert_eq!(whole.payloads, PAYLOADS.to_vec());
        assert_eq!(whole.covered, bytes.len());

        let last = starts[PAYLOADS.len() - 1];
        let before = walk(&bytes[..last]);
        assert_eq!(before.end, End::Whole);
        assert_eq!(before.payloads, PAYLOADS[..3].to_vec());
        for cut in last + 1..bytes.len() {
            let torn = walk(&bytes[..cut]);
            assert_eq!(torn.end, End::Torn, "cut at {cut}");
            assert_eq!(torn.payloads, PAYLOADS[..3].to_vec(), "cut at {cut}");
            assert_eq!(torn.covered, last, "cut at {cut}");
        }
    }

    #[test]
    fn a_changed_byte_in_the_last_frame_is_a_torn_end_without_that_frame() {
        let (mut bytes, starts) = journal(&PAYLOADS);
        let last = starts[PAYLOADS.len() - 1];
        bytes[last + HEADER_LEN + 2] ^= 0x01;
        let torn = walk(&bytes);
        assert_eq!(torn.end, End::Torn);
        assert_eq!(torn.payloads, PAYLOADS[..3].to_vec());
        assert_eq!(torn.covered, last);
    }

    #[test]
    fn a_changed_byte_in_a_middle_frame_is_damage_after_the_frames_before_it() {
        for middle in 1..PAYLOADS.len() - 1 {
            let (mut bytes, starts) = journal(&PAYLOADS);
            bytes[starts[middle] + HEADER_LEN] ^= 0x20;
            let damaged = walk(&bytes);
            assert_eq!(damaged.end, End::Damaged, "frame {middle}");
            assert_eq!(damaged.payloads, PAYLOADS[..middle].to_vec());
            assert_eq!(damaged.covered, starts[middle]);
        }

        // Two failing frames in a row are both stepped over to the frame
        // that verifies after them.
        let (mut bytes, starts) = journal(&PAYLOADS);
        bytes[starts[1] + HEADER_LEN] ^= 0x20;
        bytes[starts[2] + 4] ^= 0x01;
        let damaged = walk(&bytes);
        assert_eq!(damaged.end, End::Damaged);
        assert_eq!(damaged.payloads, PAYLOADS[..1].to_vec());
    }

    #[test]
    fn a_length_zero_over_the_limit_or_past_the_end_is_a_torn_end_wherever_it_is() {
        let (bytes, starts) = journal(&PAYLOADS);
        for at in [1, PAYLOADS.len() - 1] {
            let past_end = (bytes.len() - starts[at] - HEADER_LEN + 1) as u32;
            for len in [0, PAYLOAD_LIMIT as u32 + 1, past_end] {
                let mut bytes = bytes.clone();
                set_len(&mut bytes, starts[at], len);
                let torn = walk(&bytes);
                assert_eq!(torn.end, End::Torn, "frame {at}, len {len}");
                assert_eq!(torn.payloads, PAYLOADS[..at].to_vec());
                assert_eq!(torn.covered, starts[at]);
            }
        }
    }

    #[test]
    fn bytes_that_do_not_start_as_the_magic_or_a_prefix_of_it_are_damaged() {
        let (bytes, _) = journal(&PAYLOADS);
        let mut other = bytes.clone();
        other[..8].copy_from_slice(b"CHANJNL2");
        let damaged: [&[u8]; 4] = [&other, b"NOPE", b"CHANX", b"XCHANJNL1"];
        for damaged in damaged {
            let read = walk(damaged);
            assert_eq!(read.end, End::Damaged, "{damaged:?}");
            assert!(read.payloads.is_empty());
            assert_eq!(read.covered, 0);
        }
        let torn: [&[u8]; 3] = [b"", b"CHAN", b"CHANJNL"];
        for torn in torn {
            let read = walk(torn);
            assert_eq!(read.end, End::Torn, "{torn:?}");
            assert!(read.payloads.is_empty());
            assert_eq!(read.covered, 0);
        }
        let magic_alone = walk(&MAGIC);
        assert_eq!(magic_alone.end, End::Whole);
        assert_eq!(magic_alone.covered, MAGIC.len());
    }

    #[test]
    fn a_frame_refuses_an_empty_payload_and_one_over_the_limit() {
        assert_eq!(frame(b""), Err(FrameError::Empty));
        let over = vec![b'x'; PAYLOAD_LIMIT + 1];
        assert_eq!(
            frame(&over),
            Err(FrameError::TooLarge {
                len: PAYLOAD_LIMIT + 1
            })
        );
        let at_limit = vec![b'x'; PAYLOAD_LIMIT];
        let (bytes, _) = journal(&[&at_limit]);
        let read = walk(&bytes);
        assert_eq!(read.end, End::Whole);
        assert_eq!(read.payloads, vec![&at_limit[..]]);
    }

    /// xorshift64*: a fixed seed keeps a failing case reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn random_frames_with_one_random_corruption_answer_only_frames_written() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for case in 0..4000 {
            let payloads: Vec<Vec<u8>> = (0..1 + rng.below(6))
                .map(|_| (0..1 + rng.below(48)).map(|_| rng.next() as u8).collect())
                .collect();
            let refs: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();
            let (mut bytes, starts) = journal(&refs);
            let kind = rng.below(5);
            match kind {
                0 => {
                    let at = rng.below(bytes.len());
                    bytes[at] ^= 1 + rng.below(255) as u8;
                }
                1 => bytes.truncate(rng.below(bytes.len())),
                2 => {
                    let at = rng.below(bytes.len() + 1);
                    bytes.insert(at, rng.next() as u8);
                }
                3 => {
                    bytes.remove(rng.below(bytes.len()));
                }
                _ => {
                    bytes.truncate(MAGIC.len());
                    bytes.extend((0..rng.below(200)).map(|_| rng.next() as u8));
                }
            }
            let read = walk(&bytes);
            let answered = read.payloads.len();
            assert!(answered <= refs.len(), "case {case}");
            assert_eq!(read.payloads, refs[..answered].to_vec(), "case {case}");
            if answered > 0 {
                assert_eq!(read.covered, starts[answered], "case {case}");
            }
            assert!(
                read.covered == 0 || read.covered == starts[answered],
                "case {case}"
            );
            match kind {
                0 | 2 | 3 => assert_ne!(read.end, End::Whole, "case {case}"),
                4 => assert!(read.payloads.is_empty(), "case {case}"),
                _ => {}
            }
        }
    }
}
