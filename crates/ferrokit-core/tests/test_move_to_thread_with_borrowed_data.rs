// SPDX-License-Identifier: MIT OR Apache-2.0
//! Regression tests for [`move_to_thread_by_id`].
//!
//! Taking `&mut ObjectData` of the moved object across `ThreadChange` delivery and recursive
//! `owned_children` updates overlapped the registry's callback borrow under Stacked Borrows and
//! Tree Borrows. [`move_to_thread_by_id`] takes [`ObjectId`] instead and separates validation,
//! `ThreadChange` delivery, and per-node `thread_id` updates into distinct short-lived borrows.

use std::cell::Cell;
use std::ptr::NonNull;
use std::rc::Rc;

use ferrokit_core::event::{Event, EventKind};
use ferrokit_core::object::{
    MoveByIdError, ObjectData, ObjectId, QObject, ThreadId, dispatch_to_object,
    move_to_thread_by_id, register_owned_qobject, register_qobject_ptr, unregister_qobject,
    with_object,
};

/// An `ObjectData` that lets `move_to_thread_by_id` move its object.
fn movable_data(id: ObjectId) -> ObjectData {
    // SAFETY: `Probe` holds an `ObjectData` and a `u32`: both `Send`, with no `Rc`, no `Cell`
    // shared with a handle left behind, and no thread-local state.
    unsafe { ObjectData::new(id).with_thread_moves_allowed() }
}

struct Probe {
    data: ObjectData,
    thread_changes: u32,
}

impl Probe {
    fn new() -> Self {
        Self {
            data: movable_data(ObjectId::next()),
            thread_changes: 0,
        }
    }
}

impl QObject for Probe {
    fn object_data(&self) -> &ObjectData {
        &self.data
    }
    fn object_data_mut(&mut self) -> ferrokit_core::object::ObjectDataMut<'_> {
        ferrokit_core::object::ObjectDataMut::new(&mut self.data)
    }
    fn as_qobject_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn event(&mut self, event: &mut Event) -> bool {
        if matches!(event.kind, EventKind::ThreadChange) {
            self.thread_changes += 1;
        }
        false
    }
}

fn another_thread() -> ThreadId {
    ThreadId(
        std::thread::spawn(|| std::thread::current().id())
            .join()
            .unwrap(),
    )
}

#[test]
fn an_owned_object_moved_to_another_thread() {
    let (tid_tx, tid_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<ObjectId>();
    let (result_tx, result_rx) = std::sync::mpsc::channel::<(Option<u32>, Option<ThreadId>)>();
    // The owner refuses access from this thread once the object is moved, so the data is read
    // on the thread the object now lives on.
    let worker = std::thread::spawn(move || {
        tid_tx.send(ThreadId::current()).unwrap();
        let id = go_rx.recv().unwrap();
        let thread_changes = with_object(id, |o| {
            o.as_qobject_any()
                .and_then(|a| a.downcast_ref::<Probe>())
                .map(|p| p.thread_changes)
        })
        .flatten();
        let thread = with_object(id, |o| o.object_data().thread_id());
        result_tx.send((thread_changes, thread)).unwrap();
    });
    let target = tid_rx.recv().unwrap();
    // SAFETY: the owner is a local on this thread; it is used only through `with`, which refuses
    // during a callback (and refuses once the object lives on another thread, as asserted
    // below). The only callback is the `ThreadChange` that `move_to_thread_by_id` delivers, during
    // which the test touches nothing. The object is moved by the opt-in in `movable_data`.
    let probe = unsafe { register_owned_qobject(Probe::new()) };
    let id = probe.with(|p| p.data.id()).unwrap();

    assert_eq!(
        move_to_thread_by_id(id, target, ThreadId::current()),
        Ok(())
    );
    assert!(
        probe.with(|p| p.data.id()).is_none(),
        "owner refuses access off-thread"
    );

    go_tx.send(id).unwrap();
    let (thread_changes, thread) = result_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("worker must report");
    worker.join().unwrap();
    assert_eq!(thread_changes, Some(1), "ThreadChange reached the object");
    assert_eq!(thread, Some(target));
    // SAFETY: `probe` (the owner) is alive until the end of the test, so the memory stays valid;
    // the worker was joined, so no callback of the object runs. The object's registration moved
    // to the worker thread, which has exited, so no timers or callbacks remain for it.
    unsafe { unregister_qobject(id) };
}

#[test]
fn a_variable_registered_by_a_raw_pointer_moved_to_another_thread() {
    let target = another_thread();
    let mut probe = Probe::new();
    let id = probe.data.id();
    // SAFETY: `probe` is a local, not moved or dropped before the unregistration below; the
    // pointer comes from `&raw mut`. The only callback is the `ThreadChange` that
    // `move_to_thread_by_id` delivers on this thread, during which the test holds no reference to
    // `probe` (the reads of `probe.thread_changes` and `probe.data` come after it, between callbacks).
    unsafe { register_qobject_ptr(NonNull::new_unchecked(&raw mut probe)) };

    assert_eq!(
        move_to_thread_by_id(id, target, ThreadId::current()),
        Ok(())
    );

    assert_eq!(probe.thread_changes, 1, "ThreadChange reached the object");
    assert_eq!(probe.data.thread_id(), target);
    // SAFETY: `probe` is a local that outlives this call and is unmoved; the `ThreadChange` callback
    // finished inside `move_to_thread_by_id`, and the target thread has already exited
    // (`another_thread` joins it), so no callback of `probe` can run and none is concurrent. No
    // timers exist for unregistration to stop.
    unsafe { unregister_qobject(id) };
}

struct BusyProbe {
    data: ObjectData,
    target: ThreadId,
    result: Rc<Cell<Option<Result<(), MoveByIdError>>>>,
}

impl QObject for BusyProbe {
    fn object_data(&self) -> &ObjectData {
        &self.data
    }
    fn object_data_mut(&mut self) -> ferrokit_core::object::ObjectDataMut<'_> {
        ferrokit_core::object::ObjectDataMut::new(&mut self.data)
    }
    fn event(&mut self, event: &mut Event) -> bool {
        if matches!(event.kind, EventKind::UpdateRequest) {
            let res = move_to_thread_by_id(self.data.id(), self.target, ThreadId::current());
            self.result.set(Some(res));
        }
        true
    }
}

#[test]
fn move_to_thread_by_id_rejects_unknown_and_busy_objects() {
    let target = another_thread();
    assert_eq!(
        move_to_thread_by_id(ObjectId::next(), target, ThreadId::current()),
        Err(MoveByIdError::UnknownObject)
    );

    let result = Rc::new(Cell::new(None));
    // SAFETY: the owner is a local on this thread; the test uses it only through `with` (which
    // refuses during a callback) and the single callback is the `dispatch_to_object` below, during
    // which the test touches nothing. The owner is dropped after that callback returned. The
    // object has no thread-move opt-in (it holds an `Rc`), so it never leaves this thread.
    let probe = unsafe {
        register_owned_qobject(BusyProbe {
            data: ObjectData::new(ObjectId::next()),
            target,
            result: Rc::clone(&result),
        })
    };
    let id = probe.with(|p| p.data.id()).unwrap();

    dispatch_to_object(id, &mut Event::new(EventKind::UpdateRequest));
    assert_eq!(
        result.get(),
        Some(Err(MoveByIdError::Busy)),
        "moving an object whose callback currently holds its borrow must return Busy"
    );
    // SAFETY: `probe` (the owner) is alive until the end of the test, so the memory stays valid;
    // `dispatch_to_object` has returned, so the `BusyProbe` callback is no longer running.
    unsafe { unregister_qobject(id) };
}
