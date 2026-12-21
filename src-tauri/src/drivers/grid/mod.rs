//! 三个驱动共用的数据网格逻辑：把分页 / 排序 / 筛选 / 游标翻译成 SQL 骨架，把结构化的网格编辑
//! 翻译成带参数的语句。方言差异（引号、占位符、NULL 的次序）都由 [`Dialect`] 提供，
//! 各驱动只负责执行和取值。
//!
//! 列名先对照真实结构校验（大小写不敏感），再用内省得到的规范名字拼进 SQL；值一律绑定参数。

use crate::{
    drivers::{
        BuiltStatement, CellUpdate, DbCell, DbValue, Dialect, DriverResult, FilterOp, GridRow,
        PageCursor, ResultSet, RowUpdate, StatementKind, TableChangeset, TableColumn, TableQuery,
        TableStructure, MAX_PAGE_SIZE, MAX_STATEMENTS_PER_CHANGESET,
    },
    error::{AppError, ErrorCode},
};

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 在表结构里找出列的下标。找不到就拒绝，不把没见过的名字拼进 SQL。
fn column_index(info: &TableStructure, table: &str, name: &str) -> DriverResult<usize> {
    info.columns
        .iter()
        .position(|column| column.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| invalid(format!("表「{table}」里没有列「{name}」")))
}

// ---------------------------------------------------------------------------
// 读取
// ---------------------------------------------------------------------------

/// 驱动告诉共用代码：表里的每一列在 SQL 里怎么引用。
#[derive(Debug, Clone)]
pub(crate) struct ColumnSql {
    /// SELECT 列表里取这一列的表达式。
    pub select: String,
    /// 排序和游标比较用的表达式。它排出来的次序必须与 `select` 取到的值一致，游标才定位得准。
    pub order: String,
    /// 筛选时按文本比较用的表达式；为空表示这一列本身就是文本，直接用 `select`。
    pub text: Option<String>,
}

/// 没有主键时怎么定位一行。
#[derive(Debug, Clone)]
pub enum RowLocator {
    /// 用这几列（主键）定位，`columns` 是它们在表里的下标。
    Key { columns: Vec<usize> },
    /// 用一个不出现在列清单里的行号定位（SQLite 的 `rowid`、PostgreSQL 的 `ctid`）。
    ///
    /// `select` 取行号，`expr` 在 WHERE / ORDER BY 里引用它。`guard` 为真时，定位条件还要带上全部列：
    /// 行号在并发改动之后可能指向另一行，而"这一行的所有值都还是读到的样子"才说明它没变。
    /// `compare` 是每个可见列做这种比较时用的表达式（PostgreSQL 用转成文本的形式，见 [`crate::drivers::guard`]）。
    Hidden {
        select: String,
        expr: String,
        guard: bool,
        compare: Vec<String>,
    },
    /// 定位不了（视图，或行号不可用）。
    None,
}

impl RowLocator {
    /// 是不是单列主键：只有这时数据库才可能报告新插入的那一行的主键。
    pub fn is_single_key(&self) -> bool {
        matches!(self, RowLocator::Key { columns } if columns.len() == 1)
    }
}

/// 一页取回来之后怎么裁剪、怎么生成游标。
#[derive(Debug, Clone)]
pub(crate) struct PageShape {
    visible: usize,
    /// 定位列在输出行里的下标。
    key_indexes: Vec<usize>,
    /// 每个 ORDER BY 项对应的输出列下标；游标按这个顺序取值。
    term_indexes: Vec<usize>,
    /// 输出行一共多少列（可见列加上隐藏的行号列）。
    pub(crate) output_len: usize,
    /// 向前翻页：数据库按倒序返回，取回后再倒过来。
    reverse: bool,
}

/// 一次分页查询要执行的两条语句。
#[derive(Debug, Clone)]
pub(crate) struct SelectPlan {
    pub count_sql: String,
    pub count_params: Vec<DbValue>,
    pub rows_sql: String,
    /// 先是筛选参数，然后是游标参数，最后是 `LIMIT` 与 `OFFSET`。
    pub params: Vec<DbValue>,
}

struct OrderTerm {
    expr: String,
    /// 这一项目前是降序（取回后要倒过来）。
    desc: bool,
}

