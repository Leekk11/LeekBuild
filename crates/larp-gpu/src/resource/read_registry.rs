//! Live registries: readers inspect and pin under the same guard as before.
//! The control path retains the original Mutex, including its poisoning rules.

use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub(super) enum ReadRegistry<T> {
    Exclusive(Mutex<T>),
    Shared(RwLock<T>),
}

pub(super) enum ReadGuard<'a, T> {
    Exclusive(MutexGuard<'a, T>),
    Shared(RwLockReadGuard<'a, T>),
}

pub(super) enum WriteGuard<'a, T> {
    Exclusive(MutexGuard<'a, T>),
    Shared(RwLockWriteGuard<'a, T>),
}

impl<T> ReadRegistry<T> {
    pub(super) fn new(value: T, shared: bool) -> Self {
        if shared { Self::Shared(RwLock::new(value)) } else { Self::Exclusive(Mutex::new(value)) }
    }

    pub(super) fn read(&self) -> ReadGuard<'_, T> {
        match self {
            Self::Exclusive(lock) => ReadGuard::Exclusive(lock.lock().unwrap_or_else(|e| e.into_inner())),
            Self::Shared(lock) => ReadGuard::Shared(lock.read().unwrap_or_else(|e| e.into_inner())),
        }
    }

    pub(super) fn write(&self) -> WriteGuard<'_, T> {
        match self {
            Self::Exclusive(lock) => WriteGuard::Exclusive(lock.lock().unwrap_or_else(|e| e.into_inner())),
            Self::Shared(lock) => WriteGuard::Shared(lock.write().unwrap_or_else(|e| e.into_inner())),
        }
    }
}

impl<T> Deref for ReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match self { Self::Exclusive(g) => g, Self::Shared(g) => g }
    }
}

impl<T> Deref for WriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match self { Self::Exclusive(g) => g, Self::Shared(g) => g }
    }
}

impl<T> DerefMut for WriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        match self { Self::Exclusive(g) => g, Self::Shared(g) => g }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Barrier};

    #[test]
    fn v11_shared_guards_coexist_and_exclude_removal() {
        let table = ReadRegistry::new(7, true);
        let enter = Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                let (table, enter) = (&table, &enter);
                scope.spawn(move || {
                    let guard = table.read();
                    enter.wait();
                    assert_eq!(*guard, 7);
                    let ReadRegistry::Shared(lock) = table else { unreachable!() };
                    assert!(lock.try_write().is_err());
                });
            }
        });
        *table.write() = 8;
        assert_eq!(*table.read(), 8);
    }

    #[test]
    fn v11_registry_six_readers_race_replacement_and_pin_after_unlock() {
        for shared in [false, true] {
            let table = ReadRegistry::new(BTreeMap::from([(1, Arc::new([0u64; 8]))]), shared);
            let start = Barrier::new(7);
            std::thread::scope(|scope| {
                for _ in 0..6 {
                    let (table, start) = (&table, &start);
                    scope.spawn(move || {
                        start.wait();
                        for _ in 0..16_384 {
                            let pin = table.read().get(&1).unwrap().clone();
                            assert!(pin.iter().all(|&v| v == pin[0]));
                        }
                    });
                }
                start.wait();
                for generation in 1..2048 {
                    let old = table.write().insert(1, Arc::new([generation; 8])).unwrap();
                    assert!(old.iter().all(|&v| v == old[0]));
                }
            });
            let pin = table.read()[&1].clone();
            let weak = Arc::downgrade(&pin);
            table.write().remove(&1);
            assert!(weak.upgrade().is_some());
            drop(pin);
            assert!(weak.upgrade().is_none());
        }
    }
}
