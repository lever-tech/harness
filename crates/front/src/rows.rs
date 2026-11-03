//! The one row window, with amortized front retirement. Retired slots hold no
//! strings, links, cells, origins or interaction targets. There is no second
//! content window: callers still see exactly one contiguous logical slice.
use crate::line::{Line, Row, RowKind};
use std::{
    ops::{Deref, DerefMut, Range},
    slice,
};

#[derive(Debug, Default)]
pub struct Rows {
    rows: Vec<Row>,
    first: usize,
}
impl Rows {
    pub(crate) fn push(&mut self, row: Row) {
        if self.first > 0 && self.first >= self.len() {
            self.compact();
        }
        self.rows.push(row);
    }
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.first = 0;
    }
    pub(crate) fn retire(&mut self, count: usize) {
        for row in &mut self.rows[self.first..self.first + count] {
            *row = Row::new(0, RowKind::Paragraph, Line(Vec::new()));
        }
        self.first += count;
    }
    pub(crate) fn truncate(&mut self, len: usize) {
        self.rows.truncate(self.first + len);
    }
    pub(crate) fn split_off(&mut self, index: usize) -> Vec<Row> {
        self.rows.split_off(self.first + index)
    }
    pub fn splice(&mut self, range: Range<usize>, rows: Vec<Row>) {
        self.rows
            .splice(self.first + range.start..self.first + range.end, rows);
    }
    pub(crate) fn retain(&mut self, predicate: impl FnMut(&Row) -> bool) {
        self.compact();
        self.rows.retain(predicate);
    }
    pub(crate) fn capacity(&self) -> usize {
        self.rows.capacity()
    }
    pub(crate) fn shrink_to(&mut self, capacity: usize) {
        self.compact();
        self.rows.shrink_to(capacity);
    }
    /// The vector's unused slots are real metadata too, including retired
    /// front slots. Tighten ONLY when their actual charge needs it.
    pub(crate) fn unused_bytes(&self) -> usize {
        (self.rows.capacity() - self.len()) * std::mem::size_of::<Row>()
    }
    pub(crate) fn tidy(&mut self, active_metadata: usize, limit: usize) {
        if active_metadata + self.unused_bytes() > limit {
            self.compact();
            self.rows.shrink_to_fit();
        }
    }
    fn compact(&mut self) {
        self.rows.drain(..self.first);
        self.first = 0;
    }
    pub(crate) fn into_vec(mut self) -> Vec<Row> {
        self.compact();
        self.rows
    }
}
impl From<Vec<Row>> for Rows {
    fn from(rows: Vec<Row>) -> Self {
        Self { rows, first: 0 }
    }
}
impl Deref for Rows {
    type Target = [Row];
    fn deref(&self) -> &[Row] {
        &self.rows[self.first..]
    }
}
impl DerefMut for Rows {
    fn deref_mut(&mut self) -> &mut [Row] {
        &mut self.rows[self.first..]
    }
}
impl<'a> IntoIterator for &'a Rows {
    type Item = &'a Row;
    type IntoIter = slice::Iter<'a, Row>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a> IntoIterator for &'a mut Rows {
    type Item = &'a mut Row;
    type IntoIter = slice::IterMut<'a, Row>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
impl Clone for Rows {
    fn clone(&self) -> Self {
        self.to_vec().into()
    }
}
impl PartialEq for Rows {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}
