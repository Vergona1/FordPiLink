//! Helpers for tests that draw a screen without a window and tap on it.

use std::sync::Arc;

use carlink_core::Config;
use egui::{Event, PointerButton, Pos2, RawInput, Rect, Ui, vec2};

use crate::app::{ShellApp, UiAction, demo_app};
use crate::args::Options;
use crate::layout::Layout;

thread_local! {
    static TARGETS: std::cell::RefCell<Vec<(Rect, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Remembers a rectangle that takes taps.
pub(crate) fn note_target(rect: Rect, salt: &impl std::fmt::Debug) {
    TARGETS.with_borrow_mut(|t| t.push((rect, format!("{salt:?}"))));
}

/// The rectangles that took taps since the last call.
pub(crate) fn take_targets() -> Vec<(Rect, String)> {
    TARGETS.with_borrow_mut(std::mem::take)
}

/// The shell on the demo daemon, with its first events applied.
pub(crate) fn demo() -> ShellApp {
    demo_sized("1280x720")
}

/// The same in a car with a display of this size.
pub(crate) fn demo_sized(size: &str) -> ShellApp {
    let argv = ["carlink-shell", "--demo", "--size", size];
    let options = Options::parse_from(argv).expect("options");
    let mut app = demo_app(&options, Arc::new(Config::default()));
    app.pump(0);
    app
}

/// Draws with `draw` and taps at `at`. Returns the actions of all frames.
pub(crate) fn tap(
    l: &Layout,
    at: Pos2,
    mut draw: impl FnMut(&mut Ui, &mut Vec<UiAction>),
) -> Vec<UiAction> {
    let ctx = egui::Context::default();
    let button = |pressed| Event::PointerButton {
        pos: at,
        button: PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let mut actions = Vec::new();
    let frames = [
        vec![],
        vec![Event::PointerMoved(at)],
        vec![button(true)],
        vec![button(false), Event::PointerGone],
        vec![],
    ];
    for (i, events) in frames.into_iter().enumerate() {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(l.width, l.height))),
            time: Some(i as f64 * 0.05),
            events,
            ..RawInput::default()
        };
        let mut full = ctx.run_ui(input, |ui| draw(ui, &mut actions));
        // The font upload is not needed here; it must still be consumed before drop.
        full.textures_delta.clear();
    }
    actions
}
