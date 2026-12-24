//! Start-up, wiring and shutdown (ARCHITECTURE section 6).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use carlink_airplay::{CarPlayService, SessionIo};
use carlink_apps::AppsDeps;
use carlink_assistant::tools::{CarTools, ToolDeps, serve_http};
use carlink_assistant::{Assistant, AssistantDeps};
use carlink_core::{Config, EventBus, LocalAudio, ShutdownHandle, VehicleBus};
use carlink_media::AudioGraph;
use carlink_phone::PhoneDeps;
use carlink_usb::UsbLink;
use carlink_vehicle::VehicleHub;
use tokio::sync::{Notify, mpsc, watch as watch_channel};
use tokio::task::JoinHandle;

use crate::hub::Hub;
use crate::link::{Link, Milestones, Notes};
use crate::media::Media;
use crate::settings::Settings;
use crate::watch::Sources;
use crate::{audio, calls, input, ipc, link, shell, simulate, watch};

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
    /// What `settings::overlay` applied to the configuration.
    pub saved: BTreeMap<String, serde_json::Value>,
}

/// Runs a service on its own task and logs how it ends.
fn service<E: std::fmt::Display + Send + 'static>(
    name: &'static str,
    run: impl Future<Output = Result<(), E>> + Send + 'static,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        match run.await {
            Ok(()) => tracing::info!(service = name, "stopped"),
            Err(e) => tracing::error!(service = name, error = %e, "stopped with an error"),
        }
    })
}

