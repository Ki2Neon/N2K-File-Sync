"""Verify N2K through independent, isolated Windows UI instances."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import secrets
import socket
import sys
import tempfile
import time

if sys.platform != "win32" or not __debug__:
    raise SystemExit("Run with Python on Windows without -O")
sys.dont_write_bytecode = True
from desktop import Desktop

START_CHOICES = ["ファイル同期", "バックアップ", "クリップボード", "受け取る"]


def workspace():
    target = Path(__file__).resolve().parents[2] / "target"
    output = target / "qa-windows"
    if output.resolve() != output:
        raise RuntimeError("QA output must be inside the workspace")
    output.mkdir(exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix="run-", dir=output))
    # Per-run state is isolated. Keep the executable at one stable path.
    executable = target / "debug" / "n2k.exe"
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
                udp.bind(("127.0.0.1", port))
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
    host.click("作業資料", "機器を追加", "機器を選ぶ")
    if check_qr:
        host.click("QR コードを表示")
        assert host.ui("qr")
        host.click("キャンセル", "機器を追加", "機器を選ぶ")
    host.click("PC とコード", "コードを表示")
    code = host.ui("code")
    assert re.fullmatch("[A-Z0-9]{4} [A-Z0-9]{4}", code)
    guest.click("作業資料", "機器を追加", "相手から受け取る", "機器を選ぶ", "PC とコード")
    assert not guest.ui("setup")["filters"] and guest.ui("setup")["direction"] is None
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
    a.expect_icons()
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
    a.expect_icons()
    for label, filename in [("機器", "devices"), ("履歴", "history"), ("設定", "settings")]:
        a.click(label)
        a.ui("shot", filename)
        if filename == "devices":
            assert a.ui("machines") == ["QA-B"]
            a.click("QA-B", "作業資料", "戻る", "戻る")
            assert a.ui("machines") == ["QA-B"]
        if filename == "settings":
            widths = a.ui("setup-layout", "theme")
            assert all(not failures for failures in widths.values()), widths
        if filename == "history":
            rows = a.ui("history")
            assert rows and all(r["height"] < 65 and not r["overflow"] for r in rows), rows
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
    """Check both choices and a real one-file conflict between clean profiles."""
    sender, receiver = [Desktop(directory, name) for name in ("picker", "other")]
    for app in (sender, receiver):
        stack.callback(app.dispose)
    files = sender.directory / "files"
    folder = files / "作業資料"
    folder.mkdir(parents=True)
    other = receiver.directory / "files" / "保存先"
    other.mkdir(parents=True)
    note = files / "研究ノート.md"
    note.write_text("before", encoding="utf-8")
    (other / note.name).write_text("priority", encoding="utf-8")
    (other / "private").write_text("other", encoding="utf-8")
    (files / "never").write_text("private", encoding="utf-8")
    port = test_port()
    for app in (sender, receiver):
        app.start(port)
        assert app.ui("home")["targets"] == 0
        assert app.ui("setup")["actions"] == START_CHOICES
    sender.ui("shot", "start")
    sender.ui("click", "ファイル同期")
    sender.ui("click", "フォルダー")
    sender.pick(folder)
    sender.ui("click", "閉じる")
    assert sender.ui("home")["targets"] == 0
    sender.ui("click", "ファイル同期")
    sender.ui("click", "フォルダー")
    sender.pick()
    sender.ui("click", "ファイル同期")
    sender.ui("click", "ファイル")
    sender.pick(note)
    sender.ui("click", "除外設定")
    setup = sender.ui("setup")
    assert setup["filters"] == [[".gitignore を適用", "false"], [".git を除外", "false"]], setup
    assert setup["direction"] == "both" and setup["priority"] == "この端末を優先", setup
    sender.ui("click", "相手を優先")
    assert sender.ui("setup")["priority"] == "相手を優先"
    sender.ui("shot", "priority")
    sender.ui("click", "機器を選ぶ")
    sender.ui("click", "PC とコード")
    sender.ui("click", "コードを表示")
    receiver.ui("click", "受け取る")
    receiver.ui("click", "PC から受け取る")
    receiver.ui("enter", sender.ui("code"))
    deadline = time.monotonic() + 10
    while note.name not in (receiver.ui("detail") or ""):
        if time.monotonic() >= deadline:
            raise AssertionError("No authenticated file destination prompt")
        time.sleep(.1)
    receiver.ui("click", "保存先を指定")
    receiver.pick(other)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if (note.read_text(encoding="utf-8") == "priority"
                and all(list(p.glob("*n2k-conflict*")) for p in (files, other))):
            break
        time.sleep(.1)
    assert note.read_text(encoding="utf-8") == "priority"
    for path in (files, other):
        copies = list(path.glob("*n2k-conflict*"))
        assert len(copies) == 1 and copies[0].read_text(encoding="utf-8") == "before"
    assert not (files / "private").exists() and not (other / "never").exists()
    assert receiver.ui("setup")["inherited"] == 2 and not receiver.ui("setup")["editable"]
    sender.ui("click", "戻る")
    assert sender.ui("home")["targets"] == 1
    sender.ui("click", "追加")
    assert sender.ui("setup")["actions"] == START_CHOICES
    sender.ui("click", "閉じる")
    for app in (sender, receiver):
        saved = json.loads((app.directory / "state" / "settings.json").read_text(encoding="utf-8"))
        assert len(saved["targets"]) == 1
        assert not saved["targets"][0]["devices"][0]["prefer_source"]
        assert not app.ui("errors")
    print("File and folder choices, cancellation, first-run priority, preserved copy and scope passed")


def changes(stack, directory):
    """Exercise the receiver path, not a pre-populated guest target."""
    host = Device(stack, directory, "host", extra_targets=True)
    receiver = Desktop(directory, "receiver")
    stack.callback(receiver.dispose)
    local = receiver.directory / "files"
    one, two = local / "保存先 A", local / "保存先 B"
    one.mkdir(parents=True)
    two.mkdir()
    # Keep the workspace's /target/ rule outside the receiver's test repository.
    (local / ".git").mkdir()
    config = receiver.directory / "state" / "settings.json"

    def read():
        return json.loads(config.read_text(encoding="utf-8")) if config.exists() else {}

    def wait_for(check, message, timeout=9):
        deadline = time.monotonic() + timeout
        while not check():
            if time.monotonic() >= deadline:
                raise AssertionError(message)
            time.sleep(0.08)

    host_settings = json.loads(host.settings.read_text(encoding="utf-8"))
    host_settings["interval"] = 900
    host.settings.write_text(json.dumps(host_settings), encoding="utf-8")
    (host.docs / ".git").mkdir()
    (host.docs / ".git/HEAD").write_text("ref: refs/heads/main", encoding="utf-8")
    (host.docs / ".gitignore").write_text("*.local\n!ok.local\n", encoding="utf-8")
    (host.docs / "out.local").write_bytes(b"hidden")
    (host.docs / "ok.local").write_bytes(b"delivered")
    (one / "reverse.local").write_bytes(b"also hidden")

    port = test_port()
    host.start(port)
    receiver.start(port)

    def select(label):
        receiver.ui("click", label)

    # Both isolated processes use the same loopback port. Close the phone
    # invitation before the other PC starts listening for a code.
    select("受け取る")
    select("スマホから受け取る")
    select("QR コードを表示")
    assert receiver.ui("qr")
    select("キャンセル")
    assert receiver.ui("home")["targets"] == 0 and not read().get("targets")
    host.click("設定", "変更時にすぐ同期")
    assert json.loads(host.settings.read_text(encoding="utf-8"))["instant"]
    host.click("同期", "作業資料", "機器を追加", "除外設定", ".gitignore を適用", ".git を除外", "機器を選ぶ", "PC とコード", "コードを表示")
    select("受け取る")
    select("PC から受け取る")
    assert not receiver.ui("setup")["filters"]
    receiver.ui("enter", host.ui("code").replace(" ", ""))
    wait_for(lambda: "保存先を選ぶ" in (receiver.ui("detail") or ""), "no authenticated folder prompt")
    assert "作業資料" in receiver.ui("detail") and "フォルダー" in receiver.ui("detail")
    select("保存先を指定")
    receiver.pick()
    assert not read().get("targets")
    select("保存先を指定")
    receiver.pick(one)
    wait_for(lambda: read().get("history"), "pairing or initial sync did not finish", 25)
    current = read()["targets"][0]
    assert current["gitignore"] and current["exclude_git"] and Path(current["profile"]["root"]) == one
    grant = current["devices"][0]["grant"]
    assert (one / "ok.local").read_bytes() == b"delivered"
    assert not (one / "out.local").exists() and not (one / ".git").exists()
    assert not (host.docs / "reverse.local").exists()
    assert len(read()["targets"]) == 1
    host.hide()
    receiver.command("close")
    receiver.expect_window(False)
    (host.docs / "event.txt").write_bytes(b"live")
    wait_for(lambda: (one / "event.txt").exists(), "missing host notification")
    (one / "reply.txt").write_bytes(b"reply")
    wait_for(lambda: (host.docs / "reply.txt").exists(), "missing receiver notification")
    receiver.restore()
    host.restore()
    assert receiver.ui("setup")["inherited"] == 2
    host.click(".gitignore を適用")
    wait_for(lambda: (one / "out.local").exists(), "failed to turn off ignore")
    wait_for(lambda: not read()["targets"][0]["gitignore"], "peer still filtered")
    assert not (one / ".git").exists()
    host.click(".gitignore を適用")
    wait_for(lambda: read()["targets"][0]["gitignore"], "peer filter status")
    select("保存先を変更")
    receiver.pick(two)
    select("キャンセル")
    assert Path(read()["targets"][0]["profile"]["root"]) == one
    select("保存先を変更")
    receiver.pick(two)
    receiver.ui("shot", "destination")
    select("変更する")
    wait_for(lambda: (two / "reply.txt").exists(), "new destination did not receive data")
    changed = read()["targets"][0]
    assert changed["gitignore"] and changed["devices"][0]["grant"] == grant
    assert Path(changed["profile"]["root"]) == two
    assert (one / "reply.txt").read_bytes() == (two / "reply.txt").read_bytes()
    assert not (two / "out.local").exists()
    (host.docs / "after.txt").write_bytes(b"after")
    wait_for(lambda: (two / "after.txt").exists(), "new destination no longer monitored")
    assert not (one / "after.txt").exists()
    assert not receiver.ui("errors") and not host.ui("errors")
    print("Destination selection, cancellation, instant updates, filters and relocation passed")


def one_way(sender, receiver):
    """One-way uses only the sender's rules and never sends receiver files back."""
    for device in (sender, receiver):
        settings = json.loads(device.settings.read_text(encoding="utf-8"))
        settings["interval"] = 900
        settings["instant"] = True
        device.settings.write_text(json.dumps(settings), encoding="utf-8")
        (device.docs / ".git").mkdir()
        (device.docs / "site").mkdir()
    (receiver.docs / "site/.gitignore").write_text("*.txt\n", encoding="utf-8")
    (sender.docs / ".gitignore").write_text("*.local\n", encoding="utf-8")
    (sender.docs / "site/build.local").write_bytes(b"initially ignored")
    (sender.docs / "site/readme.txt").write_bytes(b"from sender")
    (receiver.docs / "site/readme.txt").write_bytes(b"old receiver copy")
    port = test_port()
    sender.start(port)
    receiver.start(port)
    sender.click("作業資料", "機器を追加", "除外設定", ".gitignore を適用", "相手を優先")
    assert sender.ui("send-only") == "send"
    sender.click("機器を選ぶ", "PC とコード", "コードを表示")
    receiver.click("作業資料", "機器を追加", "相手から受け取る", "機器を選ぶ", "PC とコード")
    receiver.ui("enter", sender.ui("code"))
    expect_copies(sender, receiver, ["site/readme.txt", "a.bin"])
    assert not (receiver.docs / "site/build.local").exists()
    assert not (sender.docs / "b.bin").exists()
    assert not (sender.docs / "site/.gitignore").exists()
    copies = list((receiver.docs / "site").glob("*n2k-conflict*"))
    assert len(copies) == 1 and copies[0].read_bytes() == b"old receiver copy"
    assert receiver.bindings()[0]["prefer_source"]
    sender.hide()
    receiver.hide()
    (sender.docs / ".gitignore").write_text("", encoding="utf-8")
    expect_copies(sender, receiver, ["site/build.local"], timeout=9)
    (receiver.docs / "private.txt").write_bytes(b"receiver-only")
    (sender.docs / "site/next.txt").write_bytes(b"one-way")
    expect_copies(sender, receiver, ["site/next.txt"], timeout=9)
    assert not (sender.docs / "private.txt").exists()
    print("One-way protection, source-only rules, backup and immediate updates passed")


