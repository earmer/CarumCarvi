use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
};

use carumcarvi_session::{
    AuthMode, ClientCommand, Credentials, Endpoint, InputCommand, SessionEvent, SessionHandle,
    SessionMode,
};
use flate2::{Compression, write::ZlibEncoder};

fn wait_for<T>(
    handle: &SessionHandle,
    timeout: Duration,
    mut pred: impl FnMut(SessionEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if let Ok(ev) = handle.events.recv_timeout(rem.min(Duration::from_millis(50))) {
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    }
    panic!("timed out waiting for expected SessionEvent");
}

#[test]
fn end_to_end_standard_vnc_zrle_cursor_resize_input_and_clipboard() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        // RFB 3.8 greeting
        stream.write_all(b"RFB 003.008\n").unwrap();
        let mut client_ver = [0u8; 12];
        stream.read_exact(&mut client_ver).unwrap();
        assert_eq!(&client_ver, b"RFB 003.008\n");

        // Security type: 1 (None)
        stream.write_all(&[1, 1]).unwrap();
        let mut chosen = [0u8; 1];
        stream.read_exact(&mut chosen).unwrap();
        assert_eq!(chosen, [1]);
        stream.write_all(&0u32.to_be_bytes()).unwrap(); // SecurityResult OK

        // ClientInit
        let mut shared = [0u8; 1];
        stream.read_exact(&mut shared).unwrap();

        // ServerInit: 4x4, name "LoopbackMac"
        stream.write_all(&4u16.to_be_bytes()).unwrap();
        stream.write_all(&4u16.to_be_bytes()).unwrap();
        stream.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]).unwrap();
        let name = b"LoopbackMac";
        stream.write_all(&(name.len() as u32).to_be_bytes()).unwrap();
        stream.write_all(name).unwrap();

        // Read SetPixelFormat (20), SetEncodings (4 + 4*N), FBUpdateRequest (10)
        let mut pf = [0u8; 20];
        stream.read_exact(&mut pf).unwrap();
        assert_eq!(pf[0], 0);
        let mut enc_hdr = [0u8; 4];
        stream.read_exact(&mut enc_hdr).unwrap();
        assert_eq!(enc_hdr[0], 2);
        let enc_count = u16::from_be_bytes([enc_hdr[2], enc_hdr[3]]) as usize;
        let mut encs = vec![0u8; enc_count * 4];
        stream.read_exact(&mut encs).unwrap();
        let mut req = [0u8; 10];
        stream.read_exact(&mut req).unwrap();
        assert_eq!(req[0], 3);

        // Send Update 1: ZRLE solid tile (BGR 10, 20, 30 -> RGB 30, 20, 10) + RichCursor 2x2
        let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
        z.write_all(&[1, 10, 20, 30]).unwrap();
        let compressed = z.finish().unwrap();

        let mut msg = vec![0, 0, 0, 2]; // 2 rects
        // Rect 1: ZRLE 4x4 at (0,0)
        msg.extend_from_slice(&0u16.to_be_bytes());
        msg.extend_from_slice(&0u16.to_be_bytes());
        msg.extend_from_slice(&4u16.to_be_bytes());
        msg.extend_from_slice(&4u16.to_be_bytes());
        msg.extend_from_slice(&16i32.to_be_bytes());
        msg.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
        msg.extend_from_slice(&compressed);
        // Rect 2: RichCursor 2x2 hotspot (1, 1)
        msg.extend_from_slice(&1u16.to_be_bytes());
        msg.extend_from_slice(&1u16.to_be_bytes());
        msg.extend_from_slice(&2u16.to_be_bytes());
        msg.extend_from_slice(&2u16.to_be_bytes());
        msg.extend_from_slice(&(-239i32).to_be_bytes());
        // 4 pixels BGRX (red = 0,0,255,0)
        msg.extend_from_slice(&[0, 0, 255, 0].repeat(4));
        // 2-row 1-bit mask (row width = 1 byte): top-left & bottom-right opaque
        msg.extend_from_slice(&[0b1000_0000, 0b0100_0000]);
        stream.write_all(&msg).unwrap();
        stream.flush().unwrap();

        // Send Update 2: DesktopSize resize to 8x6 + Raw pixel at (0,0)
        let mut msg2 = vec![0, 0, 0, 2];
        msg2.extend_from_slice(&0u16.to_be_bytes());
        msg2.extend_from_slice(&0u16.to_be_bytes());
        msg2.extend_from_slice(&8u16.to_be_bytes());
        msg2.extend_from_slice(&6u16.to_be_bytes());
        msg2.extend_from_slice(&(-223i32).to_be_bytes());
        msg2.extend_from_slice(&0u16.to_be_bytes());
        msg2.extend_from_slice(&0u16.to_be_bytes());
        msg2.extend_from_slice(&1u16.to_be_bytes());
        msg2.extend_from_slice(&1u16.to_be_bytes());
        msg2.extend_from_slice(&0i32.to_be_bytes());
        msg2.extend_from_slice(&[55, 66, 77, 0]);
        stream.write_all(&msg2).unwrap();
        stream.flush().unwrap();

        // Wait for pointer + key events from client
        let mut saw_pointer = false;
        let mut saw_key = false;
        let mut saw_clipboard = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !(saw_pointer && saw_key && saw_clipboard) {
            let mut tag = [0u8; 1];
            if stream.read_exact(&mut tag).is_err() {
                break;
            }
            match tag[0] {
                3 => {
                    let mut rest = [0u8; 9];
                    stream.read_exact(&mut rest).unwrap();
                }
                4 => {
                    let mut rest = [0u8; 7];
                    stream.read_exact(&mut rest).unwrap();
                    let ks = u32::from_be_bytes([rest[3], rest[4], rest[5], rest[6]]);
                    if ks == 0x0041 {
                        saw_key = true;
                    }
                }
                5 => {
                    let mut rest = [0u8; 5];
                    stream.read_exact(&mut rest).unwrap();
                    let x = u16::from_be_bytes([rest[1], rest[2]]);
                    let y = u16::from_be_bytes([rest[3], rest[4]]);
                    if x == 3 && y == 2 {
                        saw_pointer = true;
                    }
                }
                6 => {
                    let mut hdr = [0u8; 7];
                    stream.read_exact(&mut hdr).unwrap();
                    let len = i32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]).unsigned_abs() as usize;
                    let mut payload = vec![0u8; len];
                    stream.read_exact(&mut payload).unwrap();
                    saw_clipboard = true;
                }
                _ => {}
            }
        }
        assert!(saw_pointer, "server did not receive pointer event");
        assert!(saw_key, "server did not receive key event");
        assert!(saw_clipboard, "server did not receive clipboard message");
    });

    let endpoint = Endpoint::parse(&addr.to_string()).unwrap();
    let handle = SessionHandle::start(endpoint, SessionMode::Standard);

    // Wait for AuthRequired
    wait_for(&handle, Duration::from_secs(3), |ev| match ev {
        SessionEvent::AuthRequired { offered, .. } => {
            assert_eq!(offered, vec![AuthMode::None]);
            Some(())
        }
        _ => None,
    });
    handle.send(ClientCommand::ChooseAuth {
        mode: AuthMode::None,
        credentials: Credentials::empty(),
    });

    // Wait for Connected
    let info = wait_for(&handle, Duration::from_secs(3), |ev| match ev {
        SessionEvent::Connected(i) => Some(i),
        _ => None,
    });
    assert_eq!(info.size.width, 4);
    assert_eq!(info.size.height, 4);
    assert_eq!(info.name, "LoopbackMac");
    assert!(!info.encrypted);

    // Verify Cursor + ZRLE frame + Resized Raw frame
    let mut got_cursor = false;
    let mut got_zrle = false;
    let mut got_resize = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !(got_cursor && got_zrle && got_resize) {
        if let Ok(ev) = handle.events.recv_timeout(Duration::from_millis(50)) {
            match ev {
                SessionEvent::Cursor(Some(c)) => {
                    assert_eq!((c.width, c.height, c.hotspot_x, c.hotspot_y), (2, 2, 1, 1));
                    assert_eq!(&c.rgba[0..4], &[255, 0, 0, 255]); // opaque red
                    assert_eq!(&c.rgba[4..8], &[255, 0, 0, 0]); // transparent
                    got_cursor = true;
                }
                SessionEvent::Frame(fb) => {
                    if fb.size.width == 4 && fb.size.height == 4 {
                        assert_eq!(&fb.rgba[0..4], &[30, 20, 10, 255]);
                        got_zrle = true;
                    } else if fb.size.width == 8 && fb.size.height == 6 {
                        assert_eq!(&fb.rgba[0..4], &[77, 66, 55, 255]);
                        got_resize = true;
                    }
                }
                _ => {}
            }
        }
    }
    assert!(got_cursor, "did not receive decoded RichCursor");
    assert!(got_zrle, "did not receive ZRLE frame");
    assert!(got_resize, "did not receive resized Raw frame");

    // Forward input + clipboard
    handle.send(ClientCommand::Input(InputCommand::Pointer {
        x: 3,
        y: 2,
        buttons: 1,
    }));
    handle.send(ClientCommand::Input(InputCommand::Key {
        keysym: 0x0041,
        down: true,
    }));
    handle.send(ClientCommand::SetClipboardSharing(true));
    handle.send(ClientCommand::LocalClipboardText("你好 CarumCarvi".into()));

    server.join().unwrap();
    handle.cancel();
}
