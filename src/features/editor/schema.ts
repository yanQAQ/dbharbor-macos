import { useMemo } from "react";
import { ipc } from "@/lib/ipc";
import { useSessionQuery } from "@/lib/useSessionQuery";
import type { WorkspaceTab } from "@/stores/workspace";
import { defaultSchemaOf } from "./shared";

/** 补全与工作区共享会话和失效时机。拿不到默认模式时才按表数量猜测。 */
export function useSchema(tab: WorkspaceTab | undefined) {
  const { data: schema } = useSessionQuery(tab?.cache.completion, "columns", () =>
    ipc.editorSchema(tab!.connectionId),
  );
  const { data: current } = useSessionQuery(tab?.cache.defaults, "default", () =>
    ipc.editorDefaultSchema(tab!.connectionId),
  );
  const defaultSchema = useMemo(
    () => current ?? (schema ? defaultSchemaOf(schema) : null),
    [current, schema],
  );
  return { schema, defaultSchema };
}
