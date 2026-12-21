/**
 * 浏览器预览模式下 AI 渠道的后端替身。
 *
 * 规则照着 Rust 端的 ai 模块写：表单怎么校验、密钥的三种状态、测试连接分得清的几种结局、
 * 每日预算怎么把关。数据只存在内存里，刷新页面即复位；密钥同样不回传——视图里只有"有没有"。
 *
 * 预览里想看各种结局，靠地址的主机名：
 * `auth.example`（密钥不对）、`down.example`（连不上）、`slow.example`（超时）、
 * `nolist.example`（没有模型列表接口）、`empty.example`（列表是空的）；其余地址按渠道列模型，
 * 模型不在列表里就报"模型不存在"。
 */
import { AppError, type ErrorCode } from "./error";
import type { IpcApi } from "./ipc";
import type {
  AiDayUsage,
  ChatMessage,
  ChatOutcome,
  ProviderConfig,
  ProviderInput,
  ProviderProtocol,
  ProviderSecrets,
  ProviderSettings,
  ProviderTestReport,
  ProviderView,
  StreamEvent,
} from "./types";

type ProviderMockApi = Pick<
  IpcApi,
  | "listProviders"
  | "saveProvider"
  | "duplicateProvider"
  | "deleteProvider"
  | "setDefaultProvider"
  | "testProvider"
  | "providerModels"
  | "providerUsage"
  | "providerStream"
>;

/** 一天的用量（账本里的一行）。 */
interface DayEntry {
  requests: number;
  inputTokens: number;
  outputTokens: number;
  cachedInputTokens: number;
  cost: number;
  reservedTokens: number;
  reservedCost: number;
}

interface Stored {
  config: ProviderConfig;
  apiKey: string | null;
  headers: Record<string, string>;
  /** 日期 → 用量。 */
  days: Map<string, DayEntry>;
}

const PROTOCOLS: readonly ProviderProtocol[] = [
  "openai_chat",
  "openai_responses",
  "anthropic",
  "gemini",
  "ollama",
];

/** 各家地址上的模型列表（示例）。 */
const MODEL_LISTS: Readonly<Record<string, readonly string[]>> = {
  "api.openai.com": ["gpt-5", "gpt-5-mini", "gpt-4.1", "gpt-4o", "gpt-4o-mini"],
  "api.anthropic.com": ["claude-sonnet-4-5", "claude-opus-4-1", "claude-haiku-4-5"],
  "generativelanguage.googleapis.com": ["gemini-2.5-pro", "gemini-2.5-flash", "gemini-2.0-flash"],
  "localhost:11434": ["llama3.1:8b-instruct-q4_K_M", "qwen2.5-coder:7b-instruct-q4_K_M"],
  "localhost:1234": ["qwen2.5-7b-instruct", "bge-m3"],
};
const GENERIC_MODELS: readonly string[] = ["example-model", "example-model-mini", "example-vision"];
/** 这些请求头由"后端"自己设置，不能覆盖。 */
const RESERVED_HEADERS: readonly string[] = [
  "authorization",
  "proxy-authorization",
  "x-api-key",
  "x-goog-api-key",
  "anthropic-version",
  "host",
  "content-type",
  "content-length",
  "accept",
];

const DEFAULTS: ProviderSettings = {
  name: "",
  protocol: "openai_chat",
  baseUrl: "",
  model: "",
  contextWindow: 128_000,
  maxOutputTokens: 8_192,
  temperature: null,
  topP: null,
  stream: true,
  tools: true,
  systemPrompt: null,
  timeoutSecs: 300,
  httpsOnly: true,
  proxy: null,
  inputPrice: null,
  outputPrice: null,
  currency: null,
  dailyTokenLimit: null,
  dailyCostLimit: null,
};

function fail(code: ErrorCode, message: string, details?: unknown): never {
  throw new AppError(code, message, details);
}

