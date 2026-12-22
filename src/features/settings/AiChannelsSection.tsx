import { useState, type ReactNode } from "react";
import { Activity, Copy, KeyRound, Pencil, Plus, Star, Trash2 } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { ConfirmDialog } from "@/components/ui/Modal";
import { Loading } from "@/components/ui/Loading";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { AiDayUsage, ProviderUsageReport, ProviderView } from "@/lib/types";
import { useLoader } from "@/lib/useLoader";
import { toast } from "@/stores/toast";
import { ProviderForm } from "./ProviderForm";
import { PROTOCOL_LABEL, formatCost, formatTokens, hostOf } from "./providers";

/** 一条用量进度：已用多少、上限多少。没有上限时只显示已用。 */
export function UsageBar({
  used,
  limit,
  children,
}: {
  used: number;
  limit: number | null;
  children: ReactNode;
}) {
  const ratio = limit !== null && limit > 0 ? Math.min(1, used / limit) : 0;
  const over = limit !== null && used >= limit;
  return (
    <div className="flex flex-col gap-1">
      <div className="flex items-baseline justify-between gap-4 text-xs">
        <span className="text-neutral-600 dark:text-neutral-300">{children}</span>
        <span
          className={`${
            over
              ? "font-medium text-red-700 dark:text-red-300"
              : "whitespace-nowrap text-neutral-500 dark:text-neutral-400"
          }`}
        >
          {formatTokens(used)}
          {limit !== null && ` / ${formatTokens(limit)}`}
          {over && " · 已达上限"}
        </span>
      </div>
      {limit !== null && (
        <div
          className="h-1.5 overflow-hidden rounded-full bg-neutral-200 dark:bg-neutral-800"
          role="progressbar"
          aria-valuenow={Math.round(ratio * 100)}
          aria-valuemin={0}
          aria-valuemax={100}
        >
          <div
            className={`h-full rounded-full ${over ? "bg-red-500" : "bg-brand dark:bg-blue-500"}`}
            style={{ width: `${ratio * 100}%` }}
          />
        </div>
      )}
    </div>
  );
}

