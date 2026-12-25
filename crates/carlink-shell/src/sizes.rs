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

// Text.

/// Song, screen title, caller. Bold.
pub const TITLE: f32 = 52.0;
/// Section heading. Bold.
pub const HEADING: f32 = 40.0;
/// Buttons and names in lists. Medium.
pub const CONTROL: f32 = 38.0;
/// Tabs, tiles, values; the clock in bold.
pub const BODY: f32 = 34.0;
/// App names, times, second lines. Medium.
pub const SMALL_TEXT: f32 = 31.0;
/// No text is smaller: shorten the words, then end them in an ellipsis.
pub const MIN_TEXT: f32 = 28.0;
/// The smallest text on a screen of another height.
pub const SCALED_MIN_TEXT: f32 = 20.0;

// Controls.

/// Smallest edge of a hit area; the drawing may be smaller.
pub const MIN_TOUCH: f32 = 87.0;
/// Smallest edge of a main control.
pub const MAIN_TOUCH: f32 = 100.0;
/// The smallest hit area on a screen of another height.
pub const SCALED_MIN_TOUCH: f32 = 48.0;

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
    pub const CLOCK: Vec2 = vec2(115.0, 50.0);
    /// Its hit area.
    pub const CLOCK_HIT: Rect = rect(0.0, 90.0, WIDTH, 90.0);

    /// Signal and Wi-Fi.
    pub const SIGNAL_CY: f32 = 171.0;
    /// Width of both together.
    pub const SIGNAL_WIDTH: f32 = 100.0;
    /// The dot that shows the picture is on its way.
    pub const STATUS_CY: f32 = 210.0;
    /// Its diameter.
    pub const STATUS_DOT: f32 = 12.0;

    /// The apps used last.
    pub const RECENT_CY: [f32; 3] = [342.0, 446.0, 549.0];
    /// Edge of their icons.
    pub const RECENT_ICON: f32 = 87.0;
    /// Corners of their icons.
    pub const RECENT_RADIUS: f32 = 20.0;
    /// Height of their hit areas, around the centre.
    pub const RECENT_HIT_HEIGHT: f32 = 103.0;
    /// The red dot for news, at the top right of an icon.
    pub const NEWS_DOT: f32 = 24.0;

    /// End of a call, or Back in an Android app.
    pub const SLOT_CY: f32 = 660.0;
    /// Its button and hit area.
    pub const SLOT: Vec2 = vec2(115.0, 87.0);

    /// Home.
    pub const HOME_CY: f32 = 813.0;
    /// Edge of its rounded square.
    pub const HOME_ICON: f32 = 46.0;
    /// Its line.
    pub const HOME_LINE: f32 = 6.0;
    /// Its hit area.
    pub const HOME_HIT: Rect = rect(0.0, 750.0, WIDTH, 132.0);
}

/// The home screen.
pub mod home {
    /// Rows of a page.
    pub const ROWS: usize = 2;
    /// Edge of an icon.
    pub const ICON: f32 = 170.0;
    /// Its corners.
    pub const ICON_RADIUS: f32 = 40.0;
    /// From the centre of an icon down to the centre of its name.
    pub const NAME_BELOW: f32 = 129.0;
    /// Height of the pill around the name.
    pub const NAME_HEIGHT: f32 = 50.0;
    /// Its corners.
    pub const NAME_RADIUS: f32 = 14.0;
    /// Room at both sides of the name.
    pub const NAME_PADDING: f32 = 14.0;
    /// The widest pill.
    pub const NAME_MAX_WIDTH: f32 = 230.0;
    /// Height of the red badge on the top right corner of an icon.
    pub const BADGE_HEIGHT: f32 = 73.0;
    /// The highest number a badge shows; above it "99+".
    pub const BADGE_MAX: u32 = 99;
    /// Diameter of a page dot.
    pub const DOT: f32 = 20.0;
    /// From one page dot to the next.
    pub const DOT_PITCH: f32 = 39.0;
}

/// Now playing.
pub mod playing {
    use super::*;

