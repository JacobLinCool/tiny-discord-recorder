//! A fixed-capacity ring buffer with **drop-oldest** overflow semantics and a
//! saturating drop counter. This is the only queue type in the data plane, so
//! by construction nothing is unbounded and a slow consumer can never apply
//! backpressure to the producer (the Discord UDP receiver).

/// Fixed-capacity ring of at most `N` elements. When full, `push` evicts the
/// oldest element and counts a drop instead of blocking or growing.
pub struct BoundedRing<T, const N: usize> {
    slots: [Option<T>; N],
    head: usize, // index of oldest element
    len: usize,
    dropped: u64,
}

impl<T, const N: usize> Default for BoundedRing<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> BoundedRing<T, N> {
    pub fn new() -> Self {
        BoundedRing {
            slots: core::array::from_fn(|_| None),
            head: 0,
            len: 0,
            dropped: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_full(&self) -> bool {
        self.len == N
    }

    pub fn capacity(&self) -> usize {
        N
    }

    /// Total elements ever dropped due to overflow.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Push `item`. If full, the oldest element is evicted and returned so the
    /// caller can observe/reuse it; the drop counter is incremented.
    pub fn push(&mut self, item: T) -> Option<T> {
        if N == 0 {
            self.dropped = self.dropped.saturating_add(1);
            return Some(item);
        }
        let evicted = if self.len == N {
            self.dropped = self.dropped.saturating_add(1);
            let old = self.slots[self.head].take();
            self.head = (self.head + 1) % N;
            self.len -= 1;
            old
        } else {
            None
        };
        let tail = (self.head + self.len) % N;
        self.slots[tail] = Some(item);
        self.len += 1;
        evicted
    }

    /// Pop the oldest element.
    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let item = self.slots[self.head].take();
        self.head = (self.head + 1) % N;
        self.len -= 1;
        item
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_order() {
        let mut r: BoundedRing<u32, 4> = BoundedRing::new();
        for i in 0..4 {
            assert!(r.push(i).is_none());
        }
        assert!(r.is_full());
        for i in 0..4 {
            assert_eq!(r.pop(), Some(i));
        }
        assert!(r.is_empty());
    }

    #[test]
    fn drop_oldest_on_overflow() {
        let mut r: BoundedRing<u32, 2> = BoundedRing::new();
        assert_eq!(r.push(1), None);
        assert_eq!(r.push(2), None);
        // Full; pushing 3 evicts 1.
        assert_eq!(r.push(3), Some(1));
        assert_eq!(r.dropped(), 1);
        assert_eq!(r.pop(), Some(2));
        assert_eq!(r.pop(), Some(3));
        assert_eq!(r.pop(), None);
    }

    #[test]
    fn wraps_around_indices() {
        let mut r: BoundedRing<u32, 3> = BoundedRing::new();
        r.push(1);
        r.push(2);
        assert_eq!(r.pop(), Some(1));
        r.push(3);
        r.push(4); // head wrapped
        assert_eq!(r.pop(), Some(2));
        assert_eq!(r.pop(), Some(3));
        assert_eq!(r.pop(), Some(4));
    }

    #[test]
    fn never_exceeds_capacity() {
        let mut r: BoundedRing<u32, 2> = BoundedRing::new();
        for i in 0..1000 {
            r.push(i);
            assert!(r.len() <= 2);
        }
        assert_eq!(r.dropped(), 998);
    }
}
