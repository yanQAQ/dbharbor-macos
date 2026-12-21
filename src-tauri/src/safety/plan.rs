//! 把一次写操作翻译成事务计划：读哪些行的镜像、写哪些语句、留底怎么对应到行。
//!
//! 这里只做纯计算，不碰数据库也不碰审计库，所以每一种写法都能用单元测试把计划逐步核对清楚。
//! 真正的执行顺序（先留底、后写入、再读回）由 `drivers::guard` 的步骤机保证。

use crate::{
    drivers::{
        grid::RowLocator,
        guard::{
            image_clause, Affect, Expect, InsertCapture, Locate, ReadManyStep, ReadStep, TxPlan,
            TxStep, WriteStep,
        },
        pg_param_text, BuiltStatement, Captured, CellKind, DbCell, DbValue, Dialect, DriverResult,
        ImageTable, StatementKind, TableChangeset,
    },
    error::{AppError, ErrorCode},
    sql::{self, Analyzed},
};

use super::audit::{ImageSet, OpKind, RowRecord};

/// 镜像登记：事务里的哪些槽位放着一张表的写前 / 写后镜像，它们怎么对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSpec {
    pub table: usize,
    pub kind: OpKind,
    pub before: Option<usize>,
    /// 写后镜像的槽位，按下标与写前镜像一一对应。
    pub after: Vec<usize>,
    /// 写后镜像读不回来时为假：这条记录不能再被撤销（但撤销它本身仍然可行）。
    pub after_known: bool,
}

/// 一次写操作的完整安排。
#[derive(Debug, Clone)]
pub struct Arrangement {
    pub plan: TxPlan,
    pub images: Vec<ImageSpec>,
    /// 给人看的语句，与计划里的写语句一一对应。
    pub display: Vec<String>,
    pub kind: &'static str,
}

impl Arrangement {
    /// 按计划来看，这次操作执行完能不能撤销：每一组镜像的写前、写后镜像都有来源。
    pub fn expected_undoable(&self) -> bool {
        !self.images.is_empty()
            && self.images.iter().all(|spec| match spec.kind {
                OpKind::Update => spec.before.is_some() && !spec.after.is_empty(),
                OpKind::Insert => spec.after_known && !spec.after.is_empty(),
                OpKind::Delete => spec.before.is_some(),
            })
    }

    pub fn images_of(&self, captured: &Captured) -> Vec<ImageSet> {
        self.images
            .iter()
            .map(|spec| {
                let table = &self.plan.tables[spec.table];
                ImageSet {
                    table: table.name.clone(),
                    columns: table
                        .info
                        .columns
                        .iter()
                        .map(|column| column.name.clone())
                        .collect(),
                    kind: spec.kind,
                    before: spec
                        .before
                        .map(|slot| records(table, &captured.slots[slot]))
                        .unwrap_or_default(),
                    after: if spec.after_known {
                        spec.after
                            .iter()
                            .flat_map(|&slot| records(table, &captured.slots[slot]))
                            .collect()
                    } else {
                        Vec::new()
                    },
                }
            })
            .collect()
    }

    /// 留底是否完整到可以逐行撤销：每一组镜像的写前、写后都能对上。
    pub fn undoable(images: &[ImageSet]) -> bool {
        !images.is_empty()
            && images.iter().all(|set| match set.kind {
                OpKind::Update => !set.before.is_empty() && set.before.len() == set.after.len(),
                OpKind::Insert => !set.after.is_empty() && set.before.is_empty(),
                OpKind::Delete => !set.before.is_empty() && set.after.is_empty(),
            })
    }
}

