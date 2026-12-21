/**
 * AI 渠道的静态资料：协议的名字和示例地址、预设模板、默认值。
 *
 * 预设只是填表的辅助：一键把协议、地址和一个示例模型名填进表单，最终一切以用户填的为准。
 * 地址和模型名是写这份代码时的公开资料，可能过时——以渠道自己的文档和「拉取模型列表」为准。
 */
import type { ProviderProtocol, ProviderSettings } from "@/lib/types";

export const PROTOCOL_LABEL: Readonly<Record<ProviderProtocol, string>> = {
  openai_chat: "OpenAI Chat Completions",
  openai_responses: "OpenAI Responses",
  anthropic: "Anthropic Messages",
  gemini: "Google Gemini",
  ollama: "Ollama",
};

/** 这个协议官方接口的根地址，表单里当占位符用。 */
export const PROTOCOL_EXAMPLE_URL: Readonly<Record<ProviderProtocol, string>> = {
  openai_chat: "https://api.openai.com/v1",
  openai_responses: "https://api.openai.com/v1",
  anthropic: "https://api.anthropic.com/v1",
  gemini: "https://generativelanguage.googleapis.com/v1beta",
  ollama: "http://localhost:11434",
};

const PROTOCOLS: readonly ProviderProtocol[] = [
  "openai_chat",
  "openai_responses",
  "anthropic",
  "gemini",
  "ollama",
];

export const PROTOCOL_OPTIONS: readonly {
  value: ProviderProtocol;
  label: string;
}[] = PROTOCOLS.map((value) => ({ value, label: PROTOCOL_LABEL[value] }));

export interface ProviderPreset {
  id: string;
  name: string;
  protocol: ProviderProtocol;
  baseUrl: string;
  /** 示例模型名。 */
  model: string;
  contextWindow: number;
  /** 这个渠道要不要 API Key。 */
  needsKey: boolean;
}

export const PROVIDER_PRESETS: readonly ProviderPreset[] = [
  {
    id: "openai",
    name: "OpenAI",
    protocol: "openai_responses",
    baseUrl: "https://api.openai.com/v1",
    model: "gpt-5",
    contextWindow: 400_000,
    needsKey: true,
  },
  {
    id: "anthropic",
    name: "Anthropic",
    protocol: "anthropic",
    baseUrl: "https://api.anthropic.com/v1",
    model: "claude-sonnet-4-5",
    contextWindow: 200_000,
    needsKey: true,
  },
  {
    id: "gemini",
    name: "Google Gemini",
    protocol: "gemini",
    baseUrl: "https://generativelanguage.googleapis.com/v1beta",
    model: "gemini-2.5-flash",
    contextWindow: 1_000_000,
    needsKey: true,
  },
  {
    id: "zhipu",
    name: "智谱 BigModel",
    protocol: "openai_chat",
    baseUrl: "https://open.bigmodel.cn/api/paas/v4",
    model: "glm-4-flash",
    contextWindow: 128_000,
    needsKey: true,
  },
  {
    id: "deepseek",
    name: "DeepSeek",
    protocol: "openai_chat",
    baseUrl: "https://api.deepseek.com/v1",
    model: "deepseek-chat",
    contextWindow: 128_000,
    needsKey: true,
  },
  {
    id: "moonshot",
    name: "Moonshot（Kimi）",
    protocol: "openai_chat",
    baseUrl: "https://api.moonshot.cn/v1",
    model: "moonshot-v1-8k",
    contextWindow: 8_000,
    needsKey: true,
  },
  {
    id: "qwen",
    name: "通义千问",
    protocol: "openai_chat",
    baseUrl: "https://dashscope.aliyuncs.com/compatible-mode/v1",
    model: "qwen-plus",
    contextWindow: 131_072,
    needsKey: true,
  },
  {
    id: "volcengine",
    name: "火山方舟",
    protocol: "openai_chat",
    baseUrl: "https://ark.cn-beijing.volces.com/api/v3",
    model: "doubao-pro-32k",
    contextWindow: 32_000,
    needsKey: true,
  },
  {
    id: "minimax",
    name: "MiniMax",
    protocol: "openai_chat",
    baseUrl: "https://api.minimax.chat/v1",
    model: "MiniMax-M1",
    contextWindow: 1_000_000,
    needsKey: true,
  },
  {
    id: "siliconflow",
    name: "SiliconFlow",
    protocol: "openai_chat",
    baseUrl: "https://api.siliconflow.cn/v1",
    model: "Qwen/Qwen2.5-7B-Instruct",
    contextWindow: 32_000,
    needsKey: true,
  },
  {
    id: "openrouter",
    name: "OpenRouter",
    protocol: "openai_chat",
    baseUrl: "https://openrouter.ai/api/v1",
    model: "openai/gpt-4o-mini",
    contextWindow: 128_000,
    needsKey: true,
  },
  {
    id: "ollama",
    name: "Ollama（本机）",
    protocol: "ollama",
    baseUrl: "http://localhost:11434",
    model: "llama3.1:8b",
    contextWindow: 128_000,
    needsKey: false,
  },
  {
    id: "lmstudio",
    name: "LM Studio（本机）",
    protocol: "openai_chat",
    baseUrl: "http://localhost:1234/v1",
    model: "local-model",
    contextWindow: 32_000,
    needsKey: false,
  },
];

/** 与后端 `ProviderSettings::default` 一致的新渠道默认值。 */
export function emptyProviderSettings(): ProviderSettings {
  return {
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
}

/** 请求会发往哪儿：地址里的主机（带端口），给人核对用的。地址还不成样子时返回 null。 */
export function hostOf(baseUrl: string): string | null {
  try {
    const url = new URL(baseUrl.trim());
    if (url.protocol !== "https:" && url.protocol !== "http:") return null;
    return url.host;
  } catch {
    return null;
  }
}

const NUMBER = new Intl.NumberFormat("zh-CN");

export function formatTokens(count: number): string {
  return NUMBER.format(Math.round(count));
}

/** 钱数的显示：按大小保留足够看清的小数位，去掉末尾多余的 0。 */
export function formatCost(cost: number, currency: string | null): string {
  const text = cost >= 100 ? cost.toFixed(2) : cost >= 1 ? cost.toFixed(4) : cost.toFixed(6);
  const trimmed = String(Number(text));
  return currency ? `${currency}${trimmed}` : trimmed;
}