/// 用户输入里的通配字符是字面字符，不是通配符。SQL Server 的 `LIKE` 还把 `[` 当作字符集通配符。
fn escape_like(value: &str, escape: char, escape_bracket: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '%' | '_' | '\\') || (escape_bracket && ch == '[') || ch == escape {
            out.push(escape);
        }
        out.push(ch);
    }
    out
}

/// 游标之后（按 `terms` 的次序排在游标行后面）的那些行的条件。
///
/// 多列比较展开成：`(a > v1) OR (a = v1 AND b > v2) OR (a = v1 AND b = v2 AND c > v3)`。
/// 相等用 NULL 安全的写法；"更大"要连同 NULL 的位置一起算，必须与 `ORDER BY` 的实际次序一致。
fn keyset_condition(
    dialect: Dialect,
    terms: &[OrderTerm],
    values: &[DbValue],
    params: &mut Vec<DbValue>,
) -> String {
    // SQLite 与 MySQL 的占位符按位置对应参数：同一个值每出现一次就要绑定一次
    let bind = |value: &DbValue, params: &mut Vec<DbValue>| -> String {
        params.push(value.clone());
        dialect.placeholder(params.len() - 1)
    };
    let mut alternatives = Vec::with_capacity(terms.len());
    for (position, (term, value)) in terms.iter().zip(values).enumerate() {
        let mut conditions = Vec::with_capacity(position + 1);
        // 前面各项都要"相等"，才由这一项决定先后
        for (previous, previous_value) in terms.iter().zip(values).take(position) {
            if previous_value == &DbValue::Null {
                conditions.push(format!("{} IS NULL", previous.expr));
            } else {
                let placeholder = bind(previous_value, params);
                conditions.push(dialect.null_safe_eq(&previous.expr, &placeholder));
            }
        }
        let is_null = value == &DbValue::Null;
        // 只在表达式真的用到占位符时才绑定，免得多出一个参数
        let after = match (is_null, dialect.nulls_first(term.desc)) {
            // 游标值是 NULL，NULL 排在最前：所有非空的行都在它后面
            (true, true) => format!("{} IS NOT NULL", term.expr),
            // 游标值是 NULL，NULL 排在最后：后面没有行了
            (true, false) => "1 = 0".to_string(),
            // NULL 排在最前：NULL 行在游标前面，普通比较已经把它们排除在外
            (false, true) => {
                let placeholder = bind(value, params);
                format!(
                    "{} {} {placeholder}",
                    term.expr,
                    if term.desc { "<" } else { ">" }
                )
            }
            // NULL 排在最后：NULL 行排在任何值之后，也算"后面"
            (false, false) => {
                let placeholder = bind(value, params);
                format!(
                    "({} IS NULL OR {} {} {placeholder})",
                    term.expr,
                    term.expr,
                    if term.desc { "<" } else { ">" }
                )
            }
        };
        conditions.push(after);
        alternatives.push(format!("({})", conditions.join(" AND ")));
    }
    alternatives.join(" OR ")
}