fn records(table: &ImageTable, rows: &[Vec<DbCell>]) -> Vec<RowRecord> {
    rows.iter()
        .map(|row| RowRecord {
            key: table.key_of(row),
            cells: row[..table.visible()].to_vec(),
        })
        .collect()
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn internal(message: &str) -> AppError {
    AppError::internal(message)
}

fn column_index(table: &ImageTable, name: &str) -> DriverResult<usize> {
    table
        .info
        .columns
        .iter()
        .position(|column| column.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| invalid(format!("表「{}」里没有列「{name}」", table.name)))
}

/// 闸门自己生成的语句（撤销、放回）给人看的文本。
///
/// PostgreSQL 上这些参数一律以文本绑定，全列保险也是按文本比的（`"col"::text IS NOT DISTINCT FROM $n`）：
/// 所以字面量也写成文本（`'10'` 而不是 `10`）。反向脚本因此可以直接拿去执行，不会出现
/// `text = integer` 这种类型对不上的比较；赋值时文本字面量由服务器按列的类型解析。
fn display_guarded(dialect: Dialect, kind: StatementKind, sql: &str, params: &[DbValue]) -> String {
    let text = if params.is_empty() {
        sql.to_string()
    } else if dialect == Dialect::Postgres {
        match params
            .iter()
            .map(|value| {
                pg_param_text(value).map(|text| {
                    text.map(|text| DbValue::Typed(CellKind::Text, text))
                        .unwrap_or(DbValue::Null)
                })
            })
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(text_params) => BuiltStatement {
                kind,
                sql: sql.to_string(),
                params: text_params,
                dialect,
            }
            .to_display_sql(),
            // 值里带空字符之类的写不成文本：退回按类型的写法，只影响展示
            Err(_) => BuiltStatement {
                kind,
                sql: sql.to_string(),
                params: params.to_vec(),
                dialect,
            }
            .to_display_sql(),
        }
    } else {
        BuiltStatement {
            kind,
            sql: sql.to_string(),
            params: params.to_vec(),
            dialect,
        }
        .to_display_sql()
    };
    sql::mask_credentials(&text)
}

pub(super) fn display(
    dialect: Dialect,
    kind: StatementKind,
    sql: &str,
    params: &[DbValue],
) -> String {
    // 没有参数时原文就是给人看的：不必再扫描占位符（`$$` 引用的函数体里 `$1` 之类的文本并不是占位符）
    let text = if params.is_empty() {
        sql.to_string()
    } else {
        BuiltStatement {
            kind,
            sql: sql.to_string(),
            params: params.to_vec(),
            dialect,
        }
        .to_display_sql()
    };
    sql::mask_credentials(&text)
}

/// 定位一行并要求它的每个可见列都还是 `cells` 时的样子。
fn guarded_clause(
    dialect: Dialect,
    table: &ImageTable,
    key: &[DbCell],
    cells: &[DbCell],
    params: &mut Vec<DbValue>,
) -> DriverResult<String> {
    let cells = cells
        .iter()
        .map(DbCell::to_value)
        .collect::<DriverResult<Vec<_>>>()?;
    image_clause(dialect, table, key, &cells, params)
}

fn kind_of(kinds: &[OpKind]) -> &'static str {
    let rank = |kind: &OpKind| match kind {
        OpKind::Update => 0,
        OpKind::Insert => 1,
        OpKind::Delete => 2,
    };
    let mut unique = kinds.to_vec();
    unique.sort_by_key(rank);
    unique.dedup();
    match unique.as_slice() {
        [OpKind::Update] => "update",
        [OpKind::Insert] => "insert",
        [OpKind::Delete] => "delete",
        _ => "mixed",
    }
}

// ---------------------------------------------------------------------------
// 网格编辑
// ---------------------------------------------------------------------------

