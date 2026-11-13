//! Pointer actions use the regions of the last screen, never guessed row positions.
use super::{App, Intent};
use crate::{
    command::{Action, Focus, Way},
    outline::Hit,
};
use lh_front::keys::MouseKind;
use std::ops::Range;

/// The last screen's cell regions, with facts between history and the draft border.
#[derive(Default)]
pub(super) enum Places {
    #[default]
    None,
    Page {
        width: usize,
        height: usize,
        history: usize,
        border: usize,
        badge: usize,
        parent: Option<Range<usize>>,
    },
    Menu {
        width: usize,
        height: usize,
        first: usize,
    },
}

impl App {
    /// Gives a primary press or wheel step the same actions that the keys use.
    pub(super) fn mouse(
        &mut self,
        kind: MouseKind,
        column: u16,
        row: u16,
        intents: &mut Vec<Intent>,
    ) {
        if self.lost || kind == MouseKind::Press && self.focus() == Focus::Question {
            return;
        }
        let (column, row) = (usize::from(column), usize::from(row));
        let way = match kind {
            MouseKind::WheelUp => Some(Way::Back),
            MouseKind::WheelDown => Some(Way::On),
            MouseKind::Press => None,
        };

        match &self.places {
            Places::Menu {
                width,
                height,
                first,
            } if column < *width && row < *height => {
                let first = *first;
                let Some(stage) = self.menus.last_mut() else {
                    return;
                };
                if let Some(way) = way {
                    stage.menu.step(way);
                } else if row >= first && stage.menu.hit(row) {
                    self.act(Action::Choose, intents);
                }
            }

            Places::Page {
                width,
                height,
                history,
                border,
                badge,
                parent,
            } if column < *width && row < *height && self.menus.is_empty() => {
                if row < *history {
                    if let Some(way) = way {
                        self.scroll(3, way);
                    } else {
                        match self.view.outline.hit(column, row) {
                            Some(Hit::Fold(key)) => self.view.outline.toggle(key),
                            Some(Hit::Block { key, .. }) => {
                                self.view.outline.go(key);
                                self.view.base = Focus::History;
                            }
                            None => {}
                        }
                    }
                } else if kind == MouseKind::Press && row > *border {
                    self.view.base = Focus::Composer;
                } else if kind == MouseKind::Press && row == *border && column < *badge {
                    if parent.as_ref().is_some_and(|span| span.contains(&column)) {
                        if let Some((parent, _)) = self.view.session.rsplit_once('/') {
                            let parent = parent.to_owned();
                            self.show(&parent);
                        }
                    } else {
                        self.act(Action::Sessions, intents);
                    }
                }
            }

            _ => {}
        }
    }
}