/** 某个渠道的用量：今天的数字、上限，以及最近几天的记录。 */
function UsagePanel({ provider }: { provider: ProviderView }) {
  const usage = useLoader<ProviderUsageReport>(
    () => ipc.providerUsage(provider.id, 7),
    `provider-usage-${provider.id}`,
  );
  if (usage.error) return <Alert>{usage.error.message}</Alert>;
  if (!usage.data) return <Loading label="正在读取用量" />;
  const { today, recent } = usage.data;
  const days = recent.length > 0 ? recent : [];
  return (
    <div className="flex flex-col gap-3 rounded-md border border-neutral-200 bg-neutral-50 p-3 dark:border-neutral-800 dark:bg-neutral-950/40">
      <div data-testid={`provider-usage-${provider.id}`} className="flex flex-col gap-3">
        <UsageBar used={today.tokens} limit={today.tokenLimit}>
          {today.tokenLimit === null
            ? "今日 tokens（仅统计，无每日 token 上限）"
            : "今日 tokens / 自设上限"}
        </UsageBar>
        <div className="flex flex-wrap gap-x-5 text-xs leading-5 text-neutral-600 dark:text-neutral-300">
          <span>
            输入 {formatTokens(today.inputTokens)} · 输出 {formatTokens(today.outputTokens)}
          </span>
          <span>
            今日费用：{formatCost(today.totalCost, provider.currency)}
            {today.costLimit !== null && ` / ${formatCost(today.costLimit, provider.currency)}`}
          </span>
          <span>今日请求：{formatTokens(today.requests)} 次</span>
          {today.reservedTokens > 0 && (
            <span>另有在途请求最坏 {formatTokens(today.reservedTokens)} tokens</span>
          )}
        </div>
      </div>
      {days.length > 1 && (
        <table className="w-full text-xs leading-5">
          <thead className="text-left text-neutral-500 dark:text-neutral-400">
            <tr>
              <th className="font-medium">日期</th>
              <th className="text-right font-medium">请求</th>
              <th className="text-right font-medium">tokens</th>
              <th className="text-right font-medium">费用</th>
            </tr>
          </thead>
          <tbody>
            {days.map((day: AiDayUsage) => (
              <tr key={day.date} className="border-t border-neutral-200 dark:border-neutral-800">
                <td className="font-mono">{day.date}</td>
                <td className="text-right">{formatTokens(day.requests)}</td>
                <td className="text-right">{formatTokens(day.tokens)}</td>
                <td className="text-right">{formatCost(day.totalCost, provider.currency)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  );
}

/**
 * 设置页的"AI 渠道"：渠道的列表与增删改、默认渠道、用量。
 * 密钥不在这里出现——表单里的 API Key 直接进系统凭据库，列表只显示"有没有"。
 */
export function AiChannelsSection() {
  const providers = useLoader(() => ipc.listProviders(), "providers");
  /** 打开着的表单：`editing` 为空表示新建。 */
  const [form, setForm] = useState<{ editing: ProviderView | null } | null>(null);
  const [deleting, setDeleting] = useState<ProviderView | null>(null);
  const [usageOf, setUsageOf] = useState<string | null>(null);
  /** 正在进行操作的渠道 id，避免连点。 */
  const [busy, setBusy] = useState<string | null>(null);

  const run = async (id: string, action: () => Promise<void>) => {
    setBusy(id);
    try {
      await action();
      providers.reload();
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      setBusy(null);
    }
  };

  const list = providers.data ?? [];

  return (
    <section data-testid="ai-channels">
      <div className="mb-2 flex items-start justify-between gap-4 px-1">
        <div>
          <h2 className="text-[13px] font-semibold text-neutral-500 dark:text-neutral-400">
            AI 渠道
          </h2>
          <p className="mt-0.5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
            AI 助手通过这里配置的渠道调用模型。API Key
            只存进系统凭据库；请求只发往各渠道自己填的地址。
          </p>
        </div>
        <Button
          size="sm"
          className="shrink-0 whitespace-nowrap"
          onClick={() => setForm({ editing: null })}
        >
          <Plus className="h-3.5 w-3.5" aria-hidden />
          添加渠道
        </Button>
      </div>

      {providers.error && <Alert className="mb-2">{providers.error.message}</Alert>}
      {!providers.error && providers.loading && providers.data === null && (
        <Loading label="正在读取渠道" />
      )}
      {!providers.error && providers.data !== null && list.length === 0 && (
        <div className="rounded-lg border border-dashed border-neutral-300 px-4 py-8 text-center text-[13px] text-neutral-500 dark:border-neutral-700 dark:text-neutral-400">
          还没有 AI 渠道。点「添加渠道」新建一个，可以从预设开始。
        </div>
      )}

      <div className="flex flex-col gap-3">
        {list.map((provider) => {
          const host = hostOf(provider.baseUrl) ?? provider.baseUrl;
          return (
            <div
              key={provider.id}
              data-testid="provider-row"
              data-provider-id={provider.id}
              data-provider-name={provider.name}
              className="rounded-lg border border-neutral-200 bg-white dark:border-neutral-800 dark:bg-neutral-900"
            >
              <div className="px-4 py-3">
                <div className="flex items-start justify-between gap-4">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-[13px] font-medium">{provider.name}</span>
                      {provider.isDefault && (
                        <span className="inline-flex items-center gap-1 rounded border border-blue-500/40 bg-blue-500/10 px-1.5 text-[10px] leading-4 font-medium text-blue-700 dark:text-blue-300">
                          <Star className="h-3 w-3" aria-hidden />
                          默认
                        </span>
                      )}
                    </div>
                    <div className="mt-0.5 text-xs leading-5 break-words text-neutral-500 dark:text-neutral-400">
                      {PROTOCOL_LABEL[provider.protocol]} · {provider.model}
                    </div>
                    <div className="text-xs leading-5 break-all text-neutral-500 dark:text-neutral-400">
                      请求发往 <span className="font-mono">{host}</span>
                      {provider.dailyTokenLimit !== null &&
                        ` · 每日上限 ${formatTokens(provider.dailyTokenLimit)} tokens`}
                    </div>
                  </div>
                  {provider.hasApiKey ? (
                    <span
                      className="inline-flex shrink-0 items-center gap-1 text-xs text-neutral-500 dark:text-neutral-400"
                      title="API Key 已存进系统凭据库"
                    >
                      <KeyRound className="h-3.5 w-3.5" aria-hidden />
                      已存密钥
                    </span>
                  ) : (
                    <span
                      className="shrink-0 text-xs text-neutral-400 dark:text-neutral-500"
                      title="没有 API Key：本机的 Ollama、LM Studio 之类不需要"
                    >
                      无密钥
                    </span>
                  )}
                </div>
                <div className="mt-2 flex flex-wrap items-center gap-1">
                  {!provider.isDefault && (
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy !== null}
                      onClick={() =>
                        void run(provider.id, () => ipc.setDefaultProvider(provider.id))
                      }
                    >
                      <Star className="h-3.5 w-3.5" aria-hidden />
                      设为默认
                    </Button>
                  )}
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-pressed={usageOf === provider.id}
                    onClick={() =>
                      setUsageOf((current) => (current === provider.id ? null : provider.id))
                    }
                  >
                    <Activity className="h-3.5 w-3.5" aria-hidden />
                    用量
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={busy !== null}
                    onClick={() =>
                      void run(provider.id, async () => {
                        const copy = await ipc.duplicateProvider(provider.id);
                        toast(`已复制为「${copy.name}」`, "success");
                      })
                    }
                  >
                    <Copy className="h-3.5 w-3.5" aria-hidden />
                    复制
                  </Button>
                  <Button size="sm" variant="ghost" onClick={() => setForm({ editing: provider })}>
                    <Pencil className="h-3.5 w-3.5" aria-hidden />
                    编辑
                  </Button>
                  <Button size="sm" variant="ghost" onClick={() => setDeleting(provider)}>
                    <Trash2 className="h-3.5 w-3.5" aria-hidden />
                    删除
                  </Button>
                </div>
              </div>
              {usageOf === provider.id && (
                <div className="border-t border-neutral-200 px-4 py-3 dark:border-neutral-800">
                  <UsagePanel provider={provider} />
                </div>
              )}
            </div>
          );
        })}
      </div>

      {form && (
        <ProviderForm
          key={form.editing?.id ?? "new"}
          editing={form.editing}
          onClose={() => setForm(null)}
          onSaved={(saved) => {
            toast(`已保存渠道「${saved.name}」`, "success");
            setForm(null);
            providers.reload();
          }}
        />
      )}

      {deleting && (
        <ConfirmDialog
          title="删除渠道"
          description={
            <>
              删除「{deleting.name}」会一并清掉系统凭据库里的 API Key 和自定义请求头，无法撤销。
              用量记录会保留一段时间，不影响别的渠道。
            </>
          }
          confirmLabel="删除"
          destructive
          onClose={() => setDeleting(null)}
          onConfirm={() => {
            const target = deleting;
            setDeleting(null);
            void run(target.id, async () => {
              await ipc.deleteProvider(target.id);
              toast(`已删除渠道「${target.name}」`, "success");
            });
          }}
        />
      )}
    </section>
  );
}
