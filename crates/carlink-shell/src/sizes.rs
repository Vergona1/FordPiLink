//! Sizes of the screens, px: text, controls and positions.
//!
//! They hold for a picture 882 px high, with the origin at the top left of the
//! visible area. Text and controls are the same in both widths of the car; only
//! the grid and the content differ ([`SMALL`], [`WIDE`]). Another height scales
//! them all by `height / DESIGN_HEIGHT`, not below [`SCALED_MIN_TEXT`] and
//! [`SCALED_MIN_TOUCH`]. "C" in a name is a centre. No logic here.

use egui::{Pos2, Rect, Vec2, pos2, vec2};

/// Height of the picture that these sizes were made for.
pub const DESIGN_HEIGHT: f32 = 882.0;
/// Width of the small picture.
pub const SMALL_WIDTH: f32 = 1334.0;
/// Width of the wide picture.
pub const WIDE_WIDTH: f32 = 1920.0;
/// A picture this wide or wider uses [`WIDE`].
pub const WIDE_FROM: f32 = 1700.0;

const fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect {
        min: pos2(x, y),
        max: pos2(x + w, y + h),
    }
}

// Text. At most three sizes on a screen, besides the side bar.

/// The one thing of a screen: song, caller, next turn. Bold.
pub const HERO: f32 = 60.0;
/// The same when it is too long for a line: two lines, then an ellipsis.
pub const HERO_TWO_LINES: f32 = 52.0;
/// Screen title. Bold.
pub const TITLE: f32 = 52.0;
/// Section heading, bold, and the artist.
pub const HEADING: f32 = 40.0;
/// Names one decides by: playlist, contact, place, tab, button. Medium.
pub const CONTROL: f32 = 38.0;
/// Values and running text.
pub const BODY: f32 = 34.0;
/// Second lines, app names, times, albums. Medium.
pub const SMALL_TEXT: f32 = 34.0;
/// No text is smaller: shorten the words, then end them in an ellipsis.
pub const MIN_TEXT: f32 = 31.0;
/// The smallest text on a screen of another height.
pub const SCALED_MIN_TEXT: f32 = 20.0;

// Controls.

/// Smallest edge of a hit area; the drawing may be smaller.
pub const MIN_TOUCH: f32 = 90.0;
/// Smallest edge of a key of the keyboard.
pub const MIN_KEY: f32 = 87.0;
/// Smallest edge of a main control.
pub const MAIN_TOUCH: f32 = 104.0;
/// Between two controls, where there is room.
pub const TOUCH_GAP: f32 = 27.0;
/// The smallest hit area on a screen of another height.
pub const SCALED_MIN_TOUCH: f32 = 48.0;

/// The frame of our own screens.
pub mod frame {
    /// Left edge of the content.
    pub const LEFT: f32 = 168.0;
    /// Room to the right edge of the screen.
    pub const RIGHT: f32 = 32.0;
    /// Centre of the title.
    pub const TITLE_CY: f32 = 64.0;
    /// Top of the content.
    pub const TOP: f32 = 136.0;
    /// Between tiles.
    pub const TILE_GAP: f32 = 24.0;
    /// Between groups.
    pub const GROUP_GAP: f32 = 32.0;
    /// The line between the rows of a card.
    pub const LINE: f32 = 1.0;
}

/// A control under the finger.
pub mod press {
    /// The circle that shows a press on a sign without a tile.
    pub const SIGN: f32 = 112.0;
    /// A press is shown at least this long, s.
    pub const LEAST_S: f64 = 0.1;
    /// Then it fades in this time, s.
    pub const FADE_S: f64 = 0.133;
    /// Size of a pressed icon. 1 leaves it as it is.
    pub const SHRINK: f32 = 1.0;
}

/// The side bar, the same in both widths.
pub mod bar {
    use super::*;

