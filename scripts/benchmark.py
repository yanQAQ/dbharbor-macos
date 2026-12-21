#!/usr/bin/env python3
"""DBHarbor v1.0 真实性能基准脚本。

测量并输出：
1. Release `.app` / `.dmg` 产物核验（体积、Info.plist、codesign、hdiutil verify、SHA256SUMS.txt）；
2. 真实 Release 二进制冷启动耗时（5 次独立进程启动 → macOS WindowServer 屏幕上主窗口出现，目标 < 1000 ms；
   通过隔离临时 HOME 保护用户真实 `Application Support/com.yanqaq.dbharbor/` 应用数据目录不被触碰，
   注：macOS WebKit/Caches 仍由系统按登录用户目录管理）；
3. 10 万行 SQLite 端到端查询、JSON 序列化与流式导出（CSV / NDJSON / XLSX）吞吐与产物大小（Release 构建）；
4. 输出结构化 JSON 与人类可读汇总，供 docs/PERFORMANCE.md 留档。
"""

from __future__ import annotations

import json
import os
import plistlib
import platform
import re
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BUNDLE_DIR = ROOT / "src-tauri" / "target" / "release" / "bundle"
APP_PATH = BUNDLE_DIR / "macos" / "DBHarbor.app"
BINARY_PATH = APP_PATH / "Contents" / "MacOS" / "dbharbor"

# 预编译一次 Swift 启动与窗口探测器：在单个原生进程内启动目标二进制并按 5ms 轮询屏幕上主窗口，
# 消除 Python 与探针之间的进程拉起误差；若子进程早退立刻失败，结束时干净终止子进程。
LAUNCH_PROBE_SWIFT = """
import CoreGraphics
import Foundation

guard CommandLine.arguments.count >= 4 else {
    fputs("usage: probe <binary> <fake_home> <timeout_ms>\\n", stderr)
    exit(2)
}

let binaryPath = CommandLine.arguments[1]
let fakeHome = CommandLine.arguments[2]
let timeoutMs = Int(CommandLine.arguments[3]) ?? 10000

let process = Process()
process.executableURL = URL(fileURLWithPath: binaryPath)
var env = ProcessInfo.processInfo.environment
env["HOME"] = fakeHome
process.environment = env
process.standardOutput = FileHandle.nullDevice
process.standardError = FileHandle.nullDevice

let start = DispatchTime.now().uptimeNanoseconds
do {
    try process.run()
} catch {
    fputs("failed to launch: \\(error)\\n", stderr)
    exit(4)
}

let targetPid = process.processIdentifier
let deadline = start + UInt64(timeoutMs) * 1_000_000
var foundMs: Double? = nil

while DispatchTime.now().uptimeNanoseconds < deadline {
    if !process.isRunning {
        fputs("process exited early with status \\(process.terminationStatus)\\n", stderr)
        exit(3)
    }
    let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? []
    for w in list {
        let pid = w[kCGWindowOwnerPID as String] as? Int32 ?? -1
        let layer = w[kCGWindowLayer as String] as? Int ?? -1
        let bounds = w[kCGWindowBounds as String] as? [String: Any] ?? [:]
        let width = Int(bounds["Width"] as? Double ?? 0)
        if pid == targetPid && layer == 0 && width >= 400 {
            foundMs = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000.0
            break
        }
    }
    if foundMs != nil {
        break
    }
    usleep(5_000)
}

if process.isRunning {
    process.terminate()
    let waitDeadline = DispatchTime.now().uptimeNanoseconds + 5_000_000_000
    while process.isRunning && DispatchTime.now().uptimeNanoseconds < waitDeadline {
        usleep(10_000)
    }
    if process.isRunning {
        kill(targetPid, SIGKILL)
        process.waitUntilExit()
    }
}

if let ms = foundMs {
    print(String(format: "%.1f", ms))
    exit(0)
}
fputs("timed out waiting for on-screen window\\n", stderr)
exit(1)
"""


def find_dmg() -> Path | None:
    dmg_dir = BUNDLE_DIR / "dmg"
    if not dmg_dir.is_dir():
        return None
    matches = sorted(dmg_dir.glob("DBHarbor_*.dmg"))
    return matches[0] if matches else None


def dir_size_bytes(path: Path) -> int:
    total = 0
    for root, _, files in os.walk(path):
        for name in files:
            p = Path(root) / name
            if not p.is_symlink():
                total += p.stat().st_size
    return total


def check_artifacts() -> dict[str, object]:
    if not APP_PATH.is_dir() or not BINARY_PATH.is_file():
        raise FileNotFoundError(f"找不到 Release 产物 {APP_PATH}，请先运行 scripts/release-macos.sh")
    dmg = find_dmg()
    if dmg is None:
        raise FileNotFoundError(f"找不到 DMG 产物（检查 {BUNDLE_DIR / 'dmg'}）")

    plist_path = APP_PATH / "Contents" / "Info.plist"
    with plist_path.open("rb") as f:
        info = plistlib.load(f)

    cs = subprocess.run(
        ["codesign", "--verify", "--deep", "--strict", str(APP_PATH)],
        capture_output=True,
        text=True,
    )
    cs_info = subprocess.run(
        ["codesign", "-dv", "--verbose=2", str(APP_PATH)],
        capture_output=True,
        text=True,
    )
    dmg_verify = subprocess.run(
        ["hdiutil", "verify", str(dmg)],
        capture_output=True,
        text=True,
    )
    sums_file = dmg.parent / "SHA256SUMS.txt"
    sums_ok = False
    if sums_file.is_file():
        sums_res = subprocess.run(
            ["shasum", "-a", "256", "-c", "SHA256SUMS.txt"],
            cwd=str(dmg.parent),
            capture_output=True,
            text=True,
        )
        sums_ok = sums_res.returncode == 0

    return {
        "appPath": str(APP_PATH),
        "dmgPath": str(dmg),
        "version": info.get("CFBundleShortVersionString"),
        "identifier": info.get("CFBundleIdentifier"),
        "minSystemVersion": info.get("LSMinimumSystemVersion"),
        "binarySizeMiB": round(BINARY_PATH.stat().st_size / (1024 * 1024), 2),
        "appSizeMiB": round(dir_size_bytes(APP_PATH) / (1024 * 1024), 2),
        "dmgSizeMiB": round(dmg.stat().st_size / (1024 * 1024), 2),
        "codesignOk": cs.returncode == 0,
        "codesignDetail": (cs_info.stderr or cs_info.stdout).strip(),
        "dmgVerifyOk": dmg_verify.returncode == 0,
        "sha256VerifyOk": sums_ok,
    }


