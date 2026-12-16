//! Poison-tolerant locking (plan section 6.8).

use std::sync::{Mutex, MutexGuard};

/// Locks `m`, recovering the guard if a panic poisoned it.
#[allow(clippy::disallowed_methods)] // the one sanctioned call site
pub(crate) fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::lock;
    use std::sync::{Arc, Mutex};

    #[test]
    fn lock_recovers_a_poisoned_mutex() {
        let m = Arc::new(Mutex::new(vec![1]));
        let m2 = Arc::clone(&m);
        let joined = std::thread::spawn(move || {
            let mut g = lock(&m2);
            g.push(2);
            panic!("poison the lock while holding it");
        })
        .join();
        assert!(joined.is_err());
        assert!(m.is_poisoned());

        let mut g = lock(&m);
        g.push(3);
        assert_eq!(*g, vec![1, 2, 3]);
    }
}
