import { shortcuts } from "@/lib/platform";
import { refreshAfterWrite } from "@/stores/workspace";
import { useEffect, useState } from "react";
import { LoaderCircle, ShieldAlert } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Modal } from "@/components/ui/Modal";
import { Input } from "@/components/ui/controls";
import { isUnknownOutcome, toAppError } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { ExecutionReport, Proposal } from "@/lib/types";
import { cn } from "@/lib/cn";
import { LEVEL_BADGE, LEVEL_LABEL, SOURCE_LABEL, expectedPhrase, shortName } from "./labels";

/** 语句超过这个条数就折叠，免得卡片被刷屏。 */
const COLLAPSE_AFTER = 6;

/**
 * 写操作的确认卡片（PLAN 4.4）。卡片上的每一项都来自后端的评估结果：
 * 语句、等级与原因、涉及的表、预计行数、执行前的保护；高风险的要输入名字才能执行。
 *
 * 确认是一次性的：不管成败，这份提议都不再有效。所以点"执行"之后只要没有成功
 * （名字输错、过期、执行报错、结果未知），卡片就不再提供"执行"，只能重新评估
 * （按现在的数据再要一份提议）或者放弃。
 */
export function ConfirmCard({
  proposal,
  onDone,
  onRepropose,
  onClose,
  onCloseTab,
  onFailed,
}: {
  proposal: Proposal;
  onDone: (report: ExecutionReport) => void;
  /** 提议已经过期：按当前的数据重新评估。 */
  onRepropose?: () => void;
  onClose: () => void;
  onCloseTab?: () => void;
  /**
   * 点了"执行"却没有成功时调一次（名字输错、过期、执行报错、结果未知）。
   * AI 助手用它把真实的原因告诉模型；别的界面不用管。
   */
  onFailed?: (message: string) => void;
}) {
  const phrase = expectedPhrase(proposal);
  const [typed, setTyped] = useState("");
  const [expanded, setExpanded] = useState(false);
  const [running, setRunning] = useState(false);
  const [failure, setFailure] = useState<{
    message: string;
    kind: "expired" | "unknown" | "other";
  } | null>(null);

  // 自动聚焦到输入框：高风险的确认就是要人亲手敲一遍
  useEffect(() => {
    if (!phrase) return;
    const input = document.getElementById(CONFIRM_INPUT_ID) as HTMLInputElement | null;
    input?.focus();
  }, [phrase]);

  const acknowledged = phrase === null || typed.trim() === phrase;
  // 没有执行成功过：这份提议已经作废，不能再拿它去执行
  const consumed = failure !== null;
  const statements = expanded ? proposal.statements : proposal.statements.slice(0, COLLAPSE_AFTER);
  const hidden = proposal.statements.length - statements.length;

  const run = async () => {
    setRunning(true);
    setFailure(null);
    try {
      const report = await ipc.safetyConfirm(proposal.id, { phrase: typed.trim() || null });
      refreshAfterWrite(proposal);
      onDone(report);
    } catch (err) {
      if (isUnknownOutcome(err)) refreshAfterWrite(proposal);
      const error = toAppError(err);
      if (error.code === "proposal_expired") void ipc.safetyDiscard(proposal.id).catch(() => {});
      setFailure({
        message: error.message,
        kind:
          error.code === "proposal_expired"
            ? "expired"
            : isUnknownOutcome(err)
              ? "unknown"
              : "other",
      });
      onFailed?.(error.message);
    } finally {
      setRunning(false);
    }
  };

  const close = () => {
    // 放弃这份提议：它不会再被别的界面拿来执行
    void ipc.safetyDiscard(proposal.id).catch(() => {});
    onClose();
  };

  const isRedis = proposal.source === "redis";
  const isMongo = proposal.source === "mongo";
  const executeLabel =
    proposal.statements.length === 0
      ? "执行"
      : isRedis
        ? `执行 ${proposal.statements.length} 条命令`
        : isMongo
          ? `执行 ${proposal.statements.length} 项操作`
          : `执行 ${proposal.statements.length} 条语句`;

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <span>确认要执行的写操作</span>
          <span
            className={cn(
              "rounded px-1.5 py-0.5 text-[11px] leading-4 font-semibold uppercase",
              LEVEL_BADGE[proposal.level],
            )}
          >
            {proposal.level.toUpperCase()} · {LEVEL_LABEL[proposal.level]}
          </span>
        </span>
      }
      onClose={close}
      onCloseTab={running ? undefined : onCloseTab}
      width="max-w-2xl"
      footer={
        <>
          <Button onClick={close} disabled={running}>
            取消
          </Button>
          <Button
            variant={proposal.level === "l1" ? "primary" : "secondary"}
            className={
              proposal.level !== "l1"
                ? "border-red-300 bg-red-600 text-white hover:bg-red-700 disabled:bg-neutral-300 disabled:text-neutral-500 dark:border-red-900/60 dark:bg-red-700 dark:hover:bg-red-600 dark:disabled:bg-neutral-800 dark:disabled:text-neutral-600"
                : undefined
            }
            onClick={() => void run()}
            disabled={running || !acknowledged || consumed}
            data-consumed={consumed || undefined}
          >
            {running && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            {executeLabel}
          </Button>
        </>
      }
    >
      <div className="flex flex-col gap-3">
        <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-neutral-500 dark:text-neutral-400">
          <span>来源：{SOURCE_LABEL[proposal.source]}</span>
          {!isRedis && (
            <span className="tabular-nums">
              预计影响 {proposal.estimatedRows} {isMongo ? "条文档" : "行"}
            </span>
          )}
          <span>
            {isRedis ? "逻辑库" : "数据库"}：{proposal.databaseName || "—"}
          </span>
          {proposal.undoable && (
            <span className="text-green-700 dark:text-green-400">
              执行后可以撤销（{shortcuts.label("Z", true)}）
            </span>
          )}
        </div>

        {/* AI 提议的语句：模型给的任何东西都不可信，请人逐字核对 */}
        {proposal.source === "ai" && (
          <Alert tone="warning">
            这条语句由 AI 助手提议。请逐字核对——它可能被查询结果里的文字误导；要不要执行只由你决定。
          </Alert>
        )}

        {proposal.reasons.length > 0 && (
          <section>
            <h3 className="mb-1 text-xs font-medium text-neutral-500 dark:text-neutral-400">
              为什么需要确认
            </h3>
            <ul className="list-disc space-y-0.5 pl-5 text-[13px] leading-5">
              {proposal.reasons.map((reason, index) => (
                <li key={index}>{reason}</li>
              ))}
            </ul>
          </section>
        )}

        {proposal.blacklisted.length > 0 && (
          <Alert tone="warning">
            用到了黑名单里的函数或写法：{proposal.blacklisted.join("、")}
          </Alert>
        )}

        <section>
          <h3 className="mb-1 text-xs font-medium text-neutral-500 dark:text-neutral-400">
            {isRedis ? "将要执行的命令" : isMongo ? "将要执行的操作" : "将要执行的语句"}
          </h3>
          {proposal.statements.length === 0 ? (
            <p className="text-[13px] text-neutral-500">没有语句。</p>
          ) : (
            <ol className="flex flex-col gap-1.5">
              {statements.map((statement, index) => (
                <li
                  key={index}
                  className="rounded-md border border-neutral-200 bg-neutral-50 p-2 dark:border-neutral-800 dark:bg-neutral-950/60"
                >
                  <code className="block font-mono text-xs leading-5 wrap-anywhere text-neutral-800 dark:text-neutral-200">
                    {statement}
                  </code>
                </li>
              ))}
            </ol>
          )}
          {hidden > 0 && (
            <button
              type="button"
              onClick={() => setExpanded(true)}
              className="mt-1 text-xs text-blue-700 hover:underline dark:text-blue-300"
            >
              还有 {hidden} 条，展开全部
            </button>
          )}
        </section>

        <section className="grid grid-cols-2 gap-3 text-[13px] leading-5">
          <div>
            <h3 className="mb-1 text-xs font-medium text-neutral-500 dark:text-neutral-400">
              {isRedis ? "涉及的键" : isMongo ? "涉及的集合" : "涉及的表"}
            </h3>
            {proposal.tables.length === 0 ? (
              <p className="text-neutral-500">—</p>
            ) : (
              <ul className="space-y-0.5">
                {proposal.tables.map((table) => (
                  <li key={table} className="font-mono text-xs break-all">
                    {isRedis ? (
                      <span className="font-medium">{table}</span>
                    ) : isMongo && table.includes(".") ? (
                      <>
                        <span className="font-medium">{table.slice(table.indexOf(".") + 1)}</span>
                        <span className="text-neutral-400">
                          {" "}
                          {table.slice(0, table.indexOf(".") + 1)}
                        </span>
                      </>
                    ) : (
                      <>
                        <span className="font-medium">{shortName(table)}</span>
                        {table !== shortName(table) && (
                          <span className="text-neutral-400">
                            {" "}
                            {table.slice(0, -shortName(table).length)}
                          </span>
                        )}
                      </>
                    )}
                  </li>
                ))}
              </ul>
            )}
          </div>
          <div>
            <h3 className="mb-1 text-xs font-medium text-neutral-500 dark:text-neutral-400">
              执行前的保护
            </h3>
            <ul className="list-disc space-y-0.5 pl-4">
              {proposal.protections.map((line) => (
                <li key={line}>{line}</li>
              ))}
            </ul>
          </div>
        </section>

        {phrase !== null && (
          <label className="block">
            <span className="mb-1 flex items-center gap-1.5 text-[13px] font-medium">
              <ShieldAlert className="h-4 w-4 text-amber-600 dark:text-amber-400" aria-hidden />
              请输入
              {proposal.confirmation === "table_name"
                ? isRedis
                  ? "键名"
                  : isMongo
                    ? "集合名"
                    : proposal.source === "object"
                      ? "对象名"
                      : "表名"
                : isRedis
                  ? "确认短语"
                  : "数据库名"}
              <code className="rounded bg-neutral-100 px-1 font-mono dark:bg-neutral-800">
                {phrase}
              </code>
              以确认
            </span>
            <Input
              id={CONFIRM_INPUT_ID}
              value={typed}
              onChange={(event) => setTyped(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter" && acknowledged && !running) void run();
              }}
              placeholder={phrase}
              autoComplete="off"
              spellCheck={false}
              disabled={running}
            />
          </label>
        )}

        {failure && (
          <Alert
            action={
              onRepropose ? (
                <Button size="sm" onClick={onRepropose} data-confirm-repropose>
                  {failure.kind === "unknown" ? "核对过了，重新评估" : "重新评估"}
                </Button>
              ) : undefined
            }
          >
            <p>{failure.message}</p>
            <p className="mt-1">
              {failure.kind === "expired"
                ? "这份提议已经失效，不会再被执行。"
                : failure.kind === "unknown"
                  ? "提交途中连接断开，没法确认这次修改有没有生效，它没有被自动重试。请先重新连接、核对数据，再决定要不要再来一次。"
                  : "提议是一次性的：这次没有执行成功，它已经作废。"}
              {onRepropose ? "要再试，请先重新评估。" : "请关掉这张卡片后重新发起。"}
            </p>
          </Alert>
        )}
      </div>
    </Modal>
  );
}

const CONFIRM_INPUT_ID = "safety-confirm-phrase";
