"""Run a debug N2K process on a private, never activated Windows desktop."""

import ctypes as C
from ctypes import wintypes as W
import json
import msvcrt
import os
from pathlib import Path
import re
import secrets
import subprocess
import time


class Startup(C.Structure):
    _fields_ = [
        ("size", W.DWORD), ("reserved", W.LPWSTR), ("desktop", W.LPWSTR),
        ("title", W.LPWSTR), ("geometry", W.DWORD * 7), ("flags", W.DWORD),
        ("show", W.WORD), ("reserved2", W.WORD), ("reserved3", W.LPVOID),
        ("stdin", W.HANDLE), ("stdout", W.HANDLE), ("stderr", W.HANDLE),
        ("attributes", W.LPVOID),
    ]


class Process(C.Structure):
    _fields_ = [("process", W.HANDLE), ("thread", W.HANDLE),
                ("pid", W.DWORD), ("tid", W.DWORD)]


def bind(library, name, result, *args):
    function = getattr(library, name)
    function.restype, function.argtypes = result, args
    return function


def checked(value):
    if not value:
        raise C.WinError(C.get_last_error())
    return value


K = C.WinDLL("kernel32", use_last_error=True)
U = C.WinDLL("user32", use_last_error=True)
H, D, P, S, B = W.HANDLE, W.DWORD, W.LPVOID, W.LPCWSTR, W.BOOL
callback = C.WINFUNCTYPE(B, H, W.LPARAM)
create_desktop = bind(U, "CreateDesktopW", H, S, S, P, D, D, P)
close_desktop = bind(U, "CloseDesktop", B, H)
current_thread = bind(K, "GetCurrentThreadId", D)
get_desktop = bind(U, "GetThreadDesktop", H, D)
set_desktop = bind(U, "SetThreadDesktop", B, H)
enum_windows = bind(U, "EnumDesktopWindows", B, H, callback, W.LPARAM)
window_pid = bind(U, "GetWindowThreadProcessId", D, H, P)
class_name = bind(U, "GetClassNameW", C.c_int, H, W.LPWSTR, C.c_int)
visible = bind(U, "IsWindowVisible", B, H)
post = bind(U, "PostMessageW", B, H, D, W.WPARAM, W.LPARAM)
enum_children = bind(U, "EnumChildWindows", B, H, callback, W.LPARAM)
control_id = bind(U, "GetDlgCtrlID", C.c_int, H)
send_timeout = bind(U, "SendMessageTimeoutW", C.c_ssize_t, H, D, W.WPARAM, P, D, D, P)
init_attrs = bind(K, "InitializeProcThreadAttributeList", B, P, D, D, P)
set_attr = bind(K, "UpdateProcThreadAttribute", B, P, D, C.c_size_t, P, C.c_size_t, P, P)
free_attrs = bind(K, "DeleteProcThreadAttributeList", None, P)
create_process = bind(K, "CreateProcessW", B, S, W.LPWSTR, P, P, B, D, P, S, P, P)
exit_code = bind(K, "GetExitCodeProcess", B, H, P)
wait = bind(K, "WaitForSingleObject", D, H, D)
terminate = bind(K, "TerminateProcess", B, H, D)
close_handle = bind(K, "CloseHandle", B, H)
TIMEOUT = 258


