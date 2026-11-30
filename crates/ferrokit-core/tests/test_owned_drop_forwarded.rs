// SPDX-License-Identifier: MIT OR Apache-2.0
//! An `OwnedObject` dropped on a thread other than its registration thread forwards the
//! destruction to the registration thread (like `deleteLater`).

use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::time::Duration;

use ferrokit_core::event::{Event, EventKind};
use ferrokit_core::event_loop::{EventLoop, post_event_to_thread};
use ferrokit_core::object::{
    ObjectData, ObjectDataMut, ObjectId, OwnedObject, QObject, ThreadId, move_to_thread_by_id,
    query_object_thread, register_owned_qobject, with_object,
};

/// An `ObjectData` that lets `move_to_thread_by_id` move its object.
fn movable_data(id: ObjectId) -> ObjectData {
    // SAFETY: `Probe` holds an `ObjectData` and an `Arc<Mutex<_>>`: both `Send`, with no `Rc`,
    // no `Cell` shared with a handle left behind, and no thread-local state.
    unsafe { ObjectData::new(id).with_thread_moves_allowed() }
}

const WAIT: Duration = Duration::from_secs(10);

struct Probe {
    data: ObjectData,
    dropped_on: Arc<Mutex<Option<std::thread::ThreadId>>>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        *self.dropped_on.lock() = Some(std::thread::current().id());
    }
}

impl QObject for Probe {
    fn object_data(&self) -> &ObjectData {
        &self.data
    }
    fn object_data_mut(&mut self) -> ObjectDataMut<'_> {
        ObjectDataMut::new(&mut self.data)
    }
}

fn probe(dropped_on: &Arc<Mutex<Option<std::thread::ThreadId>>>) -> Probe {
    Probe {
        data: movable_data(ObjectId::next()),
        dropped_on: Arc::clone(dropped_on),
    }
}

