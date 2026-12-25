use std::io::{Read, Write};

use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
use zeroize::Zeroizing;

use crate::error::{Error, ErrorKind, Result};

/// Extended Clipboard pseudo-encoding (`0xC0A1E5CE`).
pub const ENCODING: i32 = i32::from_be_bytes([0xc0, 0xa1, 0xe5, 0xce]);
pub const MAX_TEXT: usize = 1024 * 1024;

const TEXT: u32 = 1;
const CAPS: u32 = 1 << 24;
const REQUEST: u32 = 1 << 25;
const PEEK: u32 = 1 << 26;
const NOTIFY: u32 = 1 << 27;
const PROVIDE: u32 = 1 << 28;
const ACTIONS: u32 = 0xff00_0000;
const FORMATS: u32 = 0xffff;

pub fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Loop-suppression tracker for bidirectional text clipboard sync.
/// Remembers the last text received from the remote so echoing it back to
/// the OS clipboard never triggers an immediate resend.
#[derive(Default)]
pub struct ClipboardSync {
    enabled: bool,
    utf8: bool,
    last_text: Option<String>,
}

impl ClipboardSync {
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.last_text = None;
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_utf8(&mut self, utf8: bool) {
        self.utf8 = utf8;
    }

    pub fn supports_utf8(&self) -> bool {
        self.utf8
    }

    /// Returns `Some(normalized)` if the remote text should be written to the local clipboard.
    pub fn accept_remote(&mut self, raw: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let normalized = normalize_newlines(raw);
        if normalized.is_empty() || normalized.len() > MAX_TEXT || normalized.contains('\0') {
            return None;
        }
        if self.last_text.as_deref() == Some(normalized.as_str()) {
            return None;
        }
        self.last_text = Some(normalized.clone());
        Some(normalized)
    }

    /// Returns `Some(normalized)` if local clipboard text should be sent to the remote peer.
    pub fn prepare_send(&mut self, raw: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let normalized = normalize_newlines(raw);
        if normalized.is_empty() || normalized.len() > MAX_TEXT || normalized.contains('\0') {
            return None;
        }
        if self.last_text.as_deref() == Some(normalized.as_str()) {
            return None;
        }
        self.last_text = Some(normalized.clone());
        Some(normalized)
    }
}

pub enum ClipboardPacket {
    Text(Zeroizing<String>),
    Caps { utf8: bool },
    RequestText,
    Ignored,
}

pub fn read_packet(reader: &mut impl Read, length: i32, shared: bool) -> Result<ClipboardPacket> {
    let size = length.unsigned_abs() as usize;
    if size > MAX_TEXT {
        return Err(Error::with_detail(
            ErrorKind::Protocol,
            "Clipboard message exceeds 1 MiB",
        ));
    }
    let mut bytes = Zeroizing::new(vec![0u8; size]);
    reader.read_exact(&mut bytes)?;

    if !shared {
        return Ok(ClipboardPacket::Ignored);
    }

    // Legacy ServerCutText (Latin-1).
    if length >= 0 {
        let text: String = bytes.iter().map(|&b| char::from(b)).collect();
        if text.contains('\0') {
            return Ok(ClipboardPacket::Ignored);
        }
        return Ok(ClipboardPacket::Text(Zeroizing::new(normalize_newlines(&text))));
    }

    // Extended Clipboard message.
    if size < 4 {
        return Ok(ClipboardPacket::Ignored);
    }
    let flags = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let action = flags & ACTIONS;
    let formats = flags & FORMATS;
    let body = &bytes[4..];

    if action == CAPS {
        let utf8 = (formats & TEXT) != 0;
        return Ok(ClipboardPacket::Caps { utf8 });
    }
    if action == NOTIFY && (formats & TEXT) != 0 {
        return Ok(ClipboardPacket::RequestText);
    }
    if action == PROVIDE && (formats & TEXT) != 0 {
        if let Ok(decoded) = inflate_clipboard(body) {
            if decoded.len() >= 4 {
                let text_len = u32::from_be_bytes([decoded[0], decoded[1], decoded[2], decoded[3]]) as usize;
                if let Some(slice) = decoded.get(4..4 + text_len) {
                    let trimmed = slice.strip_suffix(&[0]).unwrap_or(slice);
                    if let Ok(s) = std::str::from_utf8(trimmed) {
                        if !s.contains('\0') {
                            return Ok(ClipboardPacket::Text(Zeroizing::new(normalize_newlines(s))));
                        }
                    }
                }
            }
        }
        return Ok(ClipboardPacket::Ignored);
    }
    Ok(ClipboardPacket::Ignored)
}

