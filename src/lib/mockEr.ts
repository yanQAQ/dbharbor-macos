/**
 * ER 图的浏览器预览：与后端 `er` 模块同一套规则（范围、筛选、对上外键、挑列、分层、重心法、推开）。
 * 示例库只有几张表，图很小；目的是让界面在浏览器预览里走得通。
 */
import type { ErColumn, ErDiagram, ErEdge, ErTable, TableStructure } from "@/lib/types";
import { AppError } from "@/lib/error";
import type { IpcApi } from "@/lib/ipc";

export const ER_MAX_TABLES = 200;
export const ER_MAX_COLUMNS = 16;
const BOX_WIDTH = 220;
const HEADER_HEIGHT = 30;
const ROW_HEIGHT = 22;
const GAP_X = 90;
const GAP_Y = 40;
const MARGIN = 40;
const SWEEPS = 3;
const EXAMPLES = 5;
const MAX_FILTER = 200;

const fail = (message: string): never => {
  throw new AppError("validation", message);
};

export interface ErMockDeps {
  /** 一条连接上的表（对象树里的名字）和各自的结构；`layered` 说明对象名带不带库 / 模式。 */
  tablesOf: (id: string) => {
    layered: boolean;
    tables: { name: string; structure: TableStructure }[];
  };
  /** 数据库自己报的默认库 / 模式（MySQL 的 `SELECT DATABASE()`、PostgreSQL 的 `current_schema()`）。 */
  defaultScopeOf: (id: string) => string | null;
}

interface ErMockColumn extends ErColumn {
  /** 在这张表全部的列里的下标。 */
  at: number;
}

interface ErMockTable extends Omit<ErTable, "columns"> {
  columns: ErMockColumn[];
}

interface Link {
  fromTable: number;
  fromColumn: number;
  toTable: number;
  toColumn: number | null;
}

const label = (name: string): string => name.split(".").pop() ?? name;

/**
 * 先不分大小写比，再按原样比：同一份清单永远排出同一个次序。
 * 与后端的差别只在非 ASCII 的边角：后端按 Unicode 小写（`str::to_lowercase`），这里按 JS 的小写。
 */
const byName = (a: string, b: string): number => {
  const compare = (x: string, y: string): number => (x < y ? -1 : x > y ? 1 : 0);
  return compare(a.toLowerCase(), b.toLowerCase()) || compare(a, b);
};

/** 先按原名找，再不分大小写找；不分大小写找到的不止一张（列）时不算找到。 */
function foldedIndex(names: string[], reference: string): number | null {
  const exact = names.indexOf(reference);
  if (exact !== -1) return exact;
  const needle = reference.toLowerCase();
  const found = names.flatMap((name, index) => (name.toLowerCase() === needle ? [index] : []));
  return found.length === 1 ? (found[0] ?? null) : null;
}

/** 选出要画的表：范围里的、只要表、名字里包含筛选文字（不分大小写），按名字排序。 */
function erScopeTables(names: string[], scope: string | null, filter: string | null): string[] {
  const needle = filter?.trim() ?? "";
  const chosen = names
    .filter((name) => scope === null || name.startsWith(`${scope}.`))
    .filter((name) => needle === "" || name.toLowerCase().includes(needle.toLowerCase()));
  chosen.sort(byName);
  return chosen;
}

