#!/usr/bin/env python3
"""Runs tests/web in browsers without a window, and compares their screenshots to the expected image.

    scripts/web_window_test.py [chrome] [firefox]    both by default

Needs the browsers, chromedriver and geckodriver (in PATH, or in the folders CHROMEWEBDRIVER and
GECKOWEBDRIVER), and the Rust target wasm32-unknown-unknown.
PIXEL_SURFACE_TEST_IMAGES is a folder where to save the images, in one folder for each run.
"""

import argparse
import base64
import http.server
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tests/window"))
sys.dont_write_bytecode = True
import png  # noqa: E402

TYPES = {".html": "text/html", ".js": "text/javascript", ".wasm": "application/wasm"}
# How the canvas is given to the surface.
HANDLES = ["canvas", "id", "offscreen"]
STEP = "const done = arguments[1]; testStep(arguments[0]).then(done, e => done([['failed', `${e}`]]))"

CHROME = {
    "browserName": "chrome",
    "goog:chromeOptions": {
        "args": ["--headless=new", "--window-size=500,500", "--force-device-scale-factor=1"]
        + ["--force-color-profile=srgb", "--disable-background-networking", "--no-first-run"]
    },
}
FIREFOX = {
    "browserName": "firefox",
    "moz:firefoxOptions": {
        "args": ["-headless", "--width=500", "--height=500"],
        "prefs": {
            "datareporting.healthreport.uploadEnabled": False,
            "datareporting.policy.dataSubmissionEnabled": False,
            "gfx.color_management.mode": 0,
            "layout.css.devPixelsPerPx": "1.0",
        },
    },
}
BROWSERS = {
    "chrome": ("chromedriver", "CHROMEWEBDRIVER", CHROME),
    "firefox": ("geckodriver", "GECKOWEBDRIVER", FIREFOX),
}


def build(pages):
    """Write the page, the module and its JavaScript."""
    crate, target = ROOT / "tests/web", ROOT / "target/web"
    cargo = ["cargo", "build", "--locked", "--target-dir", target]
    wasm = "wasm32-unknown-unknown"
    subprocess.run([*cargo, "--lib", "--target", wasm], cwd=crate, check=True)
    subprocess.run([*cargo, "--bin", "bindgen"], cwd=crate, check=True)
    module = target / wasm / "debug/pixel_surface_web_test.wasm"
    subprocess.run([target / "debug/bindgen", module, pages], check=True)
    shutil.copy(crate / "index.html", pages)


class Server(http.server.ThreadingHTTPServer):
    """Serves the page, and the pixels of the last capture to it. Keeps the images it sends."""

    daemon_threads = True

    def __init__(self, pages):
        super().__init__(("127.0.0.1", 0), Handler)
        self.pages, self.pixels, self.images = pages, b"", None
        threading.Thread(target=self.serve_forever, daemon=True).start()


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        name = self.path.strip("/") or "index.html"
        file = self.server.pages / Path(name).name
        if name == "pixels":
            self.answer(200, "application/octet-stream", self.server.pixels)
        elif file.is_file():
            self.answer(200, TYPES.get(file.suffix, "text/plain"), file.read_bytes())
        else:
            self.answer(404, "text/plain", b"")

    def do_POST(self):
        data = self.rfile.read(int(self.headers["Content-Length"]))
        if self.server.images:
            self.server.images.mkdir(parents=True, exist_ok=True)
            (self.server.images / Path(self.path).name).write_bytes(data)
        self.answer(200, "text/plain", b"")

    def answer(self, status, kind, data):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_):
        pass