    /// The way to the music lists.
    pub const BACK_C: Pos2 = pos2(200.0, 64.0);
    /// Its circle.
    pub const BACK: f32 = 104.0;
    /// "Queue".
    pub const QUEUE: Vec2 = vec2(350.0, 105.0);
    /// From its right edge to the edge of the screen.
    pub const QUEUE_RIGHT: f32 = 12.0;
    /// Its height on the screen.
    pub const QUEUE_CY: f32 = 62.0;
    /// Corners of the cover.
    pub const COVER_RADIUS: f32 = 12.0;
    /// Text size of the artist.
    pub const ARTIST: f32 = 42.0;
    /// Text size of the album.
    pub const ALBUM: f32 = 41.0;
    /// Width of the previous and next signs.
    pub const SKIP_WIDTH: f32 = 78.0;
    /// The pause sign.
    pub const PAUSE: Vec2 = vec2(55.0, 72.0);
    /// Hit area of previous, pause and next.
    pub const TRANSPORT_HIT: Vec2 = vec2(150.0, 130.0);
    /// Thickness of the bar.
    pub const BAR_HEIGHT: f32 = 18.0;
    /// Height of its hit area.
    pub const BAR_HIT_HEIGHT: f32 = 87.0;
    /// Text size of the times at its ends.
    pub const TIME: f32 = 32.0;
    /// The pill behind an active control of the lower row.
    pub const LOWER: Vec2 = vec2(124.0, 80.0);
    /// Least distance between controls of the lower row.
    pub const LOWER_PITCH: f32 = 130.0;
}

/// Music lists, and the tabs of the phone.
pub mod lists {
    use super::*;

    /// Top left corner of the tabs.
    pub const TABS_MIN: Pos2 = pos2(149.0, 15.0);
    /// Their height.
    pub const TABS_HEIGHT: f32 = 97.0;
    /// The pill of the chosen tab.
    pub const TAB: Vec2 = vec2(149.0, 72.0);
    /// Top of the mini player, at the right edge.
    pub const MINI_TOP: f32 = 4.0;
    /// Its height.
    pub const MINI_HEIGHT: f32 = 110.0;
    /// Its cover.
    pub const MINI_COVER: f32 = 66.0;
    /// Height of a tile.
    pub const TILE_HEIGHT: f32 = 115.0;
    /// From one tile to the next.
    pub const TILE_PITCH: f32 = 135.0;
    /// Centre of the first tile.
    pub const TILE_FIRST_CY: f32 = 216.0;
    /// Corners of a tile.
    pub const TILE_RADIUS: f32 = 22.0;
    /// Cover in a tile.
    pub const TILE_COVER: f32 = 88.0;
    /// Centre of the section heading.
    pub const HEADING_CY: f32 = 644.0;
    /// Top of the shelf.
    pub const SHELF_TOP: f32 = 680.0;
    /// Its covers.
    pub const SHELF_COVER: f32 = 200.0;
    /// From one cover of the shelf to the next.
    pub const SHELF_PITCH: f32 = 218.0;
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
    pub const LEFT: f32 = 160.0;
    /// Height of a row.
    pub const ROW: f32 = 110.0;
    /// Diameter of a key and of a button of the call screen.
    pub const KEY: f32 = 130.0;
    /// Text size of a digit.
    pub const DIGIT: f32 = 52.0;
    /// "Answer" and "Decline".
    pub const ANSWER: Vec2 = vec2(260.0, 110.0);
}

/// The settings.
pub mod settings {
    use super::*;

    /// Left edge of the column.
    pub const LEFT: f32 = 200.0;
    /// Room to the right edge of the screen.
    pub const RIGHT: f32 = 52.0;
    /// Corners of a group.
    pub const GROUP_RADIUS: f32 = 24.0;
    /// Height of a row.
    pub const ROW: f32 = 104.0;
    /// Text size of a name.
    pub const NAME: f32 = 36.0;
    /// A switch.
    pub const SWITCH: Vec2 = vec2(110.0, 64.0);
}

