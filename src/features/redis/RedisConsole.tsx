import { useEffect, useRef, useState, type FormEvent, type KeyboardEvent } from "react";
import { LockKeyhole, Play, Terminal, Trash2 } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Input } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { Proposal } from "@/lib/types";

export interface ConsoleEntry {
  readonly id: string;
  readonly command: string;
  readonly dbIndex: number;
  readonly status: "ok" | "error" | "written";
  readonly output: string;
  readonly meta?: string;
}

interface Props {
  connectionId: string;
  dbIndex: number;
  readOnly: boolean;
  entries: ConsoleEntry[];
  onAppend: (entry: ConsoleEntry) => void;
  onClear: () => void;
  onProposed: (proposal: Proposal, rawCommand: string) => void;
}

const QUICK_COMMANDS: readonly string[] = ["PING", "DBSIZE", "INFO server", "SCAN 0 COUNT 20"];

/** 若用户误在控制台输入 AUTH / HELLO 等凭据类命令，存入历史与日志前先脱敏参数，避免密码留在界面内存中。 */
function redactSensitiveCommand(raw: string): string {
  const match = /^([A-Za-z0-9_-]+)(\s+[\s\S]+)$/.exec(raw);
  if (!match) return raw;
  const cmd = match[1]!.toUpperCase();
  if (cmd === "AUTH" || cmd === "HELLO") {
    return `${match[1]} ***`;
  }
  return raw;
}

/**
 * Redis 安全命令控制台：
 * - L0 只读白名单命令即时执行返回；
 * - L1/L2/L3 写命令绝不直接执行，由后端返回确认提议交父组件弹出 `ConfirmCard`；
 * - KEYS / CONFIG / ACL / SELECT / 未知命令默认拒绝（fail-closed）。
 */
