//! Unit tests for [`super`] interrupted-state lock semantics (ADR 0148).

use super::*;

fn counter_owner() -> (StateOwner, std::sync::Arc<AtomicUsize>) {
    let told = std::sync::Arc::new(AtomicUsize::new(0));
    let telling = std::sync::Arc::clone(&told);
    (
        StateOwner::new(move || {
            telling.fetch_add(1, Ordering::SeqCst);
        }),
        told,
    )
}

#[test]
fn mutex_tells_owner_on_unwind_and_refuses_later_readers() {
    let (owner, told) = counter_owner();
    let mutex = Mutex::owned(1_u32, owner);

    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut value = mutex.lock();
        *value = 2;
        panic!("interrupted");
    }));
    assert!(first.is_err());
    assert_eq!(told.load(Ordering::SeqCst), 1);

    let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = mutex.lock();
    }));
    assert!(second.is_err());
    assert!(mutex.lock_if_live().is_none());
    assert!(mutex.into_inner_if_live().is_none());
}

#[test]
fn mutex_get_mut_and_into_inner_if_live_return_live_state_and_refuse_interrupted() {
    let mut live = Mutex::new(10_u32);
    *live.get_mut() = 20;
    assert_eq!(live.into_inner_if_live(), Some(20));

    let (owner, told) = counter_owner();
    let mut interrupted = Mutex::owned(1_u32, owner);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = interrupted.lock();
        panic!("interrupted");
    }));
    assert_eq!(told.load(Ordering::SeqCst), 1);

    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = interrupted.get_mut();
    }));
    assert!(failed.is_err());
    assert_eq!(told.load(Ordering::SeqCst), 2);
}

#[test]
fn async_mutex_held_across_await_marks_interrupted_on_panic_and_not_on_cancel() {
    let runtime = goodfetch_runtime::current_thread()
        .build()
        .expect("build runtime");
    runtime.block_on(async {
        let (owner, told) = counter_owner();
        let mutex = std::sync::Arc::new(AsyncMutex::owned(1_u32, owner));

        // Normal cancellation while holding the guard leaves state intact.
        let cancelled = {
            let holding = std::sync::Arc::clone(&mutex);
            let mut fut = Box::pin(async move {
                let mut guard = holding.lock().await;
                *guard = 2;
                std::future::pending::<()>().await;
            });
            let waker = futures_util::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            let _ = fut.as_mut().poll(&mut cx);
            drop(fut);
            *mutex.lock().await
        };
        assert_eq!(cancelled, 2);
        assert_eq!(told.load(Ordering::SeqCst), 0);

        // A panic while holding the guard across an `.await` marks it
        // interrupted, tells the owner, and refuses later readers.
        let panicked = {
            let mutex = std::sync::Arc::clone(&mutex);
            let future = async move {
                let mut guard = mutex.lock().await;
                *guard = 3;
                tokio::task::yield_now().await;
                panic!("interrupted across await");
            };
            futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(future)).await
        };
        assert!(panicked.is_err());
        assert_eq!(told.load(Ordering::SeqCst), 1);

        let after = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            let _ = mutex.lock().await;
        }))
        .await;
        assert!(after.is_err());
    });
}

