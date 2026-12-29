//! A Retina panel may fit inside the RDP surface without resampling.
//! Keep the physical mode for the authenticated connection, not the lifetime
//! of a capture stream (RDP also rebuilds streams during a resize).

type Size = (u16, u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Viewport {
    pub size: Size,
    pub left: u16,
    pub top: u16,
}

impl Viewport {
    fn fit((w, h): Size, size: Size) -> Option<Self> {
        let (cw, ch) = size;
        // At most 5% padding per side. Never crop, rotate or upscale.
        if w <= h
            || h == 0
            || cw > w
            || ch > h
            || u32::from(cw) * 10 < u32::from(w) * 9
            || u32::from(ch) * 10 < u32::from(h) * 9
        {
            return None;
        }
        Some(Self {
            size,
            left: (w - cw) / 2,
            top: (h - ch) / 2,
        })
    }

    pub fn local(self, x: u16, y: u16) -> Option<Size> {
        let (x, y) = (x.checked_sub(self.left)?, y.checked_sub(self.top)?);
        (x < self.size.0 && y < self.size.1).then_some((x, y))
    }

    pub fn client(self, x: u16, y: u16) -> Size {
        (
            self.left + x.min(self.size.0 - 1),
            self.top + y.min(self.size.1 - 1),
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Mode {
    screen: u32,
    id: i32,
    width: u32,
    height: u32,
    hz: f64,
}

impl Mode {
    fn viewport(self, desktop: Size) -> Option<Viewport> {
        Viewport::fit(
            desktop,
            (self.width.try_into().ok()?, self.height.try_into().ok()?),
        )
    }
}

fn choose(current: Mode, modes: &[Mode], desktop: Size) -> Option<Mode> {
    if current.viewport(desktop).is_some() {
        return Some(current);
    }
    modes
        .iter()
        .copied()
        .filter(|m| {
            m.screen == current.screen
                && (m.hz - current.hz).abs() < 0.01
                && m.viewport(desktop).is_some()
        })
        .max_by_key(|m| m.width * m.height)
}

#[cfg(all(target_os = "macos", not(test)))]
mod panel {
    use super::Mode;
    extern "C" {
        fn macrdp_panel_current(out: *mut Mode) -> bool;
        fn macrdp_panel_list(screen: u32, out: *mut Mode, capacity: usize) -> usize;
        fn macrdp_panel_change(from: *const Mode, to: *const Mode) -> i32;
    }

    pub fn current() -> Option<Mode> {
        let mut mode = Mode::default();
        // The shim copies scalar fields only, never a borrowed CF object.
        unsafe { macrdp_panel_current(&mut mode) }.then_some(mode)
    }

    pub fn select(original: Mode, desktop: super::Size) -> Option<Mode> {
        let mut modes = [Mode::default(); 256];
        let n = unsafe { macrdp_panel_list(original.screen, modes.as_mut_ptr(), modes.len()) };
        super::choose(original, &modes[..n], desktop)
    }

    pub fn change(from: Mode, to: Mode) -> bool {
        let error = unsafe { macrdp_panel_change(&from, &to) };
        if error != 0 {
            tracing::warn!(
                error,
                from = from.id,
                to = to.id,
                "Adaptive Mirror: Core Graphics declined mode change"
            );
            return false;
        }
        true
    }
}

#[cfg(target_os = "macos")]
mod session {
    use super::{panel, Mode, Size, Viewport};
    use ironrdp_server::{ConnectionHandler, ConnectionInfo, PostConnectionAction, ServerError};
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
        time::Duration,
    };

    #[derive(Default)]
    struct State {
        active: bool,
        generation: u64,
        lease: Option<(Mode, Mode)>,
        viewport: Option<Viewport>,
    }

    // Core Graphics can acknowledge a transaction before a mode read catches up.
    fn observed(target: Mode) -> bool {
        for _ in 0..10 {
            if panel::current() == Some(target) {
                return true;
            }
            #[cfg(not(test))]
            std::thread::sleep(Duration::from_millis(40));
        }
        panel::current() == Some(target)
    }

    impl State {
        fn restore(&mut self) {
            self.viewport = None;
            let Some((original, applied)) = self.lease else {
                return;
            };
            let Some(current) = panel::current() else {
                return;
            };
            if current != applied {
                // Someone changed the mode or restored it already.
                self.lease = None;
                return;
            }
            if panel::change(applied, original) && observed(original) {
                self.lease = None;
                tracing::info!(mode = original.id, "Adaptive Mirror: restored panel mode");
            }
        }
    }

    impl Drop for State {
        fn drop(&mut self) {
            self.restore();
        }
    }

    #[derive(Default, Clone)]
    pub(crate) struct Controller(Arc<Mutex<State>>);

    impl Controller {
        pub fn viewport(&self) -> Option<Viewport> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).viewport
        }

        pub fn prepare(&self, desktop: Size) -> Option<Viewport> {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if !s.active {
                return None;
            }
            s.viewport = None;
            let mut current = panel::current();
            if let Some((original, applied)) = s.lease {
                if current != Some(applied) {
                    s.active = false;
                    if current.is_some() {
                        s.lease = None;
                    }
                    tracing::info!(
                        "Adaptive Mirror: panel changed or unavailable, keeping current layout"
                    );
                    return None;
                }
                if let Some(v) = applied.viewport(desktop) {
                    s.viewport = Some(v);
                    return Some(v);
                }
                s.restore();
                current = panel::current();
                if s.lease.is_some() || current != Some(original) {
                    s.active = false;
                    return None;
                }
            }
            let original = current?;
            let target = panel::select(original, desktop)?;
            if target != original {
                if !panel::change(original, target) {
                    s.active = false;
                    return None;
                }
                s.lease = Some((original, target));
                if !observed(target) {
                    s.restore();
                    s.active = false;
                    return None;
                }
            }
            s.viewport = target.viewport(desktop);
            tracing::info!(mode=target.id, viewport=?s.viewport, "Adaptive Mirror: using native pixels");
            s.viewport
        }
    }

    impl ConnectionHandler for Controller {
        fn on_connection_info(&mut self, _: &ConnectionInfo) {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            s.generation = s.generation.wrapping_add(1);
            s.restore();
            s.active = s.lease.is_none();
        }

        fn on_disconnected(
            &mut self,
            _: SocketAddr,
            _: Duration,
            _: Option<&ServerError>,
        ) -> PostConnectionAction {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            s.active = false;
            s.restore();
            if s.lease.is_some() {
                tracing::warn!("Adaptive Mirror: panel restoration pending");
                #[cfg(not(test))]
                {
                    let generation = s.generation;
                    let state = Arc::downgrade(&self.0);
                    std::thread::spawn(move || {
                        for delay in [250, 750, 2000, 5000, 15000] {
                            std::thread::sleep(Duration::from_millis(delay));
                            let Some(state) = state.upgrade() else {
                                return;
                            };
                            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                            if s.generation != generation || s.active {
                                return;
                            }
                            s.restore();
                            if s.lease.is_none() {
                                return;
                            }
                        }
                        tracing::warn!(
                            "Adaptive Mirror: will recheck the panel before the next connection"
                        );
                    });
                }
            }
            PostConnectionAction::Continue
        }
    }
}
#[cfg(target_os = "macos")]
pub(crate) use session::Controller;

#[cfg(test)]
mod tests {
    use super::*;
    const IPAD: Size = (2388, 1580);
    pub(super) const MODE: Mode = Mode {
        screen: 1,
        id: 24,
        width: 2294,
        height: 1490,
        hz: 120.0,
    };
    pub(super) const ORIGINAL: Mode = Mode {
        id: 54,
        width: 3024,
        height: 1964,
        ..MODE
    };

    #[test]
    fn matches_retina_pixels_and_refresh_without_cropping() {
        let candidates = [
            Mode {
                height: 1432,
                ..MODE
            },
            MODE,
            Mode {
                height: 1580,
                hz: 60.,
                ..MODE
            },
            Mode {
                width: 2388,
                screen: 2,
                ..MODE
            },
            Mode {
                width: 2390,
                ..MODE
            },
        ];
        assert_eq!(choose(ORIGINAL, &candidates, IPAD), Some(MODE));
        assert_eq!(choose(MODE, &[ORIGINAL], IPAD), Some(MODE));
        assert_eq!(choose(ORIGINAL, &candidates, (1668, 2300)), None);
        assert_eq!(choose(ORIGINAL, &candidates, (1544, 815)), None);
        assert_eq!(choose(ORIGINAL, &candidates, (4096, 2304)), None);
        assert_eq!(choose(ORIGINAL, &[], IPAD), None);
        assert_eq!(choose(ORIGINAL, &[MODE], (2388, 1616)), Some(MODE));
    }

    #[test]
    fn odd_padding_and_pointer_edges_round_trip() {
        for size in [IPAD, (2389, 1581), (2294, 1490)] {
            let v = MODE.viewport(size).unwrap();
            for x in 0..size.0 {
                for y in [0, v.top, v.top + 744, v.top + 1489, size.1 - 1] {
                    let p = v.local(x, y);
                    assert_eq!(
                        p.is_some(),
                        (v.left..v.left + 2294).contains(&x) && (v.top..v.top + 1490).contains(&y)
                    );
                    if let Some((a, b)) = p {
                        assert_eq!(v.client(a, b), (x, y));
                    }
                }
            }
        }
        let view = MODE.viewport(IPAD).unwrap();
        assert_eq!(view.local(1194, 790), Some((1147, 745)));
        assert_eq!(view.client(0, 0), (47, 45));
        assert_eq!(view.client(u16::MAX, u16::MAX), (2340, 1534));
    }
}

// Never change the real panel during unit tests.
#[cfg(all(target_os = "macos", test))]
mod panel {
    use super::{
        tests::{MODE, ORIGINAL},
        Mode, Size,
    };
    use std::cell::Cell;
    thread_local! {
        pub static CURRENT:Cell<Option<Mode>>=const {Cell::new(Some(ORIGINAL))};
        pub static DECLINE:Cell<bool>=const {Cell::new(false)};
        pub static WRITES:Cell<usize>=const {Cell::new(0)};
    }
    pub fn current() -> Option<Mode> {
        CURRENT.get()
    }
    pub fn select(original: Mode, size: Size) -> Option<Mode> {
        super::choose(original, &[MODE, ORIGINAL], size)
    }
    pub fn change(from: Mode, to: Mode) -> bool {
        assert_eq!(current(), Some(from));
        if DECLINE.replace(false) {
            return false;
        }
        CURRENT.set(Some(to));
        WRITES.set(WRITES.get() + 1);
        true
    }
}

#[cfg(all(target_os = "macos", test))]
mod lifecycle {
    use super::{
        panel,
        tests::{MODE, ORIGINAL},
        Controller,
    };
    use ironrdp_server::{ConnectionHandler, ConnectionInfo, PostConnectionAction};
    use std::time::Duration;
    const IPAD: (u16, u16) = (2388, 1580);
    fn active() -> Controller {
        let mut c = Controller::default();
        assert!(c.prepare(IPAD).is_none());
        assert_eq!(panel::WRITES.get(), 0);
        c.on_connection_info(&ConnectionInfo::new(
            0,
            ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED,
            String::new(),
        ));
        c
    }
    fn disconnect(c: &mut Controller) {
        assert!(
            c.on_disconnected("127.0.0.1:12345".parse().unwrap(), Duration::ZERO, None)
                == PostConnectionAction::Continue
        );
        assert_eq!(c.viewport(), None);
        assert_eq!(c.prepare(IPAD), None);
    }

    #[test]
    fn resizes_reuse_the_lease_and_disconnect_restores_once() {
        let mut hook = active();
        let capture = hook.clone();
        assert_eq!(capture.prepare(IPAD), MODE.viewport(IPAD));
        assert_eq!(panel::current(), Some(MODE));
        assert_eq!(capture.prepare((2388, 1616)).unwrap().top, 63);
        assert_eq!(panel::WRITES.get(), 1);
        disconnect(&mut hook);
        assert_eq!(panel::current(), Some(ORIGINAL));
        assert_eq!(panel::WRITES.get(), 2);
    }
    #[test]
    fn rotation_restores_and_returns_to_native_on_landscape() {
        let c = active();
        assert!(c.prepare(IPAD).is_some());
        assert!(c.prepare((1668, 2300)).is_none());
        assert_eq!(panel::current(), Some(ORIGINAL));
        assert!(c.prepare(IPAD).is_some());
        drop(c);
        assert_eq!(panel::current(), Some(ORIGINAL));
        assert_eq!(panel::WRITES.get(), 4);
    }
    #[test]
    fn leave_a_manual_change_alone() {
        let mut c = active();
        assert!(c.prepare(IPAD).is_some());
        panel::CURRENT.set(Some(ORIGINAL));
        assert_eq!(c.prepare(IPAD), None);
        disconnect(&mut c);
        assert_eq!(panel::WRITES.get(), 1);
    }
    #[test]
    fn preserve_restore_request_across_an_unavailable_display_or_failed_write() {
        for unreadable in [true, false] {
            panel::WRITES.set(0);
            let mut c = active();
            assert!(c.prepare(IPAD).is_some());
            if unreadable {
                panel::CURRENT.set(None);
            } else {
                panel::DECLINE.set(true);
            }
            disconnect(&mut c);
            assert_eq!(panel::WRITES.get(), 1);
            panel::CURRENT.set(Some(MODE));
            disconnect(&mut c);
            assert_eq!(panel::current(), Some(ORIGINAL));
            assert_eq!(panel::WRITES.get(), 2);
        }
    }

    #[test]
    fn already_fitting_and_unavailable_panels_need_no_change() {
        let mut c = active();
        panel::CURRENT.set(None);
        assert_eq!(c.prepare(IPAD), None);
        panel::CURRENT.set(Some(MODE));
        assert!(c.prepare(IPAD).is_some());
        disconnect(&mut c);
        assert_eq!(panel::WRITES.get(), 0);
    }
}
