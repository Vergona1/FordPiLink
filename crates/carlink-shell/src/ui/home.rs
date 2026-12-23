//! The launcher grid.

use egui::{Align2, Rect, Ui, pos2, vec2};

use crate::app::{ShellApp, UiAction};
use crate::icons;
use crate::layout::Layout;
use crate::theme::Palette;
use crate::tiles::{self, TileAction};
use crate::ui::widgets::{self, hit};

impl ShellApp {
    /// Draws the rounded icon grid.
    pub(crate) fn draw_home(
        &mut self,
        ui: &mut Ui,
        l: &Layout,
        p: &Palette,
        a: &mut Vec<UiAction>,
    ) {
        let content = l.content_rect();
        let tiles = tiles::launcher_tiles(&self.state.apps);
        let rects = l.grid_cells(content, tiles.len());
        let painter = ui.painter().clone();
        for (index, (tile, rect)) in tiles.iter().zip(rects.iter()).enumerate() {
            let response = hit(ui, *rect, ("tile", index));
            let pressed = response.is_pointer_button_down_on() && tile.available;
            let mut fill = if pressed { p.surface_hi } else { p.surface };
            let mut fg = p.text;
            if !tile.available {
                fill = fill.gamma_multiply(0.6);
                fg = p.text_dim;
            }
            painter.rect_filled(
                *rect,
                egui::CornerRadius::same((l.touch_px * 0.3).min(60.0) as u8),
                fill,
            );

            // Icon in the upper part, caption below.
            let icon_side = (rect.height() * 0.5).min(rect.width() * 0.6);
            let icon_rect = Rect::from_center_size(
                pos2(rect.center().x, rect.top() + rect.height() * 0.38),
                vec2(icon_side, icon_side),
            );
            icons::paint(&painter, tile.icon, icon_rect, fg);
            let caption = widgets::truncate(&tile.title, 14);
            painter.text(
                pos2(rect.center().x, rect.bottom() - rect.height() * 0.16),
                Align2::CENTER_CENTER,
                caption,
                egui::FontId::proportional(l.body_text),
                fg,
            );
            if tile.running {
                painter.circle_filled(
                    pos2(rect.right() - l.gap * 1.5, rect.top() + l.gap * 1.5),
                    (l.gap * 0.6).max(3.0),
                    p.ok,
                );
            }

            if tile.available && response.clicked() {
                match &tile.action {
                    TileAction::Open(screen) => a.push(UiAction::Open(*screen)),
                    TileAction::Launch(app) => {
                        a.push(UiAction::Send(carlink_core::ShellCommand::Launch {
                            app: app.clone(),
                        }));
                    }
                    TileAction::Assistant => a.push(UiAction::Assistant(true)),
                }
            }
        }
    }
}
