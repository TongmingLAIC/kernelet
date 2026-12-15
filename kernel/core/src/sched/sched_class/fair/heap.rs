// SPDX-License-Identifier: MPL-2.0

//! A max-heap with logarithmic removal by index for bounded migration scans.

use alloc::vec::Vec;

#[derive(Debug)]
pub(super) struct IndexedHeap<T> {
    entries: Vec<T>,
}

impl<T: Ord> IndexedHeap<T> {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn peek(&self) -> Option<&T> {
        self.entries.first()
    }

    pub(super) fn get(&self, index: usize) -> Option<&T> {
        self.entries.get(index)
    }

    pub(super) fn push(&mut self, entry: T) {
        self.entries.push(entry);
        self.sift_up(self.entries.len() - 1);
    }

    pub(super) fn remove(&mut self, index: usize) -> Option<T> {
        if index >= self.entries.len() {
            return None;
        }
        let entry = self.entries.swap_remove(index);
        if index < self.entries.len() {
            if index > 0 && self.entries[index] > self.entries[(index - 1) / 2] {
                self.sift_up(index);
            } else {
                self.sift_down(index);
            }
        }
        Some(entry)
    }

    fn sift_up(&mut self, mut index: usize) {
        while index > 0 {
            let parent = (index - 1) / 2;
            if self.entries[parent] >= self.entries[index] {
                break;
            }
            self.entries.swap(parent, index);
            index = parent;
        }
    }

    fn sift_down(&mut self, mut index: usize) {
        loop {
            let left = index.saturating_mul(2).saturating_add(1);
            if left >= self.entries.len() {
                break;
            }
            let right = left + 1;
            let child = if right < self.entries.len() && self.entries[right] > self.entries[left] {
                right
            } else {
                left
            };
            if self.entries[index] >= self.entries[child] {
                break;
            }
            self.entries.swap(index, child);
            index = child;
        }
    }
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn indexed_removal_keeps_remaining_values_in_priority_order() {
        for values in [
            [3, 1, 9, 2, 8, 7, 0, 4, 6, 5],
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
            [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
            [2, 1, 2, 0, 1, 2, 0, 2, 1, 0],
        ] {
            for index in 0..values.len() {
                let mut heap = IndexedHeap::new();
                for value in values {
                    heap.push(value);
                }
                let removed = *heap.get(index).unwrap();
                assert_eq!(heap.remove(index), Some(removed));
                let mut expected = values.to_vec();
                expected.remove(expected.iter().position(|value| *value == removed).unwrap());
                expected.sort_unstable_by(|left, right| right.cmp(left));
                for value in expected {
                    assert_eq!(heap.remove(0), Some(value));
                }
                assert!(heap.is_empty());
                assert_eq!(heap.remove(0), None);
            }
        }
    }
}
