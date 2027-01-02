//! Fixed-width network-order header followed by exact JSON bytes, then one
//! Ed25519 signature over everything preceding it. Requests and responses use
//! distinct signed tags. Only redemption can have an unknown recipient.
use super::*;
use ring::signature::{ED25519, UnparsedPublicKey};
use std::io::{self, Write};

const PREFIX: &[u8] = b"tingd/peer-rpc\0\x01";
pub(super) const BOOTSTRAP: u8 = 1;
pub(super) const PINNED: u8 = 2;
pub(super) const REPLY: u8 = 3;
const SIGNATURE: usize = 64;
const HEADER: usize = PREFIX.len() + 1 + 32 + 32 + 8 + 32;
pub(super) type Id = [u8; 32];

pub(super) struct Frame<'a> {
    pub tag: u8,
    pub sender: Id,
    pub recipient: Id,
    pub until: i64,
    /// Random nonce on a request; SHA-256 of the whole request on a reply.
    pub binding: Id,
    pub payload: &'a [u8],
}

pub(super) fn verify(raw: &[u8], limit: usize) -> Result<Frame<'_>> {
    if raw.len() <= HEADER + SIGNATURE || raw.len() > limit || !raw.starts_with(PREFIX) {
        return Err(auth::denied());
    }
    let (signed, signature) = raw.split_at(raw.len() - SIGNATURE);
    let mut fields = &signed[PREFIX.len()..];
    // Header length was checked above; none of these arrays is variable-sized.
    fn field<const N: usize>(input: &mut &[u8]) -> [u8; N] {
        let (v, rest) = input.split_at(N);
        *input = rest;
        v.try_into().unwrap()
    }
    let [tag] = field(&mut fields);
    let sender: Id = field(&mut fields);
    let recipient = field(&mut fields);
    let until = i64::from_be_bytes(field(&mut fields));
    let binding = field(&mut fields);
    fresh(until, now())?;
    UnparsedPublicKey::new(&ED25519, &sender)
        .verify(signed, signature)
        .map_err(|_| auth::denied())?;
    Ok(Frame {
        tag,
        sender,
        recipient,
        until,
        binding,
        payload: fields,
    })
}

pub(super) fn fresh(until: i64, clock: i64) -> Result<()> {
    // Clock skew can shorten an assertion but must never extend it indefinitely.
    if until <= clock || until > clock.saturating_add(35_000) {
        return Err(auth::denied());
    }
    Ok(())
}

/// Don't double an arbitrary operation result in memory to find its wire size.
struct Bounded(Vec<u8>, usize);
impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.len().saturating_add(bytes.len()) > self.1 {
            return Err(io::Error::other("Frame exceeds byte limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn sign(
    key: &Ed25519KeyPair,
    tag: u8,
    to: &Id,
    until: i64,
    binding: &Id,
    payload: &impl serde::Serialize,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut buf = Vec::from(PREFIX);
    buf.push(tag);
    buf.extend_from_slice(key.public_key().as_ref());
    buf.extend_from_slice(to);
    buf.extend_from_slice(&until.to_be_bytes());
    buf.extend_from_slice(binding);
    let mut buf = Bounded(buf, limit - SIGNATURE);
    serde_json::to_writer(&mut buf, payload).map_err(|_| oversized())?;
    let sig = key.sign(&buf.0);
    buf.0.extend_from_slice(sig.as_ref());
    Ok(buf.0)
}

pub(super) fn pubid(key: &Ed25519KeyPair) -> Id {
    key.public_key().as_ref().try_into().unwrap()
}

pub(super) fn pin(s: &str) -> Result<Id> {
    if s.len() != 44 {
        return Err(auth::denied());
    }
    let bytes: Id = STANDARD
        .decode(s)
        .ok()
        .and_then(|a| a.try_into().ok())
        .ok_or_else(auth::denied)?;
    if STANDARD.encode(bytes) != s {
        return Err(auth::denied());
    }
    Ok(bytes)
}
