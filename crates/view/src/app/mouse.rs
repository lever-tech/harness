//! Pointer presses use the history height and draft border of the last screen.
use super::{App, Intent};
use crate::{
    command::{Action, Focus, Way},
    menu::Hit as MenuHit,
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
        if kind == MouseKind::Press {
            if self.focus() == Focus::Question {
                return;
            }
            self.pending.clear();
        }
        let (column, row) = (usize::from(column), usize::from(row));
        let way = match kind {
            MouseKind::WheelUp => Some(Way::Back),
            MouseKind::WheelDown => Some(Way::On),
            MouseKind::Press => None,
        };
        if let Some(stage) = self.menus.last_mut() {
            if let Some(way) = way {
                if !stage.menu.wheel(row, way == Way::On, 3) {
                    stage.menu.step(way);
                }

                return;
            }
            match stage.menu.press(row, column, usize::from(self.width)) {
                // The chevron closes or opens what it stands before: the
                // list stays, the row chosen with it.
                Some(MenuHit::Fold) => {
                    stage.menu.fold();
                }
                Some(MenuHit::Item) => self.choose(intents),
                Some(MenuHit::Query { row, column }) => stage.menu.click_query(row, column),
                None => {}
            }
            return;
        }

        // The wheel goes three rows, without changing focus: over an open
        // review in the review, over a draft that shows only a part of itself
        // in the draft, anywhere else in the history.
        if let Some(way) = way {
            if self.review.is_some() && row < self.review_rows {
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
            return;
        }
        if let Some((sticky_row, key)) = self.sticky_prompt
            && row == sticky_row
        {
            self.view.outline.go(key);
            self.view.base = Focus::History;
            return;
        }

        let history = row
            .checked_sub(self.top_rows)
            .filter(|row| *row < self.view.rows);

        if let Some(row) = history {
            match self.view.outline.hit(column, row) {
                Some(Hit::Fold(key)) => {
                    self.view.outline.go(key);
                    self.view.base = Focus::History;
                    self.fold(None);
                }
                Some(Hit::Block { key, .. }) => {
                    self.view.outline.go(key);
                    self.view.base = Focus::History;
                }
                None => {}
            }
        } else if row >= self.editor_top {
            self.view.base = Focus::Composer;
            self.view.composer.click(row - self.editor_top, column);
        } else if row + 1 == self.editor_top && column < self.badge {
            // The parent's name goes to the parent; the rest lists them all.
            match self.parent_at(column) {
                Some(parent) => self.show(&parent),
                None => self.act(Action::Sessions, intents),
            }
        }
    }
}
