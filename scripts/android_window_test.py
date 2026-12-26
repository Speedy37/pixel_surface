#!/usr/bin/env python3
"""Runs tests/window on Android, and compares the screen to the expected image.

    scripts/android_window_test.py              on the device adb is connected to
    scripts/android_window_test.py --emulator 35    in an emulator of this API level

Needs ANDROID_HOME with build-tools, a platform, platform-tools and an NDK, and the Rust target of
the device; the emulator, its system image and KVM for --emulator. The navigation bar must be hidden.
PIXEL_SURFACE_TEST_IMAGES is a folder where to save the images.
"""

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PACKAGE = "pixel_surface.test"
LIBRARY = "libandroid_window_test.so"
TARGETS = {"x86_64": "x86_64-linux-android", "arm64-v8a": "aarch64-linux-android"}


def latest(folder):
    """The folder with the highest version in its name, without the previews."""
    found = [path for path in folder.glob("*") if re.fullmatch(r"(android-)?[\d.]+", path.name)]
    assert found, f"nothing installed in {folder}"
    return max(found, key=lambda path: [int(part) for part in re.findall(r"\d+", path.name)])


def build(sdk, abi, work):
    """Build the app, signed with a key made for it."""
    target = TARGETS[abi]
    # The minimum of the manifest: from 28, the library has relocations that Android 8 ignores.
    linker = latest(sdk / "ndk") / f"toolchains/llvm/prebuilt/linux-x86_64/bin/{target}26-clang"
    env = os.environ | {f"CARGO_TARGET_{target.upper().replace('-', '_')}_LINKER": str(linker)}
    command = ["cargo", "build", "--example", "android_window_test", "--target", target]
    subprocess.run(command, cwd=ROOT, env=env, check=True)
    built = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))

    tools, unsigned, apk = latest(sdk / "build-tools"), work / "unsigned.apk", work / "test.apk"
    subprocess.run(
        [tools / "aapt2", "link", "-o", unsigned, "-I", latest(sdk / "platforms") / "android.jar"]
        + ["--manifest", ROOT / "tests/window/AndroidManifest.xml"],
        check=True,
    )
    with zipfile.ZipFile(unsigned, "a", zipfile.ZIP_DEFLATED) as archive:
        archive.write(built / target / "debug/examples" / LIBRARY, f"lib/{abi}/{LIBRARY}")
    subprocess.run([tools / "zipalign", "4", unsigned, apk], check=True)
    key = work / "test.keystore"
    subprocess.run(
        ["keytool", "-genkeypair", "-keystore", key, "-storepass", "android", "-alias", "test"]
        + ["-keyalg", "RSA", "-dname", "CN=test"],
        check=True,
        stderr=subprocess.DEVNULL,
    )
    sign = [tools / "apksigner", "sign", "--ks", key, "--ks-pass", "pass:android", apk]
    subprocess.run(sign, check=True)
    return apk


class Adb:
    def __init__(self, sdk):
        self.command = [sdk / "platform-tools/adb"]

    def __call__(self, *args, check=True, timeout=60):
        done = subprocess.run([*self.command, *args], stdout=subprocess.PIPE, timeout=timeout)
        assert not check or done.returncode == 0, f"adb {args} failed"
        return done.stdout

    def text(self, *args, **options):
        return self(*args, **options).decode(errors="replace").strip()


def start_emulator(sdk, level, work):
    """Start an emulator with a small screen, without navigation bar, and wait for it."""
    # Everything it writes goes with the folder. Nothing is sent to Google.
    env = os.environ | {"ANDROID_USER_HOME": str(work), "ANDROID_AVD_HOME": str(work / "avd")}
    image = f"system-images/android-{level}/default/x86_64/"
    assert (sdk / image).is_dir(), f"{sdk / image} is not installed"
    avd = work / "avd/test.avd"
    avd.mkdir(parents=True)
    (work / "avd/test.ini").write_text(f"path={avd}\ntarget=android-{level}\n")
    config = {
        "AvdId": "test",
        "abi.type": "x86_64",
        "disk.dataPartition.size": "2G",
        "hw.cpu.arch": "x86_64",
        "hw.cpu.ncore": "2",
        "hw.gpu.enabled": "yes",
        "hw.gpu.mode": "swiftshader",
        "hw.keyboard": "yes",
        "hw.lcd.density": "160",
        "hw.lcd.height": "640",
        "hw.lcd.width": "480",
        "hw.mainKeys": "yes",
        "hw.ramSize": "2048",
        "image.sysdir.1": image,
        "tag.id": "default",
    }
    lines = "".join(f"{key}={value}\n" for key, value in config.items())
    (avd / "config.ini").write_text(lines)
    command = [sdk / "emulator/emulator", "-avd", "test", "-no-metrics"]
    command += ["-crash-report-mode", "disabled", "-no-window", "-no-audio", "-no-boot-anim"]
    command += ["-no-snapshot", "-gpu", "swiftshader", "-camera-back", "none", "-port", "5580"]
    with open(work / "emulator.log", "w") as log:
        return subprocess.Popen(command, env=env, stdout=log, stderr=log)