/** 与后端 `er::build` 同一个算法。`tables` 按名字排好。 */
function buildErDiagram(
  scope: string | null,
  filter: string | null,
  scopes: string[],
  tables: { name: string; structure: TableStructure }[],
): ErDiagram {
  const names = tables.map((table) => table.name);
  const notes: string[] = [];

  // 对上外键
  const links: Link[] = [];
  // (外键所在的表, 外键所在的列, 被引用的表)：外键指向的表不在图里。同一列上有几处就算几处
  const dangling: { table: number; column: number; target: string }[] = [];
  let nameless = 0;
  let homeless = 0;
  tables.forEach((table, index) => {
    for (const key of table.structure.foreignKeys) {
      const fromColumn = foldedIndex(
        table.structure.columns.map((column) => column.name),
        key.column,
      );
      if (fromColumn === null) {
        homeless += 1;
        continue;
      }
      const to = foldedIndex(names, key.referencesTable);
      if (to === null) {
        dangling.push({ table: index, column: fromColumn, target: key.referencesTable });
        continue;
      }
      const target = tables[to]!.structure;
      const primary = target.columns.map((column, at) => (column.primaryKey ? [at] : [])).flat();
      const toColumn =
        key.referencesColumn !== undefined
          ? foldedIndex(
              target.columns.map((column) => column.name),
              key.referencesColumn,
            )
          : primary.length === 1
            ? (primary[0] ?? null)
            : null;
      if (toColumn === null) nameless += 1;
      const duplicate = links.some(
        (link) =>
          link.fromTable === index &&
          link.fromColumn === fromColumn &&
          link.toTable === to &&
          link.toColumn === toColumn,
      );
      if (!duplicate) {
        links.push({ fromTable: index, fromColumn, toTable: to, toColumn });
      }
    }
  });

  // 挑出要列的列
  const mustShow: number[][] = tables.map(() => []);
  for (const link of links) {
    if (!mustShow[link.fromTable]!.includes(link.fromColumn))
      mustShow[link.fromTable]!.push(link.fromColumn);
    if (link.toColumn !== null && !mustShow[link.toTable]!.includes(link.toColumn))
      mustShow[link.toTable]!.push(link.toColumn);
  }
  const shown: number[][] = tables.map((table, index) => {
    const columns = table.structure.columns
      .map((_, at) => at)
      .filter((at) => mustShow[index]!.includes(at));
    for (
      let at = 0;
      at < table.structure.columns.length && columns.length < ER_MAX_COLUMNS;
      at += 1
    ) {
      if (!columns.includes(at)) columns.push(at);
    }
    return columns.sort((a, b) => a - b);
  });
  const place = (table: number, column: number): number | null => {
    const at = shown[table]!.indexOf(column);
    return at === -1 ? null : at;
  };
  const edges: ErEdge[] = links.flatMap((link) => {
    const fromColumn = place(link.fromTable, link.fromColumn);
    if (fromColumn === null) return [];
    return [
      {
        fromTable: link.fromTable,
        fromColumn,
        toTable: link.toTable,
        toColumn: link.toColumn === null ? null : place(link.toTable, link.toColumn),
      },
    ];
  });

  const laidOut: ErMockTable[] = tables.map((table, index) => ({
    name: table.name,
    label: label(table.name),
    x: 0,
    y: 0,
    width: 0,
    height: 0,
    columns: shown[index]!.map((at) => {
      const column = table.structure.columns[at]!;
      const reference = dangling.find((one) => one.table === index && one.column === at);
      return {
        at,
        name: column.name,
        declaredType: column.declaredType,
        primaryKey: column.primaryKey,
        nullable: column.nullable,
        y: 0,
        ...(reference ? { references: reference.target } : {}),
      };
    }),
    hiddenColumns: table.structure.columns.length - shown[index]!.length,
  }));
  const { width, height } = layout(laidOut, edges);

  if (dangling.length > 0) {
    const examples = dangling
      .slice(0, EXAMPLES)
      .map(
        (one) =>
          `${label(names[one.table]!)}.${tables[one.table]!.structure.columns[one.column]!.name} → ${one.target}`,
      )
      .join("，");
    const more = dangling.length > EXAMPLES ? `等 ${dangling.length} 处` : "";
    notes.push(
      `有 ${dangling.length} 处外键指向的表不在图里（在别的库或模式里、被筛选掉了，或者数据库里确实没有），没有画出关系线：${examples}${more}`,
    );
  }
  if (nameless > 0) {
    notes.push(
      `有 ${nameless} 处外键引用的是对方的复合主键或者内省里找不到的列，关系线连到对方的表头`,
    );
  }
  if (homeless > 0) {
    notes.push(`有 ${homeless} 处外键所在的列在内省里找不到，没有画出关系线`);
  }

  return {
    ...(scope === null ? {} : { scope }),
    scopes,
    ...(filter === null ? {} : { filter }),
    tables: laidOut.map(({ columns, ...table }) => ({
      ...table,
      columns: columns.map((column) => {
        // `at` 只在挑列的时候用，不发给界面
        const { at, ...rest } = column;
        void at;
        return rest;
      }),
    })),
    edges,
    width,
    height,
    boxWidth: BOX_WIDTH,
    headerHeight: HEADER_HEIGHT,
    rowHeight: ROW_HEIGHT,
    notes,
  };
}