    /// Room kept for the bar. Android starts here (`apps.waydroid.dock_px`).
    pub const WIDTH: f32 = 148.0;
    /// The glass panel.
    pub const PANEL: Rect = rect(4.0, 8.0, 140.0, 866.0);
    /// Its corners.
    pub const PANEL_RADIUS: f32 = 56.0;
    /// Everything in the bar is centred here.
    pub const CX: f32 = 74.0;

    /// The arrows that ask for the other size of the picture.
    pub const RESIZE_CY: f32 = 58.0;
    /// Their pill.
    pub const RESIZE: Vec2 = vec2(97.0, 48.0);
    /// Their hit area.
    pub const RESIZE_HIT: Rect = rect(0.0, 0.0, WIDTH, 90.0);

    /// The clock, and the assistant while it listens or speaks.
    pub const CLOCK_CY: f32 = 120.0;
    /// Its pill.
    pub const CLOCK: Vec2 = vec2(128.0, 52.0);
    /// Its text. Bold.
    pub const CLOCK_TEXT: f32 = 38.0;
    /// The widest clock.
    pub const CLOCK_ROOM: f32 = 116.0;
    /// Its hit area.
    pub const CLOCK_HIT: Rect = rect(0.0, 90.0, WIDTH, 90.0);

    /// Signal and Wi-Fi.
    pub const SIGNAL_CY: f32 = 171.0;
    /// Width of both together.
    pub const SIGNAL_WIDTH: f32 = 100.0;
    /// How long a signal that drops out is still shown, ms.
    pub const SIGNAL_KEPT_MS: u64 = 30_000;

    /// The four places for apps. They end at 560, so that the next turn, End or Back,
    /// and Home each have a place of their own below them.
    pub const APP_CY: [f32; 4] = [238.0, 330.0, 422.0, 514.0];
    /// Edge of their icons.
    pub const APP_ICON: f32 = 80.0;
    /// Height of their hit areas, around the centre.
    pub const APP_HIT_HEIGHT: f32 = 92.0;
    /// The mark beside the app in front.
    pub const FRONT: Vec2 = vec2(6.0, 40.0);
    /// Centre of the mark, across.
    pub const FRONT_CX: f32 = 18.0;
    /// The line around the place where an app will land.
    pub const LANDING: f32 = 4.0;
    /// Edge of the icon inside Home: an app in front that has no place in the bar.
    pub const HOME_APP: f32 = 28.0;
    /// The red dot for news, at the top right of an icon.
    pub const NEWS_DOT: f32 = 24.0;

    /// End of a call, or Back in an Android app.
    pub const SLOT_CY: f32 = 721.0;
    /// Its hit area; it is as wide as the bar.
    pub const SLOT: Vec2 = vec2(115.0, 90.0);
    /// The red button of End in it, clear of the ground of the turn.
    pub const END: Vec2 = vec2(115.0, 80.0);
    /// Between it and Home a tap does nothing: one tap ends a call.
    pub const SLOT_CLEAR: f32 = 12.0;
    /// The circle that shows a press on Back or Home, clear of what is beside them.
    pub const PRESSED: f32 = 90.0;

    /// The next turn: all the room between the apps and End or Back.
    pub const TURN_HIT: Rect = rect(0.0, 560.0, WIDTH, 116.0);
    /// Centre of its ground.
    pub const TURN_CY: f32 = 618.0;
    /// Its ground.
    pub const TURN: Vec2 = vec2(132.0, 112.0);
    /// The corners of the ground.
    pub const TURN_RADIUS: f32 = 30.0;
    /// Edge of the arrow.
    pub const TURN_ARROW: f32 = 66.0;
    /// Centre of the arrow.
    pub const TURN_ARROW_CY: f32 = 599.0;
    /// Text size of the distance. Bold; its unit has [`MIN_TEXT`].
    pub const TURN_TEXT: f32 = 42.0;
    /// Centre of the distance.
    pub const TURN_TEXT_CY: f32 = 651.0;
    /// Centre of the word above a distance without an arrow.
    pub const TURN_WORD_CY: f32 = 593.0;
    /// Centre of that distance.
    pub const TURN_ALONE_CY: f32 = 637.0;
    /// Edge of the icon of the map while no turn is known.
    pub const TURN_APP: f32 = 62.0;

