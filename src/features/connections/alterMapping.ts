/**
 * 改表对话框里的行与交给后端的改动（`AlterOp`）之间的换算。这里不拼任何 SQL：界面上改的是"想要的结构"，
 * 每一条语句都由后端按内省到的现状生成（`src-tauri/src/alter.rs`）。判断做不做得了的规则也在后端——
 * 这里只看"填完了没有"，没填完的不交上去。
 */
import type { AlterOp, TableIndex, TableColumn, TableStructure } from "@/lib/types";

/** 列的一行：现有的列带着它现在的样子；新加的列 `original` 是 null。 */
export interface ColumnRow {
  readonly original: TableColumn | null;
  name: string;
  declaredType: string;
  nullable: boolean;
  /** 默认值的写法（照 SQL 填）。空串是没有默认值。 */
  defaultValue: string;
  /** 这一行要删掉（只有现有的列能删）。 */
  removed: boolean;
}

/** 索引的一行：现有的索引，或者新加的。 */
export interface IndexRow {
  readonly original: TableIndex | null;
  /** 留空时后端按表和列另起一个名字。 */
  name: string;
  unique: boolean;
  columns: string[];
  removed: boolean;
}

/** 要加的外键。 */
export interface KeyRow {
  column: string;
  referencesTable: string;
  /** 留空是对方的主键：数据库自己认。 */
  referencesColumn: string;
}

const squash = (text: string): string => text.trim().toLowerCase().split(/\s+/).join(" ");

export function columnRows(structure: TableStructure): ColumnRow[] {
  return structure.columns.map((column) => ({
    original: column,
    name: column.name,
    declaredType: column.declaredType,
    nullable: column.nullable,
    defaultValue: column.defaultValue ?? "",
    removed: false,
  }));
}

export function indexRows(structure: TableStructure): IndexRow[] {
  return structure.indexes.map((index) => ({
    original: index,
    name: index.name,
    unique: index.unique,
    // 表达式索引的列内省里是 null：这样的索引删得掉，列那一栏空着
    columns: index.columns.flatMap((column) => (column === null ? [] : [column])),
    removed: false,
  }));
}

export const blankColumn = (): ColumnRow => ({
  original: null,
  name: "",
  declaredType: "",
  nullable: true,
  defaultValue: "",
  removed: false,
});

export const blankIndex = (): IndexRow => ({
  original: null,
  name: "",
  unique: false,
  columns: [],
  removed: false,
});

export const blankKey = (): KeyRow => ({
  column: "",
  referencesTable: "",
  referencesColumn: "",
});

/** 新加的一行一个字都没填：不算改动，也不拦着。 */
const blank = (row: ColumnRow): boolean =>
  row.original === null &&
  row.name.trim() === "" &&
  row.declaredType.trim() === "" &&
  row.defaultValue.trim() === "";

/** 改完之后这张表上的列：现有的减去要删的，加上新加的（还没起名字的不算）。 */
export const finalColumns = (rows: readonly ColumnRow[]): string[] =>
  rows.flatMap((row) => (row.removed || row.name.trim() === "" ? [] : [row.name.trim()]));

/** 还没填完的地方。后端会拒绝它们；这里先说一声，省得预览的报错来来回回。 */
export function incomplete(
  rows: readonly ColumnRow[],
  indexes: readonly IndexRow[],
  keys: readonly KeyRow[],
): string[] {
  const problems: string[] = [];
  for (const row of rows) {
    if (row.original !== null || blank(row)) continue;
    const name = row.name.trim();
    if (name === "") problems.push("有一列还没起名字");
    else if (row.declaredType.trim() === "") problems.push(`新列「${name}」还没有写类型`);
  }
  for (const index of indexes) {
    if (index.original !== null) continue;
    if (index.columns.length === 0 && index.name.trim() !== "") {
      problems.push(`新索引「${index.name.trim()}」还没有选列`);
    }
  }
  for (const key of keys) {
    if (key.column === "" || key.referencesTable === "") {
      problems.push("有一个外键还没选完（哪一列、引用哪张表）");
    }
  }
  return problems;
}

/** 交给后端的改动。只写改了的地方：没动的列、没动默认值的列都不出现在里面。 */
export function toOps(
  rows: readonly ColumnRow[],
  indexes: readonly IndexRow[],
  keys: readonly KeyRow[],
): AlterOp[] {
  const ops: AlterOp[] = [];
  for (const row of rows) {
    if (row.original === null) {
      if (!blank(row)) {
        const defaultValue = row.defaultValue.trim();
        ops.push({
          op: "add_column",
          column: {
            name: row.name.trim(),
            declaredType: row.declaredType.trim(),
            nullable: row.nullable,
            ...(defaultValue === "" ? {} : { defaultValue }),
          },
        });
      }
      continue;
    }
    if (row.removed) {
      ops.push({ op: "drop_column", name: row.original.name });
      continue;
    }
    const modify: Extract<AlterOp, { op: "modify_column" }> = {
      op: "modify_column",
      name: row.original.name,
    };
    // 类型名只差大小写和空白的，后端当作没改；清空了类型交上去，后端会报"类型不能是空的"
    const type = row.declaredType.trim();
    if (squash(type) !== squash(row.original.declaredType)) modify.declaredType = type;
    if (row.nullable !== row.original.nullable) modify.nullable = row.nullable;
    const fallback = row.defaultValue.trim();
    if (fallback !== (row.original.defaultValue?.trim() ?? "")) {
      modify.default = fallback === "" ? "drop" : { set: fallback };
    }
    if (
      modify.declaredType !== undefined ||
      modify.nullable !== undefined ||
      modify.default !== undefined
    ) {
      ops.push(modify);
    }
  }
  for (const index of indexes) {
    if (index.original !== null) {
      if (index.removed) ops.push({ op: "drop_index", name: index.original.name });
      continue;
    }
    if (index.columns.length === 0) continue;
    const name = index.name.trim();
    ops.push({
      op: "add_index",
      ...(name === "" ? {} : { name }),
      unique: index.unique,
      columns: index.columns,
    });
  }
  for (const key of keys) {
    if (key.column === "" || key.referencesTable === "") continue;
    ops.push({
      op: "add_foreign_key",
      column: key.column,
      referencesTable: key.referencesTable,
      ...(key.referencesColumn === "" ? {} : { referencesColumn: key.referencesColumn }),
    });
  }
  return ops;
}

/**
 * 把一列标成要删（或者取消）：用到它的索引一起标成要删——数据库不许删掉还在索引里的列
 * （MySQL / MariaDB 会悄悄把它从索引里摘掉）；这一批里新加的索引跟着把它从自己选的列里摘掉
 * （勾选框里已经看不到这一列了，改动里也不能留着它）。取消删列不替人把索引恢复：标成要删的索引、
 * 摘掉的列由人自己再来。
 */
export function withoutColumn(
  rows: readonly ColumnRow[],
  indexes: readonly IndexRow[],
  name: string,
  removed: boolean,
): { rows: ColumnRow[]; indexes: IndexRow[] } {
  return {
    rows: rows.map((row) => (row.original?.name === name ? { ...row, removed } : row)),
    indexes: removed
      ? indexes.map((index) => {
          if (index.original === null) {
            return index.columns.includes(name)
              ? { ...index, columns: index.columns.filter((one) => one !== name) }
              : index;
          }
          // 主键的索引删不了（主键里的列后端也不让删）
          return index.original.origin !== "pk" && index.original.columns.includes(name)
            ? { ...index, removed: true }
            : index;
        })
      : [...indexes],
  };
}