/// Resolves on SIGTERM, SIGINT or Ctrl-C.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(mut term), Ok(mut int)) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
                return;
            }
            (Err(e), _) | (_, Err(e)) => tracing::error!(error = %e, "no signal handler"),
        }
    }
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Runs the daemon until a signal, or until the simulation time is over.
/// Fails when the simulated session was not complete.
pub async fn run(cfg: Config, options: Options) -> anyhow::Result<()> {
    let cfg = Arc::new(cfg);
    let settings = Arc::new(Settings::new(cfg.clone(), options.saved));
    let events = EventBus::default();
    let vehicle_bus = VehicleBus::new(cfg.vehicle.max_age_ms);
    let (stop, shutdown) = ShutdownHandle::new();
    let hub = Hub::new(cfg.shell.arrival_banner_s);
    let milestones = Arc::new(Milestones::default());

    // Subscribed before anything can publish.
    let hub_events = events.subscribe();
    let display_events = events.subscribe();
    let judge_events = events.subscribe();

    // The phone must appear on the bus as early as possible: the car may give
    // up on a slow one. A host phase waits in this channel until the rest is up.
    let (sessions_tx, sessions) = mpsc::channel(1);
    let car = if options.simulate {
        Some(simulate::Car::start().await?)
    } else {
        None
    };
    let usb = if options.simulate {
        tokio::spawn(simulate::usb(sessions_tx, shutdown.clone()))
    } else {
        let usb = UsbLink::new(cfg.clone(), events.clone());
        service("usb", usb.run(sessions_tx, shutdown.clone()))
    };

    let vehicle = VehicleHub::new(cfg.clone(), vehicle_bus.clone(), events.clone());
    service("vehicle", vehicle.clone().run(shutdown.clone()));

    // Picture, touch and the CarPlay session.
    let (video_tx, video) = mpsc::channel(cfg.carplay.video.queue_frames.max(1));
    let (video_requests, video_requests_rx) = mpsc::channel(8);
    let (media_tx, media_audio) = mpsc::channel(16);
    let (nav_tx, nav_audio) = mpsc::channel(16);
    let (alert_tx, alert_audio) = mpsc::channel(16);
    let (input_tx, input_rx) = mpsc::channel(64);
    let (passthrough_tx, passthrough) = mpsc::channel(16);
    let (display_tx, display) = watch_channel::channel(None);
    tokio::spawn(watch::display(display_events, display_tx, shutdown.clone()));
    service(
        "video",
        carlink_media::run_video(cfg.clone(), video_requests_rx, video_tx, shutdown.clone()),
    );
    service(
        "touch",
        carlink_media::run_input(
            cfg.clone(),
            display,
            input_rx,
            passthrough_tx,
            shutdown.clone(),
        ),
    );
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
    let (links, links_rx) = mpsc::channel(1);
    let carplay_task = service("carplay", carplay_service.run(links_rx, shutdown.clone()));

    // Local audio, apps and phone do not depend on each other.
    let (graph, apps) = tokio::join!(
        AudioGraph::start(cfg.clone(), shutdown.clone()),
        carlink_apps::start(
            cfg.clone(),
            AppsDeps {
                vehicle: vehicle_bus.clone(),
                events: events.clone(),
            },
            shutdown.clone(),
        ),
    );
    let apps = apps.context("starting the apps")?;
    let graph: Arc<dyn LocalAudio> = match graph {
        Ok(graph) => graph,
        Err(e) => {
            tracing::error!(error = %e, "no sound: the audio settings cannot work");
            Arc::new(audio::NoAudio)
        }
    };
    for (sink, gate_ms, out) in [
        (&cfg.media.media_sink, cfg.media.silence_gate_ms, media_tx),
        (&cfg.media.nav_sink, cfg.media.silence_gate_ms, nav_tx),
        (&cfg.media.alert_sink, cfg.media.silence_gate_ms, alert_tx),
    ] {
        tokio::spawn(audio::pump(
            graph.clone(),
            sink.clone(),
            gate_ms,
            out,
            shutdown.clone(),
        ));
    }
    let speech = Arc::new(carplay.clone());
    let phone = carlink_phone::start(
        cfg.clone(),
        PhoneDeps {
            events: events.clone(),
            speech: speech.clone(),
            audio: graph,
        },
        shutdown.clone(),
    )
    .await
    .context("starting the phone")?;

    // Voice.
    let (triggers, triggers_rx) = mpsc::channel(8);
    let assistant = Assistant::new(
        cfg.clone(),
        AssistantDeps {
            speech,
            navigator: apps.navigator.clone(),
            music: apps.music.clone(),
            video: apps.video.clone(),
            telephony: phone.telephony.clone(),
            launcher: apps.launcher.clone(),
            vehicle: vehicle_bus.clone(),
            events: events.clone(),
        },
    );
    let assistant_task = service("assistant", assistant.run(triggers_rx, shutdown.clone()));
    if cfg.mcp.http_enabled {
        let tools = CarTools::immediate(
            cfg.clone(),
            ToolDeps {
                navigator: apps.navigator.clone(),
                music: apps.music.clone(),
                video: apps.video.clone(),
                telephony: phone.telephony.clone(),
                launcher: apps.launcher.clone(),
                vehicle: vehicle_bus.clone(),
            },
        );
        let (cfg, shutdown) = (cfg.clone(), shutdown.clone());
        service("mcp", async move {
            serve_http(Arc::new(tools), &cfg.mcp, shutdown).await
        });
    }

    // Buttons and calls.
    let media = Media {
        hub: hub.clone(),
        music: apps.music.clone(),
        video: apps.video.clone(),
    };
    let (calls_tx, calls_rx) = mpsc::channel(8);
    tokio::spawn(calls::control(
        phone.telephony.clone(),
        events.clone(),
        calls_rx,
        shutdown.clone(),
    ));
    tokio::spawn(calls::follow(
        phone.telephony.watch_calls(),
        carplay.clone(),
        events.clone(),
        cfg.phone.bridge_audio,
        shutdown.clone(),
    ));
    tokio::spawn(input::run(
        input::Buttons {
            media: media.clone(),
            launcher: apps.launcher.clone(),
            calls: calls_tx.clone(),
            triggers: triggers.clone(),
            events: events.clone(),
        },
        passthrough,
        shutdown.clone(),
    ));

    // The car screen's state and its connection.
    let refresh = Arc::new(Notify::new());
    let sources = Arc::new(Sources {
        hub: hub.clone(),
        events: events.clone(),
        settings: settings.clone(),
        refresh: refresh.clone(),
        launcher: apps.launcher.clone(),
        navigator: apps.navigator.clone(),
        video: apps.video.clone(),
        telephony: phone.telephony.clone(),
        vehicle: vehicle_bus.clone(),
        carplay: carplay.clone(),
    });
    hub.show(carlink_core::ShellEvent::Spotify(apps.spotify.status()));
    tokio::spawn(watch::events(sources.clone(), hub_events, shutdown.clone()));
    tokio::spawn(watch::vehicle(sources.clone(), shutdown.clone()));
    tokio::spawn(watch::video(sources.clone(), shutdown.clone()));
    tokio::spawn(watch::sign_in(sources.clone(), shutdown.clone()));
    tokio::spawn(watch::settings(sources, shutdown.clone()));
    tokio::spawn(watch::pairing(
        hub.clone(),
        apps.pairing.watch(),
        phone.bluetooth.watch(),
        shutdown.clone(),
    ));
    let services = Arc::new(ipc::Services {
        hub: hub.clone(),
        events: events.clone(),
        settings,
        refresh,
        triggers,
        navigator: apps.navigator,
        music: apps.music,
        video: apps.video,
        launcher: apps.launcher,
        telephony: phone.telephony,
        router: apps.router,
        pairing: apps.pairing,
        bluetooth: phone.bluetooth,
        spotify: apps.spotify,
    });
    let listener = ipc::bind(&cfg.shell.ipc_addr)
        .await
        .with_context(|| format!("listening on {}", cfg.shell.ipc_addr))?;
    tokio::spawn(ipc::serve(services, listener, shutdown.clone()));
    if cfg.shell.spawn {
        tokio::spawn(shell::keep_running(cfg.clone(), shutdown.clone()));
    }

    // From here on the car gets answers.
    let host = tokio::spawn(link::run(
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
            fixed_hint: car.as_ref().map(simulate::Car::hint),
            milestones: milestones.clone(),
            notes: Notes::start(&cfg),
        }),
        sessions,
        shutdown.clone(),
    ));
    tracing::info!("carlinkd is up");

    let problems = match (&car, options.simulate_for) {
        (Some(car), Some(time)) => tokio::select! {
            () = stop_signal() => vec!["interrupted".to_owned()],
            problems = simulate::judge(car, judge_events, &milestones, time) => problems,
        },
        _ => {
            drop(judge_events);
            stop_signal().await;
            Vec::new()
        }
    };

    tracing::info!("stopping");
    stop.trigger();
    finish(usb, vec![host, carplay_task, assistant_task]).await;
    if problems.is_empty() {
        if options.simulate_for.is_some() {
            tracing::info!("the simulated session was complete");
        }
        Ok(())
    } else {
        anyhow::bail!("the simulated session failed: {}", problems.join("; "))
    }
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
