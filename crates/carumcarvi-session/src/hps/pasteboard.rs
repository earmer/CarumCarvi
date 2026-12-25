// Apple pasteboard framing adapted from iShareScreen and MacCanvas (AGPL-3.0-or-later).
// Simplified to UTF-8/UTF-16 plain text for CarumCarvi.
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use zeroize::Zeroizing;

use crate::{
    clipboard,
    error::{Error, ErrorKind, Result},
};

use super::archive;

pub(super) const SEND: u8 = 0x1f;
const HEADER: usize = 16;
const MAX_ARCHIVE: usize = 32 * 1024 * 1024;
const MAX_SEND: usize = 7 * 1024 * 1024;
const UTF8: &[u8] = b"public.utf8-plain-text";

pub(super) fn monitor(enabled: bool) -> [u8; 8] {
    [0x15, 0, 0, if enabled { 1 } else { 2 }, 0, 0, 0, 0]
}

pub(super) const FETCH: [u8; 8] = [0x0b, 0, 0, 0, 0, 0, 0, 0];

pub(super) fn send_text(text: &str) -> Result<Zeroizing<Vec<u8>>> {
    let normalized = Zeroizing::new(clipboard::normalize_newlines(text));
    if normalized.len() > clipboard::MAX_TEXT || normalized.contains('\0') {
        return Err(Error::with_detail(
            ErrorKind::Protocol,
            "Clipboard text exceeds 1 MiB or contains NUL",
        ));
    }
    let mut archive = Zeroizing::new(Vec::with_capacity(20 + UTF8.len() + normalized.len()));
    archive.extend_from_slice(&1_u32.to_be_bytes());
    archive::append_bytes(&mut archive, UTF8);
    archive.extend_from_slice(&[0; 8]);
    archive::append_bytes(&mut archive, normalized.as_bytes());

    let uncompressed = archive.len();
    let mut wire = Zeroizing::new(Vec::with_capacity(
        HEADER + uncompressed + uncompressed / 16 + 256,
    ));
    wire.resize(HEADER, 0);
    let mut encoder = Compress::new(Compression::fast(), true);
    encoder
        .compress_vec(&archive, &mut wire, FlushCompress::Sync)
        .map_err(|_| Error::with_detail(ErrorKind::Protocol, "Could not encode clipboard"))?;
    if encoder.total_in() != uncompressed as u64 || !wire.ends_with(&[0, 0, 255, 255]) {
        return Err(Error::with_detail(
            ErrorKind::Protocol,
            "Could not finish clipboard message",
        ));
    }
    let compressed = (wire.len() - HEADER) as u32;
    if compressed as usize > MAX_SEND {
        return Err(Error::with_detail(
            ErrorKind::Protocol,
            "Compressed clipboard exceeds 7 MiB limit",
        ));
    }
    wire[0] = SEND;
    wire[8..12].copy_from_slice(&(uncompressed as u32).to_be_bytes());
    wire[12..HEADER].copy_from_slice(&compressed.to_be_bytes());
    Ok(wire)
}

#[derive(Default)]
pub(super) struct Incoming {
    remaining: usize,
    archive: Option<Zeroizing<Vec<u8>>>,
    expanded: usize,
}

impl Incoming {
    pub fn discard(&mut self) {
        self.archive = None;
    }

    pub fn in_progress(&self) -> bool {
        self.remaining != 0
    }

    pub fn push(&mut self, body: &[u8], enabled: bool) -> Option<Zeroizing<String>> {
        let payload = if self.in_progress() {
            body
        } else {
            let header = body.get(..HEADER)?;
            self.remaining = u32::from_be_bytes(header[12..16].try_into().ok()?) as usize;
            self.expanded = u32::from_be_bytes(header[8..12].try_into().ok()?) as usize;
            self.archive = (enabled
                && header[2] == 0
                && self.expanded <= MAX_ARCHIVE
                && self.remaining <= MAX_ARCHIVE)
                .then(|| Zeroizing::new(Vec::new()));
            &body[HEADER..]
        };
        if payload.len() > self.remaining {
            *self = Self::default();
            return None;
        }
        if let Some(archive) = &mut self.archive {
            archive.extend_from_slice(payload);
        }
        self.remaining -= payload.len();
        if self.remaining != 0 {
            return None;
        }
        decode(&self.archive.take()?, self.expanded)
    }
}

