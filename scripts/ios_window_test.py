#!/usr/bin/env python3
"""Runs tests/window in the iOS simulator, and compares its screen to the expected image.

    scripts/ios_window_test.py

Needs a Mac with Xcode and an iOS simulator runtime, and the Rust target aarch64-apple-ios-sim
(x86_64-apple-ios on an Intel Mac). It creates a simulator, deleted at the end.
PIXEL_SURFACE_TEST_IMAGES is a folder where to save the images.
"""

import json
import os
import platform
import plistlib
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tests/window"))
sys.dont_write_bytecode = True
import png  # noqa: E402

BUNDLE = "pixel-surface.test"
EXAMPLE = "ios_window_test"
MINIMUM_IOS = "15.0"
SRGB = "/System/Library/ColorSync/Profiles/sRGB Profile.icc"


def build(work):
    """Build the app. The simulator needs no signature but the one of the linker."""
    target = "aarch64-apple-ios-sim" if platform.machine() == "arm64" else "x86_64-apple-ios"
    env = os.environ | {"IPHONEOS_DEPLOYMENT_TARGET": MINIMUM_IOS}
    command = ["cargo", "build", "--example", EXAMPLE, "--target", target]
    subprocess.run(command, cwd=ROOT, env=env, check=True)
    built = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    app = work / "test.app"
    app.mkdir()
    shutil.copy(built / target / "debug/examples" / EXAMPLE, app)
    info = {
        "CFBundleExecutable": EXAMPLE,
        "CFBundleIdentifier": BUNDLE,
        "CFBundleName": "pixel_surface test",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": "1.0",
        "CFBundleVersion": "1",
        "CFBundleSupportedPlatforms": ["iPhoneSimulator"],
        "LSRequiresIPhoneOS": True,
        "MinimumOSVersion": MINIMUM_IOS,
        "UIDeviceFamily": [1],
        # Without it, the app gets the size of an old iPhone, and the system stretches it.
        "UILaunchScreen": {},
        "UIStatusBarHidden": True,
        "UISupportedInterfaceOrientations": ["UIInterfaceOrientationPortrait"],
    }
    (app / "Info.plist").write_bytes(plistlib.dumps(info))
    return app


def simctl(*args, timeout=120, check=True, env=None):
    command = ["xcrun", "simctl", *args]
    done = subprocess.run(command, stdout=subprocess.PIPE, timeout=timeout, env=env)
    assert not check or done.returncode == 0, f"simctl {args[0]} failed"
    return done.stdout.decode(errors="replace").strip()


def create_simulator():
    """An iPhone of the most recent iOS, with a small screen if possible."""
    runtimes = json.loads(simctl("list", "-j", "runtimes"))["runtimes"]
    runtimes = [each for each in runtimes if each["isAvailable"] and each["platform"] == "iOS"]
    assert runtimes, "no iOS simulator runtime is installed"
    runtime = max(runtimes, key=lambda each: [int(part) for part in each["version"].split(".")])
    phones = [each for each in runtime["supportedDeviceTypes"] if "iPhone" in each["name"]]
    phone = next((each for each in phones if "iPhone SE" in each["name"]), phones[0])
    print(f"{phone['name']}, iOS {runtime['version']}", flush=True)
    name = "pixel_surface test"
    return simctl("create", name, phone["identifier"], runtime["identifier"])


class Screen:
    def __init__(self, simulator, work):
        self.simulator, self.file = simulator, work / "screen.png"
        self.described = False

    def capture(self):
        """The screen as a PNG file with sRGB colors."""
        self.file.unlink(missing_ok=True)
        subprocess.run(
            ["xcrun", "simctl", "io", self.simulator, "screenshot", "--type=png"]
            + ["--mask=ignored", self.file],
            check=True,
            timeout=100,
            stderr=subprocess.DEVNULL,
        )
        if not self.described:
            command = ["sips", "--getProperty", "all", self.file]
            print(subprocess.run(command, stdout=subprocess.PIPE).stdout.decode(), flush=True)
            self.described = True
        command = ["sips", "--matchTo", SRGB, self.file]
        subprocess.run(command, check=True, timeout=60, stdout=subprocess.DEVNULL)
        return self.file.read_bytes()