def spawn(exe, directory, desktop, port, logfile, emulator=False):
    temp = str(directory / "tmp")
    env = {k: v for k, v in os.environ.items()
           if not k.upper().startswith(("WEBVIEW2_", "N2K_", "DIOXUS_"))}
    env.update(
        N2K_TEST_DIR=str(directory / "state"), N2K_TEST_PORT=str(port),
        TEMP=temp, TMP=temp, DIOXUS_SESSION_CACHE_DIR=temp,
        WEBVIEW2_USER_DATA_FOLDER=str(directory / "state" / "WebView"),
        WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=(
            "--remote-debugging-address=127.0.0.1 --remote-debugging-port=0 "
            "--disable-background-networking --disable-renderer-backgrounding "
            "--disable-background-timer-throttling --disable-backgrounding-occluded-windows "
            "--disable-extensions"
        ),
    )
    if emulator:
        env["N2K_EMULATOR"] = "1"
    block = C.create_unicode_buffer("".join(
        f"{k}={v}\0" for k, v in sorted(env.items(), key=lambda pair: pair[0].upper())
    ) + "\0")
    start = Startup(size=C.sizeof(Startup), desktop=desktop, flags=0x100)
    child = Process()
    with open(os.devnull, "rb") as devnull, (directory / logfile).open("ab") as log:
        start.stdin = msvcrt.get_osfhandle(devnull.fileno())
        start.stdout = start.stderr = msvcrt.get_osfhandle(log.fileno())
        # Only pass the two test handles. Never inherit an interactive shell's
        # pipe or keep a caller's pipeline alive after the runner returns.
        handles = (H * 2)(start.stdin, start.stdout)
        for handle in handles:
            os.set_handle_inheritable(handle, True)
        size = C.c_size_t()
        init_attrs(None, 1, 0, C.byref(size))
        attrs = C.create_string_buffer(size.value)
        checked(init_attrs(attrs, 1, 0, C.byref(size)))
        try:
            checked(set_attr(attrs, 0, 0x20002, handles, C.sizeof(handles), None, None))
            start.attributes = C.addressof(attrs)
            # CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT
            checked(create_process(str(exe), C.create_unicode_buffer(f'"{exe}"'), None,
                                   None, True, 0x08080400, block, str(directory),
                                   C.byref(start), C.byref(child)))
        finally:
            free_attrs(attrs)
    close_handle(child.thread)
    return child


