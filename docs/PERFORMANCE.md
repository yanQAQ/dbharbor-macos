# DBHarbor v1.0 性能基准报告

本报告记录 DBHarbor `1.0.0` 在 Apple Silicon macOS 上针对 **最终 Release `.app` / `.dmg` 产物** 的实测性能基线，覆盖冷启动耗时、安装包体积、10 万行查询与流式导出吞吐、以及虚拟化网格滚动响应。

---

## 1. 测试环境

| 项目     | 配置                                                                            |
| -------- | ------------------------------------------------------------------------------- |
| 设备     | Apple M1（arm64），16 GB 统一内存                                               |
| 操作系统 | macOS 26.5                                                                      |
| 构建配置 | Release（`lto = true`、`codegen-units = 1`、`opt-level = "s"`、`strip = true`） |
| 测试日期 | 2026-12-19                                                                      |
| 复现脚本 | `scripts/release-macos.sh` + `python3 scripts/benchmark.py`                     |

---

## 2. Release 产物核验与体积

| 指标                                | 实测结果                                                                     |
| ----------------------------------- | ---------------------------------------------------------------------------- |
| 应用版本 / Bundle ID                | `1.0.0` / `com.yanqaq.dbharbor`                                              |
| 最低支持系统                        | macOS 11.0（`LSMinimumSystemVersion`）                                       |
| 原生可执行文件体积                  | **15.47 MiB**（Mach-O arm64，含 6 类数据库纯 Rust 驱动）                     |
| `DBHarbor.app` 总体积               | **15.69 MiB**                                                                |
| `DBHarbor_1.0.0_aarch64.dmg`        | **8.19 MiB**（UDZO `zlib-level=9`）                                          |
| `codesign --verify --deep --strict` | 通过（本地构建为 ad-hoc 签名；配置证书后为 Developer ID + Hardened Runtime） |
| `hdiutil verify`                    | 通过（`checksum ... is VALID`）                                              |
| `shasum -a 256 -c SHA256SUMS.txt`   | 通过（`bundle/dmg/SHA256SUMS.txt` 同目录自检）                               |

---

## 3. 冷启动耗时（目标：< 1000 ms）

### 3.1 测量口径

- 使用 `scripts/benchmark.py` 预编译的单进程原生 Swift 探测器（`swiftc -O`）直接拉起真实 Release 二进制 `DBHarbor.app/Contents/MacOS/dbharbor`，消除外层脚本进程拉起误差；
- 每次启动指定独立隔离的临时 `HOME` 目录，确保 `~/Library/Application Support/com.yanqaq.dbharbor/` 应用数据目录完全不被触碰（注：macOS WebKit 缓存与偏好仍由系统按登录用户目录管理）；
- 探测器以 5 ms 周期轮询 `CGWindowListCopyWindowInfo([.optionOnScreenOnly])`，从 `process.run()` 计时到 macOS WindowServer 出现该进程屏幕可见主窗口（`layer == 0 && width >= 400`），并检测早退、测毕干净终止子进程，连续测 5 次独立进程。

### 3.2 实测结果

| 次数       | 耗时（ms）   | 说明                                                     |
| ---------- | ------------ | -------------------------------------------------------- |
| #1         | 1719.6       | 新构建二进制首次冷启动（含 macOS AMFI 验签与页缓存预热） |
| #2         | 524.6        | 独立进程冷启动                                           |
| #3         | 474.9        | 独立进程冷启动                                           |
| #4         | 509.3        | 独立进程冷启动                                           |
| #5         | 438.4        | 独立进程冷启动（最快）                                   |
| **中位数** | **509.3 ms** | **达标（< 1000 ms，裕量约 49%）**                        |

---

## 4. 10 万行 SQLite 查询、序列化与流式导出（Release）

### 4.1 测量口径

