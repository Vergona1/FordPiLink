//! Fingers on the home screen: taps, swipes between pages, and arranging apps.
//!
//! No drawing here. [`Gestures`] is told once per frame where the finger is and
//! what is under it, and answers with what that means.

use carlink_core::{AppId, HomeLayout};
use egui::{Pos2, Vec2};

/// Holding an icon this long starts arranging, ms.
pub const HOLD_MS: u64 = 550;
/// Holding a dragged icon at a side edge this long turns the page, ms.
pub const EDGE_MS: u64 = 600;
/// Arranging ends by itself after this long without a touch, ms.
pub const IDLE_MS: u64 = 20_000;
/// A swipe over this share of the page width turns the page.
const SWIPE: f32 = 0.12;
/// Steps that Undo can take back.
const MAX_UNDO: usize = 20;

/// What is under the finger.
#[derive(Debug, Clone, PartialEq)]
pub struct Under {
    /// The app.
    pub app: AppId,
    /// The badge in its corner.
    pub badge: bool,
    /// Middle of its icon.
    pub centre: Pos2,
}

/// The finger in this frame.
#[derive(Debug, Clone, Copy)]
pub struct Finger {
    /// On the glass, after going down on the home screen.
    pub down: bool,
    /// Where it is, or was last.
    pub at: Pos2,
    /// How far it may wander during a tap, px.
    pub slop: f32,
    /// Width of a page, px.
    pub page_w: f32,
    /// At the left (-1) or right (1) edge of the grid.
    pub edge: i32,
}

/// What the finger did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Tapped an app.
    Tap(AppId),
    /// Tapped the badge of an app.
    Badge(AppId),
    /// Held an app: it is picked up.
    Pick(AppId),
    /// Go this many pages on.
    Page(i32),
    /// Let go of a dragged app here.
    Drop(AppId, Pos2),
}

/// An app in the hand.
#[derive(Debug, Clone, PartialEq)]
pub struct Drag {
    /// The app.
    pub app: AppId,
    /// Middle of the icon, px.
    pub centre: Pos2,
    /// From the finger to the middle of the icon.
    grip: Vec2,
    edge_since: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Press {
    from: Pos2,
    since: u64,
    under: Option<Under>,
    /// Moved past the allowance: no longer a tap.
    swipe: bool,
}

/// Follows one finger.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Gestures {
    press: Option<Press>,
    /// The app in the hand.
    pub drag: Option<Drag>,
    last: Pos2,
    /// The finger on the glass does not count any more, until it is lifted.
    ignored: bool,
}

impl Gestures {
    /// The app to show as pressed.
    pub fn pressed(&self) -> Option<&AppId> {
        let press = self.press.as_ref().filter(|p| !p.swipe)?;
        press.under.as_ref().map(|u| &u.app)
    }

    /// How far a swipe has moved the page, px.
    pub fn swiped(&self) -> f32 {
        match &self.press {
            Some(press) if press.swipe => self.last.x - press.from.x,
            _ => 0.0,
        }
    }

    /// A finger is on the grid.
    pub fn active(&self) -> bool {
        self.press.is_some() || self.drag.is_some()
    }

    /// Forgets the finger, for example when a call takes the screen. Lifting it
    /// then does nothing.
    pub fn cancel(&mut self) {
        self.ignored |= self.active();
        self.press = None;
        self.drag = None;
    }

    /// One frame. `under` says what is at a point; `arranging` is the mode.
    pub fn frame(
        &mut self,
        finger: Finger,
        now_ms: u64,
        arranging: bool,
        under: impl Fn(Pos2) -> Option<Under>,
    ) -> Option<Outcome> {
        if self.ignored {
            self.ignored = finger.down;
            return None;
        }
        if !finger.down {
            // The last movement can come together with the lifting.
            self.last = finger.at;
            if let Some(drag) = self.drag.take() {
                self.press = None;
                return Some(Outcome::Drop(drag.app, finger.at + drag.grip));
            }
            let mut press = self.press.take()?;
            if !press.swipe && finger.at.distance(press.from) > finger.slop {
                if let Some(under) = press.under.as_ref().filter(|_| arranging) {
                    let centre = finger.at + (under.centre - press.from);
                    return Some(Outcome::Drop(under.app.clone(), centre));
                }
                press.swipe = true;
            }
            if press.swipe {
                let share = (self.last.x - press.from.x) / finger.page_w.max(1.0);
                return (share.abs() >= SWIPE).then_some(Outcome::Page(if share < 0.0 {
                    1
                } else {
                    -1
                }));
            }
            let under = press.under?;
            return Some(if under.badge {
                Outcome::Badge(under.app)
            } else {
                Outcome::Tap(under.app)
            });
        }

        self.last = finger.at;
        if let Some(drag) = &mut self.drag {
            drag.centre = finger.at + drag.grip;
            if finger.edge == 0 {
                drag.edge_since = None;
            } else if now_ms.saturating_sub(*drag.edge_since.get_or_insert(now_ms)) >= EDGE_MS {
                drag.edge_since = Some(now_ms);
                return Some(Outcome::Page(finger.edge));
            }
            return None;
        }
        let press = self.press.get_or_insert_with(|| Press {
            from: finger.at,
            since: now_ms,
            under: under(finger.at),
            swipe: false,
        });
        if press.swipe {
            return None;
        }
        let moved = finger.at.distance(press.from) > finger.slop;
        let held = now_ms.saturating_sub(press.since) >= HOLD_MS;
        match &press.under {
            // While arranging, moving an icon picks it up without waiting.
            Some(under) if held || (moved && arranging) => {
                let app = under.app.clone();
                self.drag = Some(Drag {
                    app: app.clone(),
                    centre: finger.at + (under.centre - press.from),
                    grip: under.centre - press.from,
                    edge_since: None,
                });
                Some(Outcome::Pick(app))
            }
            _ => {
                press.swipe = moved;
                None
            }
        }
    }
}