/// 生成统计行数与取一页数据的两条语句。
///
/// `table` 是已经引用好的表名；`columns` 与 `info.columns` 一一对应，后面可以再跟一个隐藏的行号列。
pub(crate) fn build_select(
    dialect: Dialect,
    info: &TableStructure,
    table: &str,
    columns: &[ColumnSql],
    locator: &RowLocator,
    query: &TableQuery,
) -> DriverResult<(SelectPlan, PageShape)> {
    if query.limit == 0 || query.limit > MAX_PAGE_SIZE {
        return Err(invalid(format!("每页行数必须在 1 到 {MAX_PAGE_SIZE} 之间")));
    }
    let visible = info.columns.len();
    if columns.len() < visible {
        return Err(AppError::internal("列清单与表结构不匹配"));
    }

    // WHERE：筛选条件
    let mut conditions = Vec::new();
    let mut params: Vec<DbValue> = Vec::new();
    for filter in &query.filters {
        let sql = &columns[column_index(info, &query.table, &filter.column)?];
        let piece = match filter.op {
            FilterOp::IsNull => format!("{} IS NULL", sql.select),
            FilterOp::IsNotNull => format!("{} IS NOT NULL", sql.select),
            FilterOp::Equals => {
                let text = sql.text.as_deref().unwrap_or(&sql.select);
                params.push(DbValue::Text(filter.value.clone()));
                format!("{text} = {}", dialect.placeholder(params.len() - 1))
            }
            FilterOp::Contains => {
                let text = sql.text.as_deref().unwrap_or(&sql.select);
                // MySQL 的字符串转义随 sql_mode 变化，用 `!` 当转义字符最稳妥；其余用 `\`
                let (escape, pattern) = match dialect {
                    Dialect::Mysql => ('!', filter.value.to_lowercase()),
                    Dialect::Mssql => ('\\', filter.value.to_lowercase()),
                    _ => ('\\', filter.value.clone()),
                };
                let pattern = format!(
                    "%{}%",
                    escape_like(&pattern, escape, dialect == Dialect::Mssql)
                );
                params.push(DbValue::Text(pattern));
                let placeholder = dialect.placeholder(params.len() - 1);
                match dialect {
                    // SQLite 的 LIKE 对 ASCII 字母不区分大小写；MySQL / MSSQL 的排序规则可能是区分大小写的，统一转小写
                    Dialect::Sqlite => format!("{text} LIKE {placeholder} ESCAPE '\\'"),
                    Dialect::Mysql => {
                        format!("LOWER({text}) LIKE {placeholder} ESCAPE '!'")
                    }
                    Dialect::Postgres => format!("{text} ILIKE {placeholder} ESCAPE '\\'"),
                    Dialect::Mssql => {
                        format!("LOWER({text}) LIKE {placeholder} ESCAPE '\\'")
                    }
                }
            }
        };
        conditions.push(piece);
    }

    // ORDER BY：用户指定的排序在前，其后补上定位列，保证排序值相同的行之间次序固定（翻页不重复不漏）
    let mut terms: Vec<OrderTerm> = Vec::new();
    let mut term_indexes: Vec<usize> = Vec::new();
    let mut key_indexes: Vec<usize> = Vec::new();
    // 输出列一律起别名。PostgreSQL 与 MySQL 的 ORDER BY 会先按名字去匹配输出列，而这里的输出列
    // 常是 `col::text` 这样的表达式、名字还是原列名：不起别名的话 `ORDER BY "col"` 落到文本上，
    // 整数的次序就成了字典序。起了别名，ORDER BY 里的列名只能指真正的列。
    let mut select_list: Vec<String> = columns
        .iter()
        .take(visible)
        .enumerate()
        .map(|(index, column)| {
            format!(
                "{} AS {}",
                column.select,
                dialect.quote_ident(&format!("c{index}"))
            )
        })
        .collect();

    for spec in &query.sort {
        let index = column_index(info, &query.table, &spec.column)?;
        // SQL Server 严禁 ORDER BY 中同一列出现多次（Error 169），重复排序列保留第一次出现
        if term_indexes.contains(&index) {
            continue;
        }
        terms.push(OrderTerm {
            expr: columns[index].order.clone(),
            desc: spec.desc,
        });
        term_indexes.push(index);
    }
    match locator {
        RowLocator::Key {
            columns: key_columns,
        } => {
            for &index in key_columns {
                if !term_indexes.contains(&index) {
                    terms.push(OrderTerm {
                        expr: columns[index].order.clone(),
                        desc: false,
                    });
                    term_indexes.push(index);
                }
                key_indexes.push(index);
            }
        }
        RowLocator::Hidden {
            select,
            expr,
            guard,
            compare: _,
        } => {
            select_list.push(format!(
                "{select} AS {}",
                dialect.quote_ident(&format!("c{}", select_list.len()))
            ));
            let index = select_list.len() - 1;
            terms.push(OrderTerm {
                expr: expr.clone(),
                desc: false,
            });
            term_indexes.push(index);
            key_indexes.push(index);
            // 带保险时，定位一行还要比对全部列：它们也属于定位值，跟着行号一起交给前端保管
            if *guard {
                key_indexes.extend(0..visible);
            }
        }
        // 视图没有定位列，按全部列排一遍来保证次序稳定（跳过已在 sort 里的列防 SQL Server Error 169）
        RowLocator::None => {
            for (index, column) in columns.iter().enumerate().take(visible) {
                if term_indexes.contains(&index) {
                    continue;
                }
                terms.push(OrderTerm {
                    expr: column.order.clone(),
                    desc: false,
                });
                term_indexes.push(index);
            }
        }
    }

    let filter_where = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    // 统计语句不带游标条件：游标不改变满足筛选条件的总行数
    let count_sql = format!("SELECT count(*) FROM {table}{filter_where}");
    let count_params = params.clone();
    let mut reverse = false;
    let mut fetch_extra = query.skip_count;

    // 游标：从边界行接着取
    if let Some(cursor) = &query.cursor {
        let values = cursor.values();
        if values.len() != terms.len() {
            return Err(invalid(
                "翻页位置与当前的排序不匹配（表结构或排序可能变了），请刷新后重试",
            ));
        }
        let values: Vec<DbValue> = values
            .iter()
            .map(DbCell::to_value)
            .collect::<Result<_, _>>()?;
        reverse = cursor.is_before();
        if !terms.is_empty() {
            // 向前翻页时整个次序是倒过来的：按倒过来的方向找"排在游标后面"的行，也就是原来的前面
            let directed: Vec<OrderTerm> = terms
                .iter()
                .map(|term| OrderTerm {
                    expr: term.expr.clone(),
                    desc: term.desc != reverse,
                })
                .collect();
            conditions.push(keyset_condition(dialect, &directed, &values, &mut params));
        }
        // 多取一行，用来判断这个方向上还有没有行
        fetch_extra = true;
    }

    let where_sql = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };

    let order_sql = terms
        .iter()
        .map(|term| {
            let desc = term.desc != reverse;
            format!("{} {}", term.expr, if desc { "DESC" } else { "ASC" })
        })
        .collect::<Vec<_>>()
        .join(", ");

    let limit_index = params.len();
    params.push(DbValue::Int(if fetch_extra {
        query.limit as i64 + 1
    } else {
        query.limit as i64
    }));
    // 带游标时位置完全由游标决定，偏移量不再参与
    let offset: i64 = if query.cursor.is_some() {
        0
    } else {
        query
            .offset
            .try_into()
            .map_err(|_| invalid("分页偏移量过大"))?
    };
    let offset_index = params.len();
    params.push(DbValue::Int(offset));

    let rows_sql = if dialect == Dialect::Mssql {
        let effective_order = if order_sql.is_empty() {
            "(SELECT NULL)".to_string()
        } else {
            order_sql
        };
        format!(
            "SELECT {} FROM {table}{where_sql} ORDER BY {effective_order} OFFSET {} ROWS FETCH NEXT {} ROWS ONLY",
            select_list.join(", "),
            dialect.placeholder(offset_index),
            dialect.placeholder(limit_index)
        )
    } else {
        format!(
            "SELECT {} FROM {table}{where_sql} ORDER BY {order_sql} LIMIT {} OFFSET {}",
            select_list.join(", "),
            dialect.placeholder(limit_index),
            dialect.placeholder(offset_index)
        )
    };

    Ok((
        SelectPlan {
            count_sql,
            count_params,
            rows_sql,
            params,
        },
        PageShape {
            visible,
            output_len: select_list.len(),
            key_indexes,
            term_indexes,
            reverse,
        },
    ))
}