/// Cards of the assistant, of messages, calls and arrivals.
pub mod card {
    /// Left edge.
    pub const LEFT: f32 = 160.0;
    /// Width.
    pub const WIDTH: f32 = 620.0;
    /// Corners.
    pub const RADIUS: f32 = 36.0;
    /// Text size.
    pub const TEXT: f32 = 36.0;
    /// Room below the assistant and messages.
    pub const BOTTOM: f32 = 24.0;
    /// Hit area that closes the assistant.
    pub const CLOSE_HIT: f32 = 100.0;
    /// Top of a question, such as an arrival or an incoming call.
    pub const QUESTION_TOP: f32 = 16.0;
    /// Height of its buttons.
    pub const BUTTON_HEIGHT: f32 = 87.0;
    /// How long a message stays, s.
    pub const MESSAGE_S: f32 = 4.0;
}

/// Search and keyboard.
pub mod search {
    /// Height of the text field.
    pub const FIELD_HEIGHT: f32 = 100.0;
    /// Smallest height of a key.
    pub const KEY_HEIGHT: f32 = 87.0;
    /// Text size of a letter.
    pub const LETTER: f32 = 40.0;
    /// Most suggestions.
    pub const SUGGESTIONS: usize = 3;
    /// Height of a suggestion.
    pub const ROW: f32 = 87.0;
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
    /// Heights of title, artist and album.
    pub text_cy: [f32; 3],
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
    /// Width of the mini player; the small one has only the cover and pause.
    pub mini_width: f32,
    /// The mini player shows the title.
    pub mini_title: bool,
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
    text_cy: [217.0, 273.0, 330.0],
    transport_cx: [333.0, 694.0, 1053.0],
    transport_cy: 491.0,
    bar_x: [293.0, 1093.0],
    bar_cy: 647.0,
    lower_cy: 778.0,
    tabs_width: 702.0,
    mini_width: 617.0,
    mini_title: true,
    tile_x: [231.0, 999.0],
    tile_width: 746.0,
};

/// 1334 px.
pub const SMALL: Sizes = Sizes {
    home_cx: &[316.0, 589.0, 865.0, 1141.0],
    home_cy: [214.0, 573.0],
    home_dots_cy: 862.0,
    cover: rect(868.0, 208.0, 430.0, 430.0),
    text_cx: 506.0,
    text_width: 640.0,
    text_cy: [243.0, 302.0, 356.0],
    transport_cx: [269.0, 506.0, 741.0],
    transport_cy: 574.0,
    bar_x: [292.0, 1182.0],
    bar_cy: 735.0,
    lower_cy: 822.0,
    tabs_width: 620.0,
    mini_width: 300.0,
    mini_title: false,
    tile_x: [168.0, 710.0],
    tile_width: 520.0,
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
            let text = sizes.text_cx - sizes.text_width / 2.0;
            assert!(text >= bar::WIDTH && text + sizes.text_width <= sizes.cover.left());
            for x in sizes.transport_cx {
                let hit =
                    Rect::from_center_size(pos2(x, sizes.transport_cy), playing::TRANSPORT_HIT);
                assert!(content.contains_rect(hit), "{hit}");
            }
            let [left, right] = sizes.tile_x;
            assert!(left >= bar::WIDTH && left + sizes.tile_width <= right);
            assert!(right + sizes.tile_width <= width);
            let mini = width - sizes.mini_width;
            assert!(lists::TABS_MIN.x + sizes.tabs_width <= mini);
        }
    }

    #[test]
    fn hit_areas_of_the_side_bar_do_not_overlap() {
        let around = |cy: f32, height: f32| (cy - height / 2.0, cy + height / 2.0);
        let mut hits = vec![
            (bar::RESIZE_HIT.top(), bar::RESIZE_HIT.bottom()),
            (bar::CLOCK_HIT.top(), bar::CLOCK_HIT.bottom()),
        ];
        hits.extend(bar::RECENT_CY.map(|cy| around(cy, bar::RECENT_HIT_HEIGHT)));
        hits.push(around(bar::SLOT_CY, bar::SLOT.y));
        hits.push((bar::HOME_HIT.top(), bar::HOME_HIT.bottom()));
        for pair in hits.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "{pair:?}");
        }
        for (top, bottom) in hits {
            assert!(bottom - top >= MIN_TOUCH);
        }
    }
}
