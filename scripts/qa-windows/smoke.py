"""Verify N2K through independent, isolated Windows UI instances."""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import re
import secrets
import shutil
import socket
import sys
import tempfile
import time

if sys.platform != "win32" or not __debug__:
    raise SystemExit("Run with Python on Windows without -O")
sys.dont_write_bytecode = True
from desktop import Desktop


def workspace():
    target = Path(__file__).resolve().parents[2] / "target"
    output = target / "qa-windows"
    if output.resolve() != output:
        raise RuntimeError("QA output must be inside the workspace")
    output.mkdir(exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix="run-", dir=output))
    executable = directory / "n2k.exe"
    shutil.copyfile(target / "debug" / "n2k.exe", executable)
    data = executable.read_bytes()
    if not all(flag in data for flag in (b"N2K_TEST_DIR", b"N2K_TEST_PORT")):
        raise RuntimeError("Rebuild the debug version with test isolation enabled")
    print(f"QA directory: {directory}", flush=True)
    return directory


def test_port():
    for _ in range(128):
        port = 24000 + secrets.randbelow(20000)
        try:
            with socket.socket() as tcp, socket.socket(type=socket.SOCK_DGRAM) as udp:
                tcp.bind(("127.0.0.1", port))
                udp.bind(("0.0.0.0", port))
                return port
        except OSError:
            continue
    raise RuntimeError("No free TCP/UDP test port")


class Device(Desktop):
    def __init__(self, stack, directory, name, extra_targets=False):
        super().__init__(directory, name)
        stack.callback(self.dispose)
        files = self.directory / "files"
        files.mkdir()
        self.docs = files / "作業資料"
        self.docs.mkdir()
        (self.docs / "下書き").mkdir()
        (self.docs / "下書き" / f"{name}.txt").write_text(name, encoding="utf-8")
        (self.docs / f"{name}.bin").write_bytes(bytes(range(256)) * 1024)
        if extra_targets:
            (files / "写真と動画").mkdir()
            (files / "研究ノート.md").write_text("QA", encoding="utf-8")
        # Seed only local targets. Both saved peer IDs and grants must be
        # produced by the real N2K pairing dialogs.
        targets = []
        for root in sorted(files.iterdir()):
            profile = dict(root=str(root), tree_uri=None, direction="Both",
                           link="Lan", address="", port=38765)
            scope = dict(resolved="\\\\?\\" + str(root.resolve()), directory=root.is_dir())
            targets.append(dict(id=secrets.token_hex(16), profile=profile,
                                scope=scope, enabled=True, devices=[]))
        settings = dict(name="QA-" + name.upper(), targets=targets, theme="auto",
                        resident=True, interval=10, wifi_only=False, history=[])
        self.settings = self.directory / "state" / "settings.json"
        self.settings.write_text(json.dumps(settings), encoding="utf-8")

    def click(self, *labels):
        for label in labels:
            self.ui("click", label)

    def hide(self):
        self.command("close")
        self.expect_window(False)

    def bindings(self):
        targets = json.loads(self.settings.read_text(encoding="utf-8"))["targets"]
        return next(t["devices"] for t in targets if t["profile"]["root"] == str(self.docs))


def expect_copies(source, destination, names, timeout=45):
    expected = {name: (source.docs / name).read_bytes() for name in names}
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for name, data in expected.items():
            copied = destination.docs / name
            if not copied.is_file() or copied.read_bytes() != data:
                break
        else:
            return
        time.sleep(0.25)
    raise AssertionError(f"Missing or different sync data under {destination.docs}")


def enroll(host, guest, check_qr=False):
    host.click("作業資料", "機器を追加")
    if check_qr:
        host.click("QR コードを表示")
        assert host.ui("qr")
        host.click("キャンセル", "機器を追加")
    host.click("PC とコード", "コードを表示")
    code = host.ui("code")
    assert re.fullmatch("[A-Z0-9]{4}", code)
    guest.click("作業資料", "機器を追加", "PC とコード", "接続する")
    guest.ui("enter", code)
    for src, dst in [(host, guest), (guest, host)]:
        name = src.directory.name
        expect_copies(src, dst, [f"{name}.bin", f"下書き/{name}.txt"])
    print("Code registration and two-way file verification passed", flush=True)