/// 取回来的原始行：每一行包含全部输出列（可见列在前，隐藏的行号列在后）。
pub(crate) struct FetchedRows {
    pub rows: Vec<Vec<DbCell>>,
    pub total: u64,
}

/// 把数据库返回的行裁剪成一页：去掉多取的那一行、必要时倒过来、算出前后两页的游标。
pub(crate) fn assemble_page(
    shape: &PageShape,
    query: &TableQuery,
    fetched: FetchedRows,
) -> ResultSet {
    let mut rows = fetched.rows;
    if shape.reverse {
        rows.reverse();
    }
    let limit = query.limit as usize;
    let has_extra = rows.len() > limit;
    // 向后翻页取的是离游标最近的 limit 行；向前翻页取回来是倒序，离游标最近的是最后几行
    let kept: &[Vec<DbCell>] = if shape.reverse {
        &rows[rows.len().saturating_sub(limit)..]
    } else {
        &rows[..rows.len().min(limit)]
    };

    let cursor_of = |row: &Vec<DbCell>| -> Vec<DbCell> {
        shape
            .term_indexes
            .iter()
            .map(|&index| row[index].clone())
            .collect()
    };
    let first = kept.first().map(&cursor_of);
    let last = kept.last().map(&cursor_of);

    let (prev, next) = match query.cursor.as_ref() {
        // 偏移量分页：有没有下一页看总数；不在第一页时给出上一页的游标，往回翻就能用上游标
        None => (
            if query.offset > 0 { first } else { None },
            if has_extra || query.offset.saturating_add(kept.len() as u64) < fetched.total {
                last
            } else {
                None
            },
        ),
        Some(cursor) if cursor.is_before() => (if has_extra { first } else { None }, last),
        Some(_) => (first, if has_extra { last } else { None }),
    };

    ResultSet {
        columns: Vec::new(),
        key_columns: Vec::new(),
        rows: kept
            .iter()
            .map(|row| GridRow {
                key: shape
                    .key_indexes
                    .iter()
                    .map(|&index| row[index].clone())
                    .collect(),
                cells: row[..shape.visible].to_vec(),
            })
            .collect(),
        total: if query.skip_count {
            query.offset.saturating_add(kept.len() as u64)
        } else {
            fetched.total
        },
        total_exact: !query.skip_count
            || (query.offset == 0 && query.cursor.is_none() && !has_extra),
        offset: query.offset,
        limit: query.limit,
        next_cursor: next.map(PageCursor::After),
        prev_cursor: prev.map(PageCursor::Before),
    }
}

