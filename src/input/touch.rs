//! MS-RDPEI contacts → gestures in Mac display points. No event injection here.
//! Delay mouse-down until a stationary hold becomes a drag. A pan must never
//! start by clicking the link or selecting the text under the finger.
use ironrdp_server::{TouchContact, TouchContactFlags as Flags, TouchFrame};
use std::time::Duration;

type Point = (f64, f64);
type Delta = (i32, i32);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Display {
    pub desktop: (u16, u16),
    pub bounds: (f64, f64, f64, f64),
    pub letterbox: bool,
}

impl Display {
    fn map(self, c: &TouchContact) -> Option<Point> {
        let (w, h) = self.desktop;
        let (ox, oy, sw, sh) = self.bounds;
        let x = u16::try_from(c.x).ok()?;
        let y = u16::try_from(c.y).ok()?;
        if x >= w || y >= h || sw < 1. || sh < 1. {
            return None;
        }
        let (x, y) = super::map_client_to_display(x, y, w, h, sw, sh, self.letterbox);
        Some((ox + x, oy + y))
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) enum Action {
    #[default]
    None,
    Click {
        at: Point,
        right: bool,
    },
    BeginDrag {
        at: Point,
        to: Point,
    },
    Drag(Point),
    Release,
    RevealDock(Point),
    BringWindow,
    Scroll {
        start: Option<Point>,
        delta: Delta,
    },
    ZoomIn,
    ZoomOut,
    Coast(Velocity),
}

// Points per 16 ms. Only a recent, moving flick can start momentum.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(super) struct Velocity(f64, f64);

impl Velocity {
    fn sample(&mut self, (dx, dy): Delta, dt: Duration) {
        let gain = 0.016 / dt.as_secs_f64().clamp(0.008, 0.080);
        let smooth = |old: f64, step: i32| {
            let next = (f64::from(step) * gain).clamp(-48., 48.);
            if dt > Duration::from_millis(80) || next * old < 0. {
                0.
            } else {
                0.5 * old + 0.5 * next
            }
        };
        self.0 = smooth(self.0, dx);
        self.1 = smooth(self.1, dy);
    }

    pub(super) fn tick(&mut self) -> Option<Delta> {
        let Self(x, y) = *self;
        self.0 *= 0.85;
        self.1 *= 0.85;
        (x.abs().max(y.abs()) >= 0.75).then_some((x.round() as i32, y.round() as i32))
    }
}

#[derive(Debug, PartialEq, Default)]
enum Mode {
    #[default]
    Pending,
    Pan,
    Drag,
    Pinch,
}

struct Contact {
    id: u8,
    down: Point,
    at: Point,
    up: bool,
}

#[derive(Default)]
pub(super) struct Gesture {
    // At most two. Frames can update only one contact or list them in either order.
    contacts: Vec<Contact>,
    // Runs from the first down, even when the second finger resets the pan origin.
    edge_tap: Option<(Edge, Duration)>,
    mode: Mode,
    origin: Point,
    last: Point,
    span: f64,
    since: Duration,
    early_motion: bool,
    moved: Duration,
    velocity: Velocity,
}

const HOLD: Duration = Duration::from_millis(400);
const SLOP: f64 = 6.;
// Keep both fingers clear of the client's top-edge window controls.
// The Dock still uses the last 64 points, including on smaller displays.
const WINDOW_BAND: std::ops::Range<f64> = 32.0..112.0;
const DOCK_BAND: f64 = 64.;
const EDGE_JOIN: Duration = Duration::from_millis(120);
const EDGE_TAP: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, PartialEq)]
enum Edge {
    Top,
    Bottom,
}

impl Display {
    fn edge(self, y: f64) -> Option<Edge> {
        let (_, top, _, height) = self.bounds;
        if self.letterbox || height < 2. * DOCK_BAND {
            None
        } else if y >= top + height - DOCK_BAND {
            Some(Edge::Bottom)
        } else if height >= WINDOW_BAND.end + DOCK_BAND && WINDOW_BAND.contains(&(y - top)) {
            Some(Edge::Top)
        } else {
            None
        }
    }
}

