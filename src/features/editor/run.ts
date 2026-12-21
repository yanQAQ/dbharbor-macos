import { currentTranslation as t } from "@/lib/useTranslate";
import { trackJob, newJobId } from "@/stores/jobs";
import { useUiStore } from "@/stores/ui";
/**
 * 编辑器的执行引擎：把拆好的语句逐句交给闸门（`safetyRunSql`），把每一步的结果写进 store。
 *
 * 这里是前端唯一一处调用 `safetyRunSql` 的地方，几条规矩：
 *
 * - 每次只交一句，交的是用户写的那一句原文（拆分时给的位置切出来的）；
 * - 只读语句由闸门直接返回结果；写语句闸门只返回提议，**停下等用户在确认卡片上决定**，
 *   放弃就停在这里、后面的语句不再执行；
 * - 任何一句不让执行（拆分时就看得出的拒绝），整段一句都不执行；
 * - 一句失败（报错、被拒、结果未知）就停，后面的不执行；
 * - 确认卡片上的操作失败之后这份提议就作废了（提议是一次性的）：卡片上只能"重新评估"，
 *   这里按同一句原文再向闸门要一份新的提议，不会拿旧的提议去重试；
 * - 等确认的时候标签被关掉了，这份提议叫后端作废，后面的语句不再执行；
 * - `blocked` 的原因、数据库的报错原文本来就是要给用户看的，原样保留。
 */

import { isUnknownOutcome, toAppError } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { ExecutionReport, HistoryOutcome, Proposal, SqlOutcome, SqlPart } from "@/lib/types";
import { useConnectionsStore } from "@/stores/connections";
import { useEditorStore, type Run, type SplitState, type StatementRun } from "@/stores/editor";
import { toast } from "@/stores/toast";
import { useWorkspaceStore } from "@/stores/workspace";
import { isWrite, statementAt, type RunKind } from "./shared";
import { freshSplit } from "./split";

let runSeq = 1;

const statusOutcome: Partial<Record<StatementRun["status"], HistoryOutcome>> = {
  done: "ok",
  failed: "error",
  blocked: "blocked",
  unknown: "unknown",
};

/** 把一句的结果写进查询历史。存不进去只提示一次，不影响执行。 */
async function record(connectionId: string | null, statement: StatementRun): Promise<void> {
  const outcome = statusOutcome[statement.status];
  if (!outcome || connectionId === null) return;
  try {
    await ipc.editorHistoryAdd({
      connectionId,
      sql: statement.sql,
      outcome,
      durationMs: statement.elapsedMs ?? 0,
      rows:
        statement.status === "done"
          ? (statement.result?.rows.length ?? statement.report?.rowsAffected ?? null)
          : null,
      error: statement.status === "done" ? null : statement.error,
    });
    useEditorStore.getState().bumpHistory();
  } catch {
    // 历史存不下来不影响执行；本地存储不可用的原因在界面上另有说明
  }
}

const connecting = new Map<string, Promise<void>>();
export async function ensureConnected(connectionId: string): Promise<void> {
  const workspace = useWorkspaceStore.getState();
  if (!workspace.tabs.some((tab) => tab.connectionId === connectionId)) {
    let pending = connecting.get(connectionId);
    if (!pending) {
      pending = workspace.openTab(connectionId).finally(() => connecting.delete(connectionId));
      connecting.set(connectionId, pending);
    }
    await pending;
  }
}

function awaitConfirmation(tabId: string, proposal: Proposal): Promise<Decision> {
  return new Promise((resolve) => {
    useEditorStore.getState().setAwaiting(tabId, {
      proposal,
      settle: (decision) => {
        // 有了决定，卡片就收起（执行引擎接着往下走）
        useEditorStore.getState().setAwaiting(tabId, null);
        resolve(decision);
      },
    });
  });
}

/** 写语句真正执行的时长：取变更记录里的起止时间，不含用户看卡片、做决定的那段时间。 */
async function executionTime(changeId: string, fallback: number): Promise<number> {
  try {
    const detail = await ipc.safetyChangeDetail(changeId);
    if (detail.finishedAt !== null) return Math.max(0, detail.finishedAt - detail.createdAt);
  } catch {
    // 记录读不到（或者还没写完）：用本地量到的时间
  }
  return Math.round(fallback);
}

const stillOpen = (tabId: string): boolean =>
  useEditorStore.getState().tabs.some((candidate) => candidate.id === tabId);

const statementOf = (part: SqlPart, index: number): StatementRun => ({
  index,
  sql: part.sql,
  verb: part.verb,
  write: isWrite(part),
  status: "pending",
  elapsedMs: null,
  result: null,
  report: null,
  error: null,
  unknown: false,
});

type Decision = ExecutionReport | "cancelled" | "repropose";

/**
 * 跑一句，把结果写进 `statement`。返回 `"stop"` 表示后面的语句不执行了
 * （这句失败、被拒、结果未知，或者用户放弃了这次写操作）；`"closed"` 表示标签在执行途中被关掉了。
 * 记下的耗时是闸门评估和数据库执行的时间，不含等用户确认的时间。
 */