def wait_for(adb, emulator, expected, *command):
    """Wait for a command of the emulator to print something."""
    deadline = time.monotonic() + 300
    while expected not in adb.text("shell", *command, check=False):
        assert emulator.poll() is None, "the emulator stopped"
        assert time.monotonic() < deadline, f"{command} never printed {expected}"
        time.sleep(2)


def wait_for_boot(adb, emulator, level):
    wait_for(adb, emulator, "1", "getprop", "sys.boot_completed")
    # A window has the focus: the home screen is there.
    wait_for(adb, emulator, "mCurrentFocus=Window{", "dumpsys", "window")
    # No dialog over the window when something else is slow or crashes.
    adb("shell", "settings", "put", "global", "hide_error_dialogs", "1")
    if level >= 30:
        # These versions ignore hw.mainKeys, and the navigation bar covers the window. The home
        # screen draws it, or else the system: without the first, and with gestures instead of
        # buttons and no home handle for the second, nothing is left.
        gestures = "com.android.internal.systemui.navbar.gestural"
        adb("shell", "cmd", "overlay", "enable-exclusive", "--category", gestures)
        wait_for(adb, emulator, f"[x] {gestures}", "cmd", "overlay", "list")
        adb("shell", "cmd", "statusbar", "send-disable-flag", "home", "recents")
        adb("shell", "pm", "disable-user", "--user", "0", "com.android.launcher3")
        # Its bar goes away with it.
        gone = "dumpsys window windows | grep -q ' Taskbar}' || echo gone"
        wait_for(adb, emulator, "gone", gone)


def capture(adb, width, height):
    """The RGB pixels of the top left of the screen."""
    data = adb("exec-out", "screencap")
    screen_width, screen_height = (int.from_bytes(data[at : at + 4], "little") for at in (0, 4))
    assert width <= screen_width and height <= screen_height, "the window is not on the screen"
    # A header, of a size that depends on the version, then RGBA.
    start = len(data) - screen_width * screen_height * 4
    assert 0 < start <= 16, f"unknown screen format: {data[:16]!r}"
    rows = []
    for y in range(height):
        row = data[start + y * screen_width * 4 :][: width * 4]
        rgb = bytearray(width * 3)
        for channel in range(3):
            rgb[channel::3] = row[channel::4]
        rows.append(rgb)
    return b"".join(rows)


def connect(port, deadline):
    """adb accepts before the app listens, then closes: the app sends a line first."""
    while True:
        stream = socket.create_connection(("127.0.0.1", port), timeout=60)
        reader = stream.makefile("rb")
        try:
            if reader.readline() == b"connected\n":
                return stream, reader
        except ConnectionError:
            pass
        stream.close()
        assert time.monotonic() < deadline, "the app does not answer"
        time.sleep(0.5)


def run(adb, level, transparent, images):
    """Whether the app, started with these options, says that it passed."""
    adb("logcat", "-c", check=False)
    adb("shell", "am", "force-stop", PACKAGE)
    port = int(adb.text("forward", "tcp:0", "localabstract:pixel_surface_test"))
    # Without -W: the app only starts its window once connected.
    adb("shell", "am", "start", "-n", f"{PACKAGE}/android.app.NativeActivity")
    stream, reader = connect(port, time.monotonic() + 60)
    try:
        passed = serve(adb, stream, reader, bytes([level, transparent]), images)
    except OSError as error:  # closed, or no message for too long
        print(f"lost the app: {error!r}", flush=True)
        passed = False
    finally:
        stream.close()
    if not passed and images:
        images.mkdir(parents=True, exist_ok=True)
        (images / "whole-screen.png").write_bytes(adb("exec-out", "screencap", "-p"))
    if not passed:
        windows = visible_windows(adb)
        print(windows, flush=True)
        report(windows)
    adb("shell", "am", "force-stop", PACKAGE)
    return passed


