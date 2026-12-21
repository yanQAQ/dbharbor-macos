import {
  CodeXml,
  Eye,
  Hash,
  SquareFunction,
  Table2,
  Workflow,
  type HarborIcon,
} from "@/components/ui/icons";
import type { DbObject, DbObjectType, ManagedKind } from "@/lib/types";

const ICONS: Record<DbObjectType, HarborIcon> = {
  table: Table2,
  view: Eye,
  index: Hash,
  trigger: CodeXml,
  function: SquareFunction,
  procedure: Workflow,
};

const LABELS: Record<DbObjectType, string> = {
  table: "表",
  view: "视图",
  index: "索引",
  trigger: "触发器",
  function: "函数",
  procedure: "存储过程",
};

export const objectIcon = (kind: DbObjectType): HarborIcon => ICONS[kind];

export const objectKindLabel = (kind: DbObjectType): string => LABELS[kind];

/** 表和视图可以展开，下面挂着它们的索引和触发器。 */
export const isContainer = (object: DbObject): boolean =>
  object.kind === "table" || object.kind === "view";

/** 独立的例程（函数 / 存储过程）：与表和视图平级展示在对象树里。 */
export const isRoutine = (object: DbObject): boolean =>
  object.kind === "function" || object.kind === "procedure";

/** 对象管理支持的可编程对象（视图、触发器、函数、存储过程）。 */
export const isManagedObject = (object: DbObject): boolean =>
  object.kind === "view" ||
  object.kind === "trigger" ||
  object.kind === "function" ||
  object.kind === "procedure";

export const asManagedKind = (kind: DbObjectType): ManagedKind | null =>
  kind === "view" || kind === "trigger" || kind === "function" || kind === "procedure"
    ? kind
    : null;

/** 展示给人看的对象名：带参数签名的 PostgreSQL 函数 / 过程显示为 `name(args)`。 */
export const objectDisplayName = (object: DbObject): string =>
  object.signature !== undefined ? `${object.name}(${object.signature})` : object.name;

/** 区分同名不同表触发器与重载函数 / 过程的稳定键值。 */
export const objectKey = (object: DbObject): string =>
  `${object.kind}:${object.table ?? ""}:${object.name}:${object.signature ?? ""}`;