    /// Home.
    pub const HOME_CY: f32 = 826.0;
    /// Edge of its rounded square.
    pub const HOME_ICON: f32 = 46.0;
    /// Its line.
    pub const HOME_LINE: f32 = 6.0;
    /// Its hit area, one of a main control ([`MAIN_TOUCH`]).
    pub const HOME_HIT: Rect = rect(0.0, 778.0, WIDTH, 104.0);
}

/// The home screen.
pub mod home {
    /// Rows of a page.
    pub const ROWS: usize = 2;
    /// Edge of an icon.
    pub const ICON: f32 = 170.0;
    /// From the centre of an icon down to the centre of its name.
    pub const NAME_BELOW: f32 = 129.0;
    /// Height of the pill around the name.
    pub const NAME_HEIGHT: f32 = 50.0;
    /// Its corners.
    pub const NAME_RADIUS: f32 = 14.0;
    /// Room at both sides of the name.
    pub const NAME_PADDING: f32 = 14.0;
    /// The widest pill.
    pub const NAME_MAX_WIDTH: f32 = 250.0;
    /// Height of the red badge on the top right corner of an icon.
    pub const BADGE_HEIGHT: f32 = 73.0;
    /// The highest number a badge shows; above it "99+".
    pub const BADGE_MAX: u32 = 99;
    /// Diameter of a page dot.
    pub const DOT: f32 = 20.0;
    /// From the edge of the bar for arranging to its buttons, above and below.
    pub const ARRANGE_INSET: f32 = 8.0;
    /// From one page dot to the next.
    pub const DOT_PITCH: f32 = 39.0;

    /// The line of the next turn above the icons: its top.
    pub const TURN_TOP: f32 = 8.0;
    /// Its lower edge, clear of the badge of an icon.
    pub const TURN_BOTTOM: f32 = 82.0;
    /// Lower end of its hit area, which begins at the top of the screen.
    pub const TURN_HIT_BOTTOM: f32 = 92.0;
    /// Its corners.
    pub const TURN_RADIUS: f32 = 28.0;
    /// Edge of its arrow.
    pub const TURN_ARROW: f32 = 64.0;
    /// Between its parts.
    pub const TURN_GAP: f32 = 20.0;
}

/// Now playing.
pub mod playing {
    use super::*;

    /// The way to the music lists.
    pub const BACK_C: Pos2 = pos2(frame::LEFT + BACK / 2.0, frame::TITLE_CY);
    /// Its circle.
    pub const BACK: f32 = 104.0;
    /// The round button of the queue.
    pub const QUEUE_ROUND: f32 = 104.0;
    /// From its centre to the right edge of the screen.
    pub const QUEUE_ROUND_RIGHT: f32 = 84.0;
    /// Corners of the cover.
    pub const COVER_RADIUS: f32 = 8.0;
    /// Text size of the artist.
    pub const ARTIST: f32 = HEADING;
    /// Text size of the album.
    pub const ALBUM: f32 = SMALL_TEXT;
    /// Width of the previous and next signs.
    pub const SKIP_WIDTH: f32 = 78.0;
    /// The pause sign.
    pub const PAUSE: Vec2 = vec2(55.0, 72.0);
    /// Hit area of previous, pause and next.
    pub const TRANSPORT_HIT: Vec2 = vec2(150.0, 130.0);
    /// Thickness of the bar.
    pub const BAR_HEIGHT: f32 = 18.0;
    /// Height of its hit area.
    pub const BAR_HIT_HEIGHT: f32 = MIN_TOUCH;
    /// Text size of the times at its ends.
    pub const TIME: f32 = SMALL_TEXT;
    /// The pill behind an active control of the lower row.
    pub const LOWER: Vec2 = vec2(124.0, 80.0);
    /// Least distance between controls of the lower row.
    pub const LOWER_PITCH: f32 = 130.0;
}