class Browser:
    """A session of a browser, through the WebDriver protocol."""

    def __init__(self, name, log):
        driver, folder, capabilities = BROWSERS[name]
        program = shutil.which(driver, path=os.environ.get(folder)) or shutil.which(driver)
        assert program, f"{driver} is not installed"
        with socket.create_server(("127.0.0.1", 0)) as free:
            port = free.getsockname()[1]
        self.url = f"http://127.0.0.1:{port}"
        self.driver = subprocess.Popen([program, f"--port={port}"], stdout=log, stderr=log)
        self.session = None
        try:
            self.wait_for_driver()
            session = self.call("POST", "/session", {"capabilities": {"alwaysMatch": capabilities}})
            self.session = f"/session/{session['sessionId']}"
            self.call("POST", f"{self.session}/timeouts", {"script": 60_000})
            print(f"{name} {session['capabilities']['browserVersion']}", flush=True)
        except BaseException:
            self.close()
            raise

    def wait_for_driver(self):
        deadline = time.monotonic() + 20
        while True:
            try:
                if self.call("GET", "/status")["ready"]:
                    return
            except OSError:
                pass
            assert self.driver.poll() is None, "the driver stopped"
            assert time.monotonic() < deadline, "the driver does not answer"
            time.sleep(0.1)

    def call(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        headers = {"Content-Type": "application/json"}
        request = urllib.request.Request(self.url + path, data, headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=90) as response:
                return json.load(response)["value"]
        except urllib.error.HTTPError as error:
            message = error.read().decode(errors="replace")[:1000]
            raise RuntimeError(f"{method} {path}: {message}") from None

    def open(self, url):
        self.call("POST", f"{self.session}/url", {"url": url})
        deadline = time.monotonic() + 20
        while not self.run("sync", "return globalThis.testReady === true"):
            assert time.monotonic() < deadline, "the page does not load"
            time.sleep(0.1)

    def run(self, kind, script, *args):
        return self.call("POST", f"{self.session}/execute/{kind}", {"script": script, "args": args})

    def screenshot(self):
        return base64.b64decode(self.call("GET", f"{self.session}/screenshot"))

    def close(self):
        try:
            if self.session:
                self.call("DELETE", self.session)
        finally:
            self.driver.terminate()
            try:
                self.driver.wait(10)
            except subprocess.TimeoutExpired:
                self.driver.kill()


def run(browser, server, handle):
    """Whether the page says that the test passed."""
    browser.open(f"http://127.0.0.1:{server.server_port}/")
    argument = handle
    deadline = time.monotonic() + 300
    while time.monotonic() < deadline:
        messages = browser.run("async", STEP, argument)
        argument, captured = None, False
        for kind, text in messages:
            if kind == "log":
                print(text, flush=True)
            elif kind == "capture":
                width, height = map(int, text.split())
                server.pixels = png.crop(browser.screenshot(), width, height, False)
                captured = True
            elif kind == "failed":
                report(text)
                return False
            elif kind == "passed":
                return True
        assert captured, f"the page asks for nothing: {messages}"
    report("the test does not end")
    return False


def report(error):
    print(error, flush=True)
    if "GITHUB_ACTIONS" in os.environ:  # on the page of the run, as its log needs an account
        print("::error::" + error[-3000:].replace("%", "%25").replace("\n", "%0A"), flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("browsers", nargs="*", metavar="BROWSER", help="chrome or firefox")
    names = parser.parse_args().browsers or list(BROWSERS)
    if unknown := set(names) - set(BROWSERS):
        parser.error(f"unknown browser: {', '.join(unknown)}")
    images = os.environ.get("PIXEL_SURFACE_TEST_IMAGES")
    failed = []
    with tempfile.TemporaryDirectory() as work:
        pages = Path(work) / "pages"
        build(pages)
        server = Server(pages)
        for name in names:
            log_path = Path(work) / f"{name}.log"
            browser = None
            try:
                with open(log_path, "w") as log:
                    browser = Browser(name, log)
                for handle in HANDLES:
                    print(f"== {name}, {handle}", flush=True)
                    server.images = images and Path(images) / f"{name}-{handle}"
                    if not run(browser, server, handle):
                        failed.append(f"{name} {handle}")
            except Exception as error:
                failed.append(name)
                traceback.print_exc()
                report(f"{name}: {error!r}")
                print(log_path.read_text(errors="replace")[-4000:], flush=True)
            finally:
                if browser:
                    browser.close()
        server.shutdown()
    print(f"failed: {', '.join(failed)}" if failed else "passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
