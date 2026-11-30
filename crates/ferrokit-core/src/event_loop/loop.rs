// SPDX-License-Identifier: MIT OR Apache-2.0
use crate::event::EventFilterChain;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::object::{ScopeLevelGuard, ThreadContext, ThreadId};

use crate::event::{CoreCompressor, Event, EventCompressor, EventKind, MergeKey};
use crate::object::{EventSender, ObjectData, ObjectId, QObject, send_event};
use crate::poison::lock_unpoisoned;
use crate::timer::TimerRegistry;

#[allow(unused_imports)]
use crate::event_loop::dispatcher::EventDispatcher;

thread_local! {
    static APPLICATION_EVENT_FILTERS: RefCell<EventFilterChain> = RefCell::new(EventFilterChain::new());
}

/// Installs an object as an application-wide event filter on the current thread.
pub fn install_application_event_filter(filter: ObjectId) {
    APPLICATION_EVENT_FILTERS.with(|filters| {
        filters.borrow_mut().install(filter);
    });
}

/// Removes an application-wide event filter from the current thread.
pub fn remove_application_event_filter(filter: ObjectId) {
    APPLICATION_EVENT_FILTERS.with(|filters| {
        filters.borrow_mut().remove(filter);
    });
}

/// Clears all application-wide event filters on the current thread.
pub fn clear_application_event_filters() {
    APPLICATION_EVENT_FILTERS.with(|filters| {
        *filters.borrow_mut() = EventFilterChain::new();
    });
}

/// Walks a filter chain by index, querying `slot_at` on each step so no borrow on the chain is
/// held while a filter callback runs. Tombstoned (`None`) slots are skipped, and mutations made
/// by a filter callback are observed on subsequent steps. Returns `true` if a filter consumed the
/// event.
fn walk_filter_chain(
    slot_at: impl Fn(usize) -> Option<Option<ObjectId>>,
    receiver: ObjectId,
    event: &mut Event,
) -> bool {
    let mut index = 0;
    while let Some(slot) = slot_at(index) {
        index += 1;
        let Some(filter_id) = slot else { continue };
        let consumed = crate::object::with_object_mut(filter_id, |filter_obj| {
            filter_obj.event_filter(receiver, event)
        });
        if consumed == Some(true) {
            return true;
        }
    }
    false
}

/// Runs the current thread's application-wide event filters against `event` for `receiver`.
fn app_filters_consumed(receiver: ObjectId, event: &mut Event) -> bool {
    let app_slot =
        |index: usize| APPLICATION_EVENT_FILTERS.with(|filters| filters.borrow().slot_at(index));
    walk_filter_chain(app_slot, receiver, event)
}

/// Runs `receiver`'s own object event filters against `event`.
fn object_filters_consumed(receiver: ObjectId, event: &mut Event) -> bool {
    let object_slot = |index: usize| {
        crate::object::with_object(receiver, |obj| {
            obj.object_data().event_filters.slot_at(index)
        })
        .flatten()
    };
    walk_filter_chain(object_slot, receiver, event)
}

/// Runs only the application-wide event filters for `receiver` and `event` in installation order.
/// Neither object filters nor the receiver's `event()` method are invoked. Returns `true` if a
/// filter consumed the event.
pub fn send_through_application_event_filters(receiver: ObjectId, event: &mut Event) -> bool {
    app_filters_consumed(receiver, event)
}

/// Runs application-wide filters followed by `receiver`'s object filters for a caller that
/// already holds `&ObjectData` (including objects not stored in the object registry). Returns
/// `true` if any filter consumed the event.
pub fn filters_consume(receiver: &ObjectData, event: &mut Event) -> bool {
    let id = receiver.id();
    if app_filters_consumed(id, event) {
        return true;
    }
    let object_slot = |index: usize| receiver.event_filters.slot_at(index);
    walk_filter_chain(object_slot, id, event)
}

/// Delivers `event` to a receiver already borrowed mutably: runs application and object filters,
/// then invokes `receiver.event(event)` unless a filter consumed the event.
pub fn notify_borrowed<T: QObject + ?Sized>(receiver: &mut T, event: &mut Event) -> bool {
    let _scope = ScopeLevelGuard::enter();
    if filters_consume(receiver.object_data(), event) {
        return true;
    }
    receiver.event(event)
}

