import type { ImportMapping, TableColumn } from "@/lib/types";

/**
 * 照名字把文件的列对到目标表的列上：先按原名，再不分大小写。
 * 文件里或表里有重名的列时不对——宁可让人自己选，也不替人选错。生成列能看不能写，不参与。
 * 返回的每一项与文件的列一一对应，是目标表列的下标；对不上的、不能写的列是 null。
 */
export function autoMapping(
  fileColumns: readonly string[],
  targetColumns: readonly TableColumn[],
): (number | null)[] {
  const writable = targetColumns
    .map((column, index) => (column.generated ? null : index))
    .filter((index): index is number => index !== null);
  const find = (name: string, fold: (text: string) => string): number | null => {
    const key = fold(name);
    const matches = writable.filter((index) => fold(targetColumns[index]!.name) === key);
    if (matches.length !== 1) return null;
    // 文件里有两个列都叫这个名字时，第一个才对得上
    const first = fileColumns.findIndex((other) => fold(other) === key);
    return first === fileColumns.indexOf(name) ? (matches[0] ?? null) : null;
  };
  return fileColumns.map((name) => {
    const exact = find(name, (text) => text);
    return exact !== null ? exact : find(name, (text) => text.toLowerCase());
  });
}

/**
 * 没有对应文件列、又不能为空、也没有默认值的列：不写它数据库多半会拒绝整批导入。
 * 这只是按内省到的信息给的提醒，真写不写得进去由数据库说了算。
 */
export function missingRequired(
  targetColumns: readonly TableColumn[],
  mapping: readonly ImportMapping[],
  autoincrement: boolean,
): TableColumn[] {
  // 主键只有一列且带自增时，它由数据库生成
  const keys = targetColumns.filter((column) => column.primaryKey);
  const generatedKey = autoincrement && keys.length === 1 ? keys[0] : null;
  return targetColumns.filter(
    (column, index) =>
      !column.nullable &&
      column.defaultValue === undefined &&
      !column.generated &&
      column !== generatedKey &&
      !mapping.some((entry) => entry.to === index),
  );
}

/** 把向导里的选择变成交给后端的映射：`targets` 与预览的列一一对应。 */
export function toMapping(
  fileColumns: readonly string[],
  targets: readonly (number | null)[],
): ImportMapping[] {
  return fileColumns.map((from, index) => ({ from, to: targets[index] ?? null }));
}