function delay(ms = 60): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function today(): string {
  const now = new Date();
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`;
}

function isLoopback(hostname: string): boolean {
  const host = hostname.replace(/^\[|\]$/g, "").toLowerCase();
  return (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "::1" ||
    /^127\.\d+\.\d+\.\d+$/.test(host)
  );
}

/** 与后端 `normalize_base_url` 同一套规矩，顺手把末尾的斜杠去掉。 */
function normalizeBaseUrl(raw: string, httpsOnly: boolean): string {
  const value = raw.trim();
  if (value === "") fail("validation", "请填写 Base URL");
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(value) || /:\/\/[/?#]/.test(value)) {
    fail("validation", "Base URL 不合法：应当形如 https://api.example.com/v1");
  }
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    fail("validation", "Base URL 不合法：应当形如 https://api.example.com/v1");
  }
  if (url.protocol !== "https:" && url.protocol !== "http:") {
    fail("validation", "Base URL 只能用 http 或 https");
  }
  if (url.username !== "" || url.password !== "") {
    fail("validation", "Base URL 里不能带账号密码：API Key 请填在专用的字段里");
  }
  if (url.search !== "" || url.hash !== "") {
    fail("validation", "Base URL 里不能带查询参数或者锚点");
  }
  if (url.protocol === "http:" && httpsOnly && !isLoopback(url.hostname)) {
    fail("validation", "Base URL 必须是 https；只有本机地址（localhost、127.0.0.1）可以用 http");
  }
  return value.replace(/\/+$/, "");
}

function optionalNumber(
  value: number | null | undefined,
  label: string,
  min: number,
  max: number,
): number | null {
  if (value === null || value === undefined) return null;
  if (typeof value !== "number" || !Number.isFinite(value) || value < min || value > max) {
    fail("validation", `${label}必须在 ${min} 到 ${max} 之间`);
  }
  return value;
}

/** 与后端 `ProviderSettings::cleaned` 同一套校验。返回整理过的设置。 */
function cleaned(input: ProviderInput): ProviderSettings {
  const settings: ProviderSettings = { ...DEFAULTS, ...input };
  settings.name = settings.name.trim();
  settings.model = settings.model.trim();
  settings.systemPrompt = settings.systemPrompt?.trim() || null;
  settings.currency = settings.currency?.trim() || null;
  settings.proxy = settings.proxy?.trim() || null;
  settings.baseUrl = normalizeBaseUrl(settings.baseUrl, settings.httpsOnly);
  if (settings.name === "") fail("validation", "请填写渠道名称");
  if (settings.model === "") fail("validation", "请填写模型名称");
  if (!PROTOCOLS.includes(settings.protocol)) fail("validation", "协议类型不认识");
  if (
    !Number.isInteger(settings.contextWindow) ||
    settings.contextWindow < 1_000 ||
    settings.contextWindow > 10_000_000
  ) {
    fail("validation", "上下文窗口必须在 1000 到 10000000 tokens 之间");
  }
  if (
    !Number.isInteger(settings.maxOutputTokens) ||
    settings.maxOutputTokens < 1 ||
    settings.maxOutputTokens > 1_000_000
  ) {
    fail("validation", "最大输出必须在 1 到 1000000 tokens 之间");
  }
  if (settings.maxOutputTokens >= settings.contextWindow) {
    fail("validation", "最大输出必须小于上下文窗口");
  }
  settings.temperature = optionalNumber(settings.temperature, "温度", 0, 2);
  settings.topP = optionalNumber(settings.topP, "Top-P", Number.MIN_VALUE, 1);
  settings.inputPrice = optionalNumber(settings.inputPrice, "输入单价", 0, 100_000);
  settings.outputPrice = optionalNumber(settings.outputPrice, "输出单价", 0, 100_000);
  if (
    !Number.isInteger(settings.timeoutSecs) ||
    settings.timeoutSecs < 5 ||
    settings.timeoutSecs > 3_600
  ) {
    fail("validation", "响应超时必须在 5 到 3600 秒之间");
  }
  if (
    settings.dailyTokenLimit !== null &&
    (!Number.isInteger(settings.dailyTokenLimit) || settings.dailyTokenLimit < 1)
  ) {
    fail("validation", "每日 token 上限必须是大于 0 的整数");
  }
  if (settings.dailyCostLimit !== null) {
    optionalNumber(settings.dailyCostLimit, "每日费用上限", Number.MIN_VALUE, 1_000_000_000);
    if (settings.inputPrice === null || settings.outputPrice === null) {
      fail("validation", "设了每日费用上限，就要填上输入单价和输出单价，否则算不出花了多少钱");
    }
  }
  // 与后端一致：只认 http / https 的代理地址，不许带账号密码、查询参数和片段
  if (settings.proxy !== null && !/^https?:\/\/[^/?#\s@]+(?:\/[^?#\s]*)?$/.test(settings.proxy)) {
    fail("validation", "代理地址不合法：应当形如 http://127.0.0.1:7890");
  }
  return settings;
}

function checkApiKey(key: string): void {
  if (!/^[\x21-\x7e]+$/.test(key)) {
    fail("validation", "API Key 只能由可见的 ASCII 字符组成，中间不能有空格或换行");
  }
}

function checkHeaderName(name: string): boolean {
  return /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(name) && name.length <= 200;
}

/** 把表单里的请求头清单变成真正要存的：值为 null 的沿用已存的同名请求头。 */
function resolveHeaders(
  changes: Record<string, string | null>,
  stored: Record<string, string>,
): Record<string, string> {
  const entries = Object.entries(changes);
  if (entries.length > 32) fail("validation", "自定义请求头最多 32 个");
  const resolved: Record<string, string> = {};
  for (const [name, value] of entries) {
    if (value === null) {
      const kept = stored[name];
      if (kept === undefined) {
        fail(
          "validation",
          `自定义请求头「${name}」要沿用已保存的值，但这个渠道还没有保存过它：请重新填写它的值`,
        );
      }
      resolved[name] = kept;
      continue;
    }
    const problem = !checkHeaderName(name)
      ? "请求头的名字只能用字母、数字和 - _ . 等符号"
      : RESERVED_HEADERS.includes(name.toLowerCase())
        ? "这个请求头由 DBHarbor 自己设置，不能覆盖；API Key 请填在专用的字段里"
        : value.length > 4_096
          ? "请求头的值太长了"
          : /[^\x20-\x7e\t]/.test(value)
            ? "请求头的值只能用可打印的 ASCII 字符，不能换行"
            : null;
    if (problem) fail("validation", `自定义请求头「${name}」不合法：${problem}`);
    resolved[name] = value;
  }
  return resolved;
}

/** 按表单里的密钥变更算出新的密钥。校验不过时什么也不改。 */
function secretsAfter(
  secrets: ProviderSecrets | null,
  current: { apiKey: string | null; headers: Record<string, string> },
): { apiKey: string | null; headers: Record<string, string> } {
  let apiKey = current.apiKey;
  let headers = current.headers;
  if (!secrets) return { apiKey, headers };
  if (secrets.apiKey !== undefined) {
    const key = secrets.apiKey?.trim() || null;
    if (key !== null) checkApiKey(key);
    apiKey = key;
  }
  if (secrets.headers !== undefined) {
    headers = secrets.headers === null ? {} : resolveHeaders(secrets.headers, current.headers);
  }
  return { apiKey, headers };
}

/** 模型算不算在列表里（与后端 `model_is_listed` 同一条规矩）。 */
function modelIsListed(model: string, models: readonly string[]): boolean {
  return models.some(
    (listed) =>
      listed === model ||
      listed.toLowerCase() === model.toLowerCase() ||
      (model.includes(":") && listed.startsWith(model) && listed[model.length] === "-"),
  );
}

const PREVIEW_ANSWER =
  "这是浏览器预览模式下的模拟回答。真实应用里，这里会是模型一段一段发来的回答；\n\n例如：\n```sql\nSELECT COUNT(*) FROM customers;\n```";

function estimate(text: string): number {
  let ascii = 0;
  let wide = 0;
  for (const ch of text) {
    if (ch.charCodeAt(0) < 128) ascii += 1;
    else wide += 1;
  }
  return Math.ceil(ascii / 3) + wide;
}

export function createProviderMock(newId: () => string): ProviderMockApi {
  const providers: Stored[] = [];
  let defaultId: string | null = null;

  const now = Date.now();
  const seed = (settings: ProviderSettings, apiKey: string | null, tokens: number): Stored => ({
    config: { ...DEFAULTS, ...settings, id: newId(), createdAt: now - 86_400_000 },
    apiKey,
    headers: {},
    days: new Map<string, DayEntry>([
      [
        today(),
        {
          requests: tokens > 0 ? 14 : 0,
          inputTokens: Math.round(tokens * 0.8),
          outputTokens: Math.round(tokens * 0.2),
          cachedInputTokens: Math.round(tokens * 0.3),
          cost: tokens > 0 ? (tokens / 1_000_000) * 1.25 + (tokens / 1_000_000) * 10 * 0.2 : 0,
          reservedTokens: 0,
          reservedCost: 0,
        },
      ],
    ]),
  });
  const openai = seed(
    {
      ...DEFAULTS,
      name: "OpenAI（示例）",
      protocol: "openai_responses",
      baseUrl: "https://api.openai.com/v1",
      model: "gpt-5",
      inputPrice: 1.25,
      outputPrice: 10,
      currency: "$",
      dailyTokenLimit: 200_000,
    },
    "preview-key-not-a-real-secret",
    12_340,
  );
  // 示例渠道带一个已存的自定义请求头，让人看到编辑时它是什么样子（值不回传）
  openai.headers = { "X-Tenant": "tenant-preview-value" };
  providers.push(openai);
  defaultId = openai.config.id;
  providers.push(
    seed(
      {
        ...DEFAULTS,
        name: "本地 Ollama",
        protocol: "ollama",
        baseUrl: "http://localhost:11434",
        model: "llama3.1:8b",
        httpsOnly: true,
        contextWindow: 128_000,
      },
      null,
      0,
    ),
  );

  const find = (id: string): Stored => {
    const stored = providers.find((candidate) => candidate.config.id === id);
    if (!stored) fail("not_found", `找不到渠道「${id}」`);
    return stored;
  };

  const dayOf = (stored: Stored, date: string): DayEntry => {
    let entry = stored.days.get(date);
    if (!entry) {
      entry = {
        requests: 0,
        inputTokens: 0,
        outputTokens: 0,
        cachedInputTokens: 0,
        cost: 0,
        reservedTokens: 0,
        reservedCost: 0,
      };
      stored.days.set(date, entry);
    }
    return entry;
  };

  const viewOf = (stored: Stored): ProviderView => ({
    ...stored.config,
    isDefault: stored.config.id === defaultId,
    hasApiKey: stored.apiKey !== null,
    headerNames: Object.keys(stored.headers),
  });

  const usageOf = (entry: DayEntry, settings: ProviderSettings): AiDayUsage => ({
    date: today(),
    ...entry,
    tokens: entry.inputTokens + entry.outputTokens + entry.reservedTokens,
    totalCost: entry.cost + entry.reservedCost,
    tokenLimit: settings.dailyTokenLimit,
    costLimit: settings.dailyCostLimit,
  });

  /** 测试连接和拉取模型列表共用的那一步：按（可能还没保存的）表单去"渠道"列模型。 */
  const listModels = async (
    input: ProviderInput,
    secrets: ProviderSecrets | null,
    keyOf: () => { apiKey: string | null; headers: Record<string, string> },
  ): Promise<{ models: string[]; latencyMs: number } | null> => {
    const settings = cleaned(input);
    const resolved = secretsAfter(secrets, keyOf());
    for (const value of Object.values(resolved.headers)) {
      if (/[^\x20-\x7e\t]/.test(value)) fail("validation", "自定义请求头的值不合法");
    }
    const started = performance.now();
    // 带端口的主机名：本机的 Ollama、LM Studio 靠端口区分
    const host = new URL(settings.baseUrl).host;
    if (host === "down.example") {
      await delay(80);
      fail("connection", "连不上渠道：connection refused。请检查 Base URL、网络和代理设置");
    }
    if (host === "slow.example") {
      await delay(1_200);
      fail(
        "timeout",
        `连接渠道超时：${settings.timeoutSecs} 秒内没有收到响应。请检查网络和代理设置，或者在渠道设置里调大「响应超时」`,
      );
    }
    if (host === "auth.example") {
      await delay(120);
      fail(
        "provider_auth",
        "鉴权失败（HTTP 401）：API Key 不正确、已过期，或者没有权限使用这个渠道。请检查 API Key",
      );
    }
    await delay(60 + Math.random() * 120);
    const latencyMs = Math.round(performance.now() - started);
    if (host === "nolist.example" || host === "empty.example") return { models: [], latencyMs };
    return { models: [...(MODEL_LISTS[host] ?? GENERIC_MODELS)], latencyMs };
  };

  return {
    listProviders: async () => {
      await delay();
      return providers.map(viewOf);
    },

    saveProvider: async (input, secrets = null) => {
      await delay();
      const settings = cleaned(input);
      const existing = input.id ? find(input.id) : null;
      const next = secretsAfter(secrets, existing ?? { apiKey: null, headers: {} });
      if (existing) {
        existing.config = { ...existing.config, ...settings };
        existing.apiKey = next.apiKey;
        existing.headers = next.headers;
      }
      const saved: Stored = existing ?? {
        config: { ...settings, id: newId(), createdAt: Date.now() },
        apiKey: next.apiKey,
        headers: next.headers,
        days: new Map(),
      };
      if (!existing) {
        providers.push(saved);
        // 第一个保存的渠道就是默认的
        if (defaultId === null) defaultId = saved.config.id;
      }
      return viewOf(saved);
    },

    duplicateProvider: async (id) => {
      await delay();
      const source = find(id);
      const copy: Stored = {
        config: {
          ...source.config,
          id: newId(),
          createdAt: Date.now(),
          name: `${source.config.name.slice(0, 97)} 副本`,
        },
        apiKey: source.apiKey,
        headers: { ...source.headers },
        days: new Map(),
      };
      providers.push(copy);
      return viewOf(copy);
    },

    deleteProvider: async (id) => {
      await delay();
      const index = providers.indexOf(find(id));
      providers.splice(index, 1);
      if (defaultId === id) defaultId = null;
    },

    setDefaultProvider: async (id) => {
      await delay();
      if (id !== null) find(id);
      defaultId = id;
    },

    testProvider: async (input, secrets = null) => {
      const existing = input.id ? find(input.id) : null;
      const listed = await listModels(input, secrets, () => ({
        apiKey: existing?.apiKey ?? null,
        headers: existing?.headers ?? {},
      }));
      if (!listed || listed.models.length === 0) {
        const host = new URL(cleaned(input).baseUrl).hostname;
        const note =
          host === "empty.example"
            ? "渠道列出的模型是空的：连接是通的，但没法确认模型是否存在"
            : "渠道没有提供模型列表接口（HTTP 404）：连接是通的，但没法确认密钥是否有效、模型是否存在。如果对话时也报 HTTP 404，多半是 Base URL 少了一段（比如 /v1），或者协议类型选错了";
        const report: ProviderTestReport = {
          latencyMs: listed?.latencyMs ?? 0,
          modelCount: null,
          modelFound: null,
          sample: [],
          note,
        };
        return report;
      }
      const settings = cleaned(input);
      const sample = listed.models.slice(0, 5);
      if (!modelIsListed(settings.model, listed.models)) {
        fail(
          "provider_model",
          `模型「${settings.model}」不在这个渠道的模型列表里（共 ${listed.models.length} 个模型，例如 ${sample.join("、")}）。请点「拉取模型列表」挑一个，或者核对模型名`,
          { modelCount: listed.models.length, sample },
        );
      }
      const report: ProviderTestReport = {
        latencyMs: listed.latencyMs,
        modelCount: listed.models.length,
        modelFound: true,
        sample,
        note: null,
      };
      return report;
    },

    providerModels: async (input, secrets = null) => {
      const existing = input.id ? find(input.id) : null;
      const listed = await listModels(input, secrets, () => ({
        apiKey: existing?.apiKey ?? null,
        headers: existing?.headers ?? {},
      }));
      return listed?.models ?? [];
    },

    providerUsage: async (id, days = 7) => {
      await delay();
      const stored = find(id);
      const dates = [...stored.days.keys()].sort().slice(-days);
      return {
        today: usageOf(dayOf(stored, today()), stored.config),
        recent: dates.flatMap((date) => {
          const entry = stored.days.get(date);
          return entry ? [{ ...usageOf(entry, stored.config), date }] : [];
        }),
      };
    },

    providerStream: async (id, request, onEvent) => {
      const stored = find(id);
      const settings = stored.config;
      if (request.messages.length === 0) fail("validation", "对话是空的，没有可以发送的内容");
      const text = request.messages.map((message: ChatMessage) => message.content).join("\n");
      const inputTokens = estimate(text) + 8 * request.messages.length;
      const todayEntry = dayOf(stored, today());
      const used = todayEntry.inputTokens + todayEntry.outputTokens + todayEntry.reservedTokens;
      if (settings.dailyTokenLimit !== null && used >= settings.dailyTokenLimit) {
        fail(
          "budget_exhausted",
          `渠道「${settings.name}」今天的预算不够这一次请求，没有发出去。今天已用 ${used} tokens（上限 ${settings.dailyTokenLimit}）；想继续用，请调高这个渠道的每日预算，或者等明天`,
          { usedTokens: used, tokenLimit: settings.dailyTokenLimit, usedCost: 0, costLimit: null },
        );
      }
      const outputTokens = estimate(PREVIEW_ANSWER);
      todayEntry.requests += 1;
      todayEntry.inputTokens += inputTokens;
      todayEntry.outputTokens += outputTokens;
      todayEntry.cost +=
        ((settings.inputPrice ?? 0) * inputTokens + (settings.outputPrice ?? 0) * outputTokens) /
        1_000_000;
      // 一段一段地送，让人看得到流式的样子
      const pieces = PREVIEW_ANSWER.match(/.{1,12}(\n|$)/g) ?? [PREVIEW_ANSWER];
      for (const piece of pieces) {
        await delay(40);
        const event: StreamEvent = { kind: "text_delta", text: piece };
        onEvent(event);
      }
      const finished: StreamEvent = { kind: "finished", stopReason: "stop" };
      onEvent(finished);
      const margin = Math.ceil((settings.contextWindow * 10) / 100);
      const outcome: ChatOutcome = {
        output: {
          text: PREVIEW_ANSWER,
          reasoning: "",
          toolCalls: [],
          usage: { inputTokens, outputTokens, reasoningTokens: null, cachedInputTokens: null },
          stopReason: "stop",
        },
        context: {
          estimatedInputTokens: inputTokens,
          availableTokens: settings.contextWindow - settings.maxOutputTokens - margin,
          droppedTurns: 0,
          droppedMessages: 0,
        },
        usage: usageOf(todayEntry, settings),
        warning: null,
      };
      return outcome;
    },
  };
}
