#!/usr/bin/env python3
"""通过仅限本机的透明转发测试真实 PostgreSQL → MySQL 联合查询、慢网和中断。"""
import argparse
import asyncio
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


async def forward(reader, writer, rate, mode, counters):
    # 最多预读约 1 MiB，按到达时间延迟每个块。延迟可重叠，不逐包串行睡眠。
    loop = asyncio.get_running_loop()
    queue = asyncio.Queue(16)

    async def read():
        due = 0.0
        while True:
            data = await reader.read(65536)
            due = max(due, loop.time() + 0.080)
            if rate:
                due += len(data) / rate
            await queue.put((due, data))
            if not data:
                break

    producer = asyncio.create_task(read())
    n = 0
    try:
        while True:
            due, data = await queue.get()
            if not data:
                break
            await asyncio.sleep(max(0.0, due - loop.time()))
            n += len(data)
            if rate and n >= 1024 * 1024 and mode in ("cut", "cancel"):
                counters["faults"] += 1
                if mode == "cancel":
                    await asyncio.sleep(30)
                break
            writer.write(data)
            await writer.drain()
            if rate:
                counters["bytes"] += len(data)
    finally:
        producer.cancel()
        await asyncio.gather(producer, return_exceptions=True)
        writer.close()


async def test(mode, cmd, rows):
    loop = asyncio.get_running_loop()
    port_name = "DBHARBOR_TEST_MYSQL_PORT" if mode == "wide" else "DBHARBOR_TEST_POSTGRES_PORT"
    port = int(os.environ[port_name])
    counters = {"bytes": 0, "faults": 0}
    paths = set()

    async def handler(src, dst):
        worker = asyncio.current_task()
        paths.add(worker)
        try:
            remote, server = await asyncio.open_connection("127.0.0.1", port)
            tasks = [
                asyncio.create_task(forward(src, server, 0, mode, counters)),
                asyncio.create_task(forward(remote, dst, 2 * 1024 * 1024, mode, counters)),
            ]
            try:
                await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            finally:
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
                server.close()
        finally:
            dst.close()
            paths.discard(worker)

    proxy = await asyncio.start_server(handler, "127.0.0.1", 0)
    env = {**os.environ, "DBHARBOR_LINK_CASE": mode, "DBHARBOR_LINK_ROWS": str(rows)}
    if mode != "direct":
        env[port_name] = str(proxy.sockets[0].getsockname()[1])
    print(f"case={mode} rows={rows}", flush=True)
    start = loop.time()
    try:
        # 超时或手动中断也要清理未完成的输出，包括由 cargo 启动的子进程。
        with tempfile.TemporaryDirectory(prefix="dbharbor-link-") as folder:
            env["TMPDIR"] = folder
            proc = await asyncio.create_subprocess_exec(
                *cmd, cwd=ROOT, env=env, start_new_session=True
            )
            timeout = 300 + rows / 25000 if mode == "wide" else 120 + rows / 8000
            try:
                code = await asyncio.wait_for(proc.wait(), timeout=timeout)
            except BaseException:
                if proc.returncode is None:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    await proc.wait()
                raise
        if code:
            raise RuntimeError(f"{mode} failed ({code})")
        if mode == "wide" and counters["bytes"] < 10 * 1024**2:
            raise RuntimeError("没有经过限速的 MySQL 连接")
        if mode in ("cancel", "cut") and counters["faults"] == 0:
            raise RuntimeError("没有触发预设的故障")
    finally:
        proxy.close()
        await proxy.wait_closed()
        for task in list(paths):
            task.cancel()
        await asyncio.gather(*list(paths), return_exceptions=True)
    print(f"case={mode} {counters} wall={loop.time() - start:.3f}s", flush=True)


async def main(args):
    if not all(os.environ.get(f"DBHARBOR_TEST_{db}_PORT") for db in ("MYSQL", "POSTGRES")):
        raise SystemExit("请使用 scripts/db-fixtures.sh run python3 scripts/benchmark-network.py")
    if args.binary:
        cmd = [str(args.binary.resolve())]
    else:
        cmd = ["cargo", "test", "--locked", "--lib", "--manifest-path", "src-tauri/Cargo.toml"]
        if args.release:
            cmd.append("--release")
        subprocess.run([*cmd, "--no-run"], cwd=ROOT, check=True)
    cmd += ["weak_link_join_csv"]
    if not args.binary:
        cmd += ["--"]
    cmd += ["--ignored", "--nocapture"]
    for mode in (["wide"] if args.wide else ["direct", "slow", "cut", "cancel"]):
        await test(mode, cmd, args.rows)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--rows", type=int, default=1_000_000)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--wide", action="store_true",
                        help="改测 32 列 gzip 全量导出，MySQL 维表链路限速，逐行核对结果")
    options = parser.parse_args()
    if options.wide and shutil.disk_usage(tempfile.gettempdir()).free < 4 * 1024**3 + 40 * options.rows:
        parser.error("临时空间不足")
    if options.rows < 20_000:
        parser.error("至少需要 20000 行来触发网络故障")
    asyncio.run(main(options))