/// Like [`notify_borrowed`], but invokes `after_app_filters` between the application filters and
/// the receiver's object filters when no application filter consumed the event.
pub fn notify_borrowed_with<T: QObject + ?Sized>(
    receiver: &mut T,
    event: &mut Event,
    after_app_filters: impl FnOnce(&mut T, &Event),
) -> bool {
    let _scope = ScopeLevelGuard::enter();
    let id = receiver.object_data().id();
    if app_filters_consumed(id, event) {
        return true;
    }
    after_app_filters(receiver, event);
    let object_slot = |index: usize| receiver.object_data().event_filters.slot_at(index);
    if walk_filter_chain(object_slot, id, event) {
        return true;
    }
    receiver.event(event)
}

/// Outcome of delivering a timer tick to its receiver.
pub enum TimerDelivery {
    /// An application or object filter consumed the `Timer` event; `event()` did not run.
    Filtered,
    /// `event()` ran on the receiver.
    Delivered,
    /// The receiver is not registered on this thread, or is currently borrowed.
    NotDeliverable,
}

/// Delivers a `Timer` event for `timer_id` to `receiver` through application filters, object
/// filters, and `event()`.
pub fn deliver_timer_event(receiver: ObjectId, timer_id: u64) -> TimerDelivery {
    let mut event = Event::new(EventKind::Timer { timer_id });
    if app_filters_consumed(receiver, &mut event) || object_filters_consumed(receiver, &mut event) {
        return TimerDelivery::Filtered;
    }
    match crate::object::with_object_mut(receiver, |obj| obj.event(&mut event)) {
        Some(_) => TimerDelivery::Delivered,
        None => TimerDelivery::NotDeliverable,
    }
}