async function runStatement(
  tabId: string,
  statement: StatementRun,
  connectionId: string,
  publish: () => void,
): Promise<"next" | "stop" | "closed"> {
  statement.startedAt = Date.now();
  if (!statement.write) statement.jobId = newJobId();
  statement.status = "running";
  publish();
  let keepGoing: "next" | "stop" | "closed" = "next";
  // 这一句花掉的时间：评估、执行各量各的，用户看卡片的时间不算
  let elapsed = 0;
  // 最近一次等用户确认的提议：标签在等的时候被关掉了，要叫后端把它作废
  let lastProposal: string | null = null;
  try {
    let decision: Decision = "cancelled";
    let outcome: SqlOutcome;
    // 确认卡片上的操作失败之后那份提议就作废了：按同一句原文重新评估，直到用户执行或放弃
    while (true) {
      const startedAt = performance.now();
      const jobId = statement.jobId;
      const submit = () => ipc.safetyRunSql(connectionId, "editor", statement.sql, [], jobId);
      try {
        const tab = useEditorStore.getState().tabs.find((t) => t.id === tabId);
        outcome = jobId
          ? await trackJob(
              { id: jobId, kind: "query", tabId, title: tab?.title ?? t("editor.queryTitle") },
              submit,
            )
          : await submit();
      } finally {
        elapsed += performance.now() - startedAt;
      }
      if (!stillOpen(tabId)) {
        if (outcome.kind === "proposal")
          void ipc.safetyDiscard(outcome.proposal.id).catch(() => {});
        return "closed";
      }
      if (outcome.kind !== "proposal") break;
      statement.status = "awaiting";
      publish();
      lastProposal = outcome.proposal.id;
      decision = await awaitConfirmation(tabId, outcome.proposal);
      if (decision !== "repropose") break;
      statement.status = "running";
      publish();
    }
    if (outcome.kind === "results") {
      statement.status = "done";
      statement.result = outcome.results[0] ?? null;
    } else if (typeof decision === "object") {
      statement.status = "done";
      statement.report = decision;
      elapsed = await executionTime(decision.changeId, elapsed);
    } else {
      // 用户放弃了这次写操作：停在这里
      statement.status = "cancelled";
      keepGoing = "stop";
    }
  } catch (err) {
    const error = toAppError(err);
    statement.unknown = isUnknownOutcome(err);
    // 闸门的拒绝原因、数据库的报错原文本来就是要给用户看的，原样保留
    statement.error = error.message;
    statement.status =
      error.code === "cancelled"
        ? "cancelled"
        : error.code === "blocked"
          ? "blocked"
          : statement.unknown
            ? "unknown"
            : "failed";
    keepGoing = "stop";
  }
  statement.elapsedMs = Math.round(elapsed);
  // 等用户确认的这段时间里标签可能被关掉了：关掉了就不再往 store 里写这个标签的东西
  if (!stillOpen(tabId)) {
    // 卡片跟着标签一起没了，这份提议不会再有人确认：叫后端作废它，不让它挂到过期
    // （卡片上的"放弃"是自己作废的；关标签绕过了卡片，所以在这里补上）
    if (lastProposal !== null) void ipc.safetyDiscard(lastProposal).catch(() => {});
    return "closed";
  }
  publish();
  void record(connectionId, statement);
  return keepGoing;
}

/**
 * 逐句执行 `parts`。`tabId` 的标签在执行期间被关掉时立即停止。
 * 返回这次执行的编号；什么都没执行时返回 0。
 */