/** 与后端 `er::layout` 同一个算法：被引用的表在左边，一层一列；纵向让外键那一行对上它引用的那一行，再从上往下推开。 */
function layout(tables: ErMockTable[], edges: ErEdge[]): { width: number; height: number } {
  const count = tables.length;
  if (count === 0) return { width: 0, height: 0 };
  for (const table of tables) {
    table.width = BOX_WIDTH;
    // 盒子里画的是表头、列出来的列，没有列出来的列占一行写个数
    const rows = Math.max(table.columns.length, 1) + (table.hiddenColumns > 0 ? 1 : 0);
    table.height = HEADER_HEIGHT + ROW_HEIGHT * rows;
  }
  const parents: number[][] = tables.map(() => []);
  const children: number[][] = tables.map(() => []);
  for (const edge of edges) {
    if (edge.fromTable === edge.toTable) continue;
    if (!parents[edge.fromTable]!.includes(edge.toTable))
      parents[edge.fromTable]!.push(edge.toTable);
    if (!children[edge.toTable]!.includes(edge.fromTable))
      children[edge.toTable]!.push(edge.fromTable);
  }

  const layer: number[] = tables.map(() => 0);
  const state: number[] = tables.map(() => 0);
  const assign = (node: number): void => {
    if (state[node] !== 0) return;
    state[node] = 1;
    let depth = 0;
    for (const parent of parents[node]!) {
      if (state[parent] === 1) continue;
      assign(parent);
      depth = Math.max(depth, layer[parent]! + 1);
    }
    layer[node] = depth;
    state[node] = 2;
  };
  for (let node = 0; node < count; node += 1) assign(node);
  const depth = Math.max(...layer);
  const order: number[][] = tables.map(() => []).slice(0, depth + 1);
  layer.forEach((level, node) => order[level]!.push(node));
  const slotsOf = (): number[] => {
    const slot: number[] = tables.map(() => 0);
    order.forEach((nodes) => nodes.forEach((node, position) => (slot[node] = position)));
    return slot;
  };
  const center = (node: number, slot: number[], neighbours: number[], target: number): number => {
    const found = neighbours
      .filter((other) => layer[other] === target)
      .map((other) => slot[other]!);
    return found.length === 0
      ? slot[node]!
      : found.reduce((sum, value) => sum + value, 0) / found.length;
  };
  for (let sweep = 0; sweep < SWEEPS; sweep += 1) {
    for (let level = 1; level <= depth; level += 1) {
      const slot = slotsOf();
      order[level]!.sort(
        (a, b) =>
          center(a, slot, parents[a]!, level - 1) - center(b, slot, parents[b]!, level - 1) ||
          slot[a]! - slot[b]!,
      );
    }
    for (let level = depth - 1; level >= 0; level -= 1) {
      const slot = slotsOf();
      order[level]!.sort(
        (a, b) =>
          center(a, slot, children[a]!, level + 1) - center(b, slot, children[b]!, level + 1) ||
          slot[a]! - slot[b]!,
      );
    }
  }

  const x: number[] = tables.map(() => 0);
  const y: number[] = tables.map(() => 0);
  const rowCenter = (table: number, column: number | null): number =>
    y[table]! +
    (column === null ? HEADER_HEIGHT / 2 : HEADER_HEIGHT + ROW_HEIGHT * column + ROW_HEIGHT / 2);
  for (let level = 0; level <= depth; level += 1) {
    const columnX = MARGIN + level * (BOX_WIDTH + GAP_X);
    let cursor = MARGIN;
    for (const node of order[level]!) {
      x[node] = columnX;
      const rows = edges
        .filter((edge) => edge.fromTable === node && layer[edge.toTable] === level - 1)
        .map((edge) => ({
          offset: HEADER_HEIGHT + ROW_HEIGHT * edge.fromColumn + ROW_HEIGHT / 2,
          target: rowCenter(edge.toTable, edge.toColumn),
        }));
      const wanted =
        level === 0 || rows.length === 0
          ? cursor
          : rows.reduce((sum, row) => sum + row.target - row.offset, 0) / rows.length;
      y[node] = Math.floor(Math.max(wanted, cursor));
      cursor = y[node]! + tables[node]!.height + GAP_Y;
    }
  }

  // 没有任何外键关系的表：按名字的次序排成网格，放在主图右边
  const linked = tables.map((_, node) => parents[node]!.length > 0 || children[node]!.length > 0);
  const isolated = tables.map((_, node) => node).filter((node) => !linked[node]);
  if (isolated.length > 0) {
    const mainRight = Math.max(
      0,
      ...tables.map((table, node) => (linked[node] ? x[node]! + table.width : 0)),
    );
    const mainBottom = Math.max(
      0,
      ...tables.map((table, node) => (linked[node] ? y[node]! + table.height : 0)),
    );
    // 平均高度取整（后端是整数除法），每一栏放几张才算得一样
    const meanHeight = Math.trunc(
      isolated.reduce((sum, node) => sum + tables[node]!.height, 0) / isolated.length,
    );
    const perColumn = Math.max(
      1,
      mainRight === 0
        ? Math.ceil(Math.sqrt((isolated.length * BOX_WIDTH) / Math.max(meanHeight, 1)))
        : Math.max(1, Math.floor((mainBottom - MARGIN + GAP_Y) / (meanHeight + GAP_Y))),
    );
    const startX = mainRight === 0 ? MARGIN : mainRight + GAP_X;
    const columns = Math.ceil(isolated.length / perColumn);
    const cursors: number[] = tables.map(() => MARGIN).slice(0, columns);
    isolated.forEach((node, position) => {
      const column = Math.floor(position / perColumn);
      x[node] = startX + column * (BOX_WIDTH + GAP_X);
      y[node] = cursors[column]!;
      cursors[column] = y[node]! + tables[node]!.height + GAP_Y;
    });
  }

  tables.forEach((table, node) => {
    table.x = x[node]!;
    table.y = y[node]!;
    table.columns.forEach((column, row) => {
      column.y = table.y + HEADER_HEIGHT + ROW_HEIGHT * row + ROW_HEIGHT / 2;
    });
  });
  return {
    width: Math.max(...tables.map((table) => table.x + table.width)) + MARGIN,
    height: Math.max(...tables.map((table) => table.y + table.height)) + MARGIN,
  };
}