static BORROWED_SEND_REJECTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Number of synchronous sends rejected because the receiver's mutable borrow was already held.
#[cfg(test)]
pub(crate) fn borrowed_send_rejections() -> usize {
    BORROWED_SEND_REJECTIONS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Returns whether a queued call is eligible to run for `receiver`. `ObjectId(0)` targets no
/// object and is always allowed; non-zero receivers must be registered on the current thread.
fn queued_call_receiver_alive(receiver: ObjectId) -> bool {
    if receiver == ObjectId(0) || crate::object::qobject::registered_on_current_thread(receiver) {
        return true;
    }
    eprintln!("ferrokit: dropped posted call to unregistered object {receiver:?}");
    false
}

/// Runs a `MetaCallNoTarget` functor without holding a mutable borrow on `receiver`.
fn run_no_target_call(receiver: ObjectId, task: crate::event::MetaCallNoTargetFn) -> bool {
    if !queued_call_receiver_alive(receiver) {
        return false;
    }
    task();
    true
}

/// Runs a `MetaCall` functor with `receiver` borrowed mutably as its target. `ObjectId(0)`
/// receives `&mut ()`; non-zero receivers must be registered on this thread and not already
/// borrowed.
fn run_target_call(receiver: ObjectId, task: crate::event::MetaCallFn) -> bool {
    if receiver == ObjectId(0) {
        task(&mut ());
        return true;
    }
    if !queued_call_receiver_alive(receiver) {
        return false;
    }
    let mut task_opt = Some(task);
    let handled = crate::object::with_object_mut(receiver, |obj| {
        if let Some(task) = task_opt.take() {
            task(obj);
        }
    });
    handled.is_some()
}

thread_local! {
    /// Receivers whose `DeferredDelete` event was consumed by a filter on this thread.
    static DEFERRED_DELETE_FILTERED: std::cell::RefCell<Vec<ObjectId>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn note_deferred_delete_filtered(receiver: ObjectId, event: &Event) {
    if matches!(event.kind, EventKind::DeferredDelete { .. }) {
        DEFERRED_DELETE_FILTERED.with(|list| list.borrow_mut().push(receiver));
    }
}

/// Delivers a `DeferredDelete` event to `receiver` and destroys the receiver unless an event
/// filter consumed the event.
fn deliver_deferred_delete(receiver: ObjectId, event: &mut Event) {
    DEFERRED_DELETE_FILTERED.with(|list| list.borrow_mut().retain(|id| *id != receiver));
    let _ = catch_unwind(AssertUnwindSafe(|| send_event(receiver, event)));
    let filtered = DEFERRED_DELETE_FILTERED.with(|list| {
        let mut list = list.borrow_mut();
        let before = list.len();
        list.retain(|id| *id != receiver);
        list.len() != before
    });
    if !filtered {
        let _ = catch_unwind(AssertUnwindSafe(|| finish_deferred_delete(receiver)));
    }
}

/// Central synchronous event delivery helper: enforces thread affinity, runs application filters,
/// handles zero-interval timers, rejects re-entrant sends to borrowed receivers, runs object
/// filters, handles application quit and queued meta-calls, and dispatches to the receiver.
pub fn notify_helper(receiver: ObjectId, event: &mut Event) -> bool {
    let _scope = ScopeLevelGuard::enter();

    if let Some(owner) = crate::object::qobject::registration_thread_of(receiver) {
        let current = ThreadId::current();
        if owner != current {
            eprintln!(
                "ferrokit: cannot send events to objects owned by a different thread. Current thread {current:?}. Receiver '{receiver:?}' was created in thread {owner:?}"
            );
            return false;
        }
    }

    if app_filters_consumed(receiver, event) {
        note_deferred_delete_filtered(receiver, event);
        return true;
    }

    // Zero-interval timer events bypass object filters on the timer token and instead deliver a
    // standard Timer event before re-arming if the timer is still active.
    if let EventKind::ZeroTimer { timer_id } = &event.kind {
        let timer_id = *timer_id;
        if crate::timer::zero_timer_armed(receiver, timer_id) {
            let _ = deliver_timer_event(receiver, timer_id);
            crate::timer::repost_zero_timer(receiver, timer_id);
        }
        return true;
    }

    // Reject synchronous delivery when the receiver's mutable borrow is already held by an active
    // callback. Posted events are deferred in place by `next_deliverable_index` instead.
    if crate::object::qobject::registered_and_borrowed(receiver) {
        BORROWED_SEND_REJECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        eprintln!(
            "ferrokit: sendEvent to borrowed receiver '{receiver:?}' rejected: its callback is still running"
        );
        return false;
    }

    if object_filters_consumed(receiver, event) {
        note_deferred_delete_filtered(receiver, event);
        return true;
    }

    if matches!(&event.kind, EventKind::Quit { .. })
        && crate::application::is_application_object(receiver)
    {
        crate::application::deliver_application_quit(event);
        return true;
    }

    if matches!(&event.kind, EventKind::MetaCallNoTarget(_))
        && let EventKind::MetaCallNoTarget(task) =
            std::mem::replace(&mut event.kind, EventKind::LayoutRequest)
    {
        return run_no_target_call(receiver, task);
    }

    if matches!(&event.kind, EventKind::MetaCall(_))
        && let EventKind::MetaCall(task) =
            std::mem::replace(&mut event.kind, EventKind::LayoutRequest)
    {
        return run_target_call(receiver, task);
    }

    crate::object::dispatch_to_object(receiver, event)
}

use super::dispatcher::{
    DefaultEventDispatcher, DispatchResult, DispatcherKind, EventDispatcherHandle,
    create_dispatcher,
};

/// Per-thread event loop state shared by all `EventLoop` instances on that thread: one dispatcher,
/// one posted-event queue, one timer registry, and the stack of currently running loops.
struct ThreadLoopState {
    thread_id: ThreadId,
    dispatcher: DefaultEventDispatcher,
    queue: Arc<Mutex<EventQueue>>,
    timer_registry: Arc<Mutex<TimerRegistry>>,
    running: Arc<parking_lot::Mutex<RunningLoops>>,
}

/// Exit state for a single running `EventLoop`.
#[derive(Clone)]
struct LoopExit {
    exit_requested: Arc<AtomicBool>,
    return_code: Arc<AtomicI32>,
}

impl LoopExit {
    fn new() -> Self {
        Self {
            exit_requested: Arc::new(AtomicBool::new(false)),
            return_code: Arc::new(AtomicI32::new(0)),
        }
    }

    fn request(&self, return_code: i32) {
        self.return_code.store(return_code, Ordering::SeqCst);
        self.exit_requested.store(true, Ordering::SeqCst);
    }
}

/// Active loop stack and thread-wide `quit_now` state for one thread.
#[derive(Default)]
struct RunningLoops {
    /// Exit handles of every active loop on this thread, innermost last.
    loops: Vec<LoopExit>,
    /// Set when a thread-wide exit or application quit is requested while loops are running. Any
    /// nested loop entered before all running loops unwind returns `-1` immediately; cleared once
    /// the last running loop returns.
    quit_now: bool,
}

/// RAII guard that pops a loop from `RunningLoops` on exit and clears `quit_now` when empty.
struct RunningLoop(Arc<parking_lot::Mutex<RunningLoops>>);

impl Drop for RunningLoop {
    fn drop(&mut self) {
        let mut running = self.0.lock();
        running.loops.pop();
        if running.loops.is_empty() {
            running.quit_now = false;
        }
    }
}

thread_local! {
    /// Weak reference to the calling thread's live loop state, kept alive while any `EventLoop` on
    /// the thread exists.
    static THREAD_LOOP_STATE: RefCell<Weak<ThreadLoopState>> = const { RefCell::new(Weak::new()) };
}

impl ThreadLoopState {
    /// Returns the calling thread's live state or initializes it with `kind` if none exists.
    fn current_or_create(kind: DispatcherKind) -> Arc<Self> {
        let existing = THREAD_LOOP_STATE.with(|slot| slot.borrow().upgrade());
        if let Some(state) = existing {
            return state;
        }
        let dispatcher = create_dispatcher(kind);
        let timer_registry = Arc::new(Mutex::new(TimerRegistry::new()));
        #[cfg(windows)]
        crate::timer::register_thread_timer_context(
            Arc::clone(&timer_registry),
            dispatcher.internal_hwnd,
        );
        #[cfg(not(windows))]
        crate::timer::register_thread_timer_context(Arc::clone(&timer_registry));

        let thread_id = ThreadId::current();
        // Shared across handles on this thread and cross-thread event senders via `Arc`.
        #[allow(clippy::arc_with_non_send_sync)]
        let state = Arc::new(Self {
            thread_id,
            dispatcher,
            queue: Arc::new(Mutex::new(EventQueue::new())),
            timer_registry,
            running: Arc::default(),
        });
        register_thread_event_loop(thread_id, state.handle());
        THREAD_LOOP_STATE.with(|slot| *slot.borrow_mut() = Arc::downgrade(&state));
        state
    }

    fn handle(&self) -> EventLoopHandle {
        EventLoopHandle {
            dispatcher: Arc::new(self.dispatcher.clone_handle()),
            queue: Arc::clone(&self.queue),
            running: Arc::clone(&self.running),
        }
    }
}

impl Drop for ThreadLoopState {
    fn drop(&mut self) {
        crate::timer::unregister_thread_timer_context();
        unregister_thread_event_loop(self.thread_id);
        // Close the queue and drop any undelivered events after releasing the lock so that payload
        // destructors (which may post events, unregister objects, or unblock callers) cannot
        // deadlock or escape via panic during teardown.
        let undelivered = lock_unpoisoned(&self.queue).close();
        for posted in undelivered {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(posted)));
        }
    }
}

