// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Maifee Ul Asad
//
// Author: Maifee Ul Asad

//! Undo and redo.
//!
//! # Snapshots, not commands
//!
//! Every edit pushes a copy of the whole [`Document`]. A command-based history
//! — "the inverse of a move is a move the other way" — is smaller and is how a
//! mature editor does it, and it is also a second implementation of every
//! operation, each of which can be subtly wrong in a way that only shows up
//! after four undos.
//!
//! A snapshot cannot be subtly wrong. A scene of a thousand nodes is a few
//! hundred kilobytes, and sixty-four of them is tens of megabytes — which is
//! nothing for a tool, and the reason this is the right trade **for an
//! editor** and would not be for a game.
//!
//! When scenes get big enough for that to stop being true, the thing to change
//! is this file. Nothing else knows how history works.
//!
//! # Coalescing
//!
//! Holding a movement key produces an edit every frame, and a history that
//! recorded each one would need sixty undos to reverse a second of dragging.
//! Edits of the same [`EditKind`] within [`COALESCE_WINDOW`] collapse into the
//! one before them — so an undo reverses *a drag*, which is what a person
//! means by it.

use std::time::{Duration, Instant};

use mua_scene::Document;

/// How many snapshots are kept.
///
/// Beyond this the oldest is dropped: an editor open for an afternoon would
/// otherwise accumulate every state it had ever been in.
pub const CAPACITY: usize = 64;

/// Edits of the same kind closer together than this collapse into one.
pub const COALESCE_WINDOW: Duration = Duration::from_millis(400);

/// What kind of change an edit was.
///
/// Only used to decide what may coalesce with what: two nudges merge, a nudge
/// and a delete do not — or one undo would reverse both, and the deletion
/// would be the surprise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    /// Moving, rotating or scaling.
    Transform,
    /// Adding, removing or reparenting.
    Structure,
    /// Renaming, visibility, anything else.
    Property,
}

struct Entry {
    document: Document,
    kind: EditKind,
    at: Instant,
}

/// The undo and redo stacks.
pub struct History {
    undo: Vec<Entry>,
    redo: Vec<Document>,
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

impl History {
    /// An empty history.
    #[must_use]
    pub fn new() -> Self {
        Self { undo: Vec::new(), redo: Vec::new() }
    }

    /// How many undo steps are available.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.undo.len()
    }

    /// `true` when there is something to undo.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// `true` when there is something to redo.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Forgets everything. For opening a different file.
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    /// Records the state **before** an edit.
    ///
    /// Called with the document as it was, not as it will be: undo restores a
    /// previous state, so that is what has to be kept.
    pub fn record(&mut self, before: Document, kind: EditKind) {
        self.record_at(before, kind, Instant::now());
    }

    /// `record`, with the clock supplied — so coalescing can be tested without
    /// a test that sleeps.
    pub fn record_at(&mut self, before: Document, kind: EditKind, now: Instant) {
        // Any new edit invalidates the redo branch. Keeping it would let a
        // user redo their way into a state that never followed from what they
        // are now looking at.
        self.redo.clear();

        if let Some(last) = self.undo.last() {
            if last.kind == kind
                && kind == EditKind::Transform
                && now.saturating_duration_since(last.at) < COALESCE_WINDOW
            {
                // Collapse into the existing entry: the state before the first
                // nudge of a drag is the one an undo should return to.
                if let Some(last) = self.undo.last_mut() {
                    last.at = now;
                }
                return;
            }
        }

        self.undo.push(Entry { document: before, kind, at: now });
        if self.undo.len() > CAPACITY {
            self.undo.remove(0);
        }
    }

    /// Steps back, given the document as it is now.
    ///
    /// Returns what to restore, or `None` when there is nothing to undo.
    pub fn undo(&mut self, current: Document) -> Option<Document> {
        let entry = self.undo.pop()?;
        self.redo.push(current);
        Some(entry.document)
    }

