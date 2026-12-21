import { useRef } from "react";
import { Copy } from "@/components/ui/icons";
import { Button } from "@/components/ui/Button";
import { Loading } from "@/components/ui/Loading";
import type { WorkspaceTab } from "@/stores/workspace";
import { copyText } from "./valueFormat";
import { LoadError } from "./LoadError";
import { ipc } from "@/lib/ipc";
import type { DbObject } from "@/lib/types";
import { useScrollMemory, useSessionQuery } from "@/lib/useSessionQuery";
import { toast } from "@/stores/toast";

/** "DDL"页：对象的建表 / 视图 / 索引 / 触发器 / 函数 / 存储过程定义语句，只读。 */
export function DdlTab({ tab, object }: { tab: WorkspaceTab; object: DbObject }) {
  const { connectionId } = tab;
  const key = JSON.stringify([object.kind, object.table, object.name, object.signature]);
  const {
    data: ddl,
    error,
    reload,
  } = useSessionQuery(tab.cache.definitions, key, () => ipc.objectDdl(connectionId, object));
  const ref = useRef<HTMLPreElement>(null);
  useScrollMemory(tab.cache, `ddl:${key}`, ref, !!ddl);

  const copy = async () => {
    if (!ddl) return;
    const ok = await copyText(ddl);
    toast(ok ? "已复制到剪贴板" : "复制失败", ok ? "success" : "error");
  };

  return (
    <div className="flex h-full flex-col">
      <div className="flex shrink-0 justify-end px-4 py-2">
        <Button onClick={() => void copy()} disabled={!ddl}>
          <Copy className="h-4 w-4" aria-hidden />
          复制
        </Button>
      </div>
      {!ddl && error && (
        <div className="px-4">
          <LoadError error={error} connectionId={connectionId} onRetry={reload} />
        </div>
      )}
      {ddl ? (
        <pre
          ref={ref}
          className="min-h-0 flex-1 px-5 pb-5 font-mono text-xs leading-5 wrap-anywhere text-neutral-800 dark:text-neutral-200"
        >
          {ddl}
        </pre>
      ) : (
        !error && <Loading label="正在读取对象定义…" />
      )}
    </div>
  );
}
