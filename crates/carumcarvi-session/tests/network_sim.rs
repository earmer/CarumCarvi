//! Deterministic network simulation and protocol-level correctness tests.
//!
//! Validates:
//! - Adaptive bitrate across 1, 2, 4, 8, 15, and 40 Mbps simulated links
//! - Sudden drop (40 -> 2 Mbps) and recovery (2 -> 40 Mbps)
//! - Variable latency/jitter, packet loss, and NACK storms
//! - Static/idle desktop followed by rapid scrolling (no bogus step-up on idle)
//! - Interrupted / byte-by-byte fragmented RFB messages across read timeouts
//! - Repeated manual & automatic bitrate transitions (including exact 12 Mbps preset)
//! - Central View Only enforcement releasing held keys/buttons and blocking all remote input paths

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[cfg(feature = "hps")]
use carumcarvi_session::hps::abr::{AbrAction, AdaptiveBitrate};
use carumcarvi_session::{
    AuthMode, BitratePreset, ClientCommand, Credentials, Endpoint, InputCommand, MacShortcut,
    SessionEvent, SessionHandle, SessionMode,
    rfb::{CancelableReader, Decoder},
    geometry::Extent,
};
use flate2::{Compression, write::ZlibEncoder};

/// Simulates a 500 ms delivery window on a constrained bottleneck link.
#[cfg(feature = "hps")]
fn sim_window(
    abr: &mut AdaptiveBitrate,
    t: &mut Instant,
    offered_bps: u32,
    link_cap_bps: u32,
    jitter_ms: f64,
) -> AbrAction {
    *t += Duration::from_millis(500);
    let delivered_bps = offered_bps.min(link_cap_bps);
    let bytes_delivered = (f64::from(delivered_bps) * 0.5 / 8.0) as usize;
    let pkt_size = 1200usize;
    let pkts = bytes_delivered / pkt_size;
    for _ in 0..pkts {
        abr.record_packet(pkt_size);
    }
    if offered_bps > link_cap_bps {
        let excess_frac = (f64::from(offered_bps - link_cap_bps)) / f64::from(offered_bps);
        let lost = ((pkts as f64) * excess_frac).ceil() as u64;
        if lost > 0 {
            abr.record_loss(lost);
            abr.record_nack((lost as usize).min(pkts));
        }
        if excess_frac > 0.12 {
            abr.record_incomplete_frame();
        }
    }
    abr.record_jitter_ms(jitter_ms);
    let fps = if offered_bps > link_cap_bps * 2 { 4 } else { 15 };
    for _ in 0..fps {
        abr.record_frame();
    }
    abr.tick(*t)
}

#[cfg(feature = "hps")]
#[test]
fn simulates_steady_state_links_1_2_4_8_15_40_mbps() {
    for link_mbps in [1u32, 2, 4, 8, 15, 40] {
        let link_bps = link_mbps * 1_000_000;
        let mut t = Instant::now();
        let mut abr = AdaptiveBitrate::new(BitratePreset::Adaptive, t);

        let mut ever_converged = false;
        for _ in 0..40 {
            let cap = abr.negotiated_cap_bps();
            let offered = if cap == 0 { 40_000_000 } else { cap };
            let _ = sim_window(&mut abr, &mut t, offered, link_bps, 4.0);
            let cur = abr.negotiated_cap_bps();
            let eff = if cur == 0 { 40_000_000 } else { cur };
            if eff <= link_bps {
                ever_converged = true;
            }
        }

        assert!(
            ever_converged,
            "link {link_mbps} Mbps: never converged <= {link_bps} (final={}, renegs={})",
            abr.negotiated_cap_bps(),
            abr.renegotiation_count()
        );
        assert!(
            abr.renegotiation_count() <= 4,
            "link {link_mbps} Mbps: excessive renegotiations ({})",
            abr.renegotiation_count()
        );
    }
}