    /// Steps forward again.
    pub fn redo(&mut self, current: Document) -> Option<Document> {
        let document = self.redo.pop()?;
        // Redoing is itself undoable, and the entry it pushes must not
        // coalesce with whatever came before it — hence `Structure`, which
        // never merges.
        self.undo.push(Entry { document: current, kind: EditKind::Structure, at: Instant::now() });
        Some(document)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mua_scene::format::{self, CURRENT_VERSION};
    use mua_scene::{Scene, Transform};

    fn document(name: &str) -> Document {
        let mut scene = Scene::new();
        scene.add_root(name, Transform::IDENTITY);
        format::to_document(&scene, &[])
    }

    fn empty() -> Document {
        Document { version: CURRENT_VERSION, ..Document::default() }
    }

    #[test]
    fn undo_returns_the_state_before_the_edit() {
        let mut history = History::new();
        let before = document("first");
        history.record(before.clone(), EditKind::Structure);

        let after = document("second");
        let restored = history.undo(after).expect("something to undo");
        assert_eq!(restored, before);
        assert!(!history.can_undo());
        assert!(history.can_redo());
    }

    #[test]
    fn redo_goes_forward_again() {
        let mut history = History::new();
        let first = document("first");
        let second = document("second");
        history.record(first.clone(), EditKind::Structure);

        let back = history.undo(second.clone()).expect("undo");
        assert_eq!(back, first);
        let forward = history.redo(back).expect("redo");
        assert_eq!(forward, second);
        assert!(history.can_undo(), "redoing is itself undoable");
    }

    #[test]
    fn an_edit_after_an_undo_discards_the_redo_branch() {
        // Keeping it would let a user redo into a state that never followed
        // from what they are looking at.
        let mut history = History::new();
        history.record(document("a"), EditKind::Structure);
        history.undo(document("b")).expect("undo");
        assert!(history.can_redo());

        history.record(document("c"), EditKind::Structure);
        assert!(!history.can_redo());
    }

    #[test]
    fn nothing_to_undo_is_none_rather_than_a_panic() {
        let mut history = History::new();
        assert!(history.undo(empty()).is_none());
        assert!(history.redo(empty()).is_none());
    }

    #[test]
    fn rapid_transforms_collapse_into_one_undo() {
        // Holding a movement key makes an edit every frame. Sixty undos to
        // reverse a second of dragging is not what a person means by undo.
        let mut history = History::new();
        let start = Instant::now();
        for i in 0..60 {
            history.record_at(
                document("drag"),
                EditKind::Transform,
                start + Duration::from_millis(i * 16),
            );
        }
        assert_eq!(history.depth(), 1, "a whole drag is one step");
    }

    #[test]
    fn a_pause_breaks_the_coalescing() {
        let mut history = History::new();
        let start = Instant::now();
        history.record_at(document("a"), EditKind::Transform, start);
        history.record_at(document("b"), EditKind::Transform, start + Duration::from_millis(100));
        assert_eq!(history.depth(), 1);
        history.record_at(document("c"), EditKind::Transform, start + Duration::from_secs(2));
        assert_eq!(history.depth(), 2, "a pause is a new step");
    }

    #[test]
    fn different_kinds_never_coalesce() {
        // One undo reversing a move *and* a deletion would make the deletion
        // the surprise.
        let mut history = History::new();
        let start = Instant::now();
        history.record_at(document("a"), EditKind::Transform, start);
        history.record_at(document("b"), EditKind::Structure, start + Duration::from_millis(10));
        history.record_at(document("c"), EditKind::Transform, start + Duration::from_millis(20));
        assert_eq!(history.depth(), 3);
    }

    #[test]
    fn structural_edits_never_coalesce_with_each_other_either() {
        // Deleting two nodes quickly is two deletions, and undoing should
        // bring back one at a time.
        let mut history = History::new();
        let start = Instant::now();
        history.record_at(document("a"), EditKind::Structure, start);
        history.record_at(document("b"), EditKind::Structure, start + Duration::from_millis(10));
        assert_eq!(history.depth(), 2);
    }

    #[test]
    fn the_history_is_bounded() {
        // An editor open for an afternoon would otherwise keep every state it
        // had ever been in.
        let mut history = History::new();
        let start = Instant::now();
        for i in 0..(CAPACITY * 2) {
            history.record_at(
                document("x"),
                EditKind::Structure,
                start + Duration::from_secs(i as u64),
            );
        }
        assert_eq!(history.depth(), CAPACITY);
    }

    #[test]
    fn clearing_forgets_both_directions() {
        let mut history = History::new();
        history.record(document("a"), EditKind::Structure);
        history.undo(document("b"));
        history.clear();
        assert!(!history.can_undo() && !history.can_redo());
    }

    #[test]
    fn undoing_to_the_bottom_and_back_up_round_trips() {
        // The property a snapshot history gets for free and a command history
        // has to earn: four undos and four redos land exactly where they left.
        let mut history = History::new();
        let states: Vec<Document> = ["a", "b", "c", "d", "e"].iter().map(|n| document(n)).collect();
        for state in &states[..4] {
            history.record(state.clone(), EditKind::Structure);
        }
        let mut current = states[4].clone();
        for expected in states[..4].iter().rev() {
            current = history.undo(current).expect("undo");
            assert_eq!(&current, expected);
        }
        for expected in &states[1..] {
            current = history.redo(current).expect("redo");
            assert_eq!(&current, expected);
        }
        assert_eq!(current, states[4]);
    }
}