// ---------------------------------------------------------------------------
// 写入
// ---------------------------------------------------------------------------

/// 在表结构里找出可写的列。生成列和不存在的列都拒绝。
fn writable_column<'a>(
    info: &'a TableStructure,
    table: &str,
    name: &str,
) -> DriverResult<&'a TableColumn> {
    let column = &info.columns[column_index(info, table, name)?];
    if column.generated {
        return Err(invalid(format!(
            "「{}」是生成列，不能直接修改",
            column.name
        )));
    }
    Ok(column)
}

/// 校验并收集"列 → 新值"。同一条语句里同一列出现两次视为错误。
fn collect_values<'a>(
    info: &'a TableStructure,
    table: &str,
    updates: &[CellUpdate],
) -> DriverResult<(Vec<&'a TableColumn>, Vec<DbValue>)> {
    let mut columns: Vec<&'a TableColumn> = Vec::new();
    let mut values = Vec::new();
    for update in updates {
        let column = writable_column(info, table, &update.column)?;
        if columns.iter().any(|seen| seen.name == column.name) {
            return Err(invalid(format!(
                "同一列「{}」在一次修改里出现了两次",
                column.name
            )));
        }
        values.push(update.value.to_value()?);
        columns.push(column);
    }
    Ok((columns, values))
}

fn parse_key(key: &[DbCell]) -> DriverResult<Vec<DbValue>> {
    if key.is_empty() {
        return Err(invalid("没有提供定位一行的值"));
    }
    key.iter().map(DbCell::to_value).collect()
}

/// 把变更里的行键翻译成定位这一行的条件，参数追加到 `params`。
pub(crate) fn locate_row(
    dialect: Dialect,
    info: &TableStructure,
    table: &str,
    locator: &RowLocator,
    key: &[DbCell],
    params: &mut Vec<DbValue>,
) -> DriverResult<String> {
    let key = parse_key(key)?;
    let mut terms = Vec::new();
    let bind = |expr: String, value: DbValue, params: &mut Vec<DbValue>| -> String {
        // SQL Server 的 sp_executesql 绑定 NULL 为 NVARCHAR(4000)，与 VARBINARY/IMAGE 比较会报 Error 257
        if dialect == Dialect::Mssql && value == DbValue::Null {
            return format!("{expr} IS NULL");
        }
        params.push(value);
        dialect.null_safe_eq(&expr, &dialect.placeholder(params.len() - 1))
    };
    match locator {
        RowLocator::None => {
            return Err(invalid(format!(
                "「{table}」不能编辑：它是视图，或者既没有主键也没有行号，无法唯一定位一行"
            )))
        }
        RowLocator::Key { columns } => {
            if key.len() != columns.len() {
                return Err(invalid(format!(
                    "定位一行需要 {} 个主键值，收到 {} 个",
                    columns.len(),
                    key.len()
                )));
            }
            for (&index, value) in columns.iter().zip(key) {
                terms.push(bind(
                    dialect.quote_ident(&info.columns[index].name),
                    value,
                    params,
                ));
            }
        }
        RowLocator::Hidden {
            expr,
            guard,
            compare,
            ..
        } => {
            let guard_columns = if *guard { info.columns.len() } else { 0 };
            if key.len() != 1 + guard_columns {
                return Err(invalid(format!(
                    "定位这一行需要 {} 个值，收到 {} 个",
                    1 + guard_columns,
                    key.len()
                )));
            }
            terms.push(bind(expr.clone(), key[0].clone(), params));
            for (index, value) in (0..guard_columns).zip(&key[1..]) {
                terms.push(bind(compare[index].clone(), value.clone(), params));
            }
        }
    }
    Ok(terms.join(" AND "))
}

