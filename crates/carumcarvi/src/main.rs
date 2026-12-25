use std::{
    sync::Arc,
    time::Duration,
};

use carumcarvi_session::{
    AuthMode, ClientCommand, Credentials, CursorImage, Endpoint, ErrorKind, Extent, InputCommand,
    ServerInfo, SessionEvent, SessionHandle, SessionMode, ViewMode, Viewport, key_name_to_keysym,
    load_last_endpoint,
};
use gpui::{
    App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyBinding, KeyDownEvent, KeyUpEvent, Menu, MenuItem, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement, Render, RenderImage,
    ScrollEvent, SharedString, Styled, StyledImage, Subscription, Window, WindowBounds,
    WindowOptions, actions, div, img, prelude::FluentBuilder, px, size,
};
use gpui_component::{
    ActiveTheme, Root, Theme,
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
        ToggleFullScreen,
        ToggleClipboard,
        SendCommandTab,
        Disconnect,
        Quit,
    ]
);

#[derive(Clone, Debug, PartialEq, Eq)]
enum StatusMessage {
    Text(SharedString),
    HpsFailed(SharedString),
}

/// GPUI `RenderImage` requires BGRA8 pixel order (see `gpui::assets::RenderImage`).
/// Swaps R and B in place with zero extra allocation.
fn rgba_to_bgra_render_image(width: u32, height: u32, mut pixels: Vec<u8>) -> Option<Arc<RenderImage>> {
    for px in pixels.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let img = RgbaImage::from_raw(width, height, pixels)?;
    Some(Arc::new(RenderImage::new(smallvec![ImageFrame::new(img)])))
}

enum AppScreen {
    Launch {
        connecting: bool,
        status: Option<StatusMessage>,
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
        clipboard_enabled: bool,
        frame_size: Option<Extent>,
        image: Option<Arc<RenderImage>>,
        cursor: Option<(CursorImage, Arc<RenderImage>)>,
        pointer_pos: Option<(f32, f32)>,
        held_buttons: u8,
        held_keys: Vec<u32>,
        last_local_clipboard: Option<String>,
        last_viewport: Option<Viewport>,
        last_canvas_size: (f32, f32),
    },
}

struct CarumCarviApp {
    mode: SessionMode,
    active_host: String,
    screen: AppScreen,
    session: Option<SessionHandle>,
    host_input: Entity<InputState>,
    user_input: Entity<InputState>,
    pass_input: Entity<InputState>,
    canvas_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
    _poller: Option<gpui::Task<()>>,
}