export function RedisConsole({
  connectionId,
  dbIndex,
  readOnly,
  entries,
  onAppend,
  onClear,
  onProposed,
}: Props) {
  const [command, setCommand] = useState("");
  const [running, setRunning] = useState(false);
  const [history, setHistory] = useState<string[]>([]);
  const [historyIndex, setHistoryIndex] = useState(-1);
  const scrollRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [entries.length]);

  const execute = async (raw: string) => {
    const trimmed = raw.trim();
    if (!trimmed || running) return;
    const safeDisplay = redactSensitiveCommand(trimmed);
    setRunning(true);
    setHistory((prev) => (prev[0] === safeDisplay ? prev : [safeDisplay, ...prev.slice(0, 49)]));
    setHistoryIndex(-1);
    try {
      const outcome = await ipc.redisConsoleRun(connectionId, trimmed);
      if (outcome.kind === "read") {
        onAppend({
          id: `${Date.now()}-${Math.random()}`,
          command: outcome.result.command,
          dbIndex,
          status: "ok",
          output: outcome.result.output,
          meta: `${outcome.result.rawType} · ${outcome.result.elapsedMs} ms`,
        });
        setCommand("");
      } else {
        onProposed(outcome.proposal, safeDisplay);
        setCommand("");
      }
    } catch (err) {
      onAppend({
        id: `${Date.now()}-${Math.random()}`,
        command: safeDisplay,
        dbIndex,
        status: "error",
        output: errorMessage(err),
      });
    } finally {
      setRunning(false);
    }
  };

  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    void execute(command);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "ArrowUp") {
      if (history.length === 0) return;
      event.preventDefault();
      const next = Math.min(historyIndex + 1, history.length - 1);
      setHistoryIndex(next);
      setCommand(history[next] ?? "");
    } else if (event.key === "ArrowDown") {
      if (historyIndex < 0) return;
      event.preventDefault();
      const next = historyIndex - 1;
      setHistoryIndex(next);
      setCommand(next < 0 ? "" : (history[next] ?? ""));
    }
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-neutral-200 px-4 py-2 dark:border-neutral-800">
        <div className="flex items-center gap-2 text-xs text-neutral-500 dark:text-neutral-400">
          <Terminal className="h-3.5 w-3.5" aria-hidden />
          <span>安全控制台 · 当前 db{dbIndex}</span>
          <span className="text-neutral-300 dark:text-neutral-700">|</span>
          <span>只读命令即时返回，写命令必须经安全闸门确认</span>
        </div>
        <div className="flex items-center gap-1.5">
          {QUICK_COMMANDS.map((sample) => (
            <button
              key={sample}
              type="button"
              disabled={running}
              onClick={() => void execute(sample)}
              className="rounded border border-neutral-200 px-1.5 py-0.5 font-mono text-[11px] text-neutral-600 hover:bg-neutral-100 disabled:opacity-50 dark:border-neutral-800 dark:text-neutral-300 dark:hover:bg-neutral-800"
            >
              {sample}
            </button>
          ))}
          {entries.length > 0 && (
            <Button size="sm" onClick={onClear}>
              <Trash2 className="h-3.5 w-3.5" aria-hidden />
              清空
            </Button>
          )}
        </div>
      </div>

      {readOnly && (
        <div className="border-b border-amber-200/70 bg-amber-50/70 px-4 py-2 text-xs text-amber-800 dark:border-amber-900/40 dark:bg-amber-950/30 dark:text-amber-300">
          <span className="inline-flex items-center gap-1.5">
            <LockKeyhole className="h-3.5 w-3.5 shrink-0" aria-hidden />
            只读连接：仅允许执行只读白名单命令（如
            GET、HGETALL、SCAN、INFO）；一切写命令将由驱动与安全闸门拦截。
          </span>
        </div>
      )}

      <div
        ref={scrollRef}
        className="flex min-h-0 flex-1 flex-col gap-2.5 overflow-y-auto p-4 font-mono text-xs"
        data-redis-console-log
      >
        {entries.length === 0 ? (
          <div className="m-auto max-w-md text-center font-sans text-xs leading-6 text-neutral-500 dark:text-neutral-400">
            <p className="font-medium text-neutral-700 dark:text-neutral-200">
              在下方输入单条 Redis 命令
            </p>
            <p className="mt-1">
              支持双引号 / 单引号包裹含空格的参数。已拦截高危或破坏会话状态的命令（如{" "}
              <code className="font-mono">KEYS</code>、<code className="font-mono">CONFIG</code>、
              <code className="font-mono">SELECT</code>）。
            </p>
          </div>
        ) : (
          entries.map((entry) => (
            <div
              key={entry.id}
              className="rounded-md border border-neutral-200 bg-neutral-50/80 p-2.5 dark:border-neutral-800 dark:bg-neutral-900/60"
            >
              <div className="flex items-center justify-between gap-2 border-b border-neutral-200/70 pb-1.5 dark:border-neutral-800/70">
                <div className="min-w-0 truncate text-neutral-800 dark:text-neutral-100">
                  <span className="mr-2 text-neutral-400">db{entry.dbIndex}&gt;</span>
                  {entry.command}
                </div>
                {entry.meta && (
                  <span
                    className={cn(
                      "shrink-0 font-sans text-[11px]",
                      entry.status === "written"
                        ? "text-green-700 dark:text-green-400"
                        : "text-neutral-400",
                    )}
                  >
                    {entry.meta}
                  </span>
                )}
              </div>
              {entry.status === "error" ? (
                <div className="mt-2 font-sans">
                  <Alert>{entry.output}</Alert>
                </div>
              ) : (
                <pre className="mt-2 max-h-64 overflow-auto whitespace-pre-wrap break-all text-neutral-700 dark:text-neutral-200">
                  {entry.output}
                </pre>
              )}
            </div>
          ))
        )}
      </div>

      <form
        onSubmit={onSubmit}
        className="flex shrink-0 items-center gap-2 border-t border-neutral-200 bg-white px-4 py-2.5 dark:border-neutral-800 dark:bg-neutral-950"
      >
        <span className="shrink-0 font-mono text-xs text-neutral-500">db{dbIndex}&gt;</span>
        <Input
          value={command}
          onChange={(event) => setCommand(event.target.value)}
          onKeyDown={onKeyDown}
          placeholder='例如 GET user:1 或 SET demo "hello" EX 60'
          className="flex-1 font-mono text-xs"
          autoComplete="off"
          spellCheck={false}
          disabled={running}
          data-redis-console-input
        />
        <Button
          variant="primary"
          type="submit"
          disabled={running || command.trim() === ""}
          data-redis-console-run
        >
          <Play className="h-3.5 w-3.5" aria-hidden />
          执行
        </Button>
      </form>
    </div>
  );
}