/// Music lists, and the tabs of the phone.
pub mod lists {
    use super::*;

    /// Top left corner of the tabs.
    pub const TABS_MIN: Pos2 = pos2(frame::LEFT, frame::TITLE_CY - TABS_HEIGHT / 2.0);
    /// Their height.
    pub const TABS_HEIGHT: f32 = 97.0;
    /// The pill of the chosen tab.
    pub const TAB: Vec2 = vec2(149.0, 72.0);
    /// Height of the mini player, at the right edge.
    pub const MINI_HEIGHT: f32 = 110.0;
    /// Its cover.
    pub const MINI_COVER: f32 = 66.0;
    /// Height of a tile.
    pub const TILE_HEIGHT: f32 = 115.0;
    /// From one tile to the next.
    pub const TILE_PITCH: f32 = TILE_HEIGHT + frame::TILE_GAP;
    /// Corners of a tile.
    pub const TILE_RADIUS: f32 = 22.0;
    /// Cover in a tile.
    pub const TILE_COVER: f32 = 88.0;
    /// Centre of the section heading.
    pub const HEADING_CY: f32 = SHELF_TOP - 36.0;
    /// Top of the shelf below three rows of tiles and a heading of 72.
    pub const SHELF_TOP: f32 =
        frame::TOP + TILE_PITCH * 2.0 + TILE_HEIGHT + frame::GROUP_GAP + 72.0;
    /// Its covers.
    pub const SHELF_COVER: f32 = 200.0;
    /// Between the names below them.
    pub const SHELF_NAME_GAP: f32 = 18.0;
    /// The arrows that move a list.
    pub const ARROW: f32 = 48.0;
    /// From their centre to the right edge of the screen.
    pub const ARROW_RIGHT: f32 = 60.0;
    /// Centres of up and down.
    pub const ARROW_CY: [f32; 2] = [322.0, 661.0];
    /// Their hit area.
    pub const ARROW_HIT: f32 = 100.0;
}

/// The phone.
pub mod phone {
    use super::*;

    /// Left edge of the content.
    pub const LEFT: f32 = frame::LEFT;
    /// Height of a row.
    pub const ROW: f32 = 110.0;
    /// The round picture of a favourite, and the one where all stand in one row.
    pub const FACE: f32 = 160.0;
    pub const FACE_ALONE: f32 = 210.0;
    /// The least width of a favourite, and from one row of them to the next.
    pub const FACE_CELL: Vec2 = vec2(344.0, 320.0);
    /// Height of somebody in the lists of calls and contacts.
    pub const PERSON_ROW: f32 = 100.0;
    /// The round picture there.
    pub const PERSON: f32 = 76.0;
    /// Height of a letter between the contacts.
    pub const LETTER_HIGH: f32 = 52.0;
    /// Width of the strip of letters, to the edge of the screen.
    pub const STRIP: f32 = 110.0;
    /// The round picture on the page of a contact.
    pub const PORTRAIT: f32 = 220.0;
    /// Diameter of a key beside a call.
    pub const KEY: f32 = 130.0;
    /// Diameter of a key of the dial pad.
    pub const PAD_KEY: f32 = 130.0;
    /// Text size of a digit.
    pub const DIGIT: f32 = 52.0;
    /// Diameter of a round button of the call screen.
    pub const ROUND: f32 = 150.0;
    /// Text size of the other side's name on it, and of the running time.
    pub const CALLER: f32 = 84.0;
    pub const CALL_TIME: f32 = 52.0;
    /// A quiet button at its top edge.
    pub const QUIET_HEIGHT: f32 = 90.0;
    /// "Answer" and "Decline" on a card over an app.
    pub const ANSWER: Vec2 = vec2(260.0, 110.0);
}

