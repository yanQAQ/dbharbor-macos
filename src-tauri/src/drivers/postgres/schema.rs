//! PostgreSQL 的结构内省：对象列表、列 / 主键 / 索引 / 外键，以及 DDL。
//!
//! 对象名带模式（`public.users`）。PostgreSQL 不保存建表原文，表的 DDL 由系统目录重建，
//! 视图、索引、触发器的定义由服务器给出（`pg_get_viewdef` 等）。

use tokio_postgres::Client;

use crate::{
    drivers::{
        grid::{ColumnSql, RowLocator},
        quote_ident, CellKind, DbCell, DbObject, DiagramColumn, DiagramTables, ForeignKey,
        ObjectKind, SchemaEntry, TableColumn, TableIndex, TableStructure,
    },
    error::{AppError, ErrorCode},
};

use super::error::OpError;

/// 建立物理连接时和版本一起读取，重连后重新探测。兼容库报告的版本号未必对应实际目录。
#[derive(Clone, Copy, Default)]
pub(super) struct Catalog {
    identity: bool,
    generated: bool,
    key_count: bool,
    routine_kind: bool,
}

pub(super) async fn server_info(
    client: &Client,
) -> Result<(String, Catalog), tokio_postgres::Error> {
    let row = client.query_one(
        "SELECT version(),
            EXISTS (SELECT 1 FROM pg_catalog.pg_attribute WHERE attrelid = 'pg_catalog.pg_attribute'::regclass AND attname = 'attidentity'),
            EXISTS (SELECT 1 FROM pg_catalog.pg_attribute WHERE attrelid = 'pg_catalog.pg_attribute'::regclass AND attname = 'attgenerated'),
            EXISTS (SELECT 1 FROM pg_catalog.pg_attribute WHERE attrelid = 'pg_catalog.pg_index'::regclass AND attname = 'indnkeyatts'),
            EXISTS (SELECT 1 FROM pg_catalog.pg_attribute WHERE attrelid = 'pg_catalog.pg_proc'::regclass AND attname = 'prokind')",
        &[],
    ).await?;
    Ok((
        row.try_get(0)?,
        Catalog {
            identity: row.try_get(1)?,
            generated: row.try_get(2)?,
            key_count: row.try_get(3)?,
            routine_kind: row.try_get(4)?,
        },
    ))
}

impl Catalog {
    fn routine_kind_sql(self) -> &'static str {
        if self.routine_kind {
            "p.prokind::text"
        } else {
            // 11 之前没有存储过程，仍须排除聚合和窗口函数。
            "CASE WHEN NOT p.proisagg AND NOT p.proiswindow THEN 'f'::text END"
        }
    }
}

/// 用户能看到的关系：表、分区表、外表、视图、物化视图，且当前账号有查询权限。
const USER_RELATIONS: &str = "c.relkind IN ('r', 'p', 'f', 'v', 'm') \
     AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
     AND has_table_privilege(c.oid, 'SELECT')";

fn invalid(message: impl Into<String>) -> OpError {
    OpError::fatal(AppError::new(ErrorCode::Validation, message))
}

fn qualified(schema: &str, name: &str) -> String {
    format!("{schema}.{name}")
}

/// 列在 SQL 里怎么引用，以及怎么变成单元格。
pub(crate) struct TableColumns {
    /// 已经引用好的 `模式.表`。
    pub qualified: String,
    pub sql: Vec<ColumnSql>,
    pub locator: RowLocator,
    /// 每个输出列（可见列在前，隐藏的行号在后）的非空值是什么类型。
    pub kinds: Vec<CellKind>,
}

struct Resolved {
    schema: String,
    name: String,
    oid: u32,
    kind: ObjectKind,
    relkind: char,
}

const RESOLVE_SQL: &str = "SELECT n.nspname, c.relname, c.oid, c.relkind::text \
     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
     WHERE ($1::text IS NULL OR n.nspname = $1) AND c.relname = $2 AND has_table_privilege(c.oid, 'SELECT') \
       AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
       AND c.relkind IN ('r', 'p', 'f', 'v', 'm') \
     ORDER BY n.nspname";

async fn resolve_rows(
    client: &Client,
    schema: Option<&str>,
    name: &str,
) -> Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
    client.query(RESOLVE_SQL, &[&schema, &name]).await
}

fn kind_of(relkind: char) -> ObjectKind {
    match relkind {
        'v' | 'm' => ObjectKind::View,
        _ => ObjectKind::Table,
    }
}