/// Thread-affine event loop bound to the thread that created it. Other threads interact with it
/// through [`EventLoopHandle`] or [`EventSender`].
///
/// ```compile_fail
/// fn needs_send<T: Send>(_: T) {}
/// needs_send(ferrokit_core::event_loop::EventLoop::new());
/// ```
pub struct EventLoop {
    state: Arc<ThreadLoopState>,
    exit: LoopExit,
    custom_timeout: Option<Duration>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for EventLoop {
    fn drop(&mut self) {
        // When the thread's last `EventLoop` drops, flush any pending `DeferredDelete` events
        // while the thread's loop state and object context are still active.
        if Arc::strong_count(&self.state) == 1 {
            let _ = catch_unwind(AssertUnwindSafe(|| self.flush_deferred_deletes()));
        }
    }
}

impl EventLoop {
    /// Creates an event loop using the core dispatcher on the current thread.
    pub fn new() -> Self {
        Self::with_dispatcher_kind(DispatcherKind::Core)
    }

    /// Creates an event loop requesting `kind` as the dispatcher kind. If a loop already exists on
    /// the current thread, its existing dispatcher is reused.
    pub fn with_dispatcher_kind(kind: DispatcherKind) -> Self {
        Self {
            state: ThreadLoopState::current_or_create(kind),
            exit: LoopExit::new(),
            custom_timeout: None,
            _not_send: std::marker::PhantomData,
        }
    }