class Desktop:
    """Only operates on window handles belonging to this test's own child."""

    def __init__(self, workspace, name):
        self.exe = workspace.parent.parent / "debug" / "n2k.exe"
        self.directory = workspace / name
        (self.directory / "tmp").mkdir(parents=True)
        (self.directory / "state").mkdir()
        self.desktop = "N2K-QA-" + secrets.token_hex(12)
        self.handle = checked(create_desktop(self.desktop, None, None, 0, 0x1FF, None))
        self.child = self.marker = None

    def windows(self):
        found = {}

        @callback
        def visit(hwnd, _):
            pid = D()
            window_pid(hwnd, C.byref(pid))
            if pid.value == self.child.pid:
                buf = C.create_unicode_buffer(256)
                class_name(hwnd, buf, len(buf))
                found[buf.value] = hwnd
            return True

        enum_windows(self.handle, visit, 0)
        return found

    def running(self):
        return self.child is not None and wait(self.child.process, 0) == TIMEOUT

    def start(self, port, *, emulator=False):
        assert self.child is None
        self.port = port
        self.child = spawn(self.exe, self.directory, self.desktop, port, "app.log", emulator=emulator)
        webview = self.directory / "state" / "WebView"
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline and self.running():
            for path in (webview / "EBWebView", webview):
                marker = path / "DevToolsActivePort"
                if marker.is_file() and marker.resolve() == marker:
                    lines = marker.read_text(encoding="ascii").splitlines()
                    if (len(lines) == 2 and lines[0].isdigit() and 1024 < int(lines[0]) < 65536
                            and re.fullmatch(r"/devtools/browser/[a-f0-9-]{36}", lines[1])
                            and lines != self.marker and "tray_icon_app" in self.windows()):
                        self.marker = lines
                        return
            time.sleep(0.1)
        raise RuntimeError(f"Test WebView or tray did not start. See {self.directory / 'app.log'}")

    def ui(self, action, *args):
        assert self.running() and self.marker
        result = subprocess.run(
            ["node", str(Path(__file__).with_name("webview.mjs").resolve())],
            cwd=self.directory, text=True, encoding="utf-8",
            input=json.dumps([self.marker, action, *args]), capture_output=True,
            creationflags=subprocess.CREATE_NO_WINDOW, timeout=18,
        )
        if result.returncode:
            raise RuntimeError(f"{self.directory.name} {action} failed\n{result.stderr}")
        return json.loads(result.stdout)

    def command(self, action):
        assert self.running()
        # tray-icon 0.21 uses muda 0.17. Its first menu starts with id 1000.
        # The private desktop has no Explorer. Exercise real menu commands
        # through WM_COMMAND, without clicking the user's notification area.
        commands = {"show": 1000, "hide": 1001, "exit": 1003}
        previous = checked(get_desktop(current_thread()))
        checked(set_desktop(self.handle))
        try:
            windows = self.windows()
            if action == "close":
                checked(post(windows["Window Class"], 0x10, 0, 0))
            else:
                checked(post(windows["tray_icon_app"], 0x111, commands[action], 0))
        finally:
            checked(set_desktop(previous))

    def expect_window(self, shown):
        deadline = time.monotonic() + 5
        while self.running() and time.monotonic() < deadline:
            hwnd = self.windows().get("Window Class")
            if hwnd and bool(visible(hwnd)) == shown:
                return
            time.sleep(0.1)
        raise AssertionError(f"Unexpected window state for {self.directory.name}")

    def expect_icons(self):
        """Tao sets the title bar and taskbar icons separately on Windows."""
        assert self.running()
        previous = checked(get_desktop(current_thread()))
        checked(set_desktop(self.handle))
        try:
            hwnd = self.windows()["Window Class"]
            for kind, label in enumerate(("ICON_SMALL", "ICON_BIG")):
                handle = C.c_size_t()
                checked(send_timeout(hwnd, 0x007F, kind, None, 2, 3500, C.byref(handle)))
                assert handle.value, f"WM_GETICON returned no {label}"
        finally:
            checked(set_desktop(previous))

    def pick(self, path=None):
        """Use the app's own common dialog. Never move the real input cursor."""
        assert self.running()
        previous = checked(get_desktop(current_thread()))
        checked(set_desktop(self.handle))
        try:
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                dialog = self.windows().get("#32770")
                if not dialog or not visible(dialog):
                    time.sleep(0.1)
                    continue
                edits, buttons = [], {}

                @callback
                def visit(hwnd, _):
                    buf = C.create_unicode_buffer(128)
                    class_name(hwnd, buf, len(buf))
                    ident = control_id(hwnd)
                    if visible(hwnd):
                        if buf.value == "Edit" and ident in (1152, 1148, 1001):
                            edits.append(hwnd)
                        elif buf.value == "Button" and ident in (1, 2):
                            buttons[ident] = hwnd
                    return True

                enum_children(dialog, visit, 0)
                if len(edits) == 1 and len(buttons) == 2:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError("File dialog did not become ready")
            if path is not None:
                target = path.resolve(strict=True)
                assert target.is_relative_to((self.directory / "files").resolve())
                text = C.create_unicode_buffer(str(target))
                result = C.c_size_t()
                checked(send_timeout(edits[0], 0x0C, 0, C.cast(text, P), 2, 3500, C.byref(result)))
                checked(result.value)
            checked(post(buttons[1 if path else 2], 0xF5, 0, 0))
        finally:
            checked(set_desktop(previous))

    def restore(self):
        extra = spawn(self.exe, self.directory, self.desktop, self.port, "duplicate.log")
        try:
            if wait(extra.process, 8000) == TIMEOUT:
                checked(terminate(extra.process, 1))
                raise AssertionError("Second instance did not exit")
            code = D()
            checked(exit_code(extra.process, C.byref(code)))
            assert code.value == 0, code.value
        finally:
            close_handle(extra.process)
        self.expect_window(True)

    def stop(self):
        if self.child is None:
            return
        try:
            if self.running():
                self.command("exit" if "tray_icon_app" in self.windows() else "close")
            assert wait(self.child.process, 4000) == 0, "N2K failed to exit"
            code = D()
            checked(exit_code(self.child.process, C.byref(code)))
            assert code.value == 0, code.value
        finally:
            # No process search or PID reuse. This handle was returned by our
            # own CreateProcessW and is closed immediately after cleanup.
            if self.running():
                checked(terminate(self.child.process, 1))
                wait(self.child.process, 2000)
            close_handle(self.child.process)
            self.child = None

    def dispose(self):
        try:
            self.stop()
        finally:
            close_desktop(self.handle)
