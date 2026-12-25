//! The part of our window that takes touches (`shell.touch_beside_cards`).
//!
//! While a card lies over an Android app the window has the size of the screen, and
//! without this it takes every touch, also those on the map around the card. Wayland
//! lets a window name the part that takes touches, its input region. What lies beside
//! it goes to the window below.
//!
//! The region counts from the next picture of the window on, so it always fits the
//! card that is seen. Where the window system has no such thing the window takes all
//! touches, as before.

use egui::Rect;

/// A rectangle in the units of the window system: left, top, width, height.
type Part = [i32; 4];

/// See the module documentation.
#[derive(Default)]
pub struct TouchArea {
    /// What the window system was told last; `None` is the whole window, which is
    /// also how a window begins.
    told: Option<Vec<Part>>,
    link: Link,
}

/// The way to the window system.
#[derive(Default)]
enum Link {
    #[default]
    Unused,
    #[cfg(target_os = "linux")]
    Wayland(wayland::Surface),
    /// There is none. It is not tried again.
    Missing,
}

impl std::fmt::Debug for TouchArea {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TouchArea")
            .field("told", &self.told)
            .finish_non_exhaustive()
    }
}

impl TouchArea {
    /// Lets only `parts` take touches, or with `None` the whole window. `scale` is the
    /// number of pixels in one unit of the window system.
    pub fn set(&mut self, frame: &eframe::Frame, parts: Option<&[Rect]>, scale: f32) {
        let parts: Option<Vec<Part>> =
            parts.map(|parts| parts.iter().map(|part| whole(*part, scale)).collect());
        if parts == self.told {
            return;
        }
        if matches!(self.link, Link::Unused) {
            self.link = connect(frame);
        }
        match &self.link {
            #[cfg(target_os = "linux")]
            Link::Wayland(surface) => surface.set(parts.as_deref()),
            Link::Unused | Link::Missing => {}
        }
        self.told = parts;
    }
}

/// In whole units, never smaller than it was.
fn whole(part: Rect, scale: f32) -> Part {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let (left, top) = (
        (part.left() / scale).floor() as i32,
        (part.top() / scale).floor() as i32,
    );
    let (right, bottom) = (
        (part.right() / scale).ceil() as i32,
        (part.bottom() / scale).ceil() as i32,
    );
    [
        left,
        top,
        right.saturating_sub(left).max(0),
        bottom.saturating_sub(top).max(0),
    ]
}

#[cfg(target_os = "linux")]
fn connect(frame: &eframe::Frame) -> Link {
    match wayland::Surface::of(frame) {
        Ok(surface) => Link::Wayland(surface),
        Err(why) => {
            tracing::warn!(why, "the window takes all touches, also beside a card");
            Link::Missing
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn connect(_: &eframe::Frame) -> Link {
    Link::Missing
}

#[cfg(target_os = "linux")]
mod wayland {
    #![allow(unsafe_code)]

    use std::mem::ManuallyDrop;

    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use wayland_client::backend::{Backend, ObjectId};
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_compositor::WlCompositor;
    use wayland_client::protocol::wl_region::WlRegion;
    use wayland_client::protocol::wl_registry::{self, WlRegistry};
    use wayland_client::protocol::wl_surface::WlSurface;
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};

    use super::Part;

    /// Nothing that is used here sends events that matter.
    struct Nothing;

    impl Dispatch<WlRegistry, GlobalListContents> for Nothing {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    delegate_noop!(Nothing: ignore WlCompositor);
    delegate_noop!(Nothing: ignore WlRegion);

    /// The surface of our own window, beside the toolkit that made it.
    ///
    /// Never dropped: the toolkit closes the connection at the end of the process, and
    /// nothing of this may be given back after that.
    pub struct Surface(ManuallyDrop<Inner>);

    struct Inner {
        surface: WlSurface,
        compositor: WlCompositor,
        queue: EventQueue<Nothing>,
    }

    impl Surface {
        pub fn of(frame: &eframe::Frame) -> Result<Self, &'static str> {
            let display = frame.display_handle().map_err(|_| "no display")?;
            let window = frame.window_handle().map_err(|_| "no window")?;
            let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(window)) =
                (display.as_raw(), window.as_raw())
            else {
                return Err("not a Wayland window");
            };
            // SAFETY: the toolkit keeps its connection open for as long as the frame
            // is there, and this is dropped by nobody afterwards (see `Surface`). A
            // foreign display is not closed by the backend.
            let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
            let connection = Connection::from_backend(backend);
            let (globals, queue) = registry_queue_init::<Nothing>(&connection)
                .map_err(|_| "the compositor did not answer")?;
            let compositor: WlCompositor = globals
                .bind(&queue.handle(), 1..=4, ())
                .map_err(|_| "no wl_compositor")?;
            // SAFETY: the pointer is the `wl_surface` of the live window. The name of
            // its interface is checked.
            let id = unsafe {
                ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast())
            }
            .map_err(|_| "no wl_surface")?;
            let surface = WlSurface::from_id(&connection, id).map_err(|_| "no wl_surface")?;
            Ok(Self(ManuallyDrop::new(Inner {
                surface,
                compositor,
                queue,
            })))
        }

        /// Takes effect with the next picture that the toolkit hands over.
        pub fn set(&self, parts: Option<&[Part]>) {
            let Some(parts) = parts else {
                self.0.surface.set_input_region(None);
                return;
            };
            let region = self.0.compositor.create_region(&self.0.queue.handle(), ());
            for [left, top, width, height] in parts {
                region.add(*left, *top, *width, *height);
            }
            self.0.surface.set_input_region(Some(&region));
            // The surface has its own copy.
            region.destroy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    #[test]
    fn a_part_is_never_smaller_in_whole_units() {
        let part = Rect::from_min_max(pos2(10.4, 20.0), pos2(99.2, 50.5));
        assert_eq!(whole(part, 1.0), [10, 20, 90, 31]);
        assert_eq!(whole(part, 2.0), [5, 10, 45, 16]);
        assert_eq!(whole(part, 0.0), [10, 20, 90, 31]);
        assert_eq!(whole(Rect::NOTHING, 1.0)[2..], [0, 0]);
    }

    #[test]
    fn without_a_way_to_the_window_system_nothing_happens_twice() {
        let frame = eframe::Frame::_new_kittest();
        let mut area = TouchArea::default();
        let parts = [Rect::from_min_max(pos2(0.0, 0.0), pos2(9.0, 9.0))];
        area.set(&frame, None, 1.0);
        assert!(matches!(area.link, Link::Unused), "nothing had to change");
        area.set(&frame, Some(&parts), 1.0);
        assert!(matches!(area.link, Link::Missing));
        area.set(&frame, None, 1.0);
        assert_eq!(area.told, None);
    }
}
