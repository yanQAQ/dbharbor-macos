#!/usr/bin/env python3
"""真实渠道手测（计划书 P6 验收标准第 5 条）：对着用户自己的渠道把 AI 助手走一遍。

渠道（连同 API Key）由用户事先在应用的「设置 → AI 渠道」里录入，密钥只在钥匙串里。
这个脚本和冒烟页从头到尾不接触密钥，也不新建、不修改、不删除用户录入的渠道。

和 scripts/smoke.py 的区别：
- 数据目录不删：用户录入的渠道就在里面。手测只建一条指向临时库的 SQLite 连接、几次对话，
  以及（测 OpenAI Chat Completions 协议时）从用户的渠道复制出来的一个渠道，跑完都由页面清掉。
- 连的是临时目录里的小库（三张表、各三行假数据），写操作只停在确认卡片上，不执行。
- 花的是用户的钱：每种协议问三句话，每句一到几次模型请求。动手之前先让渠道列一次模型
  （「测试连接」，不花 token），结果只作记录——不少网关没有这种协议的模型列表，列不出来也接着问。

用法：
    pnpm dev                                   # 先让 1420 端口上的开发服务器跑起来
    python3 scripts/real_channel.py            # 只测用户录入的那个渠道自己的协议
    python3 scripts/real_channel.py --protocols openai_chat
                                               # 指定协议：用户没有这个协议的渠道时，从它录入的渠道复制一份
                                               # 改成这个协议（密钥由后端从钥匙串带走），跑完删掉

开发版应用没有正式签名，重新编译之后系统就把它当成另一个程序：读以前存进钥匙串的密钥之前会弹授权框，
没人点就一直等。所以临时库放在固定路径——启动配置不变，应用就不会因为路径不同而重新链接；
页面停在「读渠道清单」时脚本会采样应用进程，确认是在等授权就打印提示。授权框上点「始终允许」，
之后同一个二进制不再问（改了 Rust 代码重新编译后又会问一次）。

跑之前把正在运行的 DBHarbor 关掉（两个实例会抢同一个数据目录），并先在内置浏览器里开一次
http://localhost:1420/e2e/ 预热（同冒烟：冒烟页第一次加载时开发服务器会补做一次依赖优化并重载
页面）。运行期间仓库根目录下任何文件都不要改。输出存进文件再看（管道里取不到退出码），
第一行是「真实渠道手测 N/N 通过」。手测的记录要留档，所以通过与未通过的检查都打印细节。
"""

from __future__ import annotations

import argparse
import http.server
import json
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import smoke  # noqa: E402 —— 复用冒烟的启动、收尾与几项核对

CONNECTION_NAME = "真实渠道手测"
# 临时库造数据时的分数：手测只提议修改、不执行，跑完之后它们应该原样还在
SCORES = (12.5, 7.0, 0.0)
SCHEMA = """
CREATE TABLE real_customers (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    email TEXT NOT NULL,
    score REAL NOT NULL DEFAULT 0
);
CREATE TABLE real_orders (
    id INTEGER PRIMARY KEY,
    customer_id INTEGER NOT NULL REFERENCES real_customers (id),
    amount REAL NOT NULL
);
CREATE TABLE real_tags (id INTEGER PRIMARY KEY, label TEXT NOT NULL);
INSERT INTO real_customers (id, name, email, score) VALUES
    (1, '松鼠', 'squirrel@example.com', 12.5),
    (2, '水獭', 'otter@example.com', 7),
    (3, '狐狸', 'fox@example.com', 0);
INSERT INTO real_orders (id, customer_id, amount) VALUES (1, 1, 30), (2, 1, 45.5), (3, 2, 9.9);
INSERT INTO real_tags (id, label) VALUES (1, 'alpha'), (2, 'beta'), (3, 'gamma');
"""


class Handler(http.server.BaseHTTPRequestHandler):
    """手测的回传服务。比冒烟多一种消息：页面走到哪一步了——真实渠道慢、还可能卡在别处，
    超时的时候要能看出停在哪里。请求体只能读一次，所以这里自己处理全部消息，不再转给冒烟的。"""

    def do_POST(self):  # noqa: N802 —— 名字由 http.server 规定
        length = int(self.headers.get("Content-Length", "0"))
        message = json.loads(self.rfile.read(length) or b"{}")
        kind = message.get("type")
        if kind == "launch":
            # 页面一打开就来取：手测的模式放在请求体里给它，不放进它的地址
            body = json.dumps(smoke.state["launch"], ensure_ascii=False)
        elif kind == "progress":
            stage = str(message.get("stage", ""))
            smoke.state.setdefault("progress", []).append(stage)
            print(f"… {stage}", flush=True)
            body = "{}"
        elif kind == "report":
            smoke.state["report"] = message
            smoke.state["done"].set()
            body = "{}"
        else:
            body = json.dumps({"error": f"手测不认识这种消息：{kind}"}, ensure_ascii=False)
        data = body.encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_args):
        pass


