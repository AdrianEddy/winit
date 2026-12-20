use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

use super::Schedule;
use crate::WaitUntilStrategy;

wasm_bindgen_test_configure!(run_in_browser);

// Counts the window's `setTimeout` calls and the scheduler's `postTask` calls, by replacing both
// functions (the window holds `setTimeout` itself, `postTask` is on the scheduler's prototype, so
// the spy shadows it on the scheduler object and deletes its own property to restore it). The
// originals are kept from the first spy, so a test that failed before removing its spy does not
// change the next test's counts. `spy_sleep` and `spy_nested` time with the original `setTimeout`,
// which is not counted.
#[wasm_bindgen(inline_js = r#"
export function spy_install() {
    window.__scheduleOriginals ??= { setTimeout: window.setTimeout };
    const spy = { timeouts: 0, posts: 0, setTimeout: window.__scheduleOriginals.setTimeout };
    window.setTimeout = function (...args) {
        spy.timeouts += 1;
        return spy.setTimeout.apply(window, args);
    };
    if (window.scheduler) {
        const postTask = Object.getPrototypeOf(window.scheduler).postTask;
        window.scheduler.postTask = function (...args) {
            spy.posts += 1;
            return postTask.apply(window.scheduler, args);
        };
    }
    return spy;
}
export function spy_remove(spy) {
    window.setTimeout = spy.setTimeout;
    if (window.scheduler) {
        delete window.scheduler.postTask;
    }
}
export function spy_timeouts(spy) { return spy.timeouts; }
export function spy_posts(spy) { return spy.posts; }
export function spy_sleep(spy, ms) {
    return new Promise((resolve) => spy.setTimeout.call(window, resolve, ms));
}
export function spy_nested(spy, depth, callback) {
    return new Promise((resolve) => {
        const step = (n) => {
            if (n === 0) {
                callback();
                resolve();
            } else {
                spy.setTimeout.call(window, () => step(n - 1), 0);
            }
        };
        step(depth);
    });
}
export function spy_timeout(spy, ms, callback) { spy.setTimeout.call(window, callback, ms); }
export function has_scheduler() { return window.scheduler !== undefined; }
"#)]
extern "C" {
    fn spy_install() -> JsValue;
    fn spy_remove(spy: &JsValue);
    fn spy_timeouts(spy: &JsValue) -> u32;
    fn spy_posts(spy: &JsValue) -> u32;
    fn spy_sleep(spy: &JsValue, ms: u32) -> js_sys::Promise;
    fn spy_nested(spy: &JsValue, depth: u32, callback: JsValue) -> js_sys::Promise;
    fn spy_timeout(spy: &JsValue, ms: u32, callback: JsValue);
    fn has_scheduler() -> bool;
}

struct Spy(JsValue);

impl Spy {
    fn install() -> Self {
        Self(spy_install())
    }

    fn timeouts(&self) -> u32 {
        spy_timeouts(&self.0)
    }

    fn posts(&self) -> u32 {
        spy_posts(&self.0)
    }

    async fn sleep(&self, ms: u32) {
        JsFuture::from(spy_sleep(&self.0, ms)).await.unwrap();
    }

    /// Runs `callback` inside a timer nested `depth` deep, then resolves.
    async fn nested(&self, depth: u32, callback: impl FnOnce() + 'static) {
        JsFuture::from(spy_nested(&self.0, depth, Closure::once_into_js(callback))).await.unwrap();
    }
}

impl Drop for Spy {
    fn drop(&mut self) {
        spy_remove(&self.0);
    }
}

fn window() -> web_sys::Window {
    js_sys::global().unchecked_into()
}

/// What ran, in order.
type Log = Rc<RefCell<Vec<&'static str>>>;

fn logging(log: &Log, name: &'static str) -> impl FnMut() + 'static {
    let log = log.clone();
    move || log.borrow_mut().push(name)
}

#[wasm_bindgen_test]
async fn an_expired_wait_is_posted_on_the_channel() {
    let spy = Spy::install();
    let log = Log::default();
    let schedule = Schedule::new_with_duration(
        WaitUntilStrategy::Timeout,
        &window(),
        logging(&log, "wait"),
        Duration::ZERO,
    );
    assert_eq!((spy.timeouts(), spy.posts()), (0, 0));
    spy.sleep(20).await;
    assert_eq!(*log.borrow(), ["wait"]);
    drop(schedule);
}

#[wasm_bindgen_test]
async fn a_positive_wait_uses_a_timeout_even_with_the_scheduler() {
    let spy = Spy::install();
    let log = Log::default();
    let schedule = Schedule::new_with_duration(
        WaitUntilStrategy::Timeout,
        &window(),
        logging(&log, "wait"),
        Duration::from_millis(2),
    );
    assert_eq!((spy.timeouts(), spy.posts()), (1, 0));
    spy.sleep(30).await;
    assert_eq!(*log.borrow(), ["wait"]);
    drop(schedule);
}

#[wasm_bindgen_test]
async fn a_poll_without_its_api_is_posted_on_the_channel() {
    let spy = Spy::install();
    let log = Log::default();
    let schedule = Schedule::new_timeout(window(), logging(&log, "poll"), None);
    assert_eq!(spy.timeouts(), 0);
    spy.sleep(20).await;
    assert_eq!(*log.borrow(), ["poll"]);
    drop(schedule);
}

#[wasm_bindgen_test]
async fn an_expired_wait_in_a_nested_timer_runs_before_a_clamped_timer() {
    let spy = Spy::install();
    let log = Log::default();
    let schedule = Rc::new(RefCell::new(None));
    // Nested more than five deep, a 1 ms timer is clamped to 4 ms; a channel message is not.
    spy.nested(6, {
        let log = log.clone();
        let schedule = schedule.clone();
        let spy = spy.0.clone();
        move || {
            spy_timeout(&spy, 1, Closure::once_into_js(logging(&log, "timer")));
            *schedule.borrow_mut() = Some(Schedule::new_with_duration(
                WaitUntilStrategy::Timeout,
                &window(),
                logging(&log, "wait"),
                Duration::ZERO,
            ));
        }
    })
    .await;
    spy.sleep(30).await;
    assert_eq!(*log.borrow(), ["wait", "timer"]);
}

#[wasm_bindgen_test]
async fn a_dropped_expired_wait_does_not_run() {
    let spy = Spy::install();
    let log = Log::default();
    let schedule = Schedule::new_with_duration(
        WaitUntilStrategy::Timeout,
        &window(),
        logging(&log, "wait"),
        Duration::ZERO,
    );
    drop(schedule);
    spy.sleep(20).await;
    assert!(log.borrow().is_empty());
}

#[wasm_bindgen_test]
async fn the_scheduler_strategy_keeps_post_task() {
    if !has_scheduler() {
        return;
    }
    let spy = Spy::install();
    let log = Log::default();
    let schedule = Schedule::new_with_duration(
        WaitUntilStrategy::Scheduler,
        &window(),
        logging(&log, "wait"),
        Duration::ZERO,
    );
    assert_eq!((spy.timeouts(), spy.posts()), (0, 1));
    spy.sleep(20).await;
    assert_eq!(*log.borrow(), ["wait"]);
    drop(schedule);
}