- 运行 `cargo test --release --lib benchmark_100k_sqlite_query_and_streaming_export -- --ignored --nocapture`（由 `scripts/benchmark.py` 自动触发）；
- 数据集：临时 SQLite 库单表 `bench_100k`，**100,000 行 × 5 列**（`INTEGER`、`TEXT` 含中文、`REAL`、`INTEGER` 布尔、`TEXT` ISO 时间戳），经只读连接打开；
- 分别测量：单次只读查询（`read_raw`）、IPC JSON 序列化（`serde_json::to_string`）以及有界通道流式整表导出（`export_table_streaming`）至 CSV、NDJSON、XLSX（纯 Rust 流式 Deflate ZIP OOXML）。

### 4.2 实测结果

| 阶段 / 格式          | 耗时（ms）   | 吞吐量（约）     | 产物大小（二进制 MiB） |
| -------------------- | ------------ | ---------------- | ---------------------- |
| 预生成 10 万行测试库 | 105.2 ms     | 95 万行/秒       | 本地临时 `.db`         |
| 只读查询 `read_raw`  | **69.0 ms**  | **145 万行/秒**  | 100,000 行内存态       |
| IPC JSON 序列化      | **46.2 ms**  | **216 万行/秒**  | 17.88 MiB JSON         |
| 流式导出 **CSV**     | **71.4 ms**  | **140 万行/秒**  | 5.39 MiB               |
| 流式导出 **NDJSON**  | **72.4 ms**  | **138 万行/秒**  | 9.97 MiB               |
| 流式导出 **XLSX**    | **360.6 ms** | **27.7 万行/秒** | 2.79 MiB（ZIP 压缩）   |

---

## 5. 10 万行结果虚拟化网格滚动（真实 WKWebView 冒烟）

- `e2e/main.tsx` 在每次真实 macOS 应用端到端冒烟（`scripts/db-fixtures.sh run python3 scripts/smoke.py`）中均通过 SQLite 与 PostgreSQL 递归 CTE 实际查回 100,000 行并送入 SQL 编辑器结果网格；
- 网格采用虚拟滚动，视口内**仅渲染 18 行 DOM 节点**（与总行数解耦）；
- 2026-12-19 v1.0.0 最终真实应用冒烟实测（382/382 全通过）：
  - **SQLite**：10 万行一次取回 **686 ms**，视口渲染 **18 行**，8 步跨区间跳转滚动最慢一步 **34 ms**；
  - **PostgreSQL**：10 万行一次取回 **688 ms**，视口渲染 **18 行**，8 步跨区间跳转滚动最慢一步 **34 ms**。

---

## 6. 复现方式

```bash
# 1. 构建并验证 Release .app 与 .dmg（同目录生成并自检 SHA256SUMS.txt）
scripts/release-macos.sh

# 2. 运行自动化性能基准（核验产物 + 5 次冷启动 + 10 万行 Release 查询与流式导出）
python3 scripts/benchmark.py

# 3. 运行真实 macOS 应用端到端冒烟（含 SQLite / PostgreSQL 10 万行网格滚动验证）
scripts/db-fixtures.sh up
scripts/db-fixtures.sh run python3 scripts/smoke.py
```

## 7. 全量 CSV 开发版回归测试

这一组是 Apple M1、16 GB、macOS 的 Rust 调试版单次测量，独立于前面的 Release 基线。使用临时 SQLite 文件和实际驱动、导出器，在独立只读会话内执行。数据由测试自动创建和清理。

| 用例                                                              | 结果                                      |
| ----------------------------------------------------------------- | ----------------------------------------- |
| 两张各有 10,000 行的表做 CROSS JOIN，输出递增整数和固定两字符文本 | 100,000,000 行，10 卷，每卷 10,000,000 行 |
| 含每卷表头的磁盘字节数                                            | 1,188,888,948 字节                        |
| 从发起导出到全部分卷写完                                          | 60.66 秒，约 165 万行/秒、18.69 MiB/s     |
| macOS `/usr/bin/time -l` 测得的单独测试进程最大常驻内存           | 28,295,168 字节，约 27 MiB                |

测试核对报告行数与卷数、每卷首尾记录、实际文件长度之和及按列内容算出的总字节数。该用例覆盖亿行输出，输入为小表，未计入远程网络、完整 UI 进程、多用户并发或宽行压力。单次结果不能用于竞品排名。

