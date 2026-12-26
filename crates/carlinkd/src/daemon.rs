//! Start-up, wiring and shutdown (ARCHITECTURE section 6).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Context;
use carlink_airplay::{CarPlayService, SessionIo};
use carlink_apps::AppsDeps;
use carlink_assistant::tools::{CarTools, ToolDeps, serve_http};
use carlink_assistant::{Assistant, AssistantDeps};
use carlink_core::config::CurrentConfig;
use carlink_core::pictures::PictureMeter;
use carlink_core::task::keep_running;
use carlink_core::{
    Config, CoreEvent, EventBus, LocalAudio, MusicPlayer, Shutdown, ShutdownHandle, ToastLevel,
    VehicleBus, VoiceTrigger,
};
use carlink_media::AudioGraph;
use carlink_phone::PhoneDeps;
use carlink_usb::UsbLink;
use carlink_vehicle::VehicleHub;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, watch as watch_channel};
use tokio::task::JoinHandle;

use crate::hub::Hub;
use crate::link::{Link, Milestones, Notes};
use crate::media::Media;
use crate::phone_sound::{self, EitherMusic, PhoneSound};
use crate::places::{self, Places};
use crate::resume::{self, Resume};
use crate::settings::Settings;
use crate::tasks::Tasks;
use crate::watch::Sources;
use crate::wifi::{self, Wifi};
use crate::{audio, calls, flush, input, ipc, link, setup, shell, simulate, watch, watchdog};

/// Longest wait for the USB side to give the port back. systemd allows 15 s
/// for the whole stop.
const USB_STOP: Duration = Duration::from_secs(10);

/// Longest wait for the assistant to write its cost record, and the like.
const TASK_STOP: Duration = Duration::from_secs(3);

/// What to run.
pub struct Options {
    /// With the made-up car.
    pub simulate: bool,
    /// Stop after this time and judge the session.
    pub simulate_for: Option<Duration>,
    /// Screen of the made-up car, pixels.
    pub simulate_size: (u32, u32),
    /// The way the made-up car drives.
    pub simulate_drive: Option<std::path::PathBuf>,
    /// What `settings::overlay` applied to the configuration.
    pub saved: BTreeMap<String, serde_json::Value>,
    /// Parts of the configuration file could not be used; the log names them.
    pub damaged_config: bool,
    /// Where systemd wants to hear that the daemon still moves.
    pub watchdog: Option<watchdog::Notifier>,
}

/// Said once when the screen is there.
const DAMAGED_CONFIG: &str =
    "The settings file on the Pi is damaged. Default values are used for the broken parts.";

/// Starts a task that begins again when it panics.
fn restarting<F>(name: &'static str, stop: &Shutdown, make: impl FnMut() -> F + Send + 'static)
where
    F: Future<Output = ()> + Send + 'static,
{
    restarting_on(&Handle::current(), name, stop, make);
}

/// The same in another runtime.
fn restarting_on<F>(
    runtime: &Handle,
    name: &'static str,
    stop: &Shutdown,
    make: impl FnMut() -> F + Send + 'static,
) where
    F: Future<Output = ()> + Send + 'static,
{
    runtime.spawn(keep_running(name, stop.clone(), make));
}

/// Logs how a service ended that the car can do without.
fn log_end<E: std::fmt::Display>(name: &'static str, ended: Result<(), E>) {
    match ended {
        Ok(()) => tracing::info!(service = name, "stopped"),
        Err(e) => tracing::error!(service = name, error = %e, "stopped with an error"),
    }
}

