use std::collections::HashMap;
use std::sync::Arc;

pub struct HandleTable<T> {
    live: parking_lot::Mutex<(i64, HashMap<i64, Arc<T>>)>,
}

impl<T> Default for HandleTable<T> {
    fn default() -> Self {
        Self {
            live: parking_lot::Mutex::new((0, HashMap::new())),
        }
    }
}

impl<T> HandleTable<T> {
    pub const NONE: i64 = 0;

    pub fn open(&self, value: Arc<T>) -> i64 {
        let mut live = self.live.lock();
        live.0 += 1;
        let handle = live.0;
        live.1.insert(handle, value);
        handle
    }

    pub fn get(&self, handle: i64) -> Option<Arc<T>> {
        self.live.lock().1.get(&handle).cloned()
    }

    pub fn close(&self, handle: i64) {
        self.live.lock().1.remove(&handle);
    }

    pub fn open_count(&self) -> usize {
        self.live.lock().1.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_callback_that_arrives_after_the_player_closed_finds_nothing() {
        let table: HandleTable<parking_lot::Mutex<Vec<u32>>> = HandleTable::default();
        let first = table.open(Arc::new(parking_lot::Mutex::new(vec![1])));
        assert_ne!(first, HandleTable::<()>::NONE);
        table.get(first).expect("open").lock().push(2);
        table.close(first);
        assert!(
            table.get(first).is_none(),
            "a late callback gets nothing, not the freed state"
        );
        table.close(first);
        let second = table.open(Arc::new(parking_lot::Mutex::new(vec![9])));
        assert_ne!(second, first, "a handle is never handed out twice");
        assert!(
            table.get(first).is_none(),
            "the old player's late callback never reaches the new player"
        );
        assert_eq!(*table.get(second).expect("open").lock(), vec![9]);
        assert!(table.get(HandleTable::<()>::NONE).is_none());
        assert_eq!(table.open_count(), 1);
    }

    #[test]
    fn callbacks_from_another_thread_race_a_close_without_touching_freed_state() {
        let table: Arc<HandleTable<parking_lot::Mutex<u64>>> = Arc::new(HandleTable::default());
        for _ in 0..200 {
            let handle = table.open(Arc::new(parking_lot::Mutex::new(0)));
            let late = {
                let table = Arc::clone(&table);
                std::thread::spawn(move || {
                    let mut reached = 0u32;
                    for _ in 0..50 {
                        if let Some(state) = table.get(handle) {
                            *state.lock() += 1;
                            reached += 1;
                        }
                    }
                    reached
                })
            };
            table.close(handle);
            late.join().expect("the callback thread never crashes");
            assert!(table.get(handle).is_none());
        }
        assert_eq!(table.open_count(), 0);
    }
}