在仓库根目录运行以下命令。亿行用例需要另外预留约 1.2 GiB 临时空间。测内存时单独用 `/usr/bin/time -l` 启动 `cargo test --lib --no-run` 所报告的测试程序，传入 `hundred_million_join_csv --ignored --nocapture`，避免把编译器算进来。

```bash
cargo test --manifest-path src-tauri/Cargo.toml --lib hundred_million_join_csv -- --ignored --nocapture
cargo test --manifest-path src-tauri/Cargo.toml --lib large_csv_beyond_preview_cap -- --ignored --nocapture
scripts/db-fixtures.sh run cargo test --manifest-path src-tauri/Cargo.toml --lib editor::export::bulk -- --nocapture
```

102 万行回归用例检查全量 CSV 完成、普通导出超限及时报错。其他用例覆盖首行前取消、驱动退出、原文件保留、分卷核对、空字符串与换行、分页游标。服务型引擎测试需先启动本地数据库夹具。

### 7.1 服务型数据库关联导出

在同一台 Mac 上用 Docker 回环网络和只读账号运行 Rust 调试版，事实表 102 万行，维表 1 万行。每次导出三个字段，共 23,256,117 字节，按 50 万行分为三卷。计时包含建连、查询、传输和分卷落盘，核对数据的时间另计。测试期间机器上还在运行其他回归测试，以下数据用于验证本次功能及记录波动范围。

| 场景                                                  | 三次耗时（秒）      | 中位数（秒） | 普通整表导出从开始到超限退出的耗时（秒，单次） |
| ----------------------------------------------------- | ------------------- | ------------ | ---------------------------------------------- |
| PostgreSQL 16 同库双表 JOIN，全量路径用 COPY          | 1.989、1.761、1.696 | 1.761        | 6.230                                          |
| MySQL 8 同一实例的 factdb.fact 与 dimdb.dim 跨库 JOIN | 3.066、6.547、4.840 | 4.840        | 4.612                                          |

每次逐行核对 ID 唯一性、外键计算值和维表标签，检查所有 ID 都已出现，核对三卷行数与表头。普通导出超限时检查返回校验错误、未发布目标文件、同一会话能再次查询。这个用例未覆盖跨独立服务器的联合查询、生产负载、TLS 或广域网带宽限制。

可用 `python3 scripts/benchmark-join.py` 复测，附加 `--release` 可测优化构建。脚本使用本机已有的 `postgres:16-alpine` 和 `mysql:8.0` 镜像创建临时容器，只绑定 127.0.0.1 的随机端口，退出时停止并移除容器。它不读取应用保存的连接。

### 7.2 长查询交互

`scripts/db-fixtures.sh run python3 scripts/smoke.py` 在隔离的应用数据目录中启动 Tauri。此次真实窗口测试通过 389 项检查，包含首行返回前的计时、后台状态更新、取消后跳过下一条语句，以及 SQLite、MySQL、PostgreSQL 的分卷调用。Rust 层还验证了取消 PostgreSQL、MySQL 和 SQL Server 等待中的读取后可再次查询。

## 8. 两条独立连接的联合查询与导出

2026-12-21 在 Apple M1、16 GB、macOS 上使用 Release 配置的 Rust 测试程序和数据库驱动。PostgreSQL、MySQL 和 SQL Server 分别为本机 Docker 中的独立服务。表格中的时间是一次调用的观测值，从建立导出任务到关闭文件并发布为止，包含两条专用连接、查询、客户端关联及写文件。准备数据、用户界面和事后校验单独计时。部分测试期间本机也在编译或运行其他用例，数据用于检查完整性与资源消耗，没有控制缓存或统计多次运行分布。

### 8.1 亿行、32 列、单文件 gzip

| 测试                       | 首次观察到输出 | 发布完成   | 平均行/秒 | CSV 原始大小      | 磁盘文件        | 峰值 RSS |
| -------------------------- | -------------- | ---------- | --------- | ----------------- | --------------- | -------- |
| SQLite 物理表与 PostgreSQL | 0.180 秒       | 159.016 秒 | 628,868   | 111,966,769,075 B | 2,267,503,217 B | 50.4 MiB |
| PostgreSQL 与限速的 MySQL  | 19.190 秒      | 68.304 秒  | 1,464,043 | 111,966,769,065 B | 2,267,618,392 B | 78.1 MiB |

