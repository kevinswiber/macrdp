//! Per-connection RDPEI adapter. The input mutex serializes gesture transitions,
//! cancellation and event posting with the ordinary keyboard and mouse paths.
use super::super::touch::{Action, Display, Gesture, Velocity};
use super::super::{lock_inner, MacInputHandler};
use super::{mark_input_activity, CGMouseButton, Inner};
use ironrdp_server::{
    CsReadyPdu, DismissHoveringTouchContactPdu, RdpeiHandler, RdpeiServer, RdpeiServerFactory,
    ServerEvent, ServerEventSender, TouchEventPdu,
};
use objc2::rc::autoreleasepool;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(in crate::input) struct Factory {
    pub(in crate::input) input: MacInputHandler,
    pub(in crate::input) overview: Option<crate::h264::OverviewHint>,
}

impl ServerEventSender for Factory {
    fn set_sender(&mut self, _: tokio::sync::mpsc::UnboundedSender<ServerEvent>) {}
}

impl RdpeiServerFactory for Factory {
    fn build_server(&self) -> RdpeiServer {
        RdpeiServer::new(Box::new(Channel {
            input: self.input.clone(),
            overview: self.overview.clone(),
            owner: Arc::new(()),
            start: Instant::now(),
        }))
    }
}

struct Channel {
    input: MacInputHandler,
    overview: Option<crate::h264::OverviewHint>,
    owner: Arc<()>,
    start: Instant,
}

pub(super) struct Session {
    owner: Arc<()>,
    display: Display,
    gesture: Gesture,
    // Replacing this token invalidates any sleeping momentum task. Check it
    // under the same lock as the post so cancellation cannot race a late tick.
    coast: Option<Arc<()>>,
    peak_contacts: usize,
    seen_pan: bool,
    last_mission_control: Option<Instant>,
}

impl Channel {
    fn owns(&self, inner: &Inner) -> bool {
        inner
            .touch
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(&t.owner, &self.owner))
    }
}

impl RdpeiHandler for Channel {
    fn cs_ready(&mut self, pdu: CsReadyPdu) {
        autoreleasepool(|_| {
            let mut inner = lock_inner(&self.input.inner);
            inner.cancel_touch();
            inner.touch = Some(Box::new(Session {
                owner: self.owner.clone(),
                display: self.input.display(&mut inner),
                gesture: Gesture::default(),
                coast: None,
                peak_contacts: 0,
                seen_pan: false,
                last_mission_control: None,
            }));
        });
        tracing::info!(contacts = pdu.max_touch_contacts, version = ?pdu.protocol_version, "RDPEI touch channel ready");
    }

    fn touch(&mut self, pdu: TouchEventPdu) {
        if pdu.frames.is_empty() {
            return;
        }
        autoreleasepool(|_| {
            let mut inner = lock_inner(&self.input.inner);
            if !self.owns(&inner) || inner.awaiting_display() {
                return;
            }
            if let Some(taps) = &inner.taps {
                taps.cancel();
            }
            inner.tap_down = None;
            mark_input_activity();
            inner.resync_modifiers_if_stale();
            let display = self.input.display(&mut inner);
            let mut session = inner.touch.take().expect("owner checked under input lock");
            session.coast = None;
            if display != session.display {
                if session.gesture.cancel() == Action::Release {
                    inner.button(CGMouseButton::Left, false);
                }
                session.display = display;
            }
            // Respect the timing within a batched PDU. The first offset is zero.
            let age = pdu.frames.iter().skip(1).fold(Duration::ZERO, |sum, f| {
                sum.saturating_add(Duration::from_micros(f.frame_offset))
            });
            let mut time = self.start.elapsed().saturating_sub(age);
            for (i, frame) in pdu.frames.iter().enumerate() {
                if i > 0 {
                    time = time.saturating_add(Duration::from_micros(frame.frame_offset));
                }
                // Don't let a touch steal a button owned by a real mouse.
                if inner.right_down
                    || inner.middle_down
                    || inner.back_down
                    || inner.forward_down
                    || (inner.left_down && !session.gesture.dragging())
                {
                    session.gesture.cancel();
                    break;
                }
                session.coast = None;
                let action = session.gesture.frame(frame, display, time);
                // CS_READY gives a ceiling, not the number of fingers the
                // client actually forwards. No positions, IDs or device guesses.
                let count = session.gesture.contact_count().min(4);
                if count > session.peak_contacts {
                    session.peak_contacts = count;
                    tracing::info!(
                        at_least = count,
                        "RDPEI simultaneous touch contacts observed"
                    );
                }
                match action {
                    Action::None => (),
                    Action::Click { at, right } => {
                        self.input.record_touch_click();
                        let button = if right {
                            CGMouseButton::Right
                        } else {
                            CGMouseButton::Left
                        };
                        inner.post_move(at.0, at.1);
                        inner.button(button, true);
                        inner.button(button, false);
                    }
                    Action::BeginDrag { at, to } => {
                        self.input.record_touch_click();
                        inner.post_move(at.0, at.1);
                        inner.button(CGMouseButton::Left, true);
                        inner.post_move(to.0, to.1);
                    }
                    Action::Drag(to) => inner.post_move(to.0, to.1),
                    Action::Release => {
                        inner.button(CGMouseButton::Left, false);
                    }
                    Action::MissionControl => {
                        // Do not toggle twice on a burst of batched input. As
                        // with the Dock, verify the current panel after a resize.
                        inner.cached_bounds = None;
                        if !inner.mods.any_held()
                            && self.input.display(&mut inner) == display
                            && session
                                .last_mission_control
                                .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
                        {
                            session.last_mission_control = Some(Instant::now());
                            super::mission_control::open("RDPEI", self.overview.as_ref());
                        }
                    }
                    Action::BringWindow => {
                        tracing::info!("RDPEI recognized top tap");
                        if let Some(id) = inner.target_display_id.filter(|_| !inner.mods.any_held())
                        {
                            super::focused_window::request(
                                id,
                                display.bounds,
                                inner.selection.clone(),
                            );
                        } else {
                            tracing::info!("RDPEI skipped window move without a virtual display or with a modifier held");
                        }
                    }
                    Action::RevealDock((x, y)) => {
                        // A resize or panel mode change can move the edge
                        // inside the bounds cache TTL. Recheck before hovering.
                        if !inner.mods.any_held() {
                            inner.cached_bounds = None;
                            if self.input.display(&mut inner) == display {
                                inner.post_move(x, y);
                                tracing::debug!("RDPEI sent bottom-edge hover");
                            }
                        }
                    }
                    Action::Scroll { start, delta } => {
                        if let Some(at) = start {
                            if !session.seen_pan {
                                tracing::info!("RDPEI recognized first scroll");
                                session.seen_pan = true;
                            }
                            inner.post_move(at.0, at.1);
                        }
                        inner.touch_scroll(delta);
                    }
                    Action::Coast(velocity) if !inner.mods.any_held() => {
                        let token = Arc::new(());
                        session.coast = Some(token.clone());
                        self.input.coast(velocity, token, display);
                    }
                    Action::Coast(_) => (),
                    Action::ZoomIn | Action::ZoomOut => inner.touch_zoom(action == Action::ZoomIn),
                }
            }
            inner.touch = Some(session);
        });
    }

