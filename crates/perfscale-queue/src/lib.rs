use std::collections::VecDeque;

#[derive(Debug)]
pub struct Queue<T> {
    items: VecDeque<T>,
    capacity: Option<usize>,
    dropped: u64,
}

impl<T> Queue<T> {
    pub fn unbounded() -> Self {
        Self {
            items: VecDeque::new(),
            capacity: None,
            dropped: 0,
        }
    }

    pub fn bounded(capacity: usize) -> Self {
        assert!(capacity > 0, "queue capacity must be positive");
        Self {
            items: VecDeque::new(),
            capacity: Some(capacity),
            dropped: 0,
        }
    }

    pub fn push(&mut self, value: T) -> Option<T> {
        let dropped = if self.is_full() {
            self.items.pop_front()
        } else {
            None
        };
        if dropped.is_some() {
            self.dropped += 1;
        }
        self.items.push_back(value);
        dropped
    }

    pub fn pop(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.capacity == Some(self.items.len())
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }
}

impl<T> From<Vec<T>> for Queue<T> {
    fn from(items: Vec<T>) -> Self {
        Self {
            items: items.into(),
            capacity: None,
            dropped: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbounded_queue_preserves_fifo_order() {
        let mut queue = Queue::from(vec![1, 2]);
        queue.push(3);
        assert_eq!(queue.pop(), Some(1));
        assert_eq!(queue.pop(), Some(2));
        assert_eq!(queue.pop(), Some(3));
        assert_eq!(queue.pop(), None);
        assert_eq!(queue.dropped(), 0);
    }

    #[test]
    fn bounded_queue_drops_oldest_and_counts_drops() {
        let mut queue = Queue::bounded(2);
        assert_eq!(queue.push(1), None);
        assert_eq!(queue.push(2), None);
        assert_eq!(queue.push(3), Some(1));
        assert_eq!(queue.push(4), Some(2));
        assert_eq!(queue.iter().copied().collect::<Vec<_>>(), [3, 4]);
        assert_eq!(queue.dropped(), 2);
    }
}
