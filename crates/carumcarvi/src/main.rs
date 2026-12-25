use std::{sync::Arc, time::Duration};

use carumcarvi_session::{
    AuthMode, BitratePreset, ClientCommand, ConnectionProfile, Credentials, CursorImage,
    DEFAULT_PORT, Endpoint, ErrorKind, Extent, InputCommand, MacShortcut, ServerInfo, SessionEvent,
    SessionHandle, SessionMode, SessionStats, ViewMode, Viewport, format_bps, key_name_to_keysym,
    load_last_endpoint, load_profiles, save_profiles,
};
use gpui::{
    App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyBinding, KeyDownEvent, KeyUpEvent, Menu, MenuItem, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement, Render, RenderImage,
    ScrollEvent, SharedString, StatefulInteractiveElement, Styled, StyledImage, Subscription,
    Window, WindowBounds, WindowOptions, actions, div, img, prelude::FluentBuilder, px, rgb, size,
};
use gpui_component::{
    ActiveTheme, Disableable, Root, Theme, ThemeMode,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
};
use image::{Frame as ImageFrame, RgbaImage};
use smallvec::smallvec;

actions!(
    carumcarvi,
    [
        CancelAction,
        SetStandard,
        SetHighPerformance,
        ViewFit,
        ViewActualSize,
        ViewStretch,
        ToggleFullScreen,
        ExitFullScreen,
        ToggleClipboard,
        ToggleViewOnly,
        SendCommandTab,
        Reconnect,
        Disconnect,
        Quit,
    ]
);