def limits(sender, receiver):
    """Roll the size window, then edit shared rules from both endpoints."""
    for device in (sender, receiver):
        settings = json.loads(device.settings.read_text(encoding="utf-8"))
        settings.update(interval=900, instant=False)
        device.settings.write_text(json.dumps(settings), encoding="utf-8")
    old = time.time() - 3 * 86400
    for path in sender.docs.rglob("*"):
        if path.is_file():
            os.utime(path, (old, old))
    first, second, third = "scope/old/first.bin", "scope-second.bin", "scope-third.bin"
    (sender.docs / first).parent.mkdir(parents=True)
    (sender.docs / first).write_bytes(b"1" * 600000)
    port = test_port()
    sender.start(port)
    receiver.start(port)
    sender.click("作業資料", "機器を追加")
    assert "summary" not in sender.ui("limits")
    assert sender.ui("send-only") == "send"
    sender.click("直近の日数", "直近の容量")
    assert sender.ui("set-days", "0") == "0"
    assert sender.ui("limits")["blocked"]
    assert sender.ui("set-days", "2") == "2"
    state = sender.ui("limits")
    assert state["unit"] == "GB" and state["capacity"] == "10", state
    assert sender.ui("set-capacity", "0.001000001") == "0.001000001"
    assert sender.ui("set-unit", "MB") == "1.000001"
    assert sender.ui("set-unit", "GB") == "0.001000001"
    assert sender.ui("set-unit", "MB") == "1.000001"
    assert sender.ui("set-capacity", "0.0000001") == "0.0000001"
    assert sender.ui("limits")["blocked"]
    assert sender.ui("set-capacity", "1") == "1"
    state = sender.ui("limits")
    assert state["unit"] == "MB" and state["controls"] == 2 and not state["blocked"], state
    sender.ui("shot", "source-limits")
    sender.click("機器を選ぶ", "PC とコード", "コードを表示")
    receiver.click("追加", "受け取る", "PC から受け取る")
    receiver.ui("enter", sender.ui("code"))
    deadline = time.monotonic() + 12
    while "keep" not in (state := receiver.ui("limits")):
        if time.monotonic() >= deadline:
            raise AssertionError("Missing retention choice")
        time.sleep(.1)
    assert state["keep"] == "削除する" and state["controls"] == 0, state
    assert "直近2日" in state["summary"] and "最大1 MB" in state["summary"], state
    receiver.ui("shot", "receiver-limits")
    receiver.click("保存先を指定")
    receiver.pick(receiver.docs)
    expect_copies(sender, receiver, [first], timeout=15)
    rules = dict(days=2, max_bytes=1000000, mirror_deletes=False)
    for device in (sender, receiver):
        binding = device.bindings()[0]
        assert binding["rules"] == rules and not binding["keep_expired"]
    assert not (receiver.docs / "a.bin").exists()  # outside the day window, would fit otherwise
    assert not (sender.docs / "b.bin").exists()

    def transfer(name, data):
        (sender.docs / name).write_bytes(data * 600000)
        receiver.click("今すぐ同期")
        expect_copies(sender, receiver, [name], timeout=15)
        # Wait for the receiver's post-transfer cleanup to commit, too.
        receiver.click("同期範囲")

    transfer(second, b"2")
    assert not (receiver.docs / "scope").exists()
    assert (sender.docs / first).read_bytes() == b"1" * 600000
    state = receiver.ui("limits")
    assert state["keep"] == "削除する" and state["mirror"] == "false", state
    assert state["days"] == "2" and state["capacity"] == "1" and state["unit"] == "MB", state
    assert receiver.ui("set-days", "1") == "1"
    assert receiver.ui("set-capacity", "1.1") == "1.1"
    receiver.click("削除", "残す", "保存")

    def expect_shared(days, capacity, mirror, keep):
        expected = dict(days=days, max_bytes=capacity, mirror_deletes=mirror)
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            states = [(b["rules"], b["keep_expired"]) for b in (sender.bindings()[0], receiver.bindings()[0])]
            if states == [(expected, keep)] * 2:
                return
            time.sleep(.1)
        raise AssertionError(f"Shared limits did not converge: {states}")

    transfer(third, b"3")
    expect_shared(1, 1_100_000, True, True)
    assert receiver.ui("limits")["keep"] == "残す"
    assert (receiver.docs / second).read_bytes() == b"2" * 600000
    receiver.click("キャンセル")
    (sender.docs / third).write_bytes(b"4" * 600000)
    receiver.click("全件確認して同期")
    expect_copies(sender, receiver, [third], timeout=15)
    assert (receiver.docs / second).read_bytes() == b"2" * 600000
    sender.click("同期範囲")
    state = sender.ui("limits")
    assert state["keep"] == "残す" and state["mirror"] == "true", state
    assert state["days"] == "1" and state["capacity"] == "1.1" and state["unit"] == "MB", state
    sender.click("削除", "削除する")
    sender.ui("toggle-limit", "直近の日数")
    sender.ui("toggle-limit", "直近の容量")
    sender.click("保存", "今すぐ同期")
    expect_shared(None, None, False, False)
    expect_copies(sender, receiver, [first, "a.bin"], timeout=15)
    # The receiver must be able to start from an unrestricted registration.
    receiver.click("同期範囲")
    assert receiver.ui("limits")["controls"] == 0
    receiver.click("直近の日数", "直近の容量")
    assert receiver.ui("limits")["controls"] == 2
    # A peer update while this form is open must invalidate the old draft.
    sender.click("同期範囲", "直近の日数")
    assert sender.ui("set-days", "7") == "7"
    sender.click("保存", "今すぐ同期")
    expect_shared(7, None, False, False)
    receiver.click("保存")
    assert "開き直す" in receiver.ui("detail")
    expect_shared(7, None, False, False)
    assert (receiver.docs / "b.bin").exists() and not (sender.docs / "b.bin").exists()
    assert not sender.ui("errors") and not receiver.ui("errors")
    print("Shared one-way limits, GB/MB conversion, nested cleanup and stale edit protection passed")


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
    enroll(b, c)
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