/// 网格编辑：每条语句都按行键定位、恰好命中一行。每一行各有一对写前 / 写后镜像槽位。
///
/// `statements` 是驱动按 `changes` 生成的语句，次序固定为：删除、修改、新增。
pub fn grid(
    dialect: Dialect,
    table: &ImageTable,
    changes: &TableChangeset,
    statements: &[BuiltStatement],
) -> DriverResult<Arrangement> {
    let expected = changes.deletes.len() + changes.updates.len() + changes.inserts.len();
    if statements.len() != expected {
        return Err(internal("生成的语句数与提交的修改数不一致"));
    }
    let mut plan = TxPlan::new("本次修改", dialect);
    let target = plan.table(table.clone());
    let mut images = Vec::new();
    let mut writes = Vec::new();
    let mut taken = statements.iter();

    for (delete, statement) in changes.deletes.iter().zip(&mut taken) {
        let before = plan.slot();
        plan.push(TxStep::Read(ReadStep::one(
            before,
            target,
            Locate::Key(delete.key.clone()),
            true,
        )));
        writes.push(TxStep::Write(WriteStep::exact(
            statement.sql.clone(),
            statement.params.clone(),
        )));
        images.push(ImageSpec {
            table: target,
            kind: OpKind::Delete,
            before: Some(before),
            after: Vec::new(),
            after_known: true,
        });
    }
    for (update, statement) in changes.updates.iter().zip(&mut taken) {
        let before = plan.slot();
        let after = plan.slot();
        plan.push(TxStep::Read(ReadStep::one(
            before,
            target,
            Locate::Key(update.key.clone()),
            true,
        )));
        let mut set = Vec::new();
        for change in &update.set {
            set.push((
                column_index(table, &change.column)?,
                change.value.to_value()?,
            ));
        }
        writes.push(TxStep::Write(WriteStep::exact(
            statement.sql.clone(),
            statement.params.clone(),
        )));
        // 写后镜像：即使主键被一起改了，也能按"旧行 + 新值"找回来
        writes.push(TxStep::ReadBack(ReadStep::one(
            after,
            target,
            Locate::Expected {
                slot: before,
                row: 0,
                set,
            },
            true,
        )));
        images.push(ImageSpec {
            table: target,
            kind: OpKind::Update,
            before: Some(before),
            after: vec![after],
            after_known: true,
        });
    }
    for (insert, statement) in changes.inserts.iter().zip(&mut taken) {
        let after = plan.slot();
        // 新行怎么找回来：主键都写在 INSERT 里就按主键找；否则得靠数据库生成的自增主键 / 行号
        let key_indexes: Vec<usize> = match &table.locator {
            RowLocator::Key { columns } => columns.clone(),
            RowLocator::Hidden { .. } => Vec::new(),
            RowLocator::None => return Err(invalid(format!("「{}」不能编辑", table.name))),
        };
        let mut given = Vec::new();
        for value in &insert.values {
            let index = column_index(table, &value.column)?;
            if let Some(position) = key_indexes.iter().position(|&key| key == index) {
                given.push((position, index, value.value.clone()));
            }
        }
        // 没有主键的表（靠行号定位）谈不上"主键都写在 INSERT 里"，只能靠数据库生成的主键找回新行
        let (insert_capture, locate) = if !key_indexes.is_empty()
            && key_indexes.len() == given.len()
        {
            given.sort_by_key(|(position, _, _)| *position);
            (
                InsertCapture::Given,
                Locate::Key(given.into_iter().map(|(_, _, value)| value).collect()),
            )
        } else if table.locatable_by_last_insert_id() {
            (InsertCapture::Generated, Locate::LastInsertId)
        } else {
            return Err(invalid(format!(
                "「{}」的新增行没有写出完整的主键，这张表也没有自增主键或行号：新行之后无法再定位，不能保证可撤销。\
                 请把主键的值填上",
                table.name
            )));
        };
        writes.push(TxStep::Write(WriteStep {
            sql: statement.sql.clone(),
            params: statement.params.clone(),
            expect_affected: Affect::Exactly(1),
            insert: insert_capture,
        }));
        writes.push(TxStep::ReadBack(ReadStep::one(after, target, locate, true)));
        images.push(ImageSpec {
            table: target,
            kind: OpKind::Insert,
            before: None,
            after: vec![after],
            after_known: true,
        });
    }
    plan.push(TxStep::Barrier);
    plan.steps.extend(writes);
    plan.push(TxStep::Barrier);
    Ok(Arrangement {
        display: statements
            .iter()
            .map(BuiltStatement::to_display_sql)
            .collect(),
        kind: kind_of(&images.iter().map(|image| image.kind).collect::<Vec<_>>()),
        plan,
        images,
    })
}

// ---------------------------------------------------------------------------
// 按条件的 SQL 写入
// ---------------------------------------------------------------------------

/// 按位置绑定占位符的方言里，条件排在语句最后，所以是参数表的结尾那一段；
/// PostgreSQL 的 `$n` 自己带着编号，整表都用。
pub fn predicate_params(
    dialect: Dialect,
    predicate: &str,
    params: &[DbValue],
) -> DriverResult<Vec<DbValue>> {
    if matches!(dialect, Dialect::Postgres | Dialect::Mssql) {
        return Ok(params.to_vec());
    }
    let count = sql::positional_placeholders(predicate)
        .ok_or_else(|| invalid("WHERE 条件里的占位符对不上"))?;
    let start = params
        .len()
        .checked_sub(count)
        .ok_or_else(|| invalid("语句里的参数个数与占位符对不上"))?;
    Ok(params[start..].to_vec())
}

/// 赋值表达式里按位置绑定的占位符个数；分不出词元时按"对不出来"算。
fn placeholders_in(expression: &str) -> Option<usize> {
    sql::positional_placeholders(expression)
}

/// `$3` 或 `@P3` 这样的编号占位符：返回它的下标（从 0 开始）。别的一律不是。
fn single_numbered(dialect: Dialect, text: &str) -> Option<usize> {
    let trimmed = text.trim();
    let digits = match dialect {
        Dialect::Postgres => trimmed.strip_prefix('$')?,
        Dialect::Mssql => trimmed
            .strip_prefix("@P")
            .or_else(|| trimmed.strip_prefix("@p"))?,
        _ => return None,
    };
    digits
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
}