/// 把结构化的网格编辑变成带参数的语句。先删、再改、后插：把主键"腾出来"再插入是最常见的需要。
///
/// `can_write` 让驱动补充自己的值校验（例如 SQLite 只认几种基本类型）。
pub(crate) fn build_statements(
    dialect: Dialect,
    info: &TableStructure,
    table: &str,
    locator: &RowLocator,
    changes: &TableChangeset,
    can_write: impl Fn(&DbValue, &TableColumn) -> DriverResult<()>,
) -> DriverResult<Vec<BuiltStatement>> {
    if matches!(locator, RowLocator::None) {
        return Err(invalid(format!(
            "「{}」不能编辑：它是视图，或者既没有主键也没有行号，无法唯一定位一行",
            changes.table
        )));
    }
    let count = changes.updates.len() + changes.inserts.len() + changes.deletes.len();
    if count == 0 {
        return Err(invalid("没有需要提交的修改"));
    }
    if count > MAX_STATEMENTS_PER_CHANGESET {
        return Err(invalid(format!(
            "一次最多提交 {MAX_STATEMENTS_PER_CHANGESET} 条修改，这次有 {count} 条"
        )));
    }

    let mut statements: Vec<BuiltStatement> = Vec::with_capacity(count);
    for delete in &changes.deletes {
        let mut params = Vec::new();
        let predicate = locate_row(
            dialect,
            info,
            &changes.table,
            locator,
            &delete.key,
            &mut params,
        )?;
        statements.push(BuiltStatement {
            kind: StatementKind::Delete,
            sql: format!("DELETE FROM {table} WHERE {predicate}"),
            params,
            dialect,
        });
    }
    for RowUpdate { key, set } in &changes.updates {
        let (columns, values) = collect_values(info, &changes.table, set)?;
        if columns.is_empty() {
            return Err(invalid("有一行修改没有包含任何列"));
        }
        for (value, column) in values.iter().zip(&columns) {
            can_write(value, column)?;
        }
        let mut params: Vec<DbValue> = Vec::with_capacity(columns.len() + key.len());
        let assignments = columns
            .iter()
            .zip(&values)
            .map(|(column, value)| {
                if dialect == Dialect::Mssql && *value == DbValue::Null {
                    format!("{} = NULL", dialect.quote_ident(&column.name))
                } else {
                    let placeholder = dialect.placeholder(params.len());
                    params.push(value.clone());
                    format!("{} = {placeholder}", dialect.quote_ident(&column.name))
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let predicate = locate_row(dialect, info, &changes.table, locator, key, &mut params)?;
        statements.push(BuiltStatement {
            kind: StatementKind::Update,
            sql: format!("UPDATE {table} SET {assignments} WHERE {predicate}"),
            params,
            dialect,
        });
    }
    for insert in &changes.inserts {
        let (columns, values) = collect_values(info, &changes.table, &insert.values)?;
        if columns.is_empty() {
            return Err(invalid("新增的行没有填写任何值"));
        }
        for (value, column) in values.iter().zip(&columns) {
            can_write(value, column)?;
        }
        let names = columns
            .iter()
            .map(|column| dialect.quote_ident(&column.name))
            .collect::<Vec<_>>()
            .join(", ");
        let mut bound = Vec::with_capacity(values.len());
        let placeholders = values
            .into_iter()
            .map(|val| {
                if dialect == Dialect::Mssql && val == DbValue::Null {
                    "NULL".to_string()
                } else {
                    let ph = dialect.placeholder(bound.len());
                    bound.push(val);
                    ph
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        statements.push(BuiltStatement {
            kind: StatementKind::Insert,
            sql: format!("INSERT INTO {table} ({names}) VALUES ({placeholders})"),
            params: bound,
            dialect,
        });
    }
    Ok(statements)
}
