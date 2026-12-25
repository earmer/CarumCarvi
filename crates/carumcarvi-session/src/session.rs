use std::{
    io::BufReader,
    net::Shutdown,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    auth::{AuthMode, Credentials},
    clipboard::{self, ClipboardPacket, ClipboardSync},
    config,
    endpoint::Endpoint,
    error::{Error, ErrorKind, Result},
    framebuffer::Framebuffer,
    geometry::Extent,
    input::{self, InputCommand, MacShortcut},
    rfb::{self, CursorImage, Decoder, ServerInfo, ServerMessage},
};

/// Connection mode selectable from the Session menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionMode {
    #[default]
    Standard,
    HighPerformance,
}

impl SessionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::HighPerformance => "High Performance",
        }
    }
}

/// Live stream telemetry shown in the MiniVNC-style status bar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub encoding: &'static str,
    pub tier: &'static str,
    pub bitrate_kbps: u32,
    pub fps: u32,
}

/// Bitrate preference for High Performance HEVC mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BitratePreset {
    #[default]
    Adaptive,
    Low4M,
    Medium12M,
    High25M,
}

impl BitratePreset {
    pub const ALL: [Self; 4] = [Self::Adaptive, Self::Low4M, Self::Medium12M, Self::High25M];

    pub fn label(self) -> &'static str {
        match self {
            Self::Adaptive => "Adaptive",
            Self::Low4M => "4 Mbps",
            Self::Medium12M => "12 Mbps",
            Self::High25M => "25 Mbps",
        }
    }

    #[cfg(feature = "hps")]
    pub fn to_abr(self) -> crate::hps::abr::AbrMode {
        match self {
            Self::Adaptive => crate::hps::abr::AbrMode::Adaptive,
            Self::Low4M => crate::hps::abr::AbrMode::Fixed(4_000_000),
            Self::Medium12M => crate::hps::abr::AbrMode::Fixed(12_000_000),
            Self::High25M => crate::hps::abr::AbrMode::Fixed(25_000_000),
        }
    }
}

/// Requests sent from the UI to the background session worker.
pub enum ClientCommand {
    ChooseAuth {
        mode: AuthMode,
        credentials: Credentials,
    },
    Input(InputCommand),
    Scroll {
        x: u16,
        y: u16,
        dx: f32,
        dy: f32,
    },
    SendCommandTab,
    SendShortcut(MacShortcut),
    SetBitrate(BitratePreset),
    SetClipboardSharing(bool),
    LocalClipboardText(String),
    Disconnect,
}

/// Events emitted from the session worker to the UI.
pub enum SessionEvent {
    Connecting,
    AuthRequired {
        offered: Vec<AuthMode>,
        selected: AuthMode,
    },
    Connected(ServerInfo),
    Frame(Framebuffer),
    Cursor(Option<CursorImage>),
    Stats(SessionStats),
    RemoteClipboardText(String),
    Failed {
        mode: SessionMode,
        error: Error,
    },
    Disconnected,
}