impl CarumCarviApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let last_host = load_last_endpoint().unwrap_or_default();
        let host_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("Host");
            if !last_host.is_empty() {
                state.set_value(last_host.clone(), window, cx);
                state.select_all(window, cx);
            }
            state
        });
        let user_input = cx.new(|cx| InputState::new(window, cx).placeholder("Username"));
        let pass_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Password")
                .masked(true)
        });

        let sub_host = cx.subscribe_in(
            &host_input,
            window,
            |this, _state, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.connect(window, cx);
                }
            },
        );
        let sub_user = cx.subscribe_in(
            &user_input,
            window,
            |this, _state, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_auth(window, cx);
                }
            },
        );
        let sub_pass = cx.subscribe_in(
            &pass_input,
            window,
            |this, _state, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_auth(window, cx);
                }
            },
        );

        let canvas_focus = cx.focus_handle();
        let host_focus = host_input.read(cx).focus_handle(cx);
        window.focus(&host_focus, cx);

        Self {
            mode: SessionMode::Standard,
            active_host: last_host,
            screen: AppScreen::Launch {
                connecting: false,
                status: None,
            },
            session: None,
            host_input,
            user_input,
            pass_input,
            canvas_focus,
            _subscriptions: vec![sub_host, sub_user, sub_pass],
            _poller: None,
        }
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.screen, AppScreen::Launch { connecting: true, .. }) {
            self.cancel_or_disconnect(window, cx);
            return;
        }
        let raw = self.host_input.read(cx).value().to_string();
        let endpoint = match Endpoint::parse(&raw) {
            Ok(ep) => ep,
            Err(err) => {
                self.screen = AppScreen::Launch {
                    connecting: false,
                    status: Some(StatusMessage::Text(err.label().into())),
                };
                cx.notify();
                return;
            }
        };

        self.active_host = endpoint.to_string();
        self.session = Some(SessionHandle::start(endpoint, self.mode));
        self.screen = AppScreen::Launch {
            connecting: true,
            status: None,
        };
        self.start_polling(window, cx);
        cx.notify();
    }

    fn use_standard_and_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = SessionMode::Standard;
        self.screen = AppScreen::Launch {
            connecting: false,
            status: None,
        };
        self.connect(window, cx);
    }

    fn cancel_or_disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = self.session.take() {
            session.cancel();
        }
        self._poller = None;
        self.pass_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.user_input.update(cx, |s, cx| s.set_value("", window, cx));
        window.set_window_title("CarumCarvi");
        self.screen = AppScreen::Launch {
            connecting: false,
            status: None,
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
                status: None,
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
                                    status: None,
                                };
                            }
                            SessionEvent::AuthRequired { offered, selected } => {
                                app.screen = AppScreen::Auth {
                                    offered,
                                    selected,
                                    status: None,
                                };
                            }
                            SessionEvent::Connected(info) => {
                                let title = app.active_host.clone();
                                let _ = weak_window.update(cx, |_, window, _| {
                                    window.set_window_title(&title);
                                    let size_w = (info.size.width as f32).clamp(640.0, 1440.0);
                                    let size_h = (info.size.height as f32).clamp(400.0, 900.0);
                                    window.resize(size(px(size_w), px(size_h)));
                                });
                                app.screen = AppScreen::Connected {
                                    info,
                                    view_mode: ViewMode::Fit,
                                    pan: (0.0, 0.0),
                                    dragging_pan: None,
                                    full_screen: false,
                                    show_top_controls: false,
                                    clipboard_enabled: false,
                                    frame_size: None,
                                    image: None,
                                    cursor: None,
                                    pointer_pos: None,
                                    held_buttons: 0,
                                    held_keys: Vec::new(),
                                    last_local_clipboard: None,
                                    last_viewport: None,
                                    last_canvas_size: (1.0, 1.0),
                                };
                                let focus = app.canvas_focus.clone();
                                let _ = weak_window.update(cx, |_, window, cx| {
                                    window.focus(&focus, cx);
                                });
                            }
                            SessionEvent::Frame(fb) => {
                                // Coalesce bursts: keep only the newest frame for UI upload.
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
                                let label: SharedString = error.label().into();
                                let msg = if mode == SessionMode::HighPerformance
                                    || *error.kind() == ErrorKind::HpsUnavailable
                                {
                                    StatusMessage::HpsFailed(label)
                                } else {
                                    StatusMessage::Text(label)
                                };
                                let _ = weak_window.update(cx, |_, window, _| {
                                    window.set_window_title("CarumCarvi");
                                });
                                app.screen = AppScreen::Launch {
                                    connecting: false,
                                    status: Some(msg),
                                };
                                return false;
                            }
                            SessionEvent::Disconnected => {
                                app.session = None;
                                let _ = weak_window.update(cx, |_, window, _| {
                                    window.set_window_title("CarumCarvi");
                                });
                                app.screen = AppScreen::Launch {
                                    connecting: false,
                                    status: None,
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

                    // Poll local OS clipboard when opt-in sharing is active (every ~250 ms).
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
        if let (Some(session), AppScreen::Connected { held_buttons, held_keys, .. }) =
            (&self.session, &mut self.screen)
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

    fn render_launch(&self, connecting: bool, status: &Option<StatusMessage>, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(8.0))
            .p(px(16.0))
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.host_input).aria_label("Host").disabled(connecting)),
                    )
                    .child(
                        Button::new("connect-btn")
                            .primary()
                            .label(if connecting { "Cancel" } else { "Connect" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.connect(window, cx);
                            })),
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
                            .gap(px(8.0))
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
                            ),
                    )
                    .when_some(status.clone(), |el, st| match st {
                        StatusMessage::Text(text) => el.child(
                            div()
                                .text_sm()
                                .text_color(theme.danger)
                                .child(text),
                        ),
                        StatusMessage::HpsFailed(text) => el.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(div().text_sm().text_color(theme.danger).child(text))
                                .child(
                                    Button::new("use-standard-btn")
                                        .outline()
                                        .compact()
                                        .label("Use Standard")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.use_standard_and_connect(window, cx);
                                        })),
                                ),
                        ),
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
            .p(px(16.0))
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
                                    if let AppScreen::Auth { selected, status, .. } = &mut this.screen {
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
        let cw = f32::from(bounds.width);
        let ch = f32::from(bounds.height);
        let dpr = window.scale_factor();

        let (
            image,
            vp,
            cursor_draw,
            full_screen,
            show_top_controls,
            is_actual_size,
            clipboard_enabled,
            is_mac,
            encrypted,
        ) = match &mut self.screen {
            AppScreen::Connected {
                info,
                view_mode,
                pan,
                full_screen,
                show_top_controls,
                clipboard_enabled,
                frame_size,
                image,
                cursor,
                pointer_pos,
                last_viewport,
                last_canvas_size,
                ..
            } => {
                *last_canvas_size = (cw, ch);
                let vp = frame_size
                    .map(|size| Viewport::compute(size, cw, ch, dpr, *view_mode, *pan));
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
                (
                    image.clone(),
                    vp,
                    cursor_draw,
                    *full_screen,
                    *show_top_controls,
                    *view_mode == ViewMode::ActualSize,
                    *clipboard_enabled,
                    info.auth_mode == AuthMode::MacLogin,
                    info.encrypted,
                )
            }
            _ => unreachable!(),
        };

        div()
            .id("remote-canvas")
            .track_focus(&self.canvas_focus)
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(theme.background)
            .on_mouse_down(MouseButton::Left, cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                this.canvas_focus.focus(window, cx);
                let x = f32::from(ev.position.x);
                let y = f32::from(ev.position.y);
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
            }))
            .on_mouse_down(MouseButton::Right, cx.listener(|this, ev: &MouseDownEvent, _, _| {
                if let AppScreen::Connected { held_buttons, .. } = &mut this.screen {
                    *held_buttons |= Self::button_mask(ev.button);
                }
                this.send_pointer(f32::from(ev.position.x), f32::from(ev.position.y), false);
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, ev: &MouseUpEvent, _, _| {
                if let AppScreen::Connected { dragging_pan, .. } = &mut this.screen {
                    if dragging_pan.take().is_some() {
                        return;
                    }
                }
                if let AppScreen::Connected { held_buttons, .. } = &mut this.screen {
                    *held_buttons &= !Self::button_mask(ev.button);
                }
                this.send_pointer(f32::from(ev.position.x), f32::from(ev.position.y), true);
            }))
            .on_mouse_up(MouseButton::Right, cx.listener(|this, ev: &MouseUpEvent, _, _| {
                if let AppScreen::Connected { held_buttons, .. } = &mut this.screen {
                    *held_buttons &= !Self::button_mask(ev.button);
                }
                this.send_pointer(f32::from(ev.position.x), f32::from(ev.position.y), true);
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                let x = f32::from(ev.position.x);
                let y = f32::from(ev.position.y);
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
                    let near_top = y <= 40.0;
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
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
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
                            last_viewport: Some(vp),
                            ..
                        },
                    ) = (&this.session, &this.screen)
                    {
                        if let Some((rx, ry)) =
                            vp.to_remote(f32::from(ev.position.x), f32::from(ev.position.y), false)
                        {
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
                if let (Some(session), AppScreen::Connected { info, held_keys, .. }) =
                    (&this.session, &mut this.screen)
                {
                    let is_mac = info.auth_mode == AuthMode::MacLogin;
                    if let Some(keysym) = key_name_to_keysym(
                        &ev.keystroke.key,
                        ev.keystroke.key_char.as_deref(),
                        is_mac,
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
                if let (Some(session), AppScreen::Connected { info, held_keys, .. }) =
                    (&this.session, &mut this.screen)
                {
                    let is_mac = info.auth_mode == AuthMode::MacLogin;
                    if let Some(keysym) = key_name_to_keysym(
                        &ev.keystroke.key,
                        ev.keystroke.key_char.as_deref(),
                        is_mac,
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
            .when(!encrypted, |el| {
                el.child(
                    div()
                        .absolute()
                        .bottom(px(8.0))
                        .right(px(8.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .bg(theme.background)
                        .text_color(theme.muted_foreground)
                        .text_xs()
                        .child("Unencrypted"),
                )
            })
            .when(show_top_controls || full_screen, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(6.0))
                        .left(px(0.0))
                        .right(px(0.0))
                        .flex()
                        .justify_center()
                        .when(show_top_controls, |bar| {
                            bar.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .px(px(6.0))
                                    .py(px(4.0))
                                    .bg(theme.background)
                                    .border_1()
                                    .border_color(theme.border)
                                    .rounded_md()
                                    .child(
                                        Button::new("top-fit-toggle")
                                            .ghost()
                                            .compact()
                                            .label(if is_actual_size { "Fit" } else { "Actual Size" })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Connected {
                                                    view_mode, pan, ..
                                                } = &mut this.screen
                                                {
                                                    *view_mode = if *view_mode == ViewMode::Fit {
                                                        ViewMode::ActualSize
                                                    } else {
                                                        ViewMode::Fit
                                                    };
                                                    *pan = (0.0, 0.0);
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("top-clipboard-toggle")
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
                                                        session.send(
                                                            ClientCommand::SetClipboardSharing(
                                                                enabled,
                                                            ),
                                                        );
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .when(is_mac, |row| {
                                        row.child(
                                            Button::new("top-cmd-tab")
                                                .ghost()
                                                .compact()
                                                .label("Cmd–Tab")
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    if let Some(session) = &this.session {
                                                        session
                                                            .send(ClientCommand::SendCommandTab);
                                                    }
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("top-fullscreen")
                                            .ghost()
                                            .compact()
                                            .label(if full_screen {
                                                "Exit Full Screen"
                                            } else {
                                                "Full Screen"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                window.toggle_fullscreen();
                                                if let AppScreen::Connected {
                                                    full_screen, ..
                                                } = &mut this.screen
                                                {
                                                    *full_screen = !*full_screen;
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("top-disconnect")
                                            .ghost()
                                            .compact()
                                            .label("Disconnect")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.cancel_or_disconnect(window, cx);
                                            })),
                                    ),
                            )
                        })
                        .when(!show_top_controls && full_screen, |bar| {
                            bar.child(
                                Button::new("exit-fullscreen-pill")
                                    .outline()
                                    .compact()
                                    .label("Exit Full Screen (F11)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        window.toggle_fullscreen();
                                        if let AppScreen::Connected { full_screen, .. } =
                                            &mut this.screen
                                        {
                                            *full_screen = false;
                                        }
                                        cx.notify();
                                    })),
                            )
                        }),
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
            .on_action(cx.listener(|this, _: &ToggleFullScreen, window, cx| {
                window.toggle_fullscreen();
                if let AppScreen::Connected { full_screen, .. } = &mut this.screen {
                    *full_screen = !*full_screen;
                }
                cx.notify();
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
            .on_action(cx.listener(|this, _: &SendCommandTab, _, _| {
                if let Some(session) = &this.session {
                    session.send(ClientCommand::SendCommandTab);
                }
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
        Theme::sync_system_appearance(None, cx);

        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.bind_keys([
            KeyBinding::new("escape", CancelAction, None),
            KeyBinding::new("f11", ToggleFullScreen, None),
            KeyBinding::new("alt-enter", ToggleFullScreen, None),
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
                    MenuItem::action("Full Screen", ToggleFullScreen),
                    MenuItem::separator(),
                    MenuItem::action("Share Clipboard", ToggleClipboard),
                    MenuItem::action("Send Command–Tab", SendCommandTab),
                    MenuItem::separator(),
                    MenuItem::action("Disconnect", Disconnect),
                ],
            },
        ]);

        let bounds = Bounds::centered(None, size(px(440.0), px(160.0)), cx);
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
