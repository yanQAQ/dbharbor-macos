import { toAppError, type AppError } from "./error";
import type {
  ColumnFilter,
  DbObject,
  ErDiagram,
  PageCursor,
  ResultSet,
  SchemaEntry,
  SortSpec,
  TableStructure,
} from "./types";

interface Snapshot<T> {
  data: T | null;
  error: AppError | null;
  updated: number;
  pending?: AbortController;
}

/** 每个会话独立。读取中的条目本身就是请求凭据，失效前发出的请求不能写回新条目。 */
export class QueryCache<T> {
  revision = 0;
  private readonly entries = new Map<string, Snapshot<T>>();
  private readonly listeners = new Map<string, Set<() => void>>();
  private readonly expiry = new Map<string, ReturnType<typeof setTimeout>>();

  constructor(
    private readonly limit: number,
    private readonly ttl = 120_000,
    private readonly mode: "metadata" | "rows" = "metadata",
    private readonly retain: (data: T) => boolean = () => true,
  ) {}

  private remove(key: string) {
    clearTimeout(this.expiry.get(key));
    this.expiry.delete(key);
    this.entries.delete(key);
  }

  peek(key: string) {
    const entry = this.entries.get(key);
    if (
      this.mode === "rows" &&
      entry?.data &&
      !this.listeners.has(key) &&
      Date.now() - entry.updated >= this.ttl
    ) {
      return undefined;
    }
    return entry;
  }

  subscribe(key: string, notify: () => void) {
    if (!this.peek(key)) this.remove(key);
    clearTimeout(this.expiry.get(key));
    this.expiry.delete(key);
    const set = this.listeners.get(key) ?? new Set();
    this.listeners.set(key, set);
    set.add(notify);
    return () => {
      set.delete(notify);
      if (set.size) return;
      this.listeners.delete(key);
      const entry = this.entries.get(key);
      if (entry?.pending && this.mode === "rows") {
        this.remove(key);
        entry.pending.abort();
      } else if (entry && (entry.error || (entry.data !== null && !this.retain(entry.data)))) {
        this.remove(key);
      } else if (entry && this.mode === "rows") {
        // 到期后释放不在屏幕上的数据，不打断用户正在编辑的网格。
        const remaining = entry.updated + this.ttl - Date.now();
        if (remaining <= 0) this.remove(key);
        else
          this.expiry.set(
            key,
            setTimeout(() => this.remove(key), remaining),
          );
      }
      this.trim();
    };
  }

  private trim() {
    for (const key of this.entries.keys()) {
      if (this.entries.size <= this.limit) break;
      if (!this.listeners.has(key)) this.remove(key);
    }
  }

  private publish(key: string, value: Snapshot<T>) {
    this.remove(key);
    this.entries.set(key, value);
    this.trim();
    this.listeners.get(key)?.forEach((notify) => notify());
  }

  async load(
    key: string,
    read: (signal: AbortSignal) => Promise<T>,
    force = false,
    preview?: () => Promise<T | null>,
  ) {
    const previous = this.peek(key);
    if (!force && previous) {
      if (previous.pending) return;
      if (!previous.error && Date.now() - previous.updated < this.ttl) {
        this.entries.delete(key);
        this.entries.set(key, previous);
        return;
      }
    }
    previous?.pending?.abort();
    const pending = new AbortController();
    // 元数据到期后先展示旧值，行数据过期后必须重新读取。
    const data = this.mode === "rows" ? null : (previous?.data ?? null);
    let entry: Snapshot<T> = { data, error: null, updated: 0, pending };
    this.publish(key, entry);
    // 磁盘预览与实时读取并行。只接受首次加载中先到的预览，绝不标记为新鲜。
    if (preview && !force && !previous && this.revision === 0 && this.mode === "metadata") {
      void preview()
        .then((cached) => {
          if (cached !== null && this.peek(key) === entry) {
            entry = { ...entry, data: cached };
            this.publish(key, entry);
          }
        })
        .catch(() => {
          /* 本机缓存不可用时继续等实时结果。 */
        });
    }
    try {
      const value = await read(pending.signal);
      if (this.peek(key) === entry) {
        this.publish(key, { data: value, error: null, updated: Date.now() });
      }
    } catch (err) {
      if (this.peek(key) === entry) {
        this.publish(key, { data: null, error: toAppError(err), updated: 0 });
      }
    }
  }

  clear() {
    this.revision++;
    const old = [...this.entries.values()];
    this.entries.clear();
    for (const timer of this.expiry.values()) clearTimeout(timer);
    this.expiry.clear();
    for (const entry of old) entry.pending?.abort();
    this.listeners.forEach((set) => set.forEach((notify) => notify()));
  }
}

export interface GridView {
  countRows: boolean;
  pageSize: number;
  page: number;
  cursor: PageCursor | null;
  sort: SortSpec | null;
  filters: ColumnFilter[];
}

/** 只在标签存活期间保存有限数量的浏览位置。 */
export class ViewMemory<T> extends Map<string, T> {
  override set(key: string, value: T) {
    this.delete(key);
    super.set(key, value);
    if (this.size > 48) this.delete(this.keys().next().value!);
    return this;
  }
}

// 大字段和宽表只在正在查看时持有，避免为了计量内存再次序列化整个结果。
function smallPage(result: ResultSet) {
  let remaining = 2_000_000;
  for (const row of result.rows) {
    for (const cell of row.key) remaining -= 40 + (cell.value?.length ?? 0);
    for (const cell of row.cells) {
      remaining -= 40 + (cell.value?.length ?? 0);
      if (remaining < 0) return false;
    }
  }
  return true;
}

export class SessionCache {
  constructor(readonly previews = false) {}
  /** 等待上次失效处理完毕，防止把刚取回的新清单一同清掉。 */
  invalidating: Promise<void> | undefined;

  readonly objects = new QueryCache<DbObject[]>(1);
  readonly structures = new QueryCache<TableStructure>(64);
  readonly definitions = new QueryCache<string>(48);
  readonly diagrams = new QueryCache<ErDiagram>(4);
  readonly completion = new QueryCache<SchemaEntry[]>(1);
  readonly defaults = new QueryCache<string | null>(1);
  readonly rows = new QueryCache<ResultSet>(4, 15_000, "rows", smallPage);

  readonly grids = new ViewMemory<GridView>();
  readonly scroll = new ViewMemory<{ left: number; top: number }>();
  tree = { query: "", expanded: new Set<string>() as ReadonlySet<string> };
  er: { scope: string | null; filterDraft: string; filter: string | null } = {
    scope: null,
    filterDraft: "",
    filter: null,
  };
  readonly cameras = new ViewMemory<{ left: number; top: number; zoom: number }>();

  refresh() {
    this.objects.clear();
    this.structures.clear();
    this.definitions.clear();
    this.diagrams.clear();
    this.completion.clear();
    this.defaults.clear();
    this.rows.clear();
  }
}
