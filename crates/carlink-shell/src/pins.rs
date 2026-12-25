//! The four fixed places of the side bar: what lifting an app over them does.
//!
//! No drawing here. The places are [`HomeLayout::pins`], from top to bottom. An app
//! that is not installed now keeps its entry, so that nothing else moves and it is
//! back in its place when it returns; what is on the screen there is a free place.

use carlink_core::{AppId, AppInfo, HomeLayout};

/// Whether an app of the bar can be shown. Our own ones always are; before the
/// daemon has told its apps every one counts as there.
pub fn is_there(apps: &[AppInfo], app: &AppId) -> bool {
    !matches!(app, AppId::Android(_)) || apps.is_empty() || apps.iter().any(|a| a.id == *app)
}

/// Puts `app` in place `slot`, as when it is let go there. An app of the bar moves
/// there and the others make room. A new one takes a free place; in a full bar it
/// takes the place of the app at `slot`.
pub fn drop_on(layout: &mut HomeLayout, app: &AppId, slot: usize, there: impl Fn(&AppId) -> bool) {
    let pins = &mut layout.pins;
    if let Some(from) = pins.iter().position(|p| p == app) {
        pins.remove(from);
    } else if slot < pins.len() && !there(&pins[slot]) {
        pins.remove(slot);
    } else if pins.len() >= HomeLayout::MAX_PINS {
        // Another place that looks free, before an app that is there has to go.
        let free = pins.iter().position(|p| !there(p));
        pins.remove(free.unwrap_or(slot.min(pins.len() - 1)));
    }
    pins.insert(slot.min(pins.len()), app.clone());
}

/// Chooses `app` for place `slot`, as in the settings: nothing else moves, but an
/// app that is in the bar already changes places with the one there.
pub fn choose(layout: &mut HomeLayout, app: &AppId, slot: usize) {
    let pins = &mut layout.pins;
    if let Some(from) = pins.iter().position(|p| p == app) {
        let to = slot.min(pins.len() - 1);
        pins.swap(from, to);
    } else if slot < pins.len() {
        pins[slot] = app.clone();
    } else {
        pins.push(app.clone());
    }
}

/// Takes `app` out of the bar.
pub fn take_off(layout: &mut HomeLayout, app: &AppId) {
    layout.pins.retain(|p| p != app);
}

#[cfg(test)]
mod tests {
    use super::*;
    use AppId::{Assistant, GoogleMaps, Phone, Spotify, Waze, YouTube};

    fn dropped(pins: &[AppId], app: &AppId, slot: usize, gone: Option<&AppId>) -> Vec<AppId> {
        let mut layout = HomeLayout {
            pins: pins.to_vec(),
            ..HomeLayout::default()
        };
        drop_on(&mut layout, app, slot, |a| Some(a) != gone);
        assert_eq!(layout, layout.clone().tidy(), "no doubles, no fifth");
        layout.pins
    }

    #[test]
    fn an_app_of_the_bar_moves_and_the_others_make_room() {
        let four = [Waze, Spotify, Phone, Assistant];
        let to = |app, slot| dropped(&four, &app, slot, None);
        assert_eq!(to(Waze, 2), [Spotify, Phone, Waze, Assistant]);
        assert_eq!(to(Assistant, 0), [Assistant, Waze, Spotify, Phone]);
        assert_eq!(to(Phone, 2), four);
        assert_eq!(dropped(&four[..2], &Waze, 3, None), [Spotify, Waze]);
    }

    #[test]
    fn a_new_app_takes_a_free_place_or_the_one_under_the_finger() {
        let four = [Waze, Spotify, Phone, Assistant];
        let to = |pins: &[AppId], slot| dropped(pins, &YouTube, slot, None);
        assert_eq!(to(&four, 1), [Waze, YouTube, Phone, Assistant]);
        assert_eq!(to(&four[..3], 1), [Waze, YouTube, Spotify, Phone]);
        assert_eq!(to(&[], 3), [YouTube]);
        assert_eq!(to(&four[..1], 3), [Waze, YouTube]);
    }

    #[test]
    fn the_place_of_an_app_that_is_gone_is_free() {
        let gone = AppId::Android("com.example.gone".into());
        let bar = [Waze, gone.clone(), Phone, Assistant];
        let on = |slot| dropped(&bar, &GoogleMaps, slot, Some(&gone));
        assert_eq!(on(1), [Waze, GoogleMaps, Phone, Assistant]);
        assert_eq!(on(3), [Waze, Phone, Assistant, GoogleMaps]);
        assert_eq!(on(0), [GoogleMaps, Waze, Phone, Assistant]);
    }

    #[test]
    fn a_choice_replaces_changes_places_or_adds() {
        let mut layout = HomeLayout::default();
        choose(&mut layout, &YouTube, 1);
        assert_eq!(layout.pins, [Waze, YouTube, Phone, Assistant]);
        choose(&mut layout, &Assistant, 0);
        assert_eq!(layout.pins, [Assistant, YouTube, Phone, Waze]);
        layout.pins.truncate(1);
        choose(&mut layout, &Phone, 2);
        assert_eq!(layout.pins, [Assistant, Phone]);
    }

    #[test]
    fn only_an_android_app_that_is_not_listed_is_gone() {
        let player = AppId::Android("com.spotify.music".into());
        let info = |id: &AppId| AppInfo {
            id: id.clone(),
            title: String::new(),
            available: false,
            running: false,
        };
        assert!(is_there(&[], &player), "nothing told yet");
        assert!(!is_there(&[info(&Spotify)], &player), "another entry");
        assert!(is_there(&[info(&player)], &player));
        assert!(is_there(&[info(&player)], &Spotify));
    }

    #[test]
    fn taking_off_leaves_the_grid_alone() {
        let mut layout = HomeLayout::default();
        take_off(&mut layout, &Spotify);
        take_off(&mut layout, &YouTube);
        assert_eq!(layout.pins, [Waze, Phone, Assistant]);
        assert!(layout.hidden.is_empty() && layout.order.is_empty());
    }
}