export async function runStatements(tabId: string, parts: SqlPart[]): Promise<number> {
  const store = useEditorStore.getState();
  const tab = store.tabs.find((candidate) => candidate.id === tabId);
  if (!tab || store.running[tabId] || parts.length === 0) return 0;

  const run: Run = {
    id: runSeq++,
    startedAt: Date.now(),
    connectionId: tab.connectionId,
    statements: parts.map(statementOf),
    finished: false,
  };
  // 语句对象在原地改状态；发布时换一个新的执行对象和一个新的语句数组，订阅的一方才会重画
  const publish = (): void =>
    useEditorStore.getState().setRun(tabId, { ...run, statements: [...run.statements] });
  store.setRun(tabId, run);
  store.setRunning(tabId, true);

  // 预检：拆分时就能看出不允许执行的语句，整段一句都不执行（与闸门对整段脚本的规矩一致）
  const refused = run.statements.filter((statement) => parts[statement.index]?.refused != null);
  if (refused.length > 0) {
    for (const statement of run.statements) {
      const reason = parts[statement.index]?.refused;
      if (reason != null) {
        statement.status = "blocked";
        statement.error = reason;
        statement.elapsedMs = 0;
        void record(run.connectionId, statement);
      } else {
        statement.status = "skipped";
      }
    }
    run.finished = true;
    publish();
    store.setRunning(tabId, false);
    return run.id;
  }

  const connectionId = run.connectionId;
  try {
    // 第一句顶替整段报错：连不上（或者没选连接）时一句都不执行
    const failFirst = (message: string): void => {
      const first = run.statements[0] as StatementRun;
      first.status = "failed";
      first.error = message;
      first.elapsedMs = Date.now() - run.startedAt;
      for (const statement of run.statements.slice(1)) statement.status = "skipped";
    };
    let ready = false;
    if (connectionId === null) {
      failFirst(t("editor.noConnection"));
    } else {
      try {
        if (useWorkspaceStore.getState().tabs.some((t) => t.connectionId === connectionId)) {
          ready = true;
        } else {
          const id = newJobId();
          run.connectingId = id;
          publish();
          let cancelPending!: () => void;
          const cancelled = new Promise<false>((resolve) => {
            cancelPending = () => resolve(false);
          });
          ready = await trackJob(
            { id, kind: "query", tabId, title: tab.title, cancelPending },
            () => Promise.race([ensureConnected(connectionId).then(() => true), cancelled]),
          );
          delete run.connectingId;
          if (!ready) {
            failFirst(t("editor.notSent"));
            const first = run.statements[0];
            if (first) first.status = "cancelled";
          }
        }
      } catch (err) {
        delete run.connectingId;
        failFirst(t("editor.connectError", { error: toAppError(err).message }));
      }
    }
    if (ready) {
      for (const statement of run.statements) {
        if (!stillOpen(tabId)) return run.id;
        const verdict = await runStatement(tabId, statement, connectionId ?? "", publish);
        if (verdict === "closed") return run.id;
        if (verdict === "stop") {
          for (const rest of run.statements.slice(statement.index + 1)) {
            if (rest.status === "pending") rest.status = "skipped";
          }
          break;
        }
      }
    }
  } finally {
    if (stillOpen(tabId)) {
      run.finished = true;
      publish();
      useEditorStore.getState().setRunning(tabId, false);
      const ui = useUiStore.getState();
      if (
        Date.now() - run.startedAt >= 3000 &&
        (ui.activeView !== "editor" || useEditorStore.getState().activeId !== tabId)
      ) {
        const failed = run.statements.some((s) =>
          ["failed", "unknown", "blocked"].includes(s.status),
        );
        const cancelled = run.statements.some((s) => s.status === "cancelled");
        toast(
          t(failed ? "editor.failed" : cancelled ? "editor.cancelled" : "editor.finished", {
            name: tab.title,
          }),
          failed ? "error" : "info",
          {
            label: t("editor.results"),
            onClick: () => {
              const state = useEditorStore.getState();
              if (state.runs[tabId]?.id === run.id) {
                state.setActive(tabId);
                ui.navigate("editor");
              }
            },
          },
        );
      }
    }
  }
  return run.id;
}

/** 把“执行”快捷键要跑的那几句找出来。找不出来时提示原因，什么都不执行。 */
export async function partsFor(
  kind: RunKind,
  tabId: string,
  selected: string,
): Promise<SqlPart[] | null> {
  const tab = useEditorStore.getState().tabs.find((candidate) => candidate.id === tabId);
  if (!tab || tab.connectionId === null) {
    toast(t("editor.noConnection"), "error");
    return null;
  }
  if (kind === "selection") {
    if (selected.trim() === "") {
      toast(t("editor.needSelection"), "info");
      return null;
    }
    return ipc.editorSplit(tab.connectionId, selected);
  }
  const split: SplitState = await freshSplit(tabId);
  if (split.error) {
    // 后端的原话里已经写了该怎么办（选中那一句再执行，或者拆成几个脚本）
    toast(split.error, "error");
    return null;
  }
  if (kind === "all") {
    if (split.parts.length === 0) toast(t("editor.nothing"), "info");
    return split.parts;
  }
  const index = statementAt(split.parts, tab.cursor);
  if (index < 0) {
    toast(t("editor.cursor"), "info");
    return null;
  }
  const text = split.parts[index]?.sql ?? "";
  if (kind === "current") return split.parts[index] ? [split.parts[index] as SqlPart] : [];
  // EXPLAIN 也是一句交给闸门的 SQL：由闸门判断它是只读的还是会真的执行（EXPLAIN ANALYZE）。
  // SQLite 看执行计划要写 EXPLAIN QUERY PLAN（光写 EXPLAIN 给的是字节码）
  const dialect = useConnectionsStore
    .getState()
    .connections.find((candidate) => candidate.id === tab.connectionId)?.kind;
  if (dialect === "mssql") {
    toast(t("editor.mssql"), "info");
    return null;
  }
  const plan = dialect === "sqlite" ? "EXPLAIN QUERY PLAN" : "EXPLAIN";
  return ipc.editorSplit(tab.connectionId, `${plan} ${text}`);
}

/**
 * 执行当前标签里的一句、选中的部分、整段脚本，或者给当前这句加 EXPLAIN。
 * 有选中内容时"执行当前"执行的是选中的部分。
 */
export async function execute(kind: RunKind, tabId: string, selected: string): Promise<void> {
  if (useEditorStore.getState().running[tabId]) return;
  try {
    const parts = await partsFor(
      kind === "current" && selected.trim() !== "" ? "selection" : kind,
      tabId,
      selected,
    );
    if (parts && parts.length > 0) await runStatements(tabId, parts);
  } catch (err) {
    toast(toAppError(err).message, "error");
  }
}
