"""Run the Windows runtime regression suite on a desktop with hardware graphics.

python tests/runtime_perf.py --scales 1 1.25 1.5 2 2.5 --json before.json
python tests/runtime_perf.py --scales 1 1.25 1.5 2 2.5 --baseline before.json --json after.json
Timings cover application work and submission, not actual display frame intervals.
"""
import argparse
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[1]


def build():
    result = subprocess.run(
        ["cargo", "test", "--locked", "--release", "--bin", "deskglaze",
         "--no-run", "--message-format=json-render-diagnostics"],
        cwd=ROOT, stdout=subprocess.PIPE, check=True)
    for line in result.stdout.splitlines():
        item = json.loads(line)
        if (item["reason"] == "compiler-artifact" and item["target"]["name"] == "deskglaze"
                and item["profile"]["test"] and item["executable"]):
            return item["executable"]
    raise RuntimeError("Cargo did not report the DeskGlaze test binary")


def collect(report, scale, log):
    # A test executable built before SWITCHER_SCALE may silently use 1.25.
    mode = re.search(r"\bbackend=\d+ scale=([\d.]+) glass=\w+(?: arch=\w+ debug=\w+)?", log)
    if not mode or float(mode[1]) != scale:
        raise RuntimeError(f"Expected simulated scale {scale:g}, check the test binary")
    key = f"{scale:g}x"
    if report["modes"].setdefault(key, mode[0]) != mode[0]:
        raise RuntimeError(f"Rendering mode changed during the {key} run")
    for name, size, digest, hits in re.findall(r"\bFRAME (\w+) (\d+x\d+) ([\da-f]+) hits=(\d+)", log):
        report["frames"][f"{key}/{name}"] = dict(size=size, hash=digest, hits=int(hits))
    metrics = report["metrics"]
    for name, count, runs, fields in re.findall(r"\bTIME (\w+) (\d+) (\d+) (.+)", log):
        values = {k: float(v) for k, v in re.findall(r"(\w+)=([\d.]+)", fields)}
        for field in ("read", "write"):
            values[field + "_bytes"] = int(values.pop(field))
        metrics[f"{key}/{name}/{count}windows/{runs}runs"] = values
    for stage, fields in re.findall(r"\bRES (\w+) (.+)", log):
        values = {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", fields)}
        gpu = re.search(r"gpu_KiB=Some\(\((\d+), (\d+)\)\)", fields)
        if gpu:
            values.update(gpu_local_KiB=int(gpu[1]), gpu_nonlocal_KiB=int(gpu[2]))
        metrics[f"{key}/resources/{stage}"] = values


def compare(report, baseline):
    if report["modes"] != baseline["modes"]:
        raise ValueError("Baseline must use the same scales, rendering backend, glass, architecture and build mode")
    if report["frames"] != baseline["frames"]:
        keys = report["frames"].keys() | baseline["frames"].keys()
        changed = [k for k in sorted(keys) if report["frames"].get(k) != baseline["frames"].get(k)]
        raise ValueError(f"Frame pixels, geometry or hit counts changed: {changed}")
    missing = report["metrics"].keys() ^ baseline["metrics"].keys()
    if missing:
        raise ValueError(f"Inconsistent measurements: {sorted(missing)}")
    print("Changes since baseline (current minus baseline):")
    for name, values in report["metrics"].items():
        old = baseline["metrics"].get(name, {})
        delta = [f"{k}={v - old[k]:+.3f}" for k, v in values.items() if k in old and v != old[k]]
        if delta:
            print(name, *delta)


def run(exe, folder, scales=(1.25,)):
    env = dict(os.environ, APPDATA=folder, LOCALAPPDATA=folder, TEMP=folder, TMP=folder,
               DESKGLAZE_RENDER="gpu", SWITCHER_STRESS="1")
    env.pop("DG_FX_COLD", None)
    env.pop("SWITCHER_SCALE", None)
    env.pop("SWITCHER_FRAMES", None)
    report = {"modes": {}, "metrics": {}, "frames": {}}

    def case(name, *, ignored=False, cold=False, scale=None):
        args = [exe, "--exact", name, "--test-threads=1", "--nocapture"]
        if ignored:
            args.append("--ignored")
        case_env = env.copy()
        if cold:
            case_env["DG_FX_COLD"] = "1"
        if scale is not None:
            case_env["SWITCHER_SCALE"] = str(scale)
        result = subprocess.run(args, cwd=ROOT, env=case_env,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        output = result.stdout.decode("utf-8", errors="replace")
        print(output, end="", flush=True)
        result.check_returncode()
        if "test result: ok. 1 passed;" not in output:
            raise RuntimeError(f"Missing test: {name}")
        return output

    for name in [
        "launcher::tests::apps_cache_list_reads_only_bounded_metadata",
        "app::tests::apps_inbox_discards_closed_sessions_and_waits_for_shell",
        "layer::tests::layout_events_coalesce_and_window_bounds_expire",
        "layer::worker::tests::idle_canvas_waits_for_messages_without_polling",
        "raster::tests::closing_panel_keeps_island_and_rejects_late_pixels",
        "tasks::tests::shot_cache_fifty_full_frames_stay_within_runtime_budget",
        "tasks::tests::shot_cache_bounds_bytes_and_tracks_reads_replacements_and_removals",
        "tasks::tests::shot_cache_prefers_currently_minimized_windows_over_newer_visible_frames",
        "wincard::tests::shot_bitmap_reuses_only_the_same_frame_and_does_not_pin_pixels",
    ]:
        case(name)

    log = case("launcher::tests::apps_cache_first_frame_benchmark", ignored=True)
    for size, full, listing in re.findall(r"apps\.cache (\d+x\d+) .*?full ([\d./]+), list ([\d./]+)", log):
        for name, pair in (("full", full), ("list", listing)):
            p50, p95 = map(float, pair.split("/"))
            report["metrics"][f"apps/{size}/{name}"] = dict(p50_ms=p50, p95_ms=p95)
    case("app::switcher_bench::display_power_pauses_frames_and_respects_capture_settings_on_wake", ignored=True)
    case("app::switcher_bench::dock_and_switcher_request_dwm_even_with_cached_frames", ignored=True)
    # Only the Dock and switcher profiles use the simulated scale.
    for scale in scales:
        collect(report, scale, case("app::switcher_bench::dock_motion_profile", ignored=True, scale=scale))
        collect(report, scale, case("app::switcher_bench::dock_preview_profile", ignored=True, scale=scale))
    timings = {True: [], False: []}
    # Each first submission needs a fresh device. Alternate the order to limit drift.
    for i in range(3):
        for cold in (i % 2 == 0, i % 2 != 0):
            log = case("fx::tests::minimize_first_frame_profile", ignored=True, cold=cold)
            timings[cold].append(int(re.search(r"first_submit_us=(\d+)", log)[1]))
    cold_us, warm_us = median(timings[True]), median(timings[False])
    print("FX median first_submit_us", "cold", cold_us, "warm", warm_us)
    report["metrics"]["fx/median_first_submit"] = dict(cold_us=cold_us, warm_us=warm_us)
    for scale in scales:
        log = case("app::switcher_bench::switcher_profile", ignored=True, scale=scale)
        for stage in ("closed", "repeat"):
            if not re.search(rf"RES {stage} .* shots=0\b", log):
                raise RuntimeError(f"Missing sample or retained preview bitmaps at {stage}")
        collect(report, scale, log)
        for name in ("dock0", "dock1", "dock2", "open", "right", "hover", "minimized"):
            key = f"{scale:g}x/{name}"
            if key not in report["frames"]:
                raise RuntimeError(f"Missing frame sample: {key}")
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--exe", type=Path, help="Use a prebuilt Rust test binary (not the desktop executable)")
    parser.add_argument("--scales", type=float, nargs="+", metavar="SCALE", default=[1.25],
                        choices=[n / 4 for n in range(4, 17)],
                        help="Dock and Alt+Tab scales on 2560x1600, 1 to 4 in steps of 0.25 (default 1.25)")
    parser.add_argument("--json", type=Path, help="Write the measurements to a JSON file")
    parser.add_argument("--baseline", type=Path, help="Compare with a previous JSON report from the same machine")
    args = parser.parse_args()
    if args.json and args.baseline and args.json.resolve() == args.baseline.resolve():
        parser.error("--json must not overwrite --baseline")
    previous = json.loads(args.baseline.read_text(encoding="utf-8")) if args.baseline else None
    if args.baseline and not all(key in previous for key in ("modes", "frames", "metrics")):
        parser.error("Baseline must be a complete report from this version of runtime_perf.py")
    binary = args.exe.resolve(strict=True) if args.exe else build()
    with TemporaryDirectory(prefix="deskglaze-perf-") as temp:
        result = run(binary, temp, tuple(dict.fromkeys(args.scales)))
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    if args.baseline:
        compare(result, previous)
