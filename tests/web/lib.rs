//! The window test in a page, `index.html`: `scripts/web_window_test.py` calls it step by step, as
//! the browser only shows the canvas between two steps.

#![cfg(target_family = "wasm")]

use std::{
    cell::RefCell,
    pin::Pin,
    task::{Context, Waker},
};

use wasm_bindgen::prelude::wasm_bindgen;

/// Nothing prints in a page.
macro_rules! println {
    ($($arguments:tt)*) => {
        crate::test_send("log", &format!($($arguments)*), &[])
    };
}

#[path = "../window/save.rs"]
mod save;
#[path = "../window/script.rs"]
mod script;
mod system;

#[wasm_bindgen]
extern "C" {
    /// Defined by the page: a message for the computer that runs the test.
    #[wasm_bindgen(js_name = testSend)]
    fn test_send(kind: &str, text: &str, data: &[u8]);
}

thread_local! {
    static TEST: RefCell<Option<Pin<Box<dyn Future<Output = ()>>>>> = const { RefCell::new(None) };
}

/// Start the test on the canvas of the page, given to the surface as a `canvas`, by its `id`, or
/// `offscreen`.
#[wasm_bindgen]
pub fn start(handle: &str) {
    std::panic::set_hook(Box::new(|info| {
        test_send("failed", &info.to_string(), &[]);
    }));
    let test = script::run(
        system::System,
        system::Window::new(handle),
        pixel_surface::Alpha::Opaque,
        false,
    );
    TEST.set(Some(Box::pin(test)));
}

/// Continue until the next capture, giving the pixels of the one asked by the previous step.
#[wasm_bindgen]
pub fn step(shown: Option<Vec<u8>>) {
    system::SHOWN.set(shown);
    let mut test = TEST.take().expect("a test that goes on");
    let mut context = Context::from_waker(Waker::noop());
    if test.as_mut().poll(&mut context).is_ready() {
        test_send("passed", "", &[]);
    } else {
        TEST.set(Some(test));
    }
}