    pub(crate) fn dispatcher(&self) -> &DefaultEventDispatcher {
        &self.state.dispatcher
    }

    pub fn queue(&self) -> &Arc<Mutex<EventQueue>> {
        &self.state.queue
    }

    pub fn timer_registry(&self) -> &Arc<Mutex<TimerRegistry>> {
        &self.state.timer_registry
    }

    /// Loop recursion depth on the current thread.
    pub fn loop_level(&self) -> usize {
        ThreadContext::current_loop_level()
    }

    pub fn is_exit_requested(&self) -> bool {
        self.exit.exit_requested.load(Ordering::SeqCst)
    }

    pub fn return_code(&self) -> i32 {
        self.exit.return_code.load(Ordering::SeqCst)
    }

    pub fn next_timeout(&self) -> Option<Duration> {
        if let Some(custom) = self.custom_timeout {
            return Some(custom);
        }
        let deadline = lock_unpoisoned(&self.state.timer_registry).next_deadline()?;
        let now = crate::timer::current_time_ms();
        if deadline > now {
            Some(Duration::from_millis(deadline - now))
        } else {
            Some(Duration::ZERO)
        }
    }

    pub fn set_next_timeout(&mut self, timeout: Option<Duration>) {
        self.custom_timeout = timeout;
    }

    pub fn post_event(&self, receiver: ObjectId, event: Event) {
        self.post_event_with_priority(receiver, event, 0);
    }

    pub fn post_event_with_priority(&self, receiver: ObjectId, event: Event, priority: i32) {
        // Declared before the lock guard so any replaced/merged event drops after unlocking.
        let mut event = Some(event);
        let mut queue = lock_unpoisoned(&self.state.queue);
        let q = &mut *queue;
        q.post_from_slot(receiver, &mut event, priority);
        if event.is_none() {
            self.state.dispatcher.wake_up();
        }
    }

    pub fn set_compressor(&mut self, compressor: Arc<dyn EventCompressor>) {
        let replaced = lock_unpoisoned(&self.state.queue).replace_compressor(compressor);
        drop(replaced);
    }

    pub fn install_native_event_filter(&self, filter: Box<dyn crate::event::NativeEventFilter>) {
        self.state.dispatcher.install_native_event_filter(filter);
    }

    pub fn send_posted_events(&self) -> usize {
        let (delivered, quit_code) = send_posted_events_for_queue(&self.state.queue);
        if let Some(code) = quit_code {
            self.exit.request(code);
        }
        delivered
    }

    /// Delivers queued `DeferredDelete` events permitted by a loop-exit flush. Non-delete events
    /// and deletes targeting currently borrowed receivers remain queued.
    pub fn flush_deferred_deletes(&self) -> usize {
        {
            let mut q = lock_unpoisoned(&self.state.queue);
            q.insertion_offset = q.events.len();
        }
        let mut delivered = 0;
        loop {
            let posted = {
                let mut q = lock_unpoisoned(&self.state.queue);
                let end = q.insertion_offset;
                let levels = current_levels();
                let found = q.events.iter().take(end).position(|p| match p.event.kind {
                    EventKind::DeferredDelete {
                        loop_level,
                        scope_level,
                    } => {
                        deferred_delete_deliverable((loop_level, scope_level), levels, true)
                            && !crate::object::qobject::registered_and_borrowed(p.receiver)
                    }
                    _ => false,
                });
                match found {
                    Some(index) => q.remove_at(index),
                    None => {
                        q.insertion_offset = 0;
                        break;
                    }
                }
            };
            let Some(PostedEvent {
                receiver,
                mut event,
                ..
            }) = forward_to_owner(posted)
            else {
                continue;
            };
            deliver_deferred_delete(receiver, &mut event);
            delivered += 1;
        }
        delivered
    }

