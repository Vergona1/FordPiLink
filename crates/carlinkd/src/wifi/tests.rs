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
}

type Shared = Arc<Lock<World>>;

struct Fake(Shared);

impl Fake {
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
}

impl World {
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
        let world = self.world();
        if world.broken {
            return Err(ServiceError::backend("gone"));
        }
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

    async fn add(&mut self, network: &NewNetwork) -> ServiceResult<()> {
        let mut world = self.world();
        world.done.push(format!("add {}", network.name));
        world.sight.known.push(Profile {
            id: network.id.clone(),
            name: network.name.clone(),
        });
        let password = network.password.as_ref().map(WifiPassword::expose);
        if password.is_none_or(|p| p == GOOD) {
            world.works.push(network.id.clone());
        }
        Ok(())
    }

    async fn forget(&mut self, id: &str) -> ServiceResult<()> {
        let mut world = self.world();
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
    assert!(kept.chosen.is_some() && kept.trying.is_none());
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
        let state = bench.wait(1).await;
        assert_eq!(state.trouble(name), Some(why));
        assert_eq!(state.joined.as_deref(), Some("Truck"));
    }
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
        trying: Some("id-Home".into()),
    };
    let bench = Bench::new(here, &["Truck"], Some(kept));
    let state = bench.wait(20).await;
    assert_eq!(state.joined.as_deref(), Some("Truck"));
    assert_eq!(bench.known(), ["Truck"]);
    let kept = Kept::read(&bench.deps.file);
    assert_eq!(
        (kept.chosen.as_deref(), kept.trying),
        (Some("id-Truck"), None)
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