#[cfg(feature = "hps")]
#[test]
fn sudden_drop_40_to_2_and_recovery_2_to_40() {
    let mut t = Instant::now();
    let start = t;
    let mut abr = AdaptiveBitrate::new(BitratePreset::Adaptive, t);

    // 10 s clean at 40 Mbps
    for _ in 0..20 {
        let _ = sim_window(&mut abr, &mut t, 30_000_000, 40_000_000, 3.0);
    }
    let drop_start = t;
    // Sudden drop to 2 Mbps
    let mut converged_at = None;
    for _ in 0..40 {
        let cap = abr.negotiated_cap_bps();
        let offered = if cap == 0 { 30_000_000 } else { cap };
        let _ = sim_window(&mut abr, &mut t, offered, 2_000_000, 28.0);
        if converged_at.is_none()
            && abr.negotiated_cap_bps() > 0
            && abr.negotiated_cap_bps() <= 2_000_000
        {
            converged_at = Some(t.duration_since(drop_start));
        }
    }
    let conv = converged_at.expect("failed to converge to <=2 Mbps after sudden drop");
    assert!(
        conv <= Duration::from_secs(12),
        "convergence took too long: {conv:?}"
    );
    let renegs_after_drop = abr.renegotiation_count();
    assert!(
        renegs_after_drop <= 5,
        "too many renegotiations during drop: {renegs_after_drop}"
    );

    // Recover back to 40 Mbps and verify conservative upward recovery without wild oscillation.
    let before_recovery = abr.negotiated_cap_bps();
    for _ in 0..80 {
        let cap = abr.negotiated_cap_bps();
        let offered = if cap == 0 { 30_000_000 } else { cap };
        let _ = sim_window(&mut abr, &mut t, offered, 40_000_000, 3.0);
    }
    let after_recovery = abr.negotiated_cap_bps();
    assert!(
        after_recovery == 0 || after_recovery > before_recovery,
        "expected recovery above {before_recovery}, got {after_recovery} (elapsed {:?})",
        t.duration_since(start)
    );
}

#[cfg(feature = "hps")]
#[test]
fn idle_desktop_then_rapid_scrolling_and_manual_presets() {
    let mut t = Instant::now();
    let mut abr = AdaptiveBitrate::new(BitratePreset::Adaptive, t);
    // Drop to 2 Mbps first
    for _ in 0..10 {
        let cap = abr.negotiated_cap_bps();
        let offered = if cap == 0 { 25_000_000 } else { cap };
        let _ = sim_window(&mut abr, &mut t, offered, 2_000_000, 15.0);
    }
    let idle_cap = abr.negotiated_cap_bps();
    // 60 s static idle desktop: zero step-up allowed!
    for _ in 0..120 {
        t += Duration::from_millis(500);
        abr.record_packet(80);
        assert_eq!(abr.tick(t), AbrAction::Hold);
    }
    assert_eq!(abr.negotiated_cap_bps(), idle_cap);

    // Rapid scrolling on a now-healthy 12 Mbps link should trigger recovery eventually.
    for _ in 0..60 {
        let cap = abr.negotiated_cap_bps();
        let offered = if cap == 0 { 12_000_000 } else { cap };
        let _ = sim_window(&mut abr, &mut t, offered, 12_000_000, 4.0);
    }
    assert!(abr.negotiated_cap_bps() == 0 || abr.negotiated_cap_bps() > idle_cap);

    // Repeated manual presets including 12 Mbps keep exact requested value.
    for preset in [
        BitratePreset::Fixed(12_000_000),
        BitratePreset::Fixed(1_000_000),
        BitratePreset::Fixed(12_000_000),
        BitratePreset::Adaptive,
    ] {
        t += Duration::from_secs(1);
        let _ = abr.set_preset(preset, t);
        assert_eq!(abr.snapshot().requested_bps, preset.bps());
        if preset == BitratePreset::Fixed(12_000_000) {
            assert_eq!(preset.label(), "12 Mbps");
        }
    }
}

#[test]
fn fragmented_rfb_message_survives_read_timeouts_without_misalignment() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // Build a valid ZRLE solid rectangle update.
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(&[1, 11, 22, 33]).unwrap();
    let compressed = z.finish().unwrap();
    let mut frame_msg = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 2, 0, 2];
    frame_msg.extend_from_slice(&16i32.to_be_bytes());
    frame_msg.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    frame_msg.extend_from_slice(&compressed);

    let sender = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        // Trickle the message across multiple pauses that exceed the 50 ms socket read timeout.
        for chunk in frame_msg.chunks(3) {
            sock.write_all(chunk).unwrap();
            sock.flush().unwrap();
            thread::sleep(Duration::from_millis(65));
        }
    });

    let stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut reader = std::io::BufReader::new(stream);
    let cancelled = AtomicBool::new(false);
    let mut decoder = Decoder::new(Extent::new(2, 2).unwrap());

    let mut cancelable = CancelableReader::new(&mut reader, &cancelled, Duration::from_secs(5));
    let msg = decoder
        .read_message_cancelable(&mut cancelable, false)
        .expect("fragmented message must complete without misalignment");
    match msg {
        carumcarvi_session::rfb::ServerMessage::Update { changed: true, .. } => {
            assert_eq!(&decoder.frame.rgba[0..4], &[33, 22, 11, 255]);
        }
        _ => panic!("unexpected message"),
    }
    assert!(!cancelable.in_message);
    assert!(!cancelled.load(Ordering::Relaxed));
    sender.join().unwrap();
}