    pub fn process_events(&self, can_wait: bool) -> bool {
        let delivered = self.send_posted_events();
        let had_posted = delivered > 0;

        let next_timeout = self.next_timeout();
        let effective_wait = can_wait && !self.exit.exit_requested.load(Ordering::SeqCst);

        let res = self
            .state
            .dispatcher
            .process_events(effective_wait, next_timeout);
        self.state
            .dispatcher
            .send_timer_events(&self.state.timer_registry);
        if let DispatchResult::Quit(code) = res {
            // A native quit ends every running loop on this thread and sets `quit_now` so any
            // nested loop entered during unwinding exits immediately.
            {
                let mut running = self.state.running.lock();
                if !running.loops.is_empty() {
                    running.quit_now = true;
                }
                for loop_exit in running.loops.iter() {
                    loop_exit.request(code);
                }
            }
            self.exit.request(code);
        }

        let had_system_events = matches!(
            res,
            DispatchResult::Normal | DispatchResult::Awoken | DispatchResult::Quit(_)
        );
        had_posted || had_system_events
    }

    pub fn exec(&self) -> i32 {
        self.exec_after(|| None)
    }

    /// Runs the event loop after checking `pending_exit` once the loop is registered on the
    /// thread's running-loop stack. Returns immediately if `quit_now` is active or `pending_exit`
    /// returns `Some(code)`.
    pub(crate) fn exec_after(&self, pending_exit: impl FnOnce() -> Option<i32>) -> i32 {
        {
            let mut running = self.state.running.lock();
            if running.quit_now {
                drop(running);
                return pending_exit().unwrap_or(-1);
            }
            self.exit.exit_requested.store(false, Ordering::SeqCst);
            running.loops.push(self.exit.clone());
        }
        let _running = RunningLoop(Arc::clone(&self.state.running));
        if let Some(app_id) = crate::application::app_object_on_current_thread() {
            lock_unpoisoned(&self.state.queue).remove_posted_quits_for(app_id);
        }
        let _level = LoopLevelGuard::enter();
        if let Some(code) = pending_exit() {
            return code;
        }
        while !self.exit.exit_requested.load(Ordering::SeqCst) {
            self.process_events(true);
        }
        self.exit.return_code.load(Ordering::SeqCst)
    }

    /// Requests only this loop instance to exit with `return_code`.
    pub fn exit(&self, return_code: i32) {
        self.exit.request(return_code);
        self.state.dispatcher.wake_up();
    }

    pub fn quit(&self) {
        self.exit(0);
    }

    pub fn handle(&self) -> EventLoopHandle {
        self.state.handle()
    }