def compact(stack, directory):
    device = Device(stack, directory, "history")
    settings = json.loads(device.settings.read_text(encoding="utf-8"))
    settings["name"] = "Android SDK built for x86_64"
    titles = ["長い名前の作業フォルダーと添付資料", "画像", "出張費.xlsx", "機密資料", "たくさんの変更", "失敗した文書"]
    for i, name in enumerate(titles):
        profile = dict(settings["targets"][0]["profile"], root=str(device.docs / name),
                       link="Lan" if i % 2 else "Usb")
        totals = dict(sent=[12, 0, 1, 0, 54234, 0][i], received=[3, 0, 1, 0, 45678, 0][i],
                      sent_bytes=0, received_bytes=0, reused=0, skipped=0, folders=0,
                      conflicts=int(i == 2), copies=["出張費.n2k-conflict.xlsx"] if i == 2 else [],
                      excluded=i == 3)
        settings["history"].append(dict(
            profile=profile, totals=totals, at=f"2026/12/29 15:{50-i:02d}" + (" UTC" if i == 3 else ""),
            peer="開発用のとても長い端末名での表示確認" if i == 0 else "PC-B",
            duration_ms=800, error="保存先を確認する" if i == 5 else None))
    device.settings.write_text(json.dumps(settings), encoding="utf-8")
    device.start(test_port())
    device.click("履歴")
    for width, rows in device.ui("compact").items():
        print(width, "px history", [r["height"] for r in rows], flush=True)
        assert len(rows) == len(titles)
        assert all(44 <= r["height"] <= 62 and not r["overflow"] and
                   r["width"] == int(width) and r["nameWidth"] >= 60 for r in rows), rows
        assert all(not r["clipped"] for r in rows), rows
        assert "54234" in rows[4]["result"] and "45678" in rows[4]["result"]
    device.click("要確認")
    assert [r["name"] for r in device.ui("history")] == [titles[2], titles[5]]
    device.click(titles[2])
    assert "出張費.n2k-conflict.xlsx" in device.ui("detail")
    device.click("閉じる", titles[5])
    assert "保存先を確認する" in device.ui("detail")
    device.stop()
    print("Compact history and detail verification passed", flush=True)