/// 按名字找出一个关系。没带模式名时要求全局唯一，有同名就提示用户写全。
async fn resolve(client: &Client, table: &str) -> Result<Resolved, OpError> {
    let (schema, name) = match table.split_once('.') {
        Some((schema, name)) => (Some(schema), name),
        None => (None, table),
    };
    let mut rows = resolve_rows(client, schema, name).await?;
    // 名字里本身带点、又没写模式名的表：整体当作表名再找一次
    if schema.is_some() && rows.is_empty() {
        rows = resolve_rows(client, None, table).await?;
    }
    let pick = |row: &tokio_postgres::Row| Resolved {
        schema: row.get(0),
        name: row.get(1),
        oid: row.get(2),
        kind: kind_of(first_char(row.get(3))),
        relkind: first_char(row.get(3)),
    };
    match rows.len() {
        1 => Ok(pick(&rows[0])),
        0 => Err(OpError::fatal(AppError::new(
            ErrorCode::NotFound,
            format!("数据库里没有叫「{table}」的表或视图"),
        ))),
        _ => {
            let names: Vec<String> = rows
                .iter()
                .map(|row| qualified(row.get(0), row.get(1)))
                .collect();
            Err(invalid(format!(
                "有多个叫「{name}」的对象，请带上模式名：{}",
                names.join("、")
            )))
        }
    }
}

pub(crate) async fn diagram_tables(
    client: &Client,
    names: &[String],
) -> Result<DiagramTables, OpError> {
    let mut tables = DiagramTables::new();
    // LEFT JOIN 保留 PostgreSQL 允许的零列表。只读 pg_catalog，主键与外键按约束列号匹配。
    let columns = format!(
        "SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull,
                EXISTS (SELECT 1 FROM pg_constraint pk WHERE pk.conrelid = c.oid
                        AND pk.contype = 'p' AND a.attnum = ANY(pk.conkey))
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
         WHERE {USER_RELATIONS} AND c.relkind IN ('r', 'p', 'f')
           AND n.nspname || '.' || c.relname = ANY($1::text[])
         ORDER BY c.oid, a.attnum"
    );
    for row in client.query(&columns, &[&names]).await? {
        let table = tables.entry(qualified(row.get(0), row.get(1))).or_default();
        if let Some(name) = row.get(2) {
            table.columns.push(DiagramColumn {
                name,
                declared_type: row.get(3),
                nullable: !row.get::<_, bool>(4),
                primary_key: row.get(5),
            });
        }
    }
    let keys = format!(
        "SELECT n.nspname, c.relname, a.attname, rn.nspname, rc.relname, ra.attname
         FROM pg_constraint fk
         JOIN pg_class c ON c.oid = fk.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_class rc ON rc.oid = fk.confrelid JOIN pg_namespace rn ON rn.oid = rc.relnamespace
         CROSS JOIN LATERAL generate_subscripts(fk.conkey, 1) k(pos)
         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = fk.conkey[k.pos]
         JOIN pg_attribute ra ON ra.attrelid = rc.oid AND ra.attnum = fk.confkey[k.pos]
         WHERE {USER_RELATIONS} AND fk.contype = 'f' AND n.nspname || '.' || c.relname = ANY($1::text[])
         ORDER BY c.oid, fk.conname, k.pos"
    );
    for row in client.query(&keys, &[&names]).await? {
        if let Some(table) = tables.get_mut(&qualified(row.get(0), row.get(1))) {
            table.foreign_keys.push(ForeignKey {
                column: row.get(2),
                references_table: qualified(row.get(3), row.get(4)),
                references_column: row.get(5),
            });
        }
    }
    Ok(tables)
}

