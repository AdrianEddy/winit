use std::cell::{Cell, RefCell};
use std::rc::Rc;

use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

use super::AnimationFrameHandler;

wasm_bindgen_test_configure!(run_in_browser);

// Counts the window's `requestAnimationFrame` and `cancelAnimationFrame` calls and its uncaught
// errors, by replacing both functions on the window object (the global object holds them itself,
// not its prototype, so they are put back by assignment). Each spy wraps the original functions,
// kept from the first spy, so a test that failed before removing its spy does not change the next
// test's counts. `spy_frames` waits through the original `requestAnimationFrame`, so waiting is not
// counted, and its first registration follows every one made before it, which fires earlier in the
// same frame; `spy_first` registers a callback the same uncounted way.
#[wasm_bindgen(inline_js = r#"
export function spy_install() {
    window.__animationFrameOriginals ??= {
        request: window.requestAnimationFrame,
        cancel: window.cancelAnimationFrame,
    };
    const spy = {
        requested: 0,
        cancelled: 0,
        errors: 0,
        request: window.__animationFrameOriginals.request,
        cancel: window.__animationFrameOriginals.cancel,
    };
    spy.onError = () => { spy.errors += 1; };
    window.requestAnimationFrame = (callback) => {
        spy.requested += 1;
        return spy.request.call(window, callback);
    };
    window.cancelAnimationFrame = (handle) => {
        spy.cancelled += 1;
        return spy.cancel.call(window, handle);
    };
    window.addEventListener("error", spy.onError);
    return spy;
}
export function spy_remove(spy) {
    window.requestAnimationFrame = spy.request;
    window.cancelAnimationFrame = spy.cancel;
    window.removeEventListener("error", spy.onError);
}
export function spy_first(spy, callback) { spy.request.call(window, callback); }
export function spy_requested(spy) { return spy.requested; }
export function spy_cancelled(spy) { return spy.cancelled; }
export function spy_errors(spy) { return spy.errors; }
export function spy_frames(spy, count) {
    return new Promise((resolve) => {
        const step = () => {
            count -= 1;
            if (count === 0) {
                resolve();
            } else {
                spy.request.call(window, step);
            }
        };
        spy.request.call(window, step);
    });
}
"#)]
extern "C" {
    fn spy_install() -> JsValue;
    fn spy_remove(spy: &JsValue);
    fn spy_first(spy: &JsValue, callback: JsValue);
    fn spy_requested(spy: &JsValue) -> u32;
    fn spy_cancelled(spy: &JsValue) -> u32;
    fn spy_errors(spy: &JsValue) -> u32;
    fn spy_frames(spy: &JsValue, count: u32) -> js_sys::Promise;
}

struct Spy(JsValue);

impl Spy {
    fn install() -> Self {
        Self(spy_install())
    }

    fn requested(&self) -> u32 {
        spy_requested(&self.0)
    }

    fn cancelled(&self) -> u32 {
        spy_cancelled(&self.0)
    }

    fn errors(&self) -> u32 {
        spy_errors(&self.0)
    }

    async fn frames(&self, count: u32) {
        JsFuture::from(spy_frames(&self.0, count)).await.unwrap();
    }

    /// Registers `callback` for the next frame without counting it.
    fn first(&self, callback: impl FnOnce() + 'static) {
        spy_first(&self.0, Closure::once_into_js(callback));
    }
}

impl Drop for Spy {
    fn drop(&mut self) {
        spy_remove(&self.0);
    }
}

fn handler() -> AnimationFrameHandler {
    AnimationFrameHandler::new(js_sys::global().unchecked_into())
}

/// The number of times the callback ran.
fn counting(handler: &mut AnimationFrameHandler) -> Rc<Cell<u32>> {
    let runs = Rc::new(Cell::new(0));
    handler.on_animation_frame({
        let runs = runs.clone();
        move || runs.set(runs.get() + 1)
    });
    runs
}

#[wasm_bindgen_test]
async fn requests_before_a_frame_register_it_once() {
    let spy = Spy::install();
    let mut handler = handler();
    let runs = counting(&mut handler);

    for _ in 0..100 {
        handler.request();
    }
    assert_eq!((spy.requested(), spy.cancelled()), (1, 0));

    spy.frames(1).await;
    assert_eq!(runs.get(), 1);
    assert_eq!((spy.requested(), spy.cancelled()), (1, 0));
}

#[wasm_bindgen_test]
async fn a_request_from_an_earlier_callback_keeps_the_frame() {
    let spy = Spy::install();
    let handler = Rc::new(RefCell::new(handler()));
    let runs = counting(&mut handler.borrow_mut());

    // Runs in the same frame as the handler's, before it.
    spy.first({
        let handler = handler.clone();
        move || handler.borrow().request()
    });
    handler.borrow().request();

    spy.frames(1).await;
    assert_eq!(runs.get(), 1, "the redraw moved to a later frame");
    assert_eq!((spy.requested(), spy.cancelled()), (1, 0));
}

#[wasm_bindgen_test]
async fn a_request_from_the_callback_registers_the_next_frame() {
    let spy = Spy::install();
    let handler = Rc::new(RefCell::new(handler()));
    let runs = Rc::new(Cell::new(0));
    handler.borrow_mut().on_animation_frame({
        let handler = Rc::downgrade(&handler);
        let runs = runs.clone();
        move || {
            runs.set(runs.get() + 1);
            if runs.get() == 1 {
                handler.upgrade().unwrap().borrow().request();
            }
        }
    });

    handler.borrow().request();
    spy.frames(1).await;
    assert_eq!(runs.get(), 1);
    assert_eq!((spy.requested(), spy.cancelled()), (2, 0));

    spy.frames(1).await;
    assert_eq!(runs.get(), 2);
    assert_eq!((spy.requested(), spy.cancelled()), (2, 0));
}

#[wasm_bindgen_test]
async fn a_new_callback_replaces_the_pending_frames() {
    let spy = Spy::install();
    let mut handler = handler();
    let old_runs = counting(&mut handler);
    handler.request();

    let new_runs = counting(&mut handler);
    assert_eq!((spy.requested(), spy.cancelled()), (2, 1));

    spy.frames(1).await;
    assert_eq!((old_runs.get(), new_runs.get()), (0, 1));
    assert_eq!(spy.errors(), 0, "the frame called a dropped closure");
}

#[wasm_bindgen_test]
async fn a_request_after_a_cancel_registers_again() {
    let spy = Spy::install();
    let mut handler = handler();
    let runs = counting(&mut handler);

    handler.request();
    handler.cancel();
    handler.request();
    assert_eq!((spy.requested(), spy.cancelled()), (2, 1));

    spy.frames(1).await;
    assert_eq!(runs.get(), 1);
}
