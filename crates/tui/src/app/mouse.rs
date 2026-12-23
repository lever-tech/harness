//! Pointer presses use the history height and draft border of the last screen.
//!
//! A press on a block does nothing yet: it arms the selection that a drag
//! makes, or the click its release makes on a head row. A menu over the
//! history takes the press and the wheel, and a drag or a release over it
//! changes nothing.
use super::{App, Intent};
use crate::menu::Hit as MenuHit;
use lh_front::keys::MouseKind;
use lh_view::command::{Focus, Way};

impl App {
    /// Gives pointer input the same history, editor and menu actions as the keys.
    pub(super) fn mouse(
        &mut self,
        kind: MouseKind,
        column: u16,
        row: u16,
        now_ms: u64,
        intents: &mut Vec<Intent>,
    ) {
        // Every pointer occurrence ends a chord and the esc gesture: a wheel
        // step, a drag and a release are no more a key of either than a press.
        self.last_esc = None;
        self.pending.clear();

        // The question's keys are the question's, and the mouse's press with
        // them — but its own rows are text like the rest: a press on one of
        // them is the selection's, so what it says can be copied whole.
        // By design, as on main: a press on the border's name does nothing while a question waits.
        // The way back to the end answers nothing, and stays pressable.
        let quiet = self.on_panel(row.into()) || self.on_latest(column.into(), row.into());
        if kind == MouseKind::Press && self.focus() == Focus::Question && !quiet {
            return;
        }
        let (column, row) = (usize::from(column), usize::from(row));

        if !self.menus.is_empty() {
            self.menu(kind, column, row, intents);

            return;
        }

        match kind {
            MouseKind::WheelUp | MouseKind::WheelDown => {
                let way = match kind {
                    MouseKind::WheelUp => Way::Back,
                    _ => Way::On,
                };
                self.wheel(row, way);
            }
            MouseKind::Press => self.press(column, row, now_ms),
            MouseKind::Drag => self.drag(column, row, now_ms),
            MouseKind::Release => self.release(intents),
        }
    }

    /// The wheel, over a menu: three rows of it, its query's list when the
    /// person can see that much.
    fn menu(&mut self, kind: MouseKind, column: usize, row: usize, intents: &mut Vec<Intent>) {
        let width = usize::from(self.width);
        let Some(stage) = self.menus.last_mut() else {
            return;
        };

        match kind {
            MouseKind::WheelUp | MouseKind::WheelDown => {
                let (way, down) = match kind {
                    MouseKind::WheelUp => (Way::Back, false),
                    _ => (Way::On, true),
                };
                if !stage.menu.wheel(row, down, 3) {
                    stage.menu.step(way);
                }
            }
            MouseKind::Press => match stage.menu.press(row, column, width) {
                // The chevron closes or opens what it stands before: the
                // list stays, the row chosen with it.
                Some(MenuHit::Fold) => {
                    stage.menu.fold();
                }
                Some(MenuHit::Item) => self.choose(intents),
                Some(MenuHit::Query { row, column }) => stage.menu.click_query(row, column),
                None => {}
            },
            // The keys are in the query: a drag or a release over the list
            // changes nothing the press did not.
            MouseKind::Drag | MouseKind::Release => {}
        }
    }

    /// The wheel, without changing focus: over an open review in the review,
    /// which stands over the draft, then over a draft that shows only a part
    /// of itself in the draft, anywhere else in the history.
    fn wheel(&mut self, row: usize, way: Way) {
        let review = self.view.rows..self.view.rows + self.review_rows;
        if self.review.is_some() && review.contains(&row) {
            let delta = match way {
                Way::On => 3,
                Way::Back => -3,
            };

            self.scroll_review(delta);

            return;
        }

        let over = row >= self.editor_top && self.focus() != Focus::Question;

        if !over || !self.view.composer.wheel(way == Way::On, 3) {
            self.scroll(3, way);
        }
    }
}
