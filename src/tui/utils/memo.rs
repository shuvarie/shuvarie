use std::cell::RefCell;

/// A single-slot memo: one cached value keyed by whatever the caller compares.
///
/// The interior mutability is deliberate and narrow: the cache is filled from
/// the `&self` view path, which cannot take `&mut self`, while the model it
/// derives from is still only mutated in `update`. Callers pass a key that
/// changes whenever the derived value would.
pub struct Memo<K, V> {
    slot: RefCell<Option<(K, V)>>,
}

impl<K: PartialEq, V: Clone> Memo<K, V> {
    pub const fn new() -> Self {
        Self {
            slot: RefCell::new(None),
        }
    }

    /// The value cached under `key`, or the result of `f` stored under it.
    pub fn get_or_insert_with(&self, key: K, f: impl FnOnce() -> V) -> V {
        if let Some((cached, value)) = self.slot.borrow().as_ref()
            && *cached == key
        {
            return value.clone();
        }
        let value = f();
        *self.slot.borrow_mut() = Some((key, value.clone()));
        value
    }
}

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self {
            slot: RefCell::new(None),
        }
    }
}

impl<K: Clone, V: Clone> Clone for Memo<K, V> {
    fn clone(&self) -> Self {
        Self {
            slot: RefCell::new(self.slot.borrow().clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn recomputes_only_when_the_key_changes() {
        let memo: Memo<u64, u64> = Memo::new();
        let computes = Cell::new(0);
        let compute = |key| {
            memo.get_or_insert_with(key, || {
                computes.set(computes.get() + 1);
                key * 2
            })
        };
        assert_eq!(compute(1), 2);
        assert_eq!(compute(1), 2);
        assert_eq!(computes.get(), 1, "a repeated key reuses the value");
        assert_eq!(compute(2), 4);
        assert_eq!(computes.get(), 2);
    }

    #[test]
    fn a_clone_keeps_its_own_slot() {
        let memo: Memo<u64, u64> = Memo::new();
        assert_eq!(memo.get_or_insert_with(1, || 10), 10);
        let copy = memo.clone();
        assert_eq!(copy.get_or_insert_with(1, || 99), 10, "cloned cache hits");
        assert_eq!(
            memo.get_or_insert_with(1, || 99),
            10,
            "original keeps its own"
        );
    }
}
