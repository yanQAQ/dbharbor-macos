/**
 * 把标签里的文本按语句拆开（只解析、不执行）。拆分在后端做：按连接的方言分词，
 * 字符串、注释、括号、`$$` 函数体里的分号都不会被当成语句的结尾。
 *
 * 文本一变就重新拆一趟，所以这里做了防抖，并且把结果连着"拆的是哪份文本"一起存：
 * 只有与标签当前文本一致的结果才拿来用。执行之前一律调用 `freshSplit`，不拿旧结果去执行。
 */

import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import { useEditorStore, type SplitState } from "@/stores/editor";

/** 停止输入这么久之后再把文本拆一遍。 */
const SPLIT_DELAY_MS = 250;

const timers = new Map<string, number>();

interface Job {
  doc: string;
  connectionId: string | null;
  promise: Promise<SplitState | null>;
}

const inflight = new Map<string, Job>();

/** 标签的文本或者连接变了：防抖之后重新拆分。 */
export function scheduleSplit(tabId: string): void {
  const pending = timers.get(tabId);
  if (pending !== undefined) window.clearTimeout(pending);
  timers.set(
    tabId,
    window.setTimeout(() => {
      timers.delete(tabId);
      void refreshSplit(tabId);
    }, SPLIT_DELAY_MS),
  );
}

export function cancelSplit(tabId: string): void {
  const pending = timers.get(tabId);
  if (pending !== undefined) window.clearTimeout(pending);
  timers.delete(tabId);
}

const currentTab = (tabId: string) =>
  useEditorStore.getState().tabs.find((candidate) => candidate.id === tabId) ?? null;

function splitNow(
  tabId: string,
  doc: string,
  connectionId: string | null,
): Promise<SplitState | null> {
  return (async (): Promise<SplitState | null> => {
    let split: SplitState;
    if (connectionId === null) {
      // 没选连接就不知道按哪种方言拆：什么都不标，也不能执行
      split = { connectionId, doc, parts: [], error: null };
    } else {
      try {
        split = { connectionId, doc, parts: await ipc.editorSplit(connectionId, doc), error: null };
      } catch (err) {
        // 整段拆不开：原因里写了该怎么办。不做任何猜测性的拆分
        split = { connectionId, doc, parts: [], error: errorMessage(err) };
      }
    }
    const tab = currentTab(tabId);
    // 等后端的工夫文本又变了：这份结果已经过时，不写进去（新的那一次会跟上）
    if (!tab || tab.sql !== doc || tab.connectionId !== connectionId) return null;
    useEditorStore.getState().setSplit(tabId, split);
    return split;
  })();
}

/**
 * 立刻按标签现在的文本和连接拆一遍，结果写进 store。
 * 同一份文本已经在拆时等那一次；文本变了就排在那一次后面重新拆。
 */
export function refreshSplit(tabId: string): Promise<SplitState | null> {
  const tab = currentTab(tabId);
  if (!tab) return Promise.resolve(null);
  const running = inflight.get(tabId);
  if (running && running.doc === tab.sql && running.connectionId === tab.connectionId) {
    return running.promise;
  }
  const start = (): Promise<SplitState | null> => {
    const promise = splitNow(tabId, tab.sql, tab.connectionId).finally(() => {
      if (inflight.get(tabId)?.promise === promise) inflight.delete(tabId);
    });
    inflight.set(tabId, { doc: tab.sql, connectionId: tab.connectionId, promise });
    return promise;
  };
  if (running) return running.promise.then(start, start);
  return start();
}

/** 执行之前调用：拿到与标签当前文本、当前连接一致的一份拆分结果。 */
export async function freshSplit(tabId: string): Promise<SplitState> {
  for (let attempt = 0; attempt < 5; attempt += 1) {
    const tab = currentTab(tabId);
    if (!tab) throw new Error("这个标签已经关闭了");
    const split = useEditorStore.getState().splits[tabId];
    if (split && split.doc === tab.sql && split.connectionId === tab.connectionId) return split;
    cancelSplit(tabId);
    const fresh = await refreshSplit(tabId);
    if (fresh) return fresh;
  }
  throw new Error("文本一直在变，没法确定要执行哪几句：停一下输入再执行");
}