fn distance(a: Point, b: Point) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

impl Gesture {
    pub(super) fn paired(&self) -> bool {
        self.contacts.len() == 2
    }

    pub(super) fn dragging(&self) -> bool {
        self.mode == Mode::Drag
    }

    pub(super) fn cancel(&mut self) -> Action {
        let drag = self.dragging();
        *self = Self::default();
        if drag {
            Action::Release
        } else {
            Action::None
        }
    }

    pub(super) fn frame(&mut self, frame: &TouchFrame, display: Display, now: Duration) -> Action {
        let mut begin = false;
        for c in &frame.contacts {
            let flags = c.contact_flags;
            if flags.contains(Flags::CANCELED) || !flags.is_legal() {
                return self.cancel();
            }
            let active = self.contacts.iter_mut().find(|p| p.id == c.contact_id);
            if !flags.intersects(Flags::INCONTACT | Flags::UP) {
                if active.is_some() {
                    return self.cancel();
                }
                continue; // Hover only
            }
            let Some(at) = display.map(c) else {
                return self.cancel();
            };
            if flags.contains(Flags::DOWN) {
                if active.is_some() || self.contacts.len() == 2 || self.dragging() {
                    return self.cancel();
                }
                let edge = display.edge(at.1);
                self.edge_tap = if self.contacts.is_empty() {
                    edge.map(|e| (e, now))
                } else {
                    self.edge_tap.filter(|&(first, t)| {
                        Some(first) == edge && now.saturating_sub(t) <= EDGE_JOIN
                    })
                };
                self.contacts.push(Contact {
                    id: c.contact_id,
                    down: at,
                    at,
                    up: false,
                });
                begin = true;
            } else if let Some(p) = active {
                if p.up {
                    return self.cancel();
                }
                if self.edge_tap.is_some() && distance(at, p.down) >= SLOP {
                    self.edge_tap = None;
                }
                p.at = at;
                p.up = flags.contains(Flags::UP);
            } else {
                // Ignore the remaining finger after a multi-contact release.
                return self.cancel();
            }
        }
        let (center, span) = match self.contacts.as_slice() {
            [a] => (a.at, 0.),
            [a, b] => (
                ((a.at.0 + b.at.0) / 2., (a.at.1 + b.at.1) / 2.),
                distance(a.at, b.at),
            ),
            _ => return Action::None,
        };
        if self.contacts.iter().any(|p| p.up) {
            // Wait for both releases on a possible edge tap. A staggered
            // lift can still become a cancellation or a hold.
            if let Some((edge, _)) = self.edge_tap.filter(|&(_, t)| {
                !begin
                    && self.mode == Mode::Pending
                    && self.contacts.len() == 2
                    && now.saturating_sub(t) <= EDGE_TAP
            }) {
                if !self.contacts.iter().all(|p| p.up) {
                    return Action::None;
                }
                *self = Self::default();
                return match edge {
                    Edge::Top => Action::BringWindow,
                    Edge::Bottom => {
                        // Middle of the last row avoids hot corners.
                        let (x, y, w, h) = display.bounds;
                        Action::RevealDock((x + (w / 2.).floor(), y + h - 1.))
                    }
                };
            }
            // Never promote the remaining finger to a fresh tap.
            let action = match self.mode {
                Mode::Drag => Action::Release,
                Mode::Pending
                    if !begin
                        && self.contacts.len() == 1
                        && distance(center, self.origin) < SLOP =>
                {
                    Action::Click {
                        at: self.origin,
                        right: now.saturating_sub(self.since) >= HOLD,
                    }
                }
                Mode::Pan
                    if now.saturating_sub(self.moved) <= Duration::from_millis(65)
                        && self.velocity.0.hypot(self.velocity.1) >= 4. =>
                {
                    Action::Coast(self.velocity)
                }
                _ => Action::None,
            };
            *self = Self::default();
            return action;
        }
        if begin {
            self.origin = center;
            self.last = center;
            self.span = span;
            self.since = now;
            self.early_motion = false;
            self.moved = now;
            self.velocity = Velocity::default();
            self.mode = Mode::Pending;
            return Action::None;
        }
        let mut start = None;
        if self.mode == Mode::Pending {
            let travel = distance(center, self.origin);
            // Slow pans can cross the full slop threshold after HOLD. Remember
            // deliberate early travel so they never become text selection.
            if travel >= SLOP / 2. && now.saturating_sub(self.since) < HOLD {
                self.early_motion = true;
            }
            let stretch = (span - self.span).abs();
            if self.contacts.len() == 2 && stretch > travel * 1.5 {
                if stretch < 12. {
                    return Action::None;
                }
                self.mode = Mode::Pinch;
            } else if travel < SLOP {
                return Action::None;
            } else if self.contacts.len() == 1
                && !self.early_motion
                && now.saturating_sub(self.since) >= HOLD
            {
                self.mode = Mode::Drag;
                return Action::BeginDrag {
                    at: self.origin,
                    to: center,
                };
            } else {
                self.mode = Mode::Pan;
                start = Some(self.origin);
            }
        }
        match self.mode {
            Mode::Drag => Action::Drag(center),
            Mode::Pinch => {
                let step = (self.span * 0.18).max(24.);
                if (span - self.span).abs() < step {
                    return Action::None;
                }
                let growing = span > self.span;
                self.span = span;
                if growing {
                    Action::ZoomIn
                } else {
                    Action::ZoomOut
                }
            }
            Mode::Pan => {
                let (dx, dy) = super::move_delta(self.last, center);
                self.last = center;
                let delta = (dx.clamp(-160, 160) as i32, dy.clamp(-160, 160) as i32);
                if delta == (0, 0) {
                    return Action::None;
                }
                self.velocity.sample(delta, now.saturating_sub(self.moved));
                self.moved = now;
                Action::Scroll { start, delta }
            }
            Mode::Pending => Action::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SCREEN: Display = Display {
        desktop: (2388, 1580),
        bounds: (-1194., 100., 1194., 790.),
        letterbox: false,
    };

    fn down(id: u8, x: i32, y: i32) -> TouchContact {
        TouchContact::new(id, x, y, Flags::DOWN | Flags::INRANGE | Flags::INCONTACT)
    }
    fn moved(id: u8, x: i32, y: i32) -> TouchContact {
        TouchContact::new(id, x, y, Flags::UPDATE | Flags::INRANGE | Flags::INCONTACT)
    }
    fn up(id: u8, x: i32, y: i32) -> TouchContact {
        TouchContact::new(id, x, y, Flags::UP)
    }
    fn send(g: &mut Gesture, ms: u64, contacts: Vec<TouchContact>) -> Action {
        g.frame(
            &TouchFrame::new(0, contacts),
            SCREEN,
            Duration::from_millis(ms),
        )
    }

    #[test]
    fn only_a_stationary_pair_at_the_top_requests_one_window() {
        for (y, expected) in [
            (0, Action::None),
            (63, Action::None),
            (64, Action::BringWindow),
            (104, Action::BringWindow),
            (144, Action::BringWindow),
            (223, Action::BringWindow),
            (224, Action::None),
            (1500, Action::None),
        ] {
            let mut g = Gesture::default();
            send(&mut g, 0, vec![down(1, 350, 74)]);
            assert!(!g.paired());
            send(&mut g, 40, vec![down(2, 480, y)]);
            assert!(g.paired());
            assert_eq!(send(&mut g, 100, vec![up(2, 480, y)]), Action::None);
            assert_eq!(send(&mut g, 120, vec![up(1, 350, 74)]), expected);
        }
        let mut g = Gesture::default();
        send(&mut g, 0, vec![down(1, 300, 144), down(2, 410, 144)]);
        assert!(matches!(
            send(&mut g, 20, vec![moved(1, 300, 178), moved(2, 410, 178)]),
            Action::Scroll { .. }
        ));
        assert_eq!(
            send(&mut g, 140, vec![up(1, 300, 178), up(2, 410, 178)]),
            Action::None
        );
        send(&mut g, 150, vec![down(1, 300, 144), down(2, 410, 144)]);
        g.cancel();
        assert_eq!(
            send(&mut g, 180, vec![up(1, 300, 144), up(2, 410, 144)]),
            Action::None
        );
    }

    #[test]
    fn inset_gesture_scales_with_the_desktop_and_skips_letterboxing() {
        for (w, h, scale) in [(1194, 790, 2), (834, 1150, 2), (1194, 790, 1)] {
            let mut display = Display {
                desktop: ((w * scale) as u16, (h * scale) as u16),
                bounds: (1512., -200., f64::from(w), f64::from(h)),
                letterbox: false,
            };
            for letterbox in [false, true] {
                display.letterbox = letterbox;
                for (y, expected) in [
                    (10, Action::None),
                    (72, Action::BringWindow),
                    (120, Action::None),
                ] {
                    let mut g = Gesture::default();
                    let y = y * scale;
                    let start = TouchFrame::new(0, vec![down(1, 200, y), down(2, 320, y)]);
                    let end = TouchFrame::new(0, vec![up(2, 320, y), up(1, 200, y)]);
                    assert_eq!(g.frame(&start, display, Duration::ZERO), Action::None);
                    assert_eq!(
                        g.frame(&end, display, Duration::from_millis(80)),
                        if letterbox { Action::None } else { expected }
                    );
                }
            }
        }
    }

    #[test]
    fn bottom_tap_waits_for_both_fingers_and_hovers_without_clicking() {
        let mut g = Gesture::default();
        assert_eq!(send(&mut g, 0, vec![down(7, 200, 1500)]), Action::None);
        assert_eq!(send(&mut g, 40, vec![down(2, 400, 1480)]), Action::None);
        assert_eq!(send(&mut g, 85, vec![up(2, 402, 1481)]), Action::None);
        assert_eq!(
            send(&mut g, 95, vec![up(7, 202, 1500)]),
            Action::RevealDock((-597., 889.))
        );
        assert_eq!(send(&mut g, 110, vec![up(7, 202, 1500)]), Action::None);
        send(&mut g, 120, vec![down(7, 200, 1500)]);
        assert!(matches!(
            send(&mut g, 200, vec![up(7, 200, 1500)]),
            Action::Click { right: false, .. }
        ));
    }

    #[test]
    fn dock_edge_tracks_the_secondary_display_in_both_orientations() {
        for (w, h) in [(1194, 790), (834, 1150)] {
            for letterbox in [true, false] {
                let display = Display {
                    desktop: ((w * 2) as u16, (h * 2) as u16),
                    bounds: (1512., 0., f64::from(w), f64::from(h)),
                    letterbox,
                };
                let mut g = Gesture::default();
                let y = h * 2 - 100;
                let start = TouchFrame::new(0, vec![down(1, 200, y), down(2, 400, y)]);
                let end = TouchFrame::new(0, vec![up(2, 400, y), up(1, 200, y)]);
                assert_eq!(g.frame(&start, display, Duration::ZERO), Action::None);
                let action = g.frame(&end, display, Duration::from_millis(80));
                assert_eq!(
                    action,
                    if letterbox {
                        Action::None
                    } else {
                        Action::RevealDock((1512. + f64::from(w / 2), f64::from(h - 1)))
                    }
                );
            }
        }
    }

    #[test]
    fn dock_requires_a_short_stationary_pair_at_the_bottom() {
        for (first_y, second_y, join, lift) in [
            (1300, 1500, 5, 60),
            (1500, 1300, 5, 60),
            (1500, 1500, 180, 210),
            (1500, 1500, 25, 500),
        ] {
            let mut g = Gesture::default();
            send(&mut g, 0, vec![down(1, 200, first_y)]);
            send(&mut g, join, vec![down(2, 400, second_y)]);
            assert_eq!(
                send(
                    &mut g,
                    lift,
                    vec![up(1, 200, first_y), up(2, 400, second_y)]
                ),
                Action::None
            );
        }
        for last in [
            TouchContact::new(2, 400, 1500, Flags::UP | Flags::CANCELED),
            up(2, 450, 1500),
            up(2, 400, 1580),
        ] {
            let mut g = Gesture::default();
            send(&mut g, 0, vec![down(1, 200, 1500), down(2, 400, 1500)]);
            assert_eq!(send(&mut g, 30, vec![up(1, 200, 1500)]), Action::None);
            assert_eq!(send(&mut g, 40, vec![last]), Action::None);
        }
    }

    #[test]
    fn bottom_edge_scroll_and_pinch_do_not_reveal_the_dock_on_release() {
        for pinch in [false, true] {
            let mut g = Gesture::default();
            send(&mut g, 0, vec![down(1, 200, 1500), down(2, 400, 1500)]);
            if pinch {
                assert_eq!(
                    send(&mut g, 25, vec![moved(1, 160, 1500), moved(2, 440, 1500)]),
                    Action::ZoomIn
                );
            } else {
                assert!(matches!(
                    send(&mut g, 25, vec![moved(1, 200, 1450), moved(2, 400, 1450)]),
                    Action::Scroll { .. }
                ));
            }
            assert_eq!(
                send(&mut g, 160, vec![up(1, 200, 1500), up(2, 400, 1500)]),
                Action::None
            );
        }
    }

    #[test]
    fn a_tap_clicks_only_on_release_and_a_long_press_opens_the_context_menu() {
        let mut g = Gesture::default();
        for (elapsed, right) in [(100, false), (600, true)] {
            assert_eq!(send(&mut g, 0, vec![down(7, 200, 400)]), Action::None);
            assert_eq!(send(&mut g, 30, vec![moved(7, 204, 399)]), Action::None);
            assert_eq!(
                send(&mut g, elapsed, vec![up(7, 201, 400)]),
                Action::Click {
                    at: (-1094., 300.),
                    right
                }
            );
        }
    }

    #[test]
    fn one_finger_pan_follows_retina_points_without_selecting_or_losing_fractional_motion() {
        let mut g = Gesture::default();
        send(&mut g, 0, vec![down(7, 200, 400)]);
        assert_eq!(
            send(&mut g, 15, vec![moved(7, 200, 380)]),
            Action::Scroll {
                start: Some((-1094., 300.)),
                delta: (0, -10)
            }
        );
        assert_eq!(send(&mut g, 24, vec![moved(7, 200, 379)]), Action::None);
        assert_eq!(
            send(&mut g, 33, vec![moved(7, 200, 378)]),
            Action::Scroll {
                start: None,
                delta: (0, -1)
            }
        );
        assert_eq!(send(&mut g, 122, vec![up(7, 200, 378)]), Action::None);
    }

    #[test]
    fn a_slow_swipe_does_not_become_a_drag_after_the_hold_delay() {
        let mut g = Gesture::default();
        send(&mut g, 0, vec![down(7, 200, 400)]);
        assert_eq!(send(&mut g, 230, vec![moved(7, 200, 392)]), Action::None);
        assert!(matches!(
            send(&mut g, 450, vec![moved(7, 200, 384)]),
            Action::Scroll { delta: (0, -8), .. }
        ));
        assert_eq!(g.cancel(), Action::None);
        assert_eq!(send(&mut g, 470, vec![up(7, 200, 384)]), Action::None);
    }

    #[test]
    fn hold_then_move_starts_at_the_original_point_and_releases_once() {
        for end in [
            up(4, 242, 300),
            TouchContact::new(4, 0, 0, Flags::UPDATE | Flags::CANCELED),
            down(3, 400, 200),
            moved(4, 2388, 200),
        ] {
            let mut g = Gesture::default();
            send(&mut g, 0, vec![down(4, 200, 200)]);
            assert_eq!(
                send(&mut g, 450, vec![moved(4, 242, 200)]),
                Action::BeginDrag {
                    at: (-1094., 200.),
                    to: (-1073., 200.)
                }
            );
            assert_eq!(
                send(&mut g, 470, vec![moved(4, 242, 300)]),
                Action::Drag((-1073., 250.))
            );
            assert_eq!(send(&mut g, 480, vec![end]), Action::Release);
            assert_eq!(g.cancel(), Action::None);
        }
    }

    #[test]
    fn two_fingers_scroll_by_centroid_even_when_contact_order_changes() {
        let mut g = Gesture::default();
        send(&mut g, 0, vec![down(1, 200, 400)]);
        send(&mut g, 10, vec![down(2, 400, 400)]);
        assert_eq!(
            send(&mut g, 25, vec![moved(2, 420, 420), moved(1, 220, 420)]),
            Action::Scroll {
                start: Some((-1044., 300.)),
                delta: (10, 10)
            }
        );
        // Four pixels on one of two contacts move their midpoint two
        // pixels, or one Mac point on this Retina display.
        assert_eq!(
            send(&mut g, 35, vec![moved(1, 224, 420)]),
            Action::Scroll {
                start: None,
                delta: (1, 0)
            }
        );
        assert_eq!(send(&mut g, 150, vec![up(1, 224, 420)]), Action::None);
        assert_eq!(send(&mut g, 160, vec![up(2, 420, 420)]), Action::None);
    }

    #[test]
    fn pinch_locks_out_scrolling_and_does_not_repeat_on_a_stationary_frame() {
        let mut g = Gesture::default();
        send(&mut g, 0, vec![down(1, 200, 400), down(2, 400, 400)]);
        assert_eq!(
            send(&mut g, 30, vec![moved(1, 160, 400), moved(2, 440, 400)]),
            Action::ZoomIn
        );
        assert_eq!(
            send(&mut g, 45, vec![moved(1, 160, 420), moved(2, 440, 420)]),
            Action::None
        );
        assert_eq!(
            send(&mut g, 60, vec![moved(1, 200, 420), moved(2, 400, 420)]),
            Action::ZoomOut
        );
        assert_eq!(
            send(&mut g, 70, vec![up(1, 200, 420), up(2, 400, 420)]),
            Action::None
        );
    }

    #[test]
    fn bad_contact_or_cancellation_cannot_turn_into_a_tap() {
        for bad in [
            TouchContact::new(1, 0, 0, Flags::CANCELED | Flags::UP),
            moved(1, -1, 100),
            moved(1, 0, 1580),
            moved(2, 200, 400),
            down(1, 200, 400),
            up(1, 200, 600),
        ] {
            let mut g = Gesture::default();
            send(&mut g, 0, vec![down(1, 200, 400)]);
            assert_eq!(send(&mut g, 20, vec![bad]), Action::None);
            assert_eq!(send(&mut g, 30, vec![up(1, 200, 400)]), Action::None);
        }
    }

    #[test]
    fn momentum_is_bounded_and_only_follows_a_recent_flick() {
        for delay in [10, 100] {
            let mut g = Gesture::default();
            send(&mut g, 0, vec![down(1, 200, 400)]);
            send(&mut g, 16, vec![moved(1, 200, 300)]);
            send(&mut g, 32, vec![moved(1, 200, 200)]);
            let end = send(&mut g, 32 + delay, vec![up(1, 200, 200)]);
            if delay == 100 {
                assert_eq!(end, Action::None);
                continue;
            }
            let Action::Coast(mut velocity) = end else {
                panic!("missing flick")
            };
            let mut prev = 48;
            let mut ticks = 0;
            while let Some((x, y)) = velocity.tick() {
                assert_eq!(x, 0);
                assert!(y < 0 && -y <= prev);
                prev = -y;
                ticks += 1;
                assert!(ticks <= 26);
            }
            assert!(ticks > 1);
        }
    }
}