def benchmark_cold_start(runs: int = 5) -> dict[str, object]:
    tmp = Path(tempfile.mkdtemp(prefix="dbharbor-bench-"))
    try:
        src = tmp / "probe.swift"
        probe_bin = tmp / "probe"
        src.write_text(LAUNCH_PROBE_SWIFT, encoding="utf-8")
        subprocess.run(["swiftc", "-O", str(src), "-o", str(probe_bin)], check=True)

        samples_ms: list[float] = []
        for idx in range(runs):
            fake_home = tmp / f"home_{idx}"
            (fake_home / "Library" / "Application Support").mkdir(parents=True)
            res = subprocess.run(
                [str(probe_bin), str(BINARY_PATH), str(fake_home), "10000"],
                capture_output=True,
                text=True,
            )
            if res.returncode != 0:
                detail = (res.stderr or res.stdout).strip()
                raise RuntimeError(f"第 {idx + 1} 次冷启动探测失败（exit={res.returncode}）：{detail}")
            samples_ms.append(round(float(res.stdout.strip()), 1))
            time.sleep(0.3)

        return {
            "runs": runs,
            "samplesMs": samples_ms,
            "minMs": min(samples_ms),
            "medianMs": round(statistics.median(samples_ms), 1),
            "maxMs": max(samples_ms),
            "under1000Ms": statistics.median(samples_ms) < 1000.0,
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def benchmark_100k_rust() -> dict[str, object]:
    env = {
        **os.environ,
        "PATH": f"/opt/homebrew/bin:/usr/local/bin:{os.environ['HOME']}/.cargo/bin:{os.environ.get('PATH', '')}",
    }
    res = subprocess.run(
        [
            "cargo",
            "test",
            "--release",
            "--manifest-path",
            str(ROOT / "src-tauri" / "Cargo.toml"),
            "--lib",
            "benchmark_100k_sqlite_query_and_streaming_export",
            "--",
            "--ignored",
            "--nocapture",
        ],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    combined = res.stdout + "\n" + res.stderr
    m = re.search(r"BENCH_100K_JSON=(\{.*\})", combined)
    if not m:
        raise RuntimeError(f"未在 Rust 基准输出中找到 BENCH_100K_JSON：\n{combined}")
    return json.loads(m.group(1))


def machine_info() -> dict[str, str]:
    chip = subprocess.run(
        ["sysctl", "-n", "machdep.cpu.brand_string"],
        capture_output=True,
        text=True,
    ).stdout.strip()
    mem_bytes = subprocess.run(
        ["sysctl", "-n", "hw.memsize"],
        capture_output=True,
        text=True,
    ).stdout.strip()
    mem_gb = f"{int(mem_bytes) // (1024 ** 3)} GB" if mem_bytes.isdigit() else "unknown"
    os_ver = subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip()
    return {
        "os": f"macOS {os_ver}",
        "arch": platform.machine(),
        "cpu": chip or platform.processor(),
        "memory": mem_gb,
    }


def main() -> int:
    print("1/3 核验 Release .app / .dmg 与 SHA256SUMS.txt 产物…", flush=True)
    artifacts = check_artifacts()
    print(json.dumps(artifacts, ensure_ascii=False, indent=2), flush=True)

    print("\n2/3 测量真实 Release DBHarbor.app 冷启动耗时（5 次独立进程）…", flush=True)
    cold_start = benchmark_cold_start(5)
    print(json.dumps(cold_start, ensure_ascii=False, indent=2), flush=True)

    print("\n3/3 运行 Release 模式 10 万行 SQLite 查询 + 序列化 + 流式导出（CSV/NDJSON/XLSX）基准…", flush=True)
    bench_100k = benchmark_100k_rust()
    print(json.dumps(bench_100k, ensure_ascii=False, indent=2), flush=True)

    report = {
        "machine": machine_info(),
        "artifacts": artifacts,
        "coldStart": cold_start,
        "rows100k": bench_100k,
    }
    print("\n=== BENCHMARK_REPORT_JSON ===")
    print(json.dumps(report, ensure_ascii=False, indent=2))
    if not artifacts["codesignOk"]:
        raise SystemExit("codesign verify failed")
    if not artifacts["dmgVerifyOk"]:
        raise SystemExit("hdiutil verify failed")
    if not artifacts["sha256VerifyOk"]:
        raise SystemExit("SHA256SUMS.txt verify failed")
    if not cold_start["under1000Ms"]:
        raise SystemExit(f"冷启动中位数超 1000ms: {cold_start}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