def settle(screen):
    """Wait for the simulator to be done with its first start: it can be too busy to answer."""
    start = time.monotonic()
    quick = 0
    while quick < 3:
        before = time.monotonic()
        try:
            screen.capture()
        except (subprocess.TimeoutExpired, subprocess.CalledProcessError) as error:
            print(f"no screenshot: {error!r}", flush=True)
        else:
            quick = quick + 1 if time.monotonic() - before < 5 else 0
        now = time.monotonic()
        print(f"tried a screenshot: {now - before:.1f} s, {now - start:.0f} s after the start", flush=True)
        if now - start > 480:
            print("the simulator is still slow, trying anyway", flush=True)
            return
        time.sleep(2)


def run(simulator, screen, transparent, images):
    """Whether the app, started with these options, says that it passed."""
    with socket.create_server(("127.0.0.1", 0)) as server:
        server.settimeout(120)
        env = os.environ | {
            "SIMCTL_CHILD_PIXEL_SURFACE_TEST_PORT": str(server.getsockname()[1]),
            "SIMCTL_CHILD_PIXEL_SURFACE_TEST_TRANSPARENT": str(transparent),
        }
        simctl("launch", "--terminate-running-process", simulator, BUNDLE, env=env)
        stream, _ = server.accept()
    lines = []
    with stream:
        stream.settimeout(120)
        try:
            passed = serve(screen, stream, images, lines)
        except OSError as error:  # closed, or no message for too long
            lines.append(f"lost the app: {error!r}")
            passed = False
    if not passed:
        report("\n".join(lines[-20:]))
        if images:
            images.mkdir(parents=True, exist_ok=True)
            (images / "whole-screen.png").write_bytes(screen.capture())
    simctl("terminate", simulator, BUNDLE, check=False)
    return passed


def serve(screen, stream, images, lines):
    """Answer the app until it ends."""
    reader = stream.makefile("rb")
    deadline = time.monotonic() + 600
    while time.monotonic() < deadline:
        kind, _, text = reader.readline().decode(errors="replace").rstrip("\n").partition(" ")
        if kind == "log":
            print(text, flush=True)
            lines.append(text)
        elif kind == "capture":
            width, height = map(int, text.split())
            stream.sendall(png.crop(screen.capture(), width, height, False))
        elif kind == "save":
            name, size = text.split()
            data = reader.read(int(size))
            if images:
                images.mkdir(parents=True, exist_ok=True)
                (images / Path(name).name).write_bytes(data)
        elif kind == "passed":
            return True
        else:
            lines.append(f"the app ended with {kind!r}")
            return False
    lines.append("the test does not end")
    return False


def report(error):
    print(error, flush=True)
    if "GITHUB_ACTIONS" in os.environ:  # on the page of the run, as its log needs an account
        print("::error::" + error[-3000:].replace("%", "%25").replace("\n", "%0A"), flush=True)


def main():
    images = os.environ.get("PIXEL_SURFACE_TEST_IMAGES")
    simulator, passed = None, False
    with tempfile.TemporaryDirectory() as work:
        work = Path(work)
        try:
            app = build(work)
            simulator = create_simulator()
            simctl("bootstatus", simulator, "-b", timeout=600)
            simctl("install", simulator, app)
            screen = Screen(simulator, work)
            settle(screen)
            passed = True
            for name, transparent in (("opaque", 0), ("transparent", 1)):
                print(f"== {name}", flush=True)
                folder = images and Path(images) / f"ios-{name}"
                passed &= run(simulator, screen, transparent, folder)
        except Exception as error:
            passed = False
            traceback.print_exc()
            report(repr(error))
            if simulator:
                command = ["spawn", simulator, "log", "show", "--last", "3m", "--style", "compact"]
                command += ["--predicate", f'process == "{EXAMPLE}" OR eventMessage CONTAINS "{BUNDLE}"']
                report(simctl(*command, check=False)[-3000:])
        finally:
            if simulator:
                simctl("shutdown", simulator, check=False)
                simctl("delete", simulator, check=False)
    print("passed" if passed else "failed")
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
