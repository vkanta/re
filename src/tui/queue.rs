//! Prompts typed while a turn is running: a tiny bounded FIFO.
//!
//! Pure state, no I/O. `PromptQueue::CAP` prompts wait; a further `push` is refused with
//! `Full` so the caller can tell the user (and keep their draft) instead of dropping text.

use std::collections::VecDeque;

/// The queue already holds `CAP` prompts.
#[derive(Debug, PartialEq, Eq)]
pub struct Full;

#[derive(Debug, Default)]
pub struct PromptQueue {
    items: VecDeque<String>,
}

impl PromptQueue {
    /// Most prompts that may wait at once.
    pub const CAP: usize = 3;

    /// Append `text`; returns the new length, or `Full` (and leaves the queue unchanged).
    pub fn push(&mut self, text: String) -> Result<usize, Full> {
        if self.items.len() >= Self::CAP {
            return Err(Full);
        }
        self.items.push_back(text);
        Ok(self.items.len())
    }

    /// Oldest waiting prompt (the next to send).
    pub fn pop(&mut self) -> Option<String> {
        self.items.pop_front()
    }

    /// Newest waiting prompt (pulled back into the editor).
    pub fn pop_last(&mut self) -> Option<String> {
        self.items.pop_back()
    }

    /// Remove and return everything, oldest first.
    pub fn take_all(&mut self) -> Vec<String> {
        self.items.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(n: usize) -> PromptQueue {
        let mut q = PromptQueue::default();
        for i in 0..n {
            q.push(format!("p{i}")).unwrap();
        }
        q
    }

    #[test]
    fn accepts_exactly_cap_prompts_then_refuses_without_changing_anything() {
        let mut q = PromptQueue::default();
        assert_eq!(q.push("a".into()), Ok(1));
        assert_eq!(q.push("b".into()), Ok(2));
        assert_eq!(q.push("c".into()), Ok(3));
        assert_eq!(PromptQueue::CAP, 3);
        assert_eq!(q.push("d".into()), Err(Full));
        assert_eq!(q.len(), 3);
        assert_eq!(
            q.take_all(),
            ["a", "b", "c"],
            "the refused prompt was not stored"
        );
    }

    #[test]
    fn is_first_in_first_out() {
        let mut q = filled(3);
        assert_eq!(q.pop().as_deref(), Some("p0"));
        assert_eq!(q.pop().as_deref(), Some("p1"));
        assert_eq!(q.pop().as_deref(), Some("p2"));
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn popping_frees_a_slot() {
        let mut q = filled(3);
        q.pop();
        assert_eq!(q.push("new".into()), Ok(3));
        assert_eq!(q.take_all(), ["p1", "p2", "new"]);
    }

    #[test]
    fn pop_last_takes_the_newest() {
        let mut q = filled(2);
        assert_eq!(q.pop_last().as_deref(), Some("p1"));
        assert_eq!(q.pop_last().as_deref(), Some("p0"));
        assert_eq!(q.pop_last(), None);
    }

    #[test]
    fn take_all_empties_the_queue() {
        let mut q = filled(2);
        assert_eq!(q.take_all().len(), 2);
        assert!(q.is_empty());
        assert!(q.take_all().is_empty());
    }
}