/// The object survives the owner's drop until the registration thread runs its queue, and is then
/// destroyed on that thread.
#[test]
fn the_destruction_runs_on_the_registration_thread_when_its_loop_turns() {
    let here = ThreadId::current();
    let _el = EventLoop::new();
    let dropped_on = Arc::new(Mutex::new(None));
    // SAFETY: the owner is a local used only for its id and then dropped by the test; `Probe` has
    // no callbacks of its own. After `move_to_thread_by_id` this thread is not the registration
    // thread, so `OwnedObject::drop` posts the destruction to the registration thread instead of
    // touching the object (see `destroy_owned`), which is the behavior under test.
    let owner = unsafe { register_owned_qobject(probe(&dropped_on)) };
    let id = OwnedObject::object_id(&owner);

    let (tid_tx, tid_rx) = channel();
    let (moved_tx, moved_rx) = channel::<()>();
    let (dropped_tx, dropped_rx) = channel::<()>();
    let (seen_tx, seen_rx) = channel::<(bool, bool, std::thread::ThreadId)>();
    let worker = std::thread::spawn(move || {
        let el = EventLoop::new();
        tid_tx.send(ThreadId::current()).unwrap();
        moved_rx.recv_timeout(WAIT).unwrap();
        // Before the owner's drop is delivered the object is alive.
        let alive_before = with_object(id, |_| ()).is_some();
        dropped_rx.recv_timeout(WAIT).unwrap();
        for _ in 0..20 {
            el.process_events(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        seen_tx
            .send((
                alive_before,
                with_object(id, |_| ()).is_none(),
                std::thread::current().id(),
            ))
            .unwrap();
    });
    let there = tid_rx.recv_timeout(WAIT).unwrap();
    assert_eq!(move_to_thread_by_id(id, there, here), Ok(()));
    moved_tx.send(()).unwrap();

    drop(owner);
    assert!(
        dropped_on.lock().is_none(),
        "the owner's thread must not destroy an object that lives on another thread"
    );
    dropped_tx.send(()).unwrap();
    let (alive_before, gone, worker_thread) = seen_rx.recv_timeout(WAIT).unwrap();
    worker.join().unwrap();
    assert!(
        alive_before,
        "the object is alive until the forwarded call runs"
    );
    assert!(
        gone,
        "the object is unregistered once the forwarded call ran"
    );
    assert_eq!(*dropped_on.lock(), Some(worker_thread));
}

/// The registration thread never turns its loop: the forwarded call is discarded with the thread's
/// event queue, and the object is destroyed then instead of leaking.
#[test]
fn the_object_is_destroyed_when_the_registration_thread_ends_without_running_its_queue() {
    let here = ThreadId::current();
    let _el = EventLoop::new();
    let dropped_on = Arc::new(Mutex::new(None));
    let ran = Arc::new(AtomicBool::new(false));
    // SAFETY: the owner is a local used only for its id and then dropped by the test; `Probe` has
    // no callbacks of its own. This thread is not the registration thread after the move, so
    // `OwnedObject::drop` forwards or discards the destruction instead of touching the object (see
    // `destroy_owned`), which is the behavior under test.
    let owner = unsafe { register_owned_qobject(probe(&dropped_on)) };
    let id = OwnedObject::object_id(&owner);

    let (tid_tx, tid_rx) = channel();
    let (dropped_tx, dropped_rx) = channel::<()>();
    let ran2 = Arc::clone(&ran);
    let worker = std::thread::spawn(move || {
        let _el = EventLoop::new();
        tid_tx.send(ThreadId::current()).unwrap();
        dropped_rx.recv_timeout(WAIT).unwrap();
        ran2.store(true, Ordering::SeqCst);
    });
    let there = tid_rx.recv_timeout(WAIT).unwrap();
    assert_eq!(move_to_thread_by_id(id, there, here), Ok(()));
    drop(owner);
    assert!(dropped_on.lock().is_none());
    dropped_tx.send(()).unwrap();
    worker.join().unwrap();
    assert!(ran.load(Ordering::SeqCst));
    assert!(
        dropped_on.lock().is_some(),
        "the object was leaked when its thread ended"
    );
}

/// The registration thread ended before the owner dropped (it never used a loop). Nothing can run
/// a call forwarded to it, so the owner's drop destroys the object itself.
#[test]
fn an_owner_dropped_after_the_registration_thread_ended_destroys_the_object_itself() {
    let here = ThreadId::current();
    let dropped_on = Arc::new(Mutex::new(None));
    // SAFETY: the owner is a local used only for its id and then dropped by the test; `Probe` has
    // no callbacks of its own. The registration thread has ended after the move, so
    // `OwnedObject::drop` destroys the object on this thread, the only one left (see
    // `destroy_owned`), which is the behavior under test.
    let owner = unsafe { register_owned_qobject(probe(&dropped_on)) };
    let id = OwnedObject::object_id(&owner);

    let there = std::thread::spawn(ThreadId::current).join().unwrap();
    assert_eq!(move_to_thread_by_id(id, there, here), Ok(()));
    assert_eq!(query_object_thread(id), Some(there));

    drop(owner);
    assert_eq!(
        *dropped_on.lock(),
        Some(std::thread::current().id()),
        "T::drop ran on the owner's thread, the only one left"
    );
    assert!(with_object(id, |_| ()).is_none());
    assert_eq!(query_object_thread(id), None, "the object is unregistered");
}

/// As above, for a thread whose event loop ran and was dropped before the thread ended: the
/// forwarded call must not wait in a buffer that no loop will ever drain.
#[test]
fn an_owner_dropped_after_the_registration_threads_loop_and_thread_ended_destroys_the_object() {
    let here = ThreadId::current();
    let dropped_on = Arc::new(Mutex::new(None));
    // SAFETY: the owner is a local used only for its id and then dropped by the test; `Probe` has
    // no callbacks of its own. This thread is not the registration thread after the move, so
    // `OwnedObject::drop` forwards or discards the destruction instead of touching the object (see
    // `destroy_owned`), which is the behavior under test.
    let owner = unsafe { register_owned_qobject(probe(&dropped_on)) };
    let id = OwnedObject::object_id(&owner);

    let there = std::thread::spawn(|| {
        let _el = EventLoop::new();
        ThreadId::current()
    })
    .join()
    .unwrap();
    assert_eq!(move_to_thread_by_id(id, there, here), Ok(()));

    drop(owner);
    assert_eq!(*dropped_on.lock(), Some(std::thread::current().id()));
    assert_eq!(query_object_thread(id), None, "the object is unregistered");
}

/// A registration thread that is alive but never creates a loop keeps the object registered:
/// the forwarded call waits in the buffer held for it. When the thread ends, the buffer is
/// dropped there, and the object is destroyed on that thread.
#[test]
fn a_registration_thread_without_a_loop_keeps_the_object_until_it_ends() {
    let here = ThreadId::current();
    let dropped_on = Arc::new(Mutex::new(None));
    // SAFETY: the owner is a local used only for its id and then dropped by the test; `Probe` has
    // no callbacks of its own. This thread is not the registration thread after the move, so
    // `OwnedObject::drop` forwards or discards the destruction instead of touching the object (see
    // `destroy_owned`), which is the behavior under test.
    let owner = unsafe { register_owned_qobject(probe(&dropped_on)) };
    let id = OwnedObject::object_id(&owner);

    let (tid_tx, tid_rx) = channel();
    let (dropped_tx, dropped_rx) = channel::<()>();
    let (alive_tx, alive_rx) = channel::<bool>();
    let worker = std::thread::spawn(move || {
        tid_tx.send(ThreadId::current()).unwrap();
        dropped_rx.recv_timeout(WAIT).unwrap();
        // No loop was created here, so the forwarded call has not run.
        alive_tx.send(with_object(id, |_| ()).is_some()).unwrap();
        std::thread::current().id()
    });
    let there = tid_rx.recv_timeout(WAIT).unwrap();
    assert_eq!(move_to_thread_by_id(id, there, here), Ok(()));
    drop(owner);
    assert!(dropped_on.lock().is_none());
    dropped_tx.send(()).unwrap();
    assert!(
        alive_rx.recv_timeout(WAIT).unwrap(),
        "no loop ran the call: the object stays"
    );
    let worker_thread = worker.join().unwrap();
    assert_eq!(
        *dropped_on.lock(),
        Some(worker_thread),
        "destroyed on its own thread as it ended"
    );
    assert_eq!(query_object_thread(id), None);
}

/// Sets a flag when it is dropped.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn event_holding(flag: DropFlag) -> Event {
    Event::new(EventKind::MetaCall(Box::new(move |_| {
        let _keep = &flag;
    })))
}

/// An object with an event queued for it is moved to a thread that has ended. The event goes with
/// that thread: it is dropped by the move (not held for a loop that cannot start), and the
/// object, whose owner is then dropped, is destroyed on the owner's thread.
#[test]
fn events_moved_with_an_object_to_an_ended_thread_are_dropped_not_held() {
    let here = ThreadId::current();
    let _el = EventLoop::new();
    let dropped_on = Arc::new(Mutex::new(None));
    // SAFETY: the owner is a local used only for its id and then dropped by the test; `Probe` has
    // no callbacks of its own. This thread is not the registration thread after the move, so
    // `OwnedObject::drop` forwards or discards the destruction instead of touching the object (see
    // `destroy_owned`), which is the behavior under test.
    let owner = unsafe { register_owned_qobject(probe(&dropped_on)) };
    let id = OwnedObject::object_id(&owner);

    let payload_dropped = Arc::new(AtomicBool::new(false));
    post_event_to_thread(
        here,
        id,
        event_holding(DropFlag(Arc::clone(&payload_dropped))),
    );
    assert!(
        !payload_dropped.load(Ordering::SeqCst),
        "the event is queued here"
    );

    let there = std::thread::spawn(ThreadId::current).join().unwrap();
    assert_eq!(move_to_thread_by_id(id, there, here), Ok(()));
    assert!(
        payload_dropped.load(Ordering::SeqCst),
        "the queued event was held for a thread that has ended"
    );

    drop(owner);
    assert_eq!(*dropped_on.lock(), Some(std::thread::current().id()));
    assert_eq!(query_object_thread(id), None);
}
