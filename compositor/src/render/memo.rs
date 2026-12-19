//! A small cache from what an element draws to the id and commit it is drawn with.
//!
//! One surface can be drawn on two outputs in the same frame — a window straddling
//! them, at two scales — and each output's damage tracker only ever sees its own
//! variant. A single-slot memo flip-flopped between the variants and incremented
//! the commit on every frame of both outputs, defeating damage tracking (#32).
//! Keeping the last few keys, each with its own id and a commit no other key has
//! ever had, makes every variant stable on the tracker that sees it: a key that
//! comes back after another was drawn gets its old id and commit, which that
//! tracker has not seen since — so it repaints, as it must — while a key drawn
//! frame after frame keeps both and damages nothing.
//!
//! Keys must describe the drawing without its place on the output (callers drop
//! the location): moving an element is the tracker's geometry change, and the
//! same drawing at two places is the same key.

use smithay::backend::renderer::{element::Id, utils::CommitCounter};

/// Variants kept: two outputs, a snapshot of the window, and room to spare. Past
/// it the least recently drawn variant is forgotten and drawn afresh next time —
/// a repaint, never a wrong pixel.
const KEEP: usize = 8;

pub(super) struct Memo<K> {
    /// Least recently drawn first.
    entries: Vec<(K, Id, CommitCounter)>,
    /// The last commit handed out: every new key gets one no key has had, so a
    /// shared id (the controls' glass) never shows one commit for two drawings.
    next: CommitCounter,
}

impl<K> Default for Memo<K> {
    fn default() -> Self {
        Self { entries: Vec::new(), next: CommitCounter::default() }
    }
}

impl<K: PartialEq> Memo<K> {
    /// The id and commit for drawing `key`.
    pub fn id_commit(&mut self, key: K) -> (Id, CommitCounter) {
        if let Some(i) = self.entries.iter().position(|(k, _, _)| *k == key) {
            let entry = self.entries.remove(i);
            let out = (entry.1.clone(), entry.2);
            self.entries.push(entry);
            return out;
        }
        self.next.increment();
        let out = (Id::new(), self.next);
        self.entries.push((key, out.0.clone(), out.1));
        if self.entries.len() > KEEP {
            self.entries.remove(0);
        }
        out
    }

    /// The commit for drawing `key`, where the id is kept elsewhere.
    pub fn commit(&mut self, key: K) -> CommitCounter {
        self.id_commit(key).1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variants_alternating_between_outputs_stay_stable() {
        // A window straddling two outputs at two scales: A, B, A, B…
        let mut memo = Memo::default();
        let (a_id, a_commit) = memo.id_commit("a");
        let (b_id, b_commit) = memo.id_commit("b");
        assert_ne!(a_id, b_id);
        assert_ne!(a_commit, b_commit, "no commit stands for two drawings");
        for _ in 0..4 {
            assert_eq!(memo.id_commit("a"), (a_id.clone(), a_commit));
            assert_eq!(memo.id_commit("b"), (b_id.clone(), b_commit));
        }
        // A changed drawing is a new key: a new id and commit, so it repaints.
        let (c_id, c_commit) = memo.id_commit("c");
        assert_ne!(c_id, a_id);
        assert_ne!(c_commit, a_commit);
        // And the old drawing coming back keeps its own, unseen since: it repaints
        // on the tracker that last saw "c", and is stable from then on.
        assert_eq!(memo.id_commit("a"), (a_id, a_commit));
    }

    #[test]
    fn a_forgotten_variant_is_drawn_afresh_with_a_commit_never_used() {
        let mut memo = Memo::default();
        let first = memo.commit(0);
        let mut seen = vec![first];
        for k in 1..=KEEP {
            seen.push(memo.commit(k));
        }
        // 0 was pushed out by the KEEP variants after it.
        let again = memo.commit(0);
        assert!(!seen.contains(&again), "a recreated variant must not reuse a commit");
        assert_eq!(memo.commit(0), again, "and is stable once recreated");
    }
}