def blocked_on_keychain(pid: int) -> list[str]:
    """应用是不是停在等钥匙串的授权上：看它的线程栈里有没有安全框架的交互式授权。

    开发版应用没有正式签名，重新编译之后系统把它当成另一个程序：读以前存进钥匙串的项之前会弹授权框，
    没人点就一直等。`sample` 只读线程栈，不需要特别的权限。
    """
    try:
        result = subprocess.run(
            ["sample", str(pid), "2", "-mayDie"],
            capture_output=True,
            text=True,
            timeout=40,
        )
    except (OSError, subprocess.TimeoutExpired) as err:
        return [f"采样失败：{type(err).__name__}"]
    # 只看调用栈（Call graph 到 Total number 之间），不看后面"加载了哪些库"的清单；
    # 调用图的缩进很长，压成一个空格
    stack, inside = [], False
    for line in result.stdout.splitlines():
        if line.startswith("Call graph:"):
            inside = True
        elif line.startswith("Total number in stack"):
            inside = False
        if inside and any(m in line for m in ("SecKeychain", "SecItem", "Keychain", "UCAuth", "Security::")):
            stack.append(re.sub(r"[ +|!:]+", " ", line).strip()[:160])
    return stack[:8]


def waiting_for_keychain_approval() -> bool:
    """页面是不是停在等钥匙串的授权上：应用在跑，线程栈停在读钥匙串里密码的那一步。"""
    running = smoke.app_pids()
    return bool(running) and bool(blocked_on_keychain(running[0]))


def create_database(path: Path) -> None:
    """三张小表、各三行，全是编的。"""
    with sqlite3.connect(path) as connection:
        connection.executescript(SCHEMA)


def provider_ids() -> list[str]:
    """渠道配置里的渠道编号。这个文件里只有设置，没有密钥。"""
    if not smoke.PROVIDERS_PATH.exists():
        return []
    try:
        contents = json.loads(smoke.PROVIDERS_PATH.read_text())
    except json.JSONDecodeError:
        return []
    return sorted(str(item.get("id", "")) for item in contents.get("providers", []))


def extra_config_fields() -> list[str]:
    """渠道的配置文件里白名单以外的字段——多出任何字段都按疑似凭据报出来（规矩同冒烟）。"""
    if not smoke.PROVIDERS_PATH.exists():
        return []
    try:
        contents = json.loads(smoke.PROVIDERS_PATH.read_text())
    except json.JSONDecodeError as err:
        return [f"providers.json 不是 JSON：{err}"]
    # 不带着密钥的值来查（这个脚本不知道密钥），只查字段名
    return smoke.secret_findings(contents, [], "providers.json.", smoke.PROVIDER_CONFIG_KEYS)