fn decode(compressed: &[u8], expanded: usize) -> Option<Zeroizing<String>> {
    if expanded == 0 || expanded > MAX_ARCHIVE {
        return None;
    }
    let mut archive = Zeroizing::new(vec![0; expanded + 1]);
    let mut decoder = Decompress::new(true);
    let status = decoder
        .decompress(compressed, &mut archive, FlushDecompress::Sync)
        .ok()?;
    if decoder.total_out() != expanded as u64
        || decoder.total_in() != compressed.len() as u64
        || (status != Status::StreamEnd && !compressed.ends_with(&[0, 0, 255, 255]))
    {
        return None;
    }
    unpack(&archive[..expanded])
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Flavor {
    Utf8,
    Utf16,
}

fn flavor(uti: &[u8]) -> Option<Flavor> {
    Some(match uti {
        UTF8
        | b"public.plain-text"
        | b"public.text"
        | b"NSStringPboardType"
        | b"text/plain"
        | b"text/plain;charset=utf-8" => Flavor::Utf8,
        b"public.utf16-plain-text" | b"public.utf16-external-plain-text" => Flavor::Utf16,
        _ => return None,
    })
}

fn unpack(mut input: &[u8]) -> Option<Zeroizing<String>> {
    while !input.is_empty() {
        if let Some(text) = read_item(&mut input) {
            return Some(text);
        }
    }
    None
}

fn read_item(input: &mut &[u8]) -> Option<Zeroizing<String>> {
    let mut best: Option<(Flavor, Zeroizing<String>)> = None;
    for _ in 0..archive::count(input)? {
        let mut alias = None;
        let (kind, data) = archive::flavor(input, |name| {
            alias = alias.or_else(|| flavor(name));
        })?;
        let kind = flavor(kind).or(alias);
        if data.is_empty() || data.len() > clipboard::MAX_TEXT {
            continue;
        }
        if let Some(k) = kind {
            if best.as_ref().is_some_and(|(bk, _)| *bk == Flavor::Utf8) {
                continue;
            }
            if let Some(text) = decode_text(k, data) {
                best = Some((k, text));
            }
        }
    }
    best.map(|(_, t)| t)
}

fn decode_text(kind: Flavor, data: &[u8]) -> Option<Zeroizing<String>> {
    let text = if kind == Flavor::Utf16 {
        let (data, le) = if let Some(r) = data.strip_prefix(&[0xff, 0xfe]) {
            (r, true)
        } else {
            (data.strip_prefix(&[0xfe, 0xff]).unwrap_or(data), false)
        };
        let (units, rem) = data.as_chunks::<2>();
        if !rem.is_empty() {
            return None;
        }
        let units: Zeroizing<Vec<u16>> = Zeroizing::new(
            units
                .iter()
                .map(|u| if le { u16::from_le_bytes(*u) } else { u16::from_be_bytes(*u) })
                .collect(),
        );
        Zeroizing::new(clipboard::normalize_newlines(&String::from_utf16(&units).ok()?))
    } else {
        Zeroizing::new(clipboard::normalize_newlines(std::str::from_utf8(data).ok()?))
    };
    if text.len() > clipboard::MAX_TEXT || text.contains('\0') {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_unicode_and_respects_disabled_flag() {
        let sample = send_text("CarumCarvi · 中文测试").unwrap();
        let mut receiver = Incoming::default();
        assert!(receiver.push(&sample[..22], true).is_none());
        assert!(receiver.in_progress());
        receiver.discard();
        assert!(receiver.push(&sample[22..], false).is_none());
        assert!(!receiver.in_progress());
        assert!(receiver.push(&sample, false).is_none());
        assert_eq!(
            receiver.push(&sample, true).as_deref().map(String::as_str),
            Some("CarumCarvi · 中文测试")
        );
    }
}
