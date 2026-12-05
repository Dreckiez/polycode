use std::{borrow::Cow, collections::BTreeSet, ops::Range, rc::Rc};

use super::super::syntax::{Fold, Span};

#[derive(Default)]
pub(super) struct Folding {
    folds: Vec<Fold>,
    collapsed: BTreeSet<usize>,
    pub(super) projection: Rc<Projection>,
}

#[derive(Default)]
pub(super) struct Projection {
    gaps: Vec<Gap>,
}

struct Gap {
    source: Range<usize>,
    display: usize,
    removed_bytes: usize,
    removed_lines: usize,
}

impl Projection {
    pub(super) fn source(&self, display: usize) -> usize {
        let end = self.gaps.partition_point(|gap| gap.display <= display);
        display
            + end
                .checked_sub(1)
                .map_or(0, |index| self.gaps[index].removed_bytes)
    }

    pub(super) fn display(&self, source: usize) -> usize {
        let end = self.gaps.partition_point(|gap| gap.source.start <= source);
        end.checked_sub(1).map_or(source, |index| {
            let gap = &self.gaps[index];
            if source < gap.source.end {
                gap.display
            } else {
                source - gap.removed_bytes
            }
        })
    }

    pub(super) fn line_number(&self, display_byte: usize, display_line: usize) -> usize {
        let end = self.gaps.partition_point(|gap| gap.display <= display_byte);
        display_line
            + end
                .checked_sub(1)
                .map_or(0, |index| self.gaps[index].removed_lines)
            + 1
    }

    pub(super) fn text_and_spans<'a>(
        &self,
        source: &'a str,
        spans: &'a [Span],
    ) -> (Cow<'a, str>, Cow<'a, [Span]>) {
        if self.gaps.is_empty() {
            return (Cow::Borrowed(source), Cow::Borrowed(spans));
        }
        let mut text =
            String::with_capacity(source.len() - self.gaps.last().unwrap().removed_bytes);
        let mut start = 0;
        for gap in &self.gaps {
            text.push_str(&source[start..gap.source.start]);
            start = gap.source.end;
        }
        text.push_str(&source[start..]);
        let spans = spans
            .iter()
            .filter_map(|span| {
                let mut display = span.clone();
                display.bytes = self.display(span.bytes.start)..self.display(span.bytes.end);
                (!display.bytes.is_empty()).then_some(display)
            })
            .collect();
        (Cow::Owned(text), Cow::Owned(spans))
    }
}

impl Folding {
    pub(super) fn set(&mut self, folds: Vec<Fold>, text: &str) {
        self.folds = folds;
        self.collapsed.retain(|header| {
            self.folds
                .binary_search_by_key(header, |fold| fold.header)
                .is_ok()
        });
        self.rebuild(text);
    }

    pub(super) fn marker(&self, start: usize) -> Option<&'static str> {
        self.folds
            .binary_search_by_key(&start, |fold| fold.header)
            .ok()?;
        Some(if self.collapsed.contains(&start) {
            "▸"
        } else {
            "▾"
        })
    }

    pub(super) fn toggle(&mut self, header: usize, text: &str) -> Option<Range<usize>> {
        let index = self
            .folds
            .binary_search_by_key(&header, |fold| fold.header)
            .ok()?;
        if !self.collapsed.remove(&header) {
            self.collapsed.insert(header);
        }
        let hidden = self.folds[index].hidden.clone();
        self.rebuild(text);
        Some(hidden)
    }

    pub(super) fn reveal(&mut self, cursor: usize, text: &str) -> bool {
        if self.collapsed.is_empty() {
            return false;
        }
        let len = self.collapsed.len();
        for fold in self
            .folds
            .iter()
            .filter(|fold| fold.hidden.contains(&cursor))
        {
            self.collapsed.remove(&fold.header);
        }
        if self.collapsed.len() != len {
            self.rebuild(text);
            return true;
        }
        false
    }

    pub(super) fn unfold_all(&mut self) -> bool {
        if self.collapsed.is_empty() {
            return false;
        }
        self.collapsed.clear();
        self.projection = Rc::default();
        true
    }

    pub(super) fn edited(&mut self, start: usize, old_end: usize, new_end: usize, text: &str) {
        if self.folds.is_empty() {
            return;
        }
        let previous = std::mem::take(&mut self.collapsed);
        self.folds.retain_mut(|fold| {
            let old = fold.header;
            if old_end <= fold.header && start < fold.header {
                fold.header = fold.header - old_end + new_end;
                fold.hidden =
                    (fold.hidden.start - old_end + new_end)..(fold.hidden.end - old_end + new_end);
            } else if start < fold.hidden.end {
                return false;
            }
            if previous.contains(&old) {
                self.collapsed.insert(fold.header);
            }
            true
        });
        self.rebuild(text);
    }

    fn rebuild(&mut self, text: &str) {
        let mut gaps: Vec<Gap> = Vec::new();
        let mut removed_bytes = 0;
        let mut removed_lines = 0;
        for fold in self
            .folds
            .iter()
            .filter(|fold| self.collapsed.contains(&fold.header))
        {
            if gaps
                .last()
                .is_some_and(|gap| gap.source.end >= fold.hidden.start)
            {
                continue;
            }
            let display = fold.hidden.start - removed_bytes;
            removed_bytes += fold.hidden.len();
            removed_lines += text.as_bytes()[fold.hidden.clone()]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count();
            gaps.push(Gap {
                source: fold.hidden.clone(),
                display,
                removed_bytes,
                removed_lines,
            });
        }
        self.projection = Rc::new(Projection { gaps });
    }
}