pub(super) async fn list_objects(
    client: &Client,
    catalog: Catalog,
) -> Result<Vec<DbObject>, OpError> {
    let mut objects = Vec::new();
    let tables = client
        .query(
            &format!(
                "SELECT n.nspname, c.relname, c.relkind::text \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE {USER_RELATIONS} ORDER BY n.nspname, c.relname"
            ),
            &[],
        )
        .await?;
    for row in &tables {
        let schema: String = row.get(0);
        let name: String = row.get(1);
        objects.push(DbObject {
            kind: kind_of(first_char(row.get(2))),
            name: qualified(&schema, &name),
            table: None,
            signature: None,
        });
    }

    // 只列单独建的索引；主键和唯一约束背后的索引归在表的结构里
    let indexes = client
        .query(
            &format!(
                "SELECT n.nspname, ic.relname, tn.nspname AS table_schema, tc.relname AS table_name \
                 FROM pg_index i \
                 JOIN pg_class ic ON ic.oid = i.indexrelid \
                 JOIN pg_namespace n ON n.oid = ic.relnamespace \
                 JOIN pg_class tc ON tc.oid = i.indrelid \
                 JOIN pg_namespace tn ON tn.oid = tc.relnamespace \
                 WHERE NOT EXISTS (\
                     SELECT 1 FROM pg_constraint con WHERE con.conrelid = i.indrelid AND con.conindid = i.indexrelid) \
                   AND EXISTS (\
                     SELECT 1 FROM pg_class c JOIN pg_namespace cn ON cn.oid = c.relnamespace \
                     WHERE c.oid = i.indrelid AND {USER_RELATIONS}) \
                 ORDER BY tn.nspname, tc.relname, ic.relname"
            ),
            &[],
        )
        .await?;
    for row in &indexes {
        let schema: String = row.get(0);
        objects.push(DbObject {
            kind: ObjectKind::Index,
            name: qualified(&schema, row.get(1)),
            table: Some(qualified(row.get(2), row.get(3))),
            signature: None,
        });
    }

    let triggers = client
        .query(
            &format!(
                "SELECT tn.nspname, t.tgname, cn.nspname AS table_schema, c.relname AS table_name \
                 FROM pg_trigger t \
                 JOIN pg_class c ON c.oid = t.tgrelid \
                 JOIN pg_namespace cn ON cn.oid = c.relnamespace \
                 JOIN pg_namespace tn ON tn.oid = c.relnamespace \
                 WHERE NOT t.tgisinternal \
                   AND EXISTS (\
                     SELECT 1 FROM pg_class x JOIN pg_namespace n ON n.oid = x.relnamespace \
                     WHERE x.oid = t.tgrelid AND {USER_RELATIONS}) \
                 ORDER BY cn.nspname, c.relname, t.tgname"
            ),
            &[],
        )
        .await?;
    for row in &triggers {
        let schema: String = row.get(0);
        objects.push(DbObject {
            kind: ObjectKind::Trigger,
            name: qualified(&schema, row.get(1)),
            table: Some(qualified(row.get(2), row.get(3))),
            signature: None,
        });
    }

    // 普通用户函数与存储过程：排除系统模式、C / internal 语言函数（pg_get_functiondef 不支持），
    // 以及扩展自带的函数（避免把扩展的几十个函数混进用户对象树）
    let kind = catalog.routine_kind_sql();
    let routines = client
        .query(
            &format!(
                "SELECT n.nspname, p.proname, {kind}, pg_get_function_identity_arguments(p.oid) \
             FROM pg_proc p \
             JOIN pg_namespace n ON n.oid = p.pronamespace \
             JOIN pg_language l ON l.oid = p.prolang \
             WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
               AND {kind} IN ('f', 'p') \
               AND l.lanname NOT IN ('internal', 'c') \
               AND has_schema_privilege(n.oid, 'USAGE') \
               AND NOT EXISTS (\
                 SELECT 1 FROM pg_depend d \
                 WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e') \
             ORDER BY n.nspname, 3, p.proname, pg_get_function_identity_arguments(p.oid)"
            ),
            &[],
        )
        .await?;
    for row in &routines {
        let schema: String = row.get(0);
        let name: String = row.get(1);
        let kind = match first_char(row.get(2)) {
            'p' => ObjectKind::Procedure,
            _ => ObjectKind::Function,
        };
        let signature: String = row.get(3);
        objects.push(DbObject {
            kind,
            name: qualified(&schema, &name),
            table: None,
            signature: Some(signature),
        });
    }
    Ok(objects)
}

/// 全部表与视图的列名，补全用。与 `list_objects` 列出的是同一批关系。
pub(crate) async fn completion_schema(client: &Client) -> Result<Vec<SchemaEntry>, OpError> {
    let rows = client
        .query(
            &format!(
                "SELECT n.nspname, c.relname, c.relkind::text, a.attname \
                 FROM pg_attribute a \
                 JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE {USER_RELATIONS} AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY n.nspname, c.relname, a.attnum"
            ),
            &[],
        )
        .await?;
    let mut entries: Vec<SchemaEntry> = Vec::new();
    for row in &rows {
        let name = qualified(&row.get::<_, String>(0), &row.get::<_, String>(1));
        let column: String = row.get(3);
        match entries.last_mut() {
            // 结果按关系排好了：同一个关系的列连在一起
            Some(entry) if entry.name == name => entry.columns.push(column),
            _ => entries.push(SchemaEntry {
                kind: kind_of(first_char(row.get(2))),
                name,
                columns: vec![column],
            }),
        }
    }
    Ok(entries)
}

/// `search_path` 上第一个存在的模式：不带模式名的表名默认在它下面（补全按它找表）。一个都不存在时是 `None`。
pub(crate) async fn default_schema(client: &Client) -> Result<Option<String>, OpError> {
    let row = client.query_one("SELECT current_schema()", &[]).await?;
    Ok(row.try_get(0)?)
}

/// 服务器给的一位类型标记（`"char"`，取出来时已转成 text）取其第一个字符；空值记作 `\0`。
fn tag(value: Option<&str>) -> char {
    value.and_then(|value| value.chars().next()).unwrap_or('\0')
}

fn first_char(value: String) -> char {
    value.chars().next().unwrap_or('\0')
}

fn is_text_like(base: &str, typtype: char) -> bool {
    typtype == 'e'
        || matches!(
            base,
            "text" | "varchar" | "bpchar" | "name" | "char" | "citext" | "xml" | "cstring"
        )
}

/// 基础类型名 → 单元格类型。没列到的都按文本处理（区间、点、inet、自定义类型……）：
/// 它们的文本写法服务器自己认，原样回传即可。
fn cell_kind(base: &str, is_array: bool) -> CellKind {
    if is_array {
        return CellKind::Array;
    }
    match base {
        "bool" => CellKind::Bool,
        "int2" | "int4" | "int8" => CellKind::Int,
        "oid" | "xid" | "cid" | "xid8" => CellKind::Uint,
        "float4" | "float8" => CellKind::Float,
        "numeric" => CellKind::Numeric,
        "bytea" => CellKind::Bytes,
        "json" | "jsonb" => CellKind::Json,
        "uuid" => CellKind::Uuid,
        "date" => CellKind::Date,
        "time" | "timetz" => CellKind::Time,
        "timestamp" | "timestamptz" => CellKind::DateTime,
        "interval" => CellKind::Interval,
        _ => CellKind::Text,
    }
}

/// 查询结果的文本 → 单元格。
pub(crate) fn cell_from(kind: CellKind, text: Option<String>) -> Result<DbCell, OpError> {
    let Some(text) = text else {
        return Ok(DbCell {
            kind: CellKind::Null,
            value: None,
        });
    };
    let value = match kind {
        // 转成 text 之后是 true / false；不转则是 t / f，两种都认
        CellKind::Bool => Some(
            crate::drivers::value::parse_bool(&text)
                .ok_or_else(|| invalid("服务器返回的布尔值无法识别"))?
                .to_string(),
        ),
        CellKind::Bytes => Some(
            text.strip_prefix("\\x")
                .filter(|hex| hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_string)
                .ok_or_else(|| invalid("服务器返回的二进制值不是十六进制格式"))?,
        ),
        _ => Some(text),
    };
    Ok(DbCell { kind, value })
}

struct RawColumn {
    name: String,
    default_value: Option<String>,
    identity: Option<String>,
    base: String,
    typtype: Option<String>,
    is_array: bool,
    orderable: bool,
}

fn column_sql(catalog: Catalog) -> String {
    let identity = if catalog.identity {
        "a.attidentity::text"
    } else {
        "NULL::text"
    };
    let generated = if catalog.generated {
        "a.attgenerated::text"
    } else {
        "NULL::text"
    };
    format!("WITH RECURSIVE base AS (\
         SELECT a.attnum, a.atttypid AS oid, 0 AS depth \
         FROM pg_attribute a WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped \
         UNION ALL \
         SELECT b.attnum, t.typbasetype, b.depth + 1 FROM base b JOIN pg_type t ON t.oid = b.oid \
         WHERE t.typbasetype <> 0), \
     resolved AS (\
         SELECT b.attnum, b.oid FROM base b \
         WHERE NOT EXISTS (SELECT 1 FROM pg_type t WHERE t.oid = b.oid AND t.typbasetype <> 0)) \
     SELECT a.attname, format_type(a.atttypid, a.atttypmod) AS declared, a.attnotnull, \
            {identity}, {generated}, pg_get_expr(d.adbin, d.adrelid) AS default_value, \
            CASE WHEN t.typnamespace = 'pg_catalog'::regnamespace OR t.typname = 'citext' THEN t.typname ELSE ''::name END AS base, t.typtype::text, \
            (t.typelem <> 0 AND t.typinput = 'array_in'::regproc) AS is_array, \
            EXISTS (SELECT 1 FROM pg_operator o WHERE o.oprname = '>' \
                    AND o.oprleft IN (r.oid, 2277, 7000) AND o.oprright IN (r.oid, 2277, 7000)) AS orderable \
     FROM pg_attribute a \
     JOIN resolved r ON r.attnum = a.attnum \
     JOIN pg_type t ON t.oid = r.oid \
     LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
     WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped \
     ORDER BY a.attnum")
}

struct RawConstraint {
    contype: char,
    /// 本表的列，按约束里的次序。
    columns: Vec<String>,
    ref_schema: Option<String>,
    ref_table: Option<String>,
    ref_columns: Option<Vec<String>>,
}

const CONSTRAINT_SQL: &str =
    "SELECT con.contype::text, con.conname, pg_get_constraintdef(con.oid, true), \
            src.cols, fn.nspname, fc.relname, dst.cols \
     FROM pg_constraint con \
     JOIN LATERAL (\
         SELECT array_agg(a.attname ORDER BY k.ord) AS cols \
         FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord) \
         JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum) src ON true \
     LEFT JOIN pg_class fc ON fc.oid = con.confrelid \
     LEFT JOIN pg_namespace fn ON fn.oid = fc.relnamespace \
     LEFT JOIN LATERAL (\
         SELECT array_agg(fa.attname ORDER BY k.ord) AS cols \
         FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord) \
         JOIN pg_attribute fa ON fa.attrelid = con.confrelid AND fa.attnum = k.attnum) dst ON true \
     WHERE con.conrelid = $1 ORDER BY con.contype, con.conname";

struct RawIndex {
    name: String,
    unique: bool,
    origin: &'static str,
    columns: Vec<Option<String>>,
    definition: String,
}

async fn load_indexes(
    client: &Client,
    catalog: Catalog,
    oid: u32,
) -> Result<Vec<RawIndex>, tokio_postgres::Error> {
    let keys = if catalog.key_count {
        "i.indnkeyatts"
    } else {
        "i.indnatts"
    };
    let rows = client
        .query(
            &format!("SELECT ic.relname, i.indisunique, i.indisprimary, i.indnatts, pg_get_indexdef(i.indexrelid), \
                    array_agg(pg_get_indexdef(i.indexrelid, k, true) ORDER BY k) AS cols, \
                    EXISTS (SELECT 1 FROM pg_constraint con WHERE con.conrelid = i.indrelid \
                            AND con.conindid = i.indexrelid AND con.contype IN ('u', 'x')) AS is_unique \
             FROM pg_index i \
             JOIN pg_class ic ON ic.oid = i.indexrelid \
             CROSS JOIN LATERAL generate_series(1, {keys}) AS k \
             WHERE i.indrelid = $1 \
             GROUP BY ic.relname, i.indexrelid, i.indrelid, i.indisunique, i.indisprimary, i.indnatts \
             ORDER BY ic.relname"),
            &[&oid],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let natts: i16 = row.get(3);
            let mut columns: Vec<Option<String>> = row.get(5);
            // 覆盖索引（INCLUDE）多出来的列不算在键里
            columns.resize(natts.max(0) as usize, None);
            RawIndex {
                name: row.get(0),
                unique: row.get(1),
                origin: if row.get::<_, bool>(2) {
                    "pk"
                } else if row.get::<_, bool>(6) {
                    "u"
                } else {
                    "c"
                },
                columns,
                definition: row.get(4),
            }
        })
        .collect())
}