#[test]
fn view_only_releases_held_inputs_and_blocks_all_remote_writes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(b"RFB 003.008\n").unwrap();
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver).unwrap();
        s.write_all(&[1, 1]).unwrap();
        let mut chosen = [0u8; 1];
        s.read_exact(&mut chosen).unwrap();
        s.write_all(&0u32.to_be_bytes()).unwrap();
        let mut shared = [0u8; 1];
        s.read_exact(&mut shared).unwrap();
        s.write_all(&4u16.to_be_bytes()).unwrap();
        s.write_all(&4u16.to_be_bytes()).unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .unwrap();
        s.write_all(&4u32.to_be_bytes()).unwrap();
        s.write_all(b"Test").unwrap();
        // Skip SetPixelFormat (20), SetEncodings, initial refresh (10)
        let mut pf = [0u8; 20];
        s.read_exact(&mut pf).unwrap();
        let mut eh = [0u8; 4];
        s.read_exact(&mut eh).unwrap();
        let count = u16::from_be_bytes([eh[2], eh[3]]) as usize;
        let mut encs = vec![0u8; count * 4];
        s.read_exact(&mut encs).unwrap();
        let mut req = [0u8; 10];
        s.read_exact(&mut req).unwrap();

        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(800);
        s.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        while Instant::now() < deadline {
            let mut tag = [0u8; 1];
            match s.read_exact(&mut tag) {
                Ok(()) => match tag[0] {
                    3 => {
                        let mut b = [0u8; 9];
                        s.read_exact(&mut b).unwrap();
                    }
                    4 => {
                        let mut b = [0u8; 7];
                        s.read_exact(&mut b).unwrap();
                        let down = b[0] != 0;
                        let ks = u32::from_be_bytes([b[3], b[4], b[5], b[6]]);
                        events.push((4u8, down, ks));
                    }
                    5 => {
                        let mut b = [0u8; 5];
                        s.read_exact(&mut b).unwrap();
                        events.push((5u8, b[0] != 0, u32::from(b[0])));
                    }
                    6 => {
                        let mut h = [0u8; 7];
                        s.read_exact(&mut h).unwrap();
                        let len = i32::from_be_bytes([h[3], h[4], h[5], h[6]]).unsigned_abs() as usize;
                        let mut p = vec![0u8; len];
                        s.read_exact(&mut p).unwrap();
                        events.push((6u8, true, len as u32));
                    }
                    _ => {}
                },
                Err(_) => continue,
            }
        }
        events
    });

    let ep = Endpoint::parse(&addr.to_string()).unwrap();
    let handle = SessionHandle::start_with_options(ep, SessionMode::Standard, BitratePreset::Adaptive, false);

    // Wait for auth prompt and approve None
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(SessionEvent::AuthRequired { .. }) = handle.events.recv_timeout(Duration::from_millis(50)) {
            handle.send(ClientCommand::ChooseAuth {
                mode: AuthMode::None,
                credentials: Credentials::empty(),
            });
            break;
        }
    }
    while Instant::now() < deadline {
        if let Ok(SessionEvent::Connected(_)) = handle.events.recv_timeout(Duration::from_millis(50)) {
            break;
        }
    }

    // Hold a key and mouse button, then enable View Only.
    handle.send(ClientCommand::Input(InputCommand::Key {
        keysym: 0xffe1, // Shift
        down: true,
    }));
    handle.send(ClientCommand::Input(InputCommand::Pointer {
        x: 2,
        y: 2,
        buttons: 1,
    }));
    thread::sleep(Duration::from_millis(80));
    handle.send(ClientCommand::SetViewOnly(true));
    thread::sleep(Duration::from_millis(80));

    // Attempt EVERY blocked input path while View Only is active.
    handle.send(ClientCommand::Input(InputCommand::Key {
        keysym: b'x' as u32,
        down: true,
    }));
    handle.send(ClientCommand::Input(InputCommand::Pointer {
        x: 3,
        y: 3,
        buttons: 4,
    }));
    handle.send(ClientCommand::Scroll {
        x: 1,
        y: 1,
        dx: 0.0,
        dy: -10.0,
    });
    handle.send(ClientCommand::SendCommandTab);
    handle.send(ClientCommand::SendShortcut(MacShortcut::CmdQ));
    handle.send(ClientCommand::LocalClipboardText("blocked".into()));

    let events = server.join().unwrap();
    handle.cancel();

    // Must see Shift down, Shift up (released on View Only), Button 1 down, Button 0 up.
    assert!(events.contains(&(4, true, 0xffe1)));
    assert!(events.contains(&(4, false, 0xffe1)));
    assert!(events.contains(&(5, true, 1)));
    assert!(events.contains(&(5, false, 0)));

    // Must NOT see 'x', Cmd+Q, Cmd+Tab, button 4, or clipboard write!
    assert!(!events.iter().any(|&(t, _, v)| t == 4 && v == b'x' as u32));
    assert!(!events.iter().any(|&(t, _, v)| t == 4 && v == 0xffeb)); // Command
    assert!(!events.iter().any(|&(t, _, v)| t == 5 && v == 4));
    assert!(!events.iter().any(|&(t, _, _)| t == 6));
}
