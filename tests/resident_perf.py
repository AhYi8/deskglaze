"""Measure idle processes on Windows 11 with a hardware GPU and a desktop session.

Build the app and the matching test executable with cargo build --release and
cargo test --release --bin deskglaze --no-run. Pass the paths to those binaries.

python tests/resident_perf.py --exe TEST.exe --host APP.exe --json group.json
python tests/resident_perf.py --exe TEST.exe --host APP.exe --notify --mixed-panel --json panels.json
python tests/resident_perf.py --exe TEST.exe --json no-plugins.json
python tests/resident_perf.py --exe TEST.exe --wall examples/plugins/js-island/logo.png --seconds 78 --warmup 68 --json wall.json
python tests/resident_perf.py --exe APP.exe --hidden-layer --json layer.json

For A/B comparisons use --fixed-names on both runs. The executable basename
alone can change driver allocations on Windows. Warm each image name first.
Use --minutes --seconds 167 --warmup 153 for two top-bar updates and cleanups.
Use --baseline OLD.json for an exact frame check against the same workload.
If the hashes differ, repeat both runs with separate --pixels directories to
inspect the raw BGRA buffers. Do not time the export runs. The 4K fixture
drives the UI drawing paths in a test process with hidden windows. It omits shell
hooks and unrelated desktop services. The plugin children are production binaries.
For the second idle canvas cleanup, use --seconds 75 and --warmup 62.
"""
import argparse
import ctypes as c
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack


DWORD, SIZE, HANDLE = c.c_uint32, c.c_size_t, c.c_void_p
kernel = c.WinDLL("kernel32", use_last_error=True)
psapi = c.WinDLL("psapi", use_last_error=True)
pdh = c.WinDLL("pdh")
kernel.OpenProcess.restype = HANDLE


class Memory(c.Structure):
    # PROCESS_MEMORY_COUNTERS_EX2, Windows 11
    _fields_ = [("size", DWORD), ("faults", DWORD)] + [
        (key, SIZE) for key in ("peak", "ws", "pp", "p", "pnp", "np", "page",
                               "peak_page", "private", "private_ws")
    ] + [("shared_commit", c.c_uint64)]


class Large(c.Structure):
    _fields_ = [("status", DWORD), ("value", c.c_int64)]


class Item(c.Structure):
    _fields_ = [("name", c.c_wchar_p), ("large", Large)]


def check(code):
    if code:
        raise OSError(f"PDH error {code & 0xffffffff:#x}")