/// WHERE 条件单独拿出来执行时的写法，配 [`predicate_params`] 给出的参数。
///
/// PostgreSQL 按编号绑定参数，整条语句的参数都要给：条件没有引用到的那些服务器定不出类型，
/// 所以给它们各补一句恒真的比较，把类型钉成文本。
pub fn where_clause(dialect: Dialect, predicate: &str, params: &[DbValue]) -> DriverResult<String> {
    if dialect != Dialect::Postgres {
        return Ok(predicate.to_string());
    }
    let unused = sql::unreferenced_placeholders(predicate, params.len())
        .ok_or_else(|| invalid("WHERE 条件里的占位符对不上"))?;
    let anchors = unused
        .iter()
        .map(|number| format!(" AND ${number}::text IS NOT DISTINCT FROM ${number}::text"))
        .collect::<String>();
    Ok(format!("({predicate}){anchors}"))
}

/// 按条件写入的单表 UPDATE / DELETE：先把命中的行全部留底并锁住，再执行语句，然后逐行读回写后镜像。
///
/// `params` 是这条语句的参数；`estimated_rows` 是事先数出来的命中行数，也是留底的上限。
/// 语句的写法留不了底（比如把主键改成了一个算式）时返回 [`Err`]，调用方改走整表快照。
pub fn by_predicate(
    dialect: Dialect,
    analyzed: &Analyzed,
    table: &ImageTable,
    params: &[DbValue],
    estimated_rows: u64,
) -> DriverResult<Arrangement> {
    let shape = analyzed
        .shape
        .as_ref()
        .ok_or_else(|| internal("这条语句没有可逐行留底的结构"))?;
    let predicate_params = predicate_params(dialect, &shape.predicate, params)?;
    let mut plan = TxPlan::new("本次执行", dialect);
    let target = plan.table(table.clone());
    let before = plan.slot();
    plan.push(TxStep::Read(ReadStep {
        slot: before,
        table: target,
        locate: Locate::Where {
            clause: where_clause(dialect, &shape.predicate, params)?,
            params: predicate_params,
        },
        lock: true,
        expect: Expect::Any {
            limit: estimated_rows.max(1),
        },
    }));
    plan.push(TxStep::Barrier);

    let (kind, write_kind, image_kind): (&'static str, StatementKind, OpKind) = match shape.kind {
        crate::sql::WriteKind::Update => ("update", StatementKind::Update, OpKind::Update),
        crate::sql::WriteKind::Delete => ("delete", StatementKind::Delete, OpKind::Delete),
        crate::sql::WriteKind::Insert => return Err(internal("INSERT 不按条件留底")),
    };
    let display_sql = vec![display(dialect, write_kind, &analyzed.sql, params)];
    plan.push(TxStep::Write(WriteStep {
        sql: analyzed.sql.clone(),
        params: params.to_vec(),
        // 实际改到的必须正是留过底的那些行：多一行少一行都回滚
        expect_affected: Affect::RowsIn(before),
        insert: InsertCapture::Given,
    }));
    if image_kind == OpKind::Update {
        // 写后镜像按"留底的那一行 + 语句改出来的新值"去找。新值只有在赋值是单个占位符时才对得出来；
        // 主键被改、或者这张表只能靠全部列定位时，对不出新值就留不了底。
        let needs_values = matches!(table.locator, RowLocator::Hidden { guard: true, .. });
        let key_indexes: Vec<usize> = match &table.locator {
            RowLocator::Key { columns } => columns.clone(),
            _ => Vec::new(),
        };
        let mut set = Vec::new();
        let mut next = 0;
        let positional = !matches!(dialect, Dialect::Postgres | Dialect::Mssql);
        for (column, expression) in shape.set_columns.iter().zip(&shape.set_exprs) {
            let index = column_index(table, column)?;
            let value = if positional {
                let count = placeholders_in(expression).unwrap_or(usize::MAX);
                let value = (count == 1).then(|| params.get(next)).flatten();
                next = next.saturating_add(count);
                value
            } else {
                single_numbered(dialect, expression).and_then(|position| params.get(position))
            };
            match value {
                Some(value) => set.push((index, value.clone())),
                None if needs_values || key_indexes.contains(&index) => {
                    return Err(invalid(format!(
                        "「{column}」被改成了一个算式，留不了写后镜像：这条语句只能靠整表快照保护"
                    )));
                }
                None => {}
            }
        }
        let after = plan.slot();
        plan.push(TxStep::ReadMany(ReadManyStep {
            into: after,
            from: before,
            table: target,
            set,
            lock: true,
        }));
        plan.push(TxStep::Barrier);
        Ok(Arrangement {
            display: display_sql,
            kind,
            plan,
            images: vec![ImageSpec {
                table: target,
                kind: image_kind,
                before: Some(before),
                after: vec![after],
                after_known: true,
            }],
        })
    } else {
        plan.push(TxStep::Barrier);
        Ok(Arrangement {
            display: display_sql,
            kind,
            plan,
            images: vec![ImageSpec {
                table: target,
                kind: image_kind,
                before: Some(before),
                after: Vec::new(),
                after_known: true,
            }],
        })
    }
}