- SQLite 实际插入 100,000,000 行，生成耗时 98.04 秒，库大小为 14,163,709,952 B。左侧包含 ID、关联键和 14 列文本，右侧从 PostgreSQL 读取 10,000 个键及 15 列文本。解压到末尾检查 CRC、列数、行数、首尾记录及总字节数，耗时 110.63 秒。
- 第二轮由 PostgreSQL 的 `generate_series` 生成 1 亿个 ID 和关联键。MySQL 链路限速，代理记录的下行流量为 11,100,724 B。右侧 1 万行包含关联键和 29 列文本，客户端把它们与 PostgreSQL 的两列拼成 32 列。用时 68.488 秒解压，逐行比对 1 亿行的序号、左右键和所有文本。两轮表头别名相差 10 字节。
- 两轮的输入宽度、源库与传输量不同，不能据此判断数据库快慢。第二轮的约 112 GB 是本机展开后的 CSV，未通过限速链路传输这么多字节。
- 记录中的文本有大量重复，适合验证宽行处理、分批传输和压缩文件完整性。压缩率和吞吐不能代表随机字符串、二进制或高熵业务数据。两个亿行用例均使用 128 MiB 的右侧索引预算，右侧只有 1 万行，可以放入内存。磁盘索引用更小的独立用例验证。
- 首次输出是每 10 ms 轮询任务首次观察到已有写入批次的时间。峰值常驻内存取自 macOS `/usr/bin/time -l`，只统计测试进程，不包括数据库、代理、编译器或桌面 WebView。第二轮的校验也在测试进程内，RSS 含校验内存。

### 8.2 弱网、断线与取消

Python 代理仅监听回环地址，两个方向各增加约 80 ms 延迟，下行限制为 2 MiB/s。百万行用例将代理放在 PostgreSQL 链路，左侧生成 100 万条含 112 字节文本的记录，右侧 MySQL 提供 1,000 行。普通 CSV 的每一行都核对 ID、关联键、文本与右侧标签。断线和停滞用例在传输约 1 MiB 时注入故障，检查目标仍为原内容、没有导出临时文件，并通过原连接再次执行查询。取消计时从 Rust 接受取消请求开始，不能据此推断服务端释放资源的时刻。

| PostgreSQL 链路 | 首次观察到输出 | 完成或报错 | 检查结果                                            |
| --------------- | -------------- | ---------- | --------------------------------------------------- |
| 本机直连        | 0.106 秒       | 0.923 秒   | 100 万行，129,674,925 B，逐行核对通过               |
| 限速与延迟      | 2.014 秒       | 63.306 秒  | 100 万行，129,674,925 B，逐行核对通过               |
| 传输中断开      | —              | 2.266 秒   | 返回连接错误，原文件和会话检查通过                  |
| 暂停下行后取消  | —              | 2.996 秒   | 从请求取消到任务返回耗时 1 ms，原文件和会话检查通过 |

限速用例实际经过代理的下行数据为 128,783,897 B，仅传输这些数据的理论下限约为 61.41 秒。客户端关联后输出的字节数与网络传输量不同。网络测试使用本机 TCP 代理，没有配置真实丢包、乱序或 TLS。

### 8.3 回归与复测

Rust 串行运行 678 项通过，7 项单独启动的测试默认忽略。已单独运行本文的两个亿行用例及百万行弱网与故障用例。真实桌面窗口通过 396 项检查，脚本另做了 104 项独立核对。新增场景验证了 SQLite、MySQL 和 PostgreSQL 编辑器中的预览、重复键、返回保留结果、左连接全量导出，以及等待第一行期间的计时、取消和再次执行。Rust 层还验证了 PostgreSQL 与 MySQL、MySQL 与 SQL Server、SQL Server 与 PostgreSQL 三组跨服务预览。

在仓库根目录使用已启动的本机测试夹具。脚本只读取数据库，测试数据与导出文件放在独立临时目录，完成后释放。物理表用例启动前会检查是否有至少 33 GiB 空间。