/// GPUI `RenderImage` requires BGRA8 pixel order (see `gpui::assets::RenderImage`).
/// Swaps R and B in place with zero extra allocation.
fn rgba_to_bgra_render_image(
    width: u32,
    height: u32,
    mut pixels: Vec<u8>,
) -> Option<Arc<RenderImage>> {
    for px in pixels.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let img = RgbaImage::from_raw(width, height, pixels)?;
    Some(Arc::new(RenderImage::new(smallvec![ImageFrame::new(img)])))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StatusMessage {
    Ready(SharedString),
    Error(SharedString),
    HpsFailed(SharedString),
}

enum AppScreen {
    Launch {
        connecting: bool,
        status: StatusMessage,
    },
    Auth {
        offered: Vec<AuthMode>,
        selected: AuthMode,
        status: Option<SharedString>,
    },
    Connected {
        info: ServerInfo,
        view_mode: ViewMode,
        pan: (f32, f32),
        dragging_pan: Option<(f32, f32, f32, f32)>,
        full_screen: bool,
        show_top_controls: bool,
        show_shortcuts_menu: bool,
        clipboard_enabled: bool,
        view_only: bool,
        frame_size: Option<Extent>,
        stats: SessionStats,
        image: Option<Arc<RenderImage>>,
        cursor: Option<(CursorImage, Arc<RenderImage>)>,
        pointer_pos: Option<(f32, f32)>,
        held_buttons: u8,
        held_keys: Vec<u32>,
        last_local_clipboard: Option<String>,
        last_viewport: Option<Viewport>,
    },
}

struct CarumCarviApp {
    mode: SessionMode,
    bitrate: BitratePreset,
    view_only_pref: bool,
    active_host: String,
    profiles: Vec<ConnectionProfile>,
    selected_profile: Option<usize>,
    pending_credentials: Option<Credentials>,
    screen: AppScreen,
    session: Option<SessionHandle>,
    name_input: Entity<InputState>,
    host_input: Entity<InputState>,
    port_input: Entity<InputState>,
    user_input: Entity<InputState>,
    pass_input: Entity<InputState>,
    note_input: Entity<InputState>,
    show_add_dialog: bool,
    canvas_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
    _poller: Option<gpui::Task<()>>,
}

impl CarumCarviApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles = load_profiles();
        let last_host = load_last_endpoint().unwrap_or_default();

        let (initial_host, initial_port) = if let Ok(ep) = Endpoint::parse(&last_host) {
            (ep.host, ep.port.to_string())
        } else {
            (last_host.clone(), DEFAULT_PORT.to_string())
        };

        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Name (optional)"));
        let host_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Host or IP");
            if !initial_host.is_empty() {
                s.set_value(initial_host, window, cx);
            }
            s
        });
        let port_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("5900");
            s.set_value(initial_port, window, cx);
            s
        });
        let user_input = cx.new(|cx| InputState::new(window, cx).placeholder("Mac username"));
        let pass_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Password")
                .masked(true)
        });
        let note_input = cx.new(|cx| InputState::new(window, cx).placeholder("Note"));

        let sub_host = cx.subscribe_in(
            &host_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.connect_from_inputs(window, cx);
                }
            },
        );
        let sub_port = cx.subscribe_in(
            &port_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.connect_from_inputs(window, cx);
                }
            },
        );
        let sub_user = cx.subscribe_in(
            &user_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    match this.screen {
                        AppScreen::Auth { .. } => this.submit_auth(window, cx),
                        _ => this.connect_from_inputs(window, cx),
                    }
                }
            },
        );
        let sub_pass = cx.subscribe_in(
            &pass_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    match this.screen {
                        AppScreen::Auth { .. } => this.submit_auth(window, cx),
                        _ => this.connect_from_inputs(window, cx),
                    }
                }
            },
        );

        let canvas_focus = cx.focus_handle();
        let host_focus = host_input.read(cx).focus_handle(cx);
        window.focus(&host_focus, cx);

        Self {
            mode: SessionMode::Standard,
            bitrate: BitratePreset::Adaptive,
            view_only_pref: false,
            active_host: last_host,
            profiles,
            selected_profile: None,
            pending_credentials: None,
            screen: AppScreen::Launch {
                connecting: false,
                status: StatusMessage::Ready("Ready — select a host or enter address".into()),
            },
            session: None,
            name_input,
            host_input,
            port_input,
            user_input,
            pass_input,
            note_input,
            show_add_dialog: false,
            canvas_focus,
            _subscriptions: vec![sub_host, sub_port, sub_user, sub_pass],
            _poller: None,
        }
    }

    fn apply_profile(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.profiles.get(index).cloned() {
            self.selected_profile = Some(index);
            self.host_input.update(cx, |s, cx| s.set_value(p.host, window, cx));
            self.port_input
                .update(cx, |s, cx| s.set_value(p.port.to_string(), window, cx));
            self.user_input
                .update(cx, |s, cx| s.set_value(p.username, window, cx));
            self.mode = p.mode;
            self.view_only_pref = p.view_only;
            cx.notify();
        }
    }

    fn save_current_as_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.host_input.read(cx).value().to_string();
        let port_str = self.port_input.read(cx).value().to_string();
        let combined = if host.contains(':') || port_str.trim().is_empty() {
            host.clone()
        } else {
            format!("{host}:{}", port_str.trim())
        };
        let Ok(ep) = Endpoint::parse(&combined) else {
            self.screen = AppScreen::Launch {
                connecting: false,
                status: StatusMessage::Error("Invalid host or port".into()),
            };
            cx.notify();
            return;
        };
        let name = self.name_input.read(cx).value().to_string();
        let username = self.user_input.read(cx).value().to_string();
        let note = self.note_input.read(cx).value().to_string();
        let profile = ConnectionProfile {
            name: if name.trim().is_empty() {
                ep.host.clone()
            } else {
                name.trim().to_owned()
            },
            host: ep.host,
            port: ep.port,
            username: username.trim().to_owned(),
            note: note.trim().to_owned(),
            mode: self.mode,
            view_only: self.view_only_pref,
        };
        if let Some(idx) = self
            .profiles
            .iter()
            .position(|p| p.host == profile.host && p.port == profile.port)
        {
            self.profiles[idx] = profile;
            self.selected_profile = Some(idx);
        } else {
            self.profiles.push(profile);
            self.selected_profile = Some(self.profiles.len() - 1);
        }
        save_profiles(&self.profiles);
        self.show_add_dialog = false;
        self.name_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.note_input.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    fn delete_selected_profile(&mut self, cx: &mut Context<Self>) {
        if let Some(idx) = self.selected_profile.take() {
            if idx < self.profiles.len() {
                self.profiles.remove(idx);
                save_profiles(&self.profiles);
            }
        }
        cx.notify();
    }

    fn connect_from_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.screen, AppScreen::Launch { connecting: true, .. }) {
            self.cancel_or_disconnect(window, cx);
            return;
        }
        let host = self.host_input.read(cx).value().to_string();
        let port_str = self.port_input.read(cx).value().to_string();
        let raw = if host.trim().is_empty() {
            String::new()
        } else if host.contains(':') || port_str.trim().is_empty() {
            host
        } else if host.starts_with('[') {
            host
        } else {
            format!("{}:{}", host.trim(), port_str.trim())
        };

        let endpoint = match Endpoint::parse(&raw) {
            Ok(ep) => ep,
            Err(err) => {
                self.screen = AppScreen::Launch {
                    connecting: false,
                    status: StatusMessage::Error(err.label().into()),
                };
                cx.notify();
                return;
            }
        };

        let user = self.user_input.read(cx).value().to_string();
        let pass = self.pass_input.read(cx).value().to_string();
        self.pending_credentials = if !pass.is_empty() {
            Some(Credentials::new(user, pass))
        } else {
            None
        };

        self.active_host = endpoint.to_string();
        self.session = Some(SessionHandle::start_with_options(
            endpoint,
            self.mode,
            self.bitrate,
            self.view_only_pref,
        ));
        self.screen = AppScreen::Launch {
            connecting: true,
            status: StatusMessage::Ready(format!("Connecting to {}…", self.active_host).into()),
        };
        self.start_polling(window, cx);
        cx.notify();
    }

    fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = self.session.take() {
            session.cancel();
        }
        self._poller = None;
        self.connect_from_inputs(window, cx);
    }

    fn use_standard_and_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = SessionMode::Standard;
        self.screen = AppScreen::Launch {
            connecting: false,
            status: StatusMessage::Ready("Switching to Standard…".into()),
        };
        self.connect_from_inputs(window, cx);
    }

    fn cancel_or_disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = self.session.take() {
            session.cancel();
        }
        self._poller = None;
        self.pending_credentials = None;
        self.pass_input.update(cx, |s, cx| s.set_value("", window, cx));
        window.set_window_title("CarumCarvi");
        window.resize(size(px(640.0), px(460.0)));
        self.screen = AppScreen::Launch {
            connecting: false,
            status: StatusMessage::Ready("Disconnected".into()),
        };
        let host_focus = self.host_input.read(cx).focus_handle(cx);
        window.focus(&host_focus, cx);
        cx.notify();
    }

    fn submit_auth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = match &self.screen {
            AppScreen::Auth { selected, .. } => *selected,
            _ => return,
        };
        let username = self.user_input.read(cx).value().to_string();
        let password = self.pass_input.read(cx).value().to_string();
        let credentials = match selected {
            AuthMode::None => Credentials::empty(),
            AuthMode::VncPassword => Credentials::new(String::new(), password),
            AuthMode::MacLogin => Credentials::new(username, password),
        };
        if let Err(err) = credentials.validate(selected) {
            if let AppScreen::Auth { status, .. } = &mut self.screen {
                *status = Some(err.label().into());
            }
            cx.notify();
            return;
        }
        if let Some(session) = &self.session {
            session.send(ClientCommand::ChooseAuth {
                mode: selected,
                credentials,
            });
            self.pass_input.update(cx, |s, cx| s.set_value("", window, cx));
            self.screen = AppScreen::Launch {
                connecting: true,
                status: StatusMessage::Ready("Signing in…".into()),
            };
            cx.notify();
        }
    }

    fn start_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak_window = window.window_handle();
        let task = cx.spawn(async move |this, cx| {
            let mut tick_count: u64 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(4))
                    .await;
                tick_count = tick_count.wrapping_add(1);

                let keep_going = this.update(cx, |app, cx| {
                    let mut events = Vec::new();
                    if let Some(session) = &app.session {
                        while let Ok(ev) = session.events.try_recv() {
                            events.push(ev);
                        }
                    } else {
                        return false;
                    }

                    let mut changed = false;
                    let mut latest_frame = None;
                    for ev in events {
                        changed = true;
                        match ev {
                            SessionEvent::Connecting => {
                                app.screen = AppScreen::Launch {
                                    connecting: true,
                                    status: StatusMessage::Ready(
                                        format!("Connecting to {}…", app.active_host).into(),
                                    ),
                                };
                            }
                            SessionEvent::AuthRequired { offered, selected } => {
                                // Auto-submit if user already entered credentials in Quick Connect.
                                if let Some(creds) = app.pending_credentials.take() {
                                    let chosen = if offered.contains(&AuthMode::MacLogin)
                                        && !creds.username().is_empty()
                                    {
                                        AuthMode::MacLogin
                                    } else if offered.contains(&AuthMode::VncPassword) {
                                        AuthMode::VncPassword
                                    } else {
                                        selected
                                    };
                                    if creds.validate(chosen).is_ok() {
                                        if let Some(session) = &app.session {
                                            session.send(ClientCommand::ChooseAuth {
                                                mode: chosen,
                                                credentials: creds,
                                            });
                                            let _ = weak_window.update(cx, |_, _, _| {});
                                            continue;
                                        }
                                    }
                                }
                                app.screen = AppScreen::Auth {
                                    offered,
                                    selected,
                                    status: None,
                                };
                            }
                            SessionEvent::Connected(info) => {
                                let title = format!("CarumCarvi — {}", app.active_host);
                                let _ = weak_window.update(cx, |_, window, _| {
                                    window.set_window_title(&title);
                                    let size_w = (info.size.width as f32).clamp(800.0, 1440.0);
                                    let size_h = (info.size.height as f32).clamp(500.0, 900.0);
                                    window.resize(size(px(size_w), px(size_h)));
                                });
                                let initial_stats = SessionStats {
                                    encoding: if app.mode == SessionMode::HighPerformance {
                                        "HEVC"
                                    } else {
                                        "VNC"
                                    },
                                    requested_bps: app.bitrate.bps(),
                                    negotiated_cap_bps: app.bitrate.bps(),
                                    measured_rx_bps: 0,
                                    estimated_avail_bps: app.bitrate.bps(),
                                    fps: 0,
                                    loss_permille: 0,
                                    jitter_ms: 0,
                                };
                                app.screen = AppScreen::Connected {
                                    info,
                                    view_mode: ViewMode::Fit,
                                    pan: (0.0, 0.0),
                                    dragging_pan: None,
                                    full_screen: false,
                                    show_top_controls: true,
                                    show_shortcuts_menu: false,
                                    clipboard_enabled: false,
                                    view_only: app.view_only_pref,
                                    frame_size: None,
                                    stats: initial_stats,
                                    image: None,
                                    cursor: None,
                                    pointer_pos: None,
                                    held_buttons: 0,
                                    held_keys: Vec::new(),
                                    last_local_clipboard: None,
                                    last_viewport: None,
                                };
                                let focus = app.canvas_focus.clone();
                                let _ = weak_window.update(cx, |_, window, cx| {
                                    window.focus(&focus, cx);
                                });
                            }
                            SessionEvent::Frame(fb) => {
                                latest_frame = Some(fb);
                            }
                            SessionEvent::Cursor(next_cursor) => {
                                if let AppScreen::Connected { cursor, .. } = &mut app.screen {
                                    *cursor = next_cursor.and_then(|mut c| {
                                        let pixels = std::mem::take(&mut c.rgba);
                                        let ri = rgba_to_bgra_render_image(
                                            u32::from(c.width),
                                            u32::from(c.height),
                                            pixels,
                                        )?;
                                        Some((c, ri))
                                    });
                                }
                            }
                            SessionEvent::Stats(next_stats) => {
                                if let AppScreen::Connected { stats, .. } = &mut app.screen {
                                    *stats = next_stats;
                                }
                            }
                            SessionEvent::RemoteClipboardText(text) => {
                                if let AppScreen::Connected {
                                    clipboard_enabled: true,
                                    last_local_clipboard,
                                    ..
                                } = &mut app.screen
                                {
                                    *last_local_clipboard = Some(text.clone());
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                                }
                            }
                            SessionEvent::Failed { mode, error } => {
                                app.session = None;
                                app.pending_credentials = None;
                                let label: SharedString = error.label().into();
                                let msg = if mode == SessionMode::HighPerformance
                                    || *error.kind() == ErrorKind::HpsUnavailable
                                {
                                    StatusMessage::HpsFailed(label)
                                } else {
                                    StatusMessage::Error(label)
                                };
                                let _ = weak_window.update(cx, |_, window, _| {
                                    window.set_window_title("CarumCarvi");
                                });
                                app.screen = AppScreen::Launch {
                                    connecting: false,
                                    status: msg,
                                };
                                return false;
                            }
                            SessionEvent::Disconnected => {
                                app.session = None;
                                app.pending_credentials = None;
                                let _ = weak_window.update(cx, |_, window, _| {
                                    window.set_window_title("CarumCarvi");
                                });
                                app.screen = AppScreen::Launch {
                                    connecting: false,
                                    status: StatusMessage::Ready("Disconnected".into()),
                                };
                                return false;
                            }
                        }
                    }

                    if let Some(fb) = latest_frame {
                        if let AppScreen::Connected {
                            frame_size, image, ..
                        } = &mut app.screen
                        {
                            *frame_size = Some(fb.size);
                            if let Some(ri) =
                                rgba_to_bgra_render_image(fb.size.width, fb.size.height, fb.rgba)
                            {
                                *image = Some(ri);
                            }
                        }
                    }

                    if tick_count % 64 == 0 {
                        if let AppScreen::Connected {
                            clipboard_enabled: true,
                            last_local_clipboard,
                            ..
                        } = &mut app.screen
                        {
                            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                                if !text.is_empty()
                                    && last_local_clipboard.as_deref() != Some(text.as_str())
                                {
                                    *last_local_clipboard = Some(text.clone());
                                    if let Some(session) = &app.session {
                                        session.send(ClientCommand::LocalClipboardText(text));
                                    }
                                }
                            }
                        }
                    }

                    if changed {
                        cx.notify();
                    }
                    true
                });

                match keep_going {
                    Ok(true) => continue,
                    _ => break,
                }
            }
        });
        self._poller = Some(task);
    }

    fn release_all_input(&mut self) {
        if let (
            Some(session),
            AppScreen::Connected {
                held_buttons,
                held_keys,
                ..
            },
        ) = (&self.session, &mut self.screen)
        {
            if *held_buttons != 0 {
                *held_buttons = 0;
                session.send(ClientCommand::Input(InputCommand::Pointer {
                    x: 0,
                    y: 0,
                    buttons: 0,
                }));
            }
            for keysym in held_keys.drain(..) {
                session.send(ClientCommand::Input(InputCommand::Key {
                    keysym,
                    down: false,
                }));
            }
        }
    }

    fn send_pointer(&mut self, x: f32, y: f32, dragging: bool) {
        if let (
            Some(session),
            AppScreen::Connected {
                view_only: false,
                held_buttons,
                last_viewport: Some(vp),
                ..
            },
        ) = (&self.session, &self.screen)
        {
            if let Some((rx, ry)) = vp.to_remote(x, y, dragging) {
                session.send(ClientCommand::Input(InputCommand::Pointer {
                    x: rx,
                    y: ry,
                    buttons: *held_buttons,
                }));
            }
        }
    }

    fn button_mask(btn: MouseButton) -> u8 {
        match btn {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 4,
            _ => 0,
        }
    }

    fn cycle_bitrate(&mut self, cx: &mut Context<Self>) {
        let idx = BitratePreset::ALL
            .iter()
            .position(|&p| p == self.bitrate)
            .unwrap_or(0);
        self.bitrate = BitratePreset::ALL[(idx + 1) % BitratePreset::ALL.len()];
        if let Some(session) = &self.session {
            session.send(ClientCommand::SetBitrate(self.bitrate));
        }
        cx.notify();
    }

    fn render_launch(
        &self,
        connecting: bool,
        status: &StatusMessage,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let green = rgb(0x16a34a);
        let accent_bar = rgb(0x0284c7);

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            // Top toolbar (MiniVNC style)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("add-profile")
                            .outline()
                            .compact()
                            .label(if self.show_add_dialog {
                                "Close Form"
                            } else {
                                "+ Save"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_add_dialog = !this.show_add_dialog;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("del-profile")
                            .outline()
                            .compact()
                            .label("Delete")
                            .disabled(self.selected_profile.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.delete_selected_profile(cx);
                            })),
                    )
                    .child(div().w(px(1.0)).h(px(20.0)).bg(theme.border))
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(4.0))
                            .rounded_md()
                            .bg(green)
                            .text_color(rgb(0xffffff))
                            .text_sm()
                            .cursor_pointer()
                            .id("toolbar-connect")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.connect_from_inputs(window, cx);
                            }))
                            .child(if connecting { "Cancel" } else { "▶ Connect" }),
                    ),
            )
            // Saved connections table
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .mx(px(12.0))
                    .mt(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .rounded_sm()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .px(px(10.0))
                            .py(px(6.0))
                            .border_b_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .text_xs()
                            .child(div().w(px(130.0)).child("Name"))
                            .child(div().flex_1().child("Host"))
                            .child(div().w(px(60.0)).child("Port"))
                            .child(div().w(px(90.0)).child("Mode"))
                            .child(div().w(px(100.0)).child("Note")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .children(self.profiles.iter().enumerate().map(|(i, p)| {
                                let selected = self.selected_profile == Some(i);
                                div()
                                    .id(("profile-row", i))
                                    .flex()
                                    .flex_row()
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .text_sm()
                                    .cursor_pointer()
                                    .when(selected, |el| {
                                        el.bg(rgb(0x0369a1)).text_color(rgb(0xffffff))
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.apply_profile(i, window, cx);
                                    }))
                                    .child(div().w(px(130.0)).child(p.display_name().to_owned()))
                                    .child(div().flex_1().child(p.host.clone()))
                                    .child(div().w(px(60.0)).child(p.port.to_string()))
                                    .child(div().w(px(90.0)).child(match p.mode {
                                        SessionMode::Standard => "Standard",
                                        SessionMode::HighPerformance => "HPS",
                                    }))
                                    .child(div().w(px(100.0)).child(p.note.clone()))
                            }))
                            .when(self.profiles.is_empty(), |el| {
                                el.child(
                                    div()
                                        .p(px(16.0))
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child("No saved connections yet. Enter a host below and click + Save."),
                                )
                            }),
                    ),
            )
            // Optional inline save form
            .when(self.show_add_dialog, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .pt(px(8.0))
                        .child(div().flex_1().child(Input::new(&self.name_input)))
                        .child(div().flex_1().child(Input::new(&self.note_input)))
                        .child(
                            Button::new("confirm-save-profile")
                                .primary()
                                .compact()
                                .label("Save")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_current_as_profile(window, cx);
                                })),
                        ),
                )
            })
            // Bottom Quick Connect panel (MiniVNC style)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().w(px(56.0)).text_sm().child("Host"))
                            .child(
                                div()
                                    .flex_1()
                                    .child(Input::new(&self.host_input).disabled(connecting)),
                            )
                            .child(div().w(px(40.0)).text_sm().child("Port"))
                            .child(
                                div()
                                    .w(px(80.0))
                                    .child(Input::new(&self.port_input).disabled(connecting)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().w(px(56.0)).text_sm().child("User"))
                            .child(
                                div()
                                    .flex_1()
                                    .child(Input::new(&self.user_input).disabled(connecting)),
                            )
                            .child(div().w(px(40.0)).text_sm().child("Pass"))
                            .child(
                                div()
                                    .flex_1()
                                    .child(Input::new(&self.pass_input).mask_toggle().disabled(connecting)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        Button::new("mode-standard")
                                            .ghost()
                                            .compact()
                                            .label(if self.mode == SessionMode::Standard {
                                                "Standard ✓"
                                            } else {
                                                "Standard"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.mode = SessionMode::Standard;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("mode-hps")
                                            .ghost()
                                            .compact()
                                            .label(if self.mode == SessionMode::HighPerformance {
                                                "High Performance ✓"
                                            } else {
                                                "High Performance"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.mode = SessionMode::HighPerformance;
                                                cx.notify();
                                            })),
                                    )
                                    .when(self.mode == SessionMode::HighPerformance, |el| {
                                        el.child(
                                            Button::new("launch-bitrate")
                                                .outline()
                                                .compact()
                                                .label(format!("Bitrate: {}", self.bitrate.label()))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.cycle_bitrate(cx);
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("launch-view-only")
                                            .ghost()
                                            .compact()
                                            .label(if self.view_only_pref {
                                                "View Only ✓"
                                            } else {
                                                "View Only"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.view_only_pref = !this.view_only_pref;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                Button::new("connect-btn")
                                    .primary()
                                    .label(if connecting { "Cancel" } else { "Connect" })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.connect_from_inputs(window, cx);
                                    })),
                            ),
                    ),
            )
            // MiniVNC bottom status strip
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(12.0))
                    .py(px(4.0))
                    .bg(match status {
                        StatusMessage::Ready(_) => accent_bar,
                        StatusMessage::Error(_) | StatusMessage::HpsFailed(_) => rgb(0xb91c1c),
                    })
                    .text_color(rgb(0xffffff))
                    .text_xs()
                    .child(match status {
                        StatusMessage::Ready(s) => s.clone(),
                        StatusMessage::Error(s) => s.clone(),
                        StatusMessage::HpsFailed(s) => s.clone(),
                    })
                    .when(matches!(status, StatusMessage::HpsFailed(_)), |el| {
                        el.child(
                            Button::new("use-standard-btn")
                                .outline()
                                .compact()
                                .label("Use Standard")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.use_standard_and_connect(window, cx);
                                })),
                        )
                    }),
            )
    }

    fn render_auth(
        &self,
        offered: &[AuthMode],
        selected: AuthMode,
        status: &Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(8.0))
            .p(px(24.0))
            .bg(theme.background)
            .text_color(theme.foreground)
            .when(offered.len() > 1, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .children(offered.iter().copied().enumerate().map(|(i, mode)| {
                            Button::new(("auth-choice", i))
                                .ghost()
                                .compact()
                                .label(if mode == selected {
                                    format!("{} ✓", mode.label())
                                } else {
                                    mode.label().to_owned()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let AppScreen::Auth {
                                        selected, status, ..
                                    } = &mut this.screen
                                    {
                                        *selected = mode;
                                        *status = None;
                                    }
                                    cx.notify();
                                }))
                        })),
                )
            })
            .when(selected == AuthMode::MacLogin, |el| {
                el.child(Input::new(&self.user_input).aria_label("Username"))
            })
            .when(selected != AuthMode::None, |el| {
                el.child(
                    Input::new(&self.pass_input)
                        .aria_label("Password")
                        .mask_toggle(),
                )
            })
            .when(selected == AuthMode::None, |el| {
                el.child(
                    div()
                        .text_sm()
                        .child("Unencrypted connection with no password."),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.danger)
                            .when_some(status.clone(), |el, msg| el.child(msg)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(
                                Button::new("auth-cancel")
                                    .outline()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.cancel_or_disconnect(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("auth-submit")
                                    .primary()
                                    .label(if selected == AuthMode::None {
                                        "Continue"
                                    } else {
                                        "Sign In"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_auth(window, cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_connected(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bounds = window.viewport_size();
        let total_w = f32::from(bounds.width);
        let total_h = f32::from(bounds.height);
        let dpr = window.scale_factor();

        let (
            full_screen,
            show_top_controls,
            show_shortcuts_menu,
            view_mode,
            clipboard_enabled,
            view_only,
            is_mac,
            encrypted,
            stats,
            frame_size,
        ) = match &self.screen {
            AppScreen::Connected {
                info,
                view_mode,
                full_screen,
                show_top_controls,
                show_shortcuts_menu,
                clipboard_enabled,
                view_only,
                stats,
                frame_size,
                ..
            } => (
                *full_screen,
                *show_top_controls,
                *show_shortcuts_menu,
                *view_mode,
                *clipboard_enabled,
                *view_only,
                info.auth_mode == AuthMode::MacLogin,
                info.encrypted,
                stats.clone(),
                *frame_size,
            ),
            _ => unreachable!(),
        };

        let toolbar_h = if full_screen { 0.0 } else { 36.0 };
        let status_h = if full_screen { 0.0 } else { 24.0 };
        let canvas_h = (total_h - toolbar_h - status_h).max(1.0);

        let (image, vp, cursor_draw) = match &mut self.screen {
            AppScreen::Connected {
                pan,
                frame_size,
                image,
                cursor,
                pointer_pos,
                last_viewport,
                ..
            } => {
                let vp = frame_size
                    .map(|sz| Viewport::compute(sz, total_w, canvas_h, dpr, view_mode, *pan));
                *last_viewport = vp;
                let cursor_draw = cursor.as_ref().zip(*pointer_pos).zip(vp).map(
                    |(((c, ri), (px_x, px_y)), vp)| {
                        let sx = vp.width / vp.source.width as f32;
                        let sy = vp.height / vp.source.height as f32;
                        let w = (f32::from(c.width) * sx).max(1.0);
                        let h = (f32::from(c.height) * sy).max(1.0);
                        let left = px_x - f32::from(c.hotspot_x) * sx;
                        let top = px_y - f32::from(c.hotspot_y) * sy;
                        (ri.clone(), left, top, w, h)
                    },
                );
                (image.clone(), vp, cursor_draw)
            }
            _ => unreachable!(),
        };

        let is_hps = self.mode == SessionMode::HighPerformance;
        let bitrate_text = if is_hps {
            format!(
                "Cap {} · Rx {} · Est {}",
                format_bps(stats.negotiated_cap_bps),
                format_bps(stats.measured_rx_bps),
                format_bps(stats.estimated_avail_bps),
            )
        } else {
            stats.encoding.to_owned()
        };

        let res_text = frame_size
            .map(|s| format!("{}×{}", s.width, s.height))
            .unwrap_or_else(|| "—".into());

        let toolbar_content = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(8.0))
            .h(px(36.0))
            .bg(rgb(0x1f2023))
            .border_b_1()
            .border_color(rgb(0x323439))
            .child(
                Button::new("tb-fullscreen")
                    .outline()
                    .compact()
                    .label(if full_screen { "Window" } else { "Full Screen" })
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.toggle_fullscreen();
                        if let AppScreen::Connected { full_screen, .. } = &mut this.screen {
                            *full_screen = !*full_screen;
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("tb-scale")
                    .outline()
                    .compact()
                    .label(view_mode.label())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Connected { view_mode, pan, .. } = &mut this.screen {
                            *view_mode = view_mode.next();
                            *pan = (0.0, 0.0);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("tb-shortcuts")
                    .outline()
                    .compact()
                    .label("Shortcuts ▾")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Connected {
                            show_shortcuts_menu,
                            ..
                        } = &mut this.screen
                        {
                            *show_shortcuts_menu = !*show_shortcuts_menu;
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("tb-clipboard")
                    .ghost()
                    .compact()
                    .label(if clipboard_enabled {
                        "Clipboard ✓"
                    } else {
                        "Clipboard"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Connected {
                            clipboard_enabled,
                            last_local_clipboard,
                            ..
                        } = &mut this.screen
                        {
                            *clipboard_enabled = !*clipboard_enabled;
                            let enabled = *clipboard_enabled;
                            if !enabled {
                                *last_local_clipboard = None;
                            }
                            if let Some(session) = &this.session {
                                session.send(ClientCommand::SetClipboardSharing(enabled));
                            }
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("tb-view-only")
                    .ghost()
                    .compact()
                    .label(if view_only { "View Only ✓" } else { "View Only" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Connected { view_only, .. } = &mut this.screen {
                            *view_only = !*view_only;
                            let enabled = *view_only;
                            if let Some(session) = &this.session {
                                session.send(ClientCommand::SetViewOnly(enabled));
                            }
                        }
                        cx.notify();
                    })),
            )
            .when(is_hps, |row| {
                row.child(
                    Button::new("tb-bitrate")
                        .outline()
                        .compact()
                        .label(format!(
                            "{} (Cap: {})",
                            self.bitrate.label(),
                            format_bps(stats.negotiated_cap_bps)
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cycle_bitrate(cx);
                        })),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("tb-reconnect")
                    .ghost()
                    .compact()
                    .label("Reconnect")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.reconnect(window, cx);
                    })),
            )
            .child(
                div()
                    .id("tb-disconnect")
                    .px(px(10.0))
                    .py(px(3.0))
                    .rounded_sm()
                    .bg(rgb(0xdc2626))
                    .text_color(rgb(0xffffff))
                    .text_xs()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.cancel_or_disconnect(window, cx);
                    }))
                    .child("Disconnect"),
            );

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x111214))
            .when(!full_screen, |el| el.child(toolbar_content))
            // Remote desktop canvas area
            .child(
                div()
                    .id("remote-canvas")
                    .track_focus(&self.canvas_focus)
                    .flex_1()
                    .w_full()
                    .relative()
                    .overflow_hidden()
                    .bg(rgb(0x0b0c0e))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            this.canvas_focus.focus(window, cx);
                            if let AppScreen::Connected {
                                show_shortcuts_menu,
                                ..
                            } = &mut this.screen
                            {
                                *show_shortcuts_menu = false;
                            }
                            let x = f32::from(ev.position.x);
                            let y = f32::from(ev.position.y) - toolbar_h;
                            if let AppScreen::Connected {
                                view_mode: ViewMode::ActualSize,
                                pan,
                                dragging_pan,
                                ..
                            } = &mut this.screen
                            {
                                if ev.modifiers.alt {
                                    *dragging_pan = Some((x, y, pan.0, pan.1));
                                    return;
                                }
                            }
                            if let AppScreen::Connected { held_buttons, .. } = &mut this.screen {
                                *held_buttons |= Self::button_mask(ev.button);
                            }
                            this.send_pointer(x, y, false);
                            cx.notify();
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, _| {
                            if let AppScreen::Connected { held_buttons, .. } = &mut this.screen {
                                *held_buttons |= Self::button_mask(ev.button);
                            }
                            this.send_pointer(
                                f32::from(ev.position.x),
                                f32::from(ev.position.y) - toolbar_h,
                                false,
                            );
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseUpEvent, _, _| {
                            if let AppScreen::Connected { dragging_pan, .. } = &mut this.screen {
                                if dragging_pan.take().is_some() {
                                    return;
                                }
                            }
                            if let AppScreen::Connected { held_buttons, .. } = &mut this.screen {
                                *held_buttons &= !Self::button_mask(ev.button);
                            }
                            this.send_pointer(
                                f32::from(ev.position.x),
                                f32::from(ev.position.y) - toolbar_h,
                                true,
                            );
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseUpEvent, _, _| {
                            if let AppScreen::Connected { held_buttons, .. } = &mut this.screen {
                                *held_buttons &= !Self::button_mask(ev.button);
                            }
                            this.send_pointer(
                                f32::from(ev.position.x),
                                f32::from(ev.position.y) - toolbar_h,
                                true,
                            );
                        }),
                    )
                    .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                        let x = f32::from(ev.position.x);
                        let raw_y = f32::from(ev.position.y);
                        let y = raw_y - toolbar_h;
                        let dragging = if let AppScreen::Connected {
                            dragging_pan,
                            pan,
                            held_buttons,
                            pointer_pos,
                            cursor,
                            show_top_controls,
                            ..
                        } = &mut this.screen
                        {
                            *pointer_pos = Some((x, y));
                            let near_top = raw_y <= 32.0;
                            if *show_top_controls != near_top {
                                *show_top_controls = near_top;
                                cx.notify();
                            }
                            if let Some((sx, sy, ox, oy)) = *dragging_pan {
                                *pan = (ox + (x - sx), oy + (y - sy));
                                cx.notify();
                                return;
                            }
                            if cursor.is_some() {
                                cx.notify();
                            }
                            *held_buttons != 0
                        } else {
                            false
                        };
                        this.send_pointer(x, y, dragging);
                    }))
                    .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                        let delta = ev.delta.pixel_delta(px(16.0));
                        if let AppScreen::Connected {
                            view_mode: ViewMode::ActualSize,
                            pan,
                            ..
                        } = &mut this.screen
                        {
                            if ev.modifiers.alt {
                                pan.0 += f32::from(delta.x);
                                pan.1 += f32::from(delta.y);
                                cx.notify();
                                return;
                            }
                        }
                        let dx = f32::from(delta.x);
                        let dy = f32::from(delta.y);
                        if dx != 0.0 || dy != 0.0 {
                            if let (
                                Some(session),
                                AppScreen::Connected {
                                    view_only: false,
                                    last_viewport: Some(vp),
                                    ..
                                },
                            ) = (&this.session, &this.screen)
                            {
                                if let Some((rx, ry)) = vp.to_remote(
                                    f32::from(ev.position.x),
                                    f32::from(ev.position.y) - toolbar_h,
                                    false,
                                ) {
                                    session.send(ClientCommand::Scroll {
                                        x: rx,
                                        y: ry,
                                        dx,
                                        dy,
                                    });
                                }
                            }
                        }
                    }))
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, _| {
                        if let (
                            Some(session),
                            AppScreen::Connected {
                                view_only: false,
                                info,
                                held_keys,
                                ..
                            },
                        ) = (&this.session, &mut this.screen)
                        {
                            let is_mac_peer = info.auth_mode == AuthMode::MacLogin;
                            if let Some(keysym) = key_name_to_keysym(
                                &ev.keystroke.key,
                                ev.keystroke.key_char.as_deref(),
                                is_mac_peer,
                            ) {
                                if !held_keys.contains(&keysym) {
                                    held_keys.push(keysym);
                                }
                                session.send(ClientCommand::Input(InputCommand::Key {
                                    keysym,
                                    down: true,
                                }));
                            }
                        }
                    }))
                    .on_key_up(cx.listener(|this, ev: &KeyUpEvent, _, _| {
                        if let (
                            Some(session),
                            AppScreen::Connected {
                                view_only: false,
                                info,
                                held_keys,
                                ..
                            },
                        ) = (&this.session, &mut this.screen)
                        {
                            let is_mac_peer = info.auth_mode == AuthMode::MacLogin;
                            if let Some(keysym) = key_name_to_keysym(
                                &ev.keystroke.key,
                                ev.keystroke.key_char.as_deref(),
                                is_mac_peer,
                            ) {
                                held_keys.retain(|&k| k != keysym);
                                session.send(ClientCommand::Input(InputCommand::Key {
                                    keysym,
                                    down: false,
                                }));
                            }
                        }
                    }))
                    .when_some(image.zip(vp), |el, (img_src, vp)| {
                        el.child(
                            div()
                                .absolute()
                                .left(px(vp.left))
                                .top(px(vp.top))
                                .w(px(vp.width))
                                .h(px(vp.height))
                                .child(img(img_src).size_full().object_fit(ObjectFit::Fill)),
                        )
                    })
                    .when_some(cursor_draw, |el, (cur_img, left, top, w, h)| {
                        el.child(
                            div()
                                .absolute()
                                .left(px(left))
                                .top(px(top))
                                .w(px(w))
                                .h(px(h))
                                .child(img(cur_img).size_full().object_fit(ObjectFit::Fill)),
                        )
                    })
                    // MiniVNC-style Shortcuts dropdown menu
                    .when(show_shortcuts_menu, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top(px(4.0))
                                .left(px(150.0))
                                .w(px(230.0))
                                .py(px(4.0))
                                .bg(rgb(0x232428))
                                .border_1()
                                .border_color(rgb(0x3f4147))
                                .rounded_md()
                                .flex()
                                .flex_col()
                                .children(MacShortcut::ALL.iter().copied().enumerate().map(
                                    |(idx, sc)| {
                                        div()
                                            .id(("shortcut-item", idx))
                                            .px(px(12.0))
                                            .py(px(5.0))
                                            .text_xs()
                                            .text_color(rgb(0xf4f4f5))
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(session) = &this.session {
                                                    session.send(ClientCommand::SendShortcut(sc));
                                                }
                                                if let AppScreen::Connected {
                                                    show_shortcuts_menu,
                                                    ..
                                                } = &mut this.screen
                                                {
                                                    *show_shortcuts_menu = false;
                                                }
                                                cx.notify();
                                            }))
                                            .child(sc.label())
                                    },
                                )),
                        )
                    })
                    // Floating exit/control bar when in Full Screen
                    .when(full_screen && show_top_controls, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top(px(8.0))
                                .left(px(0.0))
                                .right(px(0.0))
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .px(px(10.0))
                                        .py(px(4.0))
                                        .rounded_md()
                                        .bg(rgb(0x1f2023))
                                        .border_1()
                                        .border_color(rgb(0x3f4147))
                                        .child(
                                            Button::new("fs-exit")
                                                .outline()
                                                .compact()
                                                .label("Exit Full Screen (F11)")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    window.toggle_fullscreen();
                                                    if let AppScreen::Connected {
                                                        full_screen, ..
                                                    } = &mut this.screen
                                                    {
                                                        *full_screen = false;
                                                    }
                                                    cx.notify();
                                                })),
                                        )
                                        .when(is_hps, |row| {
                                            row.child(
                                                Button::new("fs-bitrate")
                                                    .outline()
                                                    .compact()
                                                    .label(format!(
                                                        "{} (Cap: {})",
                                                        self.bitrate.label(),
                                                        format_bps(stats.negotiated_cap_bps)
                                                    ))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cycle_bitrate(cx);
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("fs-disconnect")
                                                .outline()
                                                .compact()
                                                .label("Disconnect")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.cancel_or_disconnect(window, cx);
                                                })),
                                        ),
                                ),
                        )
                    }),
            )
            // MiniVNC-style bottom status bar (windowed mode)
            .when(!full_screen, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .h(px(24.0))
                        .px(px(10.0))
                        .bg(rgb(0x1a1b1e))
                        .border_t_1()
                        .border_color(rgb(0x2c2e33))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "Connected to {}{}{}",
                            self.active_host,
                            if !encrypted { " · Unencrypted" } else { "" },
                            if view_only { " · View Only" } else { "" },
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .child(format!("{res_text}"))
                                .child(format!("{} {}", stats.encoding, bitrate_text))
                                .when(stats.fps > 0, |r| r.child(format!("{} fps", stats.fps)))
                                .when(is_mac, |r| r.child("Mac"))
                                .child(div().text_color(rgb(0x22c55e)).child("● Connected")),
                        ),
                )
            })
    }
}