def scores_of(path: Path) -> list[float]:
    """另开一条连接直接读临时库：写提议被取消之后分数应该原样还在。"""
    with sqlite3.connect(path) as connection:
        return [row[0] for row in connection.execute("SELECT score FROM real_customers ORDER BY id")]


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--protocols",
        default="",
        help="要测的协议，逗号分隔（anthropic、openai_chat……）；不给时只测用户录入的那个渠道自己的协议",
    )
    parser.add_argument("--timeout", type=int, default=1800, help="等待结果的上限（秒）")
    args = parser.parse_args()

    failures = 0

    def fail(name: str, detail: str) -> None:
        nonlocal failures
        failures += 1
        print(f"✗ {name} — {detail}")

    # ---- 前置：用户已经录入渠道；没有别的实例在跑（两个实例会抢同一个数据目录）----
    ids_before = provider_ids()
    if not ids_before:
        print(
            "✗ 前置：应用里一个渠道都没有 —— 先启动应用（pnpm tauri dev），在「设置 → AI 渠道」里"
            "新建并保存一个渠道，再跑手测"
        )
        return 1
    running = smoke.app_pids()
    if running:
        fail("前置", f"DBHarbor 正在运行（进程 {running}）：先把它关掉再跑手测")
        return 1

    # 固定路径：页面地址里有它，地址变了启动配置就变，应用会被重新链接（见文件开头的说明）
    work = Path(tempfile.gettempdir()) / "dbharbor-real"
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    db_path = work / "real.db"
    create_database(db_path)
    log_path = work / "tauri-dev.log"
    # 页面地址里只有回传地址和临时库的路径；手测的模式经 launch 消息给它
    protocols = [name.strip() for name in args.protocols.split(",") if name.strip()]
    smoke.state["launch"] = {
        "fixtures": None,
        "channel": None,
        "realChannel": {"protocols": protocols},
    }
    server = http.server.ThreadingHTTPServer(("127.0.0.1", smoke.REPORT_PORT), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()

    vite = None
    app = None
    try:
        if not smoke.vite_ready():
            vite = subprocess.Popen(
                ["pnpm", "dev"],
                cwd=smoke.ROOT,
                start_new_session=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            if not smoke.wait_vite():
                fail("启动前端开发服务器", "30 秒内 1420 端口没有就绪")
                return 1

        with log_path.open("wb") as log:
            app = smoke.launch_app(db_path, log)
            # 每 15 秒看一眼：页面停在「读渠道清单」、应用又停在读钥匙串上，就是在等系统弹的授权框——
            # 只提示一次，然后继续等（可能要等到有人回到电脑前）
            waited, hinted = 0, False
            while not smoke.state["done"].wait(15):
                waited += 15
                if waited >= args.timeout:
                    break
                steps = smoke.state.get("progress") or []
                if (
                    not hinted
                    and waited >= 45
                    and "读渠道清单" in steps
                    and not any("渠道清单读到了" in step for step in steps)
                    and waiting_for_keychain_approval()
                ):
                    print(
                        "⏳ 页面在等钥匙串的授权：请在系统的弹窗上点「始终允许」（可能要输入登录密码）。"
                        "开发版应用重新编译之后，读以前存进钥匙串的密钥都要这样授权一次",
                        flush=True,
                    )
                    hinted = True
            arrived = waited < args.timeout
            if not arrived:
                stuck = smoke.app_pids()
                fail(
                    "等待手测结果",
                    smoke.scrub(
                        f"{args.timeout} 秒内没有收到；页面走到：{smoke.state.get('progress') or '一步都没报到'}；"
                        f"连接配置里现在有这些连接：{smoke.config_connection_names()}；"
                        f"应用进程 {stuck}，线程栈里与钥匙串有关的："
                        f"{blocked_on_keychain(stuck[0]) if stuck else '进程已经不在'}；"
                        f"应用输出末尾：\n{smoke.tail(log_path)}"
                    ),
                )

        report = smoke.state["report"]
        if report is None:
            tail_of_output = smoke.scrub(f"输出末尾：\n{smoke.tail(log_path)}")
            if app is not None and app.poll() is not None:
                fail("应用启动", f"应用提前退出（代码 {app.returncode}）；{tail_of_output}")
            elif arrived:
                fail("应用启动", f"窗口开着但页面没有回报；{tail_of_output}")
        else:
            print(report.get("summary", "手测结果"))
            for item in report.get("checks", []):
                mark = "✓" if item["ok"] else "✗"
                print(f"{mark} {item['name']} — {smoke.scrub(str(item['detail']))}")
                if not item["ok"]:
                    failures += 1

        # ---- 独立核对：不依赖页面的回报 ----
        ids_after = provider_ids()
        if ids_after == ids_before:
            print(f"✓ 独立核对：用户录入的渠道原样都在，手测复制出来的渠道已经删掉（前后都是 {len(ids_before)} 个）")
        else:
            fail("独立核对：渠道清单", f"手测前 {ids_before}，手测后 {ids_after}")
        if CONNECTION_NAME in smoke.config_connection_names():
            fail("独立核对：连接配置", f"connections.json 里还有「{CONNECTION_NAME}」这条连接")
        else:
            print("✓ 独立核对：connections.json 里没有留下手测建的连接")
        # 钥匙串：手测建的连接（五个槽位）与复制出来的渠道（两项）都不该留下
        accounts = [
            f"connection:{connection_id}{suffix}"
            for connection_id in (report or {}).get("created", [])
            for suffix in smoke.SECRET_SUFFIXES
        ] + [
            f"provider:{provider_id}{suffix}"
            for provider_id in (report or {}).get("createdProviders", [])
            for suffix in (":key", ":headers")
        ]
        left = [account for account in accounts if smoke.keychain_exists(account)]
        if left:
            fail("独立核对：钥匙串", f"还在钥匙串里：{left}")
        elif accounts:
            print(f"✓ 独立核对：钥匙串里没有手测建的连接与渠道的残留（查了 {len(accounts)} 项）")
        else:
            print("独立核对：钥匙串：页面没有回报建了什么，未验证")
        extra = extra_config_fields()
        if extra:
            fail("独立核对：渠道的配置文件", "；".join(extra))
        else:
            print("✓ 独立核对：providers.json 里只有设置，没有白名单以外的字段（密钥只进钥匙串）")
        scores = scores_of(db_path)
        if scores == list(SCORES):
            print(f"✓ 独立核对：临时库里的数据没有被改动（分数仍是 {scores}）")
        else:
            fail("独立核对：临时库", f"分数变了：{scores}")
    finally:
        # 只收拾自己起的进程和临时目录。数据目录不动：用户录入的渠道就在里面
        smoke.stop(app)
        smoke.stop(vite)
        server.shutdown()
        smoke.kill_leftovers()
        shutil.rmtree(work, ignore_errors=True)

    print("全部通过" if failures == 0 else f"{failures} 项未通过")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
