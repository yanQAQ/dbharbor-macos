import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useSyncExternalStore,
  type RefObject,
} from "react";
import type { QueryCache, SessionCache } from "./sessionCache";

/** 同步命中缓存，未命中、过期或主动失效时才发请求。键切换不沿用上一对象的结果。 */
export function useSessionQuery<T>(
  cache: QueryCache<T> | undefined,
  key: string | null,
  load: (signal: AbortSignal) => Promise<T>,
  preview?: () => Promise<T | null>,
) {
  const read = useRef({ load, preview });
  read.current = { load, preview };
  const subscribe = useCallback(
    (notify: () => void) => (cache && key !== null ? cache.subscribe(key, notify) : () => {}),
    [cache, key],
  );
  // 尚未发起读取时也要订阅刷新版本，避免首次挂载和清空缓存发生在同一帧时漏读。
  const snapshot = useSyncExternalStore(subscribe, () =>
    cache && key !== null ? (cache.peek(key) ?? cache.revision) : undefined,
  );
  const entry = typeof snapshot === "number" ? undefined : snapshot;
  const revision = cache?.revision;
  useEffect(() => {
    if (!cache || key === null) return;
    // 等本次挂载提交完成。严格模式的试挂载、同一帧已切走的页面都不启动任务。
    const { load: loadForKey, preview: previewForKey } = read.current;
    let active = true;
    queueMicrotask(() => {
      if (active && cache.revision === revision)
        void cache.load(key, loadForKey, false, previewForKey);
    });
    return () => {
      active = false;
    };
  }, [cache, key, revision]);
  const reload = useCallback(() => {
    if (cache && key !== null) void cache.load(key, read.current.load, true);
  }, [cache, key]);

  return {
    data: entry?.data ?? null,
    error: entry?.error ?? null,
    loading: !!cache && key !== null && (!entry || !!entry.pending),
    reload,
  };
}

export function useScrollMemory(
  cache: SessionCache,
  key: string,
  ref: RefObject<HTMLElement | null>,
  ready = true,
) {
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !ready) return;
    const saved = cache.scroll.get(key);
    el.scrollLeft = saved?.left ?? 0;
    el.scrollTop = saved?.top ?? 0;
    const save = () => {
      if (el.isConnected) cache.scroll.set(key, { left: el.scrollLeft, top: el.scrollTop });
    };
    el.addEventListener("scroll", save);
    return () => el.removeEventListener("scroll", save);
  }, [cache, key, ref, ready]);
}
