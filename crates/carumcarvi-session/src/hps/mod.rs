//! Native Apple High Performance Screen Sharing (RFB 3.889 / type 33 / SRTP HEVC).
//!
//! Adapted from MacCanvas (revision 8084ba46b7a78268cd9f325cfcb7fb11f7395b88) and
//! iShareScreen (revision 9ab40d3a3151524f954cff9d6239d891197c1705).
//! Licensed under AGPL-3.0-or-later.

pub mod abr;
mod archive;
mod bplist;
mod control;
mod crypto;
pub mod cursor;
mod offers;
mod pasteboard;
mod rtp;

use std::{
    collections::{HashMap, VecDeque},
    net::{SocketAddr, TcpStream, UdpSocket},
    time::{Duration, Instant},
};

use socket2::SockRef;
use zeroize::Zeroizing;

use crate::{
    auth::Credentials,
    error::{Error, ErrorKind, Result},
    framebuffer::Framebuffer,
    geometry::Extent,
    input::InputCommand,
    rfb::ServerInfo,
};

use abr::{AbrAction, AdaptiveBitrate, BitratePreset, BitrateSnapshot};
use control::{Channel, Notice};
use crypto::{Packet, Srtcp, Srtp, SrtpSender};
use offers::Offers;
use rtp::{Assembler, RtcpTracker};

/// How long decoded pictures may disagree with the Mac's canvas while a resolution
/// change settles before the decoder, then the session, is treated as faulty.
const CANVAS_MISMATCH_GRACE: Duration = Duration::from_secs(3);

fn failed(message: impl std::fmt::Display) -> Error {
    Error::with_detail(
        ErrorKind::HpsUnavailable,
        format!("HEVC screen sharing: {message}"),
    )
}