export function createErMock(deps: ErMockDeps): Pick<IpcApi, "erDiagram"> {
  return {
    erDiagram: async (id, scope, filter) => {
      await new Promise((resolve) => setTimeout(resolve, 150));
      const text = filter?.trim() ?? "";
      // 按字符数计（后端是 `chars().count()`），不按 UTF-16 码元
      if (Array.from(text).length > MAX_FILTER) fail(`筛选文字最多 ${MAX_FILTER} 个字符`);
      const { layered, tables } = deps.tablesOf(id);
      // 这里用 JS 的默认排序，后端按字节序：只在非 BMP 字符的边角上不同
      const scopes = layered
        ? [...new Set(tables.map((table) => table.name.split(".")[0] ?? table.name))].sort()
        : [];
      if (scope !== null) {
        if (scopes.length === 0) fail("这个数据库没有库 / 模式这一层，不能指定范围");
        if (!scopes.includes(scope)) {
          const examples = scopes.slice(0, EXAMPLES).join("、");
          const more = scopes.length > EXAMPLES ? ` 等 ${scopes.length} 个` : "";
          fail(`没有叫「${scope}」的库 / 模式，或者它里面没有表（可以画的有 ${examples}${more}）`);
        }
      }
      // 没给范围：数据库自己报的默认库 / 模式，不在可画的范围里就用排在最前的那个
      const fallback = scopes.length > 0 ? (scopes[0] ?? null) : null;
      const reported = scopes.length > 0 ? deps.defaultScopeOf(id) : null;
      const chosen =
        scope ?? (reported !== null && scopes.includes(reported) ? reported : fallback);
      const names = erScopeTables(
        tables.map((table) => table.name),
        chosen,
        text === "" ? null : text,
      );
      if (names.length > ER_MAX_TABLES) {
        fail(
          `${names.length} 张表，超过 ER 图一次能画的 ${ER_MAX_TABLES} 张：请换一个更小的库或模式，或者按表名筛选`,
        );
      }
      return buildErDiagram(
        chosen,
        text === "" ? null : text,
        scopes,
        tables.filter((table) => names.includes(table.name)),
      );
    },
  };
}