class Counters:
    def __init__(self, stack, pids):
        self.pids = pids
        self.handles = []
        for pid in pids:
            handle = HANDLE(kernel.OpenProcess(0x410, False, pid))
            if not handle:
                raise c.WinError(c.get_last_error())
            stack.callback(kernel.CloseHandle, handle)
            self.handles.append(handle)
        self.query = HANDLE()
        check(pdh.PdhOpenQueryW(None, 0, c.byref(self.query)))
        stack.callback(pdh.PdhCloseQuery, self.query)
        self.gpu = {}
        for key, label in [("dedicated", "Dedicated Usage"), ("shared", "Shared Usage"),
                           ("committed", "Total Committed")]:
            path = "\\GPU Process Memory(*)\\" + label
            self.gpu[key] = HANDLE()
            check(pdh.PdhAddEnglishCounterW(self.query, path, 0, c.byref(self.gpu[key])))
        check(pdh.PdhCollectQueryData(self.query))

    def snapshot(self, *, simple_panels=False):
        rows = []
        for h in self.handles:
            m = Memory(c.sizeof(Memory))
            t = (c.c_uint64 * 4)()
            cycles = c.c_uint64()
            if not (psapi.GetProcessMemoryInfo(h, c.byref(m), m.size)
                    and kernel.GetProcessTimes(h, *(c.byref(t, i * 8) for i in range(4)))
                    and kernel.QueryProcessCycleTime(h, c.byref(cycles))):
                raise c.WinError(c.get_last_error())
            if not m.private_ws:
                raise RuntimeError("Private working set unavailable (requires Windows 11 EX2)")
            rows.append(dict(ws=m.ws, private_ws=m.private_ws, private=m.private,
                             ticks=t[2] + t[3], cycles=cycles.value, **dict.fromkeys(self.gpu, 0)))
        check(pdh.PdhCollectQueryData(self.query))
        observed = []
        for key, counter in self.gpu.items():
            seen = set()
            size, count = DWORD(), DWORD()
            for _ in range(4):
                buffer = c.create_string_buffer(size.value) if size.value else None
                code = pdh.PdhGetFormattedCounterArrayW(counter, 0x400, c.byref(size),
                                                       c.byref(count), buffer)
                if (code & 0xffffffff) != 0x800007d2:  # PDH_MORE_DATA
                    break
            check(code)
            for item in (Item * count.value).from_buffer(buffer):
                match = re.match(r"pid_(\d+)_", item.name, re.I)
                if match and int(match[1]) in self.pids and item.large.status in (0, 1):
                    pid = int(match[1])
                    seen.add(pid)
                    rows[self.pids.index(pid)][key] += item.large.value
            observed.append(seen)
        # Windows does not create a GPU process instance until the first device.
        # Record absence explicitly. Never accept a partial sample or a missing
        # main/complex renderer, even when measuring a simple panel.
        for pid, row in zip(self.pids, rows):
            hits = sum(pid in seen for seen in observed)
            if hits not in (0, len(observed)):
                raise RuntimeError(f"Incomplete GPU counters for {pid}: {observed}")
            row["gpu_instance"] = bool(hits)
        if not rows[0]["gpu_instance"] or not (simple_panels or rows[-1]["gpu_instance"]):
            raise RuntimeError(f"Missing GPU instance for main or renderer: {observed}")
        return rows


def sample(args, pids):
    with ExitStack() as stack:
        start = time.perf_counter()
        counters = Counters(stack, pids)
        samples = []
        for sec in range(1, args.seconds):
            time.sleep(max(0, start + sec - time.perf_counter()))
            rows = counters.snapshot(simple_panels=len(pids) == 6 and not args.mixed_panel)
            samples.append(dict(elapsed=time.perf_counter() - start, processes=rows))
    idle = samples[args.warmup - 1:]
    interval = idle[-1]["elapsed"] - idle[0]["elapsed"]
    summary = {}
    groups = {"all": range(len(pids))}
    if len(pids) > 1:
        groups.update(main=[0], js=range(1, 5), renderer=[5])
    for name, indices in groups.items():
        def total(s, key):
            return sum(s["processes"][i][key] for i in indices)
        def rate(key):
            return (total(idle[-1], key) - total(idle[0], key)) / interval
        summary[name] = {key: statistics.median(total(s, key) for s in idle) / 2**20
                         for key in ("private_ws", "ws", "private", *counters.gpu)}
        summary[name].update(cpu_pct=rate("ticks") / 1e5 / os.cpu_count(),
                             cycles_per_sec=rate("cycles"))
    return dict(pids=pids, logical_cpus=os.cpu_count(), warmup=args.warmup, interval=interval,
                median_mib_and_cpu=summary, samples=samples)


def hidden_layer(args, temp, env):
    # Simulate a full-screen app on the test display. Never change desktop power or send input.
    from plugin_render_isolation import layout, open_layer, read, responds, send
    root = Path(temp)
    (root / "main.js").write_text(
        "desk.layer('test',{w:256,h:256,hit:false,draw:['rect 0 0 256 256 0 #ff0000']});",
        encoding="utf-8")
    cmd = [str(args.exe.resolve(strict=True)), "--plugin-host"]
    with subprocess.Popen(cmd, cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          creationflags=subprocess.CREATE_NO_WINDOW) as proc:
        try:
            open_layer(proc, root)
            for full in [True, False]:
                state = layout()
                state["screens"][0]["full"] = full
                start = time.perf_counter()
                send(proc, t="event", name="@layout", data=state)
                # An intermediate notice can report the 1x1 backing bitmap after 30s.
                while True:
                    layer = json.loads(read(proc))["data"]["Windows"][0]
                    if layer["shown"] != full:
                        break
                if full:
                    data = sample(args, [proc.pid])
                else:
                    data["layer_us"] = int((time.perf_counter() - start) * 1e6)
                    hwnd = HANDLE(layer["hwnd"])
                    if not (layer["x"] < -20000 and layer["w"] == layer["h"] == 256 and responds(hwnd)):
                        raise RuntimeError("Layer failed to restore")
        finally:
            if proc.poll() is None:
                proc.kill()
    return data