    fn dismiss_hovering(&mut self, _: DismissHoveringTouchContactPdu) {
        autoreleasepool(|_| {
            let mut inner = lock_inner(&self.input.inner);
            if self.owns(&inner) {
                inner.cancel_touch();
            }
        });
    }

    fn close(&mut self) {
        autoreleasepool(|_| {
            let mut inner = lock_inner(&self.input.inner);
            if self.owns(&inner) {
                inner.cancel_touch();
                inner.touch = None;
            }
        });
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.close();
    }
}

impl MacInputHandler {
    fn display(&self, inner: &mut Inner) -> Display {
        Display {
            viewport: self.desktop_size.viewport(),
            desktop: self.desktop_size.get(),
            bounds: inner.target_bounds(),
            letterbox: self.desktop_size.letterbox(),
            mirror: inner.target_display_id.is_none(),
        }
    }

    fn record_touch_click(&self) {
        if let Some(sig) = &self.click_signal {
            sig.record_click();
        }
    }

    fn coast(&self, mut velocity: Velocity, token: Arc<()>, display: Display) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let input = self.clone();
        let start = Instant::now();
        runtime.spawn(async move {
            while let Some(delta) = velocity.tick() {
                tokio::time::sleep(Duration::from_millis(16)).await;
                let posted = autoreleasepool(|_| {
                    let mut inner = lock_inner(&input.inner);
                    let current = inner.touch.as_ref().and_then(|s| s.coast.as_ref());
                    if !current.is_some_and(|t| Arc::ptr_eq(t, &token))
                        || start.elapsed() > Duration::from_millis(450)
                        || input.display(&mut inner) != display
                    {
                        return false;
                    }
                    inner.touch_scroll(delta);
                    true
                });
                if !posted {
                    break;
                }
            }
        });
    }
}

impl Inner {
    pub(super) fn cancel_touch(&mut self) {
        if let Some(session) = &mut self.touch {
            session.coast = None;
            if session.gesture.cancel() == Action::Release {
                self.button(CGMouseButton::Left, false);
            }
        }
    }

    fn touch_scroll(&self, (dx, dy): (i32, i32)) {
        // Unlike wheel input, these are already distances in Mac points.
        self.post_scroll(dy, dx, true);
    }

    fn touch_zoom(&self, grow: bool) {
        // Discrete zoom shortcuts only in known viewers, never type into a
        // terminal or combine a shortcut with modifiers the user is holding.
        if self.mods.any_held() {
            return;
        }
        let app = super::ax_focused_application_pid().and_then(super::bundle_identifier_for_pid);
        if matches!(
            app.as_deref(),
            Some(
                "com.apple.Safari"
                    | "com.apple.Preview"
                    | "com.google.Chrome"
                    | "org.mozilla.firefox"
                    | "com.microsoft.edgemac"
            )
        ) {
            self.post_alt_as_cmd_tap(if grow { 0x18 } else { 0x1b });
        }
    }
}
