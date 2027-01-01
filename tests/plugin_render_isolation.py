"""Run on Windows with the release executable. All fixtures stay off screen."""
import ctypes
import json
import os
from pathlib import Path
import queue
import re
import subprocess
import sys
import tempfile
import threading
import time


def layout():
    # The Rust Opts macro supplies the defaults in the native layout protocol.
    source = (Path(__file__).resolve().parents[1] / "src/config.rs").read_text(encoding="utf-8")
    opts = source.split("opts! {", 1)[1].split("\n}", 1)[0]
    values = {key: json.loads(value.replace("FROST", "0"))
              for key, value in re.findall(r"(\w+)\s*=\s*([\w.-]+),", opts)}
    values.update(accent=0x0a84ff, no_bar=False, no_dock=False, under=0, desk_ink=False, accent_auto=False)
    screen = dict(tag="test", rect=[-24000, -24000, -22720, -23280], full=False, mon=0, hz=60, scale=1)
    return dict(screens=[screen], opts=values, dark=False, tall=0, tones=None)


def send(proc, **msg):
    proc.stdin.write(json.dumps({**msg, "id": "fixture"}, separators=(",", ":")).encode() + b"\n")
    proc.stdin.flush()


def read(proc, count=None):
    result = queue.Queue()

    def receive():
        result.put(proc.stdout.readline() if count is None else proc.stdout.read(count))

    threading.Thread(target=receive, daemon=True).start()
    data = result.get(timeout=10)
    assert data, f"unexpected EOF ({proc.poll()})"
    return data


def open_layer(proc, folder):
    assert json.loads(read(proc))["t"] == "ready"
    send(proc, t="load", file="main.js", dir=str(folder), data=str(folder), level=11, api=11,
         lang="en", perms=["layer"], rev=1, bridge=True, layout=layout(), sets={})
    msg = json.loads(read(proc))
    assert msg["t"] == "desktop", str(msg)[:200]
    layer = msg["data"]["Windows"][0]
    assert layer["shown"] and layer["x"] < -20000, layer
    hwnd = ctypes.c_void_p(layer["hwnd"])
    pid = ctypes.c_ulong()
    ctypes.windll.user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    assert pid.value == proc.pid
    return hwnd


def responds(hwnd):
    return bool(ctypes.windll.user32.SendMessageTimeoutW(hwnd, 0, 0, 0, 2, 200, None))


def check_drag_priority(proc, hwnd):
    """Use only the test window. Never send input to the desktop or a running game."""
    process = ctypes.c_void_p(proc._handle)
    normal = subprocess.NORMAL_PRIORITY_CLASS
    low = subprocess.BELOW_NORMAL_PRIORITY_CLASS

    def expect(priority):
        deadline = time.monotonic() + .15
        while ctypes.windll.kernel32.GetPriorityClass(process) != priority:
            assert time.monotonic() < deadline, f"expected priority class {priority}"
            time.sleep(.002)

    def press(down):
        message = 0x0201 if down else 0x0202  # WM_LBUTTONDOWN / WM_LBUTTONUP
        assert ctypes.windll.user32.SendMessageTimeoutW(hwnd, message, int(down), 0x10001, 2, 400, None)

    expect(low)
    press(True)
    expect(normal)
    send(proc, t="event", name="@layout", data=dict(layout(), game_first=True))
    expect(low)  # Losing priority must not depend on releasing the mouse.
    press(False)
    press(True)
    until = time.monotonic() + .08
    while time.monotonic() < until:
        assert ctypes.windll.kernel32.GetPriorityClass(process) == low
        time.sleep(.003)
    press(False)
    send(proc, t="event", name="@layout", data=dict(layout(), game_first=False))
    time.sleep(.05)
    press(True)
    expect(normal)
    press(False)
    expect(low)
    print("Game mode cancelled the drag boost and blocked further boosts until exit.")


