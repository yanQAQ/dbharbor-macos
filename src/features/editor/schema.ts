/**
 * 补全用的结构（全部表与视图的列名）。每条连接取一次就缓存；写语句执行过之后
 * 表结构可能变了，调用 `invalidateSchema` 让它重新取。取不到时只补关键字，不影响编辑。
 * 连同"不带库名 / 模式名的表名默认在哪个库 / 模式里"一起取：这个由数据库自己报，
 * 不按"哪个模式下表最多"去猜（别的模式下表更多的库很常见，一猜就补不出表名）。
 */

import { useEffect, useSyncExternalStore } from "react";
import { ipc } from "@/lib/ipc";
import type { SchemaEntry } from "@/lib/types";
import { defaultSchemaOf } from "./shared";

const cache = new Map<string, SchemaEntry[]>();
/** 数据库自己报的默认库 / 模式；取过之后才有（值可能是 null：没有默认的）。 */
const defaults = new Map<string, string | null>();
const inflight = new Map<string, Promise<SchemaEntry[]>>();
/** 取过且失败了的：不反复重试，等下一次失效或者重新打开编辑器。 */
const failed = new Set<string>();
const listeners = new Set<() => void>();
/** 缓存变过几次：订阅的一方靠它知道该重新取了。 */
let version = 0;

const notify = (): void => {
  version += 1;
  for (const listener of listeners) listener();
};

const subscribe = (listener: () => void): (() => void) => {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
};

function loadSchema(connectionId: string): Promise<SchemaEntry[]> {
  const cached = cache.get(connectionId);
  if (cached) return Promise.resolve(cached);
  const running = inflight.get(connectionId);
  if (running) return running;
  const task = ipc.editorSchema(connectionId).then(
    (entries) => {
      cache.set(connectionId, entries);
      failed.delete(connectionId);
      notify();
      // 默认的库 / 模式另取：取不到不影响补全（退回到按表的数量猜）
      void ipc
        .editorDefaultSchema(connectionId)
        .then((name) => {
          defaults.set(connectionId, name);
          notify();
        })
        .catch(() => {});
      return entries;
    },
    () => {
      // 补全拿不到结构只是少提示几项：不弹错误，按"只有关键字"处理
      failed.add(connectionId);
      notify();
      return [] as SchemaEntry[];
    },
  );
  inflight.set(
    connectionId,
    task.finally(() => {
      if (inflight.get(connectionId) === task) inflight.delete(connectionId);
    }),
  );
  return task;
}

/** 这条连接上的结构变了（执行过写语句、用户按了刷新）：丢掉缓存，用到的标签会重新取。 */
export function invalidateSchema(connectionId?: string): void {
  if (connectionId) {
    cache.delete(connectionId);
    defaults.delete(connectionId);
    failed.delete(connectionId);
  } else {
    cache.clear();
    defaults.clear();
    failed.clear();
  }
  notify();
}

/** 某条连接的补全结构；还没取到时为 null。`connected` 为假时不取（没连接的库取不到）。 */
export function useSchema(connectionId: string | null, connected: boolean): SchemaEntry[] | null {
  // 订阅的是"缓存变过几次"：取到了、被清掉了都会重画，下面的 effect 也跟着再看一眼
  const seen = useSyncExternalStore(subscribe, () => version);

  useEffect(() => {
    if (connectionId && connected && !cache.has(connectionId) && !failed.has(connectionId)) {
      void loadSchema(connectionId);
    }
  }, [connectionId, connected, seen]);

  return connectionId ? (cache.get(connectionId) ?? null) : null;
}

/**
 * 这条连接上不带库名 / 模式名的表名默认在哪个库 / 模式里：数据库报的那个；
 * 还没取到（或者数据库说没有）时按表的数量猜一个。
 */
export function useDefaultSchema(
  connectionId: string | null,
  entries: SchemaEntry[] | null,
): string | null {
  // 订阅的是"缓存变过几次"：默认的库 / 模式取回来时会重画
  useSyncExternalStore(subscribe, () => version);
  const guessed = entries ? defaultSchemaOf(entries) : null;
  if (connectionId === null) return guessed;
  return defaults.get(connectionId) ?? guessed;
}