/// The launcher while it is being arranged.
#[derive(Debug, Clone, PartialEq)]
pub struct Arranging {
    /// As it looks now.
    pub layout: HomeLayout,
    /// As it was saved.
    saved: HomeLayout,
    undo: Vec<HomeLayout>,
    /// Last touch, ms.
    pub touched_ms: u64,
}

impl Arranging {
    /// Starts from the saved layout.
    pub fn new(saved: HomeLayout, now_ms: u64) -> Self {
        Self {
            layout: saved.clone(),
            saved,
            undo: Vec::new(),
            touched_ms: now_ms,
        }
    }

    /// Makes one change that Undo can take back.
    pub fn change(&mut self, change: impl FnOnce(&mut HomeLayout)) {
        let before = self.layout.clone();
        change(&mut self.layout);
        self.layout = std::mem::take(&mut self.layout).tidy();
        if self.layout != before {
            if self.undo.len() >= MAX_UNDO {
                self.undo.remove(0);
            }
            self.undo.push(before);
        }
    }

    /// Takes the last change back.
    pub fn undo(&mut self) {
        if let Some(before) = self.undo.pop() {
            self.layout = before;
        }
    }

    /// There is something to take back.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// The layout to save, if it changed.
    pub fn finish(self) -> Option<HomeLayout> {
        (self.layout != self.saved).then_some(self.layout)
    }
}

/// Puts `app` in dock place `slot`. An app that is pinned already moves there.
pub fn pin(layout: &mut HomeLayout, app: &AppId, slot: usize) {
    if let Some(from) = layout.pins.iter().position(|p| p == app) {
        let to = slot.min(layout.pins.len() - 1);
        layout.pins.swap(from, to);
    } else if slot < layout.pins.len() {
        layout.pins[slot] = app.clone();
    } else {
        layout.pins.push(app.clone());
    }
}

