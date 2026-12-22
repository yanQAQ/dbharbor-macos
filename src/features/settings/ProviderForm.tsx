import { useState, type FormEvent } from "react";
import {
  Cpu,
  ListPlus,
  LoaderCircle,
  Network,
  Plus,
  SlidersHorizontal,
  Trash2,
  Wallet,
} from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { IconButton } from "@/components/ui/IconButton";
import { Modal } from "@/components/ui/Modal";
import { Field, FormSection, SecretField } from "@/components/ui/form";
import { emptySecret, type SecretDraft } from "@/lib/secretDraft";
import { Input, Select, TextArea, Toggle } from "@/components/ui/controls";
import { AppError, toAppError } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  ProviderInput,
  ProviderProtocol,
  ProviderSecrets,
  ProviderTestReport,
  ProviderView,
} from "@/lib/types";
import {
  PROVIDER_PRESETS,
  PROTOCOL_EXAMPLE_URL,
  PROTOCOL_OPTIONS,
  emptyProviderSettings,
  hostOf,
} from "./providers";

type TestResult = { ok: true; report: ProviderTestReport } | { ok: false; error: AppError };

/** 一行自定义请求头。已存的那些值不会回传：留空表示沿用。 */
interface HeaderDraft {
  key: number;
  name: string;
  value: string;
  /** 它对应的已存请求头的名字；新加的行是 null。 */
  storedName: string | null;
}

interface Draft {
  id?: string;
  name: string;
  protocol: ProviderProtocol;
  baseUrl: string;
  model: string;
  // 数字字段都是字符串，提交时再换算
  contextWindow: string;
  maxOutputTokens: string;
  temperature: string;
  topP: string;
  timeoutSecs: string;
  inputPrice: string;
  outputPrice: string;
  currency: string;
  dailyTokenLimit: string;
  dailyCostLimit: string;
  stream: boolean;
  tools: boolean;
  systemPrompt: string;
  httpsOnly: boolean;
  proxy: string;
  apiKey: SecretDraft;
  headers: HeaderDraft[];
}

const text = (value: number | string | null): string => (value === null ? "" : String(value));

function draftFrom(view: ProviderView | null): Draft {
  const settings = view ?? emptyProviderSettings();
  return {
    id: view?.id,
    name: settings.name,
    protocol: settings.protocol,
    baseUrl: settings.baseUrl,
    model: settings.model,
    contextWindow: text(settings.contextWindow),
    maxOutputTokens: text(settings.maxOutputTokens),
    temperature: text(settings.temperature),
    topP: text(settings.topP),
    timeoutSecs: text(settings.timeoutSecs),
    inputPrice: text(settings.inputPrice),
    outputPrice: text(settings.outputPrice),
    currency: text(settings.currency),
    dailyTokenLimit: text(settings.dailyTokenLimit),
    dailyCostLimit: text(settings.dailyCostLimit),
    stream: settings.stream,
    tools: settings.tools,
    systemPrompt: settings.systemPrompt ?? "",
    httpsOnly: settings.httpsOnly,
    proxy: settings.proxy ?? "",
    apiKey: emptySecret(),
    headers: view
      ? view.headerNames.map((name, at) => ({ key: at, name, value: "", storedName: name }))
      : [],
  };
}

function integer(field: string, raw: string, min: number, max: number): number {
  const value = raw.trim();
  if (!/^\d+$/.test(value) || Number(value) < min || Number(value) > max) {
    throw new AppError(
      "validation",
      `${field}必须是 ${min.toLocaleString("zh-CN")} 到 ${max.toLocaleString("zh-CN")} 之间的整数`,
    );
  }
  return Number(value);
}

/** 留空表示不设；填了就必须是一个数。 */
function decimal(
  field: string,
  raw: string,
  min: number,
  max: number,
  allowZero = true,
): number | null {
  const value = raw.trim();
  if (value === "") return null;
  const number = Number(value);
  if (!Number.isFinite(number) || number < min || number > max || (!allowZero && number === 0)) {
    throw new AppError(
      "validation",
      `${field}必须是${allowZero ? ` 0 到 ${max} 之间` : `大于 0、不超过 ${max}`}的数`,
    );
  }
  return number;
}