impl Render for CarumCarviApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !window.is_window_active() {
            self.release_all_input();
        }
        let body = match &self.screen {
            AppScreen::Launch { connecting, status } => {
                self.render_launch(*connecting, status, cx).into_any_element()
            }
            AppScreen::Auth {
                offered,
                selected,
                status,
            } => self
                .render_auth(offered, *selected, status, cx)
                .into_any_element(),
            AppScreen::Connected { .. } => self.render_connected(window, cx).into_any_element(),
        };

        div()
            .size_full()
            .on_action(cx.listener(|this, _: &CancelAction, window, cx| {
                if matches!(this.screen, AppScreen::Launch { connecting: true, .. })
                    || matches!(this.screen, AppScreen::Auth { .. })
                {
                    this.cancel_or_disconnect(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SetStandard, _, cx| {
                this.mode = SessionMode::Standard;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SetHighPerformance, _, cx| {
                this.mode = SessionMode::HighPerformance;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ViewFit, _, cx| {
                if let AppScreen::Connected { view_mode, pan, .. } = &mut this.screen {
                    *view_mode = ViewMode::Fit;
                    *pan = (0.0, 0.0);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ViewActualSize, _, cx| {
                if let AppScreen::Connected { view_mode, pan, .. } = &mut this.screen {
                    *view_mode = ViewMode::ActualSize;
                    *pan = (0.0, 0.0);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ViewStretch, _, cx| {
                if let AppScreen::Connected { view_mode, pan, .. } = &mut this.screen {
                    *view_mode = ViewMode::Stretch;
                    *pan = (0.0, 0.0);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleFullScreen, window, cx| {
                window.toggle_fullscreen();
                if let AppScreen::Connected { full_screen, .. } = &mut this.screen {
                    *full_screen = !*full_screen;
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ExitFullScreen, window, cx| {
                if let AppScreen::Connected {
                    full_screen: true, ..
                } = &mut this.screen
                {
                    window.toggle_fullscreen();
                    if let AppScreen::Connected { full_screen, .. } = &mut this.screen {
                        *full_screen = false;
                    }
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleClipboard, _, cx| {
                if let AppScreen::Connected {
                    clipboard_enabled,
                    last_local_clipboard,
                    ..
                } = &mut this.screen
                {
                    *clipboard_enabled = !*clipboard_enabled;
                    let enabled = *clipboard_enabled;
                    if !enabled {
                        *last_local_clipboard = None;
                    }
                    if let Some(session) = &this.session {
                        session.send(ClientCommand::SetClipboardSharing(enabled));
                    }
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleViewOnly, _, cx| {
                if let AppScreen::Connected { view_only, .. } = &mut this.screen {
                    *view_only = !*view_only;
                    let enabled = *view_only;
                    if let Some(session) = &this.session {
                        session.send(ClientCommand::SetViewOnly(enabled));
                    }
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SendCommandTab, _, _| {
                if let Some(session) = &this.session {
                    session.send(ClientCommand::SendCommandTab);
                }
            }))
            .on_action(cx.listener(|this, _: &Reconnect, window, cx| {
                this.reconnect(window, cx);
            }))
            .on_action(cx.listener(|this, _: &Disconnect, window, cx| {
                this.cancel_or_disconnect(window, cx);
            }))
            .child(body)
    }
}

fn main() {
    let app = gpui_platform::application();
    app.run(move |cx: &mut App| {
        gpui_component::init(cx);
        // Dark macOS-coordinated theme matching MiniVNC.
        Theme::change(ThemeMode::Dark, None, cx);

        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.bind_keys([
            KeyBinding::new("escape", CancelAction, None),
            KeyBinding::new("f11", ToggleFullScreen, None),
            KeyBinding::new("alt-enter", ToggleFullScreen, None),
            KeyBinding::new("ctrl-alt-f", ToggleFullScreen, None),
            KeyBinding::new("ctrl-alt-w", ExitFullScreen, None),
            KeyBinding::new("ctrl-alt-d", Disconnect, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        ]);

        cx.set_menus(vec![
            Menu {
                name: "CarumCarvi".into(),
                disabled: false,
                items: vec![MenuItem::action("Quit CarumCarvi", Quit)],
            },
            Menu {
                name: "Session".into(),
                disabled: false,
                items: vec![
                    MenuItem::action("Standard", SetStandard),
                    MenuItem::action("High Performance", SetHighPerformance),
                    MenuItem::separator(),
                    MenuItem::action("Fit", ViewFit),
                    MenuItem::action("Actual Size", ViewActualSize),
                    MenuItem::action("Stretch", ViewStretch),
                    MenuItem::action("Full Screen", ToggleFullScreen),
                    MenuItem::separator(),
                    MenuItem::action("Share Clipboard", ToggleClipboard),
                    MenuItem::action("View Only", ToggleViewOnly),
                    MenuItem::action("Send Command–Tab", SendCommandTab),
                    MenuItem::separator(),
                    MenuItem::action("Reconnect", Reconnect),
                    MenuItem::action("Disconnect", Disconnect),
                ],
            },
        ]);

        let bounds = Bounds::centered(None, size(px(640.0), px(460.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("CarumCarvi".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                let view = cx.new(|cx| CarumCarviApp::new(window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .detach();
    });
}
