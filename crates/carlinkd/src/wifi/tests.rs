#![allow(clippy::unwrap_used)]

use std::sync::Mutex as Lock;

use carlink_core::ShutdownHandle;
use carlink_core::apps::{CallState, CallStatus};

use super::plan::tests::{around, known};
use super::*;

const GOOD: &str = "good password";

/// The world around the made-up radio.
struct World {
    sight: Sight,
    /// Networks of which the router lets us in.
    works: Vec<String>,
    /// Everything that was asked for.
    done: Vec<String>,
    /// Why the next joins fail.
    why: WifiTrouble,
    broken: bool,
    /// Nothing can be removed.
    stuck: bool,
    /// NetworkManager refuses to join for us.
    refuses: bool,
    /// Until when NetworkManager is busy with a network that does not work.
    busy: Option<Instant>,
}

type Shared = Arc<Lock<World>>;

struct Fake(Shared);

impl Fake {
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
}

impl World {
    /// NetworkManager without anybody: it joins the first known network in range, and
    /// again the same one when that fails.
    fn by_itself(&mut self) {
        if let Some(until) = self.busy {
            if Instant::now() < until {
                return;
            }
            self.busy = None;
            self.sight.phase = Phase::Idle;
            self.sight.joined = None;
        }
        if !self.sight.by_itself || self.sight.phase != Phase::Idle || !self.sight.on {
            return;
        }
        let known = self.sight.known.clone();
        let first = known.iter().find(|p| self.sight.around(&p.name).is_some());
        if let Some(first) = first {
            self.done.push(format!("itself {}", first.name));
            if !self.arrive(&first.id) {
                self.sight.phase = Phase::Busy;
                self.sight.joined = Some(first.clone());
                self.busy = Some(Instant::now() + Duration::from_secs(45));
            }
        }
    }

    fn arrive(&mut self, id: &str) -> bool {
        let profile = self.sight.known.iter().find(|p| p.id == id).cloned();
        let there = profile.filter(|p| {
            self.works.contains(&p.id)
                && (self.sight.around(&p.name).is_some() || p.name == "Ghost")
        });
        let Some(profile) = there else {
            self.sight.phase = Phase::Idle;
            self.sight.joined = None;
            self.sight.online = Some(false);
            return false;
        };
        self.sight.phase = Phase::Joined;
        self.sight.joined = Some(profile);
        self.sight.online = Some(true);
        true
    }
}

#[async_trait]
impl Radio for Fake {
    async fn look(&mut self) -> ServiceResult<Sight> {
        let mut world = self.world();
        if world.broken {
            return Err(ServiceError::backend("gone"));
        }
        world.by_itself();
        Ok(world.sight.clone())
    }

    async fn changed(&mut self) {
        std::future::pending().await
    }

    async fn scan(&mut self) -> ServiceResult<()> {
        self.world().done.push("scan".into());
        Ok(())
    }

    async fn check(&mut self) -> ServiceResult<()> {
        self.world().done.push("check".into());
        Ok(())
    }

    async fn set_on(&mut self, on: bool) -> ServiceResult<()> {
        let mut world = self.world();
        world.done.push(format!("on {on}"));
        world.sight.on = on;
        world.sight.joined = None;
        world.sight.phase = if on { Phase::Idle } else { Phase::Asleep };
        Ok(())
    }

    async fn set_by_itself(&mut self, on: bool) -> ServiceResult<()> {
        self.world().sight.by_itself = on;
        Ok(())
    }

    async fn add(&mut self, network: &NewWifi) -> ServiceResult<()> {
        let mut world = self.world();
        world.done.push(format!("add {}", network.name));
        world.sight.known.push(Profile {
            id: network.id.clone(),
            name: network.name.clone(),
            hidden: network.hidden,
        });
        let password = network.password.as_ref().map(WifiPassword::expose);
        if password.is_none_or(|p| p == GOOD) {
            world.works.push(network.id.clone());
        }
        Ok(())
    }