fn bind_udp(address: SocketAddr) -> Result<UdpSocket> {
    let socket = UdpSocket::bind(address).map_err(|error| {
        failed(format!(
            "cannot bind UDP port {}: {error}",
            address.port()
        ))
    })?;
    SockRef::from(&socket).set_recv_buffer_size(4 * 1024 * 1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn send_udp(socket: &UdpSocket, peer: SocketAddr, packet: &[u8]) -> Result<()> {
    let count = socket.send_to(packet, peer)?;
    if count != packet.len() {
        return Err(failed("UDP feedback was only partially sent"));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum VideoAction {
    Wait,
    Recover,
    Reconnect,
}

#[derive(Default)]
struct VideoWatchdog {
    waiting_since: Option<Instant>,
    last_packet: Option<Instant>,
}

impl VideoWatchdog {
    fn packet(&mut self, now: Instant) {
        if self
            .last_packet
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
            && self.waiting_since.is_some()
        {
            self.waiting_since = Some(now);
        }
        self.last_packet = Some(now);
    }

    fn expect_picture(&mut self, now: Instant) {
        self.waiting_since.get_or_insert(now);
    }

    fn decoded(&mut self) {
        self.waiting_since = None;
    }

    fn action(&self, now: Instant) -> VideoAction {
        if self
            .last_packet
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
        {
            return VideoAction::Wait;
        }
        match self
            .waiting_since
            .map(|since| now.saturating_duration_since(since))
        {
            Some(wait) if wait > Duration::from_secs(30) => VideoAction::Reconnect,
            Some(wait) if wait > Duration::from_secs(10) => VideoAction::Recover,
            _ => VideoAction::Wait,
        }
    }
}

/// Live Apple High Performance Screen Sharing client.
pub struct Client {
    pub info: ServerInfo,
    channel: Channel,
    control_socket: UdpSocket,
    video_socket: UdpSocket,
    control_peer: SocketAddr,
    video_peer: SocketAddr,
    offers: Offers,
    configuration: Zeroizing<Vec<u8>>,
    receiver: Srtp,
    feedback: Srtcp,
    heartbeat: SrtpSender,
    decoder: carumcarvi_hevc::Decoder,
    assembler: Assembler,
    rtcp: RtcpTracker,
    scaled: Extent,
    backing: Extent,
    encoded: Extent,
    mismatch_since: Option<Instant>,
    early: VecDeque<Vec<u8>>,
    candidates: Vec<Packet>,
    candidate_bytes: usize,
    counts: HashMap<u32, usize>,
    selection_at: Instant,
    selected: Option<u32>,
    highest: u64,
    need_keyframe: bool,
    last_feedback: Instant,
    last_fir: Instant,
    last_nack: Instant,
    last_frame: Instant,
    watchdog: VideoWatchdog,
    started: Instant,
    last_recovery: Instant,
    decoded: u64,
    alternate_bank: bool,
    video_started: Instant,
    latest_frame: Option<Framebuffer>,
    abr: AdaptiveBitrate,
}

impl Client {
    /// Authenticates with Apple RFB 3.889 + RSA-1 (type 33), establishes encrypted
    /// control (`enc1103`), negotiates a single-picture 60 fps HEVC stream with
    /// audio disabled and adaptive bitrate (`BitratePreset`), and binds SRTP/SRTCP UDP sockets.
    pub fn open(
        mut stream: TcpStream,
        credentials: &Credentials,
        preset: BitratePreset,
    ) -> Result<Self> {
        let peer = stream.peer_addr()?;
        let local = stream.local_addr()?;
        let video_port = peer
            .port()
            .checked_add(1)
            .ok_or_else(|| failed("HEVC requires a control port below 65535"))?;
        let control_peer = peer;
        let video_peer = SocketAddr::new(peer.ip(), video_port);
        let control_socket = bind_udp(SocketAddr::new(local.ip(), peer.port()))?;
        let video_socket = bind_udp(SocketAddr::new(local.ip(), video_port))?;

        let key = control::authenticate(&mut stream, credentials)?;
        let (mut channel, info) = Channel::bootstrap(stream, &key)?;
        drop(key);

        let initial_bps = preset.bps();
        let offers = Offers::new(false, initial_bps)?;
        let configuration = offers.configuration(true)?;

        let mut early = VecDeque::new();
        let mut early_bytes = 0usize;
        let mut buffer = [0u8; 65_536];
        let mut last_punch = Instant::now() - Duration::from_secs(1);
        let (canvas, layout) = control::wait_canvas(&mut channel, &configuration, || {
            if last_punch.elapsed() >= Duration::from_millis(100) {
                send_udp(&control_socket, control_peer, &[0])?;
                send_udp(&video_socket, video_peer, &[0])?;
                last_punch = Instant::now();
            }
            for _ in 0..256 {
                match video_socket.recv_from(&mut buffer) {
                    Ok((length, sender)) if sender == video_peer => {
                        if early_bytes + length > 4 * 1024 * 1024 {
                            return Err(failed("startup media burst exceeded its buffer limit"));
                        }
                        early.push_back(buffer[..length].to_vec());
                        early_bytes += length;
                    }
                    Ok(_) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(())
        })?;

        if u64::from(canvas.width) * u64::from(canvas.height) > 16_777_216 {
            return Err(failed("negotiated HEVC canvas exceeds the pixel limit"));
        }
        let (scaled, backing) = layout.unwrap_or((info.size, canvas));
        channel.send(&control::refresh(backing))?;

        let receiver = Srtp::new(&offers.video_receive);
        let feedback = Srtcp::new(&offers.video_send);
        let heartbeat = SrtpSender::new(&offers.audio_send, offers.audio_ssrc);
        let decoder = carumcarvi_hevc::Decoder::new().map_err(failed)?;
        let now = Instant::now();

        Ok(Self {
            info,
            channel,
            control_socket,
            video_socket,
            control_peer,
            video_peer,
            offers,
            configuration,
            receiver,
            feedback,
            heartbeat,
            decoder,
            assembler: Assembler::new(),
            rtcp: RtcpTracker::default(),
            scaled,
            backing,
            encoded: canvas,
            mismatch_since: None,
            early,
            candidates: Vec::new(),
            candidate_bytes: 0,
            counts: HashMap::new(),
            selection_at: now + Duration::from_millis(400),
            selected: None,
            highest: 0,
            need_keyframe: true,
            last_feedback: now - Duration::from_secs(1),
            last_fir: now - Duration::from_secs(1),
            last_nack: now,
            last_frame: now,
            watchdog: VideoWatchdog::default(),
            started: now,
            last_recovery: now - Duration::from_secs(1),
            decoded: 0,
            alternate_bank: false,
            video_started: now,
            latest_frame: None,
            abr: AdaptiveBitrate::new(preset, now),
        })
    }

    pub fn set_bitrate_preset(&mut self, preset: BitratePreset) -> Result<()> {
        if let Some(bps) = self.abr.set_preset(preset, Instant::now()) {
            self.renegotiate_bitrate(bps)?;
        }
        Ok(())
    }

    pub fn bitrate_snapshot(&self) -> BitrateSnapshot {
        self.abr.snapshot()
    }

    /// Sends an updated `0x1c` offer with the new `kind=0` bitrate cap.
    /// Prepares the new offer BEFORE swapping active state so a failure never
    /// discards a working stream. Preserves the existing HEVC decoder instance
    /// (requesting a clean keyframe instead of tearing down `libde265`).
    fn renegotiate_bitrate(&mut self, bps: u32) -> Result<()> {
        let new_offers = Offers::with_bank(self.alternate_bank, false, bps)?;
        let new_configuration = new_offers.configuration(true)?;
        // Send before replacing local keys; if control write fails, current stream stays intact.
        self.channel.send(&new_configuration)?;
        self.offers = new_offers;
        self.configuration = new_configuration;
        self.receiver = Srtp::new(&self.offers.video_receive);
        self.feedback = Srtcp::new(&self.offers.video_send);
        self.heartbeat = SrtpSender::new(&self.offers.audio_send, self.offers.audio_ssrc);
        self.assembler.reset();
        self.rtcp.reset();
        self.selected = None;
        self.highest = 0;
        self.candidates.clear();
        self.counts.clear();
        self.candidate_bytes = 0;
        self.selection_at = Instant::now() + Duration::from_millis(250);
        self.need_keyframe = true;
        Ok(())
    }

    pub fn shutdown(&self) {
        self.channel.shutdown();
    }

    pub fn share_clipboard(&mut self, enabled: bool) -> Result<()> {
        self.channel.share_clipboard(enabled)
    }

    pub fn send_clipboard(&mut self, text: &str) -> Result<()> {
        self.channel.send_clipboard(text)
    }

    pub fn take_clipboard(&mut self) -> Option<Zeroizing<String>> {
        self.channel.take_clipboard()
    }

    pub fn take_cursor(&mut self) -> Option<cursor::Update> {
        self.channel.take_cursor()
    }

    pub fn input(&mut self, command: InputCommand) -> Result<()> {
        match command {
            InputCommand::Refresh { .. } => self.request_keyframe(),
            other => self.channel.input(other, self.backing),
        }
    }

    pub fn scroll(&mut self, x: u16, y: u16, dx: f32, dy: f32) -> Result<()> {
        self.channel.scroll(x, y, dx, dy, self.backing)
    }

    pub fn request_keyframe(&mut self) -> Result<()> {
        let Some(ssrc) = self.selected else {
            return Ok(());
        };
        if self.last_fir.elapsed() < Duration::from_millis(300) {
            return Ok(());
        }
        let mut feedback = rtp::report(self.offers.video_ssrc, Some((ssrc, self.highest)));
        feedback.extend_from_slice(&rtp::fir(ssrc));
        let protected = self.feedback.protect(&feedback)?;
        send_udp(&self.control_socket, self.control_peer, &protected)?;
        self.last_fir = Instant::now();
        Ok(())
    }

    fn recovery(&mut self) -> Result<()> {
        self.watchdog.expect_picture(Instant::now());
        self.need_keyframe = true;
        self.latest_frame = None;
        if self.last_recovery.elapsed() < Duration::from_millis(300) {
            return Ok(());
        }
        self.last_recovery = Instant::now();
        self.decoder = carumcarvi_hevc::Decoder::new().map_err(failed)?;
        self.need_keyframe = true;
        self.request_keyframe()
    }

    fn media(&mut self, data: &[u8], now: Instant) -> Result<()> {
        let Some(packet) = self.receiver.receive(data)? else {
            return Ok(());
        };
        if let Some(first) = packet.payload.first() {
            let hevc_kind = (first >> 1) & 63;
            let avc_kind = first & 31;
            if *first == 0x92 || (hevc_kind > 49 && matches!(avc_kind, 5 | 7 | 8 | 28)) {
                if self.decoded != 0 || self.alternate_bank {
                    return Err(failed("the Mac selected H.264 instead of HEVC"));
                }
                return self.alternate_proposal(now);
            }
        }
        self.watchdog.packet(now);
        if let Some(selected) = self.selected {
            if packet.ssrc == selected {
                self.highest = self.highest.max(packet.index);
                self.rtcp
                    .record_rtp(packet.index, packet.timestamp, now, self.started);
                self.abr.record_jitter_ms(self.rtcp.jitter_ms());
                self.assembler.push(packet, now)?;
            } else if self.last_frame.elapsed() > Duration::from_secs(2) {
                self.selected = None;
                self.highest = 0;
                self.selection_at = now + Duration::from_millis(400);
                self.candidates.clear();
                self.counts.clear();
                self.candidate_bytes = 0;
                self.assembler.reset();
                self.rtcp.reset();
                self.recovery()?;
            }
        } else {
            *self.counts.entry(packet.ssrc).or_default() += packet.payload.len();
            if self.candidate_bytes + packet.payload.len() > 8 * 1024 * 1024
                || self.candidates.len() >= 16_384
            {
                return Err(failed("initial HEVC stream selection exceeded its limit"));
            }
            self.candidate_bytes += packet.payload.len();
            self.candidates.push(packet);
        }
        Ok(())
    }

    fn alternate_proposal(&mut self, now: Instant) -> Result<()> {
        self.offers = Offers::with_bank(true, false, self.abr.negotiated_cap_bps())?;
        self.configuration = self.offers.configuration(true)?;
        self.receiver = Srtp::new(&self.offers.video_receive);
        self.feedback = Srtcp::new(&self.offers.video_send);
        self.heartbeat = SrtpSender::new(&self.offers.audio_send, self.offers.audio_ssrc);
        self.decoder = carumcarvi_hevc::Decoder::new().map_err(failed)?;
        self.assembler.reset();
        self.selected = None;
        self.highest = 0;
        self.candidates.clear();
        self.counts.clear();
        self.candidate_bytes = 0;
        self.selection_at = now + Duration::from_millis(400);
        self.need_keyframe = true;
        self.watchdog = VideoWatchdog::default();
        self.alternate_bank = true;
        self.video_started = now;
        self.channel.send(&self.configuration)
    }

    fn decode_video(&mut self, unit: &rtp::Unit) -> Result<Vec<Framebuffer>> {
        self.decoder
            .push(&unit.annex_b, unit.timestamp)
            .map_err(failed)?
            .into_iter()
            .map(|frame| {
                let size = Extent::new(frame.width, frame.height)?;
                if frame.rgba.len() != size.bytes() {
                    return Err(failed("decoder returned an invalid RGBA frame"));
                }
                Ok(Framebuffer {
                    size,
                    rgba: frame.rgba,
                })
            })
            .collect()
    }

    fn canvas_mismatch(&mut self, size: Extent, now: Instant) -> Result<()> {
        let Some(since) = self.mismatch_since else {
            self.mismatch_since = Some(now);
            return self.recovery();
        };
        if now.saturating_duration_since(since) < CANVAS_MISMATCH_GRACE {
            return self.recovery();
        }
        Err(failed(format!(
            "decoded picture {}x{} does not match negotiated {}x{} canvas",
            size.width, size.height, self.encoded.width, self.encoded.height
        )))
    }

    pub fn poll(&mut self) -> Result<Option<Framebuffer>> {
        self.poll_with_input(|_| true)
    }

    /// Polls network/video and invokes `flush_input` before each HEVC frame decode
    /// so keyboard/pointer events never stall behind a burst of video packets.
    pub fn poll_with_input(
        &mut self,
        mut flush_input: impl FnMut(&mut Self) -> bool,
    ) -> Result<Option<Framebuffer>> {
        let now = Instant::now();
        for notice in self.channel.poll()? {
            match notice {
                Notice::Canvas(size) if size != self.encoded => {
                    self.encoded = size;
                    self.recovery()?;
                }
                Notice::Canvas(_) => (),
                Notice::Layout { scaled, backing } => {
                    let changed = self.backing != backing;
                    self.scaled = scaled;
                    self.backing = backing;
                    if changed {
                        self.channel.send(&self.configuration)?;
                        self.receiver.reset();
                        self.selected = None;
                        self.highest = 0;
                        self.selection_at = now + Duration::from_millis(400);
                        self.candidates.clear();
                        self.counts.clear();
                        self.candidate_bytes = 0;
                        self.assembler.reset();
                        self.recovery()?;
                    }
                    self.channel.send(&control::refresh(backing))?;
                }
                Notice::Unsupported(_) => (),
            }
        }

        while let Some(packet) = self.early.pop_front() {
            self.media(&packet, now)?;
        }

        let mut units = self.assembler.ready(now)?;
        let mut buffer = [0u8; 65_536];
        for _ in 0..1024 {
            if !units.is_empty() {
                break;
            }
            match self.video_socket.recv_from(&mut buffer) {
                Ok((length, peer)) if peer == self.video_peer => {
                    self.abr.record_packet(length);
                    if length >= 2 && (192..=223).contains(&buffer[1]) {
                        self.rtcp.record_sender_report(&buffer[..length], now);
                    } else if length >= 2 {
                        self.media(&buffer[..length], now)?;
                    }
                }
                Ok(_) => (),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(error) => return Err(error.into()),
            }
            units.extend(self.assembler.ready(Instant::now())?);
        }

        // Drain incoming UDP control packets (RTCP etc.)
        for _ in 0..128 {
            match self.control_socket.recv_from(&mut buffer) {
                Ok(_) => (),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(error) => return Err(error.into()),
            }
        }

        if self.selected.is_none() && now >= self.selection_at && !self.counts.is_empty() {
            let mut ids: Vec<_> = self.counts.keys().copied().collect();
            ids.sort_unstable();
            let mut cohorts: Vec<Vec<u32>> = Vec::new();
            for id in ids {
                if let Some(cohort) = cohorts.last_mut()
                    && cohort.len() < 4
                    && cohort
                        .last()
                        .is_some_and(|last| last.checked_add(1) == Some(id))
                {
                    cohort.push(id);
                } else {
                    cohorts.push(vec![id]);
                }
            }
            let cohort = cohorts
                .iter()
                .max_by_key(|group| group.iter().map(|id| self.counts[id]).sum::<usize>())
                .expect("nonempty streams");
            let selected = cohort[0];
            self.selected = Some(selected);
            let mut candidates: Vec<_> = self
                .candidates
                .drain(..)
                .filter(|packet| packet.ssrc == selected)
                .collect();
            candidates.sort_by_key(|packet| packet.index);
            for packet in candidates {
                self.highest = self.highest.max(packet.index);
                self.assembler.push(packet, now)?;
            }
            self.candidate_bytes = 0;
            self.request_keyframe()?;
        }

        // Send truthful RFC 3550 Receiver Reports every 500 ms so macOS Screen Sharing's
        // native encoder adaptation sees real loss, jitter, and LSR/DLSR without restarting.
        if self.last_feedback.elapsed() >= Duration::from_millis(500) {
            send_udp(&self.video_socket, self.video_peer, &[0])?;
            self.channel.send(&[3, 1, 0, 0, 0, 0, 0, 1, 0, 1])?;
            let mut report = rtp::sender_report(self.offers.video_ssrc)?;
            report.extend_from_slice(&self.rtcp.build_report(
                self.offers.video_ssrc,
                self.selected,
                now,
            ));
            if self.rtcp.interval_lost > 0 {
                self.abr.record_loss(self.rtcp.interval_lost);
            }
            let protected = self.feedback.protect(&report)?;
            send_udp(&self.control_socket, self.control_peer, &protected)?;
            let heartbeat = self
                .heartbeat
                .heartbeat((self.started.elapsed().as_millis() as u32).wrapping_mul(90))?;
            send_udp(&self.control_socket, self.control_peer, &heartbeat)?;
            self.last_feedback = now;
        }

        let missing = self.assembler.missing(now);
        if !missing.is_empty() && self.last_nack.elapsed() > Duration::from_millis(20) {
            self.abr.record_nack(missing.len());
            if let Some(selected) = self.selected {
                let mut packet =
                    self.rtcp
                        .build_report(self.offers.video_ssrc, Some(selected), now);
                packet.extend_from_slice(&rtp::nack(self.offers.video_ssrc, selected, &missing));
                let protected = self.feedback.protect(&packet)?;
                send_udp(&self.control_socket, self.control_peer, &protected)?;
            }
            self.last_nack = now;
        }

        units.extend(self.assembler.ready(Instant::now())?);
        self.abr.record_backlog(units.len());
        if self.assembler.take_loss().is_some() {
            self.abr.record_incomplete_frame();
            self.abr.record_loss(1);
            self.recovery()?;
        }

        for unit in units {
            if !flush_input(self) {
                break;
            }
            self.watchdog.expect_picture(now);
            if self.need_keyframe && !unit.random_access {
                continue;
            }
            if unit.random_access {
                self.need_keyframe = false;
            }
            match self.decode_video(&unit) {
                Ok(frames) => {
                    for frame in frames {
                        let size = frame.size;
                        if size != self.encoded {
                            self.canvas_mismatch(size, now)?;
                            continue;
                        }
                        self.mismatch_since = None;
                        self.backing = size;
                        self.decoded += 1;
                        self.abr.record_frame();
                        self.last_frame = now;
                        self.watchdog.decoded();
                        self.latest_frame = Some(frame);
                    }
                }
                Err(error) => {
                    self.recovery()?;
                    if self.decoded == 0 && self.started.elapsed() > Duration::from_secs(12) {
                        return Err(failed(format!("could not decode HEVC stream: {error}")));
                    }
                }
            }
        }

        if self.need_keyframe {
            self.request_keyframe()?;
        }

        if self.decoded == 0 && self.video_started.elapsed() > Duration::from_secs(20) {
            return Err(failed(
                "no decodable HEVC video arrived; check UDP ports 5900/5901 and active desktop",
            ));
        }

        if self.decoded != 0 {
            if let AbrAction::RenegotiateCap(next_bps) = self.abr.tick(now) {
                self.renegotiate_bitrate(next_bps)?;
            }
            match self.watchdog.action(now) {
                VideoAction::Wait => (),
                VideoAction::Recover => self.recovery()?,
                VideoAction::Reconnect => {
                    return Err(Error::with_detail(
                        ErrorKind::ConnectionLost,
                        "HEVC video could not recover a complete picture",
                    ));
                }
            }
        }

        Ok(self.latest_frame.take())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hevc_decoder_initializes_on_target() {
        let decoder = carumcarvi_hevc::Decoder::new();
        assert!(decoder.is_ok(), "libde265 init failed: {:?}", decoder.err());
    }
}
