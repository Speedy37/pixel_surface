//! `bindgen WASM FOLDER`: writes the module and its JavaScript, `web_test.js`, for a page.
//! What the command line of wasm-bindgen does, without what it needs to run tests.

#[cfg(not(target_family = "wasm"))]
fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let mut next = || arguments.next().expect("bindgen WASM FOLDER");
    wasm_bindgen_cli_support::Bindgen::new()
        .input_path(next())
        .out_name("web_test")
        .web(true)
        .unwrap()
        .typescript(false)
        .generate(next())
        .unwrap();
}

#[cfg(target_family = "wasm")]
fn main() {}