```sh
python3 scripts/benchmark-wide.py --batches 100
scripts/db-fixtures.sh run python3 scripts/benchmark-network.py --release --wide --rows 100000000
scripts/db-fixtures.sh run python3 scripts/benchmark-network.py --release --rows 1000000
```

复测时可通过 `--binary` 指向 `cargo test --locked --release --lib --manifest-path src-tauri/Cargo.toml --no-run` 生成的测试程序，跳过编译。没有在同一设备上运行 Navicat，也没有两台物理远端机器、生产负载或真实公网抖动的测试结果。

## 9. PostgreSQL ER 图批量读取

在本机 Docker 的 PostgreSQL 16 上创建 100 张表，每张表 3 列，共 99 条外键。使用同一条只读连接，显式指定模式，连续对比 3 轮。每轮先逐表读取完整结构，再批量读取画图所需的列和关系。两条路径都从获取对象清单开始计时，直到 Rust 生成带布局的图。测试逐轮断言两张图完全相同。

| 读取方式 |   第 1 轮 |   第 2 轮 |   第 3 轮 |  中位耗时 |
| -------- | --------: | --------: | --------: | --------: |
| 逐表读取 | 662.86 ms | 680.06 ms | 700.12 ms | 680.06 ms |
| 批量读取 |  26.67 ms |  28.53 ms |  23.49 ms |  26.67 ms |

在这组样本中，批量读取的中位耗时减少约 96%。这是 Rust 调试构建的本机测试，未计入建连、IPC 和界面绘制。两条路径均未使用前端会话缓存。可在已启动测试夹具的环境中复测。

```sh
scripts/db-fixtures.sh run cargo test --manifest-path src-tauri/Cargo.toml --lib benchmark_postgres_er_100_tables -- --ignored --nocapture
```

## 10. 长对话、SQL 补全和首页加载

本机环境为 Apple M1、16 GB、macOS 26.5。两项耗时测试都在同一进程内用相同输入先跑原路径再跑新路径，预热 1 次，记录后续 5 次的中位数。数据由测试生成。

| 操作                                   |    优化前 |   优化后 | 耗时降幅 |
| -------------------------------------- | --------: | -------: | -------: |
| 3,000 轮对话中准备一次追问的上下文     | 35.316 ms | 0.425 ms |    98.8% |
| 同一模式下 3,000 张表首次构建 SQL 补全 | 999.90 ms | 23.91 ms |    97.6% |

- **历史回放**使用 Rust Release 测试程序和临时 SQLite 库。每轮包含问题、过程说明、工具记录和 4,096 字节的 ASCII 回答，合计 12,000 条消息。消息预算为 32,768 个估算 token。原路径读取全部记录再裁剪，新路径倒序读取到第一轮放不下为止，通过用户消息索引统计省略轮数。两条路径都保留最近 23 轮，逐轮断言消息和省略数相同。计时不含建库、建索引、远程请求或界面渲染。旧库首次打开时会补建索引。
- **SQL 补全**使用 Node.js 20.13.1 和 CodeMirror 的 PostgreSQL 方言，每张表 4 列。计时包含整理表和列、构建语言扩展。脚本核对全部表和列，并检查相同快照的第二次调用复用同一扩展。切换默认模式、方言和结构快照由 `pnpm cache:check` 另行验证。计时不含数据库读取、编辑器挂载或绘制。
- **首页加载**在上述对话改动完成后，用 Vite 6.4.6 的生产构建对比拆分编辑器前后的 JS。入口从 2,014.81 kB 降至 1,229.63 kB（减少 39.0%），gzip 后从 610.97 kB 降至 372.21 kB。首次打开 SQL 编辑器时再加载 591.23 kB 的模块，包含 CodeMirror 和四种格式化方言。上述数字衡量构建体积，实际启动和首次进入编辑器的耗时需要单独测量。

在仓库根目录复测，无需运行数据库服务或配置模型凭据。

```sh
cargo test --locked --manifest-path src-tauri/Cargo.toml --lib --release benchmark_chat_history_replay -- --ignored --nocapture
node scripts/benchmark-editor.mjs
pnpm cache:check
pnpm chat:check
pnpm build
```