/// Handle owned by the UI thread for one connection attempt or active session.
pub struct SessionHandle {
    commands: Sender<ClientCommand>,
    pub events: Receiver<SessionEvent>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl SessionHandle {
    pub fn start(endpoint: Endpoint, mode: SessionMode) -> Self {
        Self::start_with_bitrate(endpoint, mode, BitratePreset::Adaptive)
    }

    pub fn start_with_bitrate(
        endpoint: Endpoint,
        mode: SessionMode,
        bitrate: BitratePreset,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancelled.clone();

        let worker = thread::Builder::new()
            .name("carumcarvi-session".into())
            .spawn(move || run_session(endpoint, mode, bitrate, cmd_rx, evt_tx, cancel_worker))
            .ok();

        Self {
            commands: cmd_tx,
            events: evt_rx,
            cancelled,
            worker,
        }
    }

    pub fn send(&self, cmd: ClientCommand) {
        let _ = self.commands.send(cmd);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let _ = self.commands.send(ClientCommand::Disconnect);
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn wait_for_auth(
    cmd_rx: &Receiver<ClientCommand>,
    cancelled: &AtomicBool,
) -> Option<(AuthMode, Credentials)> {
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        match cmd_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ClientCommand::ChooseAuth { mode, credentials }) => return Some((mode, credentials)),
            Ok(ClientCommand::Disconnect) => return None,
            Ok(_) => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn run_session(
    endpoint: Endpoint,
    mode: SessionMode,
    bitrate: BitratePreset,
    cmd_rx: Receiver<ClientCommand>,
    evt_tx: Sender<SessionEvent>,
    cancelled: Arc<AtomicBool>,
) {
    let _ = evt_tx.send(SessionEvent::Connecting);

    match mode {
        SessionMode::HighPerformance => run_hps_session(endpoint, bitrate, cmd_rx, evt_tx, cancelled),
        SessionMode::Standard => run_standard_session(endpoint, cmd_rx, evt_tx, cancelled),
    }
}

fn run_hps_session(
    endpoint: Endpoint,
    bitrate: BitratePreset,
    cmd_rx: Receiver<ClientCommand>,
    evt_tx: Sender<SessionEvent>,
    cancelled: Arc<AtomicBool>,
) {
    #[cfg(not(feature = "hps"))]
    {
        let _ = (endpoint, cmd_rx, cancelled);
        let _ = evt_tx.send(SessionEvent::Failed {
            mode: SessionMode::HighPerformance,
            error: Error::new(ErrorKind::HpsUnavailable),
        });
        return;
    }

    #[cfg(feature = "hps")]
    {
        let stream = match rfb::connect_tcp(&endpoint, &cancelled) {
            Ok(s) => s,
            Err(error) => {
                if cancelled.load(Ordering::Relaxed) || *error.kind() == ErrorKind::Cancelled {
                    let _ = evt_tx.send(SessionEvent::Disconnected);
                } else {
                    let _ = evt_tx.send(SessionEvent::Failed {
                        mode: SessionMode::HighPerformance,
                        error,
                    });
                }
                return;
            }
        };

        if cancelled.load(Ordering::Relaxed) {
            let _ = stream.shutdown(Shutdown::Both);
            let _ = evt_tx.send(SessionEvent::Disconnected);
            return;
        }

        if evt_tx
            .send(SessionEvent::AuthRequired {
                offered: vec![AuthMode::MacLogin],
                selected: AuthMode::MacLogin,
            })
            .is_err()
        {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }

        let Some((_mode, credentials)) = wait_for_auth(&cmd_rx, &cancelled) else {
            let _ = stream.shutdown(Shutdown::Both);
            let _ = evt_tx.send(SessionEvent::Disconnected);
            return;
        };

        let mut client = match crate::hps::Client::open(stream, &credentials, bitrate.to_abr()) {
            Ok(c) => c,
            Err(error) => {
                if !cancelled.load(Ordering::Relaxed) {
                    let _ = evt_tx.send(SessionEvent::Failed {
                        mode: SessionMode::HighPerformance,
                        error,
                    });
                } else {
                    let _ = evt_tx.send(SessionEvent::Disconnected);
                }
                return;
            }
        };
        drop(credentials);

        config::save_last_endpoint(&endpoint.to_string());
        if evt_tx.send(SessionEvent::Connected(client.info.clone())).is_err() {
            client.shutdown();
            return;
        }

        let mut clipboard = ClipboardSync::default();
        clipboard.set_utf8(true);
        let mut last_stats = Instant::now();

        loop {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }

            let mut disconnect = false;
            let mut did_work = false;
            let drain_cmds = |client: &mut crate::hps::Client,
                              clipboard: &mut ClipboardSync,
                              did_work: &mut bool|
             -> bool {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    *did_work = true;
                    match cmd {
                        ClientCommand::Input(input_cmd) => {
                            if client.input(input_cmd).is_err() {
                                return false;
                            }
                        }
                        ClientCommand::Scroll { x, y, dx, dy } => {
                            if client.scroll(x, y, dx, dy).is_err() {
                                return false;
                            }
                        }
                        ClientCommand::SendCommandTab => {
                            for ev in input::command_tab_sequence() {
                                if client.input(ev).is_err() {
                                    return false;
                                }
                            }
                        }
                        ClientCommand::SendShortcut(sc) => {
                            for ev in sc.commands() {
                                if client.input(ev).is_err() {
                                    return false;
                                }
                            }
                        }
                        ClientCommand::SetBitrate(preset) => {
                            let _ = client.set_abr_mode(preset.to_abr());
                        }
                        ClientCommand::SetClipboardSharing(enabled) => {
                            clipboard.set_enabled(enabled);
                            let _ = client.share_clipboard(enabled);
                        }
                        ClientCommand::LocalClipboardText(text) => {
                            if let Some(clean) = clipboard.prepare_send(&text) {
                                let _ = client.send_clipboard(&clean);
                            }
                        }
                        ClientCommand::Disconnect => return false,
                        ClientCommand::ChooseAuth { .. } => {}
                    }
                }
                true
            };

            if !drain_cmds(&mut client, &mut clipboard, &mut did_work) {
                break;
            }

            match client.poll_with_input(|c| {
                let ok = drain_cmds(c, &mut clipboard, &mut did_work);
                if !ok {
                    disconnect = true;
                }
                ok
            }) {
                Ok(Some(frame)) => {
                    did_work = true;
                    if evt_tx.send(SessionEvent::Frame(frame)).is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    if !cancelled.load(Ordering::Relaxed) {
                        let _ = evt_tx.send(SessionEvent::Failed {
                            mode: SessionMode::HighPerformance,
                            error,
                        });
                    }
                    client.shutdown();
                    return;
                }
            }
            if disconnect {
                break;
            }

            if let Some(cursor_update) = client.take_cursor() {
                did_work = true;
                let img = match cursor_update {
                    crate::hps::cursor::Update::Image(c) => Some(CursorImage {
                        width: c.width,
                        height: c.height,
                        hotspot_x: c.hotspot_x,
                        hotspot_y: c.hotspot_y,
                        rgba: c.rgba.clone(),
                    }),
                    crate::hps::cursor::Update::Hidden => None,
                };
                if evt_tx.send(SessionEvent::Cursor(img)).is_err() {
                    break;
                }
            }

            if let Some(remote_text) = client.take_clipboard() {
                did_work = true;
                if let Some(clean) = clipboard.accept_remote(&remote_text) {
                    if evt_tx
                        .send(SessionEvent::RemoteClipboardText(clean))
                        .is_err()
                    {
                        break;
                    }
                }
            }

            if last_stats.elapsed() >= Duration::from_secs(1) {
                last_stats = Instant::now();
                let _ = evt_tx.send(SessionEvent::Stats(SessionStats {
                    encoding: "HEVC",
                    tier: client.tier_label(),
                    bitrate_kbps: client.bitrate_kbps(),
                    fps: client.fps(),
                }));
            }

            if !did_work {
                thread::sleep(Duration::from_millis(1));
            }
        }

        client.shutdown();
        let _ = evt_tx.send(SessionEvent::Disconnected);
    }
}

fn run_standard_session(
    endpoint: Endpoint,
    cmd_rx: Receiver<ClientCommand>,
    evt_tx: Sender<SessionEvent>,
    cancelled: Arc<AtomicBool>,
) {
    let mut stream = match rfb::connect_tcp(&endpoint, &cancelled) {
        Ok(s) => s,
        Err(error) => {
            if cancelled.load(Ordering::Relaxed) || *error.kind() == ErrorKind::Cancelled {
                let _ = evt_tx.send(SessionEvent::Disconnected);
            } else {
                let _ = evt_tx.send(SessionEvent::Failed {
                    mode: SessionMode::Standard,
                    error,
                });
            }
            return;
        }
    };

    if cancelled.load(Ordering::Relaxed) {
        let _ = stream.shutdown(Shutdown::Both);
        let _ = evt_tx.send(SessionEvent::Disconnected);
        return;
    }

    let negotiated = match rfb::negotiate(&mut stream) {
        Ok(n) => n,
        Err(error) => {
            let _ = stream.shutdown(Shutdown::Both);
            let _ = evt_tx.send(SessionEvent::Failed {
                mode: SessionMode::Standard,
                error,
            });
            return;
        }
    };

    let default_auth = negotiated.offered[0];
    if evt_tx
        .send(SessionEvent::AuthRequired {
            offered: negotiated.offered.clone(),
            selected: default_auth,
        })
        .is_err()
    {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    let Some((chosen_mode, credentials)) = wait_for_auth(&cmd_rx, &cancelled) else {
        let _ = stream.shutdown(Shutdown::Both);
        let _ = evt_tx.send(SessionEvent::Disconnected);
        return;
    };

    let info = match rfb::authenticate_and_init(&mut stream, &negotiated, chosen_mode, &credentials)
    {
        Ok(info) => info,
        Err(error) => {
            let _ = stream.shutdown(Shutdown::Both);
            let _ = evt_tx.send(SessionEvent::Failed {
                mode: SessionMode::Standard,
                error,
            });
            return;
        }
    };
    drop(credentials);

    config::save_last_endpoint(&endpoint.to_string());

    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            let _ = stream.shutdown(Shutdown::Both);
            let _ = evt_tx.send(SessionEvent::Failed {
                mode: SessionMode::Standard,
                error: Error::from(e),
            });
            return;
        }
    };