    async fn forget(&mut self, id: &str) -> ServiceResult<()> {
        let mut world = self.world();
        if world.stuck {
            world.done.push("stuck".into());
            return Err(ServiceError::backend("not now"));
        }
        let gone = world.sight.known.iter().position(|p| p.id == id);
        if let Some(gone) = gone {
            let gone = world.sight.known.remove(gone);
            world.done.push(format!("forget {}", gone.name));
        }
        Ok(())
    }

    async fn start(&mut self, id: &str) -> ServiceResult<()> {
        let mut world = self.world();
        world.done.push(format!("start {id}"));
        if world.refuses {
            return Err(ServiceError::backend("not for you"));
        }
        world.arrive(id);
        Ok(())
    }

    async fn join(&mut self, id: &str, _: Duration) -> Result<(), WifiTrouble> {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let mut world = self.world();
        world.done.push("join".into());
        if world.arrive(id) {
            Ok(())
        } else {
            Err(world.why)
        }
    }
}

struct Bench {
    wifi: Wifi,
    world: Shared,
    deps: Deps,
    _dir: tempfile::TempDir,
    _stop: ShutdownHandle,
}

impl Bench {
    /// `kept` is what the last run left behind.
    fn new(sight: Sight, works: &[&str], kept: Option<Kept>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let deps = Deps {
            hub: Hub::new(20),
            events: EventBus::default(),
            file: dir.path().join("wifi.json"),
        };
        if let Some(kept) = kept {
            kept.write(&deps.file);
        }
        let world = Arc::new(Lock::new(World {
            sight,
            works: works.iter().map(|w| format!("id-{w}")).collect(),
            done: Vec::new(),
            why: WifiTrouble::WrongPassword,
            broken: false,
            stuck: false,
            refuses: false,
            busy: None,
        }));
        let (stop, shutdown) = ShutdownHandle::new();
        let wifi = Wifi::default();
        let radio = world.clone();
        let connect = move || {
            let radio = radio.clone();
            async move {
                if radio.lock().unwrap().broken {
                    return Err(ServiceError::unavailable("no bus"));
                }
                Ok(Fake(radio))
            }
        };
        tokio::spawn(wifi.clone().follow(deps.clone(), connect, shutdown));
        Self {
            wifi,
            world,
            deps,
            _dir: dir,
            _stop: stop,
        }
    }

    async fn wait(&self, seconds: u64) -> WifiState {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        self.wifi.state.borrow().clone()
    }

    fn done(&self) -> Vec<String> {
        std::mem::take(&mut self.world.lock().unwrap().done)
    }

    fn join(&self, name: &str, password: Option<&str>, hidden: bool) {
        let join = WifiCommand::Join {
            name: name.into(),
            password: password.map(WifiPassword::new),
            hidden,
        };
        self.wifi.send(join).unwrap();
    }

    fn known(&self) -> Vec<String> {
        let world = self.world.lock().unwrap();
        world.sight.known.iter().map(|p| p.name.clone()).collect()
    }
}

fn sight(joined: Option<&str>, networks: &[&str], names: &[&str]) -> Sight {
    Sight {
        on: true,
        by_itself: true,
        phase: if joined.is_some() {
            Phase::Joined
        } else {
            Phase::Idle
        },
        joined: joined.map(known),
        around: networks.iter().map(|n| around(n, 80)).collect(),
        known: names.iter().map(|n| known(n)).collect(),
        online: Some(joined.is_some()),
        router: None,
    }
}