pub fn write_caps(writer: &mut impl Write) -> Result<()> {
    let flags = TEXT | CAPS | REQUEST | PEEK | NOTIFY | PROVIDE;
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&flags.to_be_bytes());
    payload.extend_from_slice(&(MAX_TEXT as u32).to_be_bytes());
    write_cut_text(writer, -(payload.len() as i32), &payload)
}

pub fn write_request_text(writer: &mut impl Write) -> Result<()> {
    let flags = TEXT | REQUEST;
    write_cut_text(writer, -4, &flags.to_be_bytes())
}

pub fn write_text(writer: &mut impl Write, text: &str, utf8: bool) -> Result<()> {
    let normalized = normalize_newlines(text);
    if utf8 {
        let crlf = normalized.replace('\n', "\r\n");
        let mut raw = Vec::with_capacity(5 + crlf.len());
        raw.extend_from_slice(&((crlf.len() + 1) as u32).to_be_bytes());
        raw.extend_from_slice(crlf.as_bytes());
        raw.push(0);
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw)?;
        let compressed = enc.finish()?;
        let mut payload = Vec::with_capacity(4 + compressed.len());
        payload.extend_from_slice(&(TEXT | PROVIDE).to_be_bytes());
        payload.extend_from_slice(&compressed);
        write_cut_text(writer, -(payload.len() as i32), &payload)
    } else {
        let latin1: Vec<u8> = normalized
            .chars()
            .filter_map(|ch| u8::try_from(u32::from(ch)).ok())
            .collect();
        write_cut_text(writer, latin1.len() as i32, &latin1)
    }
}

fn write_cut_text(writer: &mut impl Write, length: i32, payload: &[u8]) -> Result<()> {
    writer.write_all(&[6, 0, 0, 0])?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

fn inflate_clipboard(compressed: &[u8]) -> Result<Vec<u8>> {
    let mut dec = Decompress::new(true);
    let mut out = vec![0u8; MAX_TEXT + 16];
    let status = dec
        .decompress(compressed, &mut out, FlushDecompress::Finish)
        .map_err(|_| Error::with_detail(ErrorKind::Protocol, "Invalid clipboard zlib"))?;
    if status != Status::StreamEnd && status != Status::Ok {
        return Err(Error::with_detail(
            ErrorKind::Protocol,
            "Truncated clipboard zlib",
        ));
    }
    let len = dec.total_out() as usize;
    out.truncate(len);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_suppression_blocks_echo() {
        let mut sync = ClipboardSync::default();
        sync.set_enabled(true);
        assert_eq!(sync.accept_remote("你好\r\n世界").as_deref(), Some("你好\n世界"));
        assert_eq!(sync.prepare_send("你好\n世界"), None);
        assert_eq!(sync.prepare_send("新文本").as_deref(), Some("新文本"));
        assert_eq!(sync.accept_remote("新文本"), None);
    }

    #[test]
    fn unicode_extended_clipboard_round_trip() {
        let mut buf = Vec::new();
        write_text(&mut buf, "CarumCarvi · 中文测试", true).unwrap();
        let len = i32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let mut cur = std::io::Cursor::new(&buf[8..]);
        match read_packet(&mut cur, len, true).unwrap() {
            ClipboardPacket::Text(t) => assert_eq!(&*t, "CarumCarvi · 中文测试"),
            _ => panic!("expected text packet"),
        }
    }
}