def sharing(sender, receiver):
    """Exercise new grants, restart, explicit cleanup consent and transport policies."""
    port = test_port()
    for app in (sender, receiver):
        app.start(port)
    enroll(sender, receiver)

    def targets(app):
        return json.loads(app.settings.read_text(encoding="utf-8"))["targets"]

    def wait_for(condition, reason):
        end = time.monotonic() + 25
        while time.monotonic() < end:
            if condition():
                return
            time.sleep(0.2)
        raise AssertionError(reason)

    def layout(app, stage):
        widths = app.ui("setup-layout", stage)
        assert all(not failures for failures in widths.values()), (stage, widths)

    def clip(app):
        return next((t for t in targets(app) if "Clipboard" in t.get("sharing", {})), None)

    def accept():
        receiver.click("追加", "受け取る", "QA-A", "この機器から受け取る")

    try:
        # No host clipboard access. Test instances use an isolated state
        # directory, and the Windows adapter never subscribes in this mode.
        sender.click("戻る", "追加", "クリップボード", "送信のみ", "フォルダー")
        layout(sender, "clip")
        sender.ui("shot", "clip-options")
        sender.click("機器を選ぶ", "QA-B")
        layout(sender, "known")
        sender.ui("shot", "known")
        receiver.click("戻る")
        receiver.hide()
        sender.click("登録を依頼")
        wait_for(lambda: "登録依頼 · クリップボード" in receiver.ui("incoming"),
                 "Registration notice missing on hidden receiver")
        assert clip(receiver) is None
        receiver.restore()
        assert "QA-A" in receiver.ui("incoming")
        layout(receiver, "incoming")
        receiver.ui("shot", "incoming")
        receiver.click("内容を確認")
        assert not receiver.ui("incoming") and clip(receiver) is None
        wait_for(lambda: "この設定で許可" in (receiver.ui("detail") or ""), "Clipboard consent missing")
        layout(receiver, "allow")
        receiver.ui("shot", "clip-consent")
        receiver.click("この設定で許可")
        wait_for(lambda: all(clip(a) and clip(a)["devices"][0].get("last")
                             for a in (sender, receiver)), "Clipboard link did not finish")
        tx, rx = (clip(a)["sharing"]["Clipboard"] for a in (sender, receiver))
        assert tx["send"] and not tx["receive"] and not rx["send"] and rx["receive"], (tx, rx)
        assert tx["kinds"] == rx["kinds"] == 15
        assert tx["exclude_private"] and tx["filters"] == 31
        assert sender.bindings()[0]["grant"] != clip(sender)["devices"][0]["grant"]
        sender.ui("shot", "clip-linked")
        sender.click("一時停止")
        assert not clip(sender)["enabled"]
        sender.click("戻る", "設定")
        names = ["接続状況", "転送進捗", "登録依頼", "クリップボード受信", "転送の確認依頼", "個人情報・機密情報の除外", "エラー"]
        flags = ["connections", "transfer", "registration", "receipt", "approval", "excluded", "error"]

        def check_notices(app, disabled):
            expected = [[name, "false" if i < disabled else "true"] for i, name in enumerate(names)]
            assert app.ui("notices") == dict(states=expected, counts=disabled == 0, bar=disabled < 2)

        check_notices(sender, 0)
        layout(sender, "notices")
        sender.ui("shot", "notifications")
        for i, label in enumerate(names, 1):
            sender.click(label)
            check_notices(sender, i)
            saved = json.loads(sender.settings.read_text(encoding="utf-8"))
            assert saved["notifications"] == {key: j >= i for j, key in enumerate(flags)}
            assert saved["resident"] and not clip(sender)["enabled"]
        sender.stop()
        sender.start(port)
        assert not clip(sender)["enabled"] and sender.bindings()[0]["enabled"]
        sender.click("設定")
        check_notices(sender, len(names))
        sender.click("同期", "クリップボード", "再開")
        assert clip(sender)["enabled"]
        sender.click("戻る")

        source = sender.directory / "files" / "album"
        archive = receiver.directory / "files" / "archive"
        source.mkdir()
        archive.mkdir()
        old = source / "photo.jpg"
        old.write_bytes(b"photo, original")
        (archive / "photo.jpg").write_bytes(b"another version")
        then = time.time() - 31 * 86400
        os.utime(old, (then, then))
        (source / "today.jpg").write_bytes(b"new photo")
        sender.click("追加", "バックアップ", "フォルダー")
        sender.pick(source)
        sender.click("転送後に元の容量を空ける", "削除候補を確認")
        wait_for(lambda: "1 件" in (sender.ui("detail") or ""), "Preview did not count old files")
        assert old.exists()
        layout(sender, "backup")
        sender.ui("shot", "preview")
        sender.click("初回と今後の自動削除を許可", "機器を選ぶ", "QA-B", "登録を依頼")
        receiver.click("戻る")
        wait_for(lambda: "登録依頼 · バックアップ" in receiver.ui("incoming"), "Backup notice missing")
        accept()
        receiver.click("保存先を指定")
        receiver.pick(archive)
        wait_for(lambda: not old.exists(), "Verified backup did not release source")
        assert (archive / "photo.jpg").read_bytes() == b"another version"
        copies = list(archive.glob("photo (n2k-backup-*.jpg"))
        assert len(copies) == 1 and copies[0].read_bytes() == b"photo, original"
        assert (source / "today.jpg").read_bytes() == (archive / "today.jpg").read_bytes()
        sender.ui("shot", "backup-linked")
        sender.click("設定", "初期通信と同期", "指定 LAN のみ")
        layout(sender, "policy")
        sender.ui("shot", "network")
        sender.click("LAN のみ", "保存")
        prefs = json.loads(sender.settings.read_text(encoding="utf-8"))
        assert prefs["default_route"] == "Lan" and set(prefs["routes"].values()) == {"Auto"}
        assert not sender.ui("errors") and not receiver.ui("errors")
    except BaseException:
        for app in (sender, receiver):
            if app.running():
                app.ui("shot", "failure")
        raise
    print("Known peer, clipboard grant, persistent pause, incoming requests, seven notification switches, backup and routing passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--sharing", action="store_true", help="clipboard grants, backup and transport settings")
    group.add_argument("--bridge", action="store_true", help="run the three-device relay scenario")
    group.add_argument("--picker", action="store_true", help="exercise the Windows file dialogs")
    group.add_argument("--changes", action="store_true", help="receive, filter, watch and change destinations")
    group.add_argument("--one-way", action="store_true", help="verify sender-only rules and conflict copies")
    group.add_argument("--limits", action="store_true", help="verify one-way age, size and local retention")
    group.add_argument("--compact", action="store_true", help="check narrow and wide history rows and details")
    args = parser.parse_args()
    directory = workspace()
    with ExitStack() as stack:
        if args.compact:
            compact(stack, directory)
            sys.exit(0)
        if args.changes:
            changes(stack, directory)
            sys.exit(0)
        if args.picker:
            picker(stack, directory)
            sys.exit(0)
        a = Device(stack, directory, "a", extra_targets=not (args.bridge or args.one_way or args.limits))
        b = Device(stack, directory, "b")
        if args.sharing:
            sharing(a, b)
        elif args.bridge:
            bridge(a, b, Device(stack, directory, "c"))
        elif args.one_way:
            one_way(a, b)
        elif args.limits:
            limits(a, b)
        else:
            smoke(a, b)