    pub fn sender(&self) -> EventSender {
        let dispatcher_handle = self.state.dispatcher.clone_handle();
        EventSender::new(
            ThreadId::current(),
            Arc::clone(&self.state.queue),
            Arc::new(move || {
                dispatcher_handle.wake_up();
            }),
        )
    }
}

thread_local! {
    /// True while this thread is inside a posted-event pump (normal or modal).
    static POSTED_PUMP_ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// Set when a modal pump leaves queued events behind (such as deferred deletes) so the
    /// outermost normal pump can re-arm the wake-up signal if they are now deliverable.
    static MODAL_PUMP_LEFT_QUEUED: Cell<bool> = const { Cell::new(false) };
}

/// RAII marker tracking active posted-event pump execution on the current thread.
struct PostedPumpGuard {
    was_active: bool,
}

impl PostedPumpGuard {
    fn enter() -> Self {
        Self {
            was_active: POSTED_PUMP_ACTIVE.with(|f| f.replace(true)),
        }
    }
}

impl Drop for PostedPumpGuard {
    fn drop(&mut self) {
        POSTED_PUMP_ACTIVE.with(|f| f.set(self.was_active));
    }
}

/// Pumps posted events from `queue` for a normal event-loop turn. Re-entrant calls run their own
/// turn, while the outermost normal pump re-arms the wake-up if a prior modal pump left
/// deliverable events queued.
pub fn send_posted_events_for_queue(queue: &Arc<Mutex<EventQueue>>) -> (usize, Option<i32>) {
    let guard = PostedPumpGuard::enter();
    let outermost = !guard.was_active;
    let result = pump_posted_events(queue, false);
    drop(guard);

    if outermost && MODAL_PUMP_LEFT_QUEUED.with(|f| f.replace(false)) {
        let deliverable = lock_unpoisoned(queue)
            .events
            .iter()
            .any(|e| deliverable_now(&e.event));
        if deliverable && let Some(handle) = get_thread_event_sender(ThreadId::current()) {
            handle.wake_up();
        }
    }
    result
}

/// Pumps the current thread's posted-event queue from inside a native modal loop. Returns `None`
/// if no event loop is registered on this thread. `DeferredDelete` events are kept queued because
/// a modal loop runs inside an arbitrary native callback stack.
pub fn pump_posted_events_modal() -> Option<usize> {
    let handle = get_thread_event_sender(ThreadId::current())?;
    let _guard = PostedPumpGuard::enter();
    let (delivered, quit_code) = pump_posted_events(&handle.queue, true);
    if let Some(code) = quit_code {
        handle.exit(code);
    }
    if !lock_unpoisoned(&handle.queue).is_empty() {
        MODAL_PUMP_LEFT_QUEUED.with(|f| f.set(true));
    }
    Some(delivered)
}

/// Returns whether a thread-wide exit is currently ending all running loops on the calling thread.
pub fn thread_quit_now() -> bool {
    THREAD_LOOP_STATE
        .try_with(|slot| {
            slot.borrow()
                .upgrade()
                .is_some_and(|state| state.running.lock().quit_now)
        })
        .unwrap_or(false)
}

/// Current `(loop_level, scope_level)` pair for this thread.
fn current_levels() -> (usize, usize) {
    (
        ThreadContext::current_loop_level(),
        ThreadContext::current_scope_level(),
    )
}

/// Level gate for `DeferredDelete`: compares `loop_level + scope_level` sums.
fn deferred_delete_deliverable(
    stamp: (usize, usize),
    current: (usize, usize),
    explicit_flush: bool,
) -> bool {
    let stamp_sum = stamp.0 + stamp.1;
    let current_sum = current.0 + current.1;
    stamp_sum > current_sum
        || (stamp_sum == 0 && current_sum > 0)
        || (explicit_flush && stamp_sum == current_sum)
}

/// Returns whether `event` is deliverable by a normal pump at the current thread levels.
fn deliverable_now(event: &Event) -> bool {
    match event.kind {
        EventKind::DeferredDelete {
            loop_level,
            scope_level,
        } => deferred_delete_deliverable((loop_level, scope_level), current_levels(), false),
        _ => true,
    }
}

/// Returns the index of the next deliverable event within the first `insertion_offset` entries.
/// Events whose receiver is currently borrowed are skipped in place to preserve per-receiver
/// ordering; gated `DeferredDelete` events are moved past `insertion_offset`.
fn next_deliverable_index(q: &mut EventQueue, modal: bool) -> Option<usize> {
    let mut index = 0;
    while index < q.insertion_offset {
        let posted = &q.events[index];
        if crate::object::qobject::registered_and_borrowed(posted.receiver) {
            index += 1;
            continue;
        }
        if let EventKind::DeferredDelete {
            loop_level,
            scope_level,
        } = posted.event.kind
            && (modal
                || !deferred_delete_deliverable((loop_level, scope_level), current_levels(), false))
        {
            let posted = q.remove_at(index);
            q.insert_posted(posted);
            continue;
        }
        return Some(index);
    }
    q.insertion_offset = 0;
    None
}

static DEFERRED_DELETE_HOOK: std::sync::OnceLock<fn(ObjectId)> = std::sync::OnceLock::new();

/// Installs a hook invoked after each completed `DeferredDelete` delivery.
pub fn set_deferred_delete_hook(hook: fn(ObjectId)) {
    let _ = DEFERRED_DELETE_HOOK.set(hook);
}

/// Destroys `receiver` and its subtree, then invokes the deferred-delete hook if installed.
fn finish_deferred_delete(receiver: ObjectId) {
    crate::object::qobject::destroy_deferred(receiver);
    if let Some(hook) = DEFERRED_DELETE_HOOK.get() {
        hook(receiver);
    }
}

/// Forwards a posted event to its receiver's owning thread if the receiver moved threads after
/// the event was queued.
fn forward_to_owner(posted: PostedEvent) -> Option<PostedEvent> {
    if posted.receiver == ObjectId(0) {
        return Some(posted);
    }
    match crate::object::qobject::registration_thread_of(posted.receiver) {
        Some(owner) if owner != ThreadId::current() => {
            post_event_to_thread_with_priority(
                owner,
                posted.receiver,
                posted.event,
                posted.priority,
            );
            None
        }
        _ => Some(posted),
    }
}

/// RAII guard that increments the thread's loop level on entry and restores it on drop.
struct LoopLevelGuard;

impl LoopLevelGuard {
    fn enter() -> Self {
        ThreadContext::set_current_loop_level(ThreadContext::current_loop_level() + 1);
        Self
    }
}

impl Drop for LoopLevelGuard {
    fn drop(&mut self) {
        ThreadContext::set_current_loop_level(ThreadContext::current_loop_level() - 1);
    }
}

fn pump_posted_events(queue: &Arc<Mutex<EventQueue>>, modal: bool) -> (usize, Option<i32>) {
    {
        let mut q = lock_unpoisoned(queue);
        q.insertion_offset = q.events.len();
    }

    let mut delivered_count = 0;
    let mut quit_code = None;

    loop {
        let posted = {
            let mut q = lock_unpoisoned(queue);
            let Some(index) = next_deliverable_index(&mut q, modal) else {
                break;
            };
            q.remove_at(index)
        };
        let Some(PostedEvent {
            receiver,
            mut event,
            ..
        }) = forward_to_owner(posted)
        else {
            continue;
        };

        if let EventKind::Quit { exit_code } = event.kind
            && !crate::application::is_application_object(receiver)
        {
            quit_code = Some(exit_code);
        }

        if let EventKind::DeferredDelete { .. } = event.kind {
            deliver_deferred_delete(receiver, &mut event);
        } else {
            let _ = catch_unwind(AssertUnwindSafe(|| send_event(receiver, &mut event)));
        }

        delivered_count += 1;
    }

    (delivered_count, quit_code)
}

impl Default for EventLoop {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod run_target_call_tests {
    use super::*;

