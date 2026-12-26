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

/// The route of an app that the driver starts anew. Dropped before it goes on, it is
/// offered again.
pub(crate) struct TakenRoute {
    app: NavApp,
    /// `None` when it was only seen on the screen.
    to: Option<Destination>,
    /// Google Maps only.
    stops: Vec<Destination>,
    nav: Arc<NavigationService>,
}

impl Drop for TakenRoute {
    fn drop(&mut self) {
        if let Some(to) = self.to.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let (nav, app) = (self.nav.clone(), self.app);
            runtime.spawn(async move { nav.offer_again(to, app).await });
        }
    }
}

impl TakenRoute {
    /// The route runs on: nothing is offered.
    pub(crate) fn runs_on(mut self) {
        self.to = None;
    }

    /// It can be started again.
    pub(crate) fn is_known(&self) -> bool {
        self.to.is_some()
    }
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

    /// The app that a route is believed to run in.
    pub(crate) fn route_in(&self) -> Option<NavApp> {
        self.guiding_app()
    }

    /// Metres to the next turn, when that is read.
    pub(crate) fn metres_to_turn(&self) -> Option<u32> {
        self.turns.as_ref()?.borrow().as_ref()?.metres_to_turn
    }

    /// The route that runs in this app, which goes on. For one who does something that
    /// may end it: dropped without [`TakenRoute::runs_on`], it is offered again.
    pub(crate) fn copy_route(self: &Arc<Self>, app: NavApp) -> Option<TakenRoute> {
        if self.guiding_app() != Some(app) {
            return None;
        }
        Some(TakenRoute {
            app,
            to: lock(&self.status).destination.clone(),
            stops: lock(&self.trip).stops.clone(),
            nav: self.clone(),
        })
    }

    /// The driver starts this app anew. Its route is over with it, and is returned for
    /// [`Self::bring_back`]; `None` when no route is known to run in it.
    pub(crate) fn take_route(self: &Arc<Self>, app: NavApp) -> Option<TakenRoute> {
        let to = {
            let s = lock(&self.status);
            if !s.navigating || s.app != Some(app) {
                return None;
            }
            s.destination.clone()
        };
        let stops = lock(&self.trip).stops.clone();
        if !self.is_under_way() {
            // Nobody sends the old link again into the new app.
            self.overtaken.send_modify(|n| *n += 1);
        }
        self.note_app_closed(app);
        Some(TakenRoute {
            app,
            to,
            stops,
            nav: self.clone(),
        })
    }

    /// Opens the app again and lets its route go on. When that is broken off, because
    /// the driver opens something else, the route is offered again.
    pub(crate) async fn bring_back(&self, mut route: TakenRoute) -> ServiceResult<()> {
        let app = route.app;
        let Some(to) = route.to.clone() else {
            return self.look_for_route(app).await;
        };
        let went = self.go_on(to, app).await;
        // From here on `navigate` has told what came of it.
        route.to = None;
        let went = went?;
        if app == NavApp::GoogleMaps
            && !route.stops.is_empty()
            && went.status == NavDelivery::Started
        {
            let avoid = lock(&self.trip).avoid;
            self.fire_gmaps_route(&route.stops, avoid).await?;
            lock(&self.trip).stops = std::mem::take(&mut route.stops);
        }
        Ok(())
    }

    /// The route was started inside the app, so nobody knows where it goes. Waze may go
    /// on with it by itself.
    async fn look_for_route(&self, app: NavApp) -> ServiceResult<()> {
        if app == NavApp::Waze && self.control.is_some() && self.waze_goes_on().await {
            self.saw_waze_guide();
            return Ok(());
        }
        self.host.launch(app.package()).await?;
        self.events
            .publish(CoreEvent::Foreground(AppId::from_nav_app(app)));
        self.say_route_over();
        Ok(())
    }

    fn say_route_over(&self) {
        let text = "The route has ended. Choose the destination again";
        self.events.toast(ToastLevel::Warning, text);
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
            self.say_route_over();
        }
    }

    /// Whether this app, which should be in front, has a route. `None` when that
    /// cannot be told now.
    pub async fn has_route(&self, app: NavApp) -> Option<bool> {
        if self.is_navigating() || self.is_under_way() {
            return Some(true);
        }
        self.shows_route(app).await
    }

    /// What its screen says about that, whatever is believed.
    pub(crate) async fn shows_route(&self, app: NavApp) -> Option<bool> {
        let control = self.control().ok()?;
        let _turn = self.turn.try_lock().ok()?;
        match look_at(control, app).await {
            Shown::Route => Some(true),
            Shown::Plain => Some(false),
            Shown::Other | Shown::Nothing => None,
        }
    }
}