def measure(args, temp):
    env = dict(os.environ, TEMP=temp, TMP=temp, APPDATA=temp, LOCALAPPDATA=temp,
               DG_IDLE_SECONDS=str(args.seconds), DESKGLAZE_RENDER="gpu", SWITCHER_SCALE="2")
    env.pop("DG_IDLE_PANELS", None)
    env.pop("DG_IDLE_WALL", None)
    env.pop("DG_IDLE_QHD", None)
    env.pop("DG_IDLE_MINUTES", None)
    env.pop("DG_IDLE_NOTIFY", None)
    env.pop("DG_IDLE_MIXED_PANEL", None)
    if args.notify:
        env["DG_IDLE_NOTIFY"] = "1"
    if args.mixed_panel:
        env["DG_IDLE_MIXED_PANEL"] = "1"
    if args.minutes:
        env["DG_IDLE_MINUTES"] = "1"
    if args.qhd:
        env.update(DG_IDLE_QHD="1", SWITCHER_SCALE="1.5")
    if args.wall:
        env["DG_IDLE_WALL"] = str(args.wall.resolve(strict=True))
    if args.pixels:
        env["DG_CANVAS_PIXELS"] = str(args.pixels.resolve())
    if args.hidden_layer:
        return hidden_layer(args, temp, env)
    if args.host:
        env.update(DG_IDLE_PANELS="1", DESKGLAZE_TEST_HOST=str(args.host.resolve(strict=True)))
    cmd = [str(args.exe.resolve(strict=True)), "--ignored", "--exact",
           "live::idle_profile::resident_group", "--nocapture", "--test-threads=1"]
    with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          creationflags=subprocess.CREATE_NO_WINDOW, text=True,
                          encoding="utf-8", errors="replace") as proc:
        display = "2560x1440" if args.qhd else "3840x2160"
        confirmed = False
        for line in proc.stdout:
            print(line.strip(), flush=True)
            if (f"DISPLAY {display} wall={str(bool(args.wall)).lower()}" in line
                    and (not args.minutes or "minutes=true" in line)):
                confirmed = True
            ready = re.search(r"RESIDENT (\[.*?\]) (\d+x\d+) (\w+)", line)
            if ready:
                break
        else:
            raise RuntimeError("Fixture failed to initialize")
        if (args.qhd or args.wall or args.minutes) and not confirmed:
            raise RuntimeError("Test executable did not confirm the requested workload")
        pids = json.loads(ready[1])
        if pids[0] != proc.pid or len(set(pids)) != (6 if args.host else 1):
            raise RuntimeError("Unexpected process group")
        data = sample(args, pids)
        out, _ = proc.communicate(timeout=30)
        restored = re.search(r"RESTORED (\w+)", out)
        wake = re.search(r"RESUMED (\d+) (\[.*?\])", out)
        if proc.returncode or not restored or not wake:
            raise RuntimeError(out)
        panels = json.loads(wake[2])
        if len(panels) != (4 if args.host else 0):
            raise RuntimeError("Unexpected number of restored plugin panels")
        if args.notify:
            if "NOTIFIED" not in out.splitlines():
                raise RuntimeError("Fixture did not confirm plugin notifications")
            data.update(notify=True)
        if args.mixed_panel:
            mixed = re.search(r"^MIXED ([0-9a-f]{16})$", out, re.MULTILINE)
            if not mixed:
                raise RuntimeError("Mixed panel frame hash missing")
            data.update(mixed_panel=True, panel_pixels=mixed[1])
        if args.minutes:
            bars = re.search(r"MINUTES (\[.*?\])", out)
            if not bars or len(json.loads(bars[1])) != (args.seconds - 1) // 60:
                raise RuntimeError("Minute redraws missing")
            data.update(minutes=True, bar_us=json.loads(bars[1]))
    return dict(data, dock=ready[2], display=display, wall=args.wall.name if args.wall else None, pixels=ready[3], restored=restored[1],
                dock_us=int(wake[1]), panels_us=panels)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True, help="release test binary, or app for --hidden-layer")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--host", type=Path, help="matching app binary for 4 panel plugins")
    mode.add_argument("--hidden-layer", action="store_true", help="exercise the app's embedded layer worker")
    parser.add_argument("--notify", action="store_true", help="wait for real plugin window messages with --host")
    parser.add_argument("--mixed-panel", action="store_true", help="draw multicolor bands, gaps and circles with --host")
    parser.add_argument("--seconds", type=int, default=52)
    parser.add_argument("--wall", type=Path, help="retain a desktop wallpaper sample in the UI fixture")
    parser.add_argument("--qhd", action="store_true", help="use a 2560x1440 screen at 150%% scaling")
    parser.add_argument("--fixed-names", action="store_true", help="copy executables to stable names in the isolated test directory")
    parser.add_argument("--minutes", action="store_true", help="redraw the top bar every 60 seconds")
    parser.add_argument("--warmup", type=int, default=32)
    parser.add_argument("--json", type=Path, required=True)
    parser.add_argument("--pixels", type=Path, help="new directory for the two Dock BGRA buffers")
    parser.add_argument("--baseline", type=Path, help="check matching workload and both Dock frames")
    args = parser.parse_args()
    if (args.notify or args.mixed_panel) and not args.host:
        parser.error("--notify and --mixed-panel require --host")
    if (args.wall or args.qhd) and args.hidden_layer:
        parser.error("--wall and --qhd require the Dock fixture")
    if args.minutes and (args.seconds <= 60 or args.hidden_layer):
        parser.error("--minutes requires the Dock fixture and more than 60 seconds")
    if not 1 <= args.warmup < args.seconds - 1:
        parser.error("warmup must allow at least two idle samples")
    if args.baseline and args.json.resolve() == args.baseline.resolve():
        parser.error("--json must not overwrite --baseline")
    if args.pixels:
        if args.hidden_layer:
            parser.error("--pixels requires the Dock fixture")
        args.pixels.mkdir(parents=True)
    args.json.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.json.resolve().parent) as temp:
        if args.fixed_names:
            name = "deskglaze-host.exe" if args.hidden_layer else "deskglaze-bench.exe"
            args.exe = shutil.copyfile(args.exe, Path(temp) / name)
            if args.host:
                args.host = shutil.copyfile(args.host, Path(temp) / "deskglaze-host.exe")
        data = measure(args, temp)
        data["image_names"] = [args.exe.name] + ([args.host.name] if args.host else [])
    args.json.write_text(json.dumps(data, indent=2), encoding="utf-8")
    if args.baseline:
        before = json.loads(args.baseline.read_text(encoding="utf-8"))
        if before.get("image_names", data["image_names"]) != data["image_names"]:
            print("Different executable names can affect memory. Recheck both builds with --fixed-names.", file=sys.stderr)
        if (len(before["pids"]) != len(data["pids"]) or len(before["samples"]) != len(data["samples"])
                or any(before.get(k) != data.get(k) for k in
                       ("logical_cpus", "warmup", "dock", "wall", "display", "minutes", "notify", "mixed_panel"))):
            raise RuntimeError("Different workload")
        if any(before.get(k) != data.get(k) for k in ("pixels", "restored")):
            raise RuntimeError("Dock frame hash mismatch. Run both builds with --pixels for inspection.")
        if before.get("panel_pixels") != data.get("panel_pixels"):
            raise RuntimeError("Mixed panel frame hash mismatch")
    print("Aggregate MiB, CPU % and cycles/s", data["median_mib_and_cpu"]["all"])
    for key in ("layer_us", "dock_us", "panels_us"):
        if key in data:
            print(key, data[key])
    if args.baseline:
        old = before["median_mib_and_cpu"]["all"]
        print("Change from baseline", {k: v - old[k] for k, v in data["median_mib_and_cpu"]["all"].items()})
