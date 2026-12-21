import { useCallback, useEffect, useRef, useState } from "react";
import { toAppError, type AppError } from "./error";

interface LoaderState<T> {
  data: T | null;
  error: AppError | null;
  loading: boolean;
  /** 手上的数据是照哪个键读回来的。 */
  key: string | null;
}

/**
 * 按某个键加载异步数据。`key` 变化或调用 `reload` 时重新加载。
 *
 * 加载函数放在 ref 里，调用方不必为了保持引用稳定而包 useCallback。
 * 键变化或组件卸载之后才到达的旧结果会被丢弃，不会盖到新数据上。
 *
 * `reload` 同一个键的时候，读回来之前手上还是原来的数据（界面上不闪一下空白的）。
 * 换了键之后也是这样——所以多给一个 `fresh`：手上的数据是不是照**现在**这个键读回来的。
 * 只是显示的话，换键之后短暂留着旧内容无妨；要把数据记进自己的状态里（照它定初始值）的地方，
 * 必须等 `fresh` 为真，不然记下的是上一个键的。
 */
export function useLoader<T>(load: (signal: AbortSignal) => Promise<T>, key: string) {
  const loaderRef = useRef(load);
  loaderRef.current = load;

  const [nonce, setNonce] = useState(0);
  const [state, setState] = useState<LoaderState<T>>({
    data: null,
    error: null,
    loading: true,
    key: null,
  });

  useEffect(() => {
    let cancelled = false;
    setState((previous) => ({ ...previous, loading: true, error: null }));
    const controller = new AbortController();
    loaderRef.current(controller.signal).then(
      (data) => {
        if (!cancelled) setState({ data, error: null, loading: false, key });
      },
      (err: unknown) => {
        if (cancelled) return;
        setState((previous) => ({ ...previous, error: toAppError(err), loading: false }));
      },
    );
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, [key, nonce]);

  const reload = useCallback(() => setNonce((current) => current + 1), []);
  return { ...state, reload, fresh: state.key === key };
}
