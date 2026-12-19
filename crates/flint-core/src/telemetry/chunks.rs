//! A list whose copy is cheap, so that a pass can read a kind's objects while its watch goes on
//! changing them.
//!
//! The items are behind `Arc`s, in shared chunks of [`CHUNK`]. A copy takes one reference per
//! chunk. A change then copies the one or two chunks it touches, references only, and only the
//! first time after each copy of the list: never the whole list, and never an item.

use std::iter::Flatten;
use std::slice;
use std::sync::Arc;

/// Items per chunk. A copy of the list costs a reference per chunk and the first change of a
/// chunk after it a reference per item, so this keeps both small at 50,000 items.
const CHUNK: usize = 128;

type Chunk<T> = Arc<Vec<Arc<T>>>;

/// Every chunk but the last is full, and none is empty.
#[derive(Debug)]
pub(super) struct Chunks<T> {
    chunks: Vec<Chunk<T>>,
    len: usize,
}

impl<T> Default for Chunks<T> {
    fn default() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }
}

impl<T> Clone for Chunks<T> {
    /// A copy that later changes of either list do not reach.
    fn clone(&self) -> Self {
        Self {
            chunks: self.chunks.clone(),
            len: self.len,
        }
    }
}

impl<T> Chunks<T> {
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// The item at `at`, which must be in the list.
    pub(super) fn get(&self, at: usize) -> &T {
        &self.chunks[at / CHUNK][at % CHUNK]
    }

    pub(super) fn iter(&self) -> Iter<'_, T> {
        Iter(self.chunks.iter().map(as_slice as fn(_) -> _).flatten())
    }

    pub(super) fn push(&mut self, item: T) {
        let item = Arc::new(item);
        match self.chunks.last_mut().filter(|last| last.len() < CHUNK) {
            Some(last) => Arc::make_mut(last).push(item),
            None => self.chunks.push(Arc::new(vec![item])),
        }
        self.len += 1;
    }

    /// Puts `item` in place of the one at `at`, which must be in the list, and returns that.
    pub(super) fn replace(&mut self, at: usize, item: T) -> Arc<T> {
        self.put(at, Arc::new(item))
    }

    /// Takes out the item at `at`, which must be in the list. The last one takes its place.
    pub(super) fn swap_remove(&mut self, at: usize) -> Arc<T> {
        assert!(at < self.len, "{at} is past the end of {}", self.len);
        let chunk = self.chunks.last_mut().expect("the list is not empty");
        let last = Arc::make_mut(chunk).pop().expect("no chunk is empty");
        if chunk.is_empty() {
            self.chunks.pop();
        }
        self.len -= 1;
        if at == self.len {
            last
        } else {
            self.put(at, last)
        }
    }

    fn put(&mut self, at: usize, item: Arc<T>) -> Arc<T> {
        let chunk = Arc::make_mut(&mut self.chunks[at / CHUNK]);
        std::mem::replace(&mut chunk[at % CHUNK], item)
    }
}

fn as_slice<T>(chunk: &Chunk<T>) -> &[Arc<T>] {
    chunk
}

type Slices<'a, T> = std::iter::Map<slice::Iter<'a, Chunk<T>>, fn(&'a Chunk<T>) -> &'a [Arc<T>]>;

/// The items of a [`Chunks`], in order.
pub(super) struct Iter<'a, T>(Flatten<Slices<'a, T>>);

impl<'a, T> Iterator for Iter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<&'a T> {
        self.0.next().map(AsRef::as_ref)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(list: &Chunks<usize>) -> Vec<usize> {
        list.iter().copied().collect()
    }

    #[test]
    fn it_holds_what_a_plain_list_would_and_a_copy_keeps_its_moment() {
        let mut list = Chunks::default();
        let mut plain = Vec::new();
        for i in 0..CHUNK * 3 + 1 {
            list.push(i);
            plain.push(i);
        }
        let copy = list.clone();
        let copied = plain.clone();
        for step in 0..CHUNK * 2 {
            let at = step * 37 % plain.len();
            match step % 3 {
                0 => assert_eq!(*list.swap_remove(at), plain.swap_remove(at)),
                1 => assert_eq!(
                    *list.replace(at, 10_000 + step),
                    std::mem::replace(&mut plain[at], 10_000 + step)
                ),
                _ => {
                    list.push(20_000 + step);
                    plain.push(20_000 + step);
                }
            }
            assert_eq!(list.len(), plain.len());
            assert_eq!(
                *list.get(at.min(plain.len() - 1)),
                plain[at.min(plain.len() - 1)]
            );
        }
        assert_eq!(items(&list), plain);
        assert_eq!(items(&copy), copied);
        while !plain.is_empty() {
            assert_eq!(*list.swap_remove(0), plain.swap_remove(0));
        }
        assert_eq!((list.len(), items(&list).len()), (0, 0));
        assert!(list.chunks.is_empty());
        assert_eq!(items(&copy), copied);
    }

    #[test]
    fn a_change_copies_only_the_chunk_it_touches_once_and_no_item() {
        let mut list = Chunks::default();
        for i in 0..CHUNK * 4 {
            list.push(i);
        }
        let copy = list.clone();
        list.replace(CHUNK, 9_999);
        let shared = |list: &Chunks<usize>| -> Vec<bool> {
            list.chunks
                .iter()
                .zip(&copy.chunks)
                .map(|(a, b)| Arc::ptr_eq(a, b))
                .collect()
        };
        assert_eq!(shared(&list), [true, false, true, true]);
        assert!(
            Arc::ptr_eq(&list.chunks[1][1], &copy.chunks[1][1]),
            "a copied chunk shares its items"
        );
        let own = Arc::as_ptr(&list.chunks[1]);
        list.replace(CHUNK + 1, 9_998);
        assert_eq!(Arc::as_ptr(&list.chunks[1]), own, "copied once");
        assert_eq!(shared(&list), [true, false, true, true]);
    }
}
