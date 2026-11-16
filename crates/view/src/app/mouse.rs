//! Pointer presses use the history height and draft border of the last screen.
use super::{App, Intent};
use crate::{
    command::{Action, Focus, Way},
    outline::Hit,
};
use lh_front::keys::MouseKind;

impl App {
    /// Gives pointer input the same history, editor and menu actions as the keys.
    pub(super) fn mouse(
        &mut self,
        kind: MouseKind,
        column: u16,
        row: u16,
        intents: &mut Vec<Intent>,
    ) {
        if kind == MouseKind::Press && self.focus() == Focus::Question {
            return;
        }
        let (column, row) = (usize::from(column), usize::from(row));
        let way = match kind {
            MouseKind::WheelUp => Some(Way::Back),
            MouseKind::WheelDown => Some(Way::On),
            MouseKind::Press => None,
        };
        if let Some(stage) = self.menus.last_mut() {
            if let Some(way) = way {
                stage.menu.step(way);
            } else if stage.menu.hit(row) {
                self.act(Action::Choose, intents);
            }
            return;
        }

        // The wheel goes three rows, without changing focus: over a draft
        // that shows only a part of itself in the draft, anywhere else in
        // the history.
        if let Some(way) = way {
            let over = row > self.border && self.focus() != Focus::Question;

            if !over || !self.view.composer.wheel(way == Way::On, 3) {
                self.scroll(3, way);
            }
            return;
        }
        let history = row
            .checked_sub(self.start_rows)
            .filter(|row| *row < self.view.rows);

        if let Some(row) = history {
            match self.view.outline.hit(column, row) {
                Some(Hit::Fold(key)) => {
                    self.view.outline.toggle(key);
                    self.lay();
                }
                Some(Hit::Block { key, .. }) => {
                    self.view.outline.go(key);
                    self.view.base = Focus::History;
                }
                None => {}
            }
        } else if row > self.border {
            self.view.base = Focus::Composer;
        } else if row == self.border && column < self.badge {
            // The parent's name goes to the parent; the rest lists them all.
            match self.parent_at(column) {
                Some(parent) => self.show(&parent),
                None => self.act(Action::Sessions, intents),
            }
        }
    }
}
