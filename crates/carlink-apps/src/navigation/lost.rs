//! What becomes of a route when Android ends or starts anew: the map apps are gone
//! and their route with them. It is offered again when Android is back.

use super::confirm::{Shown, look_at};
use super::*;

/// A route that went with Android. It says where the driver was going, so it has no
/// `Debug`.
pub(crate) struct LostRoute {
    app: NavApp,
    /// `None` when it was only seen on the screen.
    to: Option<Destination>,
    /// The number of [`NavigationService::overtake`] then.
    mine: u64,
}

impl NavigationService {
    /// Android is gone. The route that ran is over, and is returned.
    pub(crate) fn note_android_lost(&self) -> Option<LostRoute> {
        let (app, to) = {
            let s = lock(&self.status);
            (s.app.filter(|_| s.navigating)?, s.destination.clone())
        };
        if !self.is_under_way() {
            // Nobody looks after the old link any more, or sends it again. A new
            // destination that waits for Android goes on.
            self.overtaken.send_modify(|n| *n += 1);
        }
        self.note_app_closed(app);
        let mine = *self.overtaken.borrow();
        Some(LostRoute { app, to, mine })
    }

    /// Android is back. Asks whether the lost route goes on, unless there is a newer
    /// destination. After "Continue" Waze is looked at first: it may go on by itself.
    pub(crate) async fn offer_lost(&self, route: LostRoute) {
        let waits = lock(&self.pending)
            .values()
            .any(|p| p.at.elapsed() < PENDING_TTL && !p.arrival.again);
        let newer = *self.overtaken.borrow() != route.mine;
        if waits || newer || self.is_under_way() || self.is_navigating() {
            return;
        }
        if let Some(to) = route.to {
            self.offer_again(to, route.app).await;
        } else {
            let name = route.app.display_name();
            let text = format!("The route in {name} has ended. Choose the destination again");
            self.events.toast(ToastLevel::Warning, text);
        }
    }

    /// Whether this app, which should be in front, has a route. `None` when that
    /// cannot be told now.
    pub async fn has_route(&self, app: NavApp) -> Option<bool> {
        if self.is_navigating() || self.is_under_way() {
            return Some(true);
        }
        let control = self.control().ok()?;
        let _turn = self.turn.try_lock().ok()?;
        match look_at(control, app).await {
            Shown::Route => Some(true),
            Shown::Plain => Some(false),
            Shown::Other | Shown::Nothing => None,
        }
    }
}
