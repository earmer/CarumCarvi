use std::{
    collections::HashSet,
    io::{Cursor, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use flate2::{Decompress, FlushDecompress, Status};

use crate::{
    auth::{self, AuthMode, Credentials},
    clipboard::{self, ClipboardPacket},
    endpoint::Endpoint,
    error::{Error, ErrorKind, Result},
    framebuffer::Framebuffer,
    geometry::{Extent, Rect},
    input::InputCommand,
};

mod compression;

/// Standard 32-bpp little-endian true-color pixel format (BGRX on wire).
pub const PIXEL_FORMAT: [u8; 16] = [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0];
const MAX_COMPRESSED: usize = 64 * 1024 * 1024;

/// Preferred encodings for Standard VNC: CopyRect, ZRLE (preferred), Tight,
/// Hextile, Zlib, RRE, CoRRE, Raw, plus clipboard/resize/cursor pseudo-encodings.
pub const STANDARD_ENCODINGS: [i32; 14] = [
    1,                   // CopyRect
    16,                  // ZRLE (preferred)
    7,                   // Tight
    5,                   // Hextile
    6,                   // Zlib
    2,                   // RRE
    4,                   // CoRRE
    0,                   // Raw fallback
    clipboard::ENCODING, // Extended Clipboard
    -223,                // DesktopSize
    -308,                // ExtendedDesktopSize
    -239,                // RichCursor
    -240,                // XCursor
    -224,                // LastRect
];

fn proto(msg: impl Into<String>) -> Error {
    Error::with_detail(ErrorKind::Protocol, msg)
}

#[derive(Clone, Debug)]
pub struct ServerInfo {
    pub size: Extent,
    pub name: String,
    pub minor_version: u16,
    pub auth_mode: AuthMode,
    pub encrypted: bool,
}

/// Result of reading the RFB greeting and server security list.
pub struct NegotiatedServer {
    pub minor_version: u16,
    pub offered: Vec<AuthMode>,
    pub raw_types: Vec<u8>,
}

pub fn connect_tcp(endpoint: &Endpoint, cancelled: &AtomicBool) -> Result<TcpStream> {
    let addrs: Vec<_> = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .map_err(|_| Error::new(ErrorKind::Unreachable))?
        .take(8)
        .collect();
    if addrs.is_empty() {
        return Err(Error::new(ErrorKind::Unreachable));
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_err = None;
    for addr in addrs {
        if cancelled.load(Ordering::Relaxed) {
            return Err(Error::new(ErrorKind::Cancelled));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::new(ErrorKind::TimedOut));
        }
        match TcpStream::connect_timeout(&addr, remaining.min(Duration::from_secs(5))) {
            Ok(stream) => {
                stream.set_nodelay(true)?;
                stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                stream.set_write_timeout(Some(Duration::from_secs(3)))?;
                return Ok(stream);
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err
        .map(Error::from)
        .unwrap_or_else(|| Error::new(ErrorKind::TimedOut)))
}

/// Exchanges RFB version (3.3 / 3.7 / 3.8, handling Apple's 3.889 greeting)
/// and reads the offered security types.
pub fn negotiate(stream: &mut (impl Read + Write)) -> Result<NegotiatedServer> {
    let mut version = [0u8; 12];
    stream.read_exact(&mut version)?;
    if &version[..4] != b"RFB " || version[7] != b'.' || version[11] != b'\n' {
        return Err(proto("Endpoint is not an RFB server"));
    }
    let major = std::str::from_utf8(&version[4..7])
        .ok()
        .and_then(|s| s.parse::<u16>().ok());
    let minor = std::str::from_utf8(&version[8..11])
        .ok()
        .and_then(|s| s.parse::<u16>().ok());
    if major != Some(3) || minor.is_none_or(|m| m < 3) {
        return Err(proto("Unsupported RFB version"));
    }
    let raw_minor = minor.unwrap();
    let negotiated = if raw_minor >= 8 {
        8
    } else if raw_minor >= 7 {
        7
    } else {
        3
    };
    stream.write_all(match negotiated {
        8 => b"RFB 003.008\n",
        7 => b"RFB 003.007\n",
        _ => b"RFB 003.003\n",
    })?;
    stream.flush()?;

    let raw_types = if negotiated == 3 {
        let sec = u32_be(stream)?;
        if sec == 0 {
            let len = u32_be(stream)? as usize;
            let _ = bounded_bytes(stream, len, 4096)?;
            return Err(Error::new(ErrorKind::ConnectionRefused));
        }
        vec![sec as u8]
    } else {
        let count = usize::from(byte(stream)?);
        if count == 0 {
            let len = u32_be(stream)? as usize;
            let _ = bounded_bytes(stream, len, 4096)?;
            return Err(Error::new(ErrorKind::ConnectionRefused));
        }
        bounded_bytes(stream, count, 255)?
    };

    let mut offered = Vec::new();
    if raw_types.contains(&30) {
        offered.push(AuthMode::MacLogin);
    }
    if raw_types.contains(&2) {
        offered.push(AuthMode::VncPassword);
    }
    if raw_types.contains(&1) {
        offered.push(AuthMode::None);
    }
    if offered.is_empty() {
        return Err(Error::new(ErrorKind::UnsupportedAuth));
    }

    Ok(NegotiatedServer {
        minor_version: negotiated,
        offered,
        raw_types,
    })
}

/// Completes authentication, SecurityResult, ClientInit, ServerInit, and initial
/// SetPixelFormat / SetEncodings / FramebufferUpdateRequest.
pub fn authenticate_and_init(
    stream: &mut (impl Read + Write),
    negotiated: &NegotiatedServer,
    mode: AuthMode,
    credentials: &Credentials,
) -> Result<ServerInfo> {
    let type_code = match mode {
        AuthMode::None => 1,
        AuthMode::VncPassword => 2,
        AuthMode::MacLogin => 30,
    };
    if !negotiated.offered.contains(&mode) {
        return Err(Error::new(ErrorKind::UnsupportedAuth));
    }
    if negotiated.minor_version >= 7 {
        stream.write_all(&[type_code])?;
        stream.flush()?;
    }

    match mode {
        AuthMode::None => {}
        AuthMode::VncPassword => auth::vnc_password(stream, credentials)?,
        AuthMode::MacLogin => auth::mac_login(stream, credentials)?,
    }

    // SecurityResult is always sent for VNC auth and Mac login, and for RFB 3.8 None.
    let expects_result = mode != AuthMode::None || negotiated.minor_version >= 8;
    if expects_result {
        let result = u32_be(stream)?;
        if result != 0 {
            if negotiated.minor_version >= 8 {
                let len = u32_be(stream)? as usize;
                let _ = bounded_bytes(stream, len, 4096)?;
            }
            return Err(Error::new(ErrorKind::LoginFailed));
        }
    }

    // ClientInit: shared = 1
    stream.write_all(&[1])?;
    stream.flush()?;

    let width = u32::from(u16_be(stream)?);
    let height = u32::from(u16_be(stream)?);
    let size = Extent::new(width, height)?;
    skip(stream, 16)?; // server pixel format
    let name_len = u32_be(stream)? as usize;
    let name = desktop_name(&bounded_bytes(stream, name_len, 4096)?, false)?;

    // SetPixelFormat
    stream.write_all(&[0, 0, 0, 0])?;
    stream.write_all(&PIXEL_FORMAT)?;

    // SetEncodings
    stream.write_all(&[2, 0])?;
    stream.write_all(&(STANDARD_ENCODINGS.len() as u16).to_be_bytes())?;
    for enc in STANDARD_ENCODINGS {
        stream.write_all(&enc.to_be_bytes())?;
    }
    stream.flush()?;

    // Initial full framebuffer request
    InputCommand::Refresh {
        size,
        incremental: false,
    }
    .write(stream)?;

    Ok(ServerInfo {
        size,
        name,
        minor_version: negotiated.minor_version,
        auth_mode: mode,
        encrypted: false,
    })
}

pub fn desktop_name(bytes: &[u8], apple_extended: bool) -> Result<String> {
    let text = if apple_extended && bytes.starts_with(&[0; 4]) {
        bytes
            .get(22..)
            .ok_or_else(|| proto("Truncated Apple desktop-name metadata"))?
    } else {
        bytes
    };
    let text = std::str::from_utf8(text)
        .map_err(|_| proto("Server sent invalid UTF-8 desktop name"))?;
    Ok(text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

pub enum ServerMessage {
    Update {
        changed: bool,
        resized: bool,
        cursor: Option<Option<CursorImage>>,
    },
    Clipboard(ClipboardPacket),
    Other,
}

pub type EncodingTrace = Arc<dyn Fn(i32) + Send + Sync>;

pub struct Decoder {
    pub frame: Framebuffer,
    zrle: Decompress,
    compression: compression::CompressionDecoder,
    pub last_encoding: Option<i32>,
    trace: Option<EncodingTrace>,
}

/// State-preserving cancelable reader for Standard RFB framing.
///
/// Once the first byte of an RFB message has been consumed (`in_message == true`),
/// socket timeouts (`TimedOut` / `WouldBlock`) are retried transparently until the
/// full message completes, `cancelled` is raised, or `stall_timeout` expires.
/// It is therefore impossible for a mid-message timeout to leave the parser misaligned.
pub struct CancelableReader<'a, R: Read> {
    inner: &'a mut R,
    cancelled: &'a AtomicBool,
    pub in_message: bool,
    stall_timeout: Duration,
    idle_deadline: Option<Instant>,
}

impl<'a, R: Read> CancelableReader<'a, R> {
    pub fn new(inner: &'a mut R, cancelled: &'a AtomicBool, stall_timeout: Duration) -> Self {
        Self {
            inner,
            cancelled,
            in_message: false,
            stall_timeout,
            idle_deadline: None,
        }
    }

    /// Reads the message type byte with timeout returning `ErrorKind::TimedOut` cleanly
    /// when the connection is simply idle (NOT mid-message).
    pub fn begin_message(&mut self) -> Result<u8> {
        self.in_message = false;
        self.idle_deadline = None;
        let mut b = [0u8; 1];
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(Error::new(ErrorKind::Cancelled));
            }
            match self.inner.read(&mut b) {
                Ok(0) => return Err(Error::new(ErrorKind::ConnectionLost)),
                Ok(_) => {
                    self.in_message = true;
                    self.idle_deadline = Some(Instant::now() + self.stall_timeout);
                    return Ok(b[0]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err(Error::new(ErrorKind::TimedOut));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::from(e)),
            }
        }
    }

    pub fn end_message(&mut self) {
        self.in_message = false;
        self.idle_deadline = None;
    }
}

impl<R: Read> Read for CancelableReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cancelled",
                ));
            }
            match self.inner.read(buf) {
                Ok(0) => return Ok(0),
                Ok(n) => {
                    if self.in_message {
                        self.idle_deadline = Some(Instant::now() + self.stall_timeout);
                    }
                    return Ok(n);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    if !self.in_message {
                        return Err(e);
                    }
                    if self
                        .idle_deadline
                        .is_some_and(|d| Instant::now() >= d)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "stalled mid-message",
                        ));
                    }
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Decoder {
    pub fn new(size: Extent) -> Self {
        Self {
            frame: Framebuffer::new(size),
            zrle: Decompress::new(true),
            compression: compression::CompressionDecoder::new(),
            last_encoding: None,
            trace: None,
        }
    }

    pub fn with_trace(mut self, trace: Option<EncodingTrace>) -> Self {
        self.trace = trace;
        self
    }

    /// Reads one complete RFB message using a `CancelableReader` so timeouts
    /// between messages are reported as `ErrorKind::TimedOut` (idle), while
    /// timeouts *mid-message* retry until the message completes or stalls out.
    pub fn read_message_cancelable(
        &mut self,
        reader: &mut CancelableReader<'_, impl Read>,
        clipboard_shared: bool,
    ) -> Result<ServerMessage> {
        let msg_type = reader.begin_message()?;
        let res = self.read_message_body(msg_type, reader, clipboard_shared);
        reader.end_message();
        res
    }

    pub fn read_message(&mut self, reader: &mut impl Read, clipboard_shared: bool) -> Result<ServerMessage> {
        let msg_type = byte(reader)?;
        self.read_message_body(msg_type, reader, clipboard_shared)
    }

    fn read_message_body(
        &mut self,
        msg_type: u8,
        reader: &mut impl Read,
        clipboard_shared: bool,
    ) -> Result<ServerMessage> {
        match msg_type {
            0 => self.update(reader),
            1 => {
                skip(reader, 1)?;
                u16_be(reader)?;
                let colors = usize::from(u16_be(reader)?);
                skip(reader, colors * 6)?;
                Ok(ServerMessage::Other)
            }
            2 => Ok(ServerMessage::Other),
            3 => {
                skip(reader, 3)?;
                let length = u32_be(reader)? as i32;
                Ok(ServerMessage::Clipboard(clipboard::read_packet(
                    reader,
                    length,
                    clipboard_shared,
                )?))
            }
            _ => Err(proto("Unsupported server message")),
        }
    }

    fn update(&mut self, reader: &mut impl Read) -> Result<ServerMessage> {
        skip(reader, 1)?;
        let count = usize::from(u16_be(reader)?);
        let mut changed = false;
        let mut resized = false;
        let mut cursor_update: Option<Option<CursorImage>> = None;
        for index in 0..count {
            if index >= 4096 {
                return Err(proto("Too many rectangles in one update"));
            }
            let rect = Rect {
                x: u32::from(u16_be(reader)?),
                y: u32::from(u16_be(reader)?),
                width: u32::from(u16_be(reader)?),
                height: u32::from(u16_be(reader)?),
            };
            let encoding = u32_be(reader)? as i32;
            if matches!(encoding, 0 | 1 | 2 | 4 | 5 | 6 | 7 | 16) {
                self.last_encoding = Some(encoding);
                if let Some(cb) = &self.trace {
                    cb(encoding);
                }
            }
            match encoding {
                -224 => break,
                -223 => {
                    let size = Extent::new(rect.width, rect.height)?;
                    if self.frame.size != size {
                        self.frame.resize(size);
                        resized = true;
                        changed = true;
                    }
                }
                -308 => {
                    let screens = usize::from(byte(reader)?);
                    skip(reader, 3)?;
                    let size = Extent::new(rect.width, rect.height)?;
                    let mut ids = HashSet::new();
                    for _ in 0..screens {
                        let id = u32_be(reader)?;
                        let screen = Rect {
                            x: u32::from(u16_be(reader)?),
                            y: u32::from(u16_be(reader)?),
                            width: u32::from(u16_be(reader)?),
                            height: u32::from(u16_be(reader)?),
                        };
                        u32_be(reader)?;
                        screen.validate(size)?;
                        if !ids.insert(id) {
                            return Err(proto("Duplicate remote display identifier"));
                        }
                    }
                    if self.frame.size != size {
                        self.frame.resize(size);
                        resized = true;
                        changed = true;
                    }
                }
                -239 | -240 => {
                    if rect.width > 512 || rect.height > 512 {
                        return Err(proto("Remote cursor exceeds size limit"));
                    }
                    let w = rect.width as usize;
                    let h = rect.height as usize;
                    let mask_row = rect.width.div_ceil(8) as usize;
                    let mask_len = mask_row * h;
                    if w == 0 || h == 0 {
                        cursor_update = Some(None);
                    } else if encoding == -239 {
                        // RichCursor: w * h * 4 BGRX pixels + 1-bit transparency mask
                        let pix = bounded_bytes(reader, w * h * 4, 512 * 512 * 4)?;
                        let mask = bounded_bytes(reader, mask_len, 512 * 64)?;
                        let mut rgba = Vec::with_capacity(w * h * 4);
                        for y in 0..h {
                            for x in 0..w {
                                let i = (y * w + x) * 4;
                                let m = (mask[y * mask_row + x / 8] >> (7 - (x % 8))) & 1;
                                rgba.extend_from_slice(&[
                                    pix[i + 2],
                                    pix[i + 1],
                                    pix[i],
                                    if m != 0 { 255 } else { 0 },
                                ]);
                            }
                        }
                        cursor_update = Some(Some(CursorImage {
                            width: rect.width as u16,
                            height: rect.height as u16,
                            hotspot_x: (rect.x as u16).min(rect.width.saturating_sub(1) as u16),
                            hotspot_y: (rect.y as u16).min(rect.height.saturating_sub(1) as u16),
                            rgba,
                        }));
                    } else {
                        // XCursor: 6 bytes fg/bg RGB + bitmap + mask
                        let colors = bounded_bytes(reader, 6, 6)?;
                        let bitmap = bounded_bytes(reader, mask_len, 512 * 64)?;
                        let mask = bounded_bytes(reader, mask_len, 512 * 64)?;
                        let fg = [colors[0], colors[1], colors[2], 255];
                        let bg = [colors[3], colors[4], colors[5], 255];
                        let mut rgba = Vec::with_capacity(w * h * 4);
                        for y in 0..h {
                            for x in 0..w {
                                let byte_idx = y * mask_row + x / 8;
                                let shift = 7 - (x % 8);
                                let m = (mask[byte_idx] >> shift) & 1;
                                if m == 0 {
                                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                                } else {
                                    let b = (bitmap[byte_idx] >> shift) & 1;
                                    rgba.extend_from_slice(if b != 0 { &fg } else { &bg });
                                }
                            }
                        }
                        cursor_update = Some(Some(CursorImage {
                            width: rect.width as u16,
                            height: rect.height as u16,
                            hotspot_x: (rect.x as u16).min(rect.width.saturating_sub(1) as u16),
                            hotspot_y: (rect.y as u16).min(rect.height.saturating_sub(1) as u16),
                            rgba,
                        }));
                    }
                }
                0 => {
                    rect.validate(self.frame.size)?;
                    let bytes = bounded_bytes(
                        reader,
                        rect.width as usize * rect.height as usize * 4,
                        self.frame.size.bytes(),
                    )?;
                    self.frame.raw_bgra(rect, &bytes)?;
                    changed = true;
                }
                1 => {
                    let x = u32::from(u16_be(reader)?);
                    let y = u32::from(u16_be(reader)?);
                    self.frame.copy(rect, x, y)?;
                    changed = true;
                }
                5 => {
                    rect.validate(self.frame.size)?;
                    self.hextile(reader, rect)?;
                    changed = true;
                }
                16 => {
                    rect.validate(self.frame.size)?;
                    self.zrle(reader, rect)?;
                    changed = true;
                }
                2 | 4 | 6 | 7 => {
                    self.compression
                        .decode(reader, rect, &mut self.frame, encoding)?;
                    changed = true;
                }
                _ => return Err(proto(format!("Unrequested encoding {encoding}"))),
            }
        }
        Ok(ServerMessage::Update {
            changed,
            resized,
            cursor: cursor_update,
        })
    }

    fn hextile(&mut self, reader: &mut impl Read, rect: Rect) -> Result<()> {
        let mut background = None;
        let mut foreground = None;
        for y in (0..rect.height).step_by(16) {
            for x in (0..rect.width).step_by(16) {
                let tile = Rect {
                    x: rect.x + x,
                    y: rect.y + y,
                    width: 16.min(rect.width - x),
                    height: 16.min(rect.height - y),
                };
                let flags = byte(reader)?;
                if flags & 0xe0 != 0 {
                    return Err(proto("Invalid Hextile flags"));
                }
                if flags & 1 != 0 {
                    let data = bounded_bytes(
                        reader,
                        tile.width as usize * tile.height as usize * 4,
                        1024,
                    )?;
                    self.frame.raw_bgra(tile, &data)?;
                    continue;
                }
                if flags & 2 != 0 {
                    background = Some(pixel(reader, 4)?);
                }
                if flags & 4 != 0 {
                    foreground = Some(pixel(reader, 4)?);
                }
                self.frame.fill(
                    tile,
                    background.ok_or_else(|| proto("Hextile background missing"))?,
                )?;
                if flags & 8 != 0 {
                    let count = byte(reader)?;
                    for _ in 0..count {
                        let color = if flags & 16 != 0 {
                            pixel(reader, 4)?
                        } else {
                            foreground.ok_or_else(|| proto("Hextile foreground missing"))?
                        };
                        let position = byte(reader)?;
                        let dimensions = byte(reader)?;
                        let sub = Rect {
                            x: u32::from(position >> 4),
                            y: u32::from(position & 15),
                            width: u32::from(dimensions >> 4) + 1,
                            height: u32::from(dimensions & 15) + 1,
                        };
                        sub.validate(Extent::new(tile.width, tile.height)?)?;
                        self.frame.fill(
                            Rect {
                                x: tile.x + sub.x,
                                y: tile.y + sub.y,
                                ..sub
                            },
                            color,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn zrle(&mut self, reader: &mut impl Read, rect: Rect) -> Result<()> {
        let compressed_len = u32_be(reader)? as usize;
        let compressed = bounded_bytes(reader, compressed_len, MAX_COMPRESSED)?;
        let tile_count = rect.width.div_ceil(64) as usize * rect.height.div_ceil(64) as usize;
        let limit = rect.width as usize * rect.height as usize * 5 + tile_count * 384;
        let mut decoded = vec![0; limit + 1];
        let before_in = self.zrle.total_in();
        let before_out = self.zrle.total_out();
        let status = self
            .zrle
            .decompress(&compressed, &mut decoded, FlushDecompress::Sync)
            .map_err(|e| proto(format!("Invalid ZRLE stream: {e}")))?;
        let consumed = (self.zrle.total_in() - before_in) as usize;
        let produced = (self.zrle.total_out() - before_out) as usize;
        if consumed != compressed.len() || produced > limit {
            return Err(proto("ZRLE output exceeds rectangle limit"));
        }
        decoded.truncate(produced);
        if status == Status::StreamEnd {
            self.zrle.reset(true);
        }
        let mut input = Cursor::new(decoded);
        for y in (0..rect.height).step_by(64) {
            for x in (0..rect.width).step_by(64) {
                let tile = Rect {
                    x: rect.x + x,
                    y: rect.y + y,
                    width: 64.min(rect.width - x),
                    height: 64.min(rect.height - y),
                };
                let mode = byte(&mut input)?;
                let count = tile.width as usize * tile.height as usize;
                let mut pixels = Vec::<[u8; 4]>::with_capacity(count);
                match mode {
                    0 => {
                        for _ in 0..count {
                            pixels.push(pixel(&mut input, 3)?);
                        }
                    }
                    1 => pixels.resize(count, pixel(&mut input, 3)?),
                    2..=16 => {
                        let pal = palette(&mut input, usize::from(mode))?;
                        let bits = if mode == 2 {
                            1
                        } else if mode <= 4 {
                            2
                        } else {
                            4
                        };
                        for _ in 0..tile.height {
                            let row = bounded_bytes(
                                &mut input,
                                (tile.width as usize * bits).div_ceil(8),
                                32,
                            )?;
                            for col in 0..tile.width as usize {
                                let idx = (row[col * bits / 8] >> (8 - bits - col * bits % 8))
                                    & ((1 << bits) - 1);
                                pixels.push(
                                    *pal.get(usize::from(idx))
                                        .ok_or_else(|| proto("Invalid ZRLE palette index"))?,
                                );
                            }
                        }
                    }
                    128 => {
                        while pixels.len() < count {
                            let color = pixel(&mut input, 3)?;
                            let len = run_length(&mut input, count - pixels.len())?;
                            pixels.resize(pixels.len() + len, color);
                        }
                    }
                    129..=255 => {
                        let pal = palette(&mut input, usize::from(mode & 127))?;
                        while pixels.len() < count {
                            let idx = byte(&mut input)?;
                            let color = *pal
                                .get(usize::from(idx & 127))
                                .ok_or_else(|| proto("Invalid ZRLE palette index"))?;
                            let len = if idx & 128 != 0 {
                                run_length(&mut input, count - pixels.len())?
                            } else {
                                1
                            };
                            pixels.resize(pixels.len() + len, color);
                        }
                    }
                    _ => return Err(proto("Unsupported ZRLE tile mode")),
                }
                let bytes: Vec<u8> = pixels.into_iter().flatten().collect();
                self.frame.write_rgba(tile, &bytes)?;
            }
        }
        if input.position() as usize != input.get_ref().len() {
            return Err(proto("Trailing data in ZRLE rectangle"));
        }
        Ok(())
    }
}

pub(crate) fn byte(reader: &mut impl Read) -> Result<u8> {
    let mut b = [0u8; 1];
    reader.read_exact(&mut b)?;
    Ok(b[0])
}

pub(crate) fn u16_be(reader: &mut impl Read) -> Result<u16> {
    let mut b = [0u8; 2];
    reader.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

pub(crate) fn u32_be(reader: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    reader.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

pub(crate) fn skip(reader: &mut impl Read, mut len: usize) -> Result<()> {
    let mut buf = [0u8; 4096];
    while len > 0 {
        let n = len.min(buf.len());
        reader.read_exact(&mut buf[..n])?;
        len -= n;
    }
    Ok(())
}

pub(crate) fn bounded_bytes(reader: &mut impl Read, len: usize, max: usize) -> Result<Vec<u8>> {
    if len > max {
        return Err(proto("Server message exceeds size limit"));
    }
    let mut out = vec![0u8; len];
    reader.read_exact(&mut out)?;
    Ok(out)
}

pub(crate) fn pixel(reader: &mut impl Read, size: usize) -> Result<[u8; 4]> {
    let mut b = [0u8; 4];
    reader.read_exact(&mut b[..size])?;
    Ok([b[2], b[1], b[0], 255])
}

fn palette(reader: &mut impl Read, count: usize) -> Result<Vec<[u8; 4]>> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(pixel(reader, 3)?);
    }
    Ok(out)
}

fn run_length(reader: &mut impl Read, remaining: usize) -> Result<usize> {
    let mut len = 1usize;
    loop {
        let val = byte(reader)?;
        len = len
            .checked_add(usize::from(val))
            .ok_or_else(|| proto("ZRLE run overflow"))?;
        if len > remaining {
            return Err(proto("ZRLE run exceeds tile"));
        }
        if val != 255 {
            return Ok(len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};

    fn rect_msg(encoding: i32, payload: &[u8]) -> Cursor<Vec<u8>> {
        let mut bytes = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 2, 0, 2];
        bytes.extend_from_slice(&encoding.to_be_bytes());
        bytes.extend_from_slice(payload);
        Cursor::new(bytes)
    }

    #[test]
    fn decodes_raw_and_zrle_and_traces_encoding() {
        let traced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let t = traced.clone();
        let mut dec = Decoder::new(Extent::new(2, 2).unwrap())
            .with_trace(Some(Arc::new(move |enc| t.lock().unwrap().push(enc))));

        // Raw
        let mut msg = rect_msg(0, &[1, 2, 3, 0].repeat(4));
        dec.read_message(&mut msg, false).unwrap();
        assert_eq!(&dec.frame.rgba[..4], &[3, 2, 1, 255]);

        // ZRLE solid tile
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&[1, 9, 8, 7]).unwrap();
        let compressed = enc.finish().unwrap();
        let mut payload = (compressed.len() as u32).to_be_bytes().to_vec();
        payload.extend(compressed);
        dec.read_message(&mut rect_msg(16, &payload), false).unwrap();
        assert_eq!(dec.frame.rgba, [7, 8, 9, 255].repeat(4));
        assert_eq!(*traced.lock().unwrap(), vec![0, 16]);
    }
}