def paint(proc, ticket):
    send(proc, t="paint", data=dict(ticket=ticket, size=[512, 512], scale=1, zoom=1, ink=0,
                                    ops=[{"Rect": [[0, 0, 512, 512, 0], {"Rgb": 0xff0000}]}]))
    header = read(proc).decode().split()
    assert header == ["DGPIX", str(ticket), "512", "512"], header


def check_pixels(proc):
    pixels = read(proc, 512 * 512 * 4)
    assert len(pixels) == 512 * 512 * 4 and pixels[8192:8196] == bytes([0, 0, 255, 255])


def check_panel_images(proc, folder, ticket):
    # Cross the per-frame preload batch limit and draw the first file twice.
    logo = (Path(__file__).resolve().parents[1] / "examples/plugins/js-island/logo.png").read_bytes()
    names = [f"picture-{ticket}-{i}.png" for i in range(10)]
    for name in names:
        (folder / name).write_bytes(logo)
    ops = [{"Img": [[32 * i, 0, 32, 32, 0], name]} for i, name in enumerate([*names, names[0]])]
    width, height = len(ops) * 64, 64
    start = time.perf_counter_ns()
    send(proc, t="paint", data=dict(ticket=ticket, size=[width // 2, height // 2], scale=2,
                                    zoom=1, ink=0, ops=ops))
    assert read(proc).decode().split() == ["DGPIX", str(ticket), str(width), str(height)]
    pixels = read(proc, width * height * 4)
    micros = (time.perf_counter_ns() - start) // 1000
    assert len(pixels) == width * height * 4 and any(pixels[3::4])
    for y in range(height):
        row = pixels[y * width * 4:(y + 1) * width * 4]
        assert row == row[:64 * 4] * len(ops)
    return micros


def test(exe):
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        (root / "main.js").write_text(
            "desk.layer('test',{w:64,h:64,hit:false,draw:['rect 0 0 64 64 0 #ff0000']});",
            encoding="utf-8")

        def start():
            return subprocess.Popen([str(exe.resolve()), "--plugin-host"], cwd=root,
                                    env=dict(os.environ, APPDATA=folder),
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                    creationflags=subprocess.CREATE_NO_WINDOW | subprocess.BELOW_NORMAL_PRIORITY_CLASS)

        # A panel-only worker can stop polling once it has released its last canvas.
        (root / "panel.js").write_text("// No desktop layers.\n", encoding="utf-8")
        with start() as panel:
            try:
                assert json.loads(read(panel))["t"] == "ready"
                send(panel, t="load", file="panel.js", dir=folder, data=folder, level=11, api=11,
                     lang="en", perms=[], rev=1, bridge=True, layout=layout(), sets={})
                paint(panel, 1)
                check_pixels(panel)
                time.sleep(11)  # Cross both five-second cleanup intervals.
                paint(panel, 2)
                check_pixels(panel)
                print("Panel loaded 10 files at 200% scaling in us", check_panel_images(panel, root, 3))
                print("Idle panel worker resumed and redrew the canvas.", panel.pid)
            finally:
                if panel.poll() is None:
                    panel.kill()

        with start() as a, start() as b:
            try:
                first = open_layer(a, root)
                second = open_layer(b, root)
                assert responds(first) and responds(second)
                # Pause consumption of A's 1 MiB frame so its rendering thread blocks in WriteFile.
                paint(a, 1)
                assert not responds(first)
                for ticket in range(2, 6):
                    paint(b, ticket)
                    check_pixels(b)
                    assert responds(second)
                assert not responds(first)
                check_pixels(a)
                assert responds(first)
                print("A blocked and recovered. B drew four valid frames without blocking.", a.pid, b.pid)
                check_drag_priority(b, second)
            finally:
                for proc in (a, b):
                    if proc.poll() is None:
                        proc.kill()


if __name__ == "__main__":
    test(Path(sys.argv[1]))