def smoke(a, b):
    port = test_port()
    a.start(port)
    b.start(port)
    home = a.ui("home")
    assert home["targets"] == 3 and home["bottom"] < 2 and home["theme"] == "auto", home
    a.ui("shot", "targets")
    enroll(a, b, check_qr=True)
    a.ui("shot", "paired")
    a.hide()
    b.hide()
    item = "automatic.txt"
    (a.docs / item).write_text("Hidden", encoding="utf-8")
    expect_copies(a, b, [item])
    a.restore()
    b.restore()
    a.command("hide")
    a.expect_window(False)
    a.command("show")
    a.expect_window(True)
    for label, filename in [("機器", "devices"), ("履歴", "history"), ("設定", "settings")]:
        a.click(label)
        a.ui("shot", filename)
    colors = a.ui("colors")
    assert colors["light"] != colors["dark"], colors
    for label, mode in [("ライト", "light"), ("ダーク", "dark")]:
        a.click(label)
        colors = a.ui("colors")
        assert colors["light"] == colors["dark"] and colors["light"]["theme"] == mode, colors
    a.click("自動")
    for pc in (a, b):
        errors = pc.ui("errors")
        assert not errors, errors
    b.stop()
    (a.docs / item).write_text("Offline", encoding="utf-8")
    b.start(port)
    expect_copies(a, b, [item])
    a.click("バックグラウンドで自動同期")
    assert "tray_icon_app" not in a.windows()
    a.stop()
    b.stop()
    print("Background sync, window restore, themes, reconnect and exit passed")


def picker(stack, directory):
    app = Desktop(directory, "picker")
    stack.callback(app.dispose)
    files = app.directory / "files"
    folder = files / "作業資料"
    folder.mkdir(parents=True)
    note = files / "研究ノート.md"
    note.write_text("# N2K", encoding="utf-8")
    app.start(test_port())
    assert app.ui("home")["targets"] == 0
    for count, (label, selected) in enumerate([
        ("フォルダーを選択", folder), ("ファイルを選択", note)
    ], 1):
        if count > 1:
            app.ui("click", "追加")
        app.ui("click", label)
        app.pick(selected)
        # The originating empty state or dialog has been unmounted by now.
        # The detail must open and the next Add button must remain usable.
        app.ui("click", "戻る")
        assert app.ui("home")["targets"] == count
    app.ui("click", "追加")
    app.ui("click", "フォルダーを選択")
    app.pick()
    app.ui("click", "追加")
    app.ui("click", "閉じる")
    saved = json.loads((app.directory / "state" / "settings.json").read_text(encoding="utf-8"))
    assert [Path(t["profile"]["root"]) for t in saved["targets"]] == [folder, note]
    assert not app.ui("errors")
    print("First folder, second file and native picker cancellation passed")


def bridge(a, b, c):
    port = test_port()
    a.start(port)
    b.start(port)
    enroll(a, b)
    b.stop()
    # Register the same middle device and target on a different port.
    # Its saved link to A must keep the original address and port.
    other = test_port()
    c.start(other)
    b.start(other)
    enroll(c, b)
    assert len({d["peer"] for d in b.bindings()}) == 2
    assert len(a.bindings()) == len(c.bindings()) == 1
    b.ui("shot", "bridge")
    for pc in (a, b, c):
        pc.hide()
    forward, reverse = "下書き/行き.txt", "下書き/帰り.txt"
    (a.docs / forward).write_text("A to C", encoding="utf-8")
    (c.docs / reverse).write_text("C to A", encoding="utf-8")
    expect_copies(a, c, [forward])
    expect_copies(c, a, [reverse])
    a.stop()
    item = "下書き/オフライン.txt"
    (c.docs / item).write_text("C while A offline", encoding="utf-8")
    expect_copies(c, b, [item])
    c.stop()
    a.start(port)
    expect_copies(c, a, [item])
    b.restore()
    b.click("履歴")
    b.ui("shot", "history")
    print("Three-device relay passed, including non-overlapping endpoints")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--bridge", action="store_true", help="run the three-device relay scenario")
    group.add_argument("--picker", action="store_true", help="exercise the Windows file dialogs")
    args = parser.parse_args()
    directory = workspace()
    with ExitStack() as stack:
        if args.picker:
            picker(stack, directory)
            sys.exit(0)
        a = Device(stack, directory, "a", extra_targets=not args.bridge)
        b = Device(stack, directory, "b")
        if args.bridge:
            bridge(a, b, Device(stack, directory, "c"))
        else:
            smoke(a, b)
