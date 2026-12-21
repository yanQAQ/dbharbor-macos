#!/usr/bin/env python3
"""生成最多 1 亿条物理记录，联合查询只读 PostgreSQL 夹具，导出后流式核验 gzip。"""
import argparse
import gzip
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def seed(folder, batches):
    db = folder / "wide.sqlite"
    start = time.monotonic()
    conn = sqlite3.connect(db)
    try:
        conn.executescript("""
            PRAGMA synchronous=OFF;
            PRAGMA journal_mode=OFF;
            PRAGMA cache_size=-32768;
            CREATE TABLE nums(n INTEGER PRIMARY KEY);
            WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<10000)
              INSERT INTO nums SELECT i FROM seq;
        """)
        cols = ",".join(f"c{i:02} TEXT" for i in range(14))
        values = ",".join(f"'value-{i:02}'" for i in range(14))
        conn.execute(f"CREATE TABLE fact(id INTEGER PRIMARY KEY,k INTEGER,{cols})")
        names = ",".join(f"c{i:02}" for i in range(14))
        for batch in range(batches):
            if shutil.disk_usage(folder).free < 8 * 1024**3:
                raise RuntimeError("临时空间不足")
            conn.execute(f"""INSERT INTO fact(k,{names})
                SELECT b.n,{values} FROM nums a CROSS JOIN nums b WHERE a.n<=100""")
            conn.commit()
            if (batch + 1) % 10 == 0 or batch + 1 == batches:
                print(
                    "seed_rows", (batch + 1) * 1_000_000, "db_bytes", db.stat().st_size,
                    "elapsed_s", round(time.monotonic() - start, 2), flush=True,
                )
    finally:
        conn.close()


def verify(path, rows):
    # 此数据集没有字段内换行。读到 EOF 使 gzip 检查 CRC，另核对首尾、列数和总字节数。
    start = time.monotonic()
    expected = b",".join(f"value-{i:02}".encode() for i in range(14))
    payload = b",".join(bytes([65 + j]) * 64 for j in range(15))

    def line(i, k):
        return f"{i},{k},".encode() + expected + f",{k},".encode() + payload + b"\n"

    with gzip.open(path, "rb") as f:
        header = f.readline()
        first = f.readline()
        if len(header.strip().split(b",")) != 32 or first != line(1, 1):
            raise ValueError("表头或第一行不符")
        last = first
        size = len(header) + len(first)
        count = 1
        while data := f.read(4 * 1024 * 1024):
            size += len(data)
            count += data.count(b"\n")
            last = (last + data[-2048:])[-2048:]
        if count != rows or not last.endswith(line(rows, 10000)):
            raise ValueError("行数或最后一行不符")
    digits = sum(len(str(i)) for i in range(1, 10001)) * (rows // 10000)
    ids = sum(
        (min(rows, 10**i - 1) - 10**(i - 1) + 1) * i for i in range(1, len(str(rows)) + 1)
    )
    if size != len(header) + rows * (len(line(1, 1)) - 3) + digits * 2 + ids:
        raise ValueError("解压后的 CSV 长度不符")
    print(
        "verified_rows", count, "raw_bytes", size, "gzip_bytes", path.stat().st_size,
        "verification_s", round(time.monotonic() - start, 2), flush=True,
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--batches", type=int, choices=range(1, 101), default=100, metavar="1..100")
    parser.add_argument("--binary", type=Path, help="已编译的测试程序")
    args = parser.parse_args()
    if shutil.disk_usage(tempfile.gettempdir()).free < (9 + 0.24 * args.batches) * 1024**3:
        raise SystemExit("可用临时空间不足")
    if args.binary:
        cmd = [str(args.binary.resolve()), "wide_cross_source_csv"]
    else:
        cmd = [
            "cargo", "test", "--locked", "--lib", "--release",
            "--manifest-path", "src-tauri/Cargo.toml", "wide_cross_source_csv", "--",
        ]
    # 先检查夹具，避免生成大库后才发现服务未启动。
    subprocess.run(["scripts/db-fixtures.sh", "run", "true"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory(prefix="dbharbor-wide-") as tmp:
        directory = Path(tmp)
        seed(directory, args.batches)
        rows = args.batches * 1_000_000
        subprocess.run(
            ["scripts/db-fixtures.sh", "run", *cmd, "--ignored", "--nocapture"],
            cwd=ROOT, check=True,
            env={**os.environ, "DBHARBOR_WIDE_DIR": tmp, "DBHARBOR_WIDE_ROWS": str(rows)},
        )
        verify(directory / "joined.csv.gz", rows)