/// 读出一张表（或视图）的结构，顺带算好网格里各列的引用方式。
pub(super) async fn table_columns(
    client: &Client,
    catalog: Catalog,
    table: &str,
) -> Result<(TableStructure, TableColumns), OpError> {
    let relation = resolve(client, table).await?;
    let column_rows = client.query(&column_sql(catalog), &[&relation.oid]).await?;
    let columns: Vec<TableColumn> = column_rows
        .iter()
        .map(|row| TableColumn {
            name: row.get(0),
            declared_type: row.get(1),
            nullable: !row.get::<_, bool>(2),
            primary_key: false,
            primary_key_position: 0,
            default_value: row.get(5),
            generated: tag(row.get::<_, Option<String>>(4).as_deref()) != '\0',
            extras: None,
        })
        .collect();
    let raw: Vec<RawColumn> = column_rows
        .iter()
        .map(|row| RawColumn {
            name: row.get(0),
            default_value: row.get(5),
            identity: row.get(3),
            base: row.get(6),
            typtype: row.get(7),
            is_array: row.get(8),
            orderable: row.get(9),
        })
        .collect();

    let constraint_rows = client.query(CONSTRAINT_SQL, &[&relation.oid]).await?;
    // CHECK (true) 等约束没有列，array_agg 返回 NULL。定位和关联只需要主键与外键。
    let mut constraints = Vec::new();
    for row in &constraint_rows {
        let contype = first_char(row.try_get(0)?);
        if matches!(contype, 'p' | 'f') {
            constraints.push(RawConstraint {
                contype,
                columns: row.try_get(3)?,
                ref_schema: row.try_get(4)?,
                ref_table: row.try_get(5)?,
                ref_columns: row.try_get(6)?,
            });
        }
    }

    let is_table = relation.kind == ObjectKind::Table;
    let indexes = if is_table {
        load_indexes(client, catalog, relation.oid).await?
    } else {
        Vec::new()
    };

    // 主键：约束里的列次序就是定位列的次序
    let primary_key: Vec<String> = constraints
        .iter()
        .find(|constraint| constraint.contype == 'p')
        .map(|constraint| constraint.columns.clone())
        .unwrap_or_default();
    let columns = columns
        .into_iter()
        .map(|mut column| {
            if let Some(position) = primary_key.iter().position(|name| *name == column.name) {
                column.primary_key = true;
                column.primary_key_position = position as i64 + 1;
            }
            column
        })
        .collect();

    let foreign_keys: Vec<ForeignKey> = constraints
        .iter()
        .filter(|constraint| constraint.contype == 'f')
        .flat_map(|constraint| {
            let references_table = qualified(
                constraint.ref_schema.as_deref().unwrap_or_default(),
                constraint.ref_table.as_deref().unwrap_or_default(),
            );
            constraint
                .columns
                .iter()
                .zip(constraint.ref_columns.iter().flatten())
                .map(|(column, referenced)| ForeignKey {
                    column: column.clone(),
                    references_table: references_table.clone(),
                    references_column: Some(referenced.clone()),
                })
                .collect::<Vec<_>>()
        })
        .collect();

    // 定位一行：有主键用主键；普通表没有主键用系统列 ctid，并带上全部列做保险；
    // 分区表、外表、视图没有可用的行号，不可编辑
    let key_columns: Option<Vec<String>> = if !primary_key.is_empty() {
        Some(primary_key.clone())
    } else if relation.relkind == 'r' {
        Some(vec!["ctid".to_string()])
    } else {
        None
    };
    let by_ctid = matches!(key_columns.as_deref(), Some([key]) if key == "ctid");

    let mut sql: Vec<ColumnSql> = raw
        .iter()
        .map(|column| {
            let ident = quote_ident(&column.name);
            let typtype = tag(column.typtype.as_deref());
            ColumnSql {
                select: format!("{ident}::text"),
                // 没有大小比较的类型（json、xml、tsvector……）按文本排，游标比较也用文本，两边一致
                order: if column.orderable {
                    ident.clone()
                } else {
                    format!("CAST({ident} AS text)")
                },
                text: if is_text_like(&column.base, typtype) {
                    None
                } else {
                    Some(format!("CAST({ident} AS text)"))
                },
            }
        })
        .collect();
    let mut kinds: Vec<CellKind> = raw
        .iter()
        .map(|column| cell_kind(&column.base, column.is_array))
        .collect();
    let locator = match key_columns.as_deref() {
        Some(_) if by_ctid => {
            sql.push(ColumnSql {
                select: "ctid::text".to_string(),
                order: "ctid".to_string(),
                text: Some("ctid::text".to_string()),
            });
            kinds.push(CellKind::Text);
            RowLocator::Hidden {
                select: "ctid::text".to_string(),
                expr: "ctid".to_string(),
                guard: true,
                // 按文本比较：json、数组、自定义类型多半没有相等运算符，文本形式却总能比
                compare: raw
                    .iter()
                    .map(|column| format!("{}::text", quote_ident(&column.name)))
                    .collect(),
            }
        }
        Some(keys) => {
            let indexes = keys
                .iter()
                .map(|key| {
                    raw.iter()
                        .position(|column| &column.name == key)
                        .ok_or_else(|| invalid(format!("主键列「{key}」不在列清单里")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            RowLocator::Key { columns: indexes }
        }
        None => RowLocator::None,
    };

    let autoincrement = raw.iter().any(|column| {
        tag(column.identity.as_deref()) != '\0'
            || column
                .default_value
                .as_deref()
                .is_some_and(|default| default.starts_with("nextval("))
    });
    let structure = TableStructure {
        kind: relation.kind,
        columns,
        indexes: indexes
            .iter()
            .map(|index| TableIndex {
                name: qualified(&relation.schema, &index.name),
                unique: index.unique,
                origin: index.origin.to_string(),
                columns: index.columns.clone(),
            })
            .collect(),
        foreign_keys,
        key_columns: key_columns.clone(),
        editable: key_columns.is_some(),
        autoincrement,
    };
    let table_columns = TableColumns {
        qualified: format!(
            "{}.{}",
            quote_ident(&relation.schema),
            quote_ident(&relation.name)
        ),
        sql,
        locator,
        kinds,
    };
    Ok((structure, table_columns))
}

pub(super) async fn load_structure(
    client: &Client,
    catalog: Catalog,
    table: &str,
) -> Result<TableStructure, OpError> {
    Ok(table_columns(client, catalog, table).await?.0)
}

/// 分区信息：第一行是分区键（如果有），之后每个分区一行建表语句。
async fn partition_sql(
    client: &Client,
    relation: &Resolved,
) -> Result<Vec<String>, tokio_postgres::Error> {
    let mut lines = Vec::new();
    // 旧版本没有分区函数，普通表也不必多跑一次查询。
    if relation.relkind != 'p' {
        return Ok(lines);
    }
    let key: Option<String> = client
        .query_one("SELECT pg_get_partkeydef($1)", &[&relation.oid])
        .await?
        .get(0);
    if let Some(key) = key {
        lines.push(format!("PARTITION BY {key}"));
        let parts = client
            .query(
                "SELECT pg_get_expr(c.relpartbound, c.oid), n.nspname, c.relname \
                 FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE i.inhparent = $1 ORDER BY n.nspname, c.relname",
                &[&relation.oid],
            )
            .await?;
        let parent = structure_name(&relation.schema, &relation.name);
        for part in parts {
            let bound: String = part.get(0);
            let schema: String = part.get(1);
            let name: String = part.get(2);
            lines.push(format!(
                "CREATE TABLE {} PARTITION OF {parent} {bound};",
                structure_name(&schema, &name)
            ));
        }
    }
    Ok(lines)
}

/// 表的 DDL。PostgreSQL 不保存建表原文，这里按系统目录重建；约束与索引的定义由服务器给出。
async fn table_ddl(
    client: &Client,
    catalog: Catalog,
    relation: &Resolved,
) -> Result<String, OpError> {
    let column_rows = client.query(&column_sql(catalog), &[&relation.oid]).await?;
    let mut lines: Vec<String> = Vec::new();
    for row in &column_rows {
        let name: String = row.get(0);
        let declared: String = row.get(1);
        let not_null: bool = row.get(2);
        let identity: Option<String> = row.get(3);
        let generated: Option<String> = row.get(4);
        let default_value: Option<String> = row.get(5);
        let mut line = format!("    {} {declared}", quote_ident(&name));
        if tag(generated.as_deref()) != '\0' {
            let storage = match generated.as_deref() {
                Some("s") => "STORED",
                Some("v") => "VIRTUAL",
                _ => return Err(invalid("无法识别生成列的存储方式")),
            };
            let expression = default_value
                .as_deref()
                .ok_or_else(|| invalid("生成列缺少表达式"))?;
            line.push_str(&format!(" GENERATED ALWAYS AS ({expression}) {storage}"));
        } else if tag(identity.as_deref()) == 'a' {
            line.push_str(" GENERATED ALWAYS AS IDENTITY");
        } else if tag(identity.as_deref()) == 'd' {
            line.push_str(" GENERATED BY DEFAULT AS IDENTITY");
        } else if let Some(default_value) = default_value {
            line.push_str(&format!(" DEFAULT {default_value}"));
        }
        if not_null {
            line.push_str(" NOT NULL");
        }
        lines.push(line);
    }
    let constraint_rows = client.query(CONSTRAINT_SQL, &[&relation.oid]).await?;
    for row in &constraint_rows {
        let contype: char = first_char(row.get(0));
        let name: String = row.get(1);
        let definition: String = row.get(2);
        // 非空约束在列定义里已经写了
        if contype == 'n' {
            continue;
        }
        lines.push(format!(
            "    CONSTRAINT {} {definition}",
            quote_ident(&name)
        ));
    }

    let head = format!(
        "CREATE TABLE {}.{} (",
        quote_ident(&relation.schema),
        quote_ident(&relation.name)
    );
    let tail = partition_sql(client, relation).await?;
    let mut ddl = String::new();
    ddl.push_str("-- PostgreSQL 不保存建表原文，以下由系统目录重建。\n");
    ddl.push_str(&head);
    ddl.push('\n');
    ddl.push_str(&lines.join(",\n"));
    ddl.push_str("\n)");
    if let Some(partition) = tail.first() {
        ddl.push_str(&format!("\n{partition}"));
    }
    ddl.push(';');
    for partition in tail.iter().skip(1) {
        ddl.push_str(&format!("\n{partition}"));
    }

    let indexes = load_indexes(client, catalog, relation.oid).await?;
    // 主键和唯一约束的定义已经在约束里；这里只列单独建的索引
    for index in indexes.iter().filter(|index| index.origin == "c") {
        ddl.push_str(&format!("\n{};", index.definition));
    }
    let triggers = client
        .query(
            "SELECT pg_get_triggerdef(t.oid) FROM pg_trigger t WHERE t.tgrelid = $1 AND NOT t.tgisinternal ORDER BY t.tgname",
            &[&relation.oid],
        )
        .await?;
    for trigger in triggers {
        let definition: String = trigger.get(0);
        ddl.push_str(&format!("\n{definition};"));
    }
    Ok(ddl)
}

pub(super) async fn object_ddl(
    client: &Client,
    catalog: Catalog,
    object: &DbObject,
) -> Result<String, OpError> {
    // 先按对象类型分派：表和视图没有"所属表"，索引和触发器在对象列表里带着它
    match object.kind {
        ObjectKind::Table | ObjectKind::View => relation_ddl(client, catalog, object).await,
        ObjectKind::Index => index_or_trigger_ddl(client, object).await,
        ObjectKind::Trigger => {
            let Some(table) = object.table.as_deref() else {
                return index_or_trigger_ddl(client, object).await;
            };
            let (schema, trigger) = object
                .name
                .split_once('.')
                .ok_or_else(|| not_found(object))?;
            let table_name = table.split_once('.').map(|(_, name)| name).unwrap_or(table);
            let row = client
                .query_one(
                    "SELECT pg_get_triggerdef(t.oid) FROM pg_trigger t \
                     JOIN pg_class c ON c.oid = t.tgrelid \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE t.tgname = $1 AND c.relname = $2 AND n.nspname = $3 AND NOT t.tgisinternal",
                    &[&trigger, &table_name, &schema],
                )
                .await
                .map_err(|_| not_found(object))?;
            let definition = row
                .try_get::<_, Option<String>>(0)
                .ok()
                .flatten()
                .ok_or_else(|| not_found(object))?;
            Ok(format!("{definition};"))
        }
        ObjectKind::Function | ObjectKind::Procedure => routine_ddl(client, catalog, object).await,
    }
}

async fn routine_ddl(
    client: &Client,
    catalog: Catalog,
    object: &DbObject,
) -> Result<String, OpError> {
    let prokind = match object.kind {
        ObjectKind::Function => "f",
        ObjectKind::Procedure => "p",
        _ => return Err(not_found(object)),
    };
    let (schema, name) = object
        .name
        .split_once('.')
        .ok_or_else(|| not_found(object))?;
    let kind = catalog.routine_kind_sql();
    let signature = object.signature.as_deref();
    let rows = client
        .query(
            &format!(
                "SELECT pg_get_functiondef(p.oid) \
             FROM pg_proc p \
             JOIN pg_namespace n ON n.oid = p.pronamespace \
             JOIN pg_language l ON l.oid = p.prolang \
             WHERE n.nspname = $1 AND p.proname = $2 AND {kind} = $3 \
               AND ($4::text IS NULL OR pg_get_function_identity_arguments(p.oid) = $4) \
               AND l.lanname NOT IN ('internal', 'c') \
               AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
               AND has_schema_privilege(n.oid, 'USAGE')"
            ),
            &[&schema, &name, &prokind, &signature],
        )
        .await?;
    match rows.as_slice() {
        [row] => {
            let definition = row
                .try_get::<_, Option<String>>(0)
                .ok()
                .flatten()
                .ok_or_else(|| not_found(object))?;
            let trimmed = definition.trim_end();
            Ok(if trimmed.ends_with(';') {
                trimmed.to_string()
            } else {
                format!("{trimmed};")
            })
        }
        [] => Err(not_found(object)),
        _ => Err(invalid(format!(
            "有多个同名的重载对象「{}」，请带上参数签名再查看定义",
            object.name
        ))),
    }
}

/// 表、分区表、视图、物化视图的定义。
async fn relation_ddl(
    client: &Client,
    catalog: Catalog,
    object: &DbObject,
) -> Result<String, OpError> {
    let relation = resolve(client, &object.name).await?;
    if relation.kind == ObjectKind::View {
        let definition = client
            .query_one("SELECT pg_get_viewdef($1::oid, true)", &[&relation.oid])
            .await
            .map_err(|_| not_found(object))?
            .try_get::<_, Option<String>>(0)
            .ok()
            .flatten()
            .ok_or_else(|| not_found(object))?;
        let materialized = if relation.relkind == 'm' {
            "MATERIALIZED "
        } else {
            ""
        };
        return Ok(format!(
            "CREATE {materialized}VIEW {} AS\n{definition};",
            structure_name(&relation.schema, &relation.name)
        ));
    }
    table_ddl(client, catalog, &relation).await
}

fn structure_name(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

fn not_found(object: &DbObject) -> OpError {
    OpError::fatal(AppError::new(
        ErrorCode::NotFound,
        format!("找不到对象「{}」的定义", object.display_name()),
    ))
}

async fn index_or_trigger_ddl(client: &Client, object: &DbObject) -> Result<String, OpError> {
    let (schema, name) = object
        .name
        .split_once('.')
        .ok_or_else(|| not_found(object))?;
    let sql = match object.kind {
        ObjectKind::Index => {
            "SELECT pg_get_indexdef(c.oid) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relname = $1 AND n.nspname = $2 AND c.relkind = 'i'"
        }
        ObjectKind::Trigger => {
            "SELECT pg_get_triggerdef(t.oid) FROM pg_trigger t \
             JOIN pg_class c ON c.oid = t.tgrelid \
             JOIN pg_namespace tn ON tn.oid = c.relnamespace \
             WHERE t.tgname = $1 AND tn.nspname = $2 AND NOT t.tgisinternal"
        }
        _ => return Err(not_found(object)),
    };
    let rows = client.query(sql, &[&name, &schema]).await?;
    match rows.as_slice() {
        [row] => {
            let definition = row
                .try_get::<_, Option<String>>(0)
                .ok()
                .flatten()
                .ok_or_else(|| not_found(object))?;
            Ok(format!("{definition};"))
        }
        [] => Err(not_found(object)),
        _ => Err(invalid(format!(
            "模式「{schema}」里有多张表都有叫「{name}」的触发器，请指定所属的表"
        ))),
    }
}