#[tokio::test(start_paused = true)]
async fn the_router_goes_and_comes_and_the_car_joins_it_each_time() {
    let bench = Bench::new(
        sight(Some("Truck"), &["Truck"], &["Truck"]),
        &["Truck"],
        None,
    );
    assert_eq!(bench.wait(5).await.joined.as_deref(), Some("Truck"));
    assert_eq!(bench.done(), [""; 0], "a link that works is left alone");
    // A short stop, a night, two days.
    for away in [30, 10 * 3_600, 48 * 3_600] {
        let mut news = bench.deps.events.subscribe();
        {
            let mut world = bench.world.lock().unwrap();
            world.sight = sight(None, &[], &["Truck"]);
            world.sight.by_itself = false;
        }
        let state = bench.wait(away).await;
        assert_eq!((state.joined, state.online), (None, Some(false)));
        assert!(bench.done().iter().all(|d| d == "scan"));
        bench.world.lock().unwrap().sight.around = vec![around("Truck", 70)];
        let state = bench.wait(15).await;
        assert_eq!(state.joined.as_deref(), Some("Truck"), "after {away} s");
        assert!(std::iter::from_fn(|| news.try_recv().ok()).any(|e| e == CoreEvent::InternetBack));
        bench.done();
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_network_is_joined_and_kept() {
    let here = sight(Some("Truck"), &["Truck", "Home"], &["Truck"]);
    let bench = Bench::new(here, &["Truck"], None);
    bench.wait(1).await;
    bench.join("Home", Some(GOOD), false);
    let state = bench.wait(1).await;
    assert_eq!(state.joining.as_deref(), Some("Home"));
    let state = bench.wait(5).await;
    assert_eq!(state.joined.as_deref(), Some("Home"));
    assert_eq!((state.joining.clone(), state.failed.clone()), (None, None));
    assert!(state.network("Home").unwrap().known);
    assert_eq!(bench.known(), ["Truck", "Home"]);
    let kept = Kept::read(&bench.deps.file);
    assert!(kept.chosen.is_some() && kept.trying.is_empty());
    // Neither the name nor the password is with us.
    let text = std::fs::read_to_string(&bench.deps.file).unwrap();
    assert!(!text.contains("Home") && !text.contains(GOOD));
}

#[tokio::test(start_paused = true)]
async fn a_network_that_does_not_work_leaves_nothing_and_the_old_one_is_back() {
    for why in [
        WifiTrouble::WrongPassword,
        WifiTrouble::OutOfRange,
        WifiTrouble::NoAddress,
    ] {
        let here = sight(Some("Truck"), &["Truck", "Home"], &["Truck"]);
        let bench = Bench::new(here, &["Truck"], None);
        bench.world.lock().unwrap().why = why;
        bench.wait(1).await;
        bench.join("Home", Some("wrong password"), false);
        let state = bench.wait(8).await;
        assert_eq!(state.trouble("Home"), Some(why));
        assert_eq!(state.joined.as_deref(), Some("Truck"));
        assert_eq!(state.joining, None);
        assert_eq!(bench.known(), ["Truck"]);
        assert_eq!(Kept::read(&bench.deps.file), Kept::default());
        assert_eq!(
            bench.done(),
            ["add Home", "join", "forget Home", "start id-Truck"]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_password_replaces_the_old_one_only_when_it_works() {
    let here = sight(None, &["Home"], &["Home"]);
    let bench = Bench::new(here, &[], None);
    bench.wait(1).await;
    bench.join("Home", Some("wrong password"), false);
    bench.wait(8).await;
    assert_eq!(bench.known(), ["Home"], "the old one stays");
    assert_eq!(bench.world.lock().unwrap().sight.known[0].id, "id-Home");
    bench.join("Home", Some(GOOD), false);
    let state = bench.wait(8).await;
    assert_eq!(state.joined.as_deref(), Some("Home"));
    assert_eq!(state.failed, None);
    assert_eq!(bench.known(), ["Home"]);
    assert_ne!(bench.world.lock().unwrap().sight.known[0].id, "id-Home");
}

#[tokio::test(start_paused = true)]
async fn what_cannot_work_is_not_tried() {
    let mut here = sight(Some("Truck"), &["Truck", "Home", "Office"], &["Truck"]);
    here.around[2].key = Key::Unsupported;
    let bench = Bench::new(here, &["Truck"], None);
    bench.wait(1).await;
    for (name, password, why) in [
        ("Home", None, WifiTrouble::WrongPassword),
        ("Home", Some("short"), WifiTrouble::WrongPassword),
        ("Office", Some(GOOD), WifiTrouble::Unsupported),
        ("Gone", Some(GOOD), WifiTrouble::OutOfRange),
    ] {
        bench.join(name, password, false);
        // One that is not there is looked for once.
        let state = bench.wait(8).await;
        assert_eq!(state.trouble(name), Some(why));
        assert_eq!(state.joined.as_deref(), Some("Truck"));
    }
    assert_eq!(bench.done(), ["scan"]);
    // The one in use stays as it is.
    bench.join("Truck", None, false);
    assert_eq!(bench.wait(1).await.failed, None);
    assert_eq!(bench.done(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_hidden_network_is_joined_by_its_name() {
    let bench = Bench::new(sight(None, &[], &[]), &[], None);
    bench.wait(1).await;
    bench.join("Ghost", Some(GOOD), true);
    assert_eq!(bench.wait(5).await.joined.as_deref(), Some("Ghost"));
}

#[tokio::test(start_paused = true)]
async fn the_switch_stays_off_until_the_next_start() {
    let here = sight(Some("Truck"), &["Truck"], &["Truck"]);
    let bench = Bench::new(here, &["Truck"], None);
    bench.wait(1).await;
    bench.wifi.send(WifiCommand::SetOn { on: false }).unwrap();
    let state = bench.wait(3_600).await;
    assert!(!state.on && state.joined.is_none());
    assert_eq!(bench.done(), ["on false"]);
    let left = bench.world.lock().unwrap().sight.clone();
    // The next start finds it off.
    let bench = Bench::new(left, &["Truck"], None);
    let state = bench.wait(20).await;
    assert!(state.on);
    assert_eq!(state.joined.as_deref(), Some("Truck"));
}

#[tokio::test(start_paused = true)]
async fn a_network_that_was_being_tried_when_the_power_went_is_removed() {
    let here = sight(None, &["Truck", "Home"], &["Truck", "Home"]);
    let kept = Kept {
        chosen: Some("id-Truck".into()),
        trying: vec!["id-Home".into()],
    };
    let bench = Bench::new(here, &["Truck"], Some(kept));
    let state = bench.wait(20).await;
    assert_eq!(state.joined.as_deref(), Some("Truck"));
    assert_eq!(bench.known(), ["Truck"]);
    let kept = Kept::read(&bench.deps.file);
    assert_eq!(
        (kept.chosen.as_deref(), kept.trying),
        (Some("id-Truck"), Vec::new())
    );
}

#[tokio::test(start_paused = true)]
async fn it_looks_around_for_the_list_only_without_a_call() {
    let here = sight(Some("Truck"), &["Truck"], &["Truck"]);
    let bench = Bench::new(here, &["Truck"], None);
    bench.wait(60).await;
    assert_eq!(bench.done(), [""; 0]);
    let look = async || {
        for _ in 0..12 {
            bench.wifi.send(WifiCommand::Look).unwrap();
            bench.wait(5).await;
        }
        bench.done().len()
    };
    assert!((4..=6).contains(&look().await));
    let call = |status| {
        bench.deps.hub.show(ShellEvent::Call(CallState {
            status,
            ..CallState::default()
        }));
    };
    call(CallStatus::Active);
    assert_eq!(look().await, 0);
    call(CallStatus::Idle);
    assert!(look().await > 0);
    // The page was closed.
    bench.wait(20).await;
    bench.done();
    bench.wait(600).await;
    assert_eq!(bench.done(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn it_survives_the_end_of_the_service_below() {
    let here = sight(Some("Truck"), &["Truck"], &["Truck"]);
    let bench = Bench::new(here, &["Truck"], None);
    bench.wait(1).await;
    bench.world.lock().unwrap().broken = true;
    let state = bench.wait(60).await;
    assert_eq!(state, WifiState::default());
    let error = bench.wifi.send(WifiCommand::SetOn { on: true });
    assert!(error.is_err(), "nobody could do it");
    bench.world.lock().unwrap().broken = false;
    assert_eq!(bench.wait(10).await.joined.as_deref(), Some("Truck"));
}

#[tokio::test(start_paused = true)]
async fn networkmanager_does_not_choose_against_us() {
    // It would take "Stuck" first, and again for ever.
    let mut here = sight(
        None,
        &["Stuck", "Home", "Truck"],
        &["Stuck", "Home", "Truck"],
    );
    here.around[0].strength = 99;
    let kept = Kept {
        chosen: Some("id-Truck".into()),
        ..Kept::default()
    };
    let bench = Bench::new(here, &["Home", "Truck"], Some(kept));
    let state = bench.wait(70).await;
    assert_eq!(state.joined.as_deref(), Some("Truck"));
    assert_eq!(bench.done(), ["itself Stuck", "scan", "start id-Truck"]);
    // The next time it does not even begin. The chosen one fails, so another goes on.
    {
        let mut world = bench.world.lock().unwrap();
        world.works.retain(|w| w != "id-Truck");
        world.sight.phase = Phase::Idle;
        world.sight.joined = None;
        world.sight.online = Some(false);
    }
    let state = bench.wait(60).await;
    assert_eq!(state.joined.as_deref(), Some("Home"));
    let done = bench.done();
    assert!(done.iter().all(|d| !d.starts_with("itself")), "{done:?}");
    assert_eq!(
        done.iter().find(|d| *d != "scan").unwrap(),
        "start id-Truck"
    );
}

#[tokio::test(start_paused = true)]
async fn networkmanager_chooses_when_it_does_not_work_for_us() {
    let here = sight(None, &[], &["Truck"]);
    let bench = Bench::new(here, &["Truck"], None);
    bench.wait(5).await;
    assert!(!bench.world.lock().unwrap().sight.by_itself);
    {
        let mut world = bench.world.lock().unwrap();
        world.refuses = true;
        world.sight.around = vec![around("Truck", 70)];
    }
    let state = bench.wait(20).await;
    assert_eq!(state.joined.as_deref(), Some("Truck"));
    assert_eq!(bench.done().last().unwrap(), "itself Truck");
    // It is tried again later.
    bench.wait(LEFT_TO_IT.as_secs() + 10).await;
    assert!(!bench.world.lock().unwrap().sight.by_itself);
}

#[tokio::test(start_paused = true)]
async fn a_known_network_out_of_range_does_not_cost_the_link() {
    let here = sight(Some("Truck"), &["Truck"], &["Truck", "Home"]);
    let bench = Bench::new(here, &["Truck", "Home"], None);
    bench.wait(1).await;
    bench.join("Home", None, false);
    let state = bench.wait(1).await;
    assert_eq!(state.joining.as_deref(), Some("Home"));
    let state = bench.wait(8).await;
    assert_eq!(state.trouble("Home"), Some(WifiTrouble::OutOfRange));
    assert_eq!(state.joined.as_deref(), Some("Truck"));
    assert_eq!(bench.done(), ["scan"], "the link was not touched");
    // It was only not in the list yet.
    bench.wait(FRESH.as_secs()).await;
    bench.join("Home", None, false);
    bench.wait(1).await;
    let there = around("Home", 50);
    bench.world.lock().unwrap().sight.around.push(there);
    assert_eq!(bench.wait(12).await.joined.as_deref(), Some("Home"));
}

#[tokio::test(start_paused = true)]
async fn a_known_network_that_hides_can_be_tried() {
    let mut here = sight(Some("Truck"), &["Truck"], &["Truck", "Ghost"]);
    here.known[1].hidden = true;
    let bench = Bench::new(here, &["Truck", "Ghost"], None);
    assert!(bench.wait(1).await.network("Ghost").unwrap().hidden);
    bench.join("Ghost", None, false);
    assert_eq!(bench.wait(5).await.joined.as_deref(), Some("Ghost"));
}

#[tokio::test(start_paused = true)]
async fn the_screen_hears_the_same_refusal_twice() {
    let here = sight(Some("Truck"), &["Truck"], &["Truck"]);
    let bench = Bench::new(here, &["Truck"], None);
    bench.wait(1).await;
    let (_, mut screen) = bench.deps.hub.attach();
    for _ in 0..2 {
        while screen.try_recv().is_ok() {}
        bench.join("Gone", Some(GOOD), false);
        bench.wait(10).await;
        let told: Vec<_> = std::iter::from_fn(|| screen.try_recv().ok())
            .filter_map(|event| match &*event {
                ShellEvent::Wifi(state) => Some(state.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(told[0].joining.as_deref(), Some("Gone"));
        let last = told.last().unwrap();
        assert_eq!(last.joining, None);
        assert_eq!(last.trouble("Gone"), Some(WifiTrouble::OutOfRange));
    }
    // A command without any effect is answered too.
    while screen.try_recv().is_ok() {}
    bench.wifi.send(WifiCommand::SetOn { on: true }).unwrap();
    bench.wait(1).await;
    assert!(screen.try_recv().is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_network_that_could_not_be_removed_is_removed_later() {
    let here = sight(None, &["Home"], &["Truck", "Home"]);
    let kept = Kept {
        chosen: None,
        trying: vec!["id-Home".into()],
    };
    let mut here = here;
    here.by_itself = false;
    let bench = Bench::new(here, &[], Some(kept.clone()));
    bench.world.lock().unwrap().stuck = true;
    let state = bench.wait(60).await;
    assert_eq!(Kept::read(&bench.deps.file), kept, "the note stays");
    assert!(!state.network("Home").unwrap().known);
    let done = bench.done();
    assert!(done.iter().filter(|d| *d == "stuck").count() >= 5);
    assert!(done.iter().all(|d| !d.starts_with("start")), "{done:?}");
    bench.world.lock().unwrap().stuck = false;
    bench.wait(15).await;
    assert_eq!(bench.known(), ["Truck"]);
    assert_eq!(Kept::read(&bench.deps.file), Kept::default());
}

#[tokio::test(start_paused = true)]
async fn a_new_network_that_works_after_all_is_kept() {
    let here = sight(Some("Home"), &["Home"], &["Home"]);
    let kept = Kept {
        chosen: None,
        trying: vec!["id-Home".into()],
    };
    let bench = Bench::new(here, &["Home"], Some(kept));
    let state = bench.wait(30).await;
    assert_eq!(state.joined.as_deref(), Some("Home"));
    assert_eq!(bench.known(), ["Home"]);
    let kept = Kept::read(&bench.deps.file);
    assert_eq!(kept.chosen.as_deref(), Some("id-Home"));
    assert!(kept.trying.is_empty());
}

#[tokio::test(start_paused = true)]
async fn nothing_is_joined_during_a_call_but_what_the_owner_asks_for() {
    let mut here = sight(None, &["Truck", "Home"], &["Truck", "Home"]);
    here.by_itself = false;
    let bench = Bench::new(here, &["Truck", "Home"], None);
    let call = |status| {
        bench.deps.hub.show(ShellEvent::Call(CallState {
            status,
            ..CallState::default()
        }));
    };
    call(CallStatus::Active);
    bench.wait(1_200).await;
    assert_eq!(bench.done(), [""; 0]);
    bench.join("Home", None, false);
    assert_eq!(bench.wait(5).await.joined.as_deref(), Some("Home"));
}

#[tokio::test(start_paused = true)]
async fn a_forgotten_network_is_gone() {
    let here = sight(Some("Truck"), &["Truck", "Home"], &["Truck", "Home"]);
    let bench = Bench::new(here, &["Truck"], None);
    bench.wait(1).await;
    let name = "Home".to_owned();
    bench.wifi.send(WifiCommand::Forget { name }).unwrap();
    let state = bench.wait(3).await;
    assert_eq!(bench.known(), ["Truck"]);
    assert!(!state.network("Home").unwrap().known);
}