/// Runs the assistant. A panic in it costs one conversation, not the CarPlay
/// session: the next voice press finds a new one.
async fn run_assistant(
    cfg: CurrentConfig,
    deps: AssistantDeps,
    triggers: mpsc::Receiver<VoiceTrigger>,
    stop: Shutdown,
) {
    let triggers = Arc::new(tokio::sync::Mutex::new(triggers));
    let mut again = false;
    keep_running("assistant", stop.clone(), move || {
        if std::mem::replace(&mut again, true) {
            // The conversation that broke off can no longer clear these.
            deps.events.publish(CoreEvent::MediaInterrupted(false));
            deps.events
                .publish(CoreEvent::Assistant(Default::default()));
        }
        let (cfg, deps) = (cfg.clone(), deps.clone());
        let (triggers, stop) = (triggers.clone(), stop.clone());
        async move {
            let (press, presses) = mpsc::channel(1);
            let run = Assistant::new(cfg, deps).run(presses, stop);
            let pass_on = async move {
                let mut triggers = triggers.lock().await;
                while let Some(trigger) = triggers.recv().await {
                    if press.send(trigger).await.is_err() {
                        break;
                    }
                }
            };
            tokio::pin!(run);
            let ended = tokio::select! {
                ended = &mut run => ended,
                () = pass_on => run.await,
            };
            log_end("assistant", ended);
        }
    })
    .await;
}

