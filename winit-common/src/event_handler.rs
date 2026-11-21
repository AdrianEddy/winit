use std::cell::{Cell, RefCell};
use std::{fmt, mem};

use winit_core::application::ApplicationHandler;

/// A helper type for storing a reference to `ApplicationHandler`, allowing interior mutable access
/// to it within the execution of a closure.
#[derive(Default)]
pub struct EventHandler {
    /// This can be in the following states:
    /// - Not registered by the event loop, or terminated (None).
    /// - Present (Some(handler)).
    /// - Currently executing the handler / in use (RefCell borrowed).
    inner: RefCell<Option<Box<dyn ApplicationHandler + 'static>>>,
}

impl fmt::Debug for EventHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match self.inner.try_borrow().as_deref() {
            Ok(Some(_)) => "<available>",
            Ok(None) => "<not set>",
            Err(_) => "<in use>",
        };
        f.debug_struct("EventHandler").field("state", &state).finish_non_exhaustive()
    }
}

impl EventHandler {
    pub fn new() -> Self {
        Self { inner: RefCell::new(None) }
    }

    /// Set the event loop handler for the duration of the given closure.
    ///
    /// This is similar to using the `scoped-tls` or `scoped-tls-hkt` crates
    /// to store the handler in a thread local, such that it can be accessed
    /// from within the closure.
    pub fn set<'handler, R>(
        &self,
        app: Box<dyn ApplicationHandler + 'handler>,
        closure: impl FnOnce() -> R,
    ) -> R {
        // SAFETY: We extend the lifetime of the handler here so that we can
        // store it in `EventHandler`'s `RefCell`.
        //
        // This is sound, since we make sure to unset the handler again at the
        // end of this function, and as such the lifetime isn't actually
        // extended beyond `'handler`.
        let handler = unsafe {
            mem::transmute::<
                Box<dyn ApplicationHandler + 'handler>,
                Box<dyn ApplicationHandler + 'static>,
            >(app)
        };

        match self.inner.try_borrow_mut().as_deref_mut() {
            Ok(Some(_)) => {
                unreachable!("tried to set handler while another was already set");
            },
            Ok(data @ None) => {
                *data = Some(handler);
            },
            Err(_) => {
                unreachable!("tried to set handler that is currently in use");
            },
        }

        struct ClearOnDrop<'a>(&'a EventHandler);

        impl Drop for ClearOnDrop<'_> {
            fn drop(&mut self) {
                match self.0.inner.try_borrow_mut().as_deref_mut() {
                    Ok(data @ Some(_)) => {
                        let handler = data.take();
                        // Explicitly `Drop` the application handler.
                        drop(handler);
                    },
                    Ok(None) => {
                        // Allowed, happens if the handler was cleared manually
                        // elsewhere (such as in `applicationWillTerminate:`).
                    },
                    // We use `eprintln!` here over `tracing::error!`, since we're going to abort
                    // immediately after this, and it'd be annoying for the user if they didn't get
                    // any feedback on that if they don't have a tracing subscriber.
                    #[allow(clippy::disallowed_macros)]
                    Err(_) => {
                        // Note: This is not expected to ever happen, this
                        // module generally controls the `RefCell`, and
                        // prevents it from ever being borrowed outside of it.
                        //
                        // But if it _does_ happen, it is a serious error, and
                        // we must abort the process, it'd be unsound if we
                        // weren't able to unset the handler.
                        eprintln!("tried to clear handler that is currently in use");
                        std::process::abort();
                    },
                }
            }
        }

        let _clear_on_drop = ClearOnDrop(self);

        // Note: The RefCell should not be borrowed while executing the
        // closure, that'd defeat the whole point.
        closure()

        // `_clear_on_drop` will be dropped here, or when unwinding, ensuring
        // soundness.
    }

    pub fn in_use(&self) -> bool {
        self.inner.try_borrow().is_err()
    }

    pub fn ready(&self) -> bool {
        matches!(self.inner.try_borrow().as_deref(), Ok(Some(_)))
    }

    pub fn handle(&self, callback: impl FnOnce(&mut (dyn ApplicationHandler + '_))) {
        match self.inner.try_borrow_mut().as_deref_mut() {
            Ok(Some(user_app)) => {
                // It is important that we keep the reference borrowed here,
                // so that `in_use` can properly detect that the handler is
                // still in use.
                //
                // If the handler unwinds, the `RefMut` will ensure that the
                // handler is no longer borrowed.
                callback(&mut **user_app);
            },
            Ok(None) => {
                // `NSApplication`, our app state and this handler are all
                // global state and so it's not impossible that we could get
                // an event after the application has exited the `EventLoop`.
                tracing::error!("tried to run event handler, but no handler was set");
            },
            Err(_) => {
                // Prevent re-entrancy.
                panic!("tried to handle event while another event is currently being handled");
            },
        }
    }

    pub fn terminate(&self) {
        match self.inner.try_borrow_mut().as_deref_mut() {
            Ok(data @ Some(_)) => {
                let handler = data.take();
                // Explicitly `Drop` the application handler.
                drop(handler);
            },
            Ok(None) => {
                // When terminating, we expect the application handler to still be registered.
                tracing::error!("tried to clear handler, but no handler was set");
            },
            Err(_) => {
                panic!("tried to clear handler while an event is currently being handled");
            },
        }
    }
}

/// The one queued instance of an event that several signals share, such as a wake-up: a signal
/// performed while a token exists is covered by it, and a new token can be taken only once the last
/// one is gone. It goes when it is delivered, or when the queue it waits in is dropped without
/// delivering it, a handler having panicked while the queue drained and the application having
/// caught the panic: the event can then be queued again instead of being silenced for good.
#[derive(Debug)]
pub struct CoalescedEvent(&'static Cell<bool>);

impl CoalescedEvent {
    /// A token for the event whose queued state is `queued`, unless one exists already.
    pub fn take(queued: &'static Cell<bool>) -> Option<Self> {
        (!queued.replace(true)).then(|| Self(queued))
    }
}

impl Drop for CoalescedEvent {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::CoalescedEvent;

    fn queued_state() -> &'static Cell<bool> {
        Box::leak(Box::new(Cell::new(false)))
    }

    /// One token at a time: every signal until it goes is covered by it.
    #[test]
    fn a_queued_event_covers_the_signals_until_it_goes() {
        let queued = queued_state();
        let token = CoalescedEvent::take(queued).expect("nothing is queued yet");
        assert!(CoalescedEvent::take(queued).is_none());
        assert!(CoalescedEvent::take(queued).is_none());
        drop(token);
        assert!(CoalescedEvent::take(queued).is_some(), "delivered, the next signal queues again");
    }

    /// A queue dropped without delivering its token, while a panic unwinds out of the drain, does
    /// not leave the event silenced.
    #[test]
    fn a_token_dropped_by_a_panicking_drain_lets_the_next_signal_queue() {
        let queued = queued_state();
        let queue = vec![CoalescedEvent::take(queued).expect("nothing is queued yet")];
        let drained = catch_unwind(AssertUnwindSafe(move || {
            let _undelivered = queue;
            panic!("a handler panicked while the queue drained");
        }));
        assert!(drained.is_err());
        assert!(CoalescedEvent::take(queued).is_some());
    }
}
