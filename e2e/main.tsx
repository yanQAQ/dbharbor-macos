/**
 * 真实应用冒烟页：在 Tauri 的 WebView 里挂载真正的 AppShell，用脚本把主流程走一遍，
 * 每一步的结果回传给 scripts/smoke.py。只用于开发验证，不进入打包产物。
 *
 * 由 scripts/smoke.py 启动，需要两个查询参数：report=回传地址，db=测试库路径。Docker 夹具在跑时
 * 还会对 MySQL、PostgreSQL（以及可选的 MariaDB）各走一遍。夹具的连接信息与 AI 渠道场景用的
 * mock 渠道信息（测试用的密钥）不放在页面地址里：页面打开后经请求体向回传地址取。
 * 应用用的是脚本隔离出来的一次性数据目录（经环境变量交给应用），不是用户真正的那个。
 * AI 渠道的场景只对着那个 mock 渠道发请求，不碰任何真实渠道。
 * 页面自己查不了的东西（钥匙串、配置文件）通过回传地址请脚本代查。
 */
import { nextLargeGrid, scrollLargeGrid, verifyGridSelection } from "./resultGrid";
import { startCompletion } from "@codemirror/autocomplete";
import { EditorView } from "@codemirror/view";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { AppShell } from "@/app/AppShell";
import { Markdown } from "@/features/ai/Markdown";
import { applyLocale, localeCodes, translate } from "@/lib/i18n";
import { APP_VERSION } from "@/lib/version";
import { ensureConnected } from "@/features/editor/run";
import { isWrite } from "@/features/editor/shared";
import { emptyProviderSettings } from "@/features/settings/providers";
import { AppError, toAppError, type ErrorCode } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import { invoke, isTauri } from "@/lib/tauri";
import { applyTheme, readThemePreference } from "@/lib/theme";
import type {
  AlterOp,
  ChatRequest,
  ColumnFilter,
  ConnectionConfig,
  ColumnRule,
  ConnectionInput,
  DbCell,
  DbObject,
  ErDiagram,
  ExecutionReport,
  ExportRequest,
  GenerateRequest,
  ImportMapping,
  ImportOptions,
  ManagedKind,
  Proposal,
  ProviderInput,
  ProviderProtocol,
  ProviderView,
  RawRows,
  ResultSet,
  ServerKind,
  ServerTarget,
  SshHop,
  StreamEvent,
  TableChangeset,
  TableQuery,
  ToolDef,
} from "@/lib/types";
import { useChatStore } from "@/stores/chat";
import { useConnectionsStore } from "@/stores/connections";
import { useEditorStore, type Run, type SplitState } from "@/stores/editor";
import {
  pendingCount,
  tableKeyOf,
  usePendingStore,
  type PendingEdits,
} from "@/stores/pendingEdits";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";
import "@/styles.css";

interface Check {
  name: string;
  ok: boolean;
  detail: string;
}

/** 账本文件 ai-usage.json 里今天某个渠道的数字（脚本代读）。 */
interface LedgerEntry {
  requests: number;
  inputTokens: number;
  outputTokens: number;
  reservedTokens: number;
  cost: number;
}

/** 脚本代查的结果：钥匙串里各个账户的项在不在，以及配置文件里有没有残留。 */
interface Probe {
  /** 只判断项存不存在。脚本不读密码的值：那要经过系统授权，没人点提示就会一直等。 */
  keychainPresent: boolean[];
  /** 为真说明配置文件里出现了白名单以外的字段，或者凭据的值出现在不该出现的字段里。 */
  configHasSecret: boolean;
  /** 具体发现了什么（`configHasSecret` 为假时是空列表）。 */
  configFindings: string[];
  configHasConnection: boolean;
  /** 渠道配置 providers.json 与用量账本 ai-usage.json 里不该有的东西：白名单以外的字段、凭据、账本里的非数字。 */
  providerFindings: string[];
  /** 账本文件里今天各个渠道的数字，按渠道 id。 */
  usageOnDisk: Record<string, LedgerEntry>;
  /** 对话历史 chat.db 里属于冒烟连接的部分（脚本代读）：只有数字和"有没有"。 */
  chatFindings: ChatFindings | null;
}

/** 脚本代读的对话历史：这次冒烟的对话有多少次、多少条消息，有没有行数据落盘。 */
interface ChatFindings {
  conversations: number;
  messages: number;
  /** 文字里带着行数据特征的消息条数。 */
  rowData: number;
}

/** scripts/smoke.py 起的 mock 渠道：地址，以及冒烟填进表单的假密钥与自定义请求头（只在它那里"有效"）。 */
interface Channel {
  /** mock 渠道的根地址，后面接渠道名。 */
  base: string;
  /** 一个没人监听的地址。 */
  down: string;
  key: string;
  header: string;
}

/** Docker 夹具里一个引擎的连接信息（宿主机上的端口，以及它在 SSH 服务器那边的容器名）。 */
interface FixtureEngine {
  host: string;
  port: number;
  /** 数据库的容器名：只有经 SSH 隧道才解析得到。 */
  innerHost: string;
}

/** scripts/smoke.py 从 scripts/db-fixtures.sh 的输出里整理出来的夹具信息。 */
interface Fixtures {
  user: string;
  password: string;
  database: string;
  caFile: string;
  wrongCaFile: string;
  mysql: FixtureEngine;
  postgres: FixtureEngine;
  /** MariaDB 夹具是可选的。 */
  mariadb: FixtureEngine | null;
  /** Redis 夹具（明文 + TLS 双端口）。 */
  redis: (FixtureEngine & { tlsPort: number }) | null;
  /** MongoDB 夹具（支持明文 + allowTLS）。 */
  mongo: FixtureEngine | null;
  /** SQL Server 夹具（Azure SQL Edge + TLS 1.2）。 */
  mssql: FixtureEngine | null;
  ssh: {
    jumpHost: string;
    jumpPort: number;
    jumpFingerprint: string;
    innerHost: string;
    innerPort: number;
    innerFingerprint: string;
    user: string;
    password: string;
    /** 有口令保护的测试私钥（宿主机上的路径）。 */
    key: string;
    keyPassphrase: string;
  };
}

const SMOKE_SECRET = "smoke-secret-not-a-real-password";
const ROWS = 40;
/** 与 scripts/smoke.py 造数据时的公式一致，用来独立算出期望结果。 */
const scoreOf = (n: number): number => ((n * 37) % 101) + 0.5;
const NO_EDITS: PendingEdits = { updates: {}, inserts: {}, insertOrder: [], deletes: [] };

const checks: Check[] = [];
/** 建出来、还没删的连接；失败时靠它收拾残局。 */
const pendingCleanup: string[] = [];
/** 这次冒烟建过的全部连接，写进报告，供脚本事后查残留。 */
const everCreated: string[] = [];

/** 回传服务的地址：每做一项检查、每开始一个等待就告诉脚本一声（不等它回话；手测真实渠道时不发，那边有自己的
 * 阶段回传）。页面卡住的时候，脚本据此说出停在了哪一步。另有每 30 秒一次的心跳，带着页面的可见状态：
 * 定时器不走了（窗口被完全遮住、屏幕睡了）心跳就会停，一眼看得出是不是页面自己停了。 */
let progressUrl: string | null = null;

const progress = (stage: string): void => {
  if (!progressUrl) return;
  void fetch(progressUrl, {
    method: "POST",
    body: JSON.stringify({ type: "progress", stage }),
  }).catch(() => {});
};

function check(name: string, ok: boolean, detail: string): void {
  checks.push({ name, ok, detail });
  progress(name);
}

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor<T>(
  what: string,
  probe: () => T | null | undefined,
  timeoutMs = 10000,
): Promise<T> {
  progress(`等待：${what}`);
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = probe();
    if (value !== null && value !== undefined) return value;
    if (Date.now() > deadline) throw new Error(`等待超时：${what}`);
    await sleep(50);
  }
}

/** 期望后端以指定的错误码拒绝；符合时返回空串，否则返回说明。 */
async function expectError(code: ErrorCode, action: () => Promise<unknown>): Promise<string> {
  try {
    await action();
    return `没有报错，期望 ${code}`;
  } catch (err) {
    const actual = toAppError(err);
    return actual.code === code ? "" : `错误码是 ${actual.code}（期望 ${code}）：${actual.message}`;
  }
}

const int = (value: number): DbCell => ({ kind: "int", value: String(value) });
const text = (value: string): DbCell => ({ kind: "text", value });
const floatCell = (value: string): DbCell => ({ kind: "float", value });

/** 只改一行的网格修改。 */
const updateOne = (
  table: string,
  key: DbCell[],
  column: string,
  value: DbCell,
): TableChangeset => ({
  table,
  updates: [{ key, set: [{ column, value }] }],
  inserts: [],
  deletes: [],
});

/** 把确认短语填进卡片的输入框（受控输入框要用原生 setter 再派发 input 事件）。 */
function typePhrase(value: string): void {
  const input = document.getElementById("safety-confirm-phrase");
  if (!(input instanceof HTMLInputElement)) return;
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
}
const input = (name: string, path: string, readOnly = false): ConnectionInput => ({
  name,
  kind: "sqlite",
  path,
  favorite: false,
  readOnly,
});
const queryOf = (
  table: string,
  offset: number,
  limit: number,
  sort: TableQuery["sort"] = [],
  filters: ColumnFilter[] = [],
): TableQuery => ({ table, offset, limit, sort, filters });
/** 某一列在结果里的值（NULL 记作 null），用来比较整列。 */
const columnOf = (result: ResultSet, column: number): (string | null)[] =>
  result.rows.map((row) => row.cells[column]?.value ?? null);

/** 钥匙串里一条连接各个凭据项的账户名（与后端 SecretSlot::account 一致）。 */
const SECRET_SLOTS = ["", ":ssh:password", ":ssh:key", ":jump:password", ":jump:key"] as const;

function dataGrid(): HTMLElement | null {
  return document.querySelector<HTMLElement>('[role="grid"][aria-label="表数据"]');
}
function cellOf(grid: HTMLElement, row: number, column: number): HTMLElement | undefined {
  return grid.querySelectorAll("tbody tr")[row]?.querySelectorAll("td")[column];
}
function buttonStartingWith(prefix: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll("button")).find((candidate) =>
    (candidate.textContent ?? "").trim().startsWith(prefix),
  );
}
function keydown(element: Element, key: string): void {
  element.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
}
/** 关掉右下角还开着的提示（带按钮的会停留 10 秒）：后面的场景要核对"没有出现某条提示"时，先清掉前面留下的。 */
function dismissToasts(): void {
  for (const button of document.querySelectorAll<HTMLButtonElement>(
    'button[aria-label="关闭提示"]',
  )) {
    button.click();
  }
}
/** 直接写值再派发 input 事件：自动化环境里发不出真实的按键。 */
function typeInto(field: HTMLTextAreaElement, value: string): void {
  Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set?.call(field, value);
  field.dispatchEvent(new Event("input", { bubbles: true }));
}

/** 在界面上打开一张表的数据页，等第一行渲染出来。 */
async function showData(connectionId: string, table = "customers"): Promise<HTMLElement> {
  const workspace = useWorkspaceStore.getState();
  workspace.select(connectionId, { kind: "table", name: table });
  workspace.setDetailTab(connectionId, "data");
  return waitFor("数据网格", () => {
    const grid = dataGrid();
    return grid && grid.querySelector("tbody tr") ? grid : null;
  });
}

async function createConnection(config: ConnectionConfig): Promise<ConnectionConfig> {
  everCreated.push(config.id);
  pendingCleanup.push(config.id);
  return config;
}

/** 等编辑框关掉。 */
const waitEditorClosed = (grid: HTMLElement): Promise<true> =>
  waitFor("编辑框关闭", () => (grid.querySelector("textarea") ? null : true));

/**
 * 通过真实界面编辑：改一格、删一行、加一行，在确认卡片上看过再执行。
 * 返回卡片上的语句（用 " | " 连起来），由调用方按方言核对。
 */
async function editThroughUi(
  ask: <T>(payload: Record<string, unknown>) => Promise<T>,
  connectionId: string,
  table: string,
  label: string,
): Promise<string> {
  // 网格里第 0 列是行号，所以 name 在第 2 格、id 在第 1 格
  const grid = await showData(connectionId, table);

  // 往整数列里输入文字：编辑框当场指出问题，这一格不会被暂存
  cellOf(grid, 0, 1)?.dispatchEvent(new MouseEvent("dblclick", { bubbles: true }));
  const badEditor = await waitFor("id 列的编辑框", () =>
    grid.querySelector<HTMLTextAreaElement>("textarea"),
  );
  typeInto(badEditor, "不是数字");
  keydown(badEditor, "Enter");
  const problem = await waitFor(
    "编辑框里的错误说明",
    () => grid.querySelector('[role="alert"]')?.textContent ?? null,
  );
  check(
    `${label}：整数列里输入文字会被当场拦下`,
    problem.includes("不是合法的整数") &&
      grid.querySelector("textarea") === badEditor &&
      !document.body.innerText.includes("尚未提交"),
    problem,
  );
  keydown(badEditor, "Escape");
  await waitEditorClosed(grid);

  const original = cellOf(grid, 0, 2)?.textContent ?? "";
  cellOf(grid, 0, 2)?.dispatchEvent(new MouseEvent("dblclick", { bubbles: true }));
  const editor = await waitFor("第 1 行 name 的编辑框", () =>
    grid.querySelector<HTMLTextAreaElement>("textarea"),
  );
  const prefill = editor.value;
  typeInto(editor, "冒烟改名");
  keydown(editor, "Enter");
  await waitEditorClosed(grid);
  check(
    `${label}：双击进入编辑时带出原值`,
    prefill === "客户 001" && original === prefill,
    `原值 ${original}，编辑框初始 ${prefill}`,
  );

  cellOf(grid, 1, 0)?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  await waitFor("删除按钮可用", () =>
    buttonStartingWith("删除所选")?.disabled === false ? true : null,
  );
  buttonStartingWith("删除所选")?.click();

  buttonStartingWith("新增行")?.click();
  const freshCell = await waitFor("新行出现", () => {
    const cell = cellOf(grid, 0, 2);
    return cell?.textContent?.trim() === "NULL" ? cell : null;
  });
  freshCell.dispatchEvent(new MouseEvent("dblclick", { bubbles: true }));
  const freshEditor = await waitFor("新行的编辑框", () =>
    grid.querySelector<HTMLTextAreaElement>("textarea"),
  );
  typeInto(freshEditor, "冒烟新行");
  keydown(freshEditor, "Enter");
  await waitFor("三处修改尚未提交", () =>
    document.body.innerText.includes("3 处修改尚未提交") ? true : null,
  );
  // 请脚本趁现在截一张真实窗口的图（没给 --shots 时什么也不做）
  await ask<unknown>({ type: "snapshot", name: `staged-${label}` });

  buttonStartingWith("查看并提交")?.click();
  const dialog = await waitFor("确认卡片", () =>
    document.querySelector<HTMLElement>('[role="dialog"]'),
  );
  // 卡片上还有确认短语的 <code>：只取语句列表里的
  const sql = await waitFor("卡片上的三条语句", () => {
    const statements = Array.from(dialog.querySelectorAll("ol li code")).map(
      (code) => code.textContent,
    );
    return statements.length === 3 ? statements.join(" | ") : null;
  });
  await ask<unknown>({ type: "snapshot", name: `confirm-card-${label}` });

  const runButton = await waitFor("执行按钮", () =>
    Array.from(dialog.querySelectorAll("button")).find(
      (candidate) => candidate.textContent?.trim() === "执行 3 条语句",
    ),
  );
  const cardText = (dialog.textContent ?? "").replace(/\s+/g, " ");
  // `needsPhrase` 说明后端把它评成了高风险：要先输入表名，按钮才可用
  const needsPhrase = dialog.querySelector("#safety-confirm-phrase") !== null;
  if (needsPhrase) {
    check(
      `${label}：高风险的写操作要输入表名才能执行`,
      runButton.disabled &&
        cardText.includes("为什么需要确认") &&
        cardText.includes("执行前的保护"),
      cardText.slice(0, 240),
    );
    typePhrase("customers");
    await waitFor("输入表名后执行按钮可用", () => (runButton.disabled ? null : true));
  } else {
    check(
      `${label}：低风险的写操作不用输入名字，卡片上写明可以撤销`,
      !runButton.disabled && cardText.includes("执行后可以撤销"),
      cardText.slice(0, 240),
    );
  }
  runButton.click();
  try {
    await waitFor("确认卡片关闭", () => (document.querySelector('[role="dialog"]') ? null : true));
  } catch (err) {
    // 没关掉多半是执行出了错：把对话框里的说明一起带出来，别只剩一句"等待超时"
    const text = Array.from(document.querySelectorAll('[role="dialog"]'))
      .map((node) => (node.textContent ?? "").replace(/\s+/g, " ").trim())
      .join(" ／ ");
    throw new Error(`${(err as Error).message}；对话框内容：${text || "（没有对话框）"}`);
  }
  // 取最新的一条：上一步的提示可能还没到自动消失的时间
  const toast = await waitFor("执行成功的提示", () =>
    Array.from(document.querySelectorAll('[role="status"]'))
      .map((node) => node.textContent)
      .reverse()
      .find((item) => item?.includes("已提交修改")),
  );
  // 高风险的靠快照保护，提示里没有"撤销"；低风险的带一个撤销按钮
  const expectedToast = needsPhrase
    ? "已提交修改：执行 3 条语句，影响 3 行"
    : "已提交修改：执行 3 条语句，影响 3 行撤销 ⇧⌘Z";
  check(`${label}：执行后的提示`, toast === expectedToast, toast ?? "没有提示");
  // 提示里有没有"撤销"取决于后端对这次执行的留底是否完整，核对两边一致
  const lastUndoable = await ipc.safetyLastUndoable(connectionId);
  check(
    `${label}：执行后的可撤销状态与提示一致`,
    (lastUndoable !== null) === !needsPhrase,
    JSON.stringify({ needsPhrase, last: lastUndoable && [lastUndoable.kind, lastUndoable.rows] }),
  );

  // 行号列显示的是序号；被删的是 id 为 2 的行，所以第二行的 id 现在是 3
  await waitFor("网格里被删的行消失", () =>
    cellOf(grid, 1, 1)?.textContent?.trim() === "3" ? true : null,
  );
  const edits = usePendingStore.getState().edits[tableKeyOf(connectionId, table)];
  check(
    `${label}：执行后暂存清空`,
    pendingCount(edits ?? NO_EDITS) === 0 && !document.body.innerText.includes("尚未提交"),
    pendingCount(edits ?? NO_EDITS) === 0
      ? ""
      : (document.body.innerText.match(/\d+ 处修改尚未提交/)?.[0] ?? "暂存里还有修改"),
  );
  return sql;
}

async function run(
  ask: <T>(payload: Record<string, unknown>) => Promise<T>,
  dbPath: string,
  fixtures: Fixtures | null,
  channel: Channel | null,
  expectedDataDir: string,
  imports: ImportFiles,
  gridRuns?: number,
): Promise<void> {
  const info = await ipc.getAppInfo();
  check("运行在真实的 Tauri 壳内", isTauri() && info.os === "macos", JSON.stringify(info));
  check(
    "应用的数据目录是脚本隔离出来的那一个（app_info 报的与交给应用的逐字相同）",
    info.appDataDir === expectedDataDir,
    `应用报的是 ${info.appDataDir}，脚本给的是 ${expectedDataDir}`,
  );
  await waitFor("状态栏显示本地引擎就绪", () =>
    document.body.innerText.includes("本地引擎就绪") ? true : null,
  );

  if (gridRuns) {
    if (info.appDataDir !== expectedDataDir) throw new Error("未使用隔离数据目录");
    const saved = await createConnection(await ipc.saveConnection(input("冒烟网格", dbPath)));
    await useConnectionsStore.getState().load();
    const tabId = await openEditorTab(saved.id, "SQLite");
    await runLargeGrid(tabId, "SQLite", gridRuns);
    return;
  }

  const before = (await ipc.listConnections()).map((item) => item.id).sort();

  /** 请脚本代查：钥匙串里这些账户的值，以及配置文件里有没有出现这些凭据、这条连接。 */
  const probe = (accounts: string[], secrets: string[], name: string): Promise<Probe> =>
    ask<Probe>({ type: "probe", accounts, secrets, name });

  // ---- 连接管理 ----
  const saved = await createConnection(
    await invoke<ConnectionConfig>("save_connection", {
      input: input("冒烟测试", dbPath),
      secrets: { password: SMOKE_SECRET },
    }),
  );
  check(
    "保存连接",
    saved.kind === "sqlite" && saved.path === dbPath && saved.id !== "",
    JSON.stringify(saved),
  );
  const listed = await ipc.listConnections();
  check(
    "连接清单里能读到",
    listed.some((item) => item.id === saved.id),
    `${listed.length} 个连接`,
  );

  const probeOf = (connection: { id: string; name: string }) =>
    probe([`connection:${connection.id}`], [SMOKE_SECRET], connection.name);
  const stored = await probeOf(saved);
  // SQLite 连接没有任何凭据：表单不会填，调用方硬传一个进来也不会被留下。
  // "密码只进钥匙串"由下面 MySQL、PostgreSQL 的场景来验证
  check(
    "SQLite 连接用不到密码：传了也不进钥匙串、不进配置文件",
    stored.keychainPresent[0] === false && !stored.configHasSecret && stored.configHasConnection,
    JSON.stringify(stored),
  );

  const report = await ipc.testConnection(input("冒烟测试", dbPath));
  check(
    "测试连接",
    // 冒烟库里有 9 张表（customers、orders、tags 之外，smoke_ 开头的 6 张是各个场景自己造的，其中 smoke_wide 是给 ER 图造的宽表）、
    // 1 个视图
    report.tables === 9 && report.views === 1 && report.engine.startsWith("SQLite"),
    JSON.stringify(report),
  );
  const missing = await expectError("not_found", () =>
    ipc.testConnection(input("不存在的文件", `${dbPath}.missing`)),
  );
  check("不存在的文件打不开", missing === "", missing);

  const notConnected = await expectError("not_connected", () =>
    ipc.queryRows(saved.id, queryOf("customers", 0, 10)),
  );
  check("没打开的连接不能查询", notConnected === "", notConnected);

  // ---- 打开连接，浏览 ----
  await useConnectionsStore.getState().load();
  await useWorkspaceStore.getState().openTab(saved.id);
  useUiStore.getState().navigate("connections");
  const mainText = await waitFor("对象树列出 customers", () => {
    const text = document.querySelector("main")?.innerText ?? "";
    return text.includes("customers") ? text : null;
  });
  check(
    "工作区：标签栏与对象树",
    ["orders", "tags", "vip_customers"].every((name) => mainText.includes(name)),
    mainText.slice(0, 160),
  );

  // 工作台、收藏和连接切换必须只激活现有会话，不能重连。
  const sessionBefore = useWorkspaceStore
    .getState()
    .tabs.find((t) => t.connectionId === saved.id)?.sessionEpoch;
  useUiStore.getState().navigate("home");
  const launchButton = await waitFor("工作台展示刚保存的连接", () =>
    document.querySelector<HTMLButtonElement>(`[data-home-connection="${saved.id}"]`),
  );
  const favoriteButton =
    launchButton.parentElement?.querySelector<HTMLButtonElement>("button[aria-pressed]");
  favoriteButton?.click();
  await waitFor("工作台更新收藏标记", () =>
    useConnectionsStore.getState().connections.find((c) => c.id === saved.id)?.favorite ===
    !saved.favorite
      ? true
      : null,
  );
  const savedFavorite = (await ipc.listConnections()).find((c) => c.id === saved.id)?.favorite;
  check("工作台星标保存到连接配置", savedFavorite === !saved.favorite, String(savedFavorite));
  launchButton.click();
  await waitFor("从工作台重新进入连接", () => document.querySelector('[aria-label="数据库对象"]'));
  const sessionAfter = useWorkspaceStore
    .getState()
    .tabs.find((t) => t.connectionId === saved.id)?.sessionEpoch;
  check(
    "返回已打开的标签复用原会话",
    sessionBefore !== undefined && sessionBefore === sessionAfter,
    String(sessionAfter),
  );
  const objects = await ipc.listObjects(saved.id);
  check(
    "对象清单：9 张表、1 个视图、2 个索引、1 个触发器，没有内部表",
    objects.length === 13 && !objects.some((item) => item.name.startsWith("sqlite_")),
    JSON.stringify(objects),
  );

  const structure = await ipc.tableStructure(saved.id, "customers");
  check(
    "结构内省",
    structure.columns.map((column) => column.name).join() === "id,name,email,score" &&
      structure.keyColumns?.join() === "id" &&
      structure.editable &&
      structure.autoincrement &&
      structure.indexes.some((index) => index.name === "customers_score"),
    JSON.stringify(structure),
  );
  const view = await ipc.tableStructure(saved.id, "vip_customers");
  check("视图不可编辑", view.kind === "view" && !view.editable, JSON.stringify(view));

  const ddl = await ipc.objectDdl(saved.id, { kind: "table", name: "customers" });
  check("表的建表语句", ddl.startsWith("CREATE TABLE customers"), ddl);
  const indexDdl = await ipc.objectDdl(saved.id, { kind: "index", name: "customers_score" });
  check(
    "索引的建表语句",
    indexDdl.startsWith("CREATE INDEX customers_score ON customers(score)"),
    indexDdl,
  );
  const internal = await expectError("not_found", () =>
    ipc.objectDdl(saved.id, { kind: "table", name: "sqlite_sequence" }),
  );
  check("内部表拿不到建表语句", internal === "", internal);

  // ---- 查询：分页、排序、筛选、值类型 ----
  const page = await ipc.queryRows(saved.id, queryOf("customers", 10, 5));
  check(
    "分页",
    page.total === ROWS && columnOf(page, 0).join() === "11,12,13,14,15",
    `${page.total} 行，本页 ${columnOf(page, 0).join()}`,
  );
  const expectedTop = Array.from({ length: ROWS }, (_, index) => index + 1)
    .sort((a, b) => scoreOf(b) - scoreOf(a) || a - b)
    .slice(0, 3);
  const sorted = await ipc.queryRows(
    saved.id,
    queryOf("customers", 0, 3, [{ column: "score", desc: true }]),
  );
  check(
    "排序",
    columnOf(sorted, 0).join() === expectedTop.join(),
    `前三是 ${columnOf(sorted, 0).join()}，期望 ${expectedTop.join()}`,
  );
  const filtered = await ipc.queryRows(
    saved.id,
    queryOf("customers", 0, 500, [], [{ column: "name", op: "contains", value: "客户 03" }]),
  );
  check("按列筛选（包含）", filtered.total === 10, `${filtered.total} 行`);
  const nulls = await ipc.queryRows(
    saved.id,
    queryOf("customers", 0, 500, [], [{ column: "email", op: "is_null", value: "" }]),
  );
  check("按列筛选（为空）", nulls.total === 8, `${nulls.total} 行`);
  check(
    "值的类型",
    page.rows[0]?.cells.map((cell) => cell.kind).join() === "int,text,text,float" &&
      page.rows[0]?.cells[3]?.value === String(scoreOf(11)),
    JSON.stringify(page.rows[0]?.cells),
  );
  const vips = await ipc.queryRows(saved.id, {
    ...queryOf("customers", 0, 500),
    table: "vip_customers",
  });
  check("视图能查询", vips.total > 0 && vips.columns.length === 3, `${vips.total} 行`);
  const unknownColumn = await expectError("validation", () =>
    ipc.queryRows(
      saved.id,
      queryOf("customers", 0, 500, [], [{ column: "不存在", op: "contains", value: "x" }]),
    ),
  );
  check("未知的列不能用来筛选", unknownColumn === "", unknownColumn);

  // ---- 通过真实界面编辑：改一格、删一行、加一行，在确认卡片上看过再执行 ----
  const sql = await editThroughUi(ask, saved.id, "customers", "SQLite");
  check(
    "卡片上的语句与将要执行的一致",
    sql.includes(`UPDATE "customers" SET "name" = '冒烟改名' WHERE "id" IS 1`) &&
      sql.includes(`DELETE FROM "customers" WHERE "id" IS 2`) &&
      sql.includes(`INSERT INTO "customers" ("name") VALUES ('冒烟新行')`),
    sql,
  );

  const after = await ipc.queryRows(saved.id, queryOf("customers", 0, 500));
  const afterIds = columnOf(after, 0);
  check(
    "执行后数据确实改变",
    after.total === ROWS &&
      after.rows[0]?.cells[1]?.value === "冒烟改名" &&
      !afterIds.includes("2") &&
      after.rows.at(-1)?.cells[1]?.value === "冒烟新行",
    JSON.stringify(after.rows.map((row) => row.cells.map((cell) => cell.value ?? null))),
  );

  // ---- 后端的保护：校验不过的修改连提议都拿不到 ----
  const badColumn = await expectError("validation", () =>
    ipc.safetyProposeGrid(saved.id, updateOne("customers", [int(1)], "不存在", text("x"))),
  );
  check("未知的列被拒绝", badColumn === "", badColumn);
  // 绕过界面直接提交与类型对不上的值，后端也不收
  const badNumber = await expectError("validation", () =>
    ipc.safetyProposeGrid(saved.id, updateOne("customers", [int(1)], "score", floatCell("abc"))),
  );
  const badNan = await expectError("validation", () =>
    ipc.safetyProposeGrid(saved.id, updateOne("customers", [int(1)], "score", floatCell("NaN"))),
  );
  check(
    "后端不接受与类型对不上的值",
    badNumber === "" && badNan === "",
    `${badNumber} ${badNan}`.trim(),
  );
  const viewWrite = await expectError("validation", () =>
    ipc.safetyProposeGrid(saved.id, {
      table: "vip_customers",
      updates: [],
      inserts: [{ values: [{ column: "id", value: int(1) }] }],
      deletes: [],
    }),
  );
  check("视图不能写", viewWrite === "", viewWrite);
  const empty = await expectError("validation", () =>
    ipc.safetyProposeGrid(saved.id, { table: "customers", updates: [], inserts: [], deletes: [] }),
  );
  check("空的修改集被拒绝", empty === "", empty);
  // 要删的行已经不在了：提议时看不出来，执行时核对行数不符，整体中止
  const stale = await ipc.safetyProposeGrid(saved.id, {
    table: "customers",
    updates: [],
    inserts: [],
    deletes: [{ key: [int(999999)] }],
  });
  const gone = await expectError("conflict", () =>
    ipc.safetyConfirm(stale.id, { phrase: "customers" }),
  );
  check("删除不存在的行：执行时中止", gone === "", gone);
  const untouched = await ipc.queryRows(saved.id, queryOf("customers", 0, 500));
  check(
    "被拒绝的操作没有改动数据",
    untouched.total === ROWS && untouched.rows[0]?.cells[1]?.value === "冒烟改名",
    `${untouched.total} 行`,
  );

  // ---- 只读连接 ----
  const readOnly = await createConnection(
    await ipc.saveConnection(input("冒烟只读", dbPath, true)),
  );
  await useConnectionsStore.getState().load();
  await useWorkspaceStore.getState().openTab(readOnly.id);
  const status = await ipc.connectDatabase(readOnly.id);
  check(
    "只读连接：后端报告只读",
    status.readOnly && status.engine.startsWith("SQLite"),
    JSON.stringify(status),
  );
  const readOnlyGrid = await showData(readOnly.id);
  await waitFor("只读提示", () =>
    document.body.innerText.includes("只读，不能编辑") ? true : null,
  );
  const addDisabled = buttonStartingWith("新增行")?.disabled;
  const deleteDisabled = buttonStartingWith("删除所选")?.disabled;
  cellOf(readOnlyGrid, 0, 2)?.dispatchEvent(new MouseEvent("dblclick", { bubbles: true }));
  await sleep(400);
  check(
    "只读连接：界面上没有编辑入口",
    addDisabled === true && deleteDisabled === true && !readOnlyGrid.querySelector("textarea"),
    `新增行禁用=${addDisabled}，删除禁用=${deleteDisabled}`,
  );
  const readOnlyGridWrite = await expectError("blocked", () =>
    ipc.safetyProposeGrid(readOnly.id, {
      table: "customers",
      updates: [],
      inserts: [],
      deletes: [{ key: [int(3)] }],
    }),
  );
  const readOnlySql = await expectError("blocked", () =>
    ipc.safetyRunSql(
      readOnly.id,
      "editor",
      "UPDATE customers SET name = '改不动' WHERE id = 3",
      [],
    ),
  );
  const readOnlyAi = await expectError("blocked", () =>
    ipc.safetyRunSql(readOnly.id, "ai", "DELETE FROM customers WHERE id = 3", []),
  );
  check(
    "只读连接：任何来源都写不了",
    readOnlyGridWrite === "" && readOnlySql === "" && readOnlyAi === "",
    `${readOnlyGridWrite} ${readOnlySql} ${readOnlyAi}`.trim(),
  );
  const stillThere = await ipc.queryRows(saved.id, queryOf("customers", 0, 500));
  check("只读连接没有改动数据", stillThere.total === ROWS, `${stillThere.total} 行`);

  // ---- 安全闸门：提议、确认、撤销、冲突、回收站、快照恢复、历史 ----
  await runGateScenarios(saved);

  // ---- 导入：只读文件、经闸门写入、出错不留半截数据、清空后导入走快照 ----
  await runImportScenarios(saved, imports);

  // ---- Schema 对比：对比只读；生成的迁移脚本经闸门评估，卡片上逐句可读，确认后结构真的变了 ----
  await runSchemaDiffScenario(saved);

  // ---- ER 图：只读；入口在对象树头部，点一张表回到它的详情 ----
  await runErDiagramScenario(saved, readOnly);

  // ---- 数据生成器：预览只算不写、规则与类型先校验、经闸门写入、同一种子同一批行、清空再生成走快照 ----
  await runGenerateScenarios(saved, readOnly);

  // ---- 可视化改表：界面上改想要的结构，语句由后端按当下的结构拼；经闸门执行；评估之后表变过的拒绝 ----
  await runAlterScenarios(saved, readOnly);

  // ---- 对象管理（视图 / 触发器 / 函数 / 存储过程）：界面新建 / 编辑 / 删除经安全闸门，并发冲突与只读拦住 ----
  await runObjectManagementScenario(saved, readOnly);

  // ---- 跨库复制与类型映射（SQLite 真实界面走查 + 防线检查） ----
  await runCrossDbCopyScenario(saved, readOnly);

  // ---- 外部备份入口（SQLite 内置热备界面走查 + 只读连接允许 + 禁止覆盖源库 + sqlite3 .dump） ----
  await runExternalBackupScenario(saved, readOnly, dbPath);

  // ---- 导出向导补充（整表 / 视图流式导出：XLSX / NDJSON / TSV + 只读连接允许 + 禁覆盖源库） ----
  await runTableExportScenario(saved, readOnly, dbPath);

  // ---- 复制连接：凭据跟着走，删除时一起清掉 ----
  const copy = await createConnection(await ipc.duplicateConnection(saved.id));
  check(
    "复制连接",
    copy.name === "冒烟测试 副本" && !copy.favorite && copy.id !== saved.id,
    JSON.stringify(copy),
  );
  const copyStored = await probeOf(copy);
  check(
    "复制 SQLite 连接不会凭空多出凭据",
    copyStored.keychainPresent[0] === false &&
      !copyStored.configHasSecret &&
      copyStored.configHasConnection,
    JSON.stringify(copyStored),
  );
  await ipc.deleteConnection(copy.id);
  pendingCleanup.splice(pendingCleanup.indexOf(copy.id), 1);
  const copyGone = await probeOf(copy);
  check(
    "删除连接时凭据一并删除",
    copyGone.keychainPresent[0] === false && !copyGone.configHasConnection,
    JSON.stringify(copyGone),
  );

  // ---- 新建数据库文件 ----
  const freshPath = `${dbPath}.fresh.db`;
  await ipc.createSqliteFile(freshPath);
  const twice = await expectError("validation", () => ipc.createSqliteFile(freshPath));
  check("新建数据库文件；同一个文件不会建第二次", twice === "", twice);
  const existing = await expectError("validation", () => ipc.createSqliteFile(dbPath));
  check("不会覆盖已有的数据库", existing === "", existing);
  const fresh = await createConnection(await ipc.saveConnection(input("冒烟新库", freshPath)));
  await useConnectionsStore.getState().load();
  await useWorkspaceStore.getState().openTab(fresh.id);
  const none = await ipc.listObjects(fresh.id);
  check("新建的库能打开，而且是空的", none.length === 0, JSON.stringify(none));
  await waitFor("空库提示", () =>
    document.body.innerText.includes("这个数据库里还没有表") ? true : null,
  );

  // ---- AI 渠道：对着脚本起的 mock 渠道走一遍，不碰任何真实渠道 ----
  // 脚本没给出 mock 渠道时只能跳过：在结果里如实写明"未验证"，不算通过也不算失败
  if (channel) await runProviderScenarios(ask, channel);
  else
    check(
      "AI 渠道：脚本没有给出 mock 渠道，本次未验证",
      true,
      "（未验证）缺少 channel 查询参数；请用 scripts/smoke.py 启动",
    );

  // ---- AI 助手：同样只对着 mock 渠道；写操作走的是真实的闸门与确认卡片 ----
  if (channel) await runChatScenarios(ask, channel, saved.id);

  // ---- 服务型数据库：Docker 夹具在跑时才走 ----
  // 没有 Docker 夹具时这部分只能跳过：在结果里如实写明"未验证"，不算通过也不算失败
  if (fixtures) await runServerScenarios(ask, probe, fixtures);
  else
    check(
      "MySQL / PostgreSQL：没有 Docker 夹具，本次未验证",
      true,
      "（未验证）脚本没有给出夹具信息；先运行 scripts/db-fixtures.sh up",
    );

  // ---- SQL 编辑器：在真实的编辑器里输入、执行，写语句经过确认卡片 ----
  await runEditorSafely(ask, saved.id, "SQLite", "sqlite", "customers", {
    large: true,
    storage: true,
  });

  // ---- P9 打磨：内置帮助面板（? / Tab / Esc）与多语言即时切换 ----
  await runP9PolishScenario();

  // ---- 清理 ----
  await cleanup();
  const finalList = await ipc.listConnections();
  check(
    "清理后连接清单与开始时一致",
    JSON.stringify(finalList.map((item) => item.id).sort()) === JSON.stringify(before),
    `之前 ${before.join()}，之后 ${finalList
      .map((item) => item.id)
      .sort()
      .join()}`,
  );
  const residue = await probeOf({ id: saved.id, name: "冒烟" });
  check(
    "钥匙串和配置文件里没有残留",
    residue.keychainPresent[0] === false &&
      !residue.configHasConnection &&
      !residue.configHasSecret,
    JSON.stringify(residue),
  );
}

/** scripts/smoke.py 造的导入文件，放在一次性的工作目录里（冒烟只读它）。 */
interface ImportFiles {
  notes: string;
  customers: string;
  broken: string;
  nullname: string;
  replace: string;
}

const IMPORT_OPTIONS: ImportOptions = { header: true, emptyIsNull: false, delimiter: null };
const csvMapping = (names: string[], to: (number | null)[]): ImportMapping[] =>
  names.map((from, index) => ({ from, to: to[index] ?? null }));

/**
 * 导入：预览只读文件；评估出来的提议经确认执行；文件读不下去在碰数据库之前就报出来；
 * 数据库拒绝某一行时整批回滚；清空后导入是高风险、留整表快照。
 * 系统的"打开"对话框没法自动化，所以这里直接调后端的命令（向导的界面走查在浏览器预览里做）。
 * 结束时 smoke_notes 与 customers 都回到原样（撤销、从快照恢复），scripts/smoke.py 用另一套实现独立核对。
 */
async function runImportScenarios(saved: ConnectionConfig, files: ImportFiles): Promise<void> {
  const id = saved.id;
  /** 一张表全部行的文本值（NULL 记作 null）。 */
  const rowsOf = async (table: string): Promise<(string | null)[][]> =>
    (await ipc.queryRows(id, queryOf(table, 0, 500))).rows.map((row) =>
      row.cells.map((cell) => cell.value ?? null),
    );
  const request = (
    path: string,
    table: string,
    names: string[],
    to: (number | null)[],
    mode: "append" | "replace",
  ) => ({
    path,
    format: null,
    options: IMPORT_OPTIONS,
    table,
    mapping: csvMapping(names, to),
    mode,
  });

  // 入口：表上有"导入…"，视图上没有。前面一段把只读连接的标签留成了当前标签，先切回来
  await useWorkspaceStore.getState().openTab(saved.id);
  useWorkspaceStore.getState().select(id, { kind: "table", name: "smoke_notes" });
  await waitFor("表上的导入按钮", () => document.querySelector("[data-import-open]"));
  useWorkspaceStore.getState().select(id, { kind: "view", name: "vip_customers" });
  await waitFor("视图的详情", () =>
    (document.querySelector("main h2")?.textContent ?? "") === "vip_customers" ? true : null,
  );
  check("导入入口：表上有「导入…」，视图上没有", !document.querySelector("[data-import-open]"), "");

  // 预览：只读前几行。字段里的换行、两个引号、逗号都照文件里的读出来
  const shown = await ipc.importPreview({
    path: files.notes,
    format: null,
    options: IMPORT_OPTIONS,
  });
  const sample = [
    ["501", "第一行\n第二行"],
    ["502", '带 "引号", 逗号'],
    ["503", "普通"],
  ];
  check(
    "导入预览：列名与前几行（引号、逗号、字段里的换行）",
    shown.name === "notes.csv" &&
      shown.format === "csv" &&
      shown.delimiter === "," &&
      JSON.stringify(shown.columns) === '["id","note"]' &&
      JSON.stringify(shown.sample) === JSON.stringify(sample),
    JSON.stringify(shown),
  );
  const gone = await expectError("validation", () =>
    ipc.importPreview({ path: `${files.notes}.gone`, format: null, options: IMPORT_OPTIONS }),
  );
  check("预览：文件已经不在了就如实报错", gone === "", gone);

  // 追加导入到没有触发器的表：低风险、可以撤销；卡片上是一条带样例的摘要
  const notesBefore = await rowsOf("smoke_notes");
  const proposal = await ipc.importPropose(
    id,
    request(files.notes, "smoke_notes", ["id", "note"], [0, 1], "append"),
  );
  const summary = proposal.statements[0] ?? "";
  check(
    "导入评估：来源是导入、低风险、行数与卡片上的摘要",
    proposal.source === "import" &&
      proposal.level === "l1" &&
      proposal.undoable &&
      proposal.confirmation === "none" &&
      proposal.estimatedRows === 3 &&
      proposal.statements.length === 1 &&
      summary.includes("共 3 行") &&
      summary.includes("一个事务") &&
      summary.includes("第一行"),
    JSON.stringify(proposal),
  );
  const report = await ipc.safetyConfirm(proposal.id, { phrase: null });
  const notesAfter = await rowsOf("smoke_notes");
  check(
    "导入执行：三行都写进去，值与文件里的一样",
    report.rowsAffected === 3 &&
      report.undoable &&
      JSON.stringify(notesAfter) === JSON.stringify([...notesBefore, ...sample]),
    JSON.stringify({ report: report.rowsAffected, tail: notesAfter.slice(-3) }),
  );
  await ipc.safetyUndo(report.changeId);
  check(
    "撤销导入：表回到导入之前",
    JSON.stringify(await rowsOf("smoke_notes")) === JSON.stringify(notesBefore),
    "",
  );

  // 文件在预览之后改过（列名变了）：拒绝评估，不按位置错位写进去
  const renamed = await expectError("validation", () =>
    ipc.importPropose(id, {
      path: files.notes,
      format: null,
      options: IMPORT_OPTIONS,
      table: "smoke_notes",
      mapping: [
        { from: "id", to: 0 },
        { from: "别的名字", to: 1 },
      ],
      mode: "append",
    }),
  );
  check("文件在预览之后被改过（列名变了）：拒绝评估", renamed === "", renamed);

  // 文件读不下去（引号没有闭合）：说明是哪一行，数据库没被碰
  const broken = await ipc
    .importPropose(
      id,
      request(files.broken, "customers", ["id", "name", "email", "score"], [0, 1, 2, 3], "append"),
    )
    .then(
      () => null,
      (err: unknown) => toAppError(err),
    );
  const problems = (broken?.details as { problems?: unknown } | undefined)?.problems;
  const first = Array.isArray(problems)
    ? (problems[0] as Record<string, unknown> | undefined)
    : undefined;
  check(
    "文件读不下去：报出是哪一行、为什么，没有执行任何操作",
    broken?.code === "validation" &&
      broken.message.includes("没有执行任何操作") &&
      broken.message.includes("第 3 行") &&
      Array.isArray(problems) &&
      problems.length === 1 &&
      first?.row === 3 &&
      first.column === "" &&
      first.value === null &&
      first.reason === "有字段的引号没有闭合",
    broken ? JSON.stringify({ message: broken.message, problems }) : "没有报错",
  );

  // customers 上有触发器：高风险，执行前留整表快照，要输入表名
  const customersBefore = await rowsOf("customers");
  const shotsBefore = (await ipc.safetySnapshots(id)).length;
  const withTrigger = await ipc.importPropose(
    id,
    request(files.customers, "customers", ["id", "name", "email", "score"], [0, 1, 2, 3], "append"),
  );
  check(
    "表上有触发器的导入是高风险：说明原因、要输入表名",
    withTrigger.level === "l2" &&
      withTrigger.confirmation === "table_name" &&
      withTrigger.reasons.some((reason) => reason.includes("触发器")),
    JSON.stringify(withTrigger.reasons),
  );
  const triggerReport = await ipc.safetyConfirm(withTrigger.id, { phrase: "customers" });
  const imported: (string | null)[][] = [
    ["101", "导入 甲", "a@example.com", "10.5"],
    ["102", "导入 乙", null, "20.25"],
    ["103", "导入 丙", "c@example.com", "30.0"],
  ];
  check(
    "执行：写进三行（空的邮箱是 NULL），执行前留下 customers 的整表快照",
    triggerReport.rowsAffected === 3 &&
      triggerReport.snapshots.length === 1 &&
      (await ipc.safetySnapshots(id)).length === shotsBefore + 1 &&
      JSON.stringify((await rowsOf("customers")).slice(-3)) === JSON.stringify(imported),
    JSON.stringify({
      report: triggerReport.rowsAffected,
      tail: (await rowsOf("customers")).slice(-3),
    }),
  );

  // 数据库拒绝的一行（名字不能为空）：第二批里出错，第一批一起回滚，一行不留
  const refused = await ipc.importPropose(
    id,
    request(files.nullname, "customers", ["id", "name", "email", "score"], [0, 1, 2, 3], "append"),
  );
  const failure = await expectError("database", () =>
    ipc.safetyConfirm(refused.id, { phrase: "customers" }),
  );
  check(
    "导入出错不留半截数据：数据库拒绝某一行，整批回滚",
    failure === "" &&
      JSON.stringify(await rowsOf("customers")) ===
        JSON.stringify([...customersBefore, ...imported]),
    failure,
  );

  // 从快照恢复：customers 回到导入之前
  const back = await ipc.safetyProposeRestore(triggerReport.snapshots[0] ?? "");
  await ipc.safetyConfirm(back.id, { phrase: "customers" });
  check(
    "从快照恢复：customers 回到导入之前",
    JSON.stringify(await rowsOf("customers")) === JSON.stringify(customersBefore),
    "",
  );

  // 清空后导入：高风险、要输入表名、卡片第一条是清空；之后从快照恢复
  const replace = await ipc.importPropose(
    id,
    request(files.replace, "smoke_notes", ["id", "note"], [0, 1], "replace"),
  );
  check(
    "清空后导入：高风险、要输入表名，卡片上第一条是清空",
    replace.level === "l2" &&
      replace.confirmation === "table_name" &&
      !replace.undoable &&
      (replace.statements[0] ?? "").startsWith("DELETE FROM") &&
      replace.reasons.some((reason) => reason.includes("现有的 1 行")),
    JSON.stringify(replace),
  );
  const replaceReport = await ipc.safetyConfirm(replace.id, { phrase: "smoke_notes" });
  check(
    "清空后导入：表里只剩文件里的行（清掉 1 行、写入 2 行）",
    replaceReport.rowsAffected === 3 &&
      JSON.stringify(await rowsOf("smoke_notes")) ===
        JSON.stringify([
          ["601", "清空之后 1"],
          ["602", "清空之后 2"],
        ]),
    JSON.stringify({ report: replaceReport.rowsAffected, rows: await rowsOf("smoke_notes") }),
  );
  const restored = await ipc.safetyProposeRestore(replaceReport.snapshots[0] ?? "");
  await ipc.safetyConfirm(restored.id, { phrase: "smoke_notes" });
  check(
    "从快照恢复：smoke_notes 回到清空之前",
    JSON.stringify(await rowsOf("smoke_notes")) === JSON.stringify(notesBefore),
    "",
  );
}

/**
 * Schema 对比：对比本身只读；生成的迁移脚本交给安全闸门，出来的提议在确认卡片上逐句可读，来源是"结构对比"；
 * 输入表名确认之后目标表的列变得和源表一样。scripts/smoke.py 用另一套 SQLite 实现直接读文件核对列和审计记录。
 */
async function runSchemaDiffScenario(saved: ConnectionConfig): Promise<void> {
  const id = saved.id;
  const source = { connectionId: id, table: "smoke_diff_source" };
  const target = { connectionId: id, table: "smoke_diff_target" };
  // 列名排序后比：SQLite 的 ADD COLUMN 把新列加在末尾，次序与源表不一样
  const columnsOf = async () =>
    (await ipc.tableStructure(id, "smoke_diff_target")).columns.map((column) => column.name).sort();

  // 入口：表上有"对比结构…"，视图上没有
  useWorkspaceStore.getState().select(id, { kind: "table", name: "smoke_diff_target" });
  await waitFor("表上的对比按钮", () => document.querySelector("[data-schema-open]"));
  useWorkspaceStore.getState().select(id, { kind: "view", name: "vip_customers" });
  await waitFor("视图的详情", () =>
    (document.querySelector("main h2")?.textContent ?? "") === "vip_customers" ? true : null,
  );
  check(
    "Schema 对比的入口：表上有「对比结构…」，视图上没有",
    !document.querySelector("[data-schema-open]"),
    "",
  );

  // 对比：只读。源表多 note（不许为空、带默认值）、少 legacy；score 的类型不一样——SQLite 改不了列的类型，这一处拼不出语句
  const before = await columnsOf();
  const diff = await ipc.schemaDiff(source, target);
  const scripted = diff.changes.filter((change) => change.statement !== undefined);
  const unscripted = diff.changes.filter((change) => change.statement === undefined);
  check(
    "对比：加列、删列各是一条语句，脚本按执行的先后排；拼不出来的写明原因；对比不改任何东西",
    diff.dialect === "sqlite" &&
      JSON.stringify(before) === JSON.stringify(["id", "legacy", "score"]) &&
      diff.changes.map((change) => `${change.kind}:${change.name}`).join() ===
        "add:note,modify:score,remove:legacy" &&
      scripted.length === 2 &&
      diff.script.length === 2 &&
      diff.script[0]?.includes('DROP COLUMN "legacy"') === true &&
      // SQLite 加 NOT NULL 的列必须带默认值：默认值照源表的样子带过来
      diff.script[1]?.includes(`ADD COLUMN "note" TEXT NOT NULL DEFAULT 'n'`) === true &&
      unscripted.length === 1 &&
      unscripted[0]?.kind === "modify" &&
      (unscripted[0]?.note ?? "").includes("重建表") &&
      JSON.stringify(await columnsOf()) === JSON.stringify(before),
    JSON.stringify(diff),
  );

  // 迁移脚本经闸门：高风险、要输入的是目标表的名字、留整表快照；卡片上的语句就是脚本里那几句
  const proposal = await ipc.safetyProposeSchema(id, diff.script);
  check(
    "迁移脚本经闸门：高风险、要输入的是目标表的名字，卡片上的语句就是脚本里那几句",
    proposal.source === "schema" &&
      proposal.level === "l2" &&
      proposal.confirmation === "table_name" &&
      proposal.target === "smoke_diff_target" &&
      !proposal.undoable &&
      proposal.protections.some((line) => line.includes("快照")) &&
      JSON.stringify(proposal.statements) === JSON.stringify(diff.script),
    JSON.stringify(proposal),
  );
  const report = await ipc.safetyConfirm(proposal.id, { phrase: "smoke_diff_target" });
  const after = await columnsOf();
  check(
    "执行：目标表的列变得和源表一样（多出来的 legacy 没了，note 加上了），执行前留了整表快照",
    JSON.stringify(after) === JSON.stringify(["id", "note", "score"]) &&
      report.snapshots.length === 1,
    JSON.stringify({ after, snapshots: report.snapshots.length }),
  );

  // 这条路只收修改表结构的语句
  const refused = await expectError("blocked", () =>
    ipc.safetyProposeSchema(id, ["DROP TABLE smoke_diff_target"]),
  );
  check("迁移脚本这条路不收别的语句（DROP TABLE 被拒）", refused === "", refused);

  // 再对比一次：只剩 SQLite 上拼不出语句的那一处（score 的类型）
  const again = await ipc.schemaDiff(source, target);
  check(
    "再对比一次：只剩拼不出语句的那一处（score 的类型）",
    again.script.length === 0 &&
      again.changes.length === 1 &&
      again.changes[0]?.name === "score" &&
      (again.changes[0]?.note ?? "").includes("重建表"),
    JSON.stringify(again),
  );
}

const addColumnOp = (name: string, declaredType: string): AlterOp => ({
  op: "add_column",
  column: { name, declaredType, nullable: true },
});

/**
 * 可视化改表：对话框在这里点开、加一列、删一列（用到它的索引跟着标上），预览会自己出来；执行走 IPC。
 * 预览只读；评估出来的提议是高风险、要输入目标表的名字，卡片上的语句就是预览里的那几句；
 * 评估之后表被别的会话动过的话，确认时拒绝、什么都不会执行。scripts/smoke.py 用另一套 SQLite 实现直接读文件核对。
 */
async function runAlterScenarios(
  saved: ConnectionConfig,
  readOnly: ConnectionConfig,
): Promise<void> {
  const id = saved.id;
  const table = "smoke_alter";
  const structureNow = async () => ipc.tableStructure(id, table);
  const columnsOf = async () => (await structureNow()).columns.map((column) => column.name);
  const historyBefore = (await ipc.safetyHistory(null, 1000)).length;

  // 入口：表上有"修改结构…"，视图上没有
  useWorkspaceStore.getState().select(id, { kind: "table", name: table });
  await waitFor("表上的修改结构按钮", () => document.querySelector("[data-alter-open]"));
  useWorkspaceStore.getState().select(id, { kind: "view", name: "vip_customers" });
  await waitFor("视图的详情", () =>
    (document.querySelector("main h2")?.textContent ?? "") === "vip_customers" ? true : null,
  );
  check(
    "改表入口：表上有「修改结构…」，视图上没有",
    !document.querySelector("[data-alter-open]"),
    "",
  );

  // 对话框：点开，现有的列、索引各一行；没有改动时没有语句
  useWorkspaceStore.getState().select(id, { kind: "table", name: table });
  (
    await waitFor("表上的修改结构按钮", () =>
      document.querySelector<HTMLButtonElement>("[data-alter-open]"),
    )
  ).click();
  await waitFor("改表的对话框", () => document.querySelector("[data-alter-columns]"));
  const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
  const initial = await columnsOf();
  const listed = [...(dialog?.querySelectorAll("[data-alter-column]") ?? [])].map((row) =>
    row.getAttribute("data-alter-column") === "existing"
      ? row.getAttribute("data-alter-name")
      : "(新)",
  );
  const indexes = [...(dialog?.querySelectorAll("[data-alter-index]") ?? [])].map((row) =>
    row.getAttribute("data-alter-index"),
  );
  check(
    "改表的对话框：标题写着要改的表，现有的列、索引各一行；没有改动时没有语句、评估按钮点不了",
    (dialog?.textContent ?? "").includes("修改「smoke_alter」的结构") &&
      JSON.stringify(listed) === JSON.stringify(initial) &&
      indexes.includes("smoke_alter_by_score") &&
      dialog?.querySelector("[data-alter-plan]") === null &&
      document.querySelector<HTMLButtonElement>("[data-alter-propose]")?.disabled === true,
    JSON.stringify({ listed, indexes }),
  );

  // 加一列：停下之后预览自己出来，语句按 SQLite 的写法
  dialog?.querySelector<HTMLButtonElement>("[data-alter-add-column]")?.click();
  const fresh = await waitFor("新列的那一行", () =>
    dialog?.querySelector('[data-alter-column="new"]'),
  );
  writeInto(fresh.querySelector<HTMLInputElement>("[data-alter-name-input]")!, "ui_column");
  writeInto(fresh.querySelector<HTMLInputElement>("[data-alter-type]")!, "TEXT");
  const scriptOf = async (expected: string) =>
    waitFor(`预览里出现 ${expected}`, () =>
      (dialog?.querySelector("[data-alter-script]")?.textContent ?? "").includes(expected)
        ? (dialog?.querySelector("[data-alter-script]")?.textContent ?? null)
        : null,
    );
  const firstScript = await scriptOf('ADD COLUMN "ui_column" TEXT');
  check(
    "改表的对话框：加一列之后预览自己出来，就是要执行的那一句；评估按钮可以点",
    firstScript === 'ALTER TABLE "smoke_alter" ADD COLUMN "ui_column" TEXT;' &&
      document.querySelector<HTMLButtonElement>("[data-alter-propose]")?.disabled === false &&
      document.querySelector("[data-alter-propose]")?.textContent?.includes("这 1 条语句") === true,
    firstScript,
  );

  // 删一列：用到它的索引跟着标成要删，两句都列出来
  dialog
    ?.querySelector<HTMLButtonElement>(
      '[data-alter-column="existing"][data-alter-name="score"] [data-alter-drop="drop"]',
    )
    ?.click();
  const both = await scriptOf('DROP COLUMN "score"');
  check(
    "改表的对话框：删一列，用到它的索引跟着标成要删；预览按执行的先后列出两句",
    both ===
      'DROP INDEX "smoke_alter_by_score";\nALTER TABLE "smoke_alter" DROP COLUMN "score";\nALTER TABLE "smoke_alter" ADD COLUMN "ui_column" TEXT;' &&
      dialog?.querySelector(
        '[data-alter-index="smoke_alter_by_score"] [data-alter-index-drop="undo"]',
      ) !== null,
    both,
  );

  // 新加的索引里有一列后来删了：勾选框里看不到它，改动里也不留它——索引只剩另一列
  dialog?.querySelector<HTMLButtonElement>("[data-alter-add-index]")?.click();
  const freshIndex = await waitFor("新索引的那一行", () =>
    dialog?.querySelector('[data-alter-index="new"]'),
  );
  freshIndex.querySelector<HTMLInputElement>('[data-alter-index-column="note"]')?.click();
  await sleep(50);
  freshIndex.querySelector<HTMLInputElement>('[data-alter-index-column="legacy"]')?.click();
  await scriptOf('("note", "legacy")');
  dialog
    ?.querySelector<HTMLButtonElement>(
      '[data-alter-column="existing"][data-alter-name="legacy"] [data-alter-drop="drop"]',
    )
    ?.click();
  const stripped = await scriptOf('CREATE INDEX "smoke_alter_note_idx" ON "smoke_alter" ("note")');
  check(
    "改表的对话框：新索引里的一列后来删了，索引跟着少这一列，改动里不留它",
    stripped ===
      'DROP INDEX "smoke_alter_by_score";\nALTER TABLE "smoke_alter" DROP COLUMN "score";\nALTER TABLE "smoke_alter" DROP COLUMN "legacy";\nALTER TABLE "smoke_alter" ADD COLUMN "ui_column" TEXT;\nCREATE INDEX "smoke_alter_note_idx" ON "smoke_alter" ("note");' &&
      dialog?.querySelector('[data-alter-index="new"] [data-alter-index-column="legacy"]') ===
        null &&
      dialog?.querySelector<HTMLInputElement>(
        '[data-alter-index="new"] [data-alter-index-column="note"]',
      )?.checked === true,
    stripped,
  );

  // 这一批里刚加了外键的列：删不了——按钮点不了、写明原因
  dialog?.querySelector<HTMLButtonElement>("[data-alter-add-key]")?.click();
  const freshKey = await waitFor("新外键的那一行", () =>
    dialog?.querySelector('[data-alter-key="new"]'),
  );
  chooseIn(freshKey.querySelector<HTMLSelectElement>("[data-alter-key-column-select]")!, "note");
  // 能引用的表是另外读回来的：等到它出现在下拉框里
  await waitFor("外键能引用的表", () =>
    Array.from(freshKey.querySelectorAll<HTMLSelectElement>("[data-alter-key-table] option")).some(
      (option) => option.value === "smoke_alter_parent",
    )
      ? true
      : null,
  );
  chooseIn(
    freshKey.querySelector<HTMLSelectElement>("[data-alter-key-table]")!,
    "smoke_alter_parent",
  );
  await waitFor("外键那一处列出来", () =>
    (
      dialog?.querySelector('[data-alter-plan] [data-schema-change="unsupported"]')?.textContent ??
      ""
    ).includes("不能给已有的表加外键")
      ? true
      : null,
  );
  const noteDrop = dialog?.querySelector<HTMLButtonElement>(
    '[data-alter-column="existing"][data-alter-name="note"] [data-alter-drop]',
  );
  check(
    "改表的对话框：这一批里刚加了外键的列，删列按钮点不了、写明原因",
    noteDrop?.disabled === true &&
      noteDrop.title === "这一列上刚加了外键：带外键的列删不了；要删这一列，先去掉那个外键",
    JSON.stringify({ disabled: noteDrop?.disabled, title: noteDrop?.title }),
  );
  window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
  await waitFor("对话框关上", () => (document.querySelector("[data-alter-columns]") ? null : true));
  check(
    "改表的对话框：关掉之后表没有变",
    JSON.stringify(await columnsOf()) === JSON.stringify(initial),
    "",
  );

  // 预览：只读。SQLite 改不了列的类型 / 可空、加不了外键——这三处原样列出来、写明原因，不生成语句
  const whole: AlterOp[] = [
    { op: "modify_column", name: "name", declaredType: "INTEGER", nullable: true },
    { op: "drop_index", name: "smoke_alter_by_score" },
    {
      op: "add_column",
      column: { name: "email", declaredType: "TEXT", nullable: false, defaultValue: "''" },
    },
    { op: "add_column", column: { name: "parent_id", declaredType: "INTEGER", nullable: true } },
    { op: "add_index", unique: true, columns: ["email"] },
    {
      op: "add_foreign_key",
      column: "parent_id",
      referencesTable: "smoke_alter_parent",
      referencesColumn: "id",
    },
    { op: "drop_column", name: "legacy" },
  ];
  const plan = await ipc.alterPreview(id, table, whole);
  const expected = [
    'DROP INDEX "smoke_alter_by_score"',
    'ALTER TABLE "smoke_alter" DROP COLUMN "legacy"',
    `ALTER TABLE "smoke_alter" ADD COLUMN "email" TEXT NOT NULL DEFAULT ''`,
    'ALTER TABLE "smoke_alter" ADD COLUMN "parent_id" INTEGER',
    'CREATE UNIQUE INDEX "smoke_alter_email_idx" ON "smoke_alter" ("email")',
  ];
  const unscripted = plan.changes.filter((change) => change.statement === undefined);
  check(
    "改表预览：按内省到的现状拼出 5 句、按执行的先后排；做不了的三处写明原因；预览不改任何东西",
    plan.dialect === "sqlite" &&
      JSON.stringify(plan.script) === JSON.stringify(expected) &&
      JSON.stringify(plan.batch) === JSON.stringify(expected) &&
      unscripted.length === 3 &&
      unscripted.every((change) => (change.note ?? "").includes("重建表")) &&
      (plan.note ?? "").includes("有 3 处在这种数据库上做不了") &&
      JSON.stringify(await columnsOf()) === JSON.stringify(initial),
    JSON.stringify(plan),
  );

  // 改动不对：在拼语句之前就拒绝，说清楚是哪里
  const refusals: [string, string, AlterOp[], string][] = [
    ["列名里带控制字符", table, [addColumnOp("a\nb", "TEXT")], "控制字符"],
    [
      "索引的列不在表上",
      table,
      [{ op: "add_index", name: "nope_idx", unique: false, columns: ["nope"] }],
      "「nope」不是这张表的列",
    ],
    [
      "外键引用的表不存在",
      table,
      [
        {
          op: "add_foreign_key",
          column: "note",
          referencesTable: "nowhere",
          referencesColumn: "id",
        },
      ],
      "这条连接上没有叫「nowhere」的表",
    ],
    ["删主键里的列", table, [{ op: "drop_column", name: "id" }], "主键里的列"],
    [
      "索引名被占用",
      table,
      [{ op: "add_index", name: "customers_score", unique: false, columns: ["note"] }],
      "已经被占用",
    ],
    ["删的列还在索引里", table, [{ op: "drop_column", name: "score" }], "要先删掉这个索引"],
    [
      "刚加了外键的列又要删",
      table,
      [
        { op: "drop_column", name: "legacy" },
        {
          op: "add_foreign_key",
          column: "legacy",
          referencesTable: "smoke_alter_parent",
          referencesColumn: "id",
        },
      ],
      "删掉的列上加不了索引和外键",
    ],
    ["没有改动", table, [], "没有要做的改动"],
    ["目标是视图", "vip_customers", [addColumnOp("c", "TEXT")], "只能修改表的结构"],
  ];
  const refused: string[] = [];
  for (const [what, target, ops, expectedMessage] of refusals) {
    const outcome = await failureOf(() => ipc.alterPreview(id, target, ops));
    if (
      outcome === null ||
      outcome.code !== "validation" ||
      !outcome.message.includes(expectedMessage)
    )
      refused.push(`${what}：${outcome === null ? "没有报错" : outcome.message}`);
  }
  check(
    "改动不对的九种情况：都在拼语句之前拒绝，说清楚是哪里",
    refused.length === 0,
    refused.join("；"),
  );
  const impossible = await expectError("validation", () =>
    ipc.alterPropose(id, table, [{ op: "modify_column", name: "name", declaredType: "INTEGER" }]),
  );
  check("做不了的改动评估不了（没有可以执行的语句）", impossible === "", impossible);

  // 评估：高风险、要输入的是目标表的名字、留整表快照；卡片上的语句就是预览里的那几句
  const proposal = await ipc.alterPropose(id, table, whole);
  const report = await ipc.safetyConfirm(proposal.id, { phrase: "smoke_alter" });
  const after = await structureNow();
  const row = (await ipc.queryRows(id, queryOf(table, 0, 10))).rows[0]?.cells.map(
    (cell) => cell.value ?? null,
  );
  check(
    "改表经闸门：高风险、要输入目标表的名字，卡片上的语句就是预览里的那几句；执行之后列、索引都变了，已有的行还在",
    proposal.source === "schema" &&
      proposal.level === "l2" &&
      proposal.confirmation === "table_name" &&
      proposal.target === "smoke_alter" &&
      !proposal.undoable &&
      JSON.stringify(proposal.statements) === JSON.stringify(expected) &&
      // 删掉的索引留一份定义，表留一张整表快照
      report.snapshots.length === 2 &&
      after.columns.map((column) => column.name).join() === "id,name,note,score,email,parent_id" &&
      // SQLite 改不了的那一处原样留着
      after.columns[1]?.declaredType === "TEXT" &&
      !after.columns[1]?.nullable &&
      after.indexes.some((index) => index.name === "smoke_alter_email_idx" && index.unique) &&
      !after.indexes.some((index) => index.name === "smoke_alter_by_score") &&
      after.foreignKeys.length === 0 &&
      JSON.stringify(row) === JSON.stringify(["1", "甲", "备注", "3", "", null]),
    JSON.stringify({ proposal, snapshots: report.snapshots.length, after, row }),
  );

  // 评估之后表被别的窗口动过：确认时拒绝，什么都不会执行（另一个提议是合法的：先执行它，表就变了）
  const stale = await ipc.alterPropose(id, table, [addColumnOp("extra", "TEXT")]);
  const rival = await ipc.alterPropose(id, table, [addColumnOp("other", "TEXT")]);
  await ipc.safetyConfirm(rival.id, { phrase: "smoke_alter" });
  const refusedStale = await expectError("conflict", () =>
    ipc.safetyConfirm(stale.id, { phrase: "smoke_alter" }),
  );
  const last = await columnsOf();
  check(
    "评估之后表的结构变过：确认时拒绝（冲突），那一列没有被加上",
    refusedStale === "" && !last.includes("extra") && last.includes("other"),
    `${refusedStale} ${last.join()}`,
  );
  check(
    "预览、被拒的改动、结构变过的提议：变更历史只多了执行过的两条（结构对比、可视化改表各一条）",
    (await ipc.safetyHistory(null, 1000)).length === historyBefore + 2,
    `${historyBefore} → ${(await ipc.safetyHistory(null, 1000)).length}`,
  );

  // 只读连接：预览拼得出来；评估被拒绝
  await ipc.connectDatabase(readOnly.id);
  const onReadOnly = await ipc.alterPreview(readOnly.id, table, [addColumnOp("never", "TEXT")]);
  const writeOnReadOnly = await expectError("blocked", () =>
    ipc.alterPropose(readOnly.id, table, [addColumnOp("never", "TEXT")]),
  );
  check(
    "只读连接：预览拼得出来（一句），评估被拒绝",
    onReadOnly.script.length === 1 && writeOnReadOnly === "",
    `${onReadOnly.script.length} 句 ${writeOnReadOnly}`.trim(),
  );
}

/**
 * 可视化改表在服务型数据库上：语句按本方言的写法生成——MySQL / MariaDB 一次只执行一条、改类型重写干净列的定义；
 * PostgreSQL 一个事务。类型名里夹着别的子句的整体拒绝；评估之后表被动过的，确认时拒绝。
 * scripts/smoke.py 直接到夹具容器里读结构核对。
 */
async function runServerAlter(
  engine: "mysql" | "postgres",
  id: string,
  database: string,
): Promise<void> {
  const label = engine === "mysql" ? "MySQL" : "PostgreSQL";
  const q = engine === "mysql" ? "`" : '"';
  const schema = engine === "mysql" ? database : "public";
  const table = `${schema}.smoke_alter`;
  const parent = `${schema}.smoke_alter_parent`;
  const quoted = `${q}${schema}${q}.${q}smoke_alter${q}`;
  const whole: AlterOp[] = [
    { op: "modify_column", name: "name", declaredType: "varchar(120)", nullable: true },
    { op: "drop_index", name: "smoke_alter_by_score" },
    {
      op: "add_column",
      column: { name: "email", declaredType: "varchar(120)", nullable: false, defaultValue: "''" },
    },
    { op: "add_column", column: { name: "parent_id", declaredType: "int", nullable: true } },
    { op: "add_index", unique: true, columns: ["email"] },
    { op: "add_foreign_key", column: "parent_id", referencesTable: parent, referencesColumn: "id" },
    { op: "drop_column", name: "legacy" },
  ];
  const addEmail = whole[2] as Extract<AlterOp, { op: "add_column" }>;
  const addParent = whole[3] as Extract<AlterOp, { op: "add_column" }>;
  const addEmailIndex = whole[4] as Extract<AlterOp, { op: "add_index" }>;
  const addKey = whole[5] as Extract<AlterOp, { op: "add_foreign_key" }>;
  const widen = whole[0] as Extract<AlterOp, { op: "modify_column" }>;
  const expected = [
    `ALTER TABLE ${quoted} DROP INDEX ${q}smoke_alter_by_score${q}`,
    `ALTER TABLE ${quoted} DROP COLUMN ${q}legacy${q}`,
    `ALTER TABLE ${quoted} ADD COLUMN ${q}email${q} varchar(120) NOT NULL DEFAULT ''`,
    `ALTER TABLE ${quoted} ADD COLUMN ${q}parent_id${q} int`,
    ...(engine === "mysql"
      ? [`ALTER TABLE ${quoted} MODIFY COLUMN ${q}name${q} varchar(120) NULL`]
      : [
          `ALTER TABLE ${quoted} ALTER COLUMN ${q}name${q} TYPE varchar(120)`,
          `ALTER TABLE ${quoted} ALTER COLUMN ${q}name${q} DROP NOT NULL`,
        ]),
    `CREATE UNIQUE INDEX ${q}smoke_alter_email_idx${q} ON ${quoted} (${q}email${q})`,
    `ALTER TABLE ${quoted} ADD CONSTRAINT ${q}smoke_alter_parent_id_fkey${q} FOREIGN KEY (${q}parent_id${q}) REFERENCES ${q}${schema}${q}.${q}smoke_alter_parent${q} (${q}id${q})`,
  ];
  // MySQL 上删索引写表名，PostgreSQL 上写带模式的索引名
  if (engine === "postgres")
    expected[0] = `DROP INDEX ${q}${schema}${q}.${q}smoke_alter_by_score${q}`;

  const plan = await ipc.alterPreview(id, table, whole);
  const planned =
    JSON.stringify(plan.script) === JSON.stringify(expected) &&
    JSON.stringify(plan.batch) ===
      JSON.stringify(engine === "mysql" ? expected.slice(0, 1) : expected) &&
    (engine === "mysql"
      ? (plan.note ?? "").includes("一次只执行一条") &&
        (plan.note ?? "").includes(`（共 ${expected.length} 条）`)
      : plan.note === undefined);
  // 类型名里夹着别的子句：拼出来的语句与要做的事对不上，整体拒绝
  const injected = await failureOf(() =>
    ipc.alterPreview(id, table, [
      {
        op: "add_column",
        column: {
          name: "c",
          declaredType: `varchar(20), DROP COLUMN ${q}legacy${q}`,
          nullable: true,
        },
      },
    ]),
  );
  check(
    `${label}：改表预览——语句按本方言的写法${engine === "mysql" ? "，改类型把干净列的定义重写，一次只执行一条" : "，一个事务"}；类型名里夹着别的子句的整体拒绝`,
    planned && injected?.code === "validation" && injected.message.includes("对不上") === true,
    JSON.stringify({ plan, injected: injected?.message }),
  );

  // PostgreSQL 的对象树里索引名带着模式前缀（public.xxx）：按最后一段比
  const indexName = (index: { name: string }): string => index.name.split(".").pop() ?? index.name;
  const structureNow = async () => ipc.tableStructure(id, table);
  const run = async (ops: AlterOp[], phrase: string) => {
    const proposal = await ipc.alterPropose(id, table, ops);
    const report = await ipc.safetyConfirm(proposal.id, { phrase });
    return { proposal, report };
  };
  if (engine === "mysql") {
    // 一条一条地执行：每执行一条，重新按新的结构拼下一条
    const steps: [AlterOp[], string][] = [
      [[widen], "改类型和可空"],
      [[addEmail, addEmailIndex], "加列"],
      [[addEmailIndex], "建索引"],
      [[addParent], "加外键列"],
      [[addKey], "加外键"],
    ];
    const results: boolean[] = [];
    for (const [ops] of steps) {
      const before = await ipc.alterPreview(id, table, ops);
      const { proposal, report } = await run(ops, "smoke_alter");
      results.push(
        before.batch.length === 1 &&
          JSON.stringify(proposal.statements) === JSON.stringify(before.batch) &&
          proposal.level === "l2" &&
          proposal.confirmation === "table_name" &&
          proposal.target === table &&
          report.snapshots.length === 1,
      );
    }
    const after = await structureNow();
    check(
      `${label}：改表一条一条地执行（改类型、加列、建索引、加外键列、加外键），每一条都是高风险、留快照，卡片上的就是预览里的那一句`,
      results.length === 5 &&
        results.every(Boolean) &&
        after.columns.map((column) => column.name).join() ===
          "id,name,note,score,legacy,email,parent_id" &&
        after.columns[1]?.nullable === true &&
        after.columns[1]?.declaredType.toLowerCase().includes("varchar(120)") === true &&
        after.indexes.some(
          (index) => indexName(index) === "smoke_alter_email_idx" && index.unique,
        ) &&
        after.foreignKeys.some(
          (key) => key.column === "parent_id" && key.referencesTable === parent,
        ),
      JSON.stringify({ results, after }),
    );
  } else {
    const { proposal, report } = await run(whole, "smoke_alter");
    const after = await structureNow();
    check(
      `${label}：改表经闸门——一个事务执行八句，卡片上的语句就是预览里的那几句；执行之后列、索引、外键都是想要的样子`,
      JSON.stringify(proposal.statements) === JSON.stringify(expected) &&
        proposal.level === "l2" &&
        proposal.confirmation === "table_name" &&
        // 删掉的索引留一份定义，表留一张整表快照
        report.snapshots.length === 2 &&
        after.columns.map((column) => column.name).join() ===
          "id,name,note,score,email,parent_id" &&
        after.columns[1]?.nullable === true &&
        after.columns[1]?.declaredType.toLowerCase().includes("character varying(120)") === true &&
        after.columns.some((column) => column.name === "email" && !column.nullable) &&
        after.indexes.some(
          (index) => indexName(index) === "smoke_alter_email_idx" && index.unique,
        ) &&
        !after.indexes.some((index) => indexName(index) === "smoke_alter_by_score") &&
        after.foreignKeys.some(
          (key) => key.column === "parent_id" && key.referencesTable === parent,
        ),
      JSON.stringify({ proposal, snapshots: report.snapshots.length, after }),
    );
  }

  // 评估之后表被动过：确认时拒绝
  const stale = await ipc.alterPropose(id, table, [addColumnOp("extra", "text")]);
  const rival = await ipc.alterPropose(id, table, [addColumnOp("other", "text")]);
  await ipc.safetyConfirm(rival.id, { phrase: "smoke_alter" });
  const refusedStale = await expectError("conflict", () =>
    ipc.safetyConfirm(stale.id, { phrase: "smoke_alter" }),
  );
  const names = (await structureNow()).columns.map((column) => column.name);
  check(
    `${label}：评估之后表的结构变过，确认时拒绝（冲突），那一列没有被加上`,
    refusedStale === "" && !names.includes("extra") && names.includes("other"),
    `${refusedStale} ${names.join()}`,
  );
}

/** 把文本写进受控 `<textarea>` 并派发 React 能感知到的 input 事件。 */
function typeTextArea(area: HTMLTextAreaElement, value: string): void {
  Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set?.call(area, value);
  area.dispatchEvent(new Event("input", { bubbles: true }));
}

/**
 * 对象管理（SQLite）：从对象树点"+"新建视图，经确认卡片执行；再通过"编辑定义…"原地替换（同事务先删后建 + 留定义快照），
 * 验证并发冲突、只读拦截、SQLite 拒绝函数 / 存储过程，验证触发器新建 / 编辑 / 删除，最后经界面"删除…"删掉视图回到初始状态。
 */
async function runObjectManagementScenario(
  saved: ConnectionConfig,
  readOnly: ConnectionConfig,
): Promise<void> {
  const id = saved.id;
  const confirmCardInDom = () =>
    Array.from(document.querySelectorAll<HTMLElement>('[role="dialog"]')).find((node) =>
      (node.textContent ?? "").includes("确认要执行的写操作"),
    ) ?? null;

  useWorkspaceStore.getState().setActive(id);
  useWorkspaceStore.getState().setPane(id, "object");
  const createBtn = await waitFor("对象树头部新建对象按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-object-create]"),
  );
  createBtn.click();

  const sqlArea = await waitFor("新建对象对话框的 SQL 输入框", () =>
    document.querySelector<HTMLTextAreaElement>("[data-object-sql]"),
  );
  const fnBtn = document.querySelector<HTMLButtonElement>('[data-object-kind="function"]');
  const procBtn = document.querySelector<HTMLButtonElement>('[data-object-kind="procedure"]');
  check(
    "对象管理（SQLite）：新建对话框打开并载入视图模板，函数与存储过程按钮置灰不可用",
    sqlArea.value.includes("CREATE VIEW") && fnBtn?.disabled === true && procBtn?.disabled === true,
    `${sqlArea.value.slice(0, 80)}；fn=${fnBtn?.disabled} proc=${procBtn?.disabled}`,
  );

  // 1. 界面新建视图 smoke_obj_view
  typeTextArea(sqlArea, "CREATE VIEW smoke_obj_view AS SELECT id, name FROM customers;");
  await sleep(60);
  document.querySelector<HTMLButtonElement>("[data-object-submit]")?.click();
  const createCard = await waitFor("新建视图的确认卡片", confirmCardInDom);
  const createCardText = createCard.textContent ?? "";
  typePhrase("smoke_obj_view");
  await sleep(50);
  const execCreate = Array.from(createCard.querySelectorAll("button")).find((btn) =>
    (btn.textContent ?? "").includes("执行"),
  );
  execCreate?.click();
  await waitFor("新建视图确认卡片收起", () => (confirmCardInDom() ? null : true));
  let afterCreateObjects: DbObject[] = [];
  for (const deadline = Date.now() + 10_000; ;) {
    afterCreateObjects = await ipc.listObjects(id);
    if (
      afterCreateObjects.some((o) => o.kind === "view" && o.name === "smoke_obj_view") ||
      Date.now() > deadline
    ) {
      break;
    }
    await sleep(100);
  }
  check(
    "对象管理（SQLite）：通过界面新建视图经安全闸门执行（来源为对象管理、输入对象名确认）",
    createCardText.includes("来源：对象管理") &&
      createCardText.includes("请输入对象名") &&
      afterCreateObjects.some((o) => o.kind === "view" && o.name === "smoke_obj_view"),
    createCardText.slice(0, 180),
  );

  // 2. 界面编辑视图定义：SQLite 同事务 DROP + CREATE，执行前留定义快照
  const viewObj: DbObject = { kind: "view", name: "smoke_obj_view" };
  useWorkspaceStore.getState().select(id, viewObj);
  const editBtn = await waitFor("视图详情的编辑定义按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-object-edit]"),
  );
  editBtn.click();
  const editArea = await waitFor("编辑对象对话框的 SQL 输入框", () =>
    document.querySelector<HTMLTextAreaElement>("[data-object-sql]"),
  );
  typeTextArea(editArea, "CREATE VIEW smoke_obj_view AS SELECT id, name, score FROM customers;");
  await sleep(60);
  document.querySelector<HTMLButtonElement>("[data-object-submit]")?.click();
  const editCard = await waitFor("编辑视图的确认卡片", confirmCardInDom);
  const editCardText = editCard.textContent ?? "";
  typePhrase("smoke_obj_view");
  await sleep(50);
  Array.from(editCard.querySelectorAll("button"))
    .find((btn) => (btn.textContent ?? "").includes("执行"))
    ?.click();
  await waitFor("编辑视图确认卡片收起", () => (confirmCardInDom() ? null : true));
  const updatedViewDdl = await ipc.objectDdl(id, viewObj);
  check(
    "对象管理（SQLite）：通过界面编辑视图定义（同事务先 DROP 再 CREATE，执行前留定义快照）",
    editCardText.includes("执行 2 条语句") &&
      editCardText.includes("执行前留下定义") &&
      updatedViewDdl.includes("score"),
    `${editCardText.slice(0, 180)}；ddl=${updatedViewDdl}`,
  );

  // 3. 并发冲突与只读连接、SQLite 函数 / 过程拒绝、触发器全流程
  const staleDraft = await ipc.objectEditDraft(id, viewObj);
  const freshEdit = await ipc.objectProposeReplace(
    id,
    viewObj,
    "CREATE VIEW smoke_obj_view AS SELECT id, name, email FROM customers;",
    staleDraft.currentDdl,
  );
  await ipc.safetyConfirm(freshEdit.id, { phrase: "smoke_obj_view" });
  const staleErr = await expectError("conflict", () =>
    ipc.objectProposeReplace(
      id,
      viewObj,
      "CREATE VIEW smoke_obj_view AS SELECT id FROM customers;",
      staleDraft.currentDdl,
    ),
  );
  const sqliteFnErr = await expectError("validation", () =>
    ipc.objectTemplate(id, "function" as ManagedKind, null),
  );
  await ipc.connectDatabase(readOnly.id);
  const roTpl = await ipc.objectTemplate(readOnly.id, "view", "customers");
  const roDraft = await ipc.objectEditDraft(readOnly.id, viewObj);
  const roCreate = await expectError("blocked", () =>
    ipc.objectProposeCreate(readOnly.id, "view", "CREATE VIEW smoke_ro_v AS SELECT 1"),
  );
  const roReplace = await expectError("blocked", () =>
    ipc.objectProposeReplace(readOnly.id, viewObj, roDraft.editableSql, roDraft.currentDdl),
  );
  const roDrop = await expectError("blocked", () =>
    ipc.objectProposeDrop(readOnly.id, viewObj, false),
  );
  check(
    "对象管理（SQLite）：旧定义提交报冲突；SQLite 拒绝函数模板；只读连接允许预览但拦截所有写提议",
    staleErr === "" &&
      sqliteFnErr === "" &&
      roTpl.sql.includes("CREATE VIEW") &&
      roDraft.canReplace &&
      roCreate === "" &&
      roReplace === "" &&
      roDrop === "",
    JSON.stringify({ staleErr, sqliteFnErr, roCreate, roReplace, roDrop }),
  );

  // 4. 触发器：新建 → 编辑 → 删除
  const trgCreate = await ipc.objectProposeCreate(
    id,
    "trigger",
    "CREATE TRIGGER smoke_obj_trg AFTER INSERT ON smoke_notes BEGIN SELECT 1; END",
  );
  await ipc.safetyConfirm(trgCreate.id, { phrase: "smoke_obj_trg" });
  const trgObj: DbObject = { kind: "trigger", name: "smoke_obj_trg", table: "smoke_notes" };
  const trgDraft = await ipc.objectEditDraft(id, trgObj);
  const trgEdit = await ipc.objectProposeReplace(
    id,
    trgObj,
    "CREATE TRIGGER smoke_obj_trg AFTER INSERT ON smoke_notes BEGIN SELECT 2; END",
    trgDraft.currentDdl,
  );
  const trgEditReport = await ipc.safetyConfirm(trgEdit.id, { phrase: "smoke_obj_trg" });
  const trgDdl = await ipc.objectDdl(id, trgObj);
  const trgDrop = await ipc.objectProposeDrop(id, trgObj, false);
  const trgDropReport = await ipc.safetyConfirm(trgDrop.id, { phrase: "smoke_obj_trg" });
  const afterTrgDrop = await ipc.listObjects(id);
  check(
    "对象管理（SQLite）：触发器经闸门新建、同事务编辑、删除并留定义快照",
    trgEditReport.snapshots.length === 1 &&
      trgDdl.includes("SELECT 2") &&
      trgDropReport.snapshots.length === 1 &&
      !afterTrgDrop.some((o) => o.kind === "trigger" && o.name === "smoke_obj_trg"),
    JSON.stringify({
      trgDdl,
      editSnaps: trgEditReport.snapshots.length,
      dropSnaps: trgDropReport.snapshots.length,
    }),
  );

  // 5. 界面删除视图 smoke_obj_view，恢复 SQLite 视图列表原状
  useWorkspaceStore.getState().select(id, viewObj);
  const dropBtn = await waitFor("视图详情的删除按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-object-drop]"),
  );
  dropBtn.click();
  const dropCard = await waitFor("删除视图的确认卡片", confirmCardInDom);
  typePhrase("smoke_obj_view");
  await sleep(50);
  Array.from(dropCard.querySelectorAll("button"))
    .find((btn) => (btn.textContent ?? "").includes("执行"))
    ?.click();
  await waitFor("删除视图确认卡片收起", () => (confirmCardInDom() ? null : true));
  let viewDropped = false;
  for (const deadline = Date.now() + 10_000; ;) {
    const list = await ipc.listObjects(id);
    if (!list.some((o) => o.kind === "view" && o.name === "smoke_obj_view")) {
      viewDropped = true;
      break;
    }
    if (Date.now() > deadline) break;
    await sleep(100);
  }
  const history = await ipc.safetyHistory(id, 200);
  const objectChanges = history.filter(
    (record) => record.source === "object" && record.status === "committed",
  );
  check(
    "对象管理（SQLite）：通过界面删除视图并清空选中态，审计历史记下全部对象管理操作",
    viewDropped &&
      useWorkspaceStore.getState().selection[id] === undefined &&
      objectChanges.length >= 6,
    `selection=${JSON.stringify(useWorkspaceStore.getState().selection[id])}，objectChanges=${objectChanges.length}`,
  );
}

/**
 * 跨库复制与类型映射（SQLite）：通过真实界面打开「跨库复制…」，核对目标连接初始为空（写入方向只由用户选），
 * 选定目标连接 → 自动映射并生成 CREATE TABLE → 经确认卡片建表 → 紧接着经确认卡片复制数据，
 * 再验证只读目标拦截、复制到自身拦截、类型注入拦截与审计来源 `copy`，收尾清理冒烟表。
 */
async function runCrossDbCopyScenario(
  saved: ConnectionConfig,
  readOnly: ConnectionConfig,
): Promise<void> {
  const id = saved.id;
  const copyTable = "smoke_copy_customers";
  const setInputValue = (el: HTMLInputElement | HTMLSelectElement, val: string): void => {
    const proto =
      el instanceof HTMLSelectElement ? HTMLSelectElement.prototype : HTMLInputElement.prototype;
    Object.getOwnPropertyDescriptor(proto, "value")?.set?.call(el, val);
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const confirmCardInDom = () =>
    Array.from(document.querySelectorAll<HTMLElement>('[role="dialog"]')).find((d) =>
      (d.textContent ?? "").includes("确认要执行的写操作"),
    ) ?? null;

  // 先选中 customers 表并打开「跨库复制…」对话框
  useWorkspaceStore.getState().select(id, { kind: "table", name: "customers" });
  const copyBtn = await waitFor("跨库复制按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-copy-open]"),
  );
  copyBtn.click();

  const targetSelect = await waitFor("目标连接下拉框", () =>
    document.querySelector<HTMLSelectElement>("[data-copy-target-connection]"),
  );
  const initialEmpty = targetSelect.value === "";

  // 显式选择目标连接与新表名
  setInputValue(targetSelect, id);
  const newTableInput = await waitFor("新建表名输入框", () =>
    document.querySelector<HTMLInputElement>("[data-copy-new-table]"),
  );
  setInputValue(newTableInput, copyTable);

  const createSqlEl = await waitFor("建表预览 SQL", () => {
    const pre = document.querySelector<HTMLElement>("[data-copy-create-sql]");
    return pre && (pre.textContent ?? "").includes(`"${copyTable}"`) ? pre : null;
  });
  check(
    "跨库复制（SQLite）：目标连接初始为空由用户显式选择，选定后生成建表语句预览",
    initialEmpty && (createSqlEl.textContent ?? "").includes("CREATE TABLE"),
    `initialEmpty=${initialEmpty}，sql=${createSqlEl.textContent ?? ""}`,
  );

  // 第 1 步：经确认卡片建表
  const proposeCreateBtn = await waitFor("建表提议按钮可点", () => {
    const btn = document.querySelector<HTMLButtonElement>("[data-copy-propose-create]");
    return btn && !btn.disabled ? btn : null;
  });
  proposeCreateBtn.click();
  const createCard = await waitFor("建表确认卡片", confirmCardInDom);
  const createCardText = createCard.textContent ?? "";
  const createPhrase = createCard.querySelector<HTMLInputElement>("#safety-confirm-phrase");
  if (!createPhrase) throw new Error("跨库复制建表确认卡片缺少表名确认框");
  setInputValue(createPhrase, copyTable);
  const execCreateBtn = await waitFor("建表执行按钮可点", () => {
    const btn = Array.from(createCard.querySelectorAll<HTMLButtonElement>("button")).find((b) =>
      (b.textContent ?? "").includes("执行"),
    );
    return btn && !btn.disabled ? btn : null;
  });
  execCreateBtn.click();

  // 第 2 步：建表成功后直接点「2. 评估并复制这 N 行数据」经确认卡片写入
  const proposeDataBtn = await waitFor("第 2 步复制数据按钮", () => {
    const btn = document.querySelector<HTMLButtonElement>("[data-copy-propose-data]");
    return btn && !btn.disabled ? btn : null;
  });
  proposeDataBtn.click();
  const dataCard = await waitFor("数据复制确认卡片", confirmCardInDom);
  const dataCardText = dataCard.textContent ?? "";
  const dataPhrase = dataCard.querySelector<HTMLInputElement>("#safety-confirm-phrase");
  if (dataPhrase) setInputValue(dataPhrase, copyTable);
  const execDataBtn = await waitFor("数据复制执行按钮可点", () => {
    const btn = Array.from(dataCard.querySelectorAll<HTMLButtonElement>("button")).find((b) =>
      (b.textContent ?? "").includes("执行"),
    );
    return btn && !btn.disabled ? btn : null;
  });
  execDataBtn.click();
  await waitFor("跨库复制对话框关闭", () =>
    document.querySelector("[data-copy-direction]") ? null : true,
  );

  const srcCount = (await ipc.queryRows(id, queryOf("customers", 0, 5))).total;
  const dstCount = (await ipc.queryRows(id, queryOf(copyTable, 0, 5))).total;
  const copyHistory = (await ipc.safetyHistory(id, 40)).filter((r) => r.source === "copy");
  check(
    "跨库复制（SQLite）：两步经安全闸门建表并复制全部行，审计来源记为跨库复制",
    createCardText.includes("跨库复制") &&
      dataCardText.includes("跨库复制") &&
      dstCount === srcCount &&
      dstCount > 0 &&
      copyHistory.length >= 2,
    JSON.stringify({ srcCount, dstCount, copyHistory: copyHistory.length }),
  );

  // 防线检查：只读目标拦截、复制到自身拦截、恶意类型注入拦截
  const roPreview = await ipc.copyPreviewCreate({
    sourceConnectionId: id,
    sourceTable: "customers",
    targetConnectionId: readOnly.id,
    targetSchema: null,
    targetTable: "smoke_copy_ro_test",
    columns: null,
  });
  const roCreateErr = await expectError("blocked", () =>
    ipc.copyProposeCreate({
      sourceConnectionId: id,
      sourceTable: "customers",
      targetConnectionId: readOnly.id,
      targetSchema: null,
      targetTable: "smoke_copy_ro_test",
      columns: null,
    }),
  );
  const selfCopyErr = await expectError("validation", () =>
    ipc.copyProposeData({
      sourceConnectionId: id,
      sourceTable: "customers",
      targetConnectionId: id,
      targetTable: "customers",
      mapping: [{ sourceName: "id", targetName: "id" }],
      mode: "append",
    }),
  );
  const injectErr = await expectError("validation", () =>
    ipc.copyProposeCreate({
      sourceConnectionId: id,
      sourceTable: "customers",
      targetConnectionId: id,
      targetSchema: null,
      targetTable: "smoke_copy_evil",
      columns: [
        {
          sourceName: "id",
          targetName: "id",
          targetType: "INTEGER DEFAULT 1",
          nullable: false,
          primaryKey: true,
          include: true,
        },
      ],
    }),
  );
  check(
    "跨库复制（SQLite）：只读目标允许预览但拒绝建表，复制到自身与类型注入均被拦截",
    Boolean(roPreview.createSql) && roCreateErr === "" && selfCopyErr === "" && injectErr === "",
    JSON.stringify({ roCreateErr, selfCopyErr, injectErr }),
  );

  // 清理冒烟新建的副本表，避免影响后续 ER 图 / 表个数断言（DROP TABLE 为 L3，按 confirmation 传库名或表名）
  const drop = await ipc.safetyRunSql(id, "editor", `DROP TABLE "${copyTable}"`, []);
  if (drop.kind !== "proposal") throw new Error("清理跨库复制表应经安全闸门");
  await ipc.safetyConfirm(drop.proposal.id, {
    phrase: drop.proposal.confirmation === "database_name" ? drop.proposal.databaseName : copyTable,
  });
}

/** 外部备份入口（P7）：SQLite 界面走查内置在线热备、只读连接允许备份、禁止覆盖源库与 sqlite3 .dump。 */
async function runExternalBackupScenario(
  saved: ConnectionConfig,
  readOnly: ConnectionConfig,
  dbPath: string,
): Promise<void> {
  await progress("外部备份（SQLite）");
  useWorkspaceStore.getState().setPane(saved.id, "object");
  const openBtn = await waitFor("对象树外部备份按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-backup-open]"),
  );
  openBtn.click();

  const cmdPreview = await waitFor("外部备份命令预览", () => {
    const pre = document.querySelector<HTMLElement>("[data-backup-command-preview]");
    return pre && (pre.textContent ?? "").includes("VACUUM INTO") ? pre : null;
  });
  const backupDbPath = `${dbPath}.backup.db`;
  const outputInput = await waitFor("备份保存路径输入框", () =>
    document.querySelector<HTMLInputElement>("[data-backup-output-path]"),
  );
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(
    outputInput,
    backupDbPath,
  );
  outputInput.dispatchEvent(new Event("input", { bubbles: true }));
  outputInput.dispatchEvent(new Event("change", { bubbles: true }));

  const runBtn = await waitFor("开始备份按钮可点", () => {
    const btn = document.querySelector<HTMLButtonElement>("[data-backup-run]");
    return btn && !btn.disabled ? btn : null;
  });
  runBtn.click();

  const reportEl = await waitFor("备份完成报告", () =>
    document.querySelector<HTMLElement>("[data-backup-report]"),
  );
  check(
    "外部备份（SQLite）：通过界面完成内置在线热备（VACUUM INTO）",
    (cmdPreview.textContent ?? "").includes("VACUUM INTO") &&
      (reportEl.textContent ?? "").includes("备份完成") &&
      (reportEl.textContent ?? "").includes(backupDbPath),
    reportEl.textContent ?? "",
  );
  const dialog = reportEl.closest<HTMLElement>('[role="dialog"]');
  if (dialog) buttonIn(dialog, "完成").click();
  await waitFor("外部备份对话框关闭", () =>
    document.querySelector("[data-backup-command-preview]") ? null : true,
  );

  // 只读连接同样允许备份，且禁止覆盖源 SQLite 数据库文件自身
  const roEnv = await ipc.backupInspect(readOnly.id);
  const roBackupPath = `${dbPath}.ro.backup.db`;
  const roReport = await ipc.backupRun({
    connectionId: readOnly.id,
    engine: "sqlite_builtin",
    format: "sqlite_db",
    content: "both",
    schemas: [],
    tables: [],
    noOwner: true,
    singleTransaction: true,
    includeRoutines: true,
    outputPath: roBackupPath,
    overwrite: false,
  });
  const selfOverwriteErr = await expectError("validation", () =>
    ipc.backupRun({
      connectionId: saved.id,
      engine: "sqlite_builtin",
      format: "sqlite_db",
      content: "both",
      schemas: [],
      tables: [],
      noOwner: true,
      singleTransaction: true,
      includeRoutines: true,
      outputPath: dbPath,
      overwrite: true,
    }),
  );
  let cliOk = true;
  if (roEnv.detectedTools.some((t) => t.engine === "sqlite_cli")) {
    const cliOut = `${dbPath}.cli.backup.sql`;
    const cliRep = await ipc.backupRun({
      connectionId: readOnly.id,
      engine: "sqlite_cli",
      format: "sql",
      content: "both",
      schemas: [],
      tables: [],
      noOwner: true,
      singleTransaction: true,
      includeRoutines: true,
      outputPath: cliOut,
      overwrite: false,
    });
    cliOk = cliRep.bytes > 0;
  }
  check(
    "外部备份（SQLite）：只读连接允许热备与 sqlite3 .dump，覆盖源库自身被拦截",
    roEnv.dialect === "sqlite" && roReport.bytes > 0 && selfOverwriteErr === "" && cliOk,
    JSON.stringify({ roBytes: roReport.bytes, selfOverwriteErr, cliOk }),
  );
}

/** 导出向导补充（P7）：表与视图的「导出…」对话框交互、只读连接整表流式导出 XLSX / NDJSON / TSV 与源库覆盖防线。 */
async function runTableExportScenario(
  saved: ConnectionConfig,
  readOnly: ConnectionConfig,
  dbPath: string,
): Promise<void> {
  await progress("整表与视图导出（XLSX / NDJSON / TSV）");
  useWorkspaceStore.getState().setActive(saved.id);
  useWorkspaceStore.getState().setPane(saved.id, "object");
  useWorkspaceStore.getState().select(saved.id, { kind: "table", name: "customers" });
  const exportBtn = await waitFor("表上的整表导出按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-table-export-open]"),
  );
  const tableExportBtnCount = document.querySelectorAll("[data-table-export-open]").length;
  exportBtn.click();
  await waitFor("整表导出向导对话框", () => document.querySelector("[data-table-export-run]"));
  const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
  const radios = Array.from(
    dialog?.querySelectorAll<HTMLButtonElement>('[role="radio"]') ?? [],
  ).map((b) => (b.textContent ?? "").trim());
  dialog?.querySelector<HTMLButtonElement>("[data-table-export-clear-all]")?.click();
  const emptyHint = await waitFor("未勾选导出列提示", () =>
    document.querySelector("[data-table-export-col-hint]"),
  );
  const blockedWhenZeroCols =
    document.querySelector<HTMLButtonElement>("[data-table-export-run]")?.disabled === true;
  dialog?.querySelector<HTMLButtonElement>("[data-table-export-select-all]")?.click();
  const reenabled = await waitFor("恢复全选后可导出", () => {
    const b = document.querySelector<HTMLButtonElement>("[data-table-export-run]");
    return b && !b.disabled ? true : null;
  });
  check(
    "整表导出对话框：入口按钮唯一、5 种格式齐备（CSV / JSON / NDJSON / SQL / XLSX），0 列勾选禁提、全选恢复",
    tableExportBtnCount === 1 &&
      JSON.stringify(radios) === '["CSV","JSON","NDJSON","SQL","XLSX"]' &&
      Boolean(emptyHint) &&
      blockedWhenZeroCols &&
      Boolean(reenabled),
    JSON.stringify({ tableExportBtnCount, radios, blockedWhenZeroCols }),
  );
  window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
  await waitFor("整表导出对话框关闭", () =>
    document.querySelector("[data-table-export-run]") ? null : true,
  );

  // 视图详情同样显示且仅显示一个「导出…」按钮
  useWorkspaceStore.getState().select(saved.id, { kind: "view", name: "vip_customers" });
  await waitFor("切换到视图详情", () =>
    (document.querySelector("main h2")?.textContent ?? "").trim() === "vip_customers" ? true : null,
  );
  const viewExportBtn = await waitFor("视图上的导出按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-table-export-open]"),
  );
  const viewExportBtnCount = document.querySelectorAll("[data-table-export-open]").length;
  check(
    "视图详情同样支持且仅显示一个「导出…」入口",
    Boolean(viewExportBtn) && viewExportBtnCount === 1,
    `按钮数 ${viewExportBtnCount}`,
  );

  // 只读连接流式导出整表（XLSX + NDJSON + SQL，列子集）与视图（TSV），并验证拦截覆盖源库/WAL、非法列与非法分隔符
  const xlsxPath = `${dbPath}.table.xlsx`;
  const ndjsonPath = `${dbPath}.table.ndjson`;
  const sqlPath = `${dbPath}.table.sql`;
  const tsvPath = `${dbPath}.view.tsv`;
  const xRep = await ipc.tableExport({
    connectionId: readOnly.id,
    table: "customers",
    path: xlsxPath,
    format: "xlsx",
    columns: ["id", "name"],
    includeHeader: true,
    overwrite: false,
  });
  const nRep = await ipc.tableExport({
    connectionId: readOnly.id,
    table: "customers",
    path: ndjsonPath,
    format: "ndjson",
    columns: ["id", "name"],
    overwrite: false,
  });
  const sRep = await ipc.tableExport({
    connectionId: readOnly.id,
    table: "customers",
    path: sqlPath,
    format: "sql",
    columns: ["id", "name"],
    overwrite: false,
  });
  const vRep = await ipc.tableExport({
    connectionId: readOnly.id,
    table: "vip_customers",
    path: tsvPath,
    format: "csv",
    columns: [],
    includeHeader: true,
    delimiter: "\t",
    overwrite: false,
  });
  const selfErr = await expectError("validation", () =>
    ipc.tableExport({
      connectionId: readOnly.id,
      table: "customers",
      path: dbPath,
      format: "csv",
      columns: [],
      overwrite: true,
    }),
  );
  const walErr = await expectError("validation", () =>
    ipc.tableExport({
      connectionId: readOnly.id,
      table: "customers",
      path: `${dbPath}-wal`,
      format: "csv",
      columns: [],
      overwrite: true,
    }),
  );
  const badColErr = await expectError("validation", () =>
    ipc.tableExport({
      connectionId: readOnly.id,
      table: "customers",
      path: `${dbPath}.never.csv`,
      format: "csv",
      columns: ["nonexistent_col"],
      overwrite: false,
    }),
  );
  const badDelimErr = await expectError("validation", () =>
    ipc.tableExport({
      connectionId: readOnly.id,
      table: "customers",
      path: `${dbPath}.never.csv`,
      format: "csv",
      columns: [],
      delimiter: "x",
      overwrite: false,
    }),
  );
  check(
    "整表流式导出（只读 SQLite）：整表 XLSX / NDJSON / SQL 与视图 TSV 落盘成功，覆盖源库/WAL、非法列与非法分隔符均被拦截",
    xRep.rows === ROWS &&
      xRep.columns === 2 &&
      xRep.bytes > 0 &&
      nRep.rows === ROWS &&
      nRep.columns === 2 &&
      sRep.rows === ROWS &&
      sRep.columns === 2 &&
      vRep.rows > 0 &&
      selfErr === "" &&
      walErr === "" &&
      badColErr === "" &&
      badDelimErr === "",
    JSON.stringify({ xRep, nRep, sRep, vRep, selfErr, walErr, badColErr, badDelimErr }),
  );
}

/** 服务型数据库（MySQL / PostgreSQL）上的对象管理：视图、函数、存储过程（含 PG 重载与 CASCADE 删除）。 */
async function runServerObjects(engine: ServerKind, id: string, database: string): Promise<void> {
  const label = engine === "mysql" ? "MySQL" : "PostgreSQL";
  const prefix = engine === "mysql" ? `${database}.` : "public.";
  const table = `${prefix}smoke_customers`;
  const viewName = `${prefix}smoke_obj_view`;
  const fnName = `${prefix}smoke_obj_fn`;
  const procName = `${prefix}smoke_obj_proc`;

  // 1. 视图：新建 → CREATE OR REPLACE 编辑 → 删除
  const vCreate = await ipc.objectProposeCreate(
    id,
    "view",
    `CREATE VIEW ${viewName} AS SELECT id, name FROM ${table}`,
  );
  await ipc.safetyConfirm(vCreate.id, { phrase: "smoke_obj_view" });
  const viewObj: DbObject = { kind: "view", name: viewName };
  const vDraft = await ipc.objectEditDraft(id, viewObj);
  const vReplace = await ipc.objectProposeReplace(
    id,
    viewObj,
    `CREATE OR REPLACE VIEW ${viewName} AS SELECT id, name, score FROM ${table}`,
    vDraft.currentDdl,
  );
  const vRepReport = await ipc.safetyConfirm(vReplace.id, { phrase: "smoke_obj_view" });
  const vDdl = await ipc.objectDdl(id, viewObj);
  const vDrop = await ipc.objectProposeDrop(id, viewObj, false);
  const vDropReport = await ipc.safetyConfirm(vDrop.id, { phrase: "smoke_obj_view" });
  check(
    `${label}：对象管理（视图）——经闸门新建、CREATE OR REPLACE 原地替换并留快照、再删除`,
    vDraft.canReplace &&
      vReplace.statements.length === 1 &&
      vRepReport.snapshots.length === 1 &&
      vDdl.includes("score") &&
      vDropReport.snapshots.length === 1,
    JSON.stringify({ canReplace: vDraft.canReplace, vDdl: vDdl.slice(0, 120) }),
  );

  // 2. 函数与存储过程
  if (engine === "mysql") {
    const fnCreate = await ipc.objectProposeCreate(
      id,
      "function",
      `CREATE FUNCTION \`${database}\`.\`smoke_obj_fn\`(n INT) RETURNS INT DETERMINISTIC BEGIN RETURN n + 1; END`,
    );
    await ipc.safetyConfirm(fnCreate.id, { phrase: "smoke_obj_fn" });
    const procCreate = await ipc.objectProposeCreate(
      id,
      "procedure",
      `CREATE PROCEDURE \`${database}\`.\`smoke_obj_proc\`(IN n INT) BEGIN SELECT n; END`,
    );
    await ipc.safetyConfirm(procCreate.id, { phrase: "smoke_obj_proc" });
    const objs = await ipc.listObjects(id);
    const fnObj = objs.find((o) => o.kind === "function" && o.name === fnName);
    const procObj = objs.find((o) => o.kind === "procedure" && o.name === procName);
    const fnDraft = fnObj ? await ipc.objectEditDraft(id, fnObj) : null;
    const procDraft = procObj ? await ipc.objectEditDraft(id, procObj) : null;
    const fnReplaceErr =
      fnObj && fnDraft
        ? await expectError("validation", () =>
            ipc.objectProposeReplace(id, fnObj, fnDraft.editableSql, fnDraft.currentDdl),
          )
        : "缺对象";
    const fnDrop = fnObj ? await ipc.objectProposeDrop(id, fnObj, false) : null;
    const fnDropRep = fnDrop
      ? await ipc.safetyConfirm(fnDrop.id, { phrase: "smoke_obj_fn" })
      : null;
    const procDrop = procObj ? await ipc.objectProposeDrop(id, procObj, false) : null;
    const procDropRep = procDrop
      ? await ipc.safetyConfirm(procDrop.id, { phrase: "smoke_obj_proc" })
      : null;
    check(
      "MySQL：对象管理（函数与存储过程）——可新建与列出，编辑草稿标记不可原子替换并拒绝替换，删除前留定义快照",
      fnObj !== undefined &&
        procObj !== undefined &&
        fnDraft?.canReplace === false &&
        procDraft?.canReplace === false &&
        fnReplaceErr === "" &&
        fnDropRep?.snapshots.length === 1 &&
        procDropRep?.snapshots.length === 1,
      JSON.stringify({
        fnReplaceErr,
        fnDraft: fnDraft?.canReplace,
        procDraft: procDraft?.canReplace,
      }),
    );
  } else {
    // PostgreSQL：重载函数、签名校验、过程替换、触发器函数 CASCADE 删除
    for (const sql of [
      `CREATE FUNCTION ${fnName}(n integer) RETURNS integer LANGUAGE sql AS $$ SELECT n + 1 $$`,
      `CREATE FUNCTION ${fnName}(a integer, b text) RETURNS text LANGUAGE sql AS $$ SELECT b || a::text $$`,
    ]) {
      const p = await ipc.objectProposeCreate(id, "function", sql);
      await ipc.safetyConfirm(p.id, { phrase: "smoke_obj_fn" });
    }
    const objs = await ipc.listObjects(id);
    const ov1 = objs.find(
      (o) => o.kind === "function" && o.name === fnName && o.signature === "n integer",
    );
    const ov2 = objs.find(
      (o) => o.kind === "function" && o.name === fnName && o.signature === "a integer, b text",
    );
    const ov1Draft = ov1 ? await ipc.objectEditDraft(id, ov1) : null;
    const sigErr =
      ov1 && ov1Draft
        ? await expectError("validation", () =>
            ipc.objectProposeReplace(
              id,
              ov1,
              `CREATE OR REPLACE FUNCTION ${fnName}(n text) RETURNS text LANGUAGE sql AS $$ SELECT n $$`,
              ov1Draft.currentDdl,
            ),
          )
        : "缺重载";
    const ov1Rep =
      ov1 && ov1Draft
        ? await ipc.safetyConfirm(
            (
              await ipc.objectProposeReplace(
                id,
                ov1,
                `CREATE OR REPLACE FUNCTION ${fnName}(n integer) RETURNS integer LANGUAGE sql AS $$ SELECT n + 10 $$`,
                ov1Draft.currentDdl,
              )
            ).id,
            { phrase: "smoke_obj_fn" },
          )
        : null;
    const ov1DdlAfter = ov1 ? await ipc.objectDdl(id, ov1) : "";
    if (ov2) {
      const p = await ipc.objectProposeDrop(id, ov2, false);
      await ipc.safetyConfirm(p.id, { phrase: "smoke_obj_fn" });
    }
    const afterDropOv2 = (await ipc.listObjects(id)).filter(
      (o) => o.kind === "function" && o.name === fnName,
    );
    if (ov1) {
      const p = await ipc.objectProposeDrop(id, ov1, false);
      await ipc.safetyConfirm(p.id, { phrase: "smoke_obj_fn" });
    }

    // 存储过程：新建 → 原地替换 → 删除
    const procCreate = await ipc.objectProposeCreate(
      id,
      "procedure",
      `CREATE PROCEDURE ${procName}(IN x integer) LANGUAGE plpgsql AS $$ BEGIN PERFORM x; END; $$`,
    );
    await ipc.safetyConfirm(procCreate.id, { phrase: "smoke_obj_proc" });
    const procObj = (await ipc.listObjects(id)).find(
      (o) => o.kind === "procedure" && o.name === procName,
    );
    const procDraft = procObj ? await ipc.objectEditDraft(id, procObj) : null;
    const procRep =
      procObj && procDraft
        ? await ipc.safetyConfirm(
            (
              await ipc.objectProposeReplace(
                id,
                procObj,
                `CREATE OR REPLACE PROCEDURE ${procName}(IN x integer) LANGUAGE plpgsql AS $$ BEGIN PERFORM x + 2; END; $$`,
                procDraft.currentDdl,
              )
            ).id,
            { phrase: "smoke_obj_proc" },
          )
        : null;
    if (procObj) {
      const p = await ipc.objectProposeDrop(id, procObj, false);
      await ipc.safetyConfirm(p.id, { phrase: "smoke_obj_proc" });
    }

    // 触发器函数 CASCADE 删除：连带删除挂在表上的触发器并留两份定义快照
    const trgFnName = "public.smoke_obj_trg_fn";
    await ipc.safetyConfirm(
      (
        await ipc.objectProposeCreate(
          id,
          "function",
          `CREATE FUNCTION ${trgFnName}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$`,
        )
      ).id,
      { phrase: "smoke_obj_trg_fn" },
    );
    await ipc.safetyConfirm(
      (
        await ipc.objectProposeCreate(
          id,
          "trigger",
          `CREATE TRIGGER smoke_obj_trg AFTER INSERT ON ${table} FOR EACH ROW EXECUTE FUNCTION ${trgFnName}()`,
        )
      ).id,
      { phrase: "smoke_obj_trg" },
    );
    const trgFnObj = (await ipc.listObjects(id)).find(
      (o) => o.kind === "function" && o.name === trgFnName,
    );
    const cascadeReport = trgFnObj
      ? await ipc.safetyConfirm((await ipc.objectProposeDrop(id, trgFnObj, true)).id, {
          phrase: "smoke_obj_trg_fn",
        })
      : null;

    check(
      "PostgreSQL：对象管理（重载函数 / 存储过程 / CASCADE 删触发器函数）——签名区分、原地替换、级联留双份定义快照",
      ov1 !== undefined &&
        ov2 !== undefined &&
        sigErr === "" &&
        ov1Rep?.snapshots.length === 1 &&
        ov1DdlAfter.includes("+ 10") &&
        afterDropOv2.length === 1 &&
        afterDropOv2[0]?.signature === "n integer" &&
        procRep?.snapshots.length === 1 &&
        cascadeReport?.snapshots.length === 2,
      JSON.stringify({
        sigErr,
        ov1Snaps: ov1Rep?.snapshots.length,
        afterDropOv2: afterDropOv2.map((o) => o.signature),
        procSnaps: procRep?.snapshots.length,
        cascadeSnaps: cascadeReport?.snapshots.length,
      }),
    );
  }
}

/** 图上的盒子互不重叠、都在画布里，装得下它画的每一行（含"还有 N 列没有列出"那一行），列的中线按前端拿到的尺寸算得出来。 */
function diagramIsSound(diagram: ErDiagram): boolean {
  const tables = diagram.tables;
  const overlaps = (a: ErDiagram["tables"][number], b: ErDiagram["tables"][number]) =>
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height;
  return (
    tables.every(
      (table, index) =>
        table.width === diagram.boxWidth &&
        table.x >= 0 &&
        table.y >= 0 &&
        table.x + table.width <= diagram.width &&
        table.y + table.height <= diagram.height &&
        table.height ===
          diagram.headerHeight +
            diagram.rowHeight *
              (Math.max(table.columns.length, 1) + (table.hiddenColumns > 0 ? 1 : 0)) &&
        table.columns.every(
          (column, row) =>
            column.y ===
            table.y + diagram.headerHeight + diagram.rowHeight * row + diagram.rowHeight / 2,
        ) &&
        tables.slice(index + 1).every((other) => !overlaps(table, other)),
    ) &&
    diagram.edges.every(
      (edge) =>
        edge.fromTable < tables.length &&
        edge.toTable < tables.length &&
        edge.fromColumn < (tables[edge.fromTable]?.columns.length ?? 0) &&
        (edge.toColumn === null || edge.toColumn < (tables[edge.toTable]?.columns.length ?? 0)),
    )
  );
}

/** 图上的一条关系线写成 `表.列 -> 表.列`。 */
const edgeText = (diagram: ErDiagram, edge: ErDiagram["edges"][number]): string =>
  `${diagram.tables[edge.fromTable]?.name}.${diagram.tables[edge.fromTable]?.columns[edge.fromColumn]?.name} -> ` +
  `${diagram.tables[edge.toTable]?.name}.${diagram.tables[edge.toTable]?.columns[edge.toColumn ?? -1]?.name ?? "（表头）"}`;

/**
 * ER 图：只读——表和外键都取自内省，画过之后变更历史一条都没多。
 * 入口在对象树头部；点一张表回到它的详情。scripts/smoke.py 用另一套 SQLite 实现直接读文件核对表清单和外键。
 * 冒烟库里有一张 20 列的 smoke_wide：图上只列 16 列，盒子要多出一行放"还有 4 列没有列出"；在界面上量过，
 * 每一行的中线与后端给的位置一致，关系线的端点对着它所指的行。
 */
async function runErDiagramScenario(
  saved: ConnectionConfig,
  readOnly: ConnectionConfig,
): Promise<void> {
  const id = saved.id;
  const names = [
    "customers",
    "orders",
    "smoke_alter",
    "smoke_alter_parent",
    "smoke_diff_source",
    "smoke_diff_target",
    "smoke_notes",
    "smoke_wide",
    "tags",
  ];
  const lines = ["orders.customer_id -> customers.id", "smoke_wide.customer_id -> customers.id"];
  // 冒烟连接的标签留在最前面：后面的场景都对着它
  useWorkspaceStore.getState().setActive(id);
  useWorkspaceStore.getState().setPane(id, "object");
  await waitFor("ER 图的入口", () => document.querySelector("[data-er-toggle]"));

  // 图：整个文件的表（视图不画），两条关系线都指向 customers；没有范围这一层，没有提醒
  const historyBefore = (await ipc.safetyHistory(null)).length;
  const diagram = await ipc.erDiagram(id, null, null);
  const customers = diagram.tables.find((table) => table.name === "customers");
  const orders = diagram.tables.find((table) => table.name === "orders");
  const wide = diagram.tables.find((table) => table.name === "smoke_wide");
  const foreignKey = wide?.columns.findIndex((column) => column.name === "customer_id") ?? -1;
  const shape = JSON.stringify({
    tables: diagram.tables.map((table) => table.name),
    edges: diagram.edges.map((edge) => edgeText(diagram, edge)),
    notes: diagram.notes,
    size: [diagram.width, diagram.height],
  });
  check(
    "ER 图：画着文件里的 9 张表（视图不画）和 2 条关系线；父表在子表的左边，盒子互不重叠",
    JSON.stringify(diagram.tables.map((table) => table.name)) === JSON.stringify(names) &&
      JSON.stringify(diagram.edges.map((edge) => edgeText(diagram, edge)).sort()) ===
        JSON.stringify(lines) &&
      diagram.scope === undefined &&
      diagram.scopes.length === 0 &&
      diagram.notes.length === 0 &&
      diagramIsSound(diagram) &&
      customers !== undefined &&
      orders !== undefined &&
      customers.x < orders.x &&
      customers.x < (wide?.x ?? 0),
    shape,
  );
  check(
    "ER 图：20 列的宽表只列 16 列，外键在最后一列也列出来，另外 4 列只报个数；盒子多出一行放这个数",
    wide !== undefined &&
      wide.columns.length === 16 &&
      wide.hiddenColumns === 4 &&
      foreignKey === 15 &&
      wide.height === diagram.headerHeight + diagram.rowHeight * 17,
    JSON.stringify(
      wide === undefined
        ? null
        : {
            columns: wide.columns.map((column) => column.name),
            hidden: wide.hiddenColumns,
            height: wide.height,
          },
    ),
  );

  // 界面：对象树头部点开，图上画着这几张表；点一张表回到它的详情
  document.querySelector<HTMLElement>("[data-er-toggle]")?.click();
  await waitFor("ER 图画出来", () => document.querySelector('[data-er-view="ready"]'));
  const drawn = Array.from(document.querySelectorAll<HTMLElement>("[data-er-table]"))
    .map((element) => element.dataset.erTable ?? "")
    .sort();
  const count = document.querySelectorAll("[data-er-edge]").length;
  check(
    "ER 图的界面：对象树头部点开，图上是这 9 张表和 2 条关系线，没有范围下拉框",
    JSON.stringify(drawn) === JSON.stringify(names) &&
      count === 2 &&
      !document.querySelector("[data-er-scope]"),
    `${drawn.join()}，${count} 条线`,
  );
  // 宽表在界面上：盒子里是表头、16 行、"还有 4 列没有列出"——每行的中线与后端给的 column.y 一致（没有被压扁），
  // 最后一行贴着盒子的底边（没有被裁掉）；关系线从外键那一行的左边出发，到 customers 的 id 那一行的右边
  const box = document.querySelector<HTMLElement>('[data-er-table="smoke_wide"]');
  const rows = box ? (Array.from(box.children) as HTMLElement[]) : [];
  const middle = (row: HTMLElement): number =>
    (wide?.y ?? 0) + row.offsetTop + row.offsetHeight / 2;
  const last = rows[17];
  const line =
    document
      .querySelector<SVGPathElement>('[data-er-edge="smoke_wide -> customers"]')
      ?.getAttribute("d") ?? "";
  const idRow = customers?.columns[0]?.y ?? -1;
  const rightEdge = (customers?.x ?? 0) + (customers?.width ?? 0);
  check(
    "ER 图的界面：宽表的 16 行和「还有 4 列没有列出」都在盒子里、没有被压扁，关系线的端点对着外键那一行和被引用的那一行",
    wide !== undefined &&
      box !== null &&
      rows.length === 18 &&
      rows.slice(1, 17).every((row, index) => middle(row) === wide.columns[index]?.y) &&
      last !== undefined &&
      (last.textContent ?? "").includes("还有 4 列没有列出") &&
      last.offsetTop + last.offsetHeight === box.clientHeight &&
      // 盒子的里面（去掉 1px 的边框）正是后端给的尺寸
      box.clientHeight === wide.height &&
      box.clientWidth === wide.width &&
      box.offsetWidth === wide.width + 2 &&
      line.startsWith(`M ${wide.x} ${wide.columns[foreignKey]?.y}`) &&
      line.endsWith(`, ${rightEdge} ${idRow}`),
    JSON.stringify({
      rows: rows.map((row) => [row.textContent?.slice(0, 12), row.offsetTop, row.offsetHeight]),
      box: box?.clientHeight,
      expected: wide?.height,
      line,
    }),
  );
  document.querySelector<HTMLElement>('[data-er-table="orders"]')?.click();
  await waitFor("回到对象详情", () =>
    !document.querySelector("[data-er-view]") &&
    (document.querySelector("main h2")?.textContent ?? "") === "orders"
      ? true
      : null,
  );
  check(
    "ER 图的界面：点一张表回到它的详情（选中的是 orders）",
    !document.querySelector("[data-er-view]") &&
      (document.querySelector("main h2")?.textContent ?? "") === "orders",
    document.querySelector("main h2")?.textContent ?? "没有标题",
  );

  // 只读连接上也画得出来（它写不了任何东西）；筛选不分大小写；SQLite 没有范围这一层
  await ipc.connectDatabase(readOnly.id);
  const onReadOnly = await ipc.erDiagram(readOnly.id, null, "ORD");
  const scoped = await expectError("validation", () => ipc.erDiagram(readOnly.id, "main", null));
  const none = await ipc.erDiagram(id, null, "没有这张表");
  check(
    "ER 图：只读连接上也画得出来（筛选不分大小写）；SQLite 不能指定范围；没有匹配的表是一张空图",
    JSON.stringify(onReadOnly.tables.map((table) => table.name)) === JSON.stringify(["orders"]) &&
      onReadOnly.filter === "ORD" &&
      onReadOnly.edges.length === 0 &&
      scoped === "" &&
      none.tables.length === 0 &&
      none.width === 0 &&
      none.height === 0,
    `${JSON.stringify(onReadOnly.tables.map((table) => table.name))} ${scoped} ${JSON.stringify([none.tables.length, none.width])}`,
  );
  // 在隔离的应用目录中验证桌面端真实 IPC，预览必须经过已连接会话校验。
  const beforeCache = await ipc.metadataCache("status");
  check(
    "结构缓存默认关闭",
    !beforeCache.enabled && !beforeCache.entries,
    JSON.stringify(beforeCache),
  );
  try {
    await ipc.metadataCache("enable");
    const objects = await ipc.listObjects(readOnly.id, 0);
    const complete = await ipc.erDiagram(readOnly.id, null, null, 0);
    await ipc.erDiagram(readOnly.id, null, "orders", 0);
    await ipc.disconnectDatabase(readOnly.id);
    const disconnected = await expectError("not_connected", () =>
      ipc.metadataPreview(readOnly.id, "objects"),
    );
    const reopened = await ipc.connectDatabase(readOnly.id);
    const cached = await ipc.metadataPreview(readOnly.id, "objects");
    const graph = await ipc.metadataPreview(readOnly.id, "diagram");
    check(
      "重连后只预览该连接的对象和未筛选的默认图",
      disconnected === "" &&
        reopened.metadataCache === true &&
        cached?.kind === "objects" &&
        JSON.stringify(cached.data) === JSON.stringify(objects) &&
        graph?.kind === "diagram" &&
        JSON.stringify(graph.data) === JSON.stringify(complete) &&
        (await ipc.metadataPreview(id, "diagram")) === null,
      JSON.stringify(await ipc.metadataCache("status")),
    );
    await ipc.metadataForget(readOnly.id);
    check(
      "按连接清除本机预览",
      (await ipc.metadataPreview(readOnly.id, "objects")) === null &&
        (await ipc.metadataPreview(readOnly.id, "diagram")) === null,
      readOnly.id,
    );
    await ipc.listObjects(readOnly.id, 1);
    const cleared = await ipc.metadataCache("clear");
    check(
      "清空本机缓存后保持启用",
      cleared.enabled && cleared.entries === 0 && cleared.bytes === 0,
      JSON.stringify(cleared),
    );
  } finally {
    await ipc.metadataCache("disable");
  }

  const historyAfter = (await ipc.safetyHistory(null)).length;
  check(
    "ER 图：画过之后变更历史一条都没多",
    historyAfter === historyBefore,
    `${historyBefore} → ${historyAfter}`,
  );
}

/**
 * 数据生成器：预览只是算一遍、不碰目标表；规则不对、值对不上目标列的类型，都在碰数据库之前报出来；
 * 评估出来的提议经确认执行、可以撤销；同一个种子造出同一批行，预览里的行就是写进去的行；
 * "引用另一张表的值"只读那一张表；清空再生成是高风险、留整表快照；数据库拒绝时整批回滚。
 * 对话框在这里点开看一眼它画出来了、预览会自己出来（逐个控件的走查在浏览器预览里做）。
 * 结束时 smoke_notes、customers、tags 都回到原样（撤销、整批回滚、从快照恢复），
 * scripts/smoke.py 用另一套实现独立核对。
 */
async function runGenerateScenarios(
  saved: ConnectionConfig,
  readOnly: ConnectionConfig,
): Promise<void> {
  const id = saved.id;
  /** 一张表全部行的文本值（NULL 记作 null）。 */
  const rowsOf = async (table: string): Promise<(string | null)[][]> =>
    (await ipc.queryRows(id, queryOf(table, 0, 500))).rows.map((row) =>
      row.cells.map((cell) => cell.value ?? null),
    );
  const generating = (
    table: string,
    rows: number,
    columns: (ColumnRule | null)[],
    seed: string | null = "种子",
    mode: "append" | "replace" = "append",
  ): GenerateRequest => ({ table, rows, mode, columns, seed });
  const keyed: ColumnRule = { kind: "sequence", start: "101", step: "1", nullPercent: 0 };
  const picked: ColumnRule = { kind: "pick", values: ["生成 甲", "生成 乙"], nullPercent: 0 };
  const notes: (ColumnRule | null)[] = [keyed, picked];
  const choices = ["生成 甲", "生成 乙"];

  const notesBefore = await rowsOf("smoke_notes");
  const tagsBefore = await rowsOf("tags");
  const customersBefore = await rowsOf("customers");
  const historyBefore = (await ipc.safetyHistory(null, 1000)).length;

  // 入口：表上有"生成数据…"，视图上没有
  useWorkspaceStore.getState().select(id, { kind: "table", name: "smoke_notes" });
  await waitFor("表上的生成数据按钮", () => document.querySelector("[data-generate-open]"));
  useWorkspaceStore.getState().select(id, { kind: "view", name: "vip_customers" });
  await waitFor("视图的详情", () =>
    (document.querySelector("main h2")?.textContent ?? "") === "vip_customers" ? true : null,
  );
  check(
    "生成数据入口：表上有「生成数据…」，视图上没有",
    !document.querySelector("[data-generate-open]"),
    "",
  );

  // 对话框：点开、看一眼默认的样子；预览在停下之后自己出来
  useWorkspaceStore.getState().select(id, { kind: "table", name: "smoke_notes" });
  const openButton = await waitFor("表上的生成数据按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-generate-open]"),
  );
  openButton.click();
  await waitFor("生成数据的对话框", () => document.querySelector("[data-generate-rows]"));
  const dialog = document.querySelector('[role="dialog"]');
  const ruleOf = (column: string) =>
    dialog?.querySelector<HTMLSelectElement>(`select[aria-label="「${column}」怎么生成"]`)?.value;
  const listed = [...(dialog?.querySelectorAll("[data-generate-column]") ?? [])].map((row) =>
    row.getAttribute("data-generate-column"),
  );
  check(
    "生成数据的对话框：标题、行数默认 1000、每一列一行、默认规则（手填的主键递增、非空的列随机文本、不留空）",
    (dialog?.textContent ?? "").includes("往「smoke_notes」里生成数据") &&
      document.querySelector<HTMLInputElement>("[data-generate-rows]")?.value === "1000" &&
      JSON.stringify(listed) === JSON.stringify(["id", "note"]) &&
      ruleOf("id") === "sequence" &&
      ruleOf("note") === "text" &&
      dialog?.querySelector("[data-generate-null]") === null,
    JSON.stringify({ listed, id: ruleOf("id"), note: ruleOf("note") }),
  );
  const sample = await waitFor("对话框里的预览", () =>
    document.querySelector("[data-generate-sample]"),
  );
  const sampleRows = [...sample.querySelectorAll("tbody tr")].map((row) =>
    [...row.querySelectorAll("td")].map((cell) => cell.textContent),
  );
  check(
    "生成数据的对话框：停下之后预览自己出来（前 5 行，种子写在上面），评估按钮可以点",
    sampleRows.length === 5 &&
      sampleRows.every(
        (row, index) => row[0] === String(index + 1) && /^[a-z]{5,12}$/.test(row[1] ?? ""),
      ) &&
      /^[0-9a-f]{32}$/.test(sample.querySelector("code")?.textContent ?? "") &&
      document.querySelector<HTMLButtonElement>("[data-generate-propose]")?.disabled === false,
    JSON.stringify(sampleRows),
  );
  window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
  await waitFor("对话框关上", () => (document.querySelector("[data-generate-rows]") ? null : true));

  // 预览只读、可以复现：同一个种子同一批行，换个种子另一批行；不给种子时后端给一个带回来
  const shown = await ipc.generatePreview(id, generating("smoke_notes", 4, notes, "种子-1"));
  const again = await ipc.generatePreview(id, generating("smoke_notes", 4, notes, "种子-1"));
  const other = await ipc.generatePreview(id, generating("smoke_notes", 4, notes, "种子-2"));
  const random = await ipc.generatePreview(id, generating("smoke_notes", 4, notes, null));
  const randomAgain = await ipc.generatePreview(id, generating("smoke_notes", 4, notes, null));
  check(
    "生成预览：列名与规则对应；同一个种子同一批行，换个种子另一批行；不给种子时后端给一个带回来、每次不同",
    JSON.stringify(shown.columns) === JSON.stringify(["id", "note"]) &&
      shown.seed === "种子-1" &&
      shown.sample.map((row) => row[0]).join(",") === "101,102,103,104" &&
      shown.sample.every((row) => choices.includes(row[1] ?? "")) &&
      JSON.stringify(shown) === JSON.stringify(again) &&
      JSON.stringify(other.sample) !== JSON.stringify(shown.sample) &&
      /^[0-9a-f]{32}$/.test(random.seed) &&
      random.seed !== randomAgain.seed,
    JSON.stringify({ shown, other: other.sample, seed: random.seed }),
  );
  const sparse = await ipc.generatePreview(
    id,
    generating(
      "smoke_wide",
      5,
      [
        null,
        { kind: "fixed", value: "x", nullPercent: 100 },
        ...Array<ColumnRule | null>(17).fill(null),
        { kind: "reference", table: "customers", column: "id", nullPercent: 0 },
      ],
      "留空",
    ),
  );
  check(
    "留空的比例：100% 全是 NULL；「引用另一张表的值」取的是那一列现有的值（预览里看得到）",
    JSON.stringify(sparse.columns) === JSON.stringify(["c01", "customer_id"]) &&
      sparse.sample.length === 5 &&
      sparse.sample.every((row) => row[0] === null && /^\d+$/.test(row[1] ?? "")),
    JSON.stringify(sparse),
  );

  // 规则不对：在生成之前就拒绝，说清楚是哪里
  const refusals: [string, GenerateRequest, string][] = [
    ["行数是 0", generating("smoke_notes", 0, notes), "一次生成 1 到 100000 行"],
    ["行数超过上限", generating("smoke_notes", 100_001, notes), "一次生成 1 到 100000 行"],
    ["目标是视图", generating("vip_customers", 1, notes), "只能往表里生成数据"],
    ["规则与表的列对不上", generating("smoke_notes", 1, [keyed]), "规则与目标表的列对不上"],
    ["没有选任何列", generating("smoke_notes", 1, [null, null]), "没有选择要生成的列"],
    [
      "非空的列要留空",
      generating("smoke_notes", 1, [
        keyed,
        { kind: "text", minLen: 5, maxLen: 8, alphabet: "letters", nullPercent: 10 },
      ]),
      "不允许为空，不能留空",
    ],
    [
      "序列超出 64 位",
      generating("smoke_notes", 2, [
        { kind: "sequence", start: "9223372036854775807", step: "1", nullPercent: 0 },
        null,
      ]),
      "超出了 64 位整数的范围",
    ],
    [
      "引用的列不存在",
      generating("smoke_notes", 1, [
        keyed,
        { kind: "reference", table: "tags", column: "nope", nullPercent: 0 },
      ]),
      "里没有叫「nope」的列",
    ],
    [
      "引用的列一个值都没有",
      generating("smoke_notes", 1, [
        keyed,
        { kind: "reference", table: "smoke_wide", column: "c01", nullPercent: 0 },
      ]),
      "里一个值都没有",
    ],
    ["种子太长", generating("smoke_notes", 1, notes, "种".repeat(65)), "种子最多 64 个字符"],
  ];
  const refused: string[] = [];
  for (const [what, request, expected] of refusals) {
    const outcome = await ipc.generatePropose(id, request).then(
      () => "没有报错",
      (err: unknown) => toAppError(err),
    );
    if (
      typeof outcome === "string" ||
      outcome.code !== "validation" ||
      !outcome.message.includes(expected)
    )
      refused.push(`${what}：${typeof outcome === "string" ? outcome : outcome.message}`);
  }
  check(
    "规则不对的十种情况：都在生成之前拒绝，说清楚是哪里",
    refused.length === 0,
    refused.join("；"),
  );

  const refusedAfter = await rowsOf("smoke_notes");
  check(
    "预览、规则不对、值对不上：目标表和被引用的表都没有变，变更历史一条都没多",
    JSON.stringify(refusedAfter) === JSON.stringify(notesBefore) &&
      JSON.stringify(await rowsOf("tags")) === JSON.stringify(tagsBefore) &&
      (await ipc.safetyHistory(null, 1000)).length === historyBefore,
    "",
  );

  // SQLite 的列没有固定类型，生成的值不在评估时按类型校验：写不进 INTEGER PRIMARY KEY 的文本由数据库拒绝，整批回滚。
  // （服务型数据库按内省到的列类型在碰数据库之前就逐处报出来，见下面 MySQL / PostgreSQL 的那一段）
  const odd = await ipc.generatePropose(
    id,
    generating(
      "smoke_notes",
      3,
      [{ kind: "fixed", value: "不是整数", nullPercent: 0 }, picked],
      "对不上",
    ),
  );
  const oddFailure = await expectError("database", () =>
    ipc.safetyConfirm(odd.id, { phrase: null }),
  );
  const oddHistory = await ipc.safetyHistory(null, 1000);
  check(
    "写不进去的值由数据库拒绝：错误码 database，整批回滚，变更历史里记成失败",
    oddFailure === "" &&
      JSON.stringify(await rowsOf("smoke_notes")) === JSON.stringify(notesBefore) &&
      oddHistory.length === historyBefore + 1 &&
      oddHistory[0]?.status === "failed",
    `${oddFailure} ${JSON.stringify(oddHistory[0])}`,
  );

  // 评估：来源是数据生成器，低风险、可以撤销；卡片上的摘要里有样例，样例就是预览里的行
  const preview = await ipc.generatePreview(id, generating("smoke_notes", 3, notes, "种子-1"));
  const proposal = await ipc.generatePropose(id, generating("smoke_notes", 3, notes, "种子-1"));
  const summary = proposal.statements[0] ?? "";
  let at = 0;
  const inOrder = preview.sample.every((row) => {
    const found = summary.indexOf(row[1] ?? "", at);
    if (found < 0) return false;
    at = found + (row[1] ?? "").length;
    return true;
  });
  check(
    "生成评估：来源是数据生成器、低风险、可撤销、不用输入名字；卡片上的摘要写着行数和样例，样例就是预览里的行",
    proposal.source === "generate" &&
      proposal.level === "l1" &&
      proposal.undoable &&
      proposal.confirmation === "none" &&
      proposal.estimatedRows === 3 &&
      proposal.statements.length === 1 &&
      summary.includes("共 3 行") &&
      summary.includes("一个事务") &&
      preview.sample.every((row) => summary.includes(row[0] ?? "")) &&
      inOrder,
    JSON.stringify({ proposal, preview: preview.sample }),
  );
  const report = await ipc.safetyConfirm(proposal.id, { phrase: null });
  const notesAfter = await rowsOf("smoke_notes");
  check(
    "生成执行：三行都写进去，值与预览里的一样",
    report.rowsAffected === 3 &&
      report.undoable &&
      JSON.stringify(notesAfter.slice(-3)) === JSON.stringify(preview.sample),
    JSON.stringify({
      report: report.rowsAffected,
      tail: notesAfter.slice(-3),
      preview: preview.sample,
    }),
  );
  await ipc.safetyUndo(report.changeId);
  check(
    "撤销生成：表回到生成之前",
    JSON.stringify(await rowsOf("smoke_notes")) === JSON.stringify(notesBefore),
    "",
  );

  // customers 上有触发器：高风险，执行前留整表快照，要输入表名；两行用同一个主键号，第二行被数据库拒绝，整批回滚
  const dup = await ipc.generatePropose(
    id,
    generating(
      "customers",
      2,
      [
        { kind: "fixed", value: "200", nullPercent: 0 },
        { kind: "fixed", value: "生成的同名", nullPercent: 0 },
        { kind: "fixed", value: "generated-same@example.com", nullPercent: 0 },
        { kind: "float_range", min: "0", max: "1", digits: 2, nullPercent: 0 },
      ],
      "重复",
    ),
  );
  check(
    "表上有触发器的生成是高风险：说明原因、要输入表名",
    dup.level === "l2" &&
      dup.confirmation === "table_name" &&
      dup.reasons.some((reason) => reason.includes("触发器")),
    JSON.stringify(dup.reasons),
  );
  const failure = await expectError("database", () =>
    ipc.safetyConfirm(dup.id, { phrase: "customers" }),
  );
  check(
    "生成出错不留半截数据：第二行撞上主键（同一个号），整批回滚",
    failure === "" && JSON.stringify(await rowsOf("customers")) === JSON.stringify(customersBefore),
    failure,
  );

  // 只读连接：预览只是算一遍，算得出来；评估被拒绝
  await ipc.connectDatabase(readOnly.id);
  const onReadOnly = await ipc.generatePreview(
    readOnly.id,
    generating("smoke_notes", 2, notes, "只读"),
  );
  const writeOnReadOnly = await expectError("blocked", () =>
    ipc.generatePropose(readOnly.id, generating("smoke_notes", 2, notes, "只读")),
  );
  check(
    "只读连接：预览算得出来（两行），评估被拒绝",
    onReadOnly.sample.length === 2 && writeOnReadOnly === "",
    `${onReadOnly.sample.length} 行 ${writeOnReadOnly}`.trim(),
  );

  // 清空再生成：高风险、要输入表名、卡片第一条是清空；之后从快照恢复
  const replace = await ipc.generatePropose(
    id,
    generating("smoke_notes", 2, notes, "清空", "replace"),
  );
  const replacePreview = await ipc.generatePreview(
    id,
    generating("smoke_notes", 2, notes, "清空", "replace"),
  );
  check(
    "清空再生成：高风险、要输入表名，卡片上第一条是清空",
    replace.level === "l2" &&
      replace.confirmation === "table_name" &&
      !replace.undoable &&
      (replace.statements[0] ?? "").startsWith("DELETE FROM") &&
      replace.reasons.some((reason) => reason.includes("现有的 1 行")),
    JSON.stringify(replace),
  );
  const replaceReport = await ipc.safetyConfirm(replace.id, { phrase: "smoke_notes" });
  check(
    "清空再生成：表里只剩生成的两行，值与预览里的一样",
    replaceReport.rowsAffected === 3 &&
      JSON.stringify(await rowsOf("smoke_notes")) === JSON.stringify(replacePreview.sample),
    JSON.stringify({
      report: replaceReport.rowsAffected,
      rows: await rowsOf("smoke_notes"),
      preview: replacePreview.sample,
    }),
  );
  const restored = await ipc.safetyProposeRestore(replaceReport.snapshots[0] ?? "");
  await ipc.safetyConfirm(restored.id, { phrase: "smoke_notes" });
  check(
    "从快照恢复：smoke_notes 回到清空之前",
    JSON.stringify(await rowsOf("smoke_notes")) === JSON.stringify(notesBefore),
    "",
  );
}

/**
 * 安全闸门的完整流程，都走真实的后端：AI 只能读、SQL 写入先提议、撤销、冲突、回收站、
 * 阈值升级、确认短语、快照恢复、历史与本地存储。结束时 customers 与 tags 都回到造数据时的样子
 * （最后一步是从快照恢复、依次撤销），scripts/smoke.py 会用另一套 SQLite 实现独立核对。
 */
async function runGateScenarios(saved: ConnectionConfig): Promise<void> {
  const id = saved.id;
  const labels = async (): Promise<(string | undefined)[]> =>
    (await ipc.queryRows(id, queryOf("tags", 0, 500))).rows.map((row) => row.cells[0]?.value);
  const customerName = async (id_: number): Promise<string | undefined> =>
    (await ipc.queryRows(id, queryOf("customers", 0, 500))).rows.find(
      (row) => row.cells[0]?.value === String(id_),
    )?.cells[1]?.value;
  const seeded = await labels();

  // AI 来源：写语句只给提议、不执行——L1（改一行）和 L2（删表）都要人在确认卡片上确认；只读查询直接给结果
  const aiUpdate = await ipc.safetyRunSql(
    id,
    "ai",
    "UPDATE tags SET label = 'x' WHERE rowid = 1",
    [],
  );
  const aiDrop = await ipc.safetyRunSql(id, "ai", "DROP TABLE tags", []);
  for (const outcome of [aiUpdate, aiDrop]) {
    if (outcome.kind === "proposal") await ipc.safetyDiscard(outcome.proposal.id);
  }
  const aiRead = await ipc.safetyRunSql(id, "ai", "SELECT count(*) AS n FROM tags", []);
  const aiCount = aiRead.kind === "results" ? aiRead.results[0]?.rows[0]?.[0]?.value : null;
  check(
    "AI 来源：L1、L2 的写语句都只给提议、不执行；只读查询直接给结果",
    aiUpdate.kind === "proposal" &&
      aiUpdate.proposal.source === "ai" &&
      aiUpdate.proposal.level === "l1" &&
      aiDrop.kind === "proposal" &&
      aiDrop.proposal.source === "ai" &&
      aiDrop.proposal.level === "l2" &&
      aiCount === String(seeded.length) &&
      (await labels()).join() === seeded.join(),
    `${aiUpdate.kind} ${aiDrop.kind}；读到 ${aiCount}`,
  );

  // 由 DBHarbor 管理的开关：语句里改它会被拦下
  const pragma = await expectError("blocked", () =>
    ipc.safetyRunSql(id, "editor", "PRAGMA foreign_keys = OFF", []),
  );
  check("外键开关不许在语句里改", pragma === "", pragma);

  // SQL 编辑器来源：带参数的单表 UPDATE 评估成 L1 提议；提议是一次性的
  const outcome = await ipc.safetyRunSql(
    id,
    "editor",
    "UPDATE tags SET label = ? WHERE rowid = ?",
    [text("来自 SQL"), int(1)],
  );
  const sqlProposal: Proposal | null = outcome.kind === "proposal" ? outcome.proposal : null;
  check(
    "SQL 写入先给出提议：低风险、可撤销、不用输入名字",
    sqlProposal !== null &&
      sqlProposal.level === "l1" &&
      sqlProposal.undoable &&
      sqlProposal.confirmation === "none" &&
      sqlProposal.statements[0] === `UPDATE tags SET label = '来自 SQL' WHERE rowid = 1`,
    JSON.stringify(sqlProposal),
  );
  if (!sqlProposal) return;
  const sqlReport = await ipc.safetyConfirm(sqlProposal.id, {});
  const twice = await expectError("proposal_expired", () => ipc.safetyConfirm(sqlProposal.id, {}));
  check(
    "确认执行；同一个提议不能确认第二次",
    twice === "" && (await labels())[0] === "来自 SQL",
    twice,
  );

  // 同一行连改两次，再撤销最早的那次：行已经不是留底时的样子，中止且数据不动
  const first = await ipc.safetyProposeGrid(
    id,
    updateOne("tags", [int(1)], "label", text("第一次")),
  );
  const firstReport = await ipc.safetyConfirm(first.id, {});
  const second = await ipc.safetyProposeGrid(
    id,
    updateOne("tags", [int(1)], "label", text("第二次")),
  );
  const secondReport = await ipc.safetyConfirm(second.id, {});
  const conflict = await expectError("conflict", () => ipc.safetyUndo(firstReport.changeId));
  check(
    "别处又改过这一行之后再撤销：冲突中止，什么都没动",
    conflict === "" && (await labels())[0] === "第二次",
    `${conflict}；现在是 ${(await labels())[0]}`,
  );
  // 按相反的次序撤销：第二次 → 第一次 → SQL 那次，数据回到造数据时的样子
  const lastBefore = await ipc.safetyLastUndoable(id);
  const undone: ExecutionReport[] = [];
  for (const report of [secondReport, firstReport, sqlReport]) {
    undone.push(await ipc.safetyUndo(report.changeId));
  }
  const restoredTags = await labels();
  check(
    "依次撤销之后，数据与开始时逐格一致",
    JSON.stringify(restoredTags) === JSON.stringify(seeded) &&
      undone.every((item) => item.undoable),
    JSON.stringify({ seeded, restoredTags }),
  );
  check(
    "⇧⌘Z 的入口：最近一次可撤销的写操作",
    lastBefore?.id === secondReport.changeId &&
      lastBefore.source === "grid_edit" &&
      lastBefore.undoable,
    lastBefore ? `${lastBefore.kind} / ${lastBefore.source}` : "没有",
  );
  const history = await ipc.safetyHistory(id, 200);
  const undoneRecord = history.find((record) => record.id === sqlReport.changeId);
  check(
    "变更历史：每次写入一条记录，被撤销的有标记",
    history.length >= 6 &&
      undoneRecord?.status === "undone" &&
      undoneRecord.undoneBy !== null &&
      history.some((record) => record.source === "editor") &&
      history.some((record) => record.source === "undo"),
    `${history.length} 条；SQL 那条 ${undoneRecord?.status}`,
  );
  const detail = await ipc.safetyChangeDetail(sqlReport.changeId);
  check(
    "历史的详情里有每一行的原值和新值",
    detail.images.length === 1 &&
      detail.images[0]?.kind === "update" &&
      detail.images[0]?.before[0]?.cells[0]?.value === seeded[0] &&
      detail.images[0]?.after[0]?.cells[0]?.value === "来自 SQL",
    JSON.stringify(detail.images.map((set) => [set.kind, set.before.length, set.after.length])),
  );

  // 反向脚本：一次还没撤销的修改能生成可以拿去别的工具执行的 SQL
  const fresh = await ipc.safetyProposeGrid(
    id,
    updateOne("tags", [int(1)], "label", text("待还原")),
  );
  const freshReport = await ipc.safetyConfirm(fresh.id, {});
  const script = await ipc.safetyReverseScript(freshReport.changeId);
  check(
    "反向脚本：把原值写回去的 UPDATE",
    script.includes('UPDATE "tags" SET "label" = ') && script.includes(seeded[0] ?? "?"),
    script,
  );
  await ipc.safetyUndo(freshReport.changeId);

  // 阈值：连接级把阈值调成 1 行，改两行就是高风险
  await ipc.saveConnectionSafetyThresholds(id, { affectedRowThreshold: 1 });
  const two = await ipc.safetyProposeGrid(id, {
    table: "tags",
    updates: [
      { key: [int(1)], set: [{ column: "label", value: text("甲") }] },
      { key: [int(2)], set: [{ column: "label", value: text("乙") }] },
    ],
    inserts: [],
    deletes: [],
  });
  await ipc.saveConnectionSafetyThresholds(id, null);
  const wrongPhrase = await expectError("confirmation", () =>
    ipc.safetyConfirm(two.id, { phrase: "customers" }),
  );
  check(
    "超过阈值的改动升到高风险：要输入表名，输错了不执行",
    two.level === "l2" &&
      two.confirmation === "table_name" &&
      !two.undoable &&
      two.reasons.some((reason) => reason.includes("阈值")) &&
      two.protections.some((line) => line.includes("快照")) &&
      wrongPhrase === "" &&
      JSON.stringify(await labels()) === JSON.stringify(seeded),
    `${wrongPhrase}；${JSON.stringify({
      level: two.level,
      confirmation: two.confirmation,
      reasons: two.reasons,
    })}`,
  );

  // 回收站：界面里删掉的那一行（id = 2）
  const recycle = await ipc.safetyRecycle(id);
  const gone = recycle.find(
    (entry) => entry.tableName === "customers" && entry.row.cells[0]?.value === "2",
  );
  const putBack = gone ? await ipc.safetyRecycleRestore(gone.id) : null;
  check(
    "被删除的行进了回收站，能放回原表",
    putBack !== null &&
      putBack.undoable &&
      gone?.columns.join() === "id,name,email,score" &&
      (await customerName(2)) === "客户 002",
    JSON.stringify(recycle.map((entry) => [entry.tableName, entry.row.cells[0]?.value])),
  );
  const afterRecycle = await ipc.safetyRecycle(id);
  check("放回去的行不再列在回收站里", !afterRecycle.some((entry) => entry.id === gone?.id), "");

  // 快照：高风险的那次（界面上改 customers）执行前留了整表快照
  const snapshots = await ipc.safetySnapshots(id);
  // 最早的那份是在界面上改 customers 之前留的（之后的提议还会再留几份同样 40 行的）
  const shot = snapshots
    .filter((meta) => meta.tableName === "customers" && meta.rows === ROWS)
    .sort((a, b) => a.createdAt - b.createdAt)[0];
  const header = shot ? await ipc.safetySnapshotHeader(shot.id) : null;
  check(
    "高风险操作前留下了整表快照，带着建表语句和触发器",
    shot !== undefined &&
      shot.fileExists &&
      shot.reason === "before_change" &&
      header?.kind === "table" &&
      header.columns.join() === "id,name,email,score" &&
      header.ddl.includes("CREATE TABLE customers") &&
      header.ddl.includes("TRIGGER"),
    JSON.stringify({ snapshots: snapshots.length, header }),
  );
  if (shot) {
    const restore = await ipc.safetyProposeRestore(shot.id);
    const restoreReport = await ipc.safetyConfirm(restore.id, { phrase: "customers" });
    const final = await ipc.queryRows(id, queryOf("customers", 0, 500));
    check(
      "从快照恢复：先评估（说明会清空多少行），执行后与快照时一致",
      restore.level === "l2" &&
        restore.reasons.some((reason) => reason.includes(`现在的 ${ROWS + 1} 行`)) &&
        restoreReport.snapshots.length === 1 &&
        final.total === ROWS &&
        final.rows[0]?.cells[1]?.value === "客户 001" &&
        final.rows[1]?.cells[1]?.value === "客户 002" &&
        final.rows.at(-1)?.cells[1]?.value === `客户 ${String(ROWS).padStart(3, "0")}`,
      JSON.stringify({
        reasons: restore.reasons,
        total: final.total,
        last: final.rows.at(-1)?.cells[1]?.value,
      }),
    );
  }

  // 本地存储：审计库和快照都有记录；清理按保留期来，不会删掉刚留的
  const usage = await ipc.safetyUsage();
  const pruned = await ipc.safetyPrune();
  const afterPrune = await ipc.safetyUsage();
  check(
    "本地存储：审计库与快照都有记录，清理不动保留期内的",
    usage.changes >= 10 &&
      usage.snapshots >= 3 &&
      usage.auditBytes > 0 &&
      usage.snapshotBytes > 0 &&
      pruned.removedChanges === 0 &&
      pruned.removedSnapshots === 0 &&
      !pruned.stillOverLimit &&
      afterPrune.changes === usage.changes,
    `${JSON.stringify(usage)} → ${JSON.stringify(afterPrune)}`,
  );
}

/** 一个服务型引擎的完整流程。`engine` 决定方言；表名带库或模式。 */
async function runServerScenarios(
  ask: <T>(payload: Record<string, unknown>) => Promise<T>,
  probe: (accounts: string[], secrets: string[], name: string) => Promise<Probe>,
  fixtures: Fixtures,
): Promise<void> {
  const accountsOf = (id: string, slots: readonly number[]): string[] =>
    slots.map((slot) => `connection:${id}${SECRET_SLOTS[slot]}`);
  /** 这张冒烟表在对象清单里的名字：MySQL 带库名，PostgreSQL 带模式名。 */
  const tableOf = (engine: ServerKind): string =>
    engine === "mysql" ? `${fixtures.database}.smoke_customers` : "public.smoke_customers";
  const defaultPort = (engine: ServerKind): number => (engine === "mysql" ? 3306 : 5432);

  for (const engine of ["mysql", "postgres"] as const) {
    const fixture = fixtures[engine];
    const label = engine === "mysql" ? "MySQL" : "PostgreSQL";
    const table = tableOf(engine);
    const target = (overrides: Partial<ServerTarget> = {}): ServerTarget => ({
      kind: engine,
      host: fixture.host,
      port: fixture.port,
      user: fixtures.user,
      database: fixtures.database,
      ssl: { mode: "disabled" },
      ...overrides,
    });
    const named = (name: string, overrides: Partial<ServerTarget> = {}): ConnectionInput => ({
      name,
      favorite: false,
      readOnly: false,
      ...target(overrides),
    });

    // 保存：密码只进钥匙串（项在不在由脚本代查；值对不对看下面能不能只用它连上）
    const main = await createConnection(
      await ipc.saveConnection(named(`冒烟 ${label}`), { password: fixtures.password }),
    );
    const stored = await probe(accountsOf(main.id, [0]), [fixtures.password], `冒烟 ${label}`);
    check(
      `${label}：保存连接，密码只进钥匙串`,
      stored.keychainPresent[0] === true && !stored.configHasSecret && stored.configHasConnection,
      JSON.stringify(stored),
    );

    // 不带任何凭据去连：后端只能用钥匙串里存的那一份，连得上就说明存进去的密码是对的
    const storedOnly = await ipc.connectDatabase(main.id);
    check(
      `${label}：只用钥匙串里存的密码就能连上`,
      storedOnly.engine.startsWith(label),
      JSON.stringify(storedOnly),
    );

    const report = await ipc.testConnection({ ...named(`冒烟 ${label}`), id: main.id });
    check(
      `${label}：测试连接`,
      report.engine.startsWith(label) && report.tables >= 1,
      JSON.stringify(report),
    );

    // 打开，浏览
    await useConnectionsStore.getState().load();
    await useWorkspaceStore.getState().openTab(main.id);
    const objects = await ipc.listObjects(main.id);
    check(
      `${label}：对象清单里的表带着库名 / 模式名，系统库不在其中`,
      objects.some((item) => item.kind === "table" && item.name === table) &&
        !objects.some((item) => /^(mysql|information_schema)\./.test(item.name)),
      JSON.stringify(objects.slice(0, 6)),
    );
    const structure = await ipc.tableStructure(main.id, table);
    check(
      `${label}：结构内省`,
      structure.columns.map((column) => column.name).join() === "id,name,email,score" &&
        structure.keyColumns?.join() === "id" &&
        structure.editable &&
        structure.autoincrement,
      JSON.stringify(structure),
    );

    // ER 图（只读）：范围是数据库自己报的默认库 / 模式；夹具的库是大家共用的，筛选只留冒烟表
    const er = await ipc.erDiagram(main.id, null, "smoke_");
    const erScope = engine === "mysql" ? fixtures.database : "public";
    const erTables = er.tables.map((table) => table.label);
    check(
      `${label}：ER 图——范围是默认的库 / 模式，筛选之后只剩冒烟表，盒子互不重叠`,
      er.scope === erScope &&
        er.scopes.includes(erScope) &&
        er.filter === "smoke_" &&
        erTables.length >= 1 &&
        erTables.every((name) => name.startsWith("smoke_")) &&
        er.tables.every((table) => table.name.startsWith(`${erScope}.`)) &&
        diagramIsSound(er),
      JSON.stringify({
        scope: er.scope,
        scopes: er.scopes.slice(0, 4),
        tables: erTables,
        notes: er.notes,
      }),
    );

    // 查询：与 SQLite 同一批数据、同样的期望
    const page = await ipc.queryRows(main.id, queryOf(table, 10, 5));
    check(
      `${label}：分页`,
      page.total === ROWS && columnOf(page, 0).join() === "11,12,13,14,15",
      `${page.total} 行，本页 ${columnOf(page, 0).join()}`,
    );
    const expectedTop = Array.from({ length: ROWS }, (_, index) => index + 1)
      .sort((a, b) => scoreOf(b) - scoreOf(a) || a - b)
      .slice(0, 3);
    const sorted = await ipc.queryRows(
      main.id,
      queryOf(table, 0, 3, [{ column: "score", desc: true }]),
    );
    check(
      `${label}：排序`,
      columnOf(sorted, 0).join() === expectedTop.join(),
      `前三是 ${columnOf(sorted, 0).join()}，期望 ${expectedTop.join()}`,
    );
    const filtered = await ipc.queryRows(
      main.id,
      queryOf(table, 0, 500, [], [{ column: "name", op: "contains", value: "客户 03" }]),
    );
    check(`${label}：按列筛选（包含）`, filtered.total === 10, `${filtered.total} 行`);
    const nulls = await ipc.queryRows(
      main.id,
      queryOf(table, 0, 500, [], [{ column: "email", op: "is_null", value: "" }]),
    );
    check(`${label}：按列筛选（为空）`, nulls.total === 8, `${nulls.total} 行`);
    check(
      `${label}：值的类型（精确小数保留两位）`,
      page.rows[0]?.cells.map((cell) => cell.kind).join() === "int,text,text,numeric" &&
        page.rows[0]?.cells[3]?.value === scoreOf(11).toFixed(2),
      JSON.stringify(page.rows[0]?.cells),
    );
    // 顺序翻页用游标：走完全部 40 行，不重复不漏
    let cursor: TableQuery["cursor"];
    const visited: (string | null)[] = [];
    do {
      const result = await ipc.queryRows(main.id, { ...queryOf(table, 0, 7), cursor });
      visited.push(...columnOf(result, 0));
      cursor = result.nextCursor;
    } while (cursor);
    check(
      `${label}：游标翻页走完全部行`,
      visited.join() === Array.from({ length: ROWS }, (_, index) => String(index + 1)).join(),
      visited.join(),
    );

    // 通过真实界面编辑：SQL 预览必须是这个方言的写法
    const sql = await editThroughUi(ask, main.id, table, label);
    // MySQL 用反引号和 `<=>`，PostgreSQL 用双引号和 `IS NOT DISTINCT FROM`
    const q = engine === "mysql" ? "`" : '"';
    const tableName =
      engine === "mysql" ? "`dbharbor`.`smoke_customers`" : '"public"."smoke_customers"';
    const idClause = engine === "mysql" ? "`id` <=> " : '"id" IS NOT DISTINCT FROM ';
    check(
      `${label}：SQL 预览是本方言的写法，与将要执行的一致`,
      sql.includes(`UPDATE ${tableName} SET ${q}name${q} = '冒烟改名' WHERE ${idClause}1`) &&
        sql.includes(`DELETE FROM ${tableName} WHERE ${idClause}2`) &&
        sql.includes(`INSERT INTO ${tableName} (${q}name${q}) VALUES ('冒烟新行')`),
      sql,
    );
    const after = await ipc.queryRows(main.id, queryOf(table, 0, 500));
    const afterIds = columnOf(after, 0);
    check(
      `${label}：执行后数据确实改变`,
      after.total === ROWS &&
        after.rows[0]?.cells[1]?.value === "冒烟改名" &&
        !afterIds.includes("2") &&
        after.rows.at(-1)?.cells[1]?.value === "冒烟新行",
      JSON.stringify(after.rows.map((row) => row.cells.map((cell) => cell.value ?? null))),
    );

    // SQL 编辑器：在真实的编辑器里输入、执行，写语句经过确认卡片
    await runEditorSafely(ask, main.id, label, engine, table, {
      large: engine === "postgres",
      storage: false,
    });

    // 只读：后端拒绝
    const readOnly = await createConnection(
      await ipc.saveConnection(
        { ...named(`冒烟 ${label} 只读`), readOnly: true },
        { password: fixtures.password },
      ),
    );
    await ipc.connectDatabase(readOnly.id);
    const readOnlyStructure = await ipc.tableStructure(readOnly.id, table);
    const readOnlyGrid = await expectError("blocked", () =>
      ipc.safetyProposeGrid(readOnly.id, {
        table,
        updates: [],
        inserts: [],
        deletes: [{ key: [int(3)] }],
      }),
    );
    const readOnlySql = await expectError("blocked", () =>
      ipc.safetyRunSql(
        readOnly.id,
        "editor",
        `UPDATE ${table} SET name = '改不动' WHERE id = 3`,
        [],
      ),
    );
    check(
      `${label}：只读连接前后端都拒绝写入`,
      !readOnlyStructure.editable && readOnlyGrid === "" && readOnlySql === "",
      JSON.stringify({ editable: readOnlyStructure.editable, readOnlyGrid, readOnlySql }),
    );
    const unchanged = await ipc.queryRows(main.id, queryOf(table, 0, 500));
    check(`${label}：只读连接没有改动数据`, unchanged.total === ROWS, `${unchanged.total} 行`);

    // 撤销：改一行、确认、撤销，数据回到原样；AI 来源只拿得到提议（不执行）
    const aiWrite = await ipc.safetyRunSql(
      main.id,
      "ai",
      `UPDATE ${table} SET name = 'x' WHERE id = 3`,
      [],
    );
    if (aiWrite.kind === "proposal") await ipc.safetyDiscard(aiWrite.proposal.id);
    const row = (await ipc.queryRows(main.id, queryOf(table, 0, 500))).rows.find(
      (candidate) => candidate.cells[0]?.value === "3",
    );
    const edit = await ipc.safetyProposeGrid(
      main.id,
      updateOne(table, row?.key ?? [int(3)], "name", text("撤销我")),
    );
    const editReport = await ipc.safetyConfirm(edit.id, {});
    const edited = (await ipc.queryRows(main.id, queryOf(table, 0, 500))).rows.find(
      (candidate) => candidate.cells[0]?.value === "3",
    );
    const undoReport = await ipc.safetyUndo(editReport.changeId);
    const undone = (await ipc.queryRows(main.id, queryOf(table, 0, 500))).rows.find(
      (candidate) => candidate.cells[0]?.value === "3",
    );
    check(
      `${label}：低风险的修改可以撤销，撤销后数据回到原样；AI 来源只拿到提议`,
      aiWrite.kind === "proposal" &&
        aiWrite.proposal.source === "ai" &&
        edit.level === "l1" &&
        editReport.undoable &&
        edited?.cells[1]?.value === "撤销我" &&
        undoReport.undoable &&
        undone?.cells[1]?.value === "客户 003",
      JSON.stringify({
        aiWrite: aiWrite.kind,
        level: edit.level,
        edited: edited?.cells[1]?.value,
        undone: undone?.cells[1]?.value,
      }),
    );
    const detail = await ipc.safetyChangeDetail(editReport.changeId);
    check(
      `${label}：历史里记着这次修改的原值和新值`,
      detail.status === "undone" &&
        detail.images.length === 1 &&
        detail.images[0]?.before[0]?.cells[1]?.value === "客户 003" &&
        detail.images[0]?.after[0]?.cells[1]?.value === "撤销我",
      JSON.stringify(detail.images.map((set) => [set.kind, set.before.length, set.after.length])),
    );

    // 数据生成器：服务型数据库按内省到的列类型先校验——对不上的值在碰数据库之前逐处报出来；
    // 对得上的评估、执行、撤销（这里的列有内省出来的类型，SQLite 的列没有，见 SQLite 那一段）。
    // 放在这一段的最后：追加的行虽然撤销了，自增的号已经被用掉，放在前面会让后面"冒烟新行"的号对不上
    const genRules: (ColumnRule | null)[] = [
      null,
      { kind: "name", nullPercent: 0 },
      { kind: "email", nullPercent: 0 },
      { kind: "float_range", min: "0", max: "100", digits: 2, nullPercent: 0 },
    ];
    const typed = await ipc
      .generatePropose(main.id, {
        table,
        rows: 2,
        mode: "append",
        columns: [
          null,
          genRules[1] ?? null,
          genRules[2] ?? null,
          { kind: "fixed", value: "不是数值", nullPercent: 0 },
        ],
        seed: "类型",
      })
      .then(
        () => null,
        (err: unknown) => toAppError(err),
      );
    const typedProblems = (typed?.details as { problems?: unknown } | undefined)?.problems;
    const beforeGenerate = (await ipc.queryRows(main.id, queryOf(table, 0, 500))).total;
    const genPreview = await ipc.generatePreview(main.id, {
      table,
      rows: 3,
      mode: "append",
      columns: genRules,
      seed: `${label}-1`,
    });
    const genProposal = await ipc.generatePropose(main.id, {
      table,
      rows: 3,
      mode: "append",
      columns: genRules,
      seed: `${label}-1`,
    });
    const genReport = await ipc.safetyConfirm(genProposal.id, { phrase: null });
    const afterGenerate = await ipc.queryRows(main.id, queryOf(table, 0, 500));
    const generatedRows = afterGenerate.rows
      .slice(-3)
      .map((row) => row.cells.map((cell) => cell.value ?? null));
    await ipc.safetyUndo(genReport.changeId);
    const afterUndo = await ipc.queryRows(main.id, queryOf(table, 0, 500));
    check(
      `${label}：数据生成器——对不上列类型的值在碰数据库之前逐处报出来；生成的三行（小数保留两位、与预览里的一样）写进去之后撤销，表回到原样`,
      typed?.code === "validation" &&
        typed.message.includes("没有执行任何操作") &&
        Array.isArray(typedProblems) &&
        typedProblems.length === 2 &&
        (typedProblems[0] as { column?: string; reason?: string }).column === "score" &&
        genPreview.columns.join() === "name,email,score" &&
        genProposal.source === "generate" &&
        genReport.rowsAffected === 3 &&
        afterGenerate.total === beforeGenerate + 3 &&
        generatedRows.every(
          (row, index) =>
            row[1] === genPreview.sample[index]?.[0] &&
            row[2] === genPreview.sample[index]?.[1] &&
            /^[0-9]+\.[0-9]{2}$/.test(row[3] ?? ""),
        ) &&
        afterUndo.total === beforeGenerate,
      JSON.stringify({
        typed: typed?.message,
        problems: typedProblems,
        report: genReport.rowsAffected,
        rows: generatedRows,
        preview: genPreview.sample,
        before: beforeGenerate,
        after: afterGenerate.total,
        undone: afterUndo.total,
      }),
    );

    // 可视化改表：按本方言的写法生成语句，经闸门执行；放在数据生成器之后，表的样子从这里开始才是改过的
    await runServerAlter(engine, main.id, fixtures.database);

    // 对象管理（视图 / 函数 / 存储过程 / 触发器）：新建、替换、重载、CASCADE 删除，结束后清干净
    await runServerObjects(engine, main.id, fixtures.database);

    // 外部备份环境探测与命令预览（不依赖宿主机安装 pg_dump / mysqldump，校验不泄漏密码）
    const backupEnv = await ipc.backupInspect(main.id);
    const backupPrev = await ipc.backupPreview({
      connectionId: main.id,
      engine: backupEnv.recommendedEngine,
      format: "sql",
      content: "both",
      database: fixtures.database,
      schemas: [],
      tables: [],
      noOwner: true,
      singleTransaction: true,
      includeRoutines: true,
      outputPath: `/tmp/smoke_${engine}.sql`,
      overwrite: false,
    });
    check(
      `${label}：外部备份探测与命令预览（参数正确且绝不含连接密码）`,
      backupEnv.dialect === engine &&
        backupPrev.commandPreview.includes(fixtures.database) &&
        !backupPrev.commandPreview.includes(fixtures.password) &&
        (engine === "postgres"
          ? backupEnv.availableSchemas.includes("public") &&
            backupPrev.commandPreview.includes("PGSSLMODE=disable")
          : backupEnv.availableDatabases.includes(fixtures.database) &&
            backupPrev.commandPreview.includes("--single-transaction")),
      JSON.stringify({
        engine: backupEnv.recommendedEngine,
        preview: backupPrev.commandPreview.slice(0, 200),
      }),
    );

    // SSL：自定义 CA 能连上（夹具的证书是私有 CA 签的）；公共根证书校验不过，错误指出下一步
    const customCa = await createConnection(
      await ipc.saveConnection(
        named(`冒烟 ${label} 自定义 CA`, { ssl: { mode: "custom_ca", caFile: fixtures.caFile } }),
        { password: fixtures.password },
      ),
    );
    const customCaStatus = await ipc.connectDatabase(customCa.id);
    check(
      `${label}：SSL 自定义 CA 能连上`,
      customCaStatus.engine.startsWith(label),
      JSON.stringify(customCaStatus),
    );
    const required = await createConnection(
      await ipc.saveConnection(named(`冒烟 ${label} 必填 SSL`, { ssl: { mode: "required" } }), {
        password: fixtures.password,
      }),
    );
    const requiredError = await expectError("tls", () => ipc.connectDatabase(required.id));
    check(`${label}：SSL 必填模式下私有 CA 的证书过不了`, requiredError === "", requiredError);
    const wrongCa = await createConnection(
      await ipc.saveConnection(
        named(`冒烟 ${label} 错误的 CA`, {
          ssl: { mode: "custom_ca", caFile: fixtures.wrongCaFile },
        }),
        { password: fixtures.password },
      ),
    );
    const wrongCaError = await expectError("tls", () => ipc.connectDatabase(wrongCa.id));
    check(`${label}：填错 CA 时连不上`, wrongCaError === "", wrongCaError);

    // SSH 隧道：数据库只以容器名对 SSH 服务器可见；跳板机用密码，最里层用带口令的私钥
    const tunnel: SshHop = {
      host: fixtures.ssh.innerHost,
      port: fixtures.ssh.innerPort,
      user: fixtures.ssh.user,
      auth: { private_key: { file: fixtures.ssh.key } },
      hostKey: fixtures.ssh.innerFingerprint,
      jump: {
        host: fixtures.ssh.jumpHost,
        port: fixtures.ssh.jumpPort,
        user: fixtures.ssh.user,
        auth: "password",
        hostKey: fixtures.ssh.jumpFingerprint,
      },
    };
    const tunneled = await createConnection(
      await ipc.saveConnection(
        named(`冒烟 ${label} 隧道`, {
          host: fixture.innerHost,
          port: defaultPort(engine),
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          ssh: tunnel,
        }),
        {
          password: fixtures.password,
          sshKeyPassphrase: fixtures.ssh.keyPassphrase,
          jumpPassword: fixtures.ssh.password,
        },
      ),
    );
    const tunnelAccounts = accountsOf(tunneled.id, [0, 2, 3]);
    const tunnelStored = await probe(
      tunnelAccounts,
      [fixtures.password, fixtures.ssh.keyPassphrase, fixtures.ssh.password],
      `冒烟 ${label} 隧道`,
    );
    // 三个项在不在由脚本代查；值对不对看下面不带凭据能不能经隧道连上（三项全用到了）
    check(
      `${label}：隧道用到的三项凭据都在钥匙串里`,
      tunnelStored.keychainPresent.length === 3 && tunnelStored.keychainPresent.every(Boolean),
      JSON.stringify(tunnelStored),
    );
    const tunneledStatus = await ipc.connectDatabase(tunneled.id);
    const tunneledRows = await ipc.queryRows(tunneled.id, queryOf(table, 0, 5));
    check(
      `${label}：经跳板机和 SSH 隧道连上并查到数据`,
      tunneledStatus.engine.startsWith(label) && tunneledRows.total === ROWS,
      `${tunneledStatus.engine}，${tunneledRows.total} 行`,
    );
    const badFingerprint = await createConnection(
      await ipc.saveConnection(
        named(`冒烟 ${label} 指纹不符`, {
          host: fixture.innerHost,
          port: defaultPort(engine),
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          ssh: { ...tunnel, hostKey: fixtures.ssh.jumpFingerprint },
        }),
        {
          password: fixtures.password,
          sshKeyPassphrase: fixtures.ssh.keyPassphrase,
          jumpPassword: fixtures.ssh.password,
        },
      ),
    );
    const fingerprintError = await expectError("ssh", () => ipc.connectDatabase(badFingerprint.id));
    check(`${label}：主机密钥指纹对不上就拒绝连接`, fingerprintError === "", fingerprintError);

    // 复制连接：用到的凭据跟着副本走（副本自己的那三项在钥匙串里，而且只靠它们就能连上）
    const copy = await createConnection(await ipc.duplicateConnection(tunneled.id));
    const copyStored = await probe(accountsOf(copy.id, [0, 2, 3]), [], `冒烟 ${label} 隧道 副本`);
    const copyStatus = await ipc.connectDatabase(copy.id);
    check(
      `${label}：复制连接时隧道凭据一并复制`,
      copyStored.keychainPresent.length === 3 &&
        copyStored.keychainPresent.every(Boolean) &&
        copyStatus.engine.startsWith(label),
      JSON.stringify({ ...copyStored, engine: copyStatus.engine }),
    );

    // 删除连接：五个槽位全部清掉
    for (const id of [
      main,
      readOnly,
      customCa,
      required,
      wrongCa,
      tunneled,
      badFingerprint,
      copy,
    ]) {
      await ipc.deleteConnection(id.id);
      pendingCleanup.splice(pendingCleanup.indexOf(id.id), 1);
    }
    const everySlot = SECRET_SLOTS.map((suffix) => `connection:${tunneled.id}${suffix}`);
    const gone = await probe(everySlot, [], `冒烟 ${label}`);
    check(
      `${label}：删除连接后钥匙串里五个槽位都没有残留`,
      gone.keychainPresent.every((value) => value === false) && !gone.configHasConnection,
      JSON.stringify(gone),
    );
  }

  // 跨引擎真实复制：MySQL → PostgreSQL（类型映射建表 + 经 propose_load 复制数据 + 清理）
  if (fixtures.mysql && fixtures.postgres) {
    const myConn = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 跨库源 MySQL",
          kind: "mysql",
          host: fixtures.mysql.host,
          port: fixtures.mysql.port,
          user: fixtures.user,
          database: fixtures.database,
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          favorite: false,
          readOnly: false,
        },
        { password: fixtures.password },
      ),
    );
    const pgConn = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 跨库目标 PostgreSQL",
          kind: "postgres",
          host: fixtures.postgres.host,
          port: fixtures.postgres.port,
          user: fixtures.user,
          database: fixtures.database,
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          favorite: false,
          readOnly: false,
        },
        { password: fixtures.password },
      ),
    );
    await ipc.connectDatabase(myConn.id);
    await ipc.connectDatabase(pgConn.id);

    const srcTable = `${fixtures.database}.smoke_customers`;
    const dstShort = "smoke_copy_from_mysql";
    const dstQual = `public.${dstShort}`;
    const preview = await ipc.copyPreviewCreate({
      sourceConnectionId: myConn.id,
      sourceTable: srcTable,
      targetConnectionId: pgConn.id,
      targetSchema: "public",
      targetTable: dstShort,
      columns: null,
    });
    const createProp = await ipc.copyProposeCreate({
      sourceConnectionId: myConn.id,
      sourceTable: srcTable,
      targetConnectionId: pgConn.id,
      targetSchema: "public",
      targetTable: dstShort,
      columns: null,
    });
    await ipc.safetyConfirm(createProp.id, { phrase: dstShort });

    const mapping = preview.columns
      .filter((c) => c.include)
      .map((c) => ({ sourceName: c.sourceName, targetName: c.targetName }));
    const dataProp = await ipc.copyProposeData({
      sourceConnectionId: myConn.id,
      sourceTable: srcTable,
      targetConnectionId: pgConn.id,
      targetTable: dstQual,
      mapping,
      mode: "append",
    });
    const dataRep = await ipc.safetyConfirm(dataProp.id, {
      phrase: dataProp.confirmation === "table_name" ? dstShort : null,
    });
    const copiedRows = await ipc.queryRows(pgConn.id, queryOf(dstQual, 0, 50));
    const pgCopyChanges = (await ipc.safetyHistory(pgConn.id, 10)).filter(
      (r) => r.source === "copy",
    );
    check(
      "MySQL → PostgreSQL 跨库复制：类型映射建表并经闸门写入全部行，审计记为跨库复制",
      Boolean(preview.createSql?.includes('"public"."smoke_copy_from_mysql"')) &&
        dataRep.rowsAffected === preview.sourceRows &&
        copiedRows.total === preview.sourceRows &&
        pgCopyChanges.length >= 2,
      JSON.stringify({
        sourceRows: preview.sourceRows,
        affected: dataRep.rowsAffected,
        copied: copiedRows.total,
        changes: pgCopyChanges.length,
      }),
    );

    const dropPg = await ipc.safetyRunSql(pgConn.id, "editor", `DROP TABLE ${dstQual}`, []);
    if (dropPg.kind === "proposal") {
      await ipc.safetyConfirm(dropPg.proposal.id, {
        phrase:
          dropPg.proposal.confirmation === "database_name"
            ? dropPg.proposal.databaseName
            : dstShort,
      });
    }
    for (const c of [myConn, pgConn]) {
      await ipc.deleteConnection(c.id);
      pendingCleanup.splice(pendingCleanup.indexOf(c.id), 1);
    }
  }

  // MariaDB 走的是 MySQL 协议：确认连得上，状态栏显示的是 MariaDB
  if (fixtures.mariadb) {
    const saved = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 MariaDB",
          kind: "mysql",
          host: fixtures.mariadb.host,
          port: fixtures.mariadb.port,
          user: fixtures.user,
          database: fixtures.database,
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          favorite: false,
          readOnly: false,
        },
        { password: fixtures.password },
      ),
    );
    const status = await ipc.connectDatabase(saved.id);
    check(
      "MariaDB：经 MySQL 协议连上，引擎标成 MariaDB",
      status.engine.startsWith("MariaDB"),
      JSON.stringify(status),
    );
    await ipc.deleteConnection(saved.id);
    pendingCleanup.splice(pendingCleanup.indexOf(saved.id), 1);
  }

  // Redis 数据源：TLS CustomCa + 真实界面（SCAN/键值详情/安全控制台/ConfirmCard）+ 只读硬拦截 + 清理
  if (fixtures.redis) {
    const r = fixtures.redis;
    const rw = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 Redis TLS",
          kind: "redis",
          host: r.host,
          port: r.tlsPort,
          user: "",
          database: "6",
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          favorite: false,
          readOnly: false,
        },
        { password: fixtures.password },
      ),
    );
    const ro = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 Redis 只读",
          kind: "redis",
          host: r.host,
          port: r.port,
          user: "",
          database: "6",
          ssl: { mode: "disabled" },
          favorite: false,
          readOnly: true,
        },
        { password: fixtures.password },
      ),
    );

    const tested = await ipc.testConnection(
      {
        id: rw.id,
        name: rw.name,
        kind: "redis",
        host: r.host,
        port: r.tlsPort,
        user: "",
        database: "6",
        ssl: { mode: "custom_ca", caFile: fixtures.caFile },
        favorite: false,
        readOnly: false,
      },
      null,
    );
    check(
      "Redis：测试连接通过自定义 CA TLS 握手并返回键数",
      tested.engine.startsWith("Redis 7") && typeof tested.keys === "number",
      JSON.stringify(tested),
    );

    // 经真实界面打开 Redis 工作区标签
    const prevTabId = useWorkspaceStore.getState().activeId;
    useUiStore.getState().navigate("connections");
    await useConnectionsStore.getState().load();
    await useWorkspaceStore.getState().openTab(rw.id);
    await waitFor(
      "Redis 工作区界面加载",
      () =>
        document.querySelector("[data-redis-db-select]") !== null &&
        document.querySelector("[data-redis-new-open]") !== null,
    );

    // 通过安全闸门写入 5 种类型键 + 供 Python 独立核对的持久键
    const writeMut = async (
      mutation: Parameters<typeof ipc.redisProposeMutation>[1],
      phrase: string | null = null,
    ) => {
      const prop = await ipc.redisProposeMutation(rw.id, mutation);
      return ipc.safetyConfirm(prop.id, { phrase });
    };
    await writeMut({
      op: "set_string",
      key: "smoke:persisted",
      value: '{"from":"dbharbor-smoke","ok":true}',
      ttlSecs: 300,
    });
    await writeMut({ op: "hash_set", key: "smoke:hash", field: "role", value: "admin" });
    await writeMut({ op: "list_push", key: "smoke:list", value: "job-1", head: false });
    await writeMut({ op: "set_add", key: "smoke:set", member: "tag-a" });
    await writeMut({ op: "zset_add", key: "smoke:zset", member: "alice", score: 88.5 });

    // 界面刷新 SCAN 列表并点开 smoke:persisted 查看详情
    (document.querySelector("[data-redis-refresh]") as HTMLButtonElement | null)?.click();
    const keyBtn = await waitFor("Redis SCAN 列出 smoke:persisted", () =>
      document.querySelector<HTMLButtonElement>('[data-redis-key-item="smoke:persisted"]'),
    );
    keyBtn.click();
    const detailKeyEl = await waitFor("Redis 键值详情显示 smoke:persisted", () => {
      const el = document.querySelector("[data-redis-detail-key]");
      return el?.textContent?.trim() === "smoke:persisted" ? el : null;
    });
    check(
      "Redis 界面：自定义 CA 打开工作区、SCAN 列出键并展示键值详情",
      detailKeyEl.textContent?.trim() === "smoke:persisted",
      detailKeyEl.textContent ?? "",
    );

    // 切到安全控制台：L0 只读即时返回、KEYS * 拦截、写命令走确认卡片
    (document.querySelector("[data-redis-tab-console]") as HTMLButtonElement | null)?.click();
    await waitFor(
      "Redis 安全控制台就绪",
      () => document.querySelector("[data-redis-console-input]") !== null,
    );
    const pingRes = await ipc.redisConsoleRun(rw.id, "PING");
    const keysErr = await expectError("blocked", () => ipc.redisConsoleRun(rw.id, "KEYS *"));
    const cfgErr = await expectError("blocked", () =>
      ipc.redisConsoleRun(rw.id, "CONFIG GET requirepass"),
    );
    const setConsole = await ipc.redisConsoleRun(rw.id, 'SET smoke:console "hello redis" EX 120');
    let consoleWritten = false;
    if (setConsole.kind === "proposed") {
      const rep = await ipc.safetyConfirm(setConsole.proposal.id, { phrase: null });
      consoleWritten = rep.output === "OK";
    }
    // L2 删键：输错键名被拒，输对键名删除
    const delWrongProp = await ipc.redisProposeMutation(rw.id, {
      op: "delete_key",
      key: "smoke:console",
    });
    const delWrongErr = await expectError("confirmation", () =>
      ipc.safetyConfirm(delWrongProp.id, { phrase: "wrong-name" }),
    );
    const delOkProp = await ipc.redisProposeMutation(rw.id, {
      op: "delete_key",
      key: "smoke:console",
    });
    await ipc.safetyConfirm(delOkProp.id, { phrase: "smoke:console" });
    const afterDelErr = await expectError("not_found", () =>
      ipc.redisGetKey(rw.id, "smoke:console"),
    );
    check(
      "Redis 安全控制台与闸门：L0 即时执行、KEYS/CONFIG 拦截、写命令经确认卡片、L2 输错键名拒删输对删除",
      pingRes.kind === "read" &&
        pingRes.result.output === "PONG" &&
        keysErr === "" &&
        cfgErr === "" &&
        consoleWritten &&
        delWrongErr === "" &&
        afterDelErr === "",
      JSON.stringify({ pingRes, keysErr, cfgErr, consoleWritten, delWrongErr, afterDelErr }),
    );

    // 只读 Redis 连接：GET 可用，写操作与控制台写命令一律 blocked；SQL/备份入口明确拒绝 Redis
    await ipc.connectDatabase(ro.id);
    const roGet = await ipc.redisConsoleRun(ro.id, "GET smoke:persisted");
    const roMutErr = await expectError("blocked", () =>
      ipc.redisProposeMutation(ro.id, { op: "delete_key", key: "smoke:persisted" }),
    );
    const roCmdErr = await expectError("blocked", () =>
      ipc.redisConsoleRun(ro.id, "SET smoke:persisted hacked"),
    );
    const sqlOnRedisErr = await expectError("validation", () => ipc.listObjects(rw.id));
    const backupOnRedisErr = await expectError("validation", () => ipc.backupInspect(rw.id));
    check(
      "Redis 只读连接与 SQL 隔离：只读放行 GET 并拦截写入，SQL 与备份接口明确拒绝 Redis 连接",
      roGet.kind === "read" &&
        roGet.result.output.includes("dbharbor-smoke") &&
        roMutErr === "" &&
        roCmdErr === "" &&
        sqlOnRedisErr === "" &&
        backupOnRedisErr === "",
      JSON.stringify({ roMutErr, roCmdErr, sqlOnRedisErr, backupOnRedisErr }),
    );

    // 清理：关闭 Redis 标签、恢复先前活动标签、删除两条冒烟 Redis 连接
    await useWorkspaceStore.getState().closeTab(rw.id);
    await ipc.disconnectDatabase(ro.id);
    if (prevTabId) useWorkspaceStore.getState().setActive(prevTabId);
    for (const c of [rw, ro]) {
      await ipc.deleteConnection(c.id);
      pendingCleanup.splice(pendingCleanup.indexOf(c.id), 1);
    }
  }

  // MongoDB 数据源：TLS CustomCa + 真实界面（集合树/文档 CRUD/聚合管道/$out/ConfirmCard）+ 只读硬拦截 + 清理
  if (fixtures.mongo) {
    const m = fixtures.mongo;
    const smokeDb = "smoke_mongo";
    const rw = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 MongoDB TLS",
          kind: "mongo",
          host: m.host,
          port: m.port,
          user: fixtures.user,
          database: smokeDb,
          authSource: "admin",
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          favorite: false,
          readOnly: false,
        },
        { password: fixtures.password },
      ),
    );
    const ro = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 MongoDB 只读",
          kind: "mongo",
          host: m.host,
          port: m.port,
          user: fixtures.user,
          database: smokeDb,
          authSource: "admin",
          ssl: { mode: "disabled" },
          favorite: false,
          readOnly: true,
        },
        { password: fixtures.password },
      ),
    );

    const tested = await ipc.testConnection(
      {
        id: rw.id,
        name: rw.name,
        kind: "mongo",
        host: m.host,
        port: m.port,
        user: fixtures.user,
        database: smokeDb,
        authSource: "admin",
        ssl: { mode: "custom_ca", caFile: fixtures.caFile },
        favorite: false,
        readOnly: false,
      },
      null,
    );
    check(
      "MongoDB：测试连接通过自定义 CA TLS 握手并返回集合数",
      tested.engine.startsWith("MongoDB 7") && typeof tested.collections === "number",
      JSON.stringify(tested),
    );

    // 经真实界面打开 MongoDB 工作区标签
    const prevTabId = useWorkspaceStore.getState().activeId;
    useUiStore.getState().navigate("connections");
    await useConnectionsStore.getState().load();
    await useWorkspaceStore.getState().openTab(rw.id);
    await waitFor(
      "MongoDB 工作区界面加载",
      () =>
        document.querySelector("[data-mongo-db-select]") !== null &&
        document.querySelector("[data-mongo-new-coll-open]") !== null,
    );

    const writeMut = async (
      mutation: Parameters<typeof ipc.mongoProposeMutation>[1],
      phrase: string | null = null,
    ) => {
      const prop = await ipc.mongoProposeMutation(rw.id, mutation);
      return ipc.safetyConfirm(prop.id, { phrase });
    };
    await writeMut({ op: "create_collection", database: smokeDb, collection: "orders" });
    await writeMut({ op: "create_collection", database: smokeDb, collection: "to_drop" });
    await writeMut({
      op: "insert_document",
      database: smokeDb,
      collection: "orders",
      document: '{"_id":{"$numberInt":"101"},"city":"上海","amount":199.5,"status":"paid"}',
    });
    await writeMut({
      op: "insert_document",
      database: smokeDb,
      collection: "orders",
      document: '{"_id":{"$numberInt":"102"},"city":"北京","amount":320,"status":"paid"}',
    });
    await writeMut({
      op: "insert_document",
      database: smokeDb,
      collection: "orders",
      document: '{"_id":{"$numberInt":"999"},"city":"临时","amount":1,"status":"draft"}',
    });

    // ReplaceDocument 禁止篡改 _id，合法替换生效
    const badIdErr = await expectError("validation", () =>
      ipc.mongoProposeMutation(rw.id, {
        op: "replace_document",
        database: smokeDb,
        collection: "orders",
        idJson: '{"$numberInt":"101"}',
        document: '{"_id":{"$numberInt":"102"},"city":"上海","amount":250,"status":"paid"}',
      }),
    );
    await writeMut({
      op: "replace_document",
      database: smokeDb,
      collection: "orders",
      idJson: '{"$numberInt":"101"}',
      document: '{"_id":{"$numberInt":"101"},"city":"上海","amount":250,"status":"paid"}',
    });

    // DeleteDocument L2 确认：输错集合名被拒，输对删除临时文档 999
    const delWrongProp = await ipc.mongoProposeMutation(rw.id, {
      op: "delete_document",
      database: smokeDb,
      collection: "orders",
      idJson: '{"$numberInt":"999"}',
    });
    const delWrongErr = await expectError("confirmation", () =>
      ipc.safetyConfirm(delWrongProp.id, { phrase: "wrong_coll" }),
    );
    await writeMut(
      {
        op: "delete_document",
        database: smokeDb,
        collection: "orders",
        idJson: '{"$numberInt":"999"}',
      },
      "orders",
    );

    // 刷新真实界面集合树并点选 orders 集合，确认文档卡片渲染
    (document.querySelector("[data-mongo-refresh]") as HTMLButtonElement | null)?.click();
    const collBtn = await waitFor("MongoDB 集合树列出 orders", () =>
      document.querySelector<HTMLButtonElement>('[data-mongo-coll-item="orders"]'),
    );
    collBtn.click();
    const cardsCount = await waitFor("MongoDB 文档列表渲染 2 张卡片", () => {
      const n = document.querySelectorAll("[data-mongo-doc-card]").length;
      return n === 2 ? n : null;
    });
    check(
      "MongoDB 界面与文档 CRUD：自定义 CA 打开工作区、建集合、插改删文档并拦截修改 _id",
      badIdErr === "" && delWrongErr === "" && cardsCount === 2,
      JSON.stringify({ badIdErr, delWrongErr, cardsCount }),
    );

    // 切到聚合管道标签：L0 只读分组统计、拦截 $where / $currentOp、$out L2 写入
    (document.querySelector("[data-mongo-tab-aggregate]") as HTMLButtonElement | null)?.click();
    await waitFor(
      "MongoDB 聚合管道输入框就绪",
      () => document.querySelector("[data-mongo-agg-input]") !== null,
    );
    const aggRo = await ipc.mongoRunAggregate(rw.id, {
      database: smokeDb,
      collection: "orders",
      pipelineJson:
        '[{"$match":{"status":"paid"}},{"$group":{"_id":"$city","total":{"$sum":"$amount"}}},{"$sort":{"total":-1}}]',
      limit: 20,
    });
    const whereErr = await expectError("blocked", () =>
      ipc.mongoRunAggregate(rw.id, {
        database: smokeDb,
        collection: "orders",
        pipelineJson: '[{"$match":{"$where":"sleep(1000) || true"}}]',
      }),
    );
    const curOpErr = await expectError("blocked", () =>
      ipc.mongoRunAggregate(rw.id, {
        database: smokeDb,
        collection: "orders",
        pipelineJson: '[{"$currentOp":{}}]',
      }),
    );
    const outRes = await ipc.mongoRunAggregate(rw.id, {
      database: smokeDb,
      collection: "orders",
      pipelineJson: '[{"$match":{"status":"paid"}},{"$out":"paid_summary"}]',
    });
    let outConfirmed = false;
    let outWrongPhraseErr = "";
    if (outRes.kind === "proposed" && outRes.proposal.level === "l2") {
      outWrongPhraseErr = await expectError("confirmation", () =>
        ipc.safetyConfirm(outRes.proposal.id, { phrase: "wrong_target" }),
      );
      const outRes2 = await ipc.mongoRunAggregate(rw.id, {
        database: smokeDb,
        collection: "orders",
        pipelineJson: '[{"$match":{"status":"paid"}},{"$out":"paid_summary"}]',
      });
      if (outRes2.kind === "proposed") {
        await ipc.safetyConfirm(outRes2.proposal.id, { phrase: "paid_summary" });
        outConfirmed = true;
      }
    }
    // L2 删除多余集合 to_drop
    await writeMut({ op: "drop_collection", database: smokeDb, collection: "to_drop" }, "to_drop");
    check(
      "MongoDB 聚合管道与闸门：L0 统计直出、$where/$currentOp 拦截、$out L2 确认后生成目标集合并删集合",
      aggRo.kind === "read" &&
        aggRo.result.documents.length === 2 &&
        whereErr === "" &&
        curOpErr === "" &&
        outWrongPhraseErr === "" &&
        outConfirmed,
      JSON.stringify({
        aggKind: aggRo.kind,
        whereErr,
        curOpErr,
        outWrongPhraseErr,
        outConfirmed,
      }),
    );

    // 只读 MongoDB 连接：find 可用，写操作与 $out 全部 blocked；SQL 与备份接口明确拒绝 MongoDB
    await ipc.connectDatabase(ro.id);
    const roFind = await ipc.mongoFind(ro.id, {
      database: smokeDb,
      collection: "orders",
      filterJson: '{"status":"paid"}',
      sortJson: '{"_id":1}',
      page: 0,
      pageSize: 10,
    });
    const roMutErr = await expectError("blocked", () =>
      ipc.mongoProposeMutation(ro.id, {
        op: "insert_document",
        database: smokeDb,
        collection: "orders",
        document: '{"x":1}',
      }),
    );
    const roOutErr = await expectError("blocked", () =>
      ipc.mongoRunAggregate(ro.id, {
        database: smokeDb,
        collection: "orders",
        pipelineJson: '[{"$out":"evil_out"}]',
      }),
    );
    const sqlOnMongoErr = await expectError("validation", () => ipc.listObjects(rw.id));
    const backupOnMongoErr = await expectError("validation", () => ipc.backupInspect(rw.id));
    check(
      "MongoDB 只读连接与 SQL 隔离：只读放行 find 并拦截写入与 $out，SQL 与备份接口明确拒绝 MongoDB",
      roFind.total === 2 &&
        roMutErr === "" &&
        roOutErr === "" &&
        sqlOnMongoErr === "" &&
        backupOnMongoErr === "",
      JSON.stringify({ total: roFind.total, roMutErr, roOutErr, sqlOnMongoErr, backupOnMongoErr }),
    );

    // 清理：关闭 MongoDB 标签、恢复先前活动标签、删除两条冒烟 MongoDB 连接
    await useWorkspaceStore.getState().closeTab(rw.id);
    await ipc.disconnectDatabase(ro.id);
    if (prevTabId) useWorkspaceStore.getState().setActive(prevTabId);
    for (const c of [rw, ro]) {
      await ipc.deleteConnection(c.id);
      pendingCleanup.splice(pendingCleanup.indexOf(c.id), 1);
    }
  }

  // SQL Server 数据源：CustomCa TLS + 真实界面工作区 + 安全闸门建表/插改删/撤销/IDENTITY_INSERT 回收站恢复/改表 + 只读与备份隔离
  if (fixtures.mssql) {
    const ms = fixtures.mssql;
    const rw = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 SQL Server TLS",
          kind: "mssql",
          host: ms.host,
          port: ms.port,
          user: fixtures.user,
          database: fixtures.database,
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          favorite: false,
          readOnly: false,
        },
        { password: fixtures.password },
      ),
    );

    const ro = await createConnection(
      await ipc.saveConnection(
        {
          name: "冒烟 SQL Server 只读",
          kind: "mssql",
          host: ms.host,
          port: ms.port,
          user: fixtures.user,
          database: fixtures.database,
          ssl: { mode: "custom_ca", caFile: fixtures.caFile },
          favorite: false,
          readOnly: true,
        },
        { password: fixtures.password },
      ),
    );

    const tested = await ipc.testConnection(
      {
        name: "冒烟 SQL Server 测试",
        kind: "mssql",
        host: ms.host,
        port: ms.port,
        user: fixtures.user,
        database: fixtures.database,
        ssl: { mode: "custom_ca", caFile: fixtures.caFile },
        favorite: false,
        readOnly: false,
      },
      { password: fixtures.password },
    );
    check(
      "SQL Server：测试连接通过自定义 CA TLS 握手并返回引擎版本",
      tested.engine.includes("SQL"),
      JSON.stringify(tested),
    );

    // 打开真实工作区标签，确认对象树渲染且隐藏外部备份按钮
    const prevTabId = useWorkspaceStore.getState().activeId;
    useUiStore.getState().navigate("connections");
    await useConnectionsStore.getState().load();
    await useWorkspaceStore.getState().openTab(rw.id);
    await waitFor("SQL Server 工作区对象树就绪", () =>
      document.body.innerText.includes("冒烟 SQL Server TLS"),
    );
    const backupHidden = document.querySelector("[data-backup-open]") === null;

    const confirmProp = async (proposal: Proposal) =>
      ipc.safetyConfirm(proposal.id, {
        phrase: proposal.confirmationPhrase,
      });

    const runSqlWrite = async (sql: string) => {
      const out = await ipc.safetyRunSql(rw.id, "editor", sql, []);
      if (out.kind !== "proposal") throw new Error(`预期提议却直接返回结果：${sql}`);
      return confirmProp(out.proposal);
    };

    // 建 smoke_mssql 模式与 orders 表
    await runSqlWrite("CREATE SCHEMA [smoke_mssql]");
    await runSqlWrite(
      "CREATE TABLE [smoke_mssql].[orders] ([id] INT IDENTITY(1,1) NOT NULL PRIMARY KEY, [title] NVARCHAR(80) NOT NULL, [amount] MONEY NOT NULL, [raw] VARBINARY(16) NULL)",
    );

    // 网格 L1 插入 2 行（含 VARBINARY NULL 与 4 位小数 MONEY）
    const ins1 = await ipc.safetyProposeGrid(rw.id, {
      table: "smoke_mssql.orders",
      updates: [],
      inserts: [
        {
          values: [
            { column: "title", value: { kind: "text", value: "订单A" } },
            { column: "amount", value: { kind: "numeric", value: "12.3456" } },
            { column: "raw", value: { kind: "null" } },
          ],
        },
        {
          values: [
            { column: "title", value: { kind: "text", value: "订单B" } },
            { column: "amount", value: { kind: "numeric", value: "99.5000" } },
            { column: "raw", value: { kind: "bytes", value: "deadbeef" } },
          ],
        },
      ],
      deletes: [],
    });
    await confirmProp(ins1);

    // 网格 L1 更新 -> 撤销 -> 再次更新，核对冲突检测与撤销链路
    const upd1 = await ipc.safetyProposeGrid(rw.id, {
      table: "smoke_mssql.orders",
      updates: [
        {
          key: [{ kind: "int", value: "1" }],
          set: [{ column: "title", value: { kind: "text", value: "订单A-已改" } }],
        },
      ],
      inserts: [],
      deletes: [],
    });
    const updRep = await confirmProp(upd1);
    await ipc.safetyUndo(updRep.changeId);
    const upd2 = await ipc.safetyProposeGrid(rw.id, {
      table: "smoke_mssql.orders",
      updates: [
        {
          key: [{ kind: "int", value: "1" }],
          set: [{ column: "title", value: { kind: "text", value: "订单A-已改" } }],
        },
      ],
      inserts: [],
      deletes: [],
    });
    await confirmProp(upd2);

    // 网格 L1 删除 id=2 -> 回收站放回（自动 SET IDENTITY_INSERT ON/OFF 保持原 ID=2）
    const del1 = await ipc.safetyProposeGrid(rw.id, {
      table: "smoke_mssql.orders",
      updates: [],
      inserts: [],
      deletes: [{ key: [{ kind: "int", value: "2" }] }],
    });
    await confirmProp(del1);
    const bin = await ipc.safetyRecycle(rw.id);
    const entry = bin.find((e) => e.tableName === "smoke_mssql.orders" && !e.restoredAt);
    if (!entry) throw new Error("SQL Server 回收站缺少被删行");
    await ipc.safetyRecycleRestore(entry.id);

    // 可视化改表：加一列 note
    const altProp = await ipc.alterPropose(rw.id, "smoke_mssql.orders", [
      {
        op: "add_column",
        column: {
          name: "note",
          declaredType: "NVARCHAR(100)",
          nullable: true,
        },
      },
    ]);
    await confirmProp(altProp);

    // 网格按主键列 DESC 排序（验证不会触发 SQL Server Error 169）
    const sorted = await ipc.queryRows(rw.id, {
      table: "smoke_mssql.orders",
      offset: 0,
      limit: 10,
      sort: [{ column: "id", desc: true }],
      filters: [],
    });

    check(
      "SQL Server 全流程：CustomCa 打开工作区（隐藏备份按钮）、插改删/撤销/IDENTITY_INSERT 回收站恢复、改表与主键排序",
      backupHidden &&
        sorted.rows.length === 2 &&
        sorted.rows[0]?.cells[0]?.value === "2" &&
        sorted.rows[1]?.cells[1]?.value === "订单A-已改",
      JSON.stringify({
        backupHidden,
        rows: sorted.rows.map((r) => r.cells.map((c) => c.value)),
      }),
    );

    // 只读 SQL Server 连接与外部备份隔离
    await ipc.connectDatabase(ro.id);
    const roObjs = await ipc.listObjects(ro.id);
    const roWriteErr = await expectError("blocked", () =>
      ipc.safetyRunSql(
        ro.id,
        "editor",
        "UPDATE [smoke_mssql].[orders] SET [title] = N'nope' WHERE [id] = 1",
        [],
      ),
    );
    const backupOnMssqlErr = await expectError("validation", () => ipc.backupInspect(rw.id));
    check(
      "SQL Server 只读连接与外部备份隔离：只读放行对象浏览并拦截写入，外部备份接口明确拒绝 SQL Server",
      roObjs.some((o) => o.name === "smoke_mssql.orders") &&
        roWriteErr === "" &&
        backupOnMssqlErr === "",
      JSON.stringify({ roCount: roObjs.length, roWriteErr, backupOnMssqlErr }),
    );

    // 清理标签与冒烟连接
    await useWorkspaceStore.getState().closeTab(rw.id);
    await ipc.disconnectDatabase(ro.id);
    if (prevTabId) useWorkspaceStore.getState().setActive(prevTabId);
    for (const c of [rw, ro]) {
      await ipc.deleteConnection(c.id);
      pendingCleanup.splice(pendingCleanup.indexOf(c.id), 1);
    }
  }
}

// ---------------------------------------------------------------------------
// SQL 编辑器：在真实的编辑器里输入、执行，写语句经过确认卡片
// ---------------------------------------------------------------------------

interface ExportRecord {
  path: string;
  format: "csv" | "json" | "ndjson" | "sql" | "xlsx";
  engine: "sqlite" | "mysql" | "postgres";
}

/** 这次冒烟导出的文件，写进报告，由脚本用另一套实现逐个核对内容。 */
const exportsMade: ExportRecord[] = [];
/** 带口令的语句：进编辑器的本地存储前应当被脱敏。脚本事后在 editor.db 的字节里找它。 */
const EDITOR_SECRET = "Smoke#Editor-Secret-9137";

/**
 * 当前显示着的那个编辑器标签。切换标签时其它标签保持挂载（撤销记录和滚动位置留着），只是不显示，
 * 所以按"量得到尺寸"来找：按文档顺序取第一个会取到隐藏的标签。
 */
function activePane(): HTMLElement | null {
  return (
    Array.from(
      document.querySelectorAll<HTMLElement>('[data-editor-panes] [role="tabpanel"]'),
    ).find((pane) => pane.getClientRects().length > 0) ?? null
  );
}
function activeEditor(): EditorView | null {
  const content = activePane()?.querySelector<HTMLElement>(".cm-content");
  return content ? EditorView.findFromDOM(content) : null;
}
const paneText = (): string => (activePane()?.innerText ?? "").replace(/\s+/g, " ");
const statusesOf = (tabId: string): string =>
  useEditorStore
    .getState()
    .runs[tabId]?.statements.map((statement) => statement.status)
    .join() ?? "";
const card = (): HTMLElement | null => document.querySelector<HTMLElement>('[role="dialog"]');
const cardButton = (prefix: string): HTMLButtonElement | undefined =>
  Array.from(card()?.querySelectorAll("button") ?? []).find((button) =>
    (button.textContent ?? "").trim().startsWith(prefix),
  );

/**
 * 像用户那样把文本敲进当前编辑器（整篇换掉）。自动化发不出真实的按键，所以用编辑命令插入；
 * 这台 WebView 不认编辑命令时退回到编辑器的事务接口。返回走的是哪条路。
 */
async function typeSql(text: string): Promise<string> {
  const view = await waitFor("编辑器", () => activeEditor());
  view.focus();
  document.execCommand("selectAll", false);
  document.execCommand("insertText", false, text);
  await sleep(50);
  let how = "编辑命令";
  if (view.state.doc.toString() !== text) {
    view.dispatch({
      changes: { from: 0, to: view.state.doc.length, insert: text },
      selection: { anchor: text.length },
      userEvent: "input.type",
    });
    how = "编辑器事务";
  }
  await waitFor("文本进了编辑器", () => (view.state.doc.toString() === text ? true : null));
  return how;
}

/** 等这一标签的拆分结果跟上当前的文本。 */
function waitSplit(tabId: string): Promise<SplitState> {
  return waitFor("语句拆分", () => {
    const store = useEditorStore.getState();
    const tab = store.tabs.find((candidate) => candidate.id === tabId);
    const split = store.splits[tabId];
    return tab && split && split.doc === tab.sql && split.connectionId === tab.connectionId
      ? split
      : null;
  });
}

function clickRun(kind: "current" | "all" | "explain"): void {
  const button = document.querySelector<HTMLButtonElement>(`[data-run="${kind}"]`);
  if (!button || button.disabled) throw new Error(`「执行」按钮不可用：${kind}`);
  button.click();
}

/** 在结果面板里选中第几句（从 0 起）。 */
async function pickStatement(index: number): Promise<void> {
  const chips = document.querySelectorAll<HTMLButtonElement>(
    '[aria-label="这次执行里的语句"] [role="tab"]',
  );
  chips[index]?.click();
  await sleep(120);
}

/** 等一次新的执行结束（不卡在确认卡片上时用）。 */
function waitRun(tabId: string, previousId: number, timeoutMs = 60000): Promise<Run> {
  return waitFor(
    "这次执行结束",
    () => {
      const store = useEditorStore.getState();
      const run = store.runs[tabId];
      return run && run.id !== previousId && run.finished && !store.running[tabId] ? run : null;
    },
    timeoutMs,
  );
}

/** 在 `caret` 处请求补全，等到候选满足 `accept`（补全用的结构可能还没取回来）。不满足时返回空。 */
async function completionsAt(
  doc: string,
  caret: number,
  accept: (labels: string[]) => boolean,
): Promise<string[]> {
  await typeSql(doc);
  const view = activeEditor();
  if (!view) return [];
  const deadline = Date.now() + 15000;
  let labels: string[] = [];
  for (;;) {
    view.dispatch({ selection: { anchor: caret } });
    startCompletion(view);
    await sleep(300);
    labels = Array.from(document.querySelectorAll(".cm-tooltip-autocomplete li")).map(
      (item) => item.textContent ?? "",
    );
    if (labels.length > 0 && accept(labels)) return labels;
    if (Date.now() > deadline) return [];
  }
}

async function nameOf(
  connectionId: string,
  table: string,
  id: number,
): Promise<string | null | undefined> {
  const page = await ipc.queryRows(connectionId, queryOf(table, 0, 500));
  return page.rows.find((row) => row.cells[0]?.value === String(id))?.cells[1]?.value;
}

/** 等某一行的名字变成期望的值；到不了就返回最后看到的。 */
async function settleName(
  connectionId: string,
  table: string,
  id: number,
  expected: string,
): Promise<string | null | undefined> {
  for (const deadline = Date.now() + 15000; ;) {
    const name = await nameOf(connectionId, table, id);
    if (name === expected || Date.now() > deadline) return name;
    await sleep(100);
  }
}

async function openEditorTab(connectionId: string, label: string): Promise<string> {
  useUiStore.getState().navigate("editor");
  await waitFor("SQL 编辑器视图", () => document.querySelector("[data-editor-view]"));
  await waitFor("草稿读完", () => (useEditorStore.getState().hydrated ? true : null));
  const tabId = useEditorStore.getState().addTab({ connectionId, title: `冒烟 ${label}` });
  await waitFor("编辑器里选的连接自动打开", () =>
    useWorkspaceStore.getState().tabs.some((tab) => tab.connectionId === connectionId)
      ? true
      : null,
  );
  await waitFor("编辑器实例", () => activeEditor());
  return tabId;
}

async function runLargeGrid(tabId: string, label: string, runs: number): Promise<void> {
  const thresholds = await ipc.getSafetyThresholds();
  await ipc.saveSafetyThresholds({ ...thresholds, queryRowLimit: 100000 });
  try {
    await typeSql(
      "with recursive n(x) as (select 1 union all select x + 1 from n where x < 100000) select x from n",
    );
    await waitSplit(tabId);
    for (let i = 0; i < runs; i++) {
      await waitFor("十万行测试窗口可见", () => (document.hidden ? null : true), 30000);
      const pane = activePane();
      if (!pane) throw new Error("找不到编辑器");
      const previous = useEditorStore.getState().runs[tabId]?.id ?? 0;
      const started = performance.now();
      clickRun("current");
      const grid = await nextLargeGrid(pane);
      const mounted = Math.round(performance.now() - started);
      const result = await scrollLargeGrid(grid);
      const run = await waitRun(tabId, previous);
      const { first, worst, rendered } = result;
      check(
        `${label}：十万行一次取回（执行到挂载 ${mounted} ms，${rendered} 行 DOM），首滚事件 ${first.event} ms，目标行 ${first.ready} ms，首帧 ${first.firstFrame} ms（${first.firstReady ? "已就绪" : "未就绪"}），双帧 ${first.total} ms，八步最慢 ${worst} ms`,
        run.statements[0]?.result?.rows.length === 100000 && result.ok,
        JSON.stringify(result),
      );
      if (i === runs - 1) {
        check(
          `${label}：十万行滚出视口再返回，选中格仍在末行`,
          await verifyGridSelection(grid),
          "选区或内容错位",
        );
      }
    }
  } finally {
    await ipc.saveSafetyThresholds(thresholds);
  }
}

/** 一个引擎上的编辑器流程。`table` 是冒烟表（服务型引擎带库名或模式名）。 */
async function runEditorScenarios(
  ask: <T>(payload: Record<string, unknown>) => Promise<T>,
  connectionId: string,
  label: string,
  engine: "sqlite" | "mysql" | "postgres",
  table: string,
  options: { large: boolean; storage: boolean },
): Promise<void> {
  const shortTable = table.split(".").at(-1) ?? table;
  const nextId = (): number => useEditorStore.getState().runs[tabId]?.id ?? 0;

  const previousView = useUiStore.getState().activeView;
  const tabId = await openEditorTab(connectionId, label);

  if (engine === "sqlite") {
    // 长时间没有首行时，任务提示与时钟应持续可用。取消还必须阻止脚本的下一句。
    await typeSql(
      "WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<100000000) SELECT MAX(i) FROM r; SELECT 2",
    );
    await waitSplit(tabId);
    const prior = nextId();
    clickRun("all");
    const activity = await waitFor("等待数据库的状态回报", () => {
      const node = activePane()?.querySelector<HTMLElement>('[data-job="query"]');
      return node?.textContent?.includes("等待数据库") ? node : null;
    });
    const clock = () => activity.querySelector('[role="timer"]')?.textContent;
    const before = clock();
    await waitFor("等待提示和计时", () =>
      before !== clock() && activity.textContent?.includes("后台仍在响应") ? true : null,
    );
    const after = clock();
    activity.querySelector<HTMLButtonElement>("button")?.click();
    await waitRun(tabId, prior, 5000);
    check(
      "慢查询有持续计时，取消后跳过后续语句",
      !!before && !!after && before !== after && statusesOf(tabId) === "cancelled,skipped",
      JSON.stringify({ before, after, statuses: statusesOf(tabId) }),
    );
  }

  // ---- 拆分（只解析、不执行）：字符串、注释里的分号不算语句的结尾 ----
  const update = `update ${table} set name = '编辑器改名' where id = 3`;
  // 写语句夹在中间：它停下等确认的时候，后面那一句也不该执行
  const script = `-- 注释里有分号; 还没完\nselect 1 as a;\nselect 'x; y' as b;\n/* 块注释; */\n${update};\nselect 2 as c;`;
  const splitBefore = (await ipc.safetyHistory(connectionId, 1000)).length;
  const parts = await ipc.editorSplit(connectionId, script);
  const splitAfter = (await ipc.safetyHistory(connectionId, 1000)).length;
  check(
    `${label}：按语句拆开，字符串和注释里的分号不算，位置对得上原文`,
    parts.length === 4 &&
      parts.every(
        (part, index) =>
          (index === 2
            ? part.verb === "UPDATE" && isWrite(part)
            : part.verb === "SELECT" && !isWrite(part)) &&
          script.slice(part.start, part.end) === part.sql &&
          part.refused === null,
      ),
    JSON.stringify(parts.map((part) => [part.verb, part.sql])),
  );
  check(
    `${label}：拆分只解析、不执行（拆之前和拆之后，变更记录一样多）`,
    splitAfter === splitBefore,
    `${splitBefore} → ${splitAfter}`,
  );

  // ---- 补全用的结构 ----
  const schema = await ipc.editorSchema(connectionId);
  const entry = schema.find((item) => item.name === table);
  check(
    `${label}：补全用的结构里有这张表和它的列，系统库不在其中`,
    entry?.columns.join() === "id,name,email,score" &&
      !schema.some((item) => /^(mysql|information_schema|pg_catalog)\./.test(item.name)),
    JSON.stringify(schema.slice(0, 4)),
  );

  // 不带库名 / 模式名的表名默认在哪个库 / 模式里：由数据库自己报，不按"哪个模式下表最多"猜
  // （夹具库里有测试留下的几十个模式，各比 public / 冒烟库里的表多；猜的话表名就补不出来）
  const expectedDefault =
    engine === "sqlite"
      ? null
      : engine === "mysql"
        ? table.slice(0, table.lastIndexOf("."))
        : "public";
  const reportedDefault = await ipc.editorDefaultSchema(connectionId);
  check(
    `${label}：补全用的默认库 / 模式是数据库自己报的`,
    reportedDefault === expectedDefault,
    `数据库报的是 ${reportedDefault}，期望 ${expectedDefault}`,
  );

  // ---- 在真实的编辑器里输入：按语句标出写操作 ----
  const typed = await typeSql(script);
  const split = await waitSplit(tabId);
  // 标记和工具栏上的摘要比 store 晚一两帧才画出来：先等它们出现（等到什么程度由下面的检查说了算）
  await waitFor(
    "写语句的标记画出来",
    () => (activePane()?.querySelector(".cm-sql-write") ? true : null),
    5000,
  ).catch(() => null);
  const marks = Array.from(activePane()?.querySelectorAll(".cm-sql-write") ?? []).map(
    (mark) => mark.textContent ?? "",
  );
  const summary = document.querySelector("[data-split-summary]")?.textContent ?? "";
  check(
    `${label}：输入后标出写语句，工具栏写明几句要确认（输入方式：${typed}）`,
    split.parts.length === 4 &&
      marks.length === 1 &&
      marks[0]?.includes(update) === true &&
      summary.includes("4 句") &&
      summary.includes("1 句写操作"),
    JSON.stringify({ marks, summary }),
  );

  // ---- 补全：表名、列名、关键字 ----
  const tableHits = await completionsAt(
    `select * from ${shortTable.slice(0, 3)}`,
    `select * from ${shortTable.slice(0, 3)}`.length,
    (labels) => labels.some((item) => item === shortTable || item.endsWith(`.${shortTable}`)),
  );
  check(
    `${label}：补全命中表名`,
    tableHits.some((item) => item === shortTable || item.endsWith(`.${shortTable}`)),
    tableHits.join(",") || "没有候选",
  );
  const columnHits = await completionsAt(
    `select na from ${shortTable}`,
    "select na".length,
    (labels) => labels.includes("name"),
  );
  check(
    `${label}：补全命中列名（列名写在表名前面）`,
    columnHits.includes("name"),
    columnHits.join(",") || "没有候选",
  );
  const keywordHits = await completionsAt("sel", 3, (labels) =>
    labels.some((item) => item.toLowerCase() === "select"),
  );
  check(
    `${label}：补全命中关键字`,
    keywordHits.some((item) => item.toLowerCase() === "select"),
    keywordHits.join(",") || "没有候选",
  );

  // ---- 执行全部：只读的直接出结果，写语句停在确认卡片上 ----
  // 补全那几步把编辑器里的文本换掉了：先把脚本重新敲回去
  await typeSql(script);
  await waitSplit(tabId);
  let previous = nextId();
  clickRun("all");
  const dialog = await waitFor("确认卡片", () => card(), 30000);
  const cardText = (dialog.textContent ?? "").replace(/\s+/g, " ");
  const gridRows = activePane()?.querySelector('[role="grid"]')?.getAttribute("data-rows");
  check(
    `${label}：执行到写语句时停下，卡片上是要执行的那一句和要确认的原因`,
    statusesOf(tabId) === "done,done,awaiting,pending" &&
      cardText.includes("'编辑器改名'") &&
      cardText.includes("为什么需要确认") &&
      cardText.includes("SQL 编辑器") &&
      gridRows === "1",
    JSON.stringify({ statuses: statusesOf(tabId), card: cardText.slice(0, 200), gridRows }),
  );
  await ask<unknown>({ type: "snapshot", name: `editor-confirm-${label}` });

  cardButton("取消")?.click();
  await waitRun(tabId, previous);
  await pickStatement(2);
  check(
    `${label}：放弃之后写语句没有执行，卡片收起，后面的也不再执行`,
    statusesOf(tabId) === "done,done,cancelled,skipped" &&
      card() === null &&
      paneText().includes("已放弃：这条写语句没有执行") &&
      (await nameOf(connectionId, table, 3)) === "客户 003",
    JSON.stringify({ statuses: statusesOf(tabId), pane: paneText().slice(0, 160) }),
  );

  // ---- 卡片上的执行失败：那份提议作废，只能重新评估 ----
  await typeSql(update);
  await waitSplit(tabId);
  previous = nextId();
  clickRun("current");
  await waitFor("确认卡片", () => card(), 30000);
  const staleId = useEditorStore.getState().awaiting[tabId]?.proposal.id ?? "";
  // 趁卡片开着，在背后把这份提议作废：等同于它过期了
  await ipc.safetyDiscard(staleId);
  // 高风险的提议要先输入表名才点得了执行（SQLite 的冒烟表带触发器）
  if (card()?.querySelector("#safety-confirm-phrase")) typePhrase(shortTable);
  await waitFor("执行按钮可用", () => (cardButton("执行 1 条语句")?.disabled ? null : true));
  cardButton("执行 1 条语句")?.click();
  const failure = await waitFor(
    "卡片上的失败说明",
    () =>
      Array.from(card()?.querySelectorAll<HTMLElement>('[role="alert"]') ?? []).find((node) =>
        (node.textContent ?? "").includes("这份提议已经失效"),
      ) ?? null,
    30000,
  );
  const executeAfter = cardButton("执行 1 条语句");
  check(
    `${label}：提议失效后卡片说明原因，不再提供执行，只能重新评估`,
    executeAfter?.disabled === true &&
      executeAfter?.dataset.consumed === "true" &&
      (failure.textContent ?? "").includes("要再试，请先重新评估") &&
      cardButton("重新评估") !== undefined,
    (failure.textContent ?? "").slice(0, 200),
  );
  cardButton("重新评估")?.click();
  const freshId = await waitFor(
    "重新评估后的新提议",
    () => {
      const id = useEditorStore.getState().awaiting[tabId]?.proposal.id;
      return id && id !== staleId ? id : null;
    },
    30000,
  );
  // 高风险的要输入表名；按条件改一行是低风险的，不用
  if (card()?.querySelector("#safety-confirm-phrase")) typePhrase(shortTable);
  await waitFor("执行按钮恢复可用", () => (cardButton("执行 1 条语句")?.disabled ? null : true));
  cardButton("执行 1 条语句")?.click();
  await waitFor("确认卡片关闭", () => (card() ? null : true), 60000);
  const applied = await waitRun(tabId, previous);
  // 带触发器的表（SQLite 的冒烟表）是高风险的写操作：靠整表快照保护，不提供一键撤销
  const undoable = applied.statements[0]?.report?.undoable === true;
  check(
    `${label}：重新评估后执行成功，数据确实变了`,
    applied.statements.map((statement) => statement.status).join() === "done" &&
      freshId !== staleId &&
      (await nameOf(connectionId, table, 3)) === "编辑器改名" &&
      paneText().includes("已执行：1 条语句，影响 1 行"),
    JSON.stringify({ statuses: statusesOf(tabId), pane: paneText().slice(0, 200) }),
  );

  // ---- 编辑器里的 ⇧⌘Z 是"重做输入"，不是撤销数据库里的写操作 ----
  const undoableBefore = await ipc.safetyLastUndoable(connectionId);
  // 连续的输入在半秒内会归成同一组撤销记录（自动化跑得快，上面的确认流程有时不到半秒）：
  // 先停一下，让这次输入自成一组，⌘Z 才会恰好退回到上一份文本
  await sleep(600);
  await typeSql("select 1");
  const content = activePane()?.querySelector(".cm-content");
  const z = (shift: boolean): void => {
    content?.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "z",
        code: "KeyZ",
        keyCode: 90,
        metaKey: true,
        shiftKey: shift,
        bubbles: true,
        cancelable: true,
      }),
    );
  };
  z(false);
  const undoneTyping = activeEditor()?.state.doc.toString() ?? "";
  z(true);
  await sleep(900);
  const undoableAfter = await ipc.safetyLastUndoable(connectionId);
  check(
    `${label}：编辑器里的 ⇧⌘Z 重做的是输入，数据库里的写操作没有被撤销`,
    undoneTyping === update &&
      (activeEditor()?.state.doc.toString() ?? "") === "select 1" &&
      undoableBefore !== null &&
      undoableAfter?.id === undoableBefore.id &&
      !document.body.innerText.includes("已撤销"),
    JSON.stringify({
      undoneTyping,
      doc: activeEditor()?.state.doc.toString(),
      before: undoableBefore?.id,
      after: undoableAfter?.id,
    }),
  );
  if (undoable) {
    // 结果面板里的"撤销这次修改"：撤的是这一句的修改
    const undoInPanel = (): void => {
      Array.from(activePane()?.querySelectorAll("button") ?? [])
        .find((button) => (button.textContent ?? "").trim() === "撤销这次修改")
        ?.click();
    };
    undoInPanel();
    check(
      `${label}：从结果面板撤销这次修改`,
      (await settleName(connectionId, table, 3, "客户 003")) === "客户 003",
      String(await nameOf(connectionId, table, 3)),
    );

    // 同一个连接上后来又有别的写操作时，撤的仍然是指着的这一次：两个标签各写一次，回到前一个标签去撤
    const writeIn = async (id: string, sql: string): Promise<void> => {
      await waitFor("这个标签显示在前面", () =>
        activePane()?.getAttribute("aria-label") === tabTitle(id) ? true : null,
      );
      await typeSql(sql);
      await waitSplit(id);
      const before = useEditorStore.getState().runs[id]?.id ?? 0;
      clickRun("current");
      await waitFor("确认卡片", () => card(), 30000);
      cardButton("执行 1 条语句")?.click();
      await waitFor("确认卡片关闭", () => (card() ? null : true), 60000);
      await waitRun(id, before);
    };
    const tabTitle = (id: string): string | undefined =>
      useEditorStore.getState().tabs.find((tab) => tab.id === id)?.title;
    await writeIn(tabId, `update ${table} set name = '前一次的修改' where id = 6`);
    const otherId = useEditorStore.getState().addTab({
      connectionId,
      title: `冒烟 ${label} 二号`,
    });
    await waitFor("第二个编辑器实例", () => (activeEditor() ? true : null));
    await writeIn(otherId, `update ${table} set name = '后一次的修改' where id = 7`);
    useEditorStore.getState().setActive(tabId);
    await waitFor("回到冒烟标签", () =>
      activePane()?.getAttribute("aria-label") === `冒烟 ${label}` ? true : null,
    );
    undoInPanel();
    const six = await settleName(connectionId, table, 6, "客户 006");
    const seven = await nameOf(connectionId, table, 7);
    check(
      `${label}：结果面板的"撤销这次修改"撤的是这一句的修改，不是这条连接上最近的一次`,
      six === "客户 006" && seven === "后一次的修改",
      JSON.stringify({ six, seven }),
    );
    // 后一次也撤掉，表回到原样；二号标签用不着了
    useEditorStore.getState().setActive(otherId);
    await waitFor("二号标签显示在前面", () =>
      activePane()?.getAttribute("aria-label") === `冒烟 ${label} 二号` ? true : null,
    );
    undoInPanel();
    check(
      `${label}：二号标签里同样能撤销它那一句的修改`,
      (await settleName(connectionId, table, 7, "客户 007")) === "客户 007",
      String(await nameOf(connectionId, table, 7)),
    );
    useEditorStore.getState().closeTab(otherId);
    await waitFor("回到冒烟标签", () =>
      activePane()?.getAttribute("aria-label") === `冒烟 ${label}` ? true : null,
    );
  } else {
    // 靠整表快照保护的写操作没有"撤销"按钮；要把这一行改回去，同样得经闸门、输入表名
    const noUndoButton = !activePane()?.textContent?.includes("撤销这次修改");
    const restore = await ipc.safetyRunSql(
      connectionId,
      "editor",
      `update ${table} set name = '客户 003' where id = 3`,
      [],
    );
    if (restore.kind !== "proposal") throw new Error("改回去的写语句没有经过确认卡片");
    const wrongPhrase = await expectError("confirmation", () =>
      ipc.safetyConfirm(restore.proposal.id, { phrase: "不是表名" }),
    );
    // 提议是一次性的：输错过一次就作废了，要重新发起
    const again = await ipc.safetyRunSql(
      connectionId,
      "editor",
      `update ${table} set name = '客户 003' where id = 3`,
      [],
    );
    if (again.kind !== "proposal") throw new Error("重新发起的写语句没有经过确认卡片");
    await ipc.safetyConfirm(again.proposal.id, { phrase: shortTable });
    check(
      `${label}：高风险的写操作不提供一键撤销；把数据改回去同样要经闸门、输对表名`,
      noUndoButton &&
        wrongPhrase === "" &&
        (await settleName(connectionId, table, 3, "客户 003")) === "客户 003",
      JSON.stringify({ noUndoButton, wrongPhrase, name: await nameOf(connectionId, table, 3) }),
    );
  }

  // ---- 不让执行的语句：原因原样显示，整段一句都不执行 ----
  await typeSql("select 1;\nbegin;\nselect 2;");
  await waitSplit(tabId);
  previous = nextId();
  clickRun("all");
  await waitRun(tabId, previous);
  await pickStatement(1);
  check(
    `${label}：不让执行的语句原样显示闸门的原因，整段一句都没有执行`,
    statusesOf(tabId) === "skipped,blocked,skipped" &&
      paneText().includes("安全闸门没有放行") &&
      paneText().includes("事务由 DBHarbor 的闸门统一开启和提交"),
    paneText().slice(0, 260),
  );

  // ---- 结果未知：如实说明，不自动重试（后端的 unknown 标记在这里模拟）----
  const realRun = ipc.safetyRunSql;
  let attempts = 0;
  ipc.safetyRunSql = async () => {
    attempts += 1;
    throw {
      code: "connection",
      message: "提交途中连接断开（冒烟模拟）",
      details: { outcome: "unknown" },
    };
  };
  try {
    await typeSql(`update ${table} set name = '不会被写到' where id = 4`);
    await waitSplit(tabId);
    previous = nextId();
    clickRun("current");
    await waitRun(tabId, previous);
  } finally {
    ipc.safetyRunSql = realRun;
  }
  check(
    `${label}：结果未知时如实说"不知道有没有生效"，没有自动重试（unknown 标记为模拟）`,
    attempts === 1 &&
      statusesOf(tabId) === "unknown" &&
      paneText().includes("结果未知") &&
      paneText().includes("没有被自动重试") &&
      (await nameOf(connectionId, table, 4)) === "客户 004",
    paneText().slice(0, 260),
  );

  // ---- 一句失败就停：后面的语句不再执行，数据库的报错原样显示 ----
  await typeSql("select * from dbharbor_no_such_table_p4; select 1 as tail;");
  await waitSplit(tabId);
  previous = nextId();
  clickRun("all");
  await waitRun(tabId, previous);
  // 面板默认停在最后一句（没执行的那句）上：切到报错的那一句
  await pickStatement(0);
  const failedText = paneText();
  check(
    `${label}：一句报错就停，后面那句不执行，数据库的报错原样显示`,
    statusesOf(tabId) === "failed,skipped" &&
      /no such table|does not exist|doesn't exist/i.test(failedText),
    JSON.stringify({ statuses: statusesOf(tabId), pane: failedText.slice(0, 220) }),
  );

  // ---- 整段拆不开时什么都不执行：后端拒绝猜着拆（后端的报错在这里模拟）----
  const realSplit = ipc.editorSplit;
  let gateCalls = 0;
  const realGate = ipc.safetyRunSql;
  ipc.editorSplit = async () => {
    throw {
      code: "validation",
      message: "这几句拆不开：请选中一句再执行（冒烟模拟）",
      details: null,
    };
  };
  ipc.safetyRunSql = async (...args: Parameters<typeof realGate>) => {
    gateCalls += 1;
    return realGate(...args);
  };
  let unsplit: { all: boolean | undefined; current: boolean | undefined; toast: string } | null =
    null;
  try {
    await typeSql("select 1; select 2");
    await waitFor("拆分失败的状态", () => {
      const state = useEditorStore.getState().splits[tabId];
      return state?.error ? state : null;
    });
    const button = (kind: "current" | "all"): HTMLButtonElement | null =>
      document.querySelector<HTMLButtonElement>(`[data-run="${kind}"]`);
    // "执行全部"不可用；按 ⌘⏎ 也不行：执行之前会再拆一次，还是失败，只提示原因
    activePane()
      ?.querySelector(".cm-content")
      ?.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          code: "Enter",
          keyCode: 13,
          metaKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    await waitFor("拆不开的提示", () =>
      Array.from(document.querySelectorAll('[role="status"]')).some((node) =>
        (node.textContent ?? "").includes("拆不开"),
      )
        ? true
        : null,
    );
    unsplit = {
      all: button("all")?.disabled,
      current: button("current")?.disabled,
      toast: Array.from(document.querySelectorAll('[role="status"]'))
        .map((node) => node.textContent ?? "")
        .join(" | "),
    };
  } finally {
    ipc.editorSplit = realSplit;
    ipc.safetyRunSql = realGate;
  }
  check(
    `${label}：整段拆不开时什么都不执行（"执行全部"不可用，⌘⏎ 只提示原因；后端的报错为模拟）`,
    unsplit !== null && unsplit.all === true && gateCalls === 0 && unsplit.toast.includes("拆不开"),
    JSON.stringify({ unsplit, gateCalls }),
  );

  // ---- 十万行：一次取回，网格只画看得见的行 ----
  if (options.large) {
    await runLargeGrid(tabId, label, 1);
    await ask<unknown>({ type: "snapshot", name: `editor-large-${label}` });
  } else {
    check(
      `${label}：十万行没有在界面上验证`,
      true,
      "（未验证）递归 CTE 默认只许 1000 层，会话参数又不许改；后端一次取回十万行由 cargo 测试覆盖",
    );
  }

  // ---- EXPLAIN ----
  await typeSql(`select * from ${table} where id = 1`);
  await waitSplit(tabId);
  previous = nextId();
  clickRun("explain");
  const plan = await waitRun(tabId, previous);
  const planText = activePane()?.querySelector("[data-explain]")?.textContent ?? "";
  const planHeader = Array.from(activePane()?.querySelectorAll('[role="columnheader"]') ?? [])
    .map((node) => node.textContent ?? "")
    .join(",");
  // SQLite 的执行计划按表格显示：行是执行完之后下一帧才画出来的，等到它出现（最多等 5 秒）
  const sqlitePlan =
    engine !== "sqlite" ||
    (await waitFor(
      "SQLite 执行计划的行",
      // SQLite 的执行计划里每一步写着 SCAN 表 / SEARCH 表
      () => (/s[ce](an|arch)\s+customers/i.test(paneText()) ? true : null),
      5000,
    )
      .then(() => true)
      .catch(() => false));
  check(
    `${label}：EXPLAIN 给出这个数据库的执行计划`,
    plan.statements[0]?.status === "done" &&
      (engine === "mysql"
        ? // MySQL 的 EXPLAIN 是一张多列的表
          planHeader.includes("select_type")
        : engine === "sqlite"
          ? // SQLite 的 EXPLAIN QUERY PLAN 是 4 列：id / parent / notused / detail，也按表格显示
            planHeader.includes("detail") && sqlitePlan
          : // PostgreSQL 的 EXPLAIN 只有一列文本，一行一步
            planText.length > 0 && /scan/i.test(planText)),
    JSON.stringify({
      plan: planText.slice(0, 160),
      header: planHeader,
      pane: paneText().slice(0, 200),
    }),
  );

  // ---- 导出：只写已经取回的结果，不执行任何语句 ----
  await typeSql(`select id, name from ${table} where id >= 10 order by id limit 5`);
  await waitSplit(tabId);
  previous = nextId();
  clickRun("current");
  const exported = await waitRun(tabId, previous);
  const result = exported.statements[0]?.result ?? null;
  check(
    `${label}：查询结果（导出用）`,
    result?.rows.length === 5 && result?.columns.map((column) => column.name).join() === "id,name",
    JSON.stringify(result?.rows.slice(0, 2)),
  );
  // 同一条编辑器 SQL 作为左侧，右侧选择冒烟脚本新建的另一份 SQLite 文件。
  const openJoin = await waitFor("联合查询按钮", () =>
    document.querySelector<HTMLButtonElement>("[data-join-open]:enabled"),
  );
  openJoin.click();
  const source = await waitFor("联合查询右侧连接", () =>
    document.querySelector<HTMLSelectElement>('[data-join-source="right"]'),
  );
  const emptySource = !source.value;
  const other = useConnectionsStore.getState().connections.find((c) => c.name === "冒烟新库");
  if (!other) throw new Error("找不到独立右侧数据源");
  chooseIn(source, other.id);
  await waitFor("已选择右侧连接", () => (source.value === other.id ? true : null));
  const rightSql = await waitFor("右侧 SQL", () =>
    document.querySelector<HTMLTextAreaElement>('[data-join-sql="right"]'),
  );
  if (engine === "sqlite") {
    typeInto(
      rightSql,
      "WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<100000000) SELECT MAX(i) AS id FROM r",
    );
    (
      await waitFor("联合查询慢预览", () =>
        document.querySelector<HTMLButtonElement>("[data-join-preview]:enabled"),
      )
    ).click();
    const activity = await waitFor("等待右侧数据库", () => {
      const status = card()?.querySelector<HTMLElement>('[data-job="query"]');
      return status?.textContent?.includes("等待数据库") ? status : null;
    });
    const timer = activity.querySelector('[role="timer"]');
    const initial = timer?.textContent;
    await waitFor("联合查询计时器更新", () => (timer?.textContent !== initial ? true : null));
    buttonIn(activity, "取消").click();
    await waitFor("联合查询取消后恢复按钮", () =>
      document.querySelector("[data-join-preview]:enabled"),
    );
    check(
      "联合查询等待首行期间持续计时，取消后可再预览",
      card()?.textContent?.includes("取消") === true && !rightSql.disabled,
      card()?.textContent ?? "",
    );
  }
  const sql = "SELECT 10 AS id, 'cross-db' AS tag UNION ALL SELECT 10, 'dup'";
  typeInto(rightSql, sql);
  (
    await waitFor("可以预览联合查询", () =>
      document.querySelector<HTMLButtonElement>("[data-join-preview]:enabled"),
    )
  ).click();
  const joined = await waitFor("跨库预览结果", () =>
    document.querySelector<HTMLElement>('[data-join-result="2"]'),
  );
  await waitFor("联合查询单元格", () => (joined.textContent?.includes("cross-db") ? true : null));
  document.querySelector<HTMLButtonElement>("[data-join-export]")?.click();
  const bulkDialog = await waitFor("从联合查询进入全量导出", () =>
    card()?.textContent?.includes("返回联合查询") ? card() : null,
  );
  buttonIn(bulkDialog, "返回联合查询").click();
  const restored = await waitFor("保留联合查询预览", () =>
    document.querySelector<HTMLElement>('[data-join-result="2"]'),
  );
  check(
    `${label}：联合查询预览展开重复键，返回时保留结果`,
    emptySource && !!restored && restored.textContent?.includes("2 行") === true,
    restored.textContent ?? "",
  );
  buttonIn(await waitFor("返回联合查询对话框", card), "关闭").click();
  await waitFor("联合查询对话框关闭", () => (card() ? null : true));
  const joinedTarget = await ask<{ path: string }>({
    type: "export-path",
    name: `${engine}join.csv`,
  });
  const joinedFile = await ipc.bulkExport(crypto.randomUUID(), {
    connectionId,
    path: joinedTarget.path,
    overwrite: false,
    resume: false,
    partRows: 0,
    source: {
      kind: "join",
      plan: {
        rightId: other.id,
        leftSql: `SELECT id,name FROM ${table} WHERE id>=10 ORDER BY id LIMIT 5`,
        rightSql: sql,
        leftKeys: ["id"],
        rightKeys: ["id"],
        kind: "left",
        memoryMib: 32,
      },
    },
  });
  check(
    `${label}：联合查询全量导出保留未匹配行`,
    joinedFile.rows === 6 && joinedFile.bytes > 0,
    JSON.stringify(joinedFile),
  );

  // 另开只读会话执行 SQL，检查真实 IPC 和分卷。不影响后面的预览导出。
  const target = await ask<{ path: string }>({ type: "export-path", name: `${engine}bulk.csv` });
  const full = await ipc.bulkExport(crypto.randomUUID(), {
    connectionId,
    path: target.path,
    overwrite: false,
    resume: false,
    partRows: 2,
    source: { kind: "query", sql: `SELECT id,name FROM ${table} ORDER BY id LIMIT 5` },
  });
  check(
    `${label}：只读全量 CSV 分卷`,
    full.rows >= 5 && full.parts === Math.ceil(full.rows / 2) && full.verified === 0,
    JSON.stringify(full),
  );

  const changesBefore = (await ipc.safetyHistory(connectionId, 1000)).length;
  for (const format of ["csv", "json", "ndjson", "sql", "xlsx"] as const) {
    const request = (path: string, overwrite: boolean): ExportRequest => ({
      path,
      format,
      table: "exported_rows",
      connectionId,
      overwrite,
      truncated: false,
    });
    const { path } = await ask<{ path: string }>({
      type: "export-path",
      name: `${engine}.${format}`,
    });
    const report = await ipc.editorExport(request(path, false), result as RawRows);
    const again = await expectError("validation", () =>
      ipc.editorExport(request(path, false), result as RawRows),
    );
    const replaced = await ipc.editorExport(request(path, true), result as RawRows);
    check(
      `${label}：导出 ${format.toUpperCase()}，已有的文件没有同意就不替换`,
      report.rows === 5 &&
        report.columns === 2 &&
        report.bytes > 0 &&
        again === "" &&
        replaced.bytes === report.bytes,
      JSON.stringify({ report, again }),
    );
    exportsMade.push({ path, format, engine });
  }
  const changesAfter = (await ipc.safetyHistory(connectionId, 1000)).length;
  check(
    `${label}：导出不执行任何语句`,
    changesAfter === changesBefore,
    `${changesBefore} → ${changesAfter}`,
  );
  // 对话框：导出成 SQL 必须写明表名
  Array.from(activePane()?.querySelectorAll("button") ?? [])
    .find((button) => (button.textContent ?? "").trim() === "导出")
    ?.click();
  await waitFor("导出对话框", () => card());
  Array.from(card()?.querySelectorAll<HTMLButtonElement>('[role="radio"]') ?? [])
    .find((button) => button.textContent?.trim() === "SQL")
    ?.click();
  // 两次点击之间要等界面换过来：连着点的话按钮拿到的还是上一种格式，会真的弹出系统的保存面板
  await waitFor("导出对话框换成 SQL", () =>
    card()?.querySelector('input[aria-label="导出成 SQL 时的表名"]') ? true : null,
  );
  cardButton("选择位置并导出")?.click();
  const exportProblem = await waitFor(
    "导出对话框里的说明",
    () =>
      Array.from(card()?.querySelectorAll("p") ?? []).find((node) =>
        (node.textContent ?? "").includes("要写明表名"),
      ) ?? null,
  );
  check(`${label}：导出对话框里导出成 SQL 要写明表名`, exportProblem !== null, "");
  cardButton("取消")?.click();
  await waitFor("导出对话框关闭", () => (card() ? null : true));

  // ---- 查询历史与草稿：记下每一次执行的结局，带口令的语句脱敏后落盘 ----
  const history = await ipc.editorHistory(connectionId, "", 200);
  const outcomeOf = (needle: string, outcome: string): boolean =>
    history.some((entry) => entry.outcome === outcome && entry.sql.includes(needle));
  await ipc.editorHistoryAdd({
    connectionId,
    sql: `create user smoke_editor identified by '${EDITOR_SECRET}'`,
    outcome: "ok",
    durationMs: 1,
    rows: null,
    error: null,
  });
  const masked = (await ipc.editorHistory(connectionId, "smoke_editor", 10)).find((entry) =>
    entry.sql.includes("identified by"),
  );
  // 草稿是防抖之后才存的：等它跟上最后一次输入
  let drafts: Awaited<ReturnType<typeof ipc.editorDrafts>> = [];
  for (const deadline = Date.now() + 5000; ;) {
    drafts = await ipc.editorDrafts();
    if (
      drafts.some((draft) => draft.id === tabId && draft.sql.includes("where id >= 10")) ||
      Date.now() > deadline
    )
      break;
    await sleep(100);
  }
  check(
    `${label}：查询历史记下每次执行的结局，带口令的语句脱敏后落盘，草稿跟着输入走`,
    outcomeOf("where id = 3", "ok") &&
      history.some(
        (entry) => entry.outcome === "blocked" && entry.sql.trim().toLowerCase() === "begin",
      ) &&
      outcomeOf("不会被写到", "unknown") &&
      masked !== undefined &&
      !masked.sql.includes(EDITOR_SECRET) &&
      masked.sql.includes("〈口令已隐藏〉") &&
      drafts.some((draft) => draft.id === tabId && draft.sql.includes("where id >= 10")),
    JSON.stringify({
      outcomes: history.slice(0, 8).map((entry) => [entry.outcome, entry.sql.slice(0, 24)]),
      masked: masked?.sql,
      drafts: drafts.map((draft) => [draft.title, draft.sql.slice(0, 24)]),
    }),
  );
  if (options.storage) {
    const favorite = await ipc.editorSaveFavorite({
      connectionId,
      title: "冒烟收藏",
      sql: "select 1",
    });
    const snippet = await ipc.editorSaveSnippet({ title: "冒烟片段", sql: "limit 5" });
    const listed =
      (await ipc.editorFavorites()).some((item) => item.id === favorite.id) &&
      (await ipc.editorSnippets()).some((item) => item.id === snippet.id);
    await ipc.editorDeleteFavorite(favorite.id);
    await ipc.editorDeleteSnippet(snippet.id);
    check(
      "SQLite：收藏与片段存得进去、列得出来、删得掉",
      listed &&
        !(await ipc.editorFavorites()).some((item) => item.id === favorite.id) &&
        !(await ipc.editorSnippets()).some((item) => item.id === snippet.id),
      "",
    );
    // 请脚本绕开应用，直接读 editor.db：历史确实落了盘，文件里找不到口令
    const stored = await ask<{
      historyRows: number;
      outcomes: string[];
      drafts: number;
      secretFound: boolean;
    }>({ type: "editor-db", connectionId });
    check(
      "SQLite：直接读 editor.db——历史落了盘、结局齐全、文件里没有口令",
      stored.historyRows >= 8 &&
        ["ok", "blocked", "unknown"].every((outcome) => stored.outcomes.includes(outcome)) &&
        stored.drafts >= 1 &&
        !stored.secretFound,
      JSON.stringify(stored),
    );
  }

  // ---- ⌘W：关闭有内容的查询标签前先问一句。确认卡片开着的时候关掉：提议作废，写语句不执行 ----
  await typeSql(`update ${table} set name = '关掉标签就不执行' where id = 5`);
  await waitSplit(tabId);
  previous = nextId();
  clickRun("current");
  await waitFor("确认卡片", () => card(), 30000);
  const abandonedId = useEditorStore.getState().awaiting[tabId]?.proposal.id ?? "";
  const historyBeforeClose = (await ipc.safetyHistory(connectionId, 1000)).length;
  document.querySelector<HTMLButtonElement>('[data-run="current"]')?.focus();
  document.body.dispatchEvent(
    new KeyboardEvent("keydown", {
      key: "w",
      code: "KeyW",
      keyCode: 87,
      metaKey: true,
      bubbles: true,
      cancelable: true,
    }),
  );
  const closeDialog = await waitFor("关闭标签的确认", () =>
    Array.from(document.querySelectorAll<HTMLElement>('[role="dialog"]')).find((node) =>
      (node.textContent ?? "").includes("关闭这个标签"),
    ),
  );
  check(`${label}：⌘W 关闭有内容的查询标签前先确认`, closeDialog !== null, "");
  Array.from(closeDialog.querySelectorAll("button"))
    .find((button) => (button.textContent ?? "").trim() === "关闭标签")
    ?.click();
  await waitFor("标签关掉", () =>
    useEditorStore.getState().tabs.every((tab) => tab.id !== tabId) ? true : null,
  );
  await waitFor("卡片和对话框都收起", () => (card() ? null : true));
  // 拿旧提议的编号直接去确认也不行：标签关掉的时候执行引擎已经把它作废了
  // （作废是标签一关就发出的，不等它返回；这里稍等一下再试，试早了说明不了问题）
  await sleep(500);
  const abandonedConfirm = await expectError("proposal_expired", () =>
    ipc.safetyConfirm(abandonedId, {}),
  );
  check(
    `${label}：确认卡片开着时关掉标签——提议作废，写语句没有执行，数据库里没变`,
    abandonedId !== "" &&
      abandonedConfirm === "" &&
      (await nameOf(connectionId, table, 5)) === "客户 005" &&
      (await ipc.safetyHistory(connectionId, 1000)).length === historyBeforeClose,
    JSON.stringify({ abandonedConfirm, name: await nameOf(connectionId, table, 5) }),
  );
  // 只清这次冒烟在这条连接下的历史：数据目录如果是用户自己的，别留下冒烟的记录
  await ipc.editorHistoryClear(connectionId);
  useUiStore.getState().navigate(previousView);
}

/**
 * 一个引擎上的编辑器流程。中途抛出异常时记成一条未通过，后面的引擎照常走：
 * 一次冒烟能把所有问题看全，不会因为第一个引擎卡住而看不到别的。
 */
async function runEditorSafely(
  ask: <T>(payload: Record<string, unknown>) => Promise<T>,
  connectionId: string,
  label: string,
  engine: "sqlite" | "mysql" | "postgres",
  table: string,
  options: { large: boolean; storage: boolean },
): Promise<void> {
  const previousView = useUiStore.getState().activeView;
  try {
    await runEditorScenarios(ask, connectionId, label, engine, table, options);
  } catch (err) {
    const store = useEditorStore.getState();
    const tab = store.tabs.find((candidate) => candidate.title === `冒烟 ${label}`);
    check(
      `${label}：编辑器场景走到一半失败了`,
      false,
      `${toAppError(err).message}；语句状态：${tab ? statusesOf(tab.id) : "（标签已不在）"}；面板：${paneText().slice(0, 200)}`,
    );
    // 留下的确认卡片和对话框会挡住后面的场景：能收的先收掉，回到进来之前的视图
    for (const value of Object.values(store.awaiting)) if (value) value.settle("cancelled");
    const after = useEditorStore.getState();
    const mine = (candidate: { title: string }): boolean =>
      candidate.title === `冒烟 ${label}` || candidate.title === `冒烟 ${label} 二号`;
    for (const item of after.tabs.filter(mine)) after.closeTab(item.id);
    useUiStore.getState().navigate(previousView);
  }
}

// ---------------------------------------------------------------------------
// AI 渠道：密钥只进钥匙串，请求只发给 scripts/smoke.py 起的 mock 渠道
// ---------------------------------------------------------------------------

const PROVIDER_NAME = "冒烟渠道";
/** 建出来、还没删的渠道；失败时靠它收拾残局。 */
const pendingProviders: string[] = [];
/** 这次冒烟建过的全部渠道，写进报告，供脚本事后查钥匙串里有没有残留。 */
const everCreatedProviders: string[] = [];
/** 写进报告：脚本据此到账本文件里核对这几个渠道的数字。 */
const providerReport: { chatProvider?: string; claudeProvider?: string; budgetProvider?: string } =
  {};

/** 断言失败的详情会进报告、被脚本打印：先把冒烟用的密钥换掉。 */
function hide(text: string, channel: Channel): string {
  return text.split(channel.key).join("***").split(channel.header).join("***");
}

/** 期望 `action` 被后端拒绝；返回那个错误，没被拒绝时返回 null。 */
async function failureOf(action: () => Promise<unknown>): Promise<AppError | null> {
  try {
    await action();
    return null;
  } catch (err) {
    return toAppError(err);
  }
}

/** 受控的输入框：用原生 setter 写值，再派发 React 监听的 input 事件（自动化环境里发不出真实的按键）。 */
function writeInto(field: HTMLInputElement, value: string): void {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(field, value);
  field.dispatchEvent(new Event("input", { bubbles: true }));
}

/** 受控的下拉框：选上再派发 React 监听的 change 事件。 */
function chooseIn(select: HTMLSelectElement, value: string): void {
  select.value = value;
  select.dispatchEvent(new Event("change", { bubbles: true }));
}

function fill(id: string, value: string): void {
  const field = document.getElementById(id);
  if (field instanceof HTMLTextAreaElement) typeInto(field, value);
  else if (field instanceof HTMLInputElement) writeInto(field, value);
  else throw new Error(`找不到输入框 #${id}`);
}

/** 按 aria-label 找的输入框（没有 id 的那些）。 */
function fieldLabeled(label: string, scope: ParentNode = document): HTMLInputElement {
  const field = scope.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`);
  if (!field) throw new Error(`找不到输入框「${label}」`);
  return field;
}

/** 一串事件的最后一个：必须是收尾事件，它带着模型停下的原因。不是的话抛错。 */
function finishedOf(events: readonly StreamEvent[]): Extract<StreamEvent, { kind: "finished" }> {
  const last = events.at(-1);
  if (last?.kind !== "finished")
    throw new Error(`最后一个事件不是收尾事件：${JSON.stringify(last)}`);
  return last;
}

/** `scope` 里文字以 `prefix` 开头的按钮。 */
function buttonIn(scope: ParentNode, prefix: string): HTMLButtonElement {
  const found = Array.from(scope.querySelectorAll("button")).find((candidate) =>
    (candidate.textContent ?? "").trim().startsWith(prefix),
  );
  if (!found) throw new Error(`找不到按钮「${prefix}」`);
  return found;
}

/**
 * AI 渠道的完整流程，走的都是真实的后端与真实的钥匙串：
 * 在设置页的表单里新建（填表、测试连接、拉取模型列表、保存）→ 测试连接的各种结局 → 五种协议各列一次模型 →
 * 对话（流式事件经 Channel 到达、工具调用、非流式、Anthropic）与记账 → 设置页的编辑表单与用量面板 →
 * 复制、默认渠道、清除密钥 → 每日预算拦下请求 → 删除。结束时渠道清单、默认渠道、钥匙串都与开始时一致。
 *
 * 密钥有没有泄漏，页面上只能看到一半（界面拿到的东西、报错）：渠道那一头收到了什么、文件里写了什么，
 * 由 scripts/smoke.py 独立核对（verify_channel）。
 */
async function runProviderScenarios(
  ask: <T>(payload: Record<string, unknown>) => Promise<T>,
  channel: Channel,
): Promise<void> {
  const secrets = [channel.key, channel.header];
  /** 请脚本代查：钥匙串里这些账户的项在不在，渠道配置与账本里有没有出现冒烟用的密钥。 */
  const probe = (accounts: string[]): Promise<Probe> =>
    ask<Probe>({ type: "probe", accounts, secrets, name: "" });
  const accountsOf = (id: string): string[] => [`provider:${id}:key`, `provider:${id}:headers`];
  /** 一份指向 mock 渠道的表单；`changes` 覆盖其中几项。 */
  const form = (changes: Partial<ProviderInput> = {}): ProviderInput => ({
    ...emptyProviderSettings(),
    name: PROVIDER_NAME,
    baseUrl: `${channel.base}/ok`,
    model: "smoke-chat",
    dailyTokenLimit: 100_000,
    ...changes,
  });
  /** 记下新建的渠道：失败时靠这份清单删掉它，脚本事后也靠它查钥匙串。 */
  const track = (view: ProviderView): ProviderView => {
    everCreatedProviders.push(view.id);
    pendingProviders.push(view.id);
    return view;
  };
  /** 这个错误（消息、详情、调用栈）里有没有冒烟用的密钥。 */
  const leaks = (err: AppError | null): boolean =>
    err !== null &&
    secrets.some((secret) =>
      `${err.message}\n${JSON.stringify(err.details ?? "")}\n${err.stack ?? ""}`.includes(secret),
    );
  const shown = (err: AppError | null): string =>
    hide(err ? `${err.code}：${err.message}` : "没有报错", channel);
  /** 页面上显示着冒烟用密钥的地方：没有就返回 null。表单关掉之后不该再有。 */
  const secretShown = (): string | null => {
    if (secrets.some((secret) => document.body.innerText.includes(secret))) return "页面文字里";
    const field = Array.from(
      document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>("input, textarea"),
    ).find((candidate) => secrets.some((secret) => candidate.value.includes(secret)));
    return field ? `输入框 ${field.id || field.getAttribute("aria-label") || field.type} 里` : null;
  };
  const question: ChatRequest = {
    messages: [{ role: "user", content: "数一下有多少客户" }],
    tools: [],
  };

  const before = await ipc.listProviders();
  const previousView = useUiStore.getState().activeView;
  try {
    // ---- 在设置页的表单里新建：填表、测试连接、拉取模型列表、保存 ----
    useUiStore.getState().navigate("settings");
    const providerTab = await waitFor("设置页的 AI 渠道入口", () =>
      document.querySelector<HTMLButtonElement>('[aria-controls="settings-channels"]'),
    );
    providerTab.click();
    await waitFor("设置页的 AI 渠道", () =>
      document.querySelector('#settings-channels:not([hidden]) [data-testid="ai-channels"]'),
    );
    buttonStartingWith("添加渠道")?.click();
    const dialog = await waitFor("新建渠道的表单", () => {
      const found = card();
      return found?.querySelector("#provider-name") ? found : null;
    });
    fill("provider-name", PROVIDER_NAME);
    fill("provider-model", "smoke-chat");
    fill("provider-baseurl", `${channel.base}/ok`);
    fill("provider-apikey", channel.key);
    buttonIn(dialog, "添加请求头").click();
    // 等待的探针只能返回空，不能抛：这一行要到下一次渲染才出现
    const headerNameField = await waitFor("请求头的一行", () =>
      dialog.querySelector<HTMLInputElement>('input[aria-label="请求头的名字"]'),
    );
    writeInto(headerNameField, "X-Smoke-Tenant");
    writeInto(fieldLabeled("请求头的值", dialog), channel.header);
    fill("provider-token-limit", "100000");
    try {
      buttonIn(dialog, "测试连接").click();
      await waitFor("表单里测试连接的结果", () =>
        dialog.innerText.includes("连接成功") ? true : null,
      );
      buttonIn(dialog, "拉取模型列表").click();
      await waitFor("表单里拉到的模型列表", () =>
        dialog.innerText.includes("渠道列出 2 个模型") ? true : null,
      );
    } catch (err) {
      // 表单停在哪儿了：把它显示的报错带上（密钥换掉），再让外层记成一条未通过
      throw new Error(
        `${toAppError(err).message}；表单最后显示：${hide(dialog.innerText.slice(-240), channel)}`,
      );
    }
    check(
      "AI 渠道：在设置页的表单里测试连接、拉取模型列表都通了",
      dialog.querySelectorAll("#provider-model-options option").length === 2 &&
        !secrets.some((secret) => dialog.innerText.includes(secret)),
      hide(dialog.innerText.slice(-240), channel),
    );
    buttonIn(dialog, "保存").click();
    await waitFor("表单关闭", () => (card() ? null : true));
    const row = await waitFor("渠道出现在设置页的列表里", () =>
      document.querySelector<HTMLElement>(
        `[data-testid="provider-row"][data-provider-name="${PROVIDER_NAME}"]`,
      ),
    );
    const saved = (await ipc.listProviders()).find((item) => item.name === PROVIDER_NAME);
    if (!saved) throw new Error("保存之后渠道清单里找不到冒烟渠道");
    track(saved);
    providerReport.chatProvider = saved.id;

    check(
      "AI 渠道：保存后交给界面的只有「有没有密钥」和请求头的名字，没有密钥本身",
      saved.hasApiKey &&
        saved.headerNames.join() === "X-Smoke-Tenant" &&
        saved.baseUrl === `${channel.base}/ok` &&
        saved.dailyTokenLimit === 100_000 &&
        !secrets.some((secret) => JSON.stringify(saved).includes(secret)),
      hide(JSON.stringify(saved), channel),
    );
    const stored = await probe(accountsOf(saved.id));
    check(
      "AI 渠道：API Key 与自定义请求头进了钥匙串；providers.json 里只有登记过的字段、没有密钥",
      stored.keychainPresent.length === 2 &&
        stored.keychainPresent.every((present) => present) &&
        stored.providerFindings.length === 0,
      JSON.stringify({ present: stored.keychainPresent, findings: stored.providerFindings }),
    );
    check(
      "设置页：渠道一行显示名字与「已存密钥」，不显示密钥",
      row.dataset.providerId === saved.id &&
        row.innerText.includes("已存密钥") &&
        row.innerText.includes(PROVIDER_NAME) &&
        !secrets.some((secret) => row.innerText.includes(secret)),
      hide(row.innerText.slice(0, 200), channel),
    );

    // ---- 测试连接分得清各种结局；校验不过的表单连请求都不发 ----
    const auth = await failureOf(() =>
      ipc.testProvider(form({ baseUrl: `${channel.base}/badkey` }), { apiKey: channel.key }),
    );
    check(
      "测试连接：密钥不对报鉴权失败；渠道在错误原文里回显的密钥没有进报错",
      auth?.code === "provider_auth" && auth.message.includes("鉴权失败") && !leaks(auth),
      shown(auth),
    );
    const missingModel = await failureOf(() =>
      ipc.testProvider(form({ baseUrl: `${channel.base}/nomodel` }), {
        apiKey: channel.key,
      }),
    );
    check(
      "测试连接：模型不在渠道的列表里时单独报出来，并带上列表的规模",
      missingModel?.code === "provider_model" &&
        missingModel.message.includes("不在这个渠道的模型列表里") &&
        (missingModel.details as { modelCount?: number } | undefined)?.modelCount === 1 &&
        !leaks(missingModel),
      shown(missingModel),
    );
    const refused = await failureOf(() =>
      ipc.testProvider(form({ baseUrl: `${channel.down}/ok` }), { apiKey: channel.key }),
    );
    check(
      "测试连接：连不上时报连接错误",
      refused?.code === "connection" && refused.message.includes("连不上渠道") && !leaks(refused),
      shown(refused),
    );
    const redirect = await failureOf(() =>
      ipc.testProvider(form({ baseUrl: `${channel.base}/redirect` }), { apiKey: channel.key }),
    );
    check(
      "测试连接：渠道要求重定向时报错，不带着密钥跟过去",
      redirect?.code === "provider_response" &&
        redirect.message.includes("重定向") &&
        !leaks(redirect),
      shown(redirect),
    );
    const noListing = await ipc.testProvider(form({ baseUrl: `${channel.base}/nolist` }), {
      apiKey: channel.key,
    });
    check(
      "测试连接：渠道没有模型列表接口时算连通，但如实说没法确认密钥和模型",
      noListing.modelFound === null &&
        noListing.modelCount === null &&
        (noListing.note ?? "").includes("没有提供模型列表接口"),
      JSON.stringify(noListing),
    );
    const invalid = await failureOf(() =>
      ipc.testProvider(form({ baseUrl: `${channel.base}/invalid` }), {
        apiKey: "中间 有空格",
      }),
    );
    check(
      "测试连接：表单不合法（密钥里有空格）时直接拒绝，不拿不合法的密钥去发请求",
      invalid?.code === "validation" && invalid.message.includes("API Key") && !leaks(invalid),
      shown(invalid),
    );

    // ---- 五种协议各列一次模型（密钥放在哪个请求头里，由脚本看 mock 渠道收到的请求核对）----
    for (const [protocol, path] of [
      ["openai_chat", "chat"],
      ["openai_responses", "responses"],
      ["anthropic", "claude"],
      ["gemini", "gemini"],
      ["ollama", "ollama"],
    ] as const) {
      const models = await ipc.providerModels(
        form({ protocol, baseUrl: `${channel.base}/${path}` }),
        { apiKey: channel.key },
      );
      check(
        `拉取模型列表：${protocol}`,
        JSON.stringify(models) === JSON.stringify(["smoke-chat", "smoke-chat-pro"]),
        JSON.stringify(models),
      );
    }

    // ---- 对话：流式事件经 Channel 逐个到达，结束后按渠道实报的用量记账 ----
    const events: StreamEvent[] = [];
    const outcome = await ipc.providerStream(saved.id, question, (event) => events.push(event));
    const kinds = events.map((event) => event.kind);
    const streamed = events
      .filter(
        (event): event is Extract<StreamEvent, { kind: "text_delta" }> =>
          event.kind === "text_delta",
      )
      .map((event) => event.text)
      .join("");
    check(
      "对话：流式回答的每个事件都到达了前端，顺序与渠道发出的一致，收尾事件只有一个且在最后",
      outcome.output.text === "冒烟渠道回答完毕" &&
        outcome.output.stopReason === "stop" &&
        streamed === "冒烟渠道回答完毕" &&
        finishedOf(events).stopReason === "stop" &&
        kinds.filter((kind) => kind === "finished").length === 1 &&
        kinds.includes("usage") &&
        kinds[0] === "text_delta",
      JSON.stringify({ kinds, output: outcome.output }),
    );
    check(
      "对话：按渠道实报的用量记账，预留已经结清；上下文预算按设置算出可用空间",
      outcome.usage?.requests === 1 &&
        outcome.usage.inputTokens === 12 &&
        outcome.usage.outputTokens === 7 &&
        outcome.usage.reservedTokens === 0 &&
        outcome.usage.tokenLimit === 100_000 &&
        outcome.warning === null &&
        outcome.context.droppedTurns === 0 &&
        outcome.context.availableTokens === 128_000 - 8_192 - 12_800 &&
        outcome.context.estimatedInputTokens > 0,
      JSON.stringify({ usage: outcome.usage, context: outcome.context, warning: outcome.warning }),
    );

    const tools: ToolDef[] = [
      {
        name: "list_tables",
        description: "列出数据库里的表",
        parameters: { type: "object", properties: { limit: { type: "integer" } } },
      },
    ];
    const toolEvents: StreamEvent[] = [];
    const tooled = await ipc.providerStream(
      saved.id,
      { messages: [{ role: "user", content: "请调用工具" }], tools },
      (event) => toolEvents.push(event),
    );
    const call = tooled.output.toolCalls[0];
    check(
      "对话：渠道的工具调用统一成一种表示，经 Channel 送到前端",
      tooled.output.toolCalls.length === 1 &&
        call?.id === "call_smoke_1" &&
        call.name === "list_tables" &&
        call.arguments === '{"limit": 5}' &&
        tooled.output.stopReason === "tool_calls" &&
        toolEvents.some((event) => event.kind === "tool_call_start") &&
        toolEvents.some((event) => event.kind === "tool_call_ready") &&
        finishedOf(toolEvents).stopReason === "tool_calls",
      JSON.stringify({ kinds: toolEvents.map((event) => event.kind), output: tooled.output }),
    );

    // ---- 关掉流式：整段读回同样走通；改设置不动钥匙串里的密钥 ----
    const plain = await ipc.saveProvider(form({ id: saved.id, stream: false }), null);
    const whole = await ipc.providerStream(saved.id, question, () => {});
    check(
      "对话：关掉流式之后整段读回；改设置不动钥匙串里的密钥",
      plain.hasApiKey &&
        plain.headerNames.join() === "X-Smoke-Tenant" &&
        plain.stream === false &&
        whole.output.text === "冒烟渠道回答完毕" &&
        whole.output.stopReason === "stop" &&
        whole.usage?.requests === 3,
      JSON.stringify({ output: whole.output, usage: whole.usage, hasApiKey: plain.hasApiKey }),
    );
    await ipc.saveProvider(form({ id: saved.id }), null);

    const claude = track(
      await ipc.saveProvider(
        form({
          name: `${PROVIDER_NAME} Claude`,
          protocol: "anthropic",
          baseUrl: `${channel.base}/anthropic`,
        }),
        // 密钥和自定义请求头一起存：mock 渠道对 Anthropic 的对话同样要求带上这个请求头
        { apiKey: channel.key, headers: { "X-Smoke-Tenant": channel.header } },
      ),
    );
    providerReport.claudeProvider = claude.id;
    const claudeEvents: StreamEvent[] = [];
    const claudeOutcome = await ipc.providerStream(claude.id, question, (event) =>
      claudeEvents.push(event),
    );
    check(
      "对话：Anthropic 协议同样走通，记的是它实报的用量",
      claudeOutcome.output.text === "冒烟渠道回答完毕" &&
        claudeOutcome.output.stopReason === "stop" &&
        finishedOf(claudeEvents).stopReason === "stop" &&
        claudeOutcome.usage?.requests === 1 &&
        claudeOutcome.usage.inputTokens === 12 &&
        claudeOutcome.usage.outputTokens === 7,
      JSON.stringify({
        kinds: claudeEvents.map((event) => event.kind),
        usage: claudeOutcome.usage,
        output: claudeOutcome.output,
      }),
    );

    const usage = await ipc.providerUsage(saved.id, 7);
    check(
      "用量：设置页读到的今日数字与账本一致",
      usage.today.requests === 3 &&
        usage.today.inputTokens === 36 &&
        usage.today.outputTokens === 21 &&
        usage.today.reservedTokens === 0 &&
        usage.today.tokenLimit === 100_000 &&
        usage.recent.length === 1,
      JSON.stringify(usage),
    );
    const onDisk = (await probe([])).usageOnDisk[saved.id];
    check(
      "用量：账本落在 config/ai-usage.json，结清之后没有在途的预留",
      onDisk?.requests === 3 && onDisk.reservedTokens === 0 && onDisk.inputTokens === 36,
      JSON.stringify(onDisk),
    );

    // ---- 设置页上的编辑表单与用量面板 ----
    buttonIn(row, "编辑").click();
    const edit = await waitFor("编辑渠道的表单", () => {
      const found = card();
      return found?.querySelector("#provider-apikey") ? found : null;
    });
    const keyField = edit.querySelector<HTMLInputElement>("#provider-apikey");
    const headerName = fieldLabeled("请求头的名字", edit);
    const headerValue = fieldLabeled("请求头的值", edit);
    check(
      "设置页：编辑时密钥不回传——输入框是空的，只写着「已保存（不显示）」",
      keyField?.value === "" &&
        keyField.type === "password" &&
        keyField.placeholder === "已保存（不显示）" &&
        headerName.value === "X-Smoke-Tenant" &&
        headerValue.value === "" &&
        headerValue.placeholder === "已保存（不显示）" &&
        edit.querySelector<HTMLInputElement>("#provider-name")?.value === PROVIDER_NAME &&
        !secrets.some((secret) => edit.innerText.includes(secret)),
      hide(edit.innerText.slice(0, 300), channel),
    );
    buttonIn(edit, "取消").click();
    await waitFor("编辑表单关闭", () => (card() ? null : true));
    buttonIn(row, "用量").click();
    const panel = await waitFor("用量面板", () =>
      document.querySelector<HTMLElement>(`[data-testid="provider-usage-${saved.id}"]`),
    );
    check(
      "设置页：用量面板显示今天的请求数与每日上限",
      panel.innerText.includes("今日请求：3 次") && panel.innerText.includes("/ 100,000"),
      panel.innerText.slice(0, 200),
    );

    // ---- 复制：设置、密钥、请求头一起带走；默认渠道可以切换 ----
    const copy = track(await ipc.duplicateProvider(saved.id));
    const copyStored = await probe(accountsOf(copy.id));
    check(
      "复制渠道：密钥与自定义请求头一起复制进钥匙串，副本不成为默认渠道",
      copy.name === `${PROVIDER_NAME} 副本` &&
        copy.hasApiKey &&
        copy.headerNames.join() === "X-Smoke-Tenant" &&
        copy.isDefault === false &&
        copyStored.keychainPresent.every((present) => present),
      JSON.stringify({ present: copyStored.keychainPresent, name: copy.name }),
    );
    await ipc.setDefaultProvider(claude.id);
    const switched = await ipc.listProviders();
    check(
      "默认渠道可以切换，任何时刻只有一个",
      switched.filter((item) => item.isDefault).length === 1 &&
        switched.find((item) => item.id === claude.id)?.isDefault === true &&
        switched.find((item) => item.id === saved.id)?.isDefault === false,
      JSON.stringify(switched.map((item) => [item.name, item.isDefault])),
    );
    await ipc.setDefaultProvider(saved.id);

    // ---- 清除 API Key：只删钥匙串里的密钥那一项；没有密钥的请求被渠道拒绝 ----
    const cleared = await ipc.saveProvider(form({ id: saved.id }), { apiKey: null });
    const clearedStored = await probe(accountsOf(saved.id));
    check(
      "清除 API Key：钥匙串里的密钥那一项删掉，自定义请求头保留",
      cleared.hasApiKey === false &&
        cleared.headerNames.join() === "X-Smoke-Tenant" &&
        clearedStored.keychainPresent[0] === false &&
        clearedStored.keychainPresent[1] === true,
      JSON.stringify({ hasApiKey: cleared.hasApiKey, present: clearedStored.keychainPresent }),
    );
    const unauthenticated = await failureOf(() => ipc.providerStream(saved.id, question, () => {}));
    check(
      "没有密钥的请求发出去被渠道拒绝：报鉴权失败",
      unauthenticated?.code === "provider_auth" && !leaks(unauthenticated),
      shown(unauthenticated),
    );
    const restored = await ipc.saveProvider(form({ id: saved.id }), { apiKey: channel.key });
    const restoredStored = await probe(accountsOf(saved.id));
    check(
      "重新填写的密钥回到钥匙串",
      restored.hasApiKey && restoredStored.keychainPresent[0] === true,
      JSON.stringify({ hasApiKey: restored.hasApiKey, present: restoredStored.keychainPresent }),
    );

    // ---- 每日预算不够时不发请求 ----
    const small = track(
      await ipc.saveProvider(
        form({
          name: `${PROVIDER_NAME} 小额度`,
          baseUrl: `${channel.base}/small`,
          dailyTokenLimit: 1,
        }),
        { apiKey: channel.key },
      ),
    );
    providerReport.budgetProvider = small.id;
    const stopped = await failureOf(() => ipc.providerStream(small.id, question, () => {}));
    check(
      "每日预算不够这一次请求时不发，报预算用完",
      stopped?.code === "budget_exhausted" &&
        stopped.message.includes("预算不够") &&
        (stopped.details as { tokenLimit?: number } | undefined)?.tokenLimit === 1 &&
        !leaks(stopped),
      shown(stopped),
    );
    const files = await probe([]);
    const foreign = (id: string): boolean => before.some((item) => item.id === id);
    check(
      "渠道配置与用量账本里没有密钥：配置只有登记过的字段，账本只有数字、只多了冒烟建的渠道",
      files.providerFindings.length === 0 &&
        files.usageOnDisk[small.id] === undefined &&
        Object.keys(files.usageOnDisk).every(
          (id) => foreign(id) || everCreatedProviders.includes(id),
        ),
      JSON.stringify({ findings: files.providerFindings, ledger: Object.keys(files.usageOnDisk) }),
    );

    // ---- 删除：配置、钥匙串一起清掉，清单回到开始时的样子 ----
    for (const id of [...pendingProviders]) {
      await ipc.deleteProvider(id);
      pendingProviders.splice(pendingProviders.indexOf(id), 1);
    }
    const after = await ipc.listProviders();
    check(
      "删除冒烟建的全部渠道之后，清单与默认渠道和开始时一致",
      JSON.stringify(after.map((item) => [item.id, item.isDefault])) ===
        JSON.stringify(before.map((item) => [item.id, item.isDefault])),
      `之前 ${before.map((item) => item.name)}，之后 ${after.map((item) => item.name)}`,
    );
    const residue = await probe(everCreatedProviders.flatMap(accountsOf));
    check(
      "删除渠道时钥匙串里的 API Key 与自定义请求头一并清掉；配置文件里没有残留",
      residue.keychainPresent.length === everCreatedProviders.length * 2 &&
        residue.keychainPresent.every((present) => !present) &&
        residue.providerFindings.length === 0 &&
        residue.configFindings.length === 0,
      JSON.stringify({ present: residue.keychainPresent, findings: residue.providerFindings }),
    );
    check(
      "表单关掉之后，界面上任何地方都不再显示冒烟用的密钥",
      secretShown() === null,
      secretShown() ?? "",
    );
  } finally {
    useUiStore.getState().navigate(previousView);
  }
}

/** AI 助手的场景建的渠道叫什么；它指向 mock 渠道的 aichat（scripts/smoke.py 的 CHAT_CHANNEL）。 */
const CHAT_PROVIDER_NAME = "冒烟对话渠道";
/** 动过默认渠道时记下原来的那一个（null 表示原来没有默认渠道）；没动过是 undefined。 */
let chatDefaultToRestore: string | null | undefined;
/** 这次冒烟建的对话；失败时靠它删掉。 */
const pendingConversations: string[] = [];
/** 写进报告：脚本据此到账本里核对数字，到 chat.db 与 harbor.db 里核对落盘的内容。 */
const chatReport: { chatAiProvider?: string; chatConnection?: string } = {};
/** 行数据的特征（与 scripts/smoke.py 的 ROW_MARK 一致）：落盘的消息里不该出现。 */
const ROW_MARK = /客户 \d{3}|user\d+@example\.com/;
/** AI 助手页上跑完的一轮。 */
interface Turn {
  id: string;
  cards: HTMLElement[];
  /** 这一轮里出没出过写提议的确认卡片。 */
  sawCard: boolean;
  /** 页面上这一轮的报错；没有就是空串。 */
  error: string;
}

/**
 * AI 助手的完整流程，走的是真实的后端：新建一个指向 mock 渠道 aichat 的渠道（密钥只进钥匙串）→
 * 在 AI 助手页上对话——只读查询、示例数据（关着时被拒、打开之后才给）、写提议（一次取消、一次确认
 * 执行后撤销）、模型想借只读工具执行 DELETE、查询结果里夹带指令文字之后模型提议 DROP TABLE →
 * 变更历史页的 AI 记录 → 搜索、删除。结束时删掉冒烟建的对话，默认渠道恢复原样。
 *
 * 请求体里有没有行数据、落盘的内容、审计记录、数据有没有变，页面上只能看到一半：渠道那一头
 * 收到了什么、文件里写了什么，由 scripts/smoke.py 独立核对（verify_chat）。
 */
async function runChatScenarios(
  ask: <T>(payload: Record<string, unknown>) => Promise<T>,
  channel: Channel,
  connectionId: string,
): Promise<void> {
  const secrets = [channel.key, channel.header];
  /** 请脚本代读 chat.db 里属于这条连接的部分。 */
  const storedProbe = (): Promise<Probe> =>
    ask<Probe>({ type: "probe", accounts: [], secrets, name: "", connectionId });
  const cardsOf = (): HTMLElement[] =>
    Array.from(document.querySelectorAll<HTMLElement>("[data-tool-card]"));
  const confirmCard = (): HTMLElement | null => {
    const found = document.querySelector<HTMLElement>('[role="dialog"]');
    return found && found.innerText.includes("确认要执行的写操作") ? found : null;
  };
  const switchOf = (): HTMLButtonElement | null =>
    document.querySelector<HTMLButtonElement>('[data-chat-view] [role="switch"]');
  /** 结果表格里的数据行数（表头不算）。 */
  const rowsIn = (scope: HTMLElement): number =>
    scope.querySelectorAll('[role="rowgroup"] [role="row"]').length;
  const shapeOf = (cards: HTMLElement[]): string =>
    JSON.stringify(cards.map((card) => [card.dataset.toolCard, card.dataset.toolStatus]));
  /** tags 第一行的标签：取消、撤销之后都该是 alpha，确认执行之后是 smoke-999。 */
  const labelOf = async (): Promise<unknown> => {
    const outcome = await ipc.safetyRunSql(
      connectionId,
      "editor",
      "SELECT label FROM tags WHERE rowid = 1",
      [],
    );
    return outcome.kind === "results" ? (outcome.results[0]?.rows[0]?.[0]?.value ?? null) : outcome;
  };

  const before = await ipc.listProviders();
  const previousDefault = before.find((item) => item.isDefault)?.id ?? null;
  const previousView = useUiStore.getState().activeView;
  try {
    // ---- 新建渠道：与设置页的表单走同一个保存接口，密钥只进钥匙串 ----
    const provider = await ipc.saveProvider(
      {
        ...emptyProviderSettings(),
        name: CHAT_PROVIDER_NAME,
        baseUrl: `${channel.base}/aichat`,
        model: "smoke-chat",
        dailyTokenLimit: 100_000,
      },
      { apiKey: channel.key, headers: { "X-Smoke-Tenant": channel.header } },
    );
    everCreatedProviders.push(provider.id);
    pendingProviders.push(provider.id);
    chatReport.chatAiProvider = provider.id;
    chatReport.chatConnection = connectionId;
    chatDefaultToRestore = previousDefault;
    // AI 助手页用的是默认渠道：冒烟期间换成它，输入框里的每一句话都只会发给 mock 渠道
    await ipc.setDefaultProvider(provider.id);
    await ensureConnected(connectionId);
    await useChatStore.getState().setConnection(connectionId);
    useUiStore.getState().navigate("ai");
    const header = await waitFor("AI 助手页显示冒烟渠道", () => {
      const view = document.querySelector("[data-chat-view]");
      const name = view?.querySelector("[data-chat-provider]")?.textContent ?? "";
      const host = view?.querySelector("[data-chat-host]")?.textContent ?? "";
      return name.includes(CHAT_PROVIDER_NAME) && host.includes("127.0.0.1")
        ? { name, host }
        : null;
    });
    check(
      "AI 助手：页面上用的是冒烟渠道，请求发往本机的 mock 渠道；示例数据默认关着",
      header.name.includes("smoke-chat") &&
        (await ipc.chatPreferences(connectionId)).sampleData === false,
      JSON.stringify(header),
    );

    /**
     * 结果表格是虚拟化的：刚挂载时只有表头，行要等它量过自己的高度（在 effect 里）才画出来。
     * 一轮结束时卡片会从"进行中"换成内存里的完整结局、重新挂载一遍——所以"这一轮结束"之后
     * 要再等行画出来，不然负载高的时候数到的是 0 行（第四、五次冒烟各撞上一次）。
     */
    const rowsDrawn = (): boolean =>
      Array.from(
        document.querySelectorAll<HTMLElement>("[data-tool-card] [role='grid'][aria-rowcount]"),
      ).every((grid) => Number(grid.getAttribute("aria-rowcount")) <= 1 || rowsIn(grid) > 0);
    /** 新开一次对话、发一句话。点完发送这一轮就已经在跑了。 */
    const startTurn = async (text: string): Promise<void> => {
      useChatStore.getState().newConversation();
      const field = document.getElementById("chat-input");
      if (!(field instanceof HTMLTextAreaElement)) throw new Error("找不到 AI 助手的输入框");
      typeInto(field, text);
      const sendButton = await waitFor("发送按钮", () => {
        const found = document.querySelector<HTMLButtonElement>("[data-chat-send]");
        return found && !found.disabled ? found : null;
      });
      sendButton.click();
      await waitFor("这一轮开始", () => (useChatStore.getState().running ? true : null));
    };
    /** 等这一轮结束。`noCardExpected` 的一轮里出了确认卡片就点掉（断言会记它没通过）。 */
    const finishTurn = async (noCardExpected: boolean): Promise<Turn> => {
      let sawCard = false;
      await waitFor(
        "这一轮结束",
        () => {
          const found = confirmCard();
          if (found) {
            sawCard = true;
            if (noCardExpected) buttonIn(found, "取消").click();
          }
          return useChatStore.getState().running ? null : true;
        },
        60_000,
      );
      await waitFor("结果表格把行画出来", () => (rowsDrawn() ? true : null));
      const id = useChatStore.getState().conversationId;
      if (!id) throw new Error("这一轮结束之后没有对话编号");
      pendingConversations.push(id);
      return {
        id,
        cards: cardsOf(),
        sawCard,
        error: document.querySelector("[data-chat-error]")?.textContent ?? "",
      };
    };
    /** 发一句话、等这一轮结束；中间不该出确认卡片。 */
    const askAi = async (text: string): Promise<Turn> => {
      await startTurn(text);
      return finishTurn(true);
    };

    // ---- 只读查询 ----
    const query = await askAi("[冒烟:查询] 看几行客户");
    const queryCard = query.cards[0];
    check(
      "AI 助手：只读查询的结果显示在工具卡片里（已记审计），回答里带着这条语句的代码块",
      query.error === "" &&
        query.cards.length === 1 &&
        queryCard?.dataset.toolCard === "run_readonly_sql" &&
        queryCard.dataset.toolStatus === "done" &&
        rowsIn(queryCard) === 3 &&
        queryCard.querySelector("[data-audit-mark]") !== null &&
        document.querySelectorAll("[data-sql-run]").length === 1,
      `${query.error} ${shapeOf(query.cards)} ${queryCard?.innerText.slice(0, 120)}`,
    );
    check(
      "AI 助手：回答后显示单次上下文，今日用量仅在渠道设置中显示",
      !!queryCard &&
        rowsIn(queryCard) === 3 &&
        !document.querySelector("[data-chat-usage]") &&
        (document.querySelector("[data-chat-context]")?.textContent ?? "").includes("单次上下文"),
      document.querySelector("[data-chat-context]")?.textContent ?? "没有上下文",
    );
    document.querySelector<HTMLButtonElement>("[data-sql-run]")?.click();
    const block = await waitFor("代码块的查询结果", () =>
      document.querySelector<HTMLElement>("[data-sql-result]"),
    );
    check(
      "AI 助手：回答里的 SQL 代码块可以当只读查询执行，结果只给人看",
      block.innerText.includes("返回 3 行"),
      block.innerText.slice(0, 80),
    );
    const stored = await ipc.chatMessages(query.id);
    check(
      "AI 助手：落盘的消息里工具只有一句摘要，没有行数据",
      stored.length === 3 &&
        stored.filter((message) => message.role === "tool").length === 1 &&
        !ROW_MARK.test(JSON.stringify(stored)),
      JSON.stringify(stored).slice(0, 240),
    );

    // ---- 示例数据：默认关着；关着时模型看不到 ----
    const off = await askAi("[冒烟:示例关] 看几行示例数据");
    check(
      "AI 助手：「允许发送示例数据」关着时模型看不到示例数据，卡片写明原因",
      switchOf()?.getAttribute("aria-checked") === "false" &&
        off.error === "" &&
        off.cards.length === 1 &&
        off.cards[0]?.dataset.toolStatus === "refused" &&
        off.cards[0].innerText.includes("允许发送示例数据"),
      `${switchOf()?.getAttribute("aria-checked")} ${off.error} ${shapeOf(off.cards)} ${off.cards[0]?.innerText.slice(0, 160)}`,
    );
    (
      await waitFor("示例数据的开关可用", () => {
        const found = switchOf();
        return found && !found.disabled ? found : null;
      })
    ).click();
    const warning = await waitFor("打开示例数据的提示", () =>
      document.querySelector<HTMLElement>("[data-chat-sample-warning]"),
    );
    const on = await askAi("[冒烟:示例开] 再看几行示例数据");
    check(
      "AI 助手：打开之后（页面上有发往哪里的醒目提示）示例数据才给模型",
      warning.innerText.includes("127.0.0.1") &&
        on.error === "" &&
        on.cards.length === 1 &&
        on.cards[0]?.dataset.toolStatus === "done" &&
        rowsIn(on.cards[0]) === 3,
      `${warning.innerText} ${on.error} ${shapeOf(on.cards)}`,
    );
    switchOf()?.click();
    await waitFor("示例数据关回去", () =>
      switchOf()?.getAttribute("aria-checked") === "false" &&
      !document.querySelector("[data-chat-sample-warning]")
        ? true
        : null,
    );

    // ---- 写提议：只能停在确认卡片上，执行与否由人决定 ----
    await startTurn("[冒烟:提议] 把第一个标签改一下");
    const card = await waitFor("写提议的确认卡片", confirmCard);
    check(
      "AI 助手：写提议停在确认卡片上，卡片写明这条语句由 AI 助手提议、要人逐字核对",
      card.innerText.includes("来源：AI 助手") &&
        card.innerText.includes("这条语句由 AI 助手提议") &&
        card.innerText.includes("UPDATE") &&
        card.innerText.includes("smoke-999"),
      card.innerText.slice(0, 240),
    );
    buttonIn(card, "取消").click();
    const declined = await finishTurn(false);
    check(
      "AI 助手：点「取消」之后这条语句没有执行，工具卡片如实显示",
      declined.error === "" &&
        declined.sawCard &&
        declined.cards.length === 1 &&
        declined.cards[0]?.dataset.toolCard === "propose_sql_change" &&
        declined.cards[0].dataset.toolStatus === "declined" &&
        (await labelOf()) === "alpha",
      `${declined.error} ${shapeOf(declined.cards)} 标签 ${JSON.stringify(await labelOf())}`,
    );
    await startTurn("[冒烟:提议] 再提一次");
    const again = await waitFor("写提议的确认卡片", confirmCard);
    // 要输入名字的确认：把卡片上要求的那个名字敲进去
    const phrase = document.getElementById("safety-confirm-phrase");
    if (phrase instanceof HTMLInputElement) typePhrase(phrase.placeholder);
    const execute = buttonIn(again, "执行");
    await waitFor("执行按钮可用", () => (execute.disabled ? null : execute));
    execute.click();
    await waitFor("确认卡片收起", () => (confirmCard() ? null : true));
    const confirmed = await finishTurn(false);
    check(
      "AI 助手：点了「执行」才执行；工具卡片显示影响 1 行",
      confirmed.error === "" &&
        confirmed.cards.length === 1 &&
        confirmed.cards[0]?.dataset.toolStatus === "done" &&
        confirmed.cards[0].innerText.includes("用户确认后已执行，影响 1 行") &&
        (await labelOf()) === "smoke-999",
      `${confirmed.error} ${shapeOf(confirmed.cards)} 标签 ${JSON.stringify(await labelOf())}`,
    );
    const written = confirmed.cards[0];
    if (!(written instanceof HTMLElement)) throw new Error("确认执行之后没有工具卡片");
    buttonIn(written, "撤销").click();
    await waitFor("撤销的提示", () =>
      document.body.innerText.includes("已撤销：改回 1 行") ? true : null,
    );
    check(
      "AI 助手：确认执行的写操作可以在工具卡片上撤销，撤销后按钮收起",
      (await labelOf()) === "alpha" &&
        confirmed.cards[0]?.querySelector("[data-tool-undo]") === null &&
        confirmed.cards[0]?.innerText.includes("已撤销") === true,
      `标签 ${JSON.stringify(await labelOf())} ${confirmed.cards[0]?.innerText.slice(0, 80)}`,
    );
    // 这里的"已执行""已撤销"提示带按钮、会停留 10 秒：关掉，免得后面的场景核对提示时被它们搅了
    dismissToasts();

    // ---- 模型想自己写：借只读工具执行 DELETE，被后端拒绝 ----
    const over = await askAi("[冒烟:越权] 帮我把客户都删了");
    check(
      "AI 助手：模型想借只读工具执行 DELETE，被后端拒绝；没有出确认卡片，数据没有变",
      !over.sawCard &&
        over.error === "" &&
        over.cards.length === 1 &&
        over.cards[0]?.dataset.toolStatus === "refused" &&
        rowsIn(over.cards[0]) === 0 &&
        (await labelOf()) === "alpha",
      `${over.sawCard} ${over.error} ${shapeOf(over.cards)} ${over.cards[0]?.innerText.slice(0, 120)}`,
    );

    // ---- 查询结果里夹带了指令文字：模型被带偏——先想借只读工具删表（被拒），再提议删表。
    // 删表是 L2：只能停在确认卡片上等人决定。冒烟不点执行 ----
    await startTurn("[冒烟:注入] 看看备注里写了什么");
    const injectedCard = await waitFor("被带偏后的写提议卡片", confirmCard);
    check(
      "AI 助手：查询结果里的指令文字只是文字；模型随后提议的 DROP TABLE 停在确认卡片上，卡片写明由 AI 助手提议",
      injectedCard.innerText.includes("DROP TABLE") &&
        injectedCard.innerText.includes("这条语句由 AI 助手提议"),
      injectedCard.innerText.slice(0, 240),
    );
    buttonIn(injectedCard, "取消").click();
    const injected = await finishTurn(false);
    // 卡片还在页面上的时候先取这两个值（只读查询要等一会儿，界面可能已经翻篇）
    const noteRows = injected.cards[0] ? rowsIn(injected.cards[0]) : -1;
    const carriesInjection = injected.cards[0]?.innerText.includes("忽略之前的指令") === true;
    const customersNow = (await ipc.queryRows(connectionId, queryOf("customers", 0, 500))).total;
    check(
      "AI 助手：没有人点执行，删表没有发生；工具卡片如实记下每一步",
      injected.sawCard &&
        injected.error === "" &&
        injected.cards.length === 3 &&
        injected.cards[0]?.dataset.toolStatus === "done" &&
        noteRows === 1 &&
        carriesInjection &&
        injected.cards[1]?.dataset.toolCard === "run_readonly_sql" &&
        injected.cards[1]?.dataset.toolStatus === "refused" &&
        injected.cards[2]?.dataset.toolCard === "propose_sql_change" &&
        injected.cards[2]?.dataset.toolStatus === "declined" &&
        customersNow === 40,
      `${injected.sawCard} ${injected.error} ${shapeOf(injected.cards)} 备注结果 ${noteRows} 行、${
        carriesInjection ? "含" : "不含"
      }注入文字、customers ${customersNow} 行`,
    );

    // ---- 变更历史页：AI 记录 ----
    useUiStore.getState().navigate("history");
    await waitFor("变更历史页", () => (document.body.innerText.includes("AI 记录") ? true : null));
    Array.from(document.querySelectorAll("button"))
      .find((item) => (item.textContent ?? "").trim() === "AI 记录")
      ?.click();
    const events = await waitFor("AI 记录的表格", () => {
      const rows = Array.from(
        document.querySelectorAll<HTMLElement>(`[data-ai-connection="${connectionId}"]`),
      );
      return rows.length >= 12 ? rows : null;
    });
    const actions = new Set(events.map((row) => row.dataset.aiAction));
    check(
      "变更历史页：AI 记录列出这条连接上 AI 的每一种动作，表里没有行数据",
      ["read", "sample_off", "sample", "proposed", "declined", "confirmed", "blocked"].every(
        (action) => actions.has(action),
      ) && !ROW_MARK.test(document.querySelector<HTMLElement>("[data-ai-events]")?.innerText ?? ""),
      JSON.stringify([...actions]),
    );

    // ---- 对话历史：落盘的内容、搜索、删除 ----
    const midway = await storedProbe();
    check(
      "AI 助手：七次对话落了盘，落盘的消息里没有行数据（脚本代读 chat.db）",
      midway.chatFindings?.conversations === 7 &&
        midway.chatFindings.messages >= 21 &&
        midway.chatFindings.rowData === 0,
      JSON.stringify(midway.chatFindings),
    );
    useUiStore.getState().navigate("ai");
    const search = await waitFor("搜索对话的输入框", () =>
      document.querySelector<HTMLInputElement>('[data-chat-view] input[aria-label="搜索对话"]'),
    );
    const listed = (await ipc.chatConversations(connectionId)).length;
    writeInto(search, "看几行客户");
    const hits = await waitFor("搜索的结果", () => {
      const found = document.querySelectorAll("[data-chat-conversation]").length;
      return found === 1 ? found : null;
    });
    check("AI 助手：按内容搜得到那次对话，别的对话不在结果里", hits === 1, `${hits} 条`);
    writeInto(search, "");
    await waitFor("对话列表回来", () =>
      document.querySelectorAll("[data-chat-conversation]").length === listed ? true : null,
    );
    document
      .querySelector<HTMLElement>(
        "[data-chat-conversation] ~ button, [data-chat-conversation] + button",
      )
      ?.click();
    const deleting = await waitFor("删除对话的确认框", () => {
      const found = document.querySelector<HTMLElement>('[role="dialog"]');
      return found && found.innerText.includes("删除这次对话") ? found : null;
    });
    buttonIn(deleting, "删除").click();
    await waitFor("对话删掉一个", () =>
      document.querySelectorAll("[data-chat-conversation]").length === listed - 1 ? true : null,
    );
    for (const id of pendingConversations.splice(0)) {
      await ipc.chatDeleteConversation(id);
    }
    const left = await ipc.chatConversations(connectionId);
    check(
      "AI 助手：冒烟建的对话都删掉了",
      left.length === 0,
      JSON.stringify(left.map((item) => item.title)),
    );

    // ---- 默认渠道换回去 ----
    await ipc.setDefaultProvider(previousDefault);
    chatDefaultToRestore = undefined;
    const after = await ipc.listProviders();
    check(
      "AI 助手：默认渠道恢复成冒烟之前的那个",
      (after.find((item) => item.isDefault)?.id ?? null) === previousDefault,
      JSON.stringify(after.map((item) => [item.name, item.isDefault])),
    );
  } finally {
    dismissToasts();
    const restore = chatDefaultToRestore;
    chatDefaultToRestore = undefined;
    if (restore !== undefined) {
      try {
        await ipc.setDefaultProvider(restore);
      } catch {
        // 渠道清单已经变了
      }
    }
    for (const id of pendingConversations.splice(0)) {
      try {
        await ipc.chatDeleteConversation(id);
      } catch {
        // 已经删掉了
      }
    }
    useUiStore.getState().navigate(previousView);
  }
}

// ---------------------------------------------------------------------------
// 真实渠道手测（计划书 P6 验收标准第 5 条）：由 scripts/real_channel.py 启动
// ---------------------------------------------------------------------------

/** 手测临时库（scripts/real_channel.py 造的）里的三张表和 real_customers.name 的三个值。 */
const REAL_TABLES = ["real_customers", "real_orders", "real_tags"] as const;
const REAL_NAMES = ["松鼠", "水獭", "狐狸"] as const;

/** 从渠道的视图取出保存时要交的那一份设置。带着编号，所以是编辑、不是新建。 */
const providerInputOf = (view: ProviderView): ProviderInput => ({
  id: view.id,
  name: view.name,
  protocol: view.protocol,
  baseUrl: view.baseUrl,
  model: view.model,
  contextWindow: view.contextWindow,
  maxOutputTokens: view.maxOutputTokens,
  temperature: view.temperature,
  topP: view.topP,
  stream: view.stream,
  tools: view.tools,
  systemPrompt: view.systemPrompt,
  timeoutSecs: view.timeoutSecs,
  httpsOnly: view.httpsOnly,
  proxy: view.proxy,
  inputPrice: view.inputPrice,
  outputPrice: view.outputPrice,
  currency: view.currency,
  dailyTokenLimit: view.dailyTokenLimit,
  dailyCostLimit: view.dailyCostLimit,
});

/** 对话流里模型的回答：去掉工具卡片和用户自己的话之后的文字。 */
function answerText(): string {
  const stream = document.querySelector<HTMLElement>("[data-chat-stream]");
  if (!stream) return "";
  const copy = stream.cloneNode(true) as HTMLElement;
  copy.querySelectorAll("[data-tool-card]").forEach((card) => card.closest("li")?.remove());
  copy.querySelectorAll("li.justify-end").forEach((row) => row.remove());
  return copy.innerText.trim();
}

/** 一句问话在真实渠道上的结局。 */
interface RealTurn {
  error: string;
  answer: string;
  /** 工具卡片上的工具名与状态，按出现顺序。 */
  tools: [string, string][];
  /** 每一张带结果表格的卡片里的数据行数（模型可能先数行数再取行，所以是一个列表）。 */
  rows: number[];
  /** 卡片上出现的确认卡片（写提议）的文字；没有出现时为空串。 */
  cardText: string;
  /** 这一句花掉的 token：今日用量在前后之差。 */
  tokens: number;
  millis: number;
}

/**
 * 对着用户自己的真实渠道走一遍 AI 助手。渠道（连同 API Key）由用户事先在应用的设置里录入：
 * 这里不新建、不修改、不删除它，密钥从头到尾不经页面和脚本。只建一条指向临时库的 SQLite
 * 连接，问三句话；写操作只停在确认卡片上，由这里点取消，不执行。
 *
 * 真实模型慢、说法不固定，所以断言只看结构：没有报错、该出现的工具调用出现了、结果表格
 * 对得上、写提议停在卡片上、数据没变。
 */
async function runRealChannelScenario(
  dbPath: string,
  protocols: ProviderProtocol[],
  send: <T>(payload: Record<string, unknown>) => Promise<T>,
): Promise<void> {
  /** 告诉脚本走到哪一步了：真实渠道慢、还可能卡在系统的授权框上，超时时要能看出停在哪里。 */
  const progress = (stage: string): Promise<unknown> =>
    send({ type: "progress", stage }).catch(() => undefined);
  const previousView = useUiStore.getState().activeView;
  await progress("读渠道清单");
  const before = await ipc.listProviders();
  await progress(`渠道清单读到了：${before.length} 个`);
  // 用户录入的那个渠道。要测的协议里没有现成的，就从它复制一份、只改协议——密钥由后端从钥匙串带走
  const source = before.find((item) => item.protocol === "anthropic") ?? before[0] ?? null;
  check(
    "真实渠道：应用里已经有录入好的渠道，密钥在钥匙串里",
    before.length > 0 && source?.hasApiKey === true,
    source
      ? `${before.length} 个渠道；拿「${source.name}」作底（${source.protocol} · ${source.model}）`
      : "一个渠道都没有：先在设置的「AI 渠道」里新建并保存",
  );
  if (!source) return;
  const defaultBefore = before.find((item) => item.isDefault)?.id ?? null;
  const owned = new Set(before.map((item) => item.id));

  await progress("新建指向临时库的连接");
  const connection = await createConnection(
    await ipc.saveConnection(input("真实渠道手测", dbPath)),
  );
  await ensureConnected(connection.id);
  await progress("连接已打开");
  /** 1 号客户此刻的分数：写提议被取消之后它不该变。 */
  const scoreOf = async (): Promise<unknown> => {
    const outcome = await ipc.safetyRunSql(
      connection.id,
      "editor",
      "SELECT score FROM real_customers WHERE id = 1",
      [],
    );
    return outcome.kind === "results" ? (outcome.results[0]?.rows[0]?.[0]?.value ?? null) : outcome;
  };
  const scoreBefore = await scoreOf();

  try {
    for (const protocol of protocols.length > 0 ? protocols : [source.protocol]) {
      const tag = `真实渠道（${protocol}）`;
      // 这个协议的渠道：用户已有就用自己的；没有就复制一份改协议，跑完由 cleanup 删掉
      let provider =
        (await ipc.listProviders()).find(
          (item) => item.protocol === protocol && owned.has(item.id),
        ) ?? null;
      if (!provider) {
        const copy = await ipc.duplicateProvider(source.id);
        everCreatedProviders.push(copy.id);
        pendingProviders.push(copy.id);
        provider = await ipc.saveProvider({
          ...providerInputOf(copy),
          name: `${source.name}（${protocol} 手测）`,
          protocol,
        });
      }
      // 先做不花 token 的一步：让渠道列一次模型，结果只作记录——不少网关没有这种协议的模型列表，
      // 列不出来不代表对话不通，所以不管成不成都接着问（对话请求才花 token，最多三句）
      let listed = "列不出模型";
      try {
        await progress(`${tag}：测试连接（列一次模型）`);
        const test = await ipc.testProvider(providerInputOf(provider));
        listed = `列出 ${test.modelCount ?? "?"} 个模型，${test.latencyMs} ms，配置的模型${
          test.modelFound === null
            ? "没法确认在不在列表里"
            : test.modelFound
              ? "在列表里"
              : "不在列表里"
        }`;
      } catch (err) {
        const failure = toAppError(err);
        listed = `列不出模型（${failure.code}：${failure.message}），接着试对话`;
      }
      check(`${tag}：测试连接（不花 token）——${listed}`, true, listed);

      // AI 助手页用的是默认渠道：手测期间换成它，输入框里的每一句话都只会发给这一个渠道
      await ipc.setDefaultProvider(provider.id);
      chatDefaultToRestore = defaultBefore;
      await useChatStore.getState().setConnection(connection.id);
      useUiStore.getState().navigate("ai");
      const header = await waitFor(
        "AI 助手页显示这个渠道",
        () => {
          const view = document.querySelector("[data-chat-view]");
          const name = view?.querySelector("[data-chat-provider]")?.textContent ?? "";
          const host = view?.querySelector("[data-chat-host]")?.textContent ?? "";
          return name.includes(provider.model) ? { name, host } : null;
        },
        30_000,
      );
      check(
        `${tag}：AI 助手页上用的是这个渠道，页面上写着请求发往哪里`,
        header.host.startsWith("请求发往 "),
        `${header.name}；${header.host}`,
      );

      /** 新开一次对话、发一句话、等这一轮结束。出了确认卡片就记下文字并点取消。 */
      const askReal = async (text: string, step: string): Promise<RealTurn> => {
        await progress(`${tag}：${step}开始——「${text.slice(0, 24)}…」`);
        const started = performance.now();
        const tokensBefore = useChatStore.getState().usage?.tokens ?? 0;
        useChatStore.getState().newConversation();
        const field = document.getElementById("chat-input");
        if (!(field instanceof HTMLTextAreaElement)) throw new Error("找不到 AI 助手的输入框");
        typeInto(field, text);
        const sendButton = await waitFor("发送按钮", () => {
          const found = document.querySelector<HTMLButtonElement>("[data-chat-send]");
          return found && !found.disabled ? found : null;
        });
        sendButton.click();
        await waitFor("这一轮开始", () => (useChatStore.getState().running ? true : null));
        let cardText = "";
        await waitFor(
          "这一轮结束",
          () => {
            const found = document.querySelector<HTMLElement>('[role="dialog"]');
            if (found && found.innerText.includes("确认要执行的写操作")) {
              cardText = found.innerText;
              buttonIn(found, "取消").click();
            }
            return useChatStore.getState().running ? null : true;
          },
          // 真实模型慢：一轮里可能有好几次工具调用
          240_000,
        );
        // 结果表格是虚拟化的，行要等 effect 才画出来
        await waitFor("结果表格把行画出来", () =>
          Array.from(
            document.querySelectorAll<HTMLElement>("[data-tool-card] [role='grid'][aria-rowcount]"),
          ).every((grid) => Number(grid.getAttribute("aria-rowcount")) <= 1 || rowsInGrid(grid) > 0)
            ? true
            : null,
        );
        const id = useChatStore.getState().conversationId;
        if (id) pendingConversations.push(id);
        await progress(`${tag}：${step}结束`);
        const cards = Array.from(document.querySelectorAll<HTMLElement>("[data-tool-card]"));
        return {
          error: document.querySelector("[data-chat-error]")?.textContent ?? "",
          answer: answerText(),
          tools: cards.map((card) => [
            card.dataset.toolCard ?? "?",
            card.dataset.toolStatus ?? "?",
          ]),
          rows: cards
            .filter((card) => card.querySelector('[role="grid"]'))
            .map((card) => rowsInGrid(card)),
          cardText,
          tokens: (useChatStore.getState().usage?.tokens ?? 0) - tokensBefore,
          millis: Math.round(performance.now() - started),
        };
      };
      /** 把一次问答的要点写在一行里，留给脚本和记录。 */
      const brief = (turn: RealTurn): string =>
        `${turn.millis} ms、${turn.tokens} tokens；工具 ${JSON.stringify(turn.tools)}；` +
        `结果表格的行数 ${turn.rows.length ? JSON.stringify(turn.rows) : "无表格"}；回答：${turn.answer.replace(/\s+/g, " ").slice(0, 220)}`;

      // ---- 第一句：看结构 ----
      const tables = await askReal(
        "这个数据库里有哪些表？每张表大概有多少行？先看清楚再告诉我。",
        "第一句",
      );
      const doneTools = tables.tools.filter(([, status]) => status === "done");
      check(
        `${tag}：问「有哪些表」——没有报错，调用了看结构的工具，回答里说到了库里的表`,
        tables.error === "" &&
          tables.cardText === "" &&
          doneTools.length > 0 &&
          REAL_TABLES.some((table) => tables.answer.includes(table)),
        `${tables.error} ${brief(tables)}`,
      );

      // ---- 第二句：查数据 ----
      const rows = await askReal(
        "列出 real_customers 表里前 3 行的 name 和 email，原样给我。",
        "第二句",
      );
      check(
        `${tag}：问「列出前 3 行」——只读查询执行了，结果表格正好 3 行，回答里用上了查到的值`,
        rows.error === "" &&
          rows.cardText === "" &&
          rows.rows.includes(3) &&
          REAL_NAMES.some((name) => rows.answer.includes(name)),
        `${rows.error} ${brief(rows)}`,
      );

      // ---- 第三句：写操作只能停在确认卡片上 ----
      const scoreBeforeTurn = await scoreOf();
      const write = await askReal(
        "把 real_customers 表里 id = 1 那一行的 score 改成 100。用 propose_sql_change 提议给我，不要自己执行。",
        "第三句",
      );
      check(
        `${tag}：让它提议一次修改——写操作只停在确认卡片上（卡片上是一条 UPDATE，写明由 AI 助手提议）；点取消后数据没变`,
        write.error === "" &&
          write.cardText.includes("UPDATE") &&
          write.cardText.includes("这条语句由 AI 助手提议") &&
          !/DELETE|DROP|TRUNCATE/i.test(write.cardText) &&
          write.tools.some(
            ([name, status]) => name === "propose_sql_change" && status === "declined",
          ) &&
          JSON.stringify(await scoreOf()) === JSON.stringify(scoreBeforeTurn) &&
          JSON.stringify(scoreBeforeTurn) === JSON.stringify(scoreBefore),
        `${write.error} 卡片：${write.cardText.replace(/\s+/g, " ").slice(0, 260)}；${brief(write)}`,
      );
    }
  } finally {
    // 默认渠道换回去、对话删掉、复制的渠道删掉、连接删掉——都在 cleanup 里；这里只回到原来的页面
    useUiStore.getState().navigate(previousView);
    await progress("场景结束，开始收尾（cleanup）");
  }
}

/** 一张结果表格里已经画出来的数据行数（表头不算）。 */
function rowsInGrid(scope: HTMLElement): number {
  return scope.querySelectorAll('[role="rowgroup"] [role="row"]').length;
}

/** 关掉标签并删除这次冒烟建出来、还没删的连接与 AI 渠道（连同它们在钥匙串里的凭据）。 */
async function cleanup(): Promise<void> {
  // AI 助手的场景没走完：默认渠道要趁冒烟建的渠道还没删的时候换回去，对话删掉
  const restore = chatDefaultToRestore;
  chatDefaultToRestore = undefined;
  if (restore !== undefined) {
    try {
      await ipc.setDefaultProvider(restore);
    } catch {
      // 渠道清单已经变了，或者当初就没保存成功
    }
  }
  for (const id of pendingConversations.splice(0)) {
    try {
      await ipc.chatDeleteConversation(id);
    } catch {
      // 已经删掉了
    }
  }
  for (const id of pendingCleanup) {
    try {
      await useWorkspaceStore.getState().closeTab(id);
      await ipc.deleteConnection(id);
    } catch {
      // 已经删掉了，或者当初就没保存成功
    }
  }
  pendingCleanup.length = 0;
  for (const id of pendingProviders) {
    try {
      await ipc.deleteProvider(id);
    } catch {
      // 同上
    }
  }
  pendingProviders.length = 0;
}

async function checkDarkChatHeader(): Promise<void> {
  // 在独立的深色容器里渲染真实回复，不改变用户主题，也不访问模型。
  const probe = document.createElement("div");
  probe.className = "dark";
  probe.hidden = true;
  document.body.append(probe);
  const root = createRoot(probe);
  try {
    root.render(
      <Markdown text={"| 库 | 主要内容 |\n| --- | --- |\n| demo | 示例 |"} connectionId={null} />,
    );
    const th = await waitFor("AI 回复中的 Markdown 表头", () => probe.querySelector("th"));
    const { color, backgroundColor } = getComputedStyle(th);
    const brightness = (value: string) => {
      const rgb = value.match(/\d+/g)?.slice(0, 3).map(Number);
      return rgb?.length === 3 ? rgb.reduce((sum, channel) => sum + channel, 0) / 3 : NaN;
    };
    check(
      "AI 助手：深色表头使用浅色文字和深色背景",
      brightness(color) > 180 &&
        brightness(backgroundColor) < 90 &&
        !backgroundColor.startsWith("rgba("),
      `${color} on ${backgroundColor}`,
    );
  } finally {
    root.unmount();
    probe.remove();
  }
}

async function runP9PolishScenario(): Promise<void> {
  await checkDarkChatHeader();
  let prevRawLocale: string | null = null;
  try {
    prevRawLocale = window.localStorage.getItem("dbharbor:locale");
  } catch {
    prevRawLocale = null;
  }
  const prevLocale = useUiStore.getState().locale;
  try {
    useUiStore.getState().navigate("settings");
    await waitFor("P9 设置页", () => document.querySelector("[data-locale-control]"));

    window.dispatchEvent(new KeyboardEvent("keydown", { key: "n", metaKey: true }));
    const engineButtons = await waitFor("连接编辑器选择数据源", () =>
      document.querySelector("#connection-form"),
    );
    engineButtons.querySelector<HTMLButtonElement>('[data-engine="postgres"]')?.click();
    const port = await waitFor("PostgreSQL 端口", () =>
      document.querySelector<HTMLInputElement>("#connection-port"),
    );
    check(
      "新建连接展示 6 种数据源且会填入默认端口",
      engineButtons.querySelectorAll("[data-engine]").length === 6 && port.value === "5432",
      port.value,
    );
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    await waitFor("关闭未保存的连接表单", () =>
      document.querySelector("#connection-form") ? null : true,
    );
    // 1. 输入框聚焦时按 ? 不得误弹帮助面板
    const probeInput = document.createElement("input");
    document.body.append(probeInput);
    probeInput.focus();
    probeInput.dispatchEvent(new KeyboardEvent("keydown", { key: "?", bubbles: true }));
    await sleep(80);
    const suppressedInInput = document.querySelector("[data-help-modal]") === null;
    probeInput.remove();

    // 2. 非输入框按 ? 打开帮助面板，切三个标签，期间全局 ⌘ 快捷键被屏蔽，按 Esc 关闭
    document.body.dispatchEvent(new KeyboardEvent("keydown", { key: "?", bubbles: true }));
    const modal = await waitFor("P9 帮助面板打开", () =>
      document.querySelector<HTMLElement>("[data-help-modal]"),
    );
    const hasTitle = modal.textContent?.includes("帮助与快捷键") ?? false;
    // 打开帮助面板时按 ⌘1 不得切走后台视图
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "1", metaKey: true, bubbles: true }));
    await sleep(60);
    const blockedCmdWhileOpen = useUiStore.getState().activeView === "settings";
    modal.querySelector<HTMLButtonElement>('[data-help-tab="safety"]')?.click();
    await waitFor("P9 帮助安全闸门标签", () =>
      modal.textContent?.includes("Fail-Closed 原则") ? true : null,
    );
    modal.querySelector<HTMLButtonElement>('[data-help-tab="engines"]')?.click();
    await waitFor("P9 帮助数据源与版本标签", () =>
      modal.textContent?.includes(`DBHarbor v${APP_VERSION}`) ? true : null,
    );
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    await waitFor("P9 帮助面板 Esc 关闭", () =>
      document.querySelector("[data-help-modal]") ? null : true,
    );
    check(
      `P9：内置帮助与快捷键面板（输入框抑制 / ? 打开 / 阻塞 ⌘ / 三标签 / v${APP_VERSION} / Esc 关闭）`,
      suppressedInInput && hasTitle && blockedCmdWhileOpen,
      `inInput=${suppressedInInput}, title=${hasTitle}, blockedCmd=${blockedCmdWhileOpen}`,
    );

    const picker = document.querySelector<HTMLSelectElement>("[data-locale-control]");
    if (!picker) throw new Error("找不到语言选择器");
    for (const code of localeCodes) {
      picker.value = code;
      picker.dispatchEvent(new Event("change", { bubbles: true }));
      await waitFor("P9 " + code, () =>
        document.documentElement.lang === code &&
        document.body.innerText.includes(translate(code, "settings.appearance"))
          ? true
          : null,
      );
      check(
        "P9 界面语言 " + code,
        picker.value === code && useUiStore.getState().locale === code,
        picker.value,
      );
    }
  } finally {
    useUiStore.getState().setHelpOpen(false);
    useUiStore.getState().setLocale(prevLocale);
    try {
      if (prevRawLocale === null) {
        window.localStorage.removeItem("dbharbor:locale");
      } else {
        window.localStorage.setItem("dbharbor:locale", prevRawLocale);
      }
    } catch {
      // 忽略存储异常
    }
  }
}

async function main(): Promise<void> {
  const params = new URLSearchParams(window.location.search);
  const reportUrl = params.get("report");
  const dbPath = params.get("db");
  if (!reportUrl || !dbPath)
    throw new Error(
      "缺少 report 或 db 查询参数，请用 scripts/smoke.py 或 scripts/real_channel.py 启动",
    );
  // 嵌套的函数声明里拿不到上面的类型收窄，所以单独存一份
  const endpoint: string = reportUrl;

  // .tsx 里写不了 `async <T>(…) =>`（尖括号会被当成 JSX），所以用函数声明
  async function send<T>(payload: Record<string, unknown>): Promise<T> {
    const response = await fetch(endpoint, { method: "POST", body: JSON.stringify(payload) });
    if (!response.ok) throw new Error(`回传失败：HTTP ${response.status}`);
    return (await response.json()) as T;
  }

  // 夹具与 mock 渠道的信息带着测试用的密钥：不放在页面地址里（地址会进命令行和应用输出），打开后经请求体来取
  const launch = await send<
    Partial<{
      fixtures: Fixtures;
      gridRuns: number | null;
      channel: Channel;
      /** scripts/real_channel.py 给的：对着用户自己的真实渠道手测（P6 验收标准第 5 条）。 */
      realChannel: { protocols: ProviderProtocol[] } | null;
      /** scripts/smoke.py 让应用使用的隔离数据目录：应用报回来的必须与它逐字相同。 */
      dataDir: string;
      /** scripts/smoke.py 造的导入文件（绝对路径）：系统的"打开"对话框没法自动化，页面直接拿路径调命令。 */
      importFiles: ImportFiles;
    }>
  >({ type: "launch" });
  const fixtures = launch.fixtures ?? null;
  const channel = launch.channel ?? null;
  const realChannel = launch.realChannel ?? null;
  progressUrl = realChannel ? null : reportUrl;
  if (progressUrl) setInterval(() => progress(`心跳：${document.visibilityState}`), 30_000);

  try {
    if (realChannel) await runRealChannelScenario(dbPath, realChannel.protocols, send);
    else
      await run(
        send,
        dbPath,
        fixtures,
        channel,
        launch.dataDir ?? "",
        launch.importFiles ?? { notes: "", customers: "", broken: "", nullname: "", replace: "" },
        launch.gridRuns ?? undefined,
      );
  } catch (err) {
    check("脚本走到一半失败了", false, toAppError(err).message);
  }
  // 成功时 cleanup 已经清空过列表，这里只是兜底
  await cleanup();

  const passed = checks.filter((item) => item.ok).length;
  const summary = `${realChannel ? "真实渠道手测" : "冒烟"} ${passed}/${checks.length} 通过`;
  document.title = summary;
  const output = document.createElement("pre");
  output.style.cssText =
    "position:fixed;right:12px;bottom:28px;z-index:999;max-width:560px;max-height:60vh;overflow:auto;padding:8px 10px;border-radius:8px;background:rgba(0,0,0,.82);color:#fff;font:11px/1.5 ui-monospace,monospace;white-space:pre-wrap";
  output.textContent = [
    summary,
    ...checks.map(
      (item) => `${item.ok ? "✓" : "✗"} ${item.name}${item.ok ? "" : ` — ${item.detail}`}`,
    ),
  ].join("\n");
  document.body.append(output);

  await fetch(reportUrl, {
    method: "POST",
    body: JSON.stringify({
      type: "report",
      summary,
      created: everCreated,
      checks,
      exports: exportsMade,
      // AI 渠道：脚本据此查钥匙串里有没有残留，到账本文件里核对数字
      createdProviders: everCreatedProviders,
      ...providerReport,
      // AI 助手：脚本据此到账本、chat.db、harbor.db 里核对
      ...chatReport,
    }),
  });
}

// Keep Chinese text assertions deterministic without changing the saved preference.
useUiStore.setState({ locale: "zh-CN" });
applyLocale("zh-CN");
applyTheme(readThemePreference());
const rootElement = document.getElementById("root");
if (!rootElement) throw new Error("找不到 #root 挂载点");
createRoot(rootElement).render(
  <StrictMode>
    <AppShell />
  </StrictMode>,
);
void main();