def app_log(adb):
    tags = ("RustStdoutStderr", "RustPanic", "AndroidRuntime", "DEBUG")
    return adb.text("logcat", "-d", "-s", *tags, check=False)


def visible_windows(adb):
    """The names and places of the windows on the screen, to know what covers the app."""
    windows = re.split(r"\n  Window #", adb.text("shell", "dumpsys", "window", "windows", check=False))
    lines = []
    for window in windows[1:]:
        if re.search(r"isVisible=true|isOnScreen=true", window):
            frame = re.search(r"\bm?[fF]rame=(\S+)", window)
            lines.append(f"{window.splitlines()[0]} {frame[1] if frame else ''}")
    return "\n".join(["windows on the screen:", *lines])


def stalled(adb, images):
    """The app waits for a buffer that the system never releases: what does the system say?"""
    composer = adb.text("shell", "dumpsys", "SurfaceFlinger", check=False)
    log = adb.text("logcat", "-d", check=False)
    if images:
        images.mkdir(parents=True, exist_ok=True)
        (images / "stalled-SurfaceFlinger.txt").write_text(composer)
        (images / "stalled-logcat.txt").write_text(log)
    about = r"pixel_surface|SurfaceFlinger|HWC|[Hh]wcomposer|[Tt]ransaction|[Ff]ence|BufferQueue"
    layers = [line.strip()[:200] for line in composer.splitlines() if "pixel_surface" in line]
    lines = [line[:200] for line in log.splitlines() if re.search(about, line)]
    message = "\n".join([visible_windows(adb), "composer:", *layers[:8], "log:", *lines[-12:]])
    print(message, flush=True)
    report(message)


def report(error):
    """Show an error on the page of the CI run, as its log needs an account."""
    if "GITHUB_ACTIONS" in os.environ:
        print("::error::" + error[-3000:].replace("%", "%25").replace("\n", "%0A"), flush=True)


def serve(adb, stream, reader, options, images):
    """Answer the app until it ends."""
    stream.sendall(options)
    while True:
        message = reader.readline().decode().split()
        match message:
            case ["capture", width, height]:
                stream.sendall(capture(adb, int(width), int(height)))
            case ["save", name, size]:
                data = reader.read(int(size))
                if images:
                    images.mkdir(parents=True, exist_ok=True)
                    (images / Path(name).name).write_bytes(data)
            case ["stalled"]:
                stalled(adb, images)
            case ["passed"]:
                return True
            case _:
                print(f"the app ended with {message}", flush=True)
                return False


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--emulator", type=int, metavar="API_LEVEL")
    parser.add_argument("--build-only", metavar="ABI", choices=TARGETS)
    options = parser.parse_args()
    sdk = Path(os.environ["ANDROID_HOME"])
    images = os.environ.get("PIXEL_SURFACE_TEST_IMAGES")
    work, emulator, passed = Path(tempfile.mkdtemp()), None, False
    adb = Adb(sdk)
    try:
        if options.build_only:
            print(build(sdk, options.build_only, work).stat().st_size, "bytes")
            return 0
        if options.emulator:
            adb.command += ["-s", "emulator-5580"]
            emulator = start_emulator(sdk, options.emulator, work)
            apk = build(sdk, "x86_64", work)
            wait_for_boot(adb, emulator, options.emulator)
        else:
            apk = build(sdk, adb.text("shell", "getprop", "ro.product.cpu.abi"), work)
        level = int(adb.text("shell", "getprop", "ro.build.version.sdk"))
        adb("shell", "input", "keyevent", "KEYCODE_WAKEUP")
        adb("shell", "wm", "dismiss-keyguard")
        adb("install", "-r", apk, timeout=180)
        passed = True
        for name, transparent in (("opaque", 0), ("transparent", 1)):
            print(f"== API {level}, {name}", flush=True)
            folder = images and Path(images) / f"android-{level}-{name}"
            passed &= run(adb, level, transparent, folder)
            log = app_log(adb)
            print(log, flush=True)
            if not passed:
                report(log)
    except BaseException as error:
        report(repr(error))
        if emulator:
            print((work / "emulator.log").read_text()[-4000:], flush=True)
            if emulator.poll() is None:
                log = app_log(adb)
                print(log, flush=True)
                report(log)
        raise
    finally:
        if emulator:
            adb("emu", "kill", check=False)
            try:
                emulator.wait(30)
            except subprocess.TimeoutExpired:
                emulator.kill()
        shutil.rmtree(work, ignore_errors=True)
    print("passed" if passed else "failed")
    return 0 if passed else 1


sys.exit(main())