#[test]
fn async_rwlock_marks_interrupted_on_writer_panic_and_refuses_readers_and_writers() {
    let runtime = goodfetch_runtime::current_thread()
        .build()
        .expect("build runtime");
    runtime.block_on(async {
        let (owner, told) = counter_owner();
        let lock = std::sync::Arc::new(AsyncRwLock::owned(1_u32, owner));
        assert_eq!(*lock.read().await, 1);

        // Normal cancellation while holding the write guard leaves state intact.
        let cancelled = {
            let holding = std::sync::Arc::clone(&lock);
            let mut fut = Box::pin(async move {
                let mut guard = holding.write().await;
                *guard = 2;
                std::future::pending::<()>().await;
            });
            let waker = futures_util::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            let _ = fut.as_mut().poll(&mut cx);
            drop(fut);
            *lock.read().await
        };
        assert_eq!(cancelled, 2);
        assert_eq!(told.load(Ordering::SeqCst), 0);

        let panicked = {
            let lock = std::sync::Arc::clone(&lock);
            let future = async move {
                let mut guard = lock.write().await;
                *guard = 3;
                tokio::task::yield_now().await;
                panic!("interrupted writer");
            };
            futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(future)).await
        };
        assert!(panicked.is_err());
        assert_eq!(told.load(Ordering::SeqCst), 1);

        let reader = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            let _ = lock.read().await;
        }))
        .await;
        assert!(reader.is_err());

        let writer = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            let _ = lock.write().await;
        }))
        .await;
        assert!(writer.is_err());
    });
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "spawning a waiter OS thread directly exercises Condvar::wait_timeout poison notification"
)]
fn condvar_wait_timeout_tells_owner_once_when_poisoned_during_wait() {
    let (owner, told) = counter_owner();
    let pair = std::sync::Arc::new((Mutex::owned(false, owner), Condvar::new()));
    let worker_pair = std::sync::Arc::clone(&pair);
    let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
    let worker_ready = std::sync::Arc::clone(&ready);

    let waiter = std::thread::spawn(move || {
        let guard = worker_pair.0.lock();
        worker_ready.wait();
        let _ = worker_pair.1.wait_timeout(guard, Duration::from_secs(5));
    });

    ready.wait();
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut flag = pair.0.lock();
        *flag = true;
        pair.1.notify_all();
        panic!("interrupted while notifying");
    }));
    assert!(poisoned.is_err());
    assert!(waiter.join().is_err());
    // Once when the panicking holder dropped its guard, and once when
    // `wait_timeout` saw the poisoned lock (not twice from `wait_timeout`).
    assert_eq!(told.load(Ordering::SeqCst), 2);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "spawning a reader OS thread directly exercises RwLock::read_if_live blocking under writer contention"
)]
fn rwlock_read_if_live_blocks_on_writer_and_returns_none_when_interrupted() {
    let lock = std::sync::Arc::new(RwLock::new(1_u32));
    let writer = lock.write();
    let reader_lock = std::sync::Arc::clone(&lock);
    let reader = std::thread::spawn(move || reader_lock.read_if_live().map(|guard| *guard));
    std::thread::yield_now();
    drop(writer);
    assert_eq!(reader.join().unwrap(), Some(1));
    assert!(!lock.is_interrupted());

    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut value = lock.write();
        *value = 2;
        panic!("interrupted writer");
    }));
    assert!(lock.is_interrupted());
    assert!(lock.read_if_live().is_none());
}

#[test]
fn lock_on_drop_does_not_abort_when_unwinding_past_an_interrupted_lock() {
    struct Guard {
        lock: std::sync::Arc<Mutex<u32>>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(mut value) = self.lock.lock_on_drop() {
                *value = 0;
            }
        }
    }

    let (owner, told) = counter_owner();
    let lock = std::sync::Arc::new(Mutex::owned(1_u32, owner));
    let guard_lock = std::sync::Arc::clone(&lock);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _cleanup = Guard { lock: guard_lock };
        let mut value = lock.lock();
        *value = 2;
        panic!("interrupted while guard is in scope");
    }));
    assert!(caught.is_err());
    // Owner told when `MutexGuard` unwound (and when `Guard::drop` saw the
    // interrupted lock via `lock_on_drop`), without aborting the process.
    assert!(told.load(Ordering::SeqCst) >= 1);
}

#[test]
fn owner_slot_and_state_owner_from_arc_forward_interruption() {
    let slot = OwnerSlot::new();
    let forwarded = slot.state_owner();
    // Unbound slot is a no-op.
    forwarded.interrupted();

    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let counting = std::sync::Arc::clone(&hits);
    let callback: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
        counting.fetch_add(1, Ordering::SeqCst);
    });
    slot.bind(StateOwner::from_arc(callback));
    forwarded.interrupted();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[test]
fn static_atomics_work_in_statics() {
    static COUNTER: StaticAtomicU64 = StaticAtomicU64::new(10);
    static FLAG: StaticAtomicBool = StaticAtomicBool::new(false);
    assert_eq!(COUNTER.fetch_add(1, Ordering::Relaxed), 10);
    assert_eq!(COUNTER.load(Ordering::Relaxed), 11);
    assert!(!FLAG.swap(true, Ordering::Relaxed));
    assert!(FLAG.load(Ordering::Relaxed));
}

#[test]
fn static_mutex_refuses_readers_after_interruption() {
    static LOCK: StaticMutex<u32> = StaticMutex::new(1);
    assert_eq!(*LOCK.lock(), 1);

    let local = StaticMutex::new(1_u32);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut value = local.lock();
        *value = 2;
        panic!("interrupted static mutex");
    }));
    assert!(caught.is_err());
    assert!(local.lock_if_live().is_none());
}