/// 一次只有一行的新增：新行的定位值由数据库生成，执行后读回来。
pub fn insert_one(
    dialect: Dialect,
    analyzed: &Analyzed,
    table: &ImageTable,
    params: &[DbValue],
) -> DriverResult<Arrangement> {
    if !table.locatable_by_last_insert_id() {
        return Err(invalid("这张表没有自增主键或行号，新增的行之后无法再定位"));
    }
    let mut plan = TxPlan::new("本次执行", dialect);
    let target = plan.table(table.clone());
    let after = plan.slot();
    plan.push(TxStep::Barrier);
    plan.push(TxStep::Write(WriteStep {
        sql: analyzed.sql.clone(),
        params: params.to_vec(),
        expect_affected: Affect::Exactly(1),
        insert: InsertCapture::Generated,
    }));
    plan.push(TxStep::ReadBack(ReadStep::one(
        after,
        target,
        Locate::LastInsertId,
        true,
    )));
    plan.push(TxStep::Barrier);
    Ok(Arrangement {
        display: vec![display(
            dialect,
            StatementKind::Insert,
            &analyzed.sql,
            params,
        )],
        kind: "insert",
        plan,
        images: vec![ImageSpec {
            table: target,
            kind: OpKind::Insert,
            before: None,
            after: vec![after],
            after_known: true,
        }],
    })
}