/// The settings.
pub mod settings {
    use super::*;

    /// Left edge of the column.
    pub const LEFT: f32 = frame::LEFT;
    /// Room to the right edge of the screen.
    pub const RIGHT: f32 = frame::RIGHT;
    /// Corners of a group.
    pub const GROUP_RADIUS: f32 = 24.0;
    /// Height of a row.
    pub const ROW: f32 = 104.0;
    /// Text size of a name.
    pub const NAME: f32 = CONTROL;
    /// A switch.
    pub const SWITCH: Vec2 = vec2(110.0, 64.0);
}

/// Cards of the assistant, of messages, calls and arrivals.
pub mod card {
    use super::*;

    /// Left edge.
    pub const LEFT: f32 = frame::LEFT;
    /// Width.
    pub const WIDTH: f32 = 620.0;
    /// Corners.
    pub const RADIUS: f32 = 36.0;
    /// Text size.
    pub const TEXT: f32 = CONTROL;
    /// Room below the assistant and messages.
    pub const BOTTOM: f32 = 24.0;
    /// Hit area that closes the assistant.
    pub const CLOSE_HIT: f32 = 100.0;
    /// Top of a question, such as an arrival or an incoming call.
    pub const QUESTION_TOP: f32 = 16.0;
    /// Height of its buttons.
    pub const BUTTON_HEIGHT: f32 = MIN_TOUCH;
    /// How long a message stays, s.
    pub const MESSAGE_S: f32 = 4.0;

    /// An incoming call over our own screens. In the wide picture it goes on to the
    /// right margin.
    pub const CALL: Rect = rect(frame::LEFT, 16.0, 1134.0, 176.0);
    /// Its height with a name on two lines and a line below them.
    pub const CALL_HIGH: f32 = 210.0;
    /// Left edge of the caller's name.
    pub const CALL_NAME_X: f32 = 200.0;
    /// Its greatest width in the small picture.
    pub const CALL_NAME_WIDTH: f32 = 507.0;
    /// Text size of a name on two lines.
    pub const CALL_NAME_TWO_LINES: f32 = 46.0;
    /// "Answer" and "Decline" on it, [`TOUCH_GAP`] apart.
    pub const CALL_BUTTON: Vec2 = vec2(256.0, 110.0);
    /// Right end of the second one in the small picture.
    pub const CALL_BUTTONS_RIGHT: f32 = 1278.0;
}

/// Search and keyboard.
pub mod search {
    /// Height of the text field.
    pub const FIELD_HEIGHT: f32 = 100.0;
    /// Smallest height of a key.
    pub const KEY_HEIGHT: f32 = super::MIN_KEY;
    /// Text size of a letter.
    pub const LETTER: f32 = 44.0;
    /// Most suggestions.
    pub const SUGGESTIONS: usize = 3;
    /// Height of a suggestion.
    pub const ROW: f32 = super::MIN_TOUCH;
}

/// What differs between the two widths of the picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sizes {
    /// Centres of the icon columns of the home screen.
    pub home_cx: &'static [f32],
    /// Centres of its two rows.
    pub home_cy: [f32; home::ROWS],
    /// Centre of the page dots.
    pub home_dots_cy: f32,
    /// Cover on the playing screen.
    pub cover: Rect,
    /// Centre of title, artist and album.
    pub text_cx: f32,
    /// Their greatest width.
    pub text_width: f32,
    /// Heights of title, artist and album, the title on one line of [`HERO`].
    pub text_cy: [f32; 3],
    /// The same with two lines of [`HERO_TWO_LINES`]: both lines, artist, album.
    pub long_text_cy: [f32; 4],
    /// Centres of previous, pause and next.
    pub transport_cx: [f32; 3],
    /// Their height on the screen.
    pub transport_cy: f32,
    /// Left and right end of the time bar.
    pub bar_x: [f32; 2],
    /// Its height on the screen.
    pub bar_cy: f32,
    /// Shuffle, repeat, like and radio.
    pub lower_cy: f32,
    /// Width of the tabs.
    pub tabs_width: f32,
    /// Width of the mini player.
    pub mini_width: f32,
    /// The mini player has a button for the next song.
    pub mini_next: bool,
    /// From one cover of a shelf to the next. The last one in sight is cut clearly.
    pub shelf_pitch: f32,
    /// Columns of songs. Beside each other the names of the small picture would be
    /// too short.
    pub song_columns: usize,
    /// Left edges of the two columns of tiles.
    pub tile_x: [f32; 2],
    /// Width of a tile.
    pub tile_width: f32,
}