/** 把草稿变成提交给后端的输入。数字在这里先换算，取值范围由后端再把一道关。 */
function inputFrom(draft: Draft): ProviderInput {
  return {
    id: draft.id,
    name: draft.name.trim(),
    protocol: draft.protocol,
    baseUrl: draft.baseUrl.trim(),
    model: draft.model.trim(),
    contextWindow: integer("上下文窗口", draft.contextWindow, 1, 10_000_000),
    maxOutputTokens: integer("最大输出 tokens", draft.maxOutputTokens, 1, 1_000_000),
    temperature: decimal("温度", draft.temperature, 0, 2),
    topP: decimal("Top-P", draft.topP, 0, 1, false),
    stream: draft.stream,
    tools: draft.tools,
    systemPrompt: draft.systemPrompt.trim() || null,
    timeoutSecs: integer("响应超时（秒）", draft.timeoutSecs, 1, 3_600),
    httpsOnly: draft.httpsOnly,
    proxy: draft.proxy.trim() || null,
    inputPrice: decimal("输入单价", draft.inputPrice, 0, 100_000),
    outputPrice: decimal("输出单价", draft.outputPrice, 0, 100_000),
    currency: draft.currency.trim() || null,
    dailyTokenLimit:
      draft.dailyTokenLimit.trim() === ""
        ? null
        : integer("每日 token 上限", draft.dailyTokenLimit, 1, Number.MAX_SAFE_INTEGER),
    dailyCostLimit: decimal("每日费用上限", draft.dailyCostLimit, 0, 1_000_000_000, false),
  };
}

/** 只收集这次真的改了的密钥：没填也没勾"清除"的不出现（表示不改动）。 */
function secretsOf(draft: Draft, storedHeaderNames: readonly string[]): ProviderSecrets | null {
  const secrets: ProviderSecrets = {};
  let changed = false;
  if (draft.apiKey.clear) {
    secrets.apiKey = null;
    changed = true;
  } else if (draft.apiKey.value !== "") {
    secrets.apiKey = draft.apiKey.value;
    changed = true;
  }
  const rows = draft.headers.filter((row) => row.name.trim() !== "" || row.value !== "");
  for (const row of rows) {
    if (row.name.trim() === "") {
      throw new AppError("validation", "自定义请求头的名字不能为空");
    }
  }
  // 清单与已存的一模一样、也没有新填的值：不动它
  const untouched =
    rows.length === storedHeaderNames.length &&
    rows.every((row) => row.storedName === row.name.trim() && row.value === "");
  if (!untouched) {
    secrets.headers = Object.fromEntries(
      rows.map((row) => [row.name.trim(), row.value === "" ? null : row.value]),
    );
    changed = true;
  }
  return changed ? secrets : null;
}

/**
 * 新建 / 编辑 AI 渠道的表单。调用方用 `key` 区分不同的渠道，切换编辑对象时状态重新初始化。
 * API Key 和自定义请求头只进系统凭据库：已存的值不会回传，这里只显示"已保存"。
 */