    // Blocking read timeout: prevents partial-message misalignment from short polls.
    let _ = read_stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let initial_size = info.size;
    if evt_tx.send(SessionEvent::Connected(info)).is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    let clipboard_state = Arc::new(std::sync::Mutex::new(ClipboardSync::default()));
    let reader_clipboard = clipboard_state.clone();
    let reader_cancel = cancelled.clone();
    let reader_evt = evt_tx.clone();
    let reader_writer = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            let _ = stream.shutdown(Shutdown::Both);
            let _ = evt_tx.send(SessionEvent::Failed {
                mode: SessionMode::Standard,
                error: Error::from(e),
            });
            return;
        }
    };
    let shared_writer = Arc::new(std::sync::Mutex::new(stream));
    let reader_tx = shared_writer.clone();
    let shutdown_handle = reader_writer;

    // Dedicated blocking reader thread: never drops or misaligns partial RFB messages.
    let reader_thread = thread::Builder::new()
        .name("carumcarvi-rfb-read".into())
        .spawn(move || {
            let mut reader = BufReader::with_capacity(64 * 1024, read_stream);
            let mut decoder = Decoder::new(initial_size);
            let mut frame_size = initial_size;
            let mut last_emit = Instant::now() - Duration::from_millis(32);

            loop {
                if reader_cancel.load(Ordering::Relaxed) {
                    break;
                }
                let clip_enabled = reader_clipboard
                    .lock()
                    .map(|c| c.is_enabled())
                    .unwrap_or(false);

                match decoder.read_message(&mut reader, clip_enabled) {
                    Ok(ServerMessage::Update {
                        changed,
                        resized,
                        cursor,
                    }) => {
                        if let Some(c) = cursor {
                            let _ = reader_evt.send(SessionEvent::Cursor(c));
                        }
                        if resized {
                            frame_size = decoder.frame.size;
                        }
                        if changed && (resized || last_emit.elapsed() >= Duration::from_millis(16))
                        {
                            last_emit = Instant::now();
                            if reader_evt
                                .send(SessionEvent::Frame(decoder.frame.clone()))
                                .is_err()
                            {
                                break;
                            }
                        }
                        let req_res = reader_tx
                            .lock()
                            .map_err(|_| Error::new(ErrorKind::ConnectionLost))
                            .and_then(|mut w| request_update(&mut *w, frame_size, !resized));
                        if req_res.is_err() {
                            break;
                        }
                    }
                    Ok(ServerMessage::Clipboard(packet)) => match packet {
                        ClipboardPacket::Caps { utf8 } => {
                            if let Ok(mut c) = reader_clipboard.lock() {
                                c.set_utf8(utf8);
                            }
                        }
                        ClipboardPacket::RequestText => {
                            if clip_enabled {
                                if let Ok(mut w) = reader_tx.lock() {
                                    let _ = clipboard::write_request_text(&mut *w);
                                }
                            }
                        }
                        ClipboardPacket::Text(text) => {
                            let accepted = reader_clipboard
                                .lock()
                                .ok()
                                .and_then(|mut c| c.accept_remote(&text));
                            if let Some(clean) = accepted {
                                if reader_evt
                                    .send(SessionEvent::RemoteClipboardText(clean))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        ClipboardPacket::Ignored => {}
                    },
                    Ok(ServerMessage::Other) => {}
                    Err(err) if *err.kind() == ErrorKind::TimedOut => {
                        let req_res = reader_tx
                            .lock()
                            .map_err(|_| Error::new(ErrorKind::ConnectionLost))
                            .and_then(|mut w| request_update(&mut *w, frame_size, true));
                        if req_res.is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        if !reader_cancel.load(Ordering::Relaxed) {
                            let _ = reader_evt.send(SessionEvent::Failed {
                                mode: SessionMode::Standard,
                                error,
                            });
                        }
                        if let Ok(w) = reader_tx.lock() {
                            let _ = w.shutdown(Shutdown::Both);
                        }
                        return;
                    }
                }
            }
            if let Ok(w) = reader_tx.lock() {
                let _ = w.shutdown(Shutdown::Both);
            }
        })
        .ok();

    // Writer / command loop: serialized through shared_writer so frames never interleave.
    while !cancelled.load(Ordering::Relaxed) {
        match cmd_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ClientCommand::Input(input_cmd)) => {
                let res = shared_writer
                    .lock()
                    .map_err(|_| Error::new(ErrorKind::ConnectionLost))
                    .and_then(|mut w| input_cmd.write(&mut *w));
                if res.is_err() {
                    break;
                }
            }
            Ok(ClientCommand::Scroll { x, y, dx, dy }) => {
                let btn = if dy > 0.0 {
                    8u8
                } else if dy < 0.0 {
                    16u8
                } else if dx > 0.0 {
                    32u8
                } else if dx < 0.0 {
                    64u8
                } else {
                    0
                };
                if btn != 0 {
                    let press = InputCommand::Pointer {
                        x,
                        y,
                        buttons: btn,
                    };
                    let release = InputCommand::Pointer { x, y, buttons: 0 };
                    let res = shared_writer
                        .lock()
                        .map_err(|_| Error::new(ErrorKind::ConnectionLost))
                        .and_then(|mut w| {
                            press.write(&mut *w)?;
                            release.write(&mut *w)
                        });
                    if res.is_err() {
                        break;
                    }
                }
            }
            Ok(ClientCommand::SendCommandTab) => {
                let res = shared_writer
                    .lock()
                    .map_err(|_| Error::new(ErrorKind::ConnectionLost))
                    .and_then(|mut w| {
                        for ev in input::command_tab_sequence() {
                            ev.write(&mut *w)?;
                        }
                        Ok(())
                    });
                if res.is_err() {
                    break;
                }
            }
            Ok(ClientCommand::SendShortcut(sc)) => {
                let res = shared_writer
                    .lock()
                    .map_err(|_| Error::new(ErrorKind::ConnectionLost))
                    .and_then(|mut w| {
                        for ev in sc.commands() {
                            ev.write(&mut *w)?;
                        }
                        Ok(())
                    });
                if res.is_err() {
                    break;
                }
            }
            Ok(ClientCommand::SetBitrate(_)) => {}
            Ok(ClientCommand::SetClipboardSharing(enabled)) => {
                if let Ok(mut c) = clipboard_state.lock() {
                    c.set_enabled(enabled);
                }
                if enabled {
                    if let Ok(mut w) = shared_writer.lock() {
                        let _ = clipboard::write_caps(&mut *w);
                    }
                }
            }
            Ok(ClientCommand::LocalClipboardText(text)) => {
                let send_payload = clipboard_state
                    .lock()
                    .ok()
                    .and_then(|mut c| c.prepare_send(&text).map(|t| (t, c.supports_utf8())));
                if let Some((to_send, utf8)) = send_payload {
                    if let Ok(mut w) = shared_writer.lock() {
                        let _ = clipboard::write_text(&mut *w, &to_send, utf8);
                    }
                }
            }
            Ok(ClientCommand::Disconnect) => break,
            Ok(ClientCommand::ChooseAuth { .. }) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    cancelled.store(true, Ordering::Relaxed);
    let _ = shutdown_handle.shutdown(Shutdown::Both);
    if let Some(t) = reader_thread {
        let _ = t.join();
    }
    let _ = evt_tx.send(SessionEvent::Disconnected);
}

fn request_update(stream: &mut impl std::io::Write, size: Extent, incremental: bool) -> Result<()> {
    InputCommand::Refresh { size, incremental }.write(stream)
}
