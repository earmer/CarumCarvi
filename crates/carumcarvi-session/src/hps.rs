//! Apple High Performance Screen Sharing (RFB 3.889 / type 33) boundary.
//!
//! Negotiates the greeting and verifies type 33 + UDP availability without
//! inferring support from the greeting alone and without falling back silently
//! to Standard VNC. Complete-picture HEVC 4:4:4 decoding is wired through
//! `carumcarvi_hevc::Decoder`.

use std::{
    io::{Read, Write},
    net::{SocketAddr, UdpSocket},
    sync::atomic::AtomicBool,
};

use crate::{
    endpoint::Endpoint,
    error::{Error, ErrorKind, Result},
    framebuffer::Framebuffer,
    geometry::Extent,
    rfb,
};

pub const APPLE_RFB_MINOR: u16 = 889;
pub const APPLE_AUTH_TYPE_33: u8 = 33;

/// Complete-picture HEVC decoder boundary backed by vendored `libde265`.
pub struct HevcDecoder {
    inner: carumcarvi_hevc::Decoder,
}

impl HevcDecoder {
    pub fn new() -> Result<Self> {
        let inner = carumcarvi_hevc::Decoder::new()
            .map_err(|e| Error::with_detail(ErrorKind::HpsUnavailable, e.to_string()))?;
        Ok(Self { inner })
    }

    /// Feeds one complete Annex B access unit and returns decoded RGBA8 frames.
    pub fn push(&mut self, annex_b: &[u8], pts: i64) -> Result<Vec<Framebuffer>> {
        let frames = self
            .inner
            .push(annex_b, pts)
            .map_err(|e| Error::with_detail(ErrorKind::HpsUnavailable, e.to_string()))?;
        let mut out = Vec::with_capacity(frames.len());
        for frame in frames {
            let size = Extent::new(frame.width, frame.height)?;
            if frame.rgba.len() != size.bytes() {
                return Err(Error::with_detail(
                    ErrorKind::HpsUnavailable,
                    "Invalid decoded frame size",
                ));
            }
            out.push(Framebuffer {
                size,
                rgba: frame.rgba,
            });
        }
        Ok(out)
    }
}

/// Probes whether the remote endpoint supports Apple High Performance (RFB 3.889 + type 33)
/// and verifies local UDP media sockets (`port` and `port + 1`).
///
/// Full SRTP/AVConference media streaming is tracked for the next milestone; in 0.1
/// this returns `ErrorKind::HpsUnavailable` cleanly so the caller can offer **Use Standard**.
pub fn probe_hps(endpoint: &Endpoint, cancelled: &AtomicBool) -> Result<()> {
    let mut stream = rfb::connect_tcp(endpoint, cancelled)?;
    let mut version = [0u8; 12];
    stream.read_exact(&mut version)?;
    if &version[..4] != b"RFB " || version[7] != b'.' || version[11] != b'\n' {
        return Err(Error::new(ErrorKind::HpsUnavailable));
    }
    let minor = std::str::from_utf8(&version[8..11])
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if minor < APPLE_RFB_MINOR {
        return Err(Error::with_detail(
            ErrorKind::HpsUnavailable,
            "Server did not advertise Apple RFB 3.889",
        ));
    }

    stream.write_all(b"RFB 003.889\n")?;
    stream.flush()?;

    let mut count = [0u8; 1];
    stream.read_exact(&mut count)?;
    if count[0] == 0 {
        return Err(Error::new(ErrorKind::HpsUnavailable));
    }
    let mut types = vec![0u8; usize::from(count[0])];
    stream.read_exact(&mut types)?;
    if !types.contains(&APPLE_AUTH_TYPE_33) {
        return Err(Error::with_detail(
            ErrorKind::HpsUnavailable,
            "Server did not offer Apple type 33 authentication",
        ));
    }

    let local = stream.local_addr()?;
    let peer = stream.peer_addr()?;
    let video_port = peer
        .port()
        .checked_add(1)
        .ok_or_else(|| Error::new(ErrorKind::HpsUnavailable))?;
    let _ctrl = UdpSocket::bind(SocketAddr::new(local.ip(), peer.port()))
        .map_err(|_| Error::with_detail(ErrorKind::HpsUnavailable, "UDP control port unavailable"))?;
    let _video = UdpSocket::bind(SocketAddr::new(local.ip(), video_port))
        .map_err(|_| Error::with_detail(ErrorKind::HpsUnavailable, "UDP video port unavailable"))?;

    // Verify the software HEVC decoder initializes cleanly.
    let _decoder = HevcDecoder::new()?;

    Err(Error::with_detail(
        ErrorKind::HpsUnavailable,
        "HPS SRTP media streaming is not yet enabled in v0.1; use Standard",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_decoder_initializes_on_target() {
        let decoder = HevcDecoder::new();
        assert!(decoder.is_ok(), "libde265 failed to initialize: {:?}", decoder.err());
    }
}