    struct DummyReceiver {
        data: ObjectData,
    }

    impl QObject for DummyReceiver {
        fn object_data(&self) -> &ObjectData {
            &self.data
        }
        fn object_data_mut(&mut self) -> crate::object::ObjectDataMut<'_> {
            crate::object::ObjectDataMut::new(&mut self.data)
        }
    }

    #[test]
    fn zero_receiver_gets_unit_target_and_borrowed_nonzero_receiver_does_not_fallback() {
        let saw_unit = Arc::new(AtomicBool::new(false));
        let saw_unit_clone = Arc::clone(&saw_unit);
        let handled = run_target_call(
            ObjectId(0),
            Box::new(move |target| {
                assert!(target.is::<()>());
                saw_unit_clone.store(true, Ordering::SeqCst);
            }),
        );
        assert!(handled);
        assert!(saw_unit.load(Ordering::SeqCst));

        // SAFETY: `DummyReceiver` is a fresh value with no outstanding references, owned and
        // dropped by `owned` on this thread after all callbacks return.
        let owned = unsafe {
            crate::object::register_owned_qobject(DummyReceiver {
                data: ObjectData::with_auto_id(),
            })
        };
        let id = crate::object::OwnedObject::object_id(&owned);

        let fallback_called = Arc::new(AtomicBool::new(false));
        let fallback_clone = Arc::clone(&fallback_called);
        let nested_handled = crate::object::with_object_mut(id, |_| {
            run_target_call(
                id,
                Box::new(move |_| {
                    fallback_clone.store(true, Ordering::SeqCst);
                }),
            )
        });
        assert_eq!(nested_handled, Some(false));
        assert!(
            !fallback_called.load(Ordering::SeqCst),
            "non-zero receiver must never fall back to &mut () when with_object_mut returns None"
        );

        let saw_receiver = Arc::new(AtomicBool::new(false));
        let saw_receiver_clone = Arc::clone(&saw_receiver);
        let ok = run_target_call(
            id,
            Box::new(move |target| {
                assert!(!target.is::<()>());
                saw_receiver_clone.store(true, Ordering::SeqCst);
            }),
        );
        assert!(ok);
        assert!(saw_receiver.load(Ordering::SeqCst));
        drop(owned);
    }
}

#[cfg(test)]
mod merge_index_tests;
mod queue;
mod registry;
#[cfg(test)]
mod tests;

pub use queue::*;
pub use registry::*;
#[allow(unused_imports)]
use registry::{THREAD_EVENT_HANDLES, ThreadEventRegistry, routed_thread};