/// 留不了逐行镜像的语句：只校验它们都成功执行，保护全靠执行前的整表快照。
pub fn plain(
    dialect: Dialect,
    statements: &[(StatementKind, String, Vec<DbValue>)],
    kind: &'static str,
) -> Arrangement {
    let mut plan = TxPlan::new("本次执行", dialect);
    plan.push(TxStep::Barrier);
    for (_, sql, params) in statements {
        plan.push(TxStep::Write(WriteStep {
            sql: sql.clone(),
            params: params.clone(),
            expect_affected: Affect::Any,
            insert: InsertCapture::Given,
        }));
    }
    plan.push(TxStep::Barrier);
    Arrangement {
        display: statements
            .iter()
            .map(|(kind, sql, params)| display(dialect, *kind, sql, params))
            .collect(),
        kind,
        plan,
        images: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// 撤销、回收站、快照恢复
// ---------------------------------------------------------------------------

fn changed_structure(table: &ImageTable, set: &ImageSet) -> AppError {
    AppError::new(
        ErrorCode::Conflict,
        format!(
            "表「{}」的结构在留底之后变过（现在是 {} 列，留底时是 {} 列），不能自动撤销，以免写错列",
            table.name,
            table.info.columns.len(),
            set.columns.len()
        ),
    )
}

/// 按留底生成撤销的计划。`tables` 与 `sets` 一一对应，是这些表现在（执行撤销那一刻）的结构。
///
/// 撤销本身就是一次写操作：每一行的"当前值 → 还原后的值"照样留底，所以撤销也能再被撤销。
pub fn undo(
    dialect: Dialect,
    sets: &[ImageSet],
    tables: &[ImageTable],
) -> DriverResult<Arrangement> {
    if sets.len() != tables.len() {
        return Err(internal("镜像与表的数量不一致"));
    }
    let mut plan = TxPlan::new("撤销", dialect);
    let mut images = Vec::new();
    let mut writes = Vec::new();
    let mut display_sql = Vec::new();
    for (set, table) in sets.iter().zip(tables) {
        if table.info.columns.len() != set.columns.len()
            || table
                .info
                .columns
                .iter()
                .zip(&set.columns)
                .any(|(column, name)| !column.name.eq_ignore_ascii_case(name))
        {
            return Err(changed_structure(table, set));
        }
        let target = plan.table(table.clone());
        match set.kind {
            OpKind::Update => {
                for (before, after) in set.before.iter().zip(&set.after) {
                    // 冲突检测：这一行现在必须还是"写后镜像"的样子，有一列被别处改过就整体不动
                    let current = plan.slot();
                    plan.push(TxStep::Read(ReadStep::one(
                        current,
                        target,
                        Locate::Row {
                            key: after.key.clone(),
                            cells: after
                                .cells
                                .iter()
                                .map(DbCell::to_value)
                                .collect::<Result<_, _>>()?,
                        },
                        true,
                    )));
                    let mut params = Vec::new();
                    let restored: Vec<usize> = (0..table.visible())
                        .filter(|&index| {
                            !table.info.columns[index].generated
                                && before.cells[index] != after.cells[index]
                        })
                        .collect();
                    let assignments = restored
                        .iter()
                        .map(|&index| {
                            let val = before.cells[index].to_value()?;
                            if dialect == Dialect::Mssql && val == DbValue::Null {
                                Ok(format!(
                                    "{} = NULL",
                                    dialect.quote_ident(&table.info.columns[index].name),
                                ))
                            } else {
                                params.push(val);
                                Ok(format!(
                                    "{} = {}",
                                    dialect.quote_ident(&table.info.columns[index].name),
                                    dialect.placeholder(params.len() - 1)
                                ))
                            }
                        })
                        .collect::<DriverResult<Vec<_>>>()?
                        .join(", ");
                    // 没有任何一列真的变了：只做冲突检测，不发 UPDATE
                    let set: Vec<(usize, DbValue)> = restored
                        .iter()
                        .map(|&index| Ok((index, before.cells[index].to_value()?)))
                        .collect::<DriverResult<_>>()?;
                    if !restored.is_empty() {
                        let clause =
                            guarded_clause(dialect, table, &after.key, &after.cells, &mut params)?;
                        let sql = format!(
                            "UPDATE {} SET {assignments} WHERE {clause}",
                            table.qualified
                        );
                        display_sql.push(display_guarded(
                            dialect,
                            StatementKind::Update,
                            &sql,
                            &params,
                        ));
                        writes.push(TxStep::Write(WriteStep::exact(sql, params)));
                    }
                    // 写后镜像按"这一行 + 还原后的值"找：旧键里的行号可能已经作废（PostgreSQL 的 ctid）
                    let after_undo = plan.slot();
                    writes.push(TxStep::ReadBack(ReadStep::one(
                        after_undo,
                        target,
                        Locate::Expected {
                            slot: current,
                            row: 0,
                            set,
                        },
                        true,
                    )));
                    images.push(ImageSpec {
                        table: target,
                        kind: OpKind::Update,
                        before: Some(current),
                        after: vec![after_undo],
                        after_known: true,
                    });
                }
            }
            OpKind::Insert => {
                let Some(after) = set.after.first() else {
                    return Err(invalid("新增的行没有写后镜像，无法定位"));
                };
                let current = plan.slot();
                plan.push(TxStep::Read(ReadStep::one(
                    current,
                    target,
                    Locate::Row {
                        key: after.key.clone(),
                        cells: after
                            .cells
                            .iter()
                            .map(DbCell::to_value)
                            .collect::<Result<_, _>>()?,
                    },
                    true,
                )));
                let mut params = Vec::new();
                let clause = guarded_clause(dialect, table, &after.key, &after.cells, &mut params)?;
                let sql = format!("DELETE FROM {} WHERE {clause}", table.qualified);
                display_sql.push(display_guarded(
                    dialect,
                    StatementKind::Delete,
                    &sql,
                    &params,
                ));
                writes.push(TxStep::Write(WriteStep::exact(sql, params)));
                // 被撤销的新增行进了回收站：想反悔还能从回收站放回去
                images.push(ImageSpec {
                    table: target,
                    kind: OpKind::Delete,
                    before: Some(current),
                    after: Vec::new(),
                    after_known: true,
                });
            }
            OpKind::Delete => {
                for before in &set.before {
                    let (spec, shown, steps) =
                        insert_row(dialect, &mut plan, target, table, before)?;
                    images.push(spec);
                    display_sql.extend(shown);
                    writes.extend(steps);
                }
            }
        }
    }
    plan.push(TxStep::Barrier);
    plan.steps.extend(writes);
    plan.push(TxStep::Barrier);
    Ok(Arrangement {
        display: display_sql,
        kind: kind_of(&images.iter().map(|image| image.kind).collect::<Vec<_>>()),
        plan,
        images,
    })
}

/// 把一行写回表里，返回（镜像登记，给人看的语句，要写进计划的步骤）。
///
/// - 有主键：先确认这个主键的位置是空的（别处又插进了同样的主键就不能盖上去），INSERT，再按主键读回；
/// - 靠行号定位的表：INSERT，再按数据库生成的行号读回；
/// - 只能靠全部列定位的表（PostgreSQL 没有主键的表）：新行的行号无从得知，读不回写后镜像。
///
/// "位置是否空着"的检查是读操作，由调用方安排在屏障之前。
fn insert_row(
    dialect: Dialect,
    plan: &mut TxPlan,
    target: usize,
    table: &ImageTable,
    row: &RowRecord,
) -> DriverResult<(ImageSpec, Vec<String>, Vec<TxStep>)> {
    let mut params = Vec::new();
    let mut columns = Vec::new();
    let mut placeholders = Vec::new();
    for index in 0..table.visible() {
        if table.info.columns[index].generated {
            continue;
        }
        columns.push(dialect.quote_ident(&table.info.columns[index].name));
        let val = row
            .cells
            .get(index)
            .ok_or_else(|| internal("留底的列数不够"))?
            .to_value()?;
        if dialect == Dialect::Mssql && val == DbValue::Null {
            placeholders.push("NULL".to_string());
        } else {
            let ph = dialect.placeholder(params.len());
            params.push(val);
            placeholders.push(ph);
        }
    }
    let placeholders = placeholders.join(", ");
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({placeholders})",
        table.qualified,
        columns.join(", ")
    );
    let keyed = matches!(table.locator, RowLocator::Key { .. });
    let numbered = !keyed && table.locatable_by_last_insert_id();
    if keyed {
        let slot = plan.slot();
        plan.push(TxStep::Read(ReadStep {
            slot,
            table: target,
            locate: Locate::Key(row.key.clone()),
            lock: true,
            expect: Expect::None,
        }));
    }
    let mut writes = vec![TxStep::Write(WriteStep {
        sql: sql.clone(),
        params: params.clone(),
        expect_affected: Affect::Exactly(1),
        insert: if numbered {
            InsertCapture::Generated
        } else {
            InsertCapture::Given
        },
    })];
    let after = if keyed {
        let slot = plan.slot();
        writes.push(TxStep::ReadBack(ReadStep::one(
            slot,
            target,
            Locate::Key(row.key.clone()),
            true,
        )));
        Some(slot)
    } else if numbered {
        let slot = plan.slot();
        writes.push(TxStep::ReadBack(ReadStep::one(
            slot,
            target,
            Locate::LastInsertId,
            true,
        )));
        Some(slot)
    } else {
        None
    };
    Ok((
        ImageSpec {
            table: target,
            kind: OpKind::Insert,
            before: None,
            after: after.iter().copied().collect(),
            after_known: after.is_some(),
        },
        vec![display_guarded(
            dialect,
            StatementKind::Insert,
            &sql,
            &params,
        )],
        writes,
    ))
}

/// 回收站里的一行放回原表。
pub fn recycle_restore(
    dialect: Dialect,
    table: &ImageTable,
    row: &RowRecord,
) -> DriverResult<Arrangement> {
    if row.cells.len() != table.visible() {
        return Err(changed_structure(
            table,
            &ImageSet {
                table: table.name.clone(),
                columns: Vec::new(),
                kind: OpKind::Insert,
                before: Vec::new(),
                after: Vec::new(),
            },
        ));
    }
    let mut plan = TxPlan::new("放回这一行", dialect);
    let target = plan.table(table.clone());
    let (spec, display_sql, writes) = insert_row(dialect, &mut plan, target, table, row)?;
    plan.push(TxStep::Barrier);
    plan.steps.extend(writes);
    plan.push(TxStep::Barrier);
    Ok(Arrangement {
        display: display_sql,
        kind: "insert",
        plan,
        images: vec![spec],
    })
}

/// 一批 INSERT 最多带这么多行、这么多参数：SQL Server 单次 `sp_executesql` 硬上限 2100 参数（留余量取 1800）。
const RESTORE_BATCH_ROWS: usize = 200;
const RESTORE_BATCH_PARAMS: usize = 10_000;
const RESTORE_BATCH_PARAMS_MSSQL: usize = 1_800;

/// 快照恢复里的一张表。
#[derive(Clone)]
pub struct RestorePart {
    pub table: ImageTable,
    pub file: String,
    /// 执行前数出来的当前行数：清空时必须恰好删掉这么多。
    pub current_rows: u64,
}

/// 快照恢复的第一步：登记表，按次序清空（行数必须与事先数出来的一致）。
///
/// 恢复本身不留逐行镜像：它的后路是"恢复之前再留一份当前内容的快照"（见 `SafetyService`）。
/// `parts` 的次序是"子表在前、父表在后"：先清子表，清父表时才不会被外键挡住。
pub fn restore_begin(dialect: Dialect, parts: &[RestorePart]) -> TxPlan {
    let mut plan = TxPlan::new("恢复快照", dialect);
    for part in parts {
        plan.table(part.table.clone());
    }
    plan.push(TxStep::Barrier);
    for part in parts {
        plan.push(TxStep::Write(WriteStep::counted(
            format!("DELETE FROM {}", part.table.qualified),
            Vec::new(),
            part.current_rows,
        )));
    }
    plan
}

/// 把一张表的快照行分批写进恢复计划，返回写回的行数。
///
/// `rows` 是快照文件的逐行读取：边读边写，表再大也不会整张读进内存；读不出任何一行就整体回滚。
/// 调用方按"父表在前"的次序对每张表各调一次（与清空的次序相反）。
pub fn restore_fill(
    plan: &mut TxPlan,
    dialect: Dialect,
    table: &ImageTable,
    rows: impl Iterator<Item = DriverResult<Vec<DbCell>>>,
) -> DriverResult<u64> {
    let writable: Vec<usize> = (0..table.visible())
        .filter(|&index| !table.info.columns[index].generated)
        .collect();
    let columns = writable
        .iter()
        .map(|&index| dialect.quote_ident(&table.info.columns[index].name))
        .collect::<Vec<_>>()
        .join(", ");
    let max_params = if dialect == Dialect::Mssql {
        RESTORE_BATCH_PARAMS_MSSQL
    } else {
        RESTORE_BATCH_PARAMS
    };
    let batch_limit = (max_params / writable.len().max(1)).clamp(1, RESTORE_BATCH_ROWS);
    let mut restored = 0u64;
    let mut batch_rows = 0usize;
    let mut batch: Vec<DbValue> = Vec::new();
    for row in rows {
        let row = row?;
        if row.len() != table.visible() {
            return Err(invalid("快照里的列数与表现在的列数不一致"));
        }
        batch.extend(
            writable
                .iter()
                .map(|&index| row[index].to_value())
                .collect::<DriverResult<Vec<_>>>()?,
        );
        restored += 1;
        batch_rows += 1;
        if batch_rows >= batch_limit {
            plan.push(TxStep::Write(restore_batch(
                dialect,
                &table.qualified,
                &columns,
                writable.len(),
                std::mem::take(&mut batch),
            )));
            batch_rows = 0;
        }
    }
    // 快照是空表时只剩清空那一步
    if !batch.is_empty() {
        plan.push(TxStep::Write(restore_batch(
            dialect,
            &table.qualified,
            &columns,
            writable.len(),
            batch,
        )));
    }
    Ok(restored)
}

/// 收尾：最后一次屏障，以及给人看的语句。`restored` 与 `parts` 一一对应。
pub fn restore_finish(mut plan: TxPlan, parts: &[RestorePart], restored: &[u64]) -> Arrangement {
    plan.push(TxStep::Barrier);
    Arrangement {
        display: parts
            .iter()
            .zip(restored)
            .flat_map(|(part, restored)| {
                [
                    format!(
                        "DELETE FROM {}  -- 清空当前内容（{} 行）",
                        part.table.qualified, part.current_rows
                    ),
                    format!(
                        "INSERT INTO {} …  -- 从快照写回 {restored} 行",
                        part.table.qualified
                    ),
                ]
            })
            .collect(),
        kind: "restore",
        plan,
        images: Vec::new(),
    }
}

/// 一批行的多行 INSERT。每行的占位符接着上一行编号；SQL Server 对 NULL 直接写字面量防 Error 257。
fn restore_batch(
    dialect: Dialect,
    qualified: &str,
    columns: &str,
    width: usize,
    params: Vec<DbValue>,
) -> WriteStep {
    let w = width.max(1);
    let rows = params.len() / w;
    let mut bound = Vec::with_capacity(params.len());
    let mut tuples = Vec::with_capacity(rows);
    for chunk in params.chunks(w) {
        let mut items = Vec::with_capacity(chunk.len());
        for val in chunk {
            if dialect == Dialect::Mssql && *val == DbValue::Null {
                items.push("NULL".to_string());
            } else {
                let ph = dialect.placeholder(bound.len());
                bound.push(val.clone());
                items.push(ph);
            }
        }
        tuples.push(format!("({})", items.join(", ")));
    }
    let sql = format!(
        "INSERT INTO {qualified} ({columns}) VALUES {}",
        tuples.join(", ")
    );
    WriteStep::counted(sql, bound, rows as u64)
}