export function ProviderForm({
  editing,
  onClose,
  onSaved,
}: {
  /** 正在编辑的渠道；为空表示新建。 */
  editing: ProviderView | null;
  onClose: () => void;
  onSaved: (view: ProviderView) => void;
}) {
  const [draft, setDraft] = useState<Draft>(() => draftFrom(editing));
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<TestResult | null>(null);
  const [fetching, setFetching] = useState(false);
  const [models, setModels] = useState<string[]>([]);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [nextKey, setNextKey] = useState(editing?.headerNames.length ?? 0);

  const patch = (changes: Partial<Draft>) => {
    setDraft((previous) => ({ ...previous, ...changes }));
    setTestResult(null);
  };

  const storedHeaderNames = editing?.headerNames ?? [];
  const host = hostOf(draft.baseUrl);
  const mayHaveSecrets = editing !== null;

  const applyPreset = (id: string) => {
    const preset = PROVIDER_PRESETS.find((candidate) => candidate.id === id);
    if (!preset) return;
    patch({
      protocol: preset.protocol,
      baseUrl: preset.baseUrl,
      model: preset.model,
      contextWindow: text(preset.contextWindow),
      name: draft.name.trim() === "" ? preset.name : draft.name,
    });
  };

  const runTest = async () => {
    setTesting(true);
    setTestResult(null);
    try {
      const report = await ipc.testProvider(inputFrom(draft), secretsOf(draft, storedHeaderNames));
      setTestResult({ ok: true, report });
    } catch (err) {
      setTestResult({ ok: false, error: toAppError(err) });
    } finally {
      setTesting(false);
    }
  };

  const fetchModels = async () => {
    setFetching(true);
    setTestResult(null);
    try {
      const input = inputFrom(draft);
      const list = await ipc.providerModels(input, secretsOf(draft, storedHeaderNames));
      setModels(list);
      if (draft.model.trim() === "" && list[0] !== undefined) patch({ model: list[0] });
    } catch (err) {
      setTestResult({ ok: false, error: toAppError(err) });
    } finally {
      setFetching(false);
    }
  };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setSaving(true);
    setError(null);
    try {
      const saved = await ipc.saveProvider(inputFrom(draft), secretsOf(draft, storedHeaderNames));
      onSaved(saved);
    } catch (err) {
      setError(toAppError(err).message);
    } finally {
      setSaving(false);
    }
  };

  return (
    <Modal
      title={editing ? "编辑渠道" : "新建渠道"}
      onClose={onClose}
      width="max-w-2xl"
      footer={
        <>
          <Button onClick={onClose} disabled={saving}>
            取消
          </Button>
          <Button variant="primary" type="submit" form="provider-form" disabled={saving}>
            {saving && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            保存
          </Button>
        </>
      }
    >
      <form
        id="provider-form"
        onSubmit={(event) => void submit(event)}
        className="flex flex-col gap-5"
      >
        {error && <Alert>{error}</Alert>}

        {!editing && (
          <Field
            label="从预设开始"
            htmlFor="provider-preset"
            hint="预设只填协议、地址和一个示例模型名；地址和模型以渠道自己的文档为准，可以用下面的「拉取模型列表」核对。"
          >
            <Select
              id="provider-preset"
              value=""
              onChange={(event) => applyPreset(event.target.value)}
              className="w-full"
            >
              <option value="">选一个渠道，自动填入…</option>
              {PROVIDER_PRESETS.map((preset) => (
                <option key={preset.id} value={preset.id}>
                  {preset.name}
                </option>
              ))}
            </Select>
          </Field>
        )}

        <FormSection icon={Cpu} title="基本">
          <Field label="名称" htmlFor="provider-name">
            <Input
              id="provider-name"
              autoFocus
              value={draft.name}
              onChange={(event) => patch({ name: event.target.value })}
              placeholder="例如：公司中转、本地 Ollama"
              maxLength={100}
              required
            />
          </Field>
          <div className="grid grid-cols-2 gap-3">
            <Field
              label="协议类型"
              htmlFor="provider-protocol"
              hint="绝大多数“OpenAI 兼容”渠道选 Chat Completions；OpenAI 的推理模型（o 系、gpt-5）用 Responses。"
            >
              <Select
                id="provider-protocol"
                value={draft.protocol}
                onChange={(event) => patch({ protocol: event.target.value as ProviderProtocol })}
                className="w-full"
              >
                {PROTOCOL_OPTIONS.map((option) => (
                  <option key={option.value} value={option.value}>
                    {option.label}
                  </option>
                ))}
              </Select>
            </Field>
            <Field label="模型" htmlFor="provider-model" hint="以渠道的模型列表为准。">
              <Input
                id="provider-model"
                list="provider-model-options"
                value={draft.model}
                onChange={(event) => patch({ model: event.target.value })}
                placeholder="例如 gpt-4o-mini"
                maxLength={200}
                required
                spellCheck={false}
              />
              <datalist id="provider-model-options">
                {models.map((model) => (
                  <option key={model} value={model} />
                ))}
              </datalist>
            </Field>
          </div>
          <Field
            label="Base URL"
            htmlFor="provider-baseurl"
            hint={
              <>
                接口的根路径，例如{" "}
                <code className="font-mono">{PROTOCOL_EXAMPLE_URL[draft.protocol]}</code>。
                {host && (
                  <>
                    请求将发往{" "}
                    <strong className="font-medium text-neutral-900 dark:text-neutral-100">
                      {host}
                    </strong>
                    。
                  </>
                )}
              </>
            }
          >
            <Input
              id="provider-baseurl"
              value={draft.baseUrl}
              onChange={(event) => patch({ baseUrl: event.target.value })}
              placeholder={PROTOCOL_EXAMPLE_URL[draft.protocol]}
              maxLength={2048}
              required
              spellCheck={false}
              className="font-mono text-xs"
            />
          </Field>
          <SecretField
            id="provider-apikey"
            label="API Key"
            field={draft.apiKey}
            stored={mayHaveSecrets}
            onChange={(value) => patch({ apiKey: { ...draft.apiKey, value, clear: false } })}
            onClear={(clear) => patch({ apiKey: { ...draft.apiKey, clear } })}
          />
          <p className="-mt-2 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
            API Key 只存进系统凭据库，不写进任何文件，保存后不会再显示。
          </p>
        </FormSection>

        <FormSection icon={SlidersHorizontal} title="模型参数">
          <div className="grid grid-cols-2 gap-3">
            <Field label="上下文窗口（tokens）" htmlFor="provider-window">
              <Input
                id="provider-window"
                value={draft.contextWindow}
                onChange={(event) => patch({ contextWindow: event.target.value })}
                inputMode="numeric"
                required
              />
            </Field>
            <Field
              label="最大输出 tokens"
              htmlFor="provider-max-output"
              hint="预算所剩不多时，一次回答的输出上限会被自动压小。"
            >
              <Input
                id="provider-max-output"
                value={draft.maxOutputTokens}
                onChange={(event) => patch({ maxOutputTokens: event.target.value })}
                inputMode="numeric"
                required
              />
            </Field>
            <Field label="温度（可留空）" htmlFor="provider-temperature">
              <Input
                id="provider-temperature"
                value={draft.temperature}
                onChange={(event) => patch({ temperature: event.target.value })}
                inputMode="decimal"
                placeholder="渠道默认"
              />
            </Field>
            <Field label="Top-P（可留空）" htmlFor="provider-top-p">
              <Input
                id="provider-top-p"
                value={draft.topP}
                onChange={(event) => patch({ topP: event.target.value })}
                inputMode="decimal"
                placeholder="渠道默认"
              />
            </Field>
          </div>
          <div className="flex flex-col gap-3">
            <Toggle
              checked={draft.stream}
              onChange={(stream) => patch({ stream })}
              label="流式回答"
              description="一段一段地显示模型的回答。渠道不支持时可以关掉。"
            />
            <Toggle
              checked={draft.tools}
              onChange={(tools) => patch({ tools })}
              label="工具调用"
              description="让模型请求数据库工具（看表结构、查询、提议修改）。是否执行仍由安全闸门和你确认。"
            />
          </div>
          <Field label="系统提示词（可选）" htmlFor="provider-prompt" hint="追加在内置提示之后。">
            <TextArea
              id="provider-prompt"
              value={draft.systemPrompt}
              onChange={(event) => patch({ systemPrompt: event.target.value })}
              placeholder="例如：回答尽量简短，SQL 用 PostgreSQL 方言。"
              rows={3}
              maxLength={20_000}
            />
          </Field>
        </FormSection>

        <FormSection icon={Network} title="网络">
          <Field
            label="响应超时（秒）"
            htmlFor="provider-timeout"
            hint="连不上渠道、或者流式回答中途停了这么久，按超时处理。"
          >
            <Input
              id="provider-timeout"
              value={draft.timeoutSecs}
              onChange={(event) => patch({ timeoutSecs: event.target.value })}
              inputMode="numeric"
              required
              className="w-32"
            />
          </Field>
          <Toggle
            checked={draft.httpsOnly}
            onChange={(httpsOnly) => patch({ httpsOnly })}
            label="只允许 HTTPS"
            description="本机地址（localhost、127.0.0.1）不受限制，可以用 http。"
          />
          <Field
            label="代理（可选）"
            htmlFor="provider-proxy"
            hint="不填时跟随系统代理——但本机地址从不走系统代理。在这里填了，这个渠道的请求就一律走它。"
          >
            <Input
              id="provider-proxy"
              value={draft.proxy}
              onChange={(event) => patch({ proxy: event.target.value })}
              placeholder="http://127.0.0.1:7890"
              spellCheck={false}
              className="font-mono text-xs"
            />
          </Field>
          <Field
            label="自定义请求头"
            hint="网关要求的额外请求头。值和 API Key 一样只存进系统凭据库；已保存的值留空表示沿用。"
          >
            <div className="flex flex-col gap-2">
              {draft.headers.map((row) => (
                <div key={row.key} className="flex gap-2">
                  <Input
                    aria-label="请求头的名字"
                    value={row.name}
                    onChange={(event) =>
                      patch({
                        headers: draft.headers.map((candidate) =>
                          candidate.key === row.key
                            ? { ...candidate, name: event.target.value }
                            : candidate,
                        ),
                      })
                    }
                    placeholder="X-Tenant"
                    spellCheck={false}
                    className="font-mono text-xs"
                  />
                  <Input
                    aria-label="请求头的值"
                    type="password"
                    value={row.value}
                    onChange={(event) =>
                      patch({
                        headers: draft.headers.map((candidate) =>
                          candidate.key === row.key
                            ? { ...candidate, value: event.target.value }
                            : candidate,
                        ),
                      })
                    }
                    placeholder={row.storedName === null ? undefined : "已保存（不显示）"}
                    autoComplete="new-password"
                    spellCheck={false}
                    className="font-mono text-xs"
                  />
                  <IconButton
                    icon={Trash2}
                    label="删除这个请求头"
                    onClick={() =>
                      patch({
                        headers: draft.headers.filter((candidate) => candidate.key !== row.key),
                      })
                    }
                  />
                </div>
              ))}
              <Button
                onClick={() => {
                  patch({
                    headers: [
                      ...draft.headers,
                      { key: nextKey, name: "", value: "", storedName: null },
                    ],
                  });
                  setNextKey((current) => current + 1);
                }}
                className="self-start"
              >
                <Plus className="h-4 w-4" aria-hidden />
                添加请求头
              </Button>
            </div>
          </Field>
        </FormSection>

        <FormSection icon={Wallet} title="预算">
          <div className="grid grid-cols-3 gap-3">
            <Field label="输入单价 / 百万 tokens" htmlFor="provider-input-price">
              <Input
                id="provider-input-price"
                value={draft.inputPrice}
                onChange={(event) => patch({ inputPrice: event.target.value })}
                inputMode="decimal"
                placeholder="可不填"
              />
            </Field>
            <Field label="输出单价 / 百万 tokens" htmlFor="provider-output-price">
              <Input
                id="provider-output-price"
                value={draft.outputPrice}
                onChange={(event) => patch({ outputPrice: event.target.value })}
                inputMode="decimal"
                placeholder="可不填"
              />
            </Field>
            <Field label="货币" htmlFor="provider-currency">
              <Input
                id="provider-currency"
                value={draft.currency}
                onChange={(event) => patch({ currency: event.target.value })}
                placeholder="¥ 或 $"
                maxLength={8}
              />
            </Field>
            <Field
              label="每日 token 上限"
              htmlFor="provider-token-limit"
              hint="输入加输出，按天算。"
            >
              <Input
                id="provider-token-limit"
                value={draft.dailyTokenLimit}
                onChange={(event) => patch({ dailyTokenLimit: event.target.value })}
                inputMode="numeric"
                placeholder="不限"
              />
            </Field>
            <Field label="每日费用上限" htmlFor="provider-cost-limit" hint="需要先填单价。">
              <Input
                id="provider-cost-limit"
                value={draft.dailyCostLimit}
                onChange={(event) => patch({ dailyCostLimit: event.target.value })}
                inputMode="decimal"
                placeholder="不限"
              />
            </Field>
          </div>
          <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
            两项留空时只统计用量。填写后，达到自设上限会暂停当天的请求。每次请求发出前先把最坏情况记进账本，结束后按渠道实报的用量结算；
            用量记在数据目录的 <code className="font-mono">config/ai-usage.json</code>{" "}
            里，只有数字。
          </p>
        </FormSection>

        <div className="flex flex-col gap-2">
          <div className="flex items-center gap-2">
            <Button
              onClick={() => void runTest()}
              disabled={testing || saving || fetching}
              className="self-start"
            >
              {testing && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
              测试连接
            </Button>
            <Button onClick={() => void fetchModels()} disabled={testing || saving || fetching}>
              {fetching ? (
                <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />
              ) : (
                <ListPlus className="h-4 w-4" aria-hidden />
              )}
              拉取模型列表
            </Button>
          </div>
          {testResult && <TestResultView result={testResult} model={draft.model.trim()} />}
          {models.length > 0 && (
            <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
              渠道列出 {models.length} 个模型，已经填进模型输入框的候选里。
            </p>
          )}
        </div>
      </form>
    </Modal>
  );
}

/** 测试连接的结局：成功、连上了但没法确认模型、失败。三种各是各的说法。 */
function TestResultView({ result, model }: { result: TestResult; model: string }) {
  if (!result.ok) return <Alert>{result.error.message}</Alert>;
  const { report } = result;
  if (report.modelFound) {
    return (
      <Alert tone="info">
        连接成功 · {report.latencyMs} ms · 模型「{model}」在渠道的列表里（共 {report.modelCount}{" "}
        个模型）
      </Alert>
    );
  }
  return <Alert tone="warning">{report.note}</Alert>;
}