/// Shows `text` once a screen is connected; a message before that is lost.
async fn tell_the_screen(hub: Arc<Hub>, events: EventBus, text: &'static str, mut stop: Shutdown) {
    while !hub.has_screen() {
        tokio::select! {
            () = stop.wait() => return,
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
    // The first picture comes a moment after the connection.
    tokio::time::sleep(Duration::from_secs(3)).await;
    events.toast(ToastLevel::Warning, text);
}

/// Resolves on SIGTERM, SIGINT or Ctrl-C. On Unix a signal counts from this
/// call on, also before the future is awaited.
// Elsewhere there is nothing to do before the wait, which reads as an `async fn`.
#[cfg_attr(not(unix), allow(clippy::manual_async_fn))]
fn stop_signal() -> impl Future<Output = ()> {
    #[cfg(unix)]
    let signals = {
        use tokio::signal::unix::{SignalKind, signal};
        signal(SignalKind::terminate())
            .and_then(|term| Ok((term, signal(SignalKind::interrupt())?)))
            .inspect_err(|e| tracing::error!(error = %e, "no signal handler"))
    };
    async move {
        #[cfg(unix)]
        if let Ok((mut term, mut int)) = signals {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            return;
        }
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Runs the daemon until a signal, or until the simulation time is over.
/// Fails when the simulated session was not complete.
pub async fn run(cfg: Config, options: Options) -> anyhow::Result<()> {
    let cfg = Arc::new(cfg);
    // A stop during the start must still give the USB port back.
    let stopped = stop_signal();
    // Before the phone appears on the bus: without this address the daemon ends,
    // and the car must not see a phone that comes and goes with every restart.
    let listener = ipc::bind(&cfg.shell.ipc_addr)
        .await
        .with_context(|| format!("listening on {}", cfg.shell.ipc_addr))?;
    let settings = Arc::new(Settings::new(cfg.clone(), options.saved));
    let events = EventBus::default();
    let vehicle_bus = VehicleBus::new(cfg.vehicle.max_age_ms);
    let (stop, shutdown) = ShutdownHandle::new();
    let hub = Hub::new(cfg.shell.arrival_banner_s);
    let vitals = Arc::new(watchdog::Vitals::default());
    let (tasks, mut lost) = Tasks::new(shutdown.clone(), vitals.clone());
    if let Some(notifier) = options.watchdog {
        let hub = hub.clone();
        let look = move || hub.read(|_| ());
        tokio::spawn(watchdog::run(notifier, vitals.clone(), look));
    }
    let milestones = Arc::new(Milestones::default());

    // Subscribed before anything can publish.
    let hub_events = events.subscribe();
    let display_events = events.subscribe();
    let judge_events = events.subscribe();

    // The phone must appear on the bus as early as possible: the car may give
    // up on a slow one. A host phase waits in this channel until the rest is up.
    let (sessions_tx, sessions) = mpsc::channel(1);
    let car = if options.simulate {
        Some(simulate::Car::start(options.simulate_size).await?)
    } else {
        None
    };
    let usb = if options.simulate {
        let drive = match &options.simulate_drive {
            Some(path) => simulate::read_drive(path)?,
            None => Default::default(),
        };
        tokio::spawn(simulate::usb(sessions_tx, drive, shutdown.clone()))
    } else {
        let usb = UsbLink::new(cfg.clone(), events.clone()).run(sessions_tx, shutdown.clone());
        if cfg!(target_os = "linux") {
            tasks.service("usb", usb)
        } else {
            // There is no USB side on a development machine, the rest still runs.
            tokio::spawn(async move { log_end("usb", usb.await) })
        }
    };

    let vehicle = VehicleHub::new(cfg.clone(), vehicle_bus.clone(), events.clone());
    {
        // After a restart only the feed of car positions to gpsd is missing.
        let (vehicle, stop) = (vehicle.clone(), shutdown.clone());
        restarting("vehicle", &shutdown, move || {
            let run = vehicle.clone().run(stop.clone());
            async move { log_end("vehicle", run.await) }
        });
    }

    // Picture, touch and the CarPlay session.
    let (video_tx, video) = mpsc::channel(cfg.carplay.video.queue_frames.max(1));
    let (video_requests, video_requests_rx) = mpsc::channel(8);
    let (media_tx, media_audio) = mpsc::channel(16);
    let (nav_tx, nav_audio) = mpsc::channel(16);
    let (alert_tx, alert_audio) = mpsc::channel(16);
    let (input_tx, input_rx) = mpsc::channel(64);
    let (passthrough_tx, passthrough) = mpsc::channel(16);
    let pictures = Arc::new(PictureMeter::default());
    let standby = watch::standby(&hub, &cfg);
    let (display_tx, display) = watch_channel::channel(Some(standby));
    tasks.needed(
        "display",
        watch::display(display_events, display_tx, cfg.clone(), shutdown.clone()),
    );
    tasks.service(
        "video",
        carlink_media::run_video(
            cfg.clone(),
            video_requests_rx,
            video_tx,
            pictures.clone(),
            shutdown.clone(),
        ),
    );
    tasks.service(
        "touch",
        carlink_media::run_input(
            cfg.clone(),
            display.clone(),
            input_rx,
            passthrough_tx,
            shutdown.clone(),
        ),
    );
    // Kept until the end of this function.
    let sound_thread = audio::SoundThread::start()
        .inspect_err(|e| tracing::warn!(error = %e, "no thread for the sound alone"))
        .ok();
    let sound_runtime = sound_thread
        .as_ref()
        .map_or_else(Handle::current, |t| t.runtime().clone());
    let (carplay_service, carplay) = CarPlayService::new(
        cfg.clone(),
        SessionIo {
            video,
            video_requests,
            media_audio,
            nav_audio,
            alert_audio,
            input: input_tx.clone(),
            events: events.clone(),
            vehicle: vehicle_bus.clone(),
        },
    );
    let carplay_service = carplay_service.audio_on(sound_runtime.clone());
    let (links, links_rx) = mpsc::channel(1);
    let carplay_task = tasks.service("carplay", carplay_service.run(links_rx, shutdown.clone()));

    // Local audio, apps and phone do not depend on each other.
    let (graph, apps) = tokio::join!(
        AudioGraph::start(cfg.clone(), shutdown.clone()),
        carlink_apps::start(
            cfg.clone(),
            AppsDeps {
                vehicle: vehicle_bus.clone(),
                events: events.clone(),
                pictures,
            },
            shutdown.clone(),
        ),
    );
    let apps = match apps.context("starting the apps") {
        Ok(apps) => apps,
        Err(e) => return Err(give_up(&stop, usb, vec![carplay_task], e).await),
    };
    let graph: Arc<dyn LocalAudio> = match graph {
        Ok(graph) => graph,
        Err(e) => {
            tracing::error!(error = %e, "no sound: the audio settings cannot work");
            Arc::new(audio::NoAudio)
        }
    };
    let media_sounds = Arc::new(AtomicBool::new(false));
    for (name, sink, gate_ms, out, sounds) in [
        (
            "media sound",
            &cfg.media.media_sink,
            cfg.media.silence_gate_ms,
            media_tx,
            media_sounds.clone(),
        ),
        (
            "prompt sound",
            &cfg.media.nav_sink,
            cfg.media.silence_gate_ms,
            nav_tx,
            Arc::default(),
        ),
        (
            "alert sound",
            &cfg.media.alert_sink,
            audio::alert_gate_ms(cfg.media.silence_gate_ms),
            alert_tx,
            Arc::default(),
        ),
    ] {
        let (graph, sink, stop) = (graph.clone(), sink.clone(), shutdown.clone());
        restarting_on(&sound_runtime, name, &shutdown, move || {
            audio::pump(
                graph.clone(),
                sink.clone(),
                gate_ms,
                out.clone(),
                sounds.clone(),
                stop.clone(),
            )
        });
    }
    let speech = Arc::new(carplay.clone());
    let phone = match carlink_phone::start(
        cfg.clone(),
        PhoneDeps {
            events: events.clone(),
            speech: speech.clone(),
            audio: graph.clone(),
            settings: settings.watch(),
        },
        shutdown.clone(),
    )
    .await
    .context("starting the phone")
    {
        Ok(phone) => phone,
        Err(e) => return Err(give_up(&stop, usb, vec![carplay_task], e).await),
    };

    let sound = PhoneSound::new(phone_sound::Deps {
        hub: hub.clone(),
        phone: phone.music.clone(),
        music: apps.music.clone(),
        video: apps.video.clone(),
        android: apps.android.clone(),
        wishes: apps.wishes.clone(),
        events: events.clone(),
        player: apps.player.clone(),
        settings: settings.watch(),
    });
    let music: Arc<dyn MusicPlayer> = Arc::new(EitherMusic(sound.clone()));
    let (moves, stop_rx) = (sound.clone(), shutdown.clone());
    restarting("phone music to Spotify", &shutdown, move || {
        moves.clone().move_music(stop_rx.clone())
    });
    let (sink, bus, stop_rx) = (
        cfg.media.media_sink.clone(),
        events.clone(),
        shutdown.clone(),
    );
    restarting("phone sound", &shutdown, move || {
        let (sound, graph) = (sound.clone(), graph.clone());
        sound.run(graph, sink.clone(), bus.subscribe(), stop_rx.clone())
    });

    // Voice.
    let (triggers, triggers_rx) = mpsc::channel(8);
    let deps = AssistantDeps {
        speech,
        navigator: apps.navigator.clone(),
        music: music.clone(),
        video: apps.video.clone(),
        telephony: phone.telephony.clone(),
        launcher: apps.launcher.clone(),
        vehicle: vehicle_bus.clone(),
        events: events.clone(),
    };
    let assistant_task = tokio::spawn(run_assistant(
        settings.watch(),
        deps,
        triggers_rx,
        shutdown.clone(),
    ));
    if cfg.mcp.http_enabled {
        let tools = CarTools::immediate(
            settings.watch(),
            ToolDeps {
                navigator: apps.navigator.clone(),
                music: music.clone(),
                video: apps.video.clone(),
                telephony: phone.telephony.clone(),
                launcher: apps.launcher.clone(),
                vehicle: vehicle_bus.clone(),
            },
        );
        let (tools, cfg, stop) = (Arc::new(tools), cfg.clone(), shutdown.clone());
        restarting("mcp", &shutdown, move || {
            let (tools, cfg, stop) = (tools.clone(), cfg.clone(), stop.clone());
            async move { log_end("mcp", serve_http(tools, &cfg.mcp, stop).await) }
        });
    }

    // Buttons and calls.
    let media = Media {
        hub: hub.clone(),
        music: music.clone(),
        video: apps.video.clone(),
    };
    let (calls_tx, calls_rx) = mpsc::channel(8);
    tasks.needed(
        "call requests",
        calls::control(
            phone.telephony.clone(),
            events.clone(),
            calls_rx,
            shutdown.clone(),
        ),
    );
    // Ends when the task behind the phone is gone, so it stands for both.
    tasks.needed(
        "phone",
        calls::follow(
            phone.telephony.watch_calls(),
            carplay.clone(),
            shutdown.clone(),
        ),
    );
    tasks.needed(
        "buttons",
        input::run(
            input::Buttons {
                media: media.clone(),
                launcher: apps.launcher.clone(),
                calls: calls_tx.clone(),
                triggers: triggers.clone(),
                events: events.clone(),
            },
            passthrough,
            shutdown.clone(),
        ),
    );

    // The car screen's state and its connection.
    let refresh = Arc::new(Notify::new());
    let clock: Arc<dyn resume::Clock> = Arc::new(resume::CarClock::new(
        vehicle_bus.clone(),
        cfg.vehicle.max_age_ms,
    ));
    let wifi = Wifi::default();
    if !options.simulate {
        let deps = wifi::Deps {
            hub: hub.clone(),
            events: events.clone(),
            file: cfg.general.data_dir.join("wifi.json"),
        };
        let (wifi, interface) = (wifi.clone(), cfg.http.interface.clone());
        let stop = shutdown.clone();
        restarting("Wi-Fi", &shutdown, move || {
            wifi.clone()
                .run(deps.clone(), interface.clone(), stop.clone())
        });
    }
    let sources = Arc::new(Sources {
        clock: clock.clone(),
        wifi: wifi.clone(),
        hub: hub.clone(),
        events: events.clone(),
        settings: settings.clone(),
        refresh: refresh.clone(),
        launcher: apps.launcher.clone(),
        android: apps.android.clone(),
        navigator: apps.navigator.clone(),
        video: apps.video.clone(),
        telephony: phone.telephony.clone(),
        vehicle: vehicle_bus.clone(),
        carplay: carplay.clone(),
    });
    hub.show(carlink_core::ShellEvent::Spotify(apps.spotify.status()));
    tasks.needed(
        "screen state",
        watch::events(sources.clone(), hub_events, shutdown.clone()),
    );
    let (src, stop_rx) = (sources.clone(), shutdown.clone());
    restarting("vehicle state", &shutdown, move || {
        watch::vehicle(src.clone(), stop_rx.clone())
    });
    let (src, stop_rx) = (sources.clone(), shutdown.clone());
    restarting("video state", &shutdown, move || {
        watch::video(src.clone(), stop_rx.clone())
    });
    let (src, chosen, stop_rx) = (
        sources.clone(),
        apps.shorts_autoplay.clone(),
        shutdown.clone(),
    );
    restarting("autoplay of Shorts", &shutdown, move || {
        let (settings, refresh) = (src.settings.clone(), src.refresh.clone());
        watch::shorts_autoplay(settings, refresh, chosen.clone(), stop_rx.clone())
    });
    let (src, stop_rx) = (sources.clone(), shutdown.clone());
    restarting("sign-in state", &shutdown, move || {
        watch::sign_in(src.clone(), stop_rx.clone())
    });
    if cfg.apps.starlink.enabled {
        let (screen, stop_rx) = (hub.clone(), shutdown.clone());
        let addr = cfg.apps.starlink.dish_addr.clone();
        restarting("Starlink dish", &shutdown, move || {
            watch::starlink(screen.clone(), addr.clone(), stop_rx.clone())
        });
    }
    let stop_rx = shutdown.clone();
    restarting("settings state", &shutdown, move || {
        watch::settings(sources.clone(), stop_rx.clone())
    });
    let (screen, stop_rx) = (hub.clone(), shutdown.clone());
    let (http, bluetooth) = (apps.pairing.watch(), phone.bluetooth.watch());
    restarting("pairing state", &shutdown, move || {
        watch::pairing(
            screen.clone(),
            http.clone(),
            bluetooth.clone(),
            stop_rx.clone(),
        )
    });
    if let Some(turns) = apps.turns.clone() {
        let (screen, stop_rx) = (hub.clone(), shutdown.clone());
        restarting("next turn", &shutdown, move || {
            watch::turns(screen.clone(), turns.clone(), stop_rx.clone())
        });
    }
    let hints = Arc::new(setup::Hints::default());
    apps.setup.attach(Arc::new(setup::Host {
        hub: hub.clone(),
        settings: settings.clone(),
        bluetooth: phone.bluetooth.clone(),
        refresh: refresh.clone(),
        hints: hints.clone(),
        screen: setup::Screen {
            media: cfg.media.clone(),
            input: input_tx.clone(),
            display,
            launcher: apps.launcher.clone(),
            video: apps.video.clone(),
            router: apps.router.clone(),
            drawing: tokio::sync::Mutex::default(),
            finger: tokio::sync::Mutex::default(),
        },
    }));
    let (screen, bus, stop_rx) = (hub.clone(), events.clone(), shutdown.clone());
    restarting("power supply", &shutdown, move || {
        watch::power(screen.clone(), bus.clone(), "/sys".into(), stop_rx.clone())
    });
    let (bus, stop_rx) = (events.clone(), shutdown.clone());
    restarting("hints", &shutdown, move || {
        hints.clone().follow(bus.clone(), stop_rx.clone())
    });
    let (seen, bus, stop_rx) = (settings.watch(), events.clone(), shutdown.clone());
    let (truck, folder) = (vehicle_bus.clone(), cfg.general.data_dir.clone());
    let (tell, braces) = tokio::sync::watch::channel(false);
    let tell = Arc::new(tell);
    restarting("write out", &shutdown, move || {
        flush::run(
            seen.clone(),
            truck.clone(),
            bus.clone(),
            folder.clone(),
            tell.clone(),
            stop_rx.clone(),
        )
    });
    let (android, stop_rx) = (apps.android.clone(), shutdown.clone());
    let removed = Arc::new(tokio::sync::Notify::new());
    let gone = removed.clone();
    restarting("good copies", &shutdown, move || {
        let android = android.clone();
        let copy = move |anew| {
            let android = android.clone();
            async move { android.keep_files(anew).await }
        };
        flush::keep(braces.clone(), gone.clone(), copy, stop_rx.clone())
    });
    let places = Places::new(places::Deps {
        hub: hub.clone(),
        settings: settings.clone(),
        vehicle: vehicle_bus.clone(),
        clock: clock.clone(),
        maps: apps.maps.clone(),
        file: cfg.general.data_dir.join("usual_places.json"),
    });
    apps.maps.learns_from(places.clone());
    let (learns, stop_rx) = (places.clone(), shutdown.clone());
    restarting("usual places", &shutdown, move || {
        learns.clone().run(stop_rx.clone())
    });
    let last_drive = Resume::new(resume::Deps {
        hub: hub.clone(),
        events: events.clone(),
        settings: settings.clone(),
        launcher: apps.launcher.clone(),
        music: music.clone(),
        android: apps.android.clone(),
        routes: Arc::new(apps.router.clone()),
        car: Arc::new(carplay.clone()),
        clock,
        sounds: media_sounds,
        wishes: apps.wishes.clone(),
        boot: resume::boot_id(),
    });
    let stop_rx = shutdown.clone();
    let last_drive = tokio::spawn(keep_running("last drive", shutdown.clone(), move || {
        last_drive.clone().run(stop_rx.clone())
    }));
    let account_window = apps.account_window;
    let services = Arc::new(ipc::Services {
        hub: hub.clone(),
        events: events.clone(),
        settings,
        refresh,
        triggers,
        navigator: apps.navigator,
        music,
        video: apps.video,
        launcher: apps.launcher,
        telephony: phone.telephony,
        carplay: carplay.clone(),
        router: apps.router,
        pairing: apps.pairing,
        bluetooth: phone.bluetooth,
        spotify: apps.spotify,
        android: apps.android,
        wifi,
        places,
        removed,
    });
    tasks.needed(
        "screen connection",
        ipc::serve(services, listener, shutdown.clone()),
    );
    if cfg.shell.spawn {
        let (cfg, stop) = (cfg.clone(), shutdown.clone());
        restarting("shell", &shutdown, move || {
            shell::keep_running(cfg.clone(), stop.clone())
        });
    }
    if options.damaged_config {
        tokio::spawn(tell_the_screen(
            hub.clone(),
            events.clone(),
            DAMAGED_CONFIG,
            shutdown.clone(),
        ));
    }

    // From here on the car gets answers.
    let run = link::run(
        Arc::new(Link {
            cfg: cfg.clone(),
            hub,
            events,
            links,
            carplay,
            input: input_tx,
            vehicle,
            vehicle_bus,
            calls: calls_tx,
            media,
            turns: apps.turns.clone(),
            fixed_hint: car.as_ref().map(simulate::Car::hint),
            milestones: milestones.clone(),
            notes: Notes::start(&cfg),
        }),
        sessions,
        shutdown.clone(),
    );
    let host = tasks.needed("link", run);
    vitals.up();
    tracing::info!("carlinkd is up");

    let mut failure = None;
    let problems = match (&car, options.simulate_for) {
        (Some(car), Some(time)) => tokio::select! {
            () = stopped => vec!["interrupted".to_owned()],
            Some(what) = lost.recv() => vec![what],
            problems = simulate::judge(car, judge_events, &milestones, time) => problems,
        },
        _ => {
            drop(judge_events);
            tokio::select! {
                () = stopped => {}
                Some(what) = lost.recv() => failure = Some(what),
            }
            Vec::new()
        }
    };

    tracing::info!("stopping");
    // The truck cuts the power soon after the USB port is given back.
    flush::at_stop(&cfg.general.data_dir).await;
    stop.trigger();
    let others = vec![
        host,
        carplay_task,
        assistant_task,
        last_drive,
        account_window,
    ];
    finish(usb, others).await;
    if let Some(what) = failure {
        // systemd starts the daemon again.
        anyhow::bail!("{what}");
    }
    if problems.is_empty() {
        if options.simulate_for.is_some() {
            tracing::info!("the simulated session was complete");
        }
        Ok(())
    } else {
        anyhow::bail!("the simulated session failed: {}", problems.join("; "))
    }
}

/// Ends a start that failed, in the regular way, and hands the reason back.
async fn give_up(
    stop: &ShutdownHandle,
    usb: JoinHandle<()>,
    others: Vec<JoinHandle<()>>,
    error: anyhow::Error,
) -> anyhow::Error {
    stop.trigger();
    finish(usb, others).await;
    error
}

/// Waits for what must not be cut off. The USB side comes with its own, longer
/// time: a gadget that is left bound makes the car think the phone hangs.
async fn finish(usb: JoinHandle<()>, others: Vec<JoinHandle<()>>) {
    let others = async {
        for task in others {
            if tokio::time::timeout(TASK_STOP, task).await.is_err() {
                tracing::warn!("a service did not stop in time");
            }
        }
    };
    let (usb, ()) = tokio::join!(tokio::time::timeout(USB_STOP, usb), others);
    if usb.is_err() {
        tracing::error!("the USB side did not stop in time");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn a_failed_start_waits_for_the_usb_side() {
        let (stop, mut shutdown) = ShutdownHandle::new();
        let given_back = Arc::new(AtomicBool::new(false));
        let done = given_back.clone();
        let usb = tokio::spawn(async move {
            shutdown.wait().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            done.store(true, Ordering::SeqCst);
        });
        let error = give_up(&stop, usb, Vec::new(), anyhow::anyhow!("no apps")).await;
        assert!(given_back.load(Ordering::SeqCst), "the port is given back");
        assert_eq!(error.to_string(), "no apps");
    }
}