/// 1920 px.
pub const WIDE: Sizes = Sizes {
    home_cx: &[384.0, 712.0, 1035.0, 1358.0, 1683.0],
    home_cy: [206.0, 565.0],
    home_dots_cy: 853.0,
    cover: rect(1243.0, 180.0, 640.0, 640.0),
    text_cx: 694.0,
    text_width: 780.0,
    text_cy: [214.0, 284.0, 338.0],
    long_text_cy: [186.0, 246.0, 310.0, 360.0],
    transport_cx: [333.0, 694.0, 1053.0],
    transport_cy: 491.0,
    bar_x: [293.0, 1093.0],
    bar_cy: 647.0,
    lower_cy: 778.0,
    tabs_width: 760.0,
    mini_width: 617.0,
    mini_next: true,
    shelf_pitch: 218.0,
    song_columns: 2,
    tile_x: [frame::LEFT, 970.0],
    tile_width: 778.0,
};

/// 1334 px.
pub const SMALL: Sizes = Sizes {
    home_cx: &[316.0, 589.0, 865.0, 1141.0],
    home_cy: [214.0, 573.0],
    home_dots_cy: 862.0,
    cover: rect(868.0, 208.0, 430.0, 430.0),
    text_cx: 506.0,
    text_width: 640.0,
    text_cy: [240.0, 310.0, 364.0],
    long_text_cy: [212.0, 272.0, 336.0, 386.0],
    transport_cx: [269.0, 506.0, 741.0],
    transport_cy: 574.0,
    bar_x: [292.0, 1182.0],
    bar_cy: 735.0,
    lower_cy: 825.0,
    tabs_width: 680.0,
    mini_width: 432.0,
    mini_next: false,
    shelf_pitch: 240.0,
    song_columns: 1,
    tile_x: [frame::LEFT, 708.0],
    tile_width: 516.0,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_lies_on_the_screen_and_right_of_the_bar() {
        for (sizes, width) in [(SMALL, SMALL_WIDTH), (WIDE, WIDE_WIDTH)] {
            let content = rect(bar::WIDTH, 0.0, width - bar::WIDTH, DESIGN_HEIGHT);
            assert!(content.contains_rect(sizes.cover));
            for x in sizes.home_cx {
                for y in sizes.home_cy {
                    let icon = Rect::from_center_size(pos2(*x, y), Vec2::splat(home::ICON));
                    assert!(content.contains_rect(icon), "{icon}");
                }
            }
            // The line of the turn ends above the icons and the badge on their corner.
            let badge = sizes.home_cy[0] - (home::ICON + home::BADGE_HEIGHT) / 2.0;
            assert!(home::TURN_BOTTOM < badge, "{badge}");
            const { assert!(home::TURN_HIT_BOTTOM >= MIN_TOUCH) };
            let text = sizes.text_cx - sizes.text_width / 2.0;
            assert!(text >= bar::WIDTH && text + sizes.text_width <= sizes.cover.left());
            for x in sizes.transport_cx {
                let hit =
                    Rect::from_center_size(pos2(x, sizes.transport_cy), playing::TRANSPORT_HIT);
                assert!(content.contains_rect(hit), "{hit}");
            }
            // Each line of the player ends above the next one.
            for (cy, size) in [
                (
                    &sizes.text_cy[..],
                    &[HERO, playing::ARTIST, playing::ALBUM][..],
                ),
                (
                    &sizes.long_text_cy[..],
                    &[
                        HERO_TWO_LINES,
                        HERO_TWO_LINES,
                        playing::ARTIST,
                        playing::ALBUM,
                    ][..],
                ),
            ] {
                for i in 1..cy.len() {
                    let apart = cy[i] - cy[i - 1];
                    assert!(apart >= (size[i] + size[i - 1]) / 2.0, "{cy:?}");
                }
            }
            let [left, right] = sizes.tile_x;
            assert!(left >= bar::WIDTH && left + sizes.tile_width <= right);
            assert!(right + sizes.tile_width <= width - lists::ARROW_HIT);
            let mini = width - frame::RIGHT - sizes.mini_width;
            assert!(lists::TABS_MIN.x + sizes.tabs_width + 20.0 <= mini);
            // The last cover in sight is there in part, so that it says "go on".
            let edge = width - lists::ARROW_HIT - left;
            let last = edge % sizes.shelf_pitch;
            assert!(last > 60.0 && last < lists::SHELF_COVER * 0.75, "{last}");
        }
    }

    #[test]
    fn the_card_of_a_call_has_room_for_the_name_and_both_buttons() {
        let first = card::CALL_BUTTONS_RIGHT - card::CALL_BUTTON.x * 2.0 - TOUCH_GAP;
        assert!(card::CALL_NAME_X + card::CALL_NAME_WIDTH <= first);
        assert!(card::CALL_BUTTONS_RIGHT <= card::CALL.right());
        assert!(card::CALL_HIGH >= card::CALL.height());
        assert_eq!(card::CALL.right(), SMALL_WIDTH - frame::RIGHT);
    }

    #[test]
    fn hit_areas_of_the_side_bar_do_not_overlap() {
        let around = |cy: f32, height: f32| (cy - height / 2.0, cy + height / 2.0);
        let mut hits = vec![
            (bar::RESIZE_HIT.top(), bar::RESIZE_HIT.bottom()),
            (bar::CLOCK_HIT.top(), bar::CLOCK_HIT.bottom()),
        ];
        hits.extend(bar::APP_CY.map(|cy| around(cy, bar::APP_HIT_HEIGHT)));
        hits.push((bar::TURN_HIT.top(), bar::TURN_HIT.bottom()));
        hits.push(around(bar::SLOT_CY, bar::SLOT.y));
        hits.push((bar::HOME_HIT.top(), bar::HOME_HIT.bottom()));
        for pair in hits.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "{pair:?}");
        }
        for (top, bottom) in hits {
            assert!(bottom - top >= MIN_TOUCH);
        }
        const { assert!(bar::HOME_HIT.max.y - bar::HOME_HIT.min.y >= MAIN_TOUCH) };
        let slot = bar::SLOT_CY + bar::SLOT.y / 2.0;
        assert_eq!(slot + bar::SLOT_CLEAR, bar::HOME_HIT.top());
        let turn = bar::TURN_HIT;
        let ground = Rect::from_center_size(pos2(bar::CX, bar::TURN_CY), bar::TURN);
        assert!(turn.contains_rect(ground) && bar::PANEL.contains_rect(ground));
        // The circle under a finger covers neither the turn nor the sign of Home.
        let circle = around(bar::SLOT_CY, bar::PRESSED);
        assert!(ground.bottom() <= circle.0);
        assert!(circle.1 <= bar::HOME_CY - bar::HOME_ICON / 2.0);
        assert!(bar::HOME_CY + bar::PRESSED / 2.0 <= bar::PANEL.bottom());
        // Signal and Wi-Fi end above the apps.
        let apps = around(bar::APP_CY[0], bar::APP_HIT_HEIGHT).0;
        assert!(bar::SIGNAL_CY + 17.0 <= apps);
    }
}
