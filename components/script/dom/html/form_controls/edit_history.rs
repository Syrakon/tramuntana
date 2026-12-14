/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What the user changed in a text control, to undo it and do it again.

use std::collections::VecDeque;

use malloc_size_of_derive::MallocSizeOf;

/// The most steps that are kept.
const MAX_STEPS: usize = 200;
/// The most text, in bytes, that the steps kept may hold between them. The last one is
/// kept whatever it holds.
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// One replacement of a stretch of the text by another.
#[derive(Clone, Debug, MallocSizeOf, PartialEq)]
pub(crate) struct Edit {
    /// Where the stretch starts, in bytes.
    pub(crate) at: usize,
    pub(crate) removed: String,
    pub(crate) inserted: String,
}

impl Edit {
    fn bytes(&self) -> usize {
        self.removed.len() + self.inserted.len()
    }
}

/// What an edit comes from, which says whether it goes on from the one before: text typed
/// or erased a key at a time is undone by the word, not by the letter.
#[derive(Clone, Copy, Debug, Default, MallocSizeOf, PartialEq)]
pub(crate) enum EditKind {
    Typing,
    Erasing,
    /// Text being composed by an input method, replaced each time it changes.
    Composing,
    /// Anything else: pasted, cut, a line break. Always a step of its own.
    #[default]
    Whole,
}

#[derive(Debug, Default, MallocSizeOf)]
pub(crate) struct EditHistory {
    undo: VecDeque<Edit>,
    redo: Vec<Edit>,
    /// What the last edit came from, while the next one may still go on from it.
    last: Option<EditKind>,
    bytes: usize,
}

impl EditHistory {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Have the next edit start a step of its own.
    pub(crate) fn end_step(&mut self) {
        self.last = None;
    }

    pub(crate) fn record(&mut self, edit: Edit, kind: EditKind) {
        if edit.removed == edit.inserted {
            return;
        }
        self.redo.clear();
        self.bytes += edit.bytes();
        let goes_on = self.last == Some(kind);
        self.last = Some(kind);
        if !(goes_on && self.join(&edit, kind)) {
            self.undo.push_back(edit);
        }
        while self.undo.len() > 1 && (self.undo.len() > MAX_STEPS || self.bytes > MAX_BYTES) {
            if let Some(forgotten) = self.undo.pop_front() {
                self.bytes = self.bytes.saturating_sub(forgotten.bytes());
            }
        }
    }

    /// Make `edit` part of the last step, if it follows on from it.
    fn join(&mut self, edit: &Edit, kind: EditKind) -> bool {
        let Some(step) = self.undo.back_mut() else {
            return false;
        };
        match kind {
            EditKind::Typing => {
                let starts_word = step.inserted.ends_with(char::is_whitespace) &&
                    !edit.inserted.starts_with(char::is_whitespace);
                if !edit.removed.is_empty() ||
                    edit.at != step.at + step.inserted.len() ||
                    starts_word
                {
                    return false;
                }
                step.inserted.push_str(&edit.inserted);
            },
            EditKind::Erasing if edit.at + edit.removed.len() == step.at => {
                step.at = edit.at;
                step.removed.insert_str(0, &edit.removed);
            },
            EditKind::Erasing if edit.at == step.at => step.removed.push_str(&edit.removed),
            EditKind::Erasing => return false,
            EditKind::Composing => {
                if edit.at != step.at || edit.removed != step.inserted {
                    return false;
                }
                self.bytes = self.bytes.saturating_sub(2 * edit.removed.len());
                step.inserted = edit.inserted.clone();
            },
            EditKind::Whole => return false,
        }
        true
    }

    /// The last step, which the caller is to put back: `inserted` by `removed`.
    pub(crate) fn undo(&mut self) -> Option<Edit> {
        let edit = self.undo.pop_back()?;
        self.bytes = self.bytes.saturating_sub(edit.bytes());
        self.redo.push(edit.clone());
        self.last = None;
        Some(edit)
    }

    /// The step undone last, which the caller is to do again: `removed` by `inserted`.
    pub(crate) fn redo(&mut self) -> Option<Edit> {
        let edit = self.redo.pop()?;
        self.bytes += edit.bytes();
        self.undo.push_back(edit.clone());
        self.last = None;
        Some(edit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(at: usize, removed: &str, inserted: &str) -> Edit {
        Edit {
            at,
            removed: removed.to_owned(),
            inserted: inserted.to_owned(),
        }
    }

    #[test]
    fn typing_is_undone_by_the_word() {
        let mut history = EditHistory::default();
        for (at, letter) in "hi you".chars().enumerate() {
            history.record(edit(at, "", &letter.to_string()), EditKind::Typing);
        }
        assert_eq!(history.undo(), Some(edit(3, "", "you")));
        assert_eq!(history.undo(), Some(edit(0, "", "hi ")));
        assert_eq!(history.undo(), None);
        assert_eq!(history.redo(), Some(edit(0, "", "hi ")));
        // A new change leaves nothing to do again.
        history.record(edit(3, "", "x"), EditKind::Typing);
        assert_eq!(history.redo(), None);
    }

    #[test]
    fn erasing_either_way_is_one_step() {
        let mut history = EditHistory::default();
        // "abcd" with the caret after "b": backspace twice, then delete.
        history.record(edit(1, "b", ""), EditKind::Erasing);
        history.record(edit(0, "a", ""), EditKind::Erasing);
        history.record(edit(0, "c", ""), EditKind::Erasing);
        assert_eq!(history.undo(), Some(edit(0, "abc", "")));
    }

    #[test]
    fn a_composition_is_one_step() {
        let mut history = EditHistory::default();
        history.record(edit(2, "", "´"), EditKind::Composing);
        history.record(edit(2, "´", "á"), EditKind::Composing);
        assert_eq!(history.undo(), Some(edit(2, "", "á")));
    }

    #[test]
    fn steps_apart_stay_apart() {
        let mut history = EditHistory::default();
        history.record(edit(0, "", "a"), EditKind::Typing);
        history.end_step();
        history.record(edit(1, "", "b"), EditKind::Typing);
        history.record(edit(0, "ab", "pasted"), EditKind::Whole);
        assert_eq!(history.undo(), Some(edit(0, "ab", "pasted")));
        assert_eq!(history.undo(), Some(edit(1, "", "b")));
    }

    #[test]
    fn what_is_kept_has_a_limit() {
        let mut history = EditHistory::default();
        let big = "x".repeat(MAX_BYTES / 2);
        for _ in 0..4 {
            history.record(edit(0, "", &big), EditKind::Whole);
        }
        assert!(history.undo.len() <= 2);
        assert!(history.bytes <= MAX_BYTES);
        history.clear();
        assert_eq!(history.bytes, 0);
    }
}