/// The badge of `app` was tapped: hide it, or bring it back at the end.
pub fn toggle(layout: &mut HomeLayout, apps: &[AppId], app: &AppId) {
    if layout.hidden.contains(app) {
        layout.hidden.retain(|a| a != app);
        layout.move_to(apps, app, usize::MAX);
    } else if HomeLayout::can_hide(app) {
        layout.hidden.push(app.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2};

    fn finger(down: bool, x: f32) -> Finger {
        Finger {
            down,
            at: pos2(x, 0.0),
            slop: 20.0,
            page_w: 1000.0,
            edge: 0,
        }
    }

    fn waze(at: Pos2) -> Option<Under> {
        (at.x < 100.0).then(|| Under {
            app: AppId::Waze,
            badge: at.x < 10.0,
            centre: pos2(50.0, 0.0),
        })
    }

    #[test]
    fn tap_swipe_and_hold_are_told_apart() {
        let mut g = Gestures::default();
        assert_eq!(g.frame(finger(true, 40.0), 0, false, waze), None);
        assert_eq!(g.pressed(), Some(&AppId::Waze));
        // A shaky finger is still a tap.
        assert_eq!(g.frame(finger(true, 55.0), 300, false, waze), None);
        assert_eq!(
            g.frame(finger(false, 55.0), 400, false, waze),
            Some(Outcome::Tap(AppId::Waze))
        );

        // Moving on before the hold time is a swipe, however long it lasts then.
        g.frame(finger(true, 90.0), 0, false, waze);
        g.frame(finger(true, -160.0), 200, false, waze);
        assert_eq!(g.pressed(), None);
        assert_eq!(g.swiped(), -250.0);
        assert_eq!(g.frame(finger(true, -160.0), 2_000, false, waze), None);
        assert_eq!(
            g.frame(finger(false, -160.0), 2_100, false, waze),
            Some(Outcome::Page(1))
        );

        g.frame(finger(true, 40.0), 0, false, waze);
        assert_eq!(
            g.frame(finger(true, 40.0), HOLD_MS, false, waze),
            Some(Outcome::Pick(AppId::Waze))
        );
        g.frame(finger(true, 300.0), 700, true, waze);
        assert_eq!(
            g.frame(finger(false, 300.0), 800, true, waze),
            Some(Outcome::Drop(AppId::Waze, pos2(310.0, 0.0))),
            "the icon keeps its place under the finger"
        );
        assert!(!g.active());

        // Holding the empty background does nothing.
        g.frame(finger(true, 500.0), 0, false, waze);
        assert_eq!(g.frame(finger(true, 500.0), 5_000, false, waze), None);
        assert_eq!(g.frame(finger(false, 500.0), 5_100, false, waze), None);
    }

    #[test]
    fn a_movement_that_comes_with_the_lifting_counts() {
        let mut g = Gestures::default();
        g.frame(finger(true, 90.0), 0, false, waze);
        assert_eq!(
            g.frame(finger(false, -160.0), 100, false, waze),
            Some(Outcome::Page(1)),
            "a flick, not a tap"
        );
        g.frame(finger(true, 40.0), 0, true, waze);
        assert_eq!(
            g.frame(finger(false, 300.0), 100, true, waze),
            Some(Outcome::Drop(AppId::Waze, pos2(310.0, 0.0)))
        );
    }

    #[test]
    fn a_cancelled_finger_does_nothing_until_it_is_lifted() {
        let mut g = Gestures::default();
        g.frame(finger(true, 40.0), 0, false, waze);
        g.cancel();
        assert_eq!(g.frame(finger(true, 40.0), HOLD_MS, false, waze), None);
        assert_eq!(g.frame(finger(false, 40.0), 600, false, waze), None);
        // The next tap counts, also when there was nothing to cancel.
        g.cancel();
        g.frame(finger(true, 40.0), 700, false, waze);
        assert_eq!(
            g.frame(finger(false, 40.0), 800, false, waze),
            Some(Outcome::Tap(AppId::Waze))
        );
    }

    #[test]
    fn while_arranging_a_move_picks_up_and_the_edge_turns_pages() {
        let mut g = Gestures::default();
        g.frame(finger(true, 5.0), 0, true, waze);
        assert_eq!(
            g.frame(finger(false, 5.0), 100, true, waze),
            Some(Outcome::Badge(AppId::Waze))
        );
        g.frame(finger(true, 40.0), 0, true, waze);
        assert_eq!(
            g.frame(finger(true, 80.0), 50, true, waze),
            Some(Outcome::Pick(AppId::Waze))
        );
        assert_eq!(
            g.drag.as_ref().map(|d| d.centre),
            Some(pos2(80.0, 0.0) + vec2(10.0, 0.0))
        );
        let at_edge = Finger {
            edge: 1,
            ..finger(true, 990.0)
        };
        assert_eq!(g.frame(at_edge, 100, true, waze), None);
        assert_eq!(
            g.frame(at_edge, 100 + EDGE_MS, true, waze),
            Some(Outcome::Page(1))
        );
        assert_eq!(g.frame(at_edge, 150 + EDGE_MS, true, waze), None);
    }

    #[test]
    fn changes_can_be_undone_and_only_a_change_is_saved() {
        let apps = [AppId::Search, AppId::Waze, AppId::Settings];
        let saved = HomeLayout::default();
        let mut a = Arranging::new(saved.clone(), 0);
        a.change(|l| toggle(l, &apps, &AppId::Settings));
        assert!(!a.can_undo(), "Settings cannot be hidden");
        a.change(|l| toggle(l, &apps, &AppId::Waze));
        assert_eq!(a.layout.hidden, [AppId::Waze]);
        a.change(|l| toggle(l, &apps, &AppId::Waze));
        assert_eq!(
            a.layout.arrange(&apps).0,
            [AppId::Search, AppId::Settings, AppId::Waze],
            "back at the end"
        );
        a.undo();
        a.undo();
        assert_eq!(a.layout, saved);
        assert_eq!(a.finish(), None);
    }

    #[test]
    fn a_pin_is_replaced_moved_or_added() {
        let mut l = HomeLayout::default();
        pin(&mut l, &AppId::Waze, 1);
        assert_eq!(l.pins, [AppId::Assistant, AppId::Waze, AppId::Search]);
        pin(&mut l, &AppId::Waze, 0);
        assert_eq!(l.pins, [AppId::Waze, AppId::Assistant, AppId::Search]);
        l.pins.truncate(1);
        pin(&mut l, &AppId::Phone, 2);
        assert_eq!(l.pins, [AppId::Waze, AppId::Phone]);
    }
}
