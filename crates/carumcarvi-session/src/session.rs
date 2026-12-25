use std::{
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
    input::{self, InputCommand},
    rfb::{self, Decoder, ServerInfo, ServerMessage},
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

/// Requests sent from the UI to the background session worker.
pub enum ClientCommand {
    ChooseAuth {
        mode: AuthMode,
        credentials: Credentials,
    },
    Input(InputCommand),
    SendCommandTab,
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
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancelled.clone();

        let worker = thread::Builder::new()
            .name("carumcarvi-session".into())
            .spawn(move || run_session(endpoint, mode, cmd_rx, evt_tx, cancel_worker))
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

fn run_session(
    endpoint: Endpoint,
    mode: SessionMode,
    cmd_rx: Receiver<ClientCommand>,
    evt_tx: Sender<SessionEvent>,
    cancelled: Arc<AtomicBool>,
) {
    let _ = evt_tx.send(SessionEvent::Connecting);

    match mode {
        SessionMode::HighPerformance => {
            #[cfg(feature = "hps")]
            let res = crate::hps::probe_hps(&endpoint, &cancelled);
            #[cfg(not(feature = "hps"))]
            let res: Result<()> = Err(Error::new(ErrorKind::HpsUnavailable));

            if cancelled.load(Ordering::Relaxed) {
                let _ = evt_tx.send(SessionEvent::Disconnected);
                return;
            }
            if let Err(error) = res {
                let _ = evt_tx.send(SessionEvent::Failed { mode, error });
            }
            return;
        }
        SessionMode::Standard => {}
    }

    let mut stream = match rfb::connect_tcp(&endpoint, &cancelled) {
        Ok(s) => s,
        Err(error) => {
            if cancelled.load(Ordering::Relaxed) || *error.kind() == ErrorKind::Cancelled {
                let _ = evt_tx.send(SessionEvent::Disconnected);
            } else {
                let _ = evt_tx.send(SessionEvent::Failed { mode, error });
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
            let _ = evt_tx.send(SessionEvent::Failed { mode, error });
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
        return;
    }

    let (chosen_mode, credentials) = loop {
        if cancelled.load(Ordering::Relaxed) {
            let _ = stream.shutdown(Shutdown::Both);
            let _ = evt_tx.send(SessionEvent::Disconnected);
            return;
        }
        match cmd_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ClientCommand::ChooseAuth { mode, credentials }) => break (mode, credentials),
            Ok(ClientCommand::Disconnect) => {
                let _ = stream.shutdown(Shutdown::Both);
                let _ = evt_tx.send(SessionEvent::Disconnected);
                return;
            }
            Ok(_) => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        }
    };

    let info = match rfb::authenticate_and_init(&mut stream, &negotiated, chosen_mode, &credentials)
    {
        Ok(info) => info,
        Err(error) => {
            let _ = stream.shutdown(Shutdown::Both);
            let _ = evt_tx.send(SessionEvent::Failed { mode, error });
            return;
        }
    };
    drop(credentials);

    config::save_last_endpoint(&endpoint.to_string());

    let mut frame_size = info.size;
    if evt_tx.send(SessionEvent::Connected(info)).is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    // Use short read timeouts so input, clipboard, and cancellation stay responsive.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(16)));
    let mut decoder = Decoder::new(frame_size);
    let mut clipboard = ClipboardSync::default();
    let mut last_request = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_millis(32);

    loop {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }

        // Drain pending UI commands first so input feels immediate.
        let mut disconnect = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ClientCommand::Input(input_cmd) => {
                    if input_cmd.write(&mut stream).is_err() {
                        disconnect = true;
                        break;
                    }
                }
                ClientCommand::SendCommandTab => {
                    for ev in input::command_tab_sequence() {
                        if ev.write(&mut stream).is_err() {
                            disconnect = true;
                            break;
                        }
                    }
                }
                ClientCommand::SetClipboardSharing(enabled) => {
                    clipboard.set_enabled(enabled);
                    if enabled {
                        let _ = clipboard::write_caps(&mut stream);
                    }
                }
                ClientCommand::LocalClipboardText(text) => {
                    if let Some(to_send) = clipboard.prepare_send(&text) {
                        let _ = clipboard::write_text(&mut stream, &to_send, clipboard.supports_utf8());
                    }
                }
                ClientCommand::Disconnect => {
                    disconnect = true;
                    break;
                }
                ClientCommand::ChooseAuth { .. } => {}
            }
        }
        if disconnect {
            break;
        }

        match decoder.read_message(&mut stream, clipboard.is_enabled()) {
            Ok(ServerMessage::Update { changed, resized }) => {
                if resized {
                    frame_size = decoder.frame.size;
                }
                if changed && (resized || last_emit.elapsed() >= Duration::from_millis(16)) {
                    last_emit = Instant::now();
                    if evt_tx.send(SessionEvent::Frame(decoder.frame.clone())).is_err() {
                        break;
                    }
                }
                let _ = request_update(&mut stream, frame_size, !resized);
                last_request = Instant::now();
            }
            Ok(ServerMessage::Clipboard(packet)) => match packet {
                ClipboardPacket::Caps { utf8 } => {
                    clipboard.set_utf8(utf8);
                }
                ClipboardPacket::RequestText => {
                    if clipboard.is_enabled() {
                        let _ = clipboard::write_request_text(&mut stream);
                    }
                }
                ClipboardPacket::Text(text) => {
                    if let Some(clean) = clipboard.accept_remote(&text) {
                        let _ = evt_tx.send(SessionEvent::RemoteClipboardText(clean));
                    }
                }
                ClipboardPacket::Ignored => {}
            },
            Ok(ServerMessage::Other) => {}
            Err(err) if *err.kind() == ErrorKind::TimedOut => {
                if last_request.elapsed() >= Duration::from_millis(50) {
                    if request_update(&mut stream, frame_size, true).is_err() {
                        break;
                    }
                    last_request = Instant::now();
                }
            }
            Err(error) => {
                if !cancelled.load(Ordering::Relaxed) {
                    let _ = evt_tx.send(SessionEvent::Failed { mode, error });
                }
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        }
    }

    let _ = stream.shutdown(Shutdown::Both);
    let _ = evt_tx.send(SessionEvent::Disconnected);
}

fn request_update(stream: &mut impl std::io::Write, size: Extent, incremental: bool) -> Result<()> {
    InputCommand::Refresh { size, incremental }.write(stream)
}
