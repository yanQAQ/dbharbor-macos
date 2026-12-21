//! SQL Server 结构内省（`sys.*` 系统视图）：对象树、补全清单、列/主键/索引/外键与 DDL 合成。

use std::collections::BTreeMap;

use tiberius::Row;

use super::{bind_query, error::classify, row_text, MssqlClient};
use crate::{
    drivers::{
        grid::{ColumnSql, RowLocator},
        session::OpError,
        CellKind, ColumnExtras, DbObject, DbValue, DiagramColumn, DiagramTables, Dialect,
        ForeignKey, ObjectKind, SchemaEntry, TableColumn, TableIndex, TableStructure,
    },
    error::{AppError, ErrorCode},
};

const SYSTEM_SCHEMAS: &str =
    "('sys', 'INFORMATION_SCHEMA', 'guest', 'db_owner', 'db_accessadmin', \
    'db_securityadmin', 'db_ddladmin', 'db_backupoperator', 'db_datareader', 'db_datawriter', \
    'db_denydatareader', 'db_denydatawriter')";

pub(crate) struct TableColumns {
    pub canonical: String,
    pub qualified: String,
    pub sql: Vec<ColumnSql>,
    pub locator: RowLocator,
    pub kinds: Vec<CellKind>,
    pub system_types: Vec<String>,
}

fn invalid(message: impl Into<String>) -> OpError {
    OpError::fatal(AppError::new(ErrorCode::Validation, message))
}

fn not_found(object: &DbObject) -> OpError {
    OpError::fatal(AppError::new(
        ErrorCode::NotFound,
        format!("找不到对象「{}」的定义", object.name),
    ))
}

pub(crate) async fn resolve_name(
    client: &mut MssqlClient,
    name: &str,
) -> Result<(String, String), OpError> {
    if let Some((schema, obj)) = name.split_once('.') {
        if schema.is_empty() || obj.is_empty() {
            return Err(invalid(format!("对象名不完整：{name}")));
        }
        return Ok((schema.to_string(), obj.to_string()));
    }
    let schema = default_schema(client)
        .await?
        .unwrap_or_else(|| "dbo".to_string());
    Ok((schema, name.to_string()))
}

pub(crate) fn split_name(name: &str) -> Result<(&str, &str), OpError> {
    name.split_once('.')
        .ok_or_else(|| invalid(format!("请带上模式名，例如 dbo.{name}")))
}

pub(crate) fn quoted(name: &str) -> Result<String, OpError> {
    let (schema, table) = split_name(name)?;
    Ok(format!(
        "{}.{}",
        Dialect::Mssql.quote_ident(schema),
        Dialect::Mssql.quote_ident(table)
    ))
}

async fn query_rows(
    client: &mut MssqlClient,
    sql: &str,
    values: &[DbValue],
) -> Result<Vec<Row>, OpError> {
    bind_query(sql, values)
        .query(client)
        .await
        .map_err(|err| classify(err, "读取结构"))?
        .into_first_result()
        .await
        .map_err(|err| classify(err, "读取结构"))
}

struct RawColumn {
    name: String,
    data_type: String,
    system_type: String,
    max_length: i64,
    precision: i64,
    scale: i64,
    nullable: bool,
    is_identity: bool,
    is_computed: bool,
    default_value: Option<String>,
    collation: Option<String>,
}

fn format_declared_type(data_type: &str, max_length: i64, precision: i64, scale: i64) -> String {
    let base = data_type.to_ascii_lowercase();
    match base.as_str() {
        "varchar" | "char" | "varbinary" | "binary" => {
            if max_length < 0 {
                format!("{base}(max)")
            } else {
                format!("{base}({})", max_length)
            }
        }
        "nvarchar" | "nchar" => {
            if max_length < 0 {
                format!("{base}(max)")
            } else {
                format!("{base}({})", max_length / 2)
            }
        }
        "decimal" | "numeric" => format!("{base}({}, {})", precision, scale),
        "datetime2" | "datetimeoffset" | "time" => format!("{base}({})", scale),
        _ => base,
    }
}

fn column_exprs(col: &RawColumn) -> (CellKind, String, String, Option<String>) {
    let ident = Dialect::Mssql.quote_ident(&col.name);
    let cast = format!("CAST({ident} AS NVARCHAR(MAX))");
    // 用底层系统类型判断转换规则，确保用户自定义别名类型（UDT）同样正确编解码
    let ty = col.system_type.to_ascii_lowercase();
    match ty.as_str() {
        "image" => {
            // SQL Server 禁止直接 CONVERT(VARCHAR, image, 2)（Error 529），必须先转 VARBINARY(MAX)
            let hex = format!("LOWER(CONVERT(VARCHAR(MAX), CONVERT(VARBINARY(MAX), {ident}), 2))");
            (CellKind::Bytes, hex.clone(), hex.clone(), Some(hex))
        }
        "binary" | "varbinary" | "timestamp" | "rowversion" => {
            let hex = format!("LOWER(CONVERT(VARCHAR(MAX), {ident}, 2))");
            (CellKind::Bytes, hex.clone(), ident.clone(), Some(hex))
        }
        "bit" => {
            let expr =
                format!("CASE WHEN {ident} = 1 THEN N'true' WHEN {ident} = 0 THEN N'false' END");
            (CellKind::Bool, expr.clone(), ident.clone(), Some(expr))
        }
        "tinyint" | "smallint" | "int" | "bigint" => {
            (CellKind::Int, cast.clone(), ident.clone(), Some(cast))
        }
        "money" | "smallmoney" => {
            // 样式 2 保留完整 4 位小数且不加千分位逗号（CAST 会静默四舍五入为 2 位破坏撤销）
            let expr = format!("CONVERT(NVARCHAR(MAX), {ident}, 2)");
            (CellKind::Numeric, expr.clone(), ident.clone(), Some(expr))
        }
        "decimal" | "numeric" => (CellKind::Numeric, cast.clone(), ident.clone(), Some(cast)),
        "float" | "real" => {
            let flt = format!("CONVERT(NVARCHAR(MAX), {ident}, 3)");
            (CellKind::Float, flt.clone(), ident.clone(), Some(flt))
        }
        "date" => {
            let d = format!("CONVERT(NVARCHAR(30), {ident}, 23)");
            (CellKind::Date, d.clone(), ident.clone(), Some(d))
        }
        "time" => (CellKind::Time, cast.clone(), ident.clone(), Some(cast)),
        "datetime" | "smalldatetime" | "datetime2" => {
            // 样式 126 为 ISO-8601（带 T 分隔符），不受登录账户 LANGUAGE/DATEFORMAT 影响
            let dt = format!("CONVERT(NVARCHAR(64), {ident}, 126)");
            (CellKind::DateTime, dt.clone(), ident.clone(), Some(dt))
        }
        "datetimeoffset" => {
            let dto = format!("CONVERT(NVARCHAR(64), {ident}, 127)");
            (CellKind::DateTime, dto.clone(), ident.clone(), Some(dto))
        }
        "uniqueidentifier" => (CellKind::Uuid, cast.clone(), ident.clone(), Some(cast)),
        "xml" | "text" | "ntext" | "geography" | "geometry" | "hierarchyid" | "sql_variant" => {
            (CellKind::Text, cast.clone(), cast.clone(), None)
        }
        _ => (CellKind::Text, cast, ident, None),
    }
}

pub(crate) async fn default_schema(client: &mut MssqlClient) -> Result<Option<String>, OpError> {
    let rows = query_rows(client, "SELECT SCHEMA_NAME()", &[]).await?;
    Ok(rows
        .first()
        .and_then(|r| row_text(r, 0).ok().flatten())
        .filter(|s| !s.is_empty()))
}

pub(crate) async fn diagram_tables(
    client: &mut MssqlClient,
    names: &[String],
) -> Result<DiagramTables, OpError> {
    let mut tables = DiagramTables::new();
    let Some(first) = names.first() else {
        return Ok(tables);
    };
    let (schema, _) = split_name(first)?;
    let mut params = vec![DbValue::Text(schema.to_string())];
    for name in names {
        params.push(DbValue::Text(split_name(name)?.1.to_string()));
    }
    let slots = (2..=params.len())
        .map(|i| format!("@P{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let columns = format!(
        "SELECT t.name, c.name, ty.name, CAST(c.max_length AS BIGINT), CAST(c.precision AS BIGINT),
                CAST(c.scale AS BIGINT), CAST(c.is_nullable AS INT),
                CASE WHEN EXISTS (SELECT 1 FROM sys.indexes i
                    JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                    WHERE i.object_id = t.object_id AND i.is_primary_key = 1 AND ic.key_ordinal > 0
                    AND ic.column_id = c.column_id) THEN 1 ELSE 0 END
         FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id
         JOIN sys.columns c ON c.object_id = t.object_id
         JOIN sys.types ty ON ty.user_type_id = c.user_type_id
         WHERE s.name = @P1 AND t.name IN ({slots}) AND t.is_ms_shipped = 0
         ORDER BY t.name, c.column_id"
    );
    for row in query_rows(client, &columns, &params).await? {
        let name = row_text(&row, 0)?.unwrap_or_default();
        let number = |index| -> Result<i64, OpError> {
            Ok(row_text(&row, index)?
                .and_then(|s| s.parse().ok())
                .unwrap_or(0))
        };
        let declared_type = format_declared_type(
            &row_text(&row, 2)?.unwrap_or_default(),
            number(3)?,
            number(4)?,
            number(5)?,
        );
        tables
            .entry(format!("{schema}.{name}"))
            .or_default()
            .columns
            .push(DiagramColumn {
                name: row_text(&row, 1)?.unwrap_or_default(),
                declared_type,
                nullable: number(6)? != 0,
                primary_key: number(7)? != 0,
            });
    }
    let keys = format!(
        "SELECT t.name, c.name, rs.name, rt.name, rc.name
         FROM sys.foreign_key_columns fkc
         JOIN sys.foreign_keys fk ON fk.object_id = fkc.constraint_object_id
         JOIN sys.tables t ON t.object_id = fkc.parent_object_id
         JOIN sys.schemas s ON s.schema_id = t.schema_id
         JOIN sys.columns c ON c.object_id = t.object_id AND c.column_id = fkc.parent_column_id
         JOIN sys.tables rt ON rt.object_id = fkc.referenced_object_id
         JOIN sys.schemas rs ON rs.schema_id = rt.schema_id
         JOIN sys.columns rc ON rc.object_id = rt.object_id AND rc.column_id = fkc.referenced_column_id
         WHERE s.name = @P1 AND t.name IN ({slots}) AND t.is_ms_shipped = 0
         ORDER BY t.name, fk.name, fkc.constraint_column_id"
    );
    for row in query_rows(client, &keys, &params).await? {
        let name = row_text(&row, 0)?.unwrap_or_default();
        if let Some(table) = tables.get_mut(&format!("{schema}.{name}")) {
            table.foreign_keys.push(ForeignKey {
                column: row_text(&row, 1)?.unwrap_or_default(),
                references_table: format!(
                    "{}.{}",
                    row_text(&row, 2)?.unwrap_or_default(),
                    row_text(&row, 3)?.unwrap_or_default()
                ),
                references_column: row_text(&row, 4)?,
            });
        }
    }
    Ok(tables)
}

pub(crate) async fn list_objects(client: &mut MssqlClient) -> Result<Vec<DbObject>, OpError> {
    let mut objects = Vec::new();

    // 1. 表与视图
    let tables_sql = format!(
        "SELECT s.name, o.name, o.type \
         FROM sys.objects o \
         INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 AND s.name NOT IN {SYSTEM_SCHEMAS} \
         ORDER BY s.name, o.name"
    );
    for row in query_rows(client, &tables_sql, &[]).await? {
        let schema = row_text(&row, 0)?.unwrap_or_default();
        let name = row_text(&row, 1)?.unwrap_or_default();
        let kind_code = row_text(&row, 2)?.unwrap_or_default();
        let kind = if kind_code.trim() == "V" {
            ObjectKind::View
        } else {
            ObjectKind::Table
        };
        objects.push(DbObject {
            kind,
            name: format!("{schema}.{name}"),
            table: None,
            signature: None,
        });
    }

    // 2. 非主键索引（对象树中显示为 `模式.表.索引`）
    let idx_sql = format!(
        "SELECT s.name, t.name, i.name \
         FROM sys.indexes i \
         INNER JOIN sys.tables t ON t.object_id = i.object_id \
         INNER JOIN sys.schemas s ON s.schema_id = t.schema_id \
         WHERE i.type IN (1, 2) AND i.is_primary_key = 0 AND i.name IS NOT NULL \
           AND t.is_ms_shipped = 0 AND s.name NOT IN {SYSTEM_SCHEMAS} \
         ORDER BY s.name, t.name, i.name"
    );
    for row in query_rows(client, &idx_sql, &[]).await? {
        let schema = row_text(&row, 0)?.unwrap_or_default();
        let tbl = row_text(&row, 1)?.unwrap_or_default();
        let idx = row_text(&row, 2)?.unwrap_or_default();
        let full_table = format!("{schema}.{tbl}");
        objects.push(DbObject {
            kind: ObjectKind::Index,
            name: format!("{full_table}.{idx}"),
            table: Some(full_table),
            signature: None,
        });
    }

    // 3. 表触发器
    let trg_sql = format!(
        "SELECT s.name, o.name, tr.name \
         FROM sys.triggers tr \
         INNER JOIN sys.objects o ON o.object_id = tr.parent_id \
         INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE tr.parent_class = 1 AND tr.is_ms_shipped = 0 AND s.name NOT IN {SYSTEM_SCHEMAS} \
         ORDER BY s.name, tr.name"
    );
    for row in query_rows(client, &trg_sql, &[]).await? {
        let schema = row_text(&row, 0)?.unwrap_or_default();
        let tbl = row_text(&row, 1)?.unwrap_or_default();
        let trg = row_text(&row, 2)?.unwrap_or_default();
        objects.push(DbObject {
            kind: ObjectKind::Trigger,
            name: format!("{schema}.{trg}"),
            table: Some(format!("{schema}.{tbl}")),
            signature: None,
        });
    }

    // 4. 函数与存储过程
    let routine_sql = format!(
        "SELECT s.name, o.name, o.type \
         FROM sys.objects o \
         INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE o.type IN ('FN', 'IF', 'TF', 'P') AND o.is_ms_shipped = 0 \
           AND s.name NOT IN {SYSTEM_SCHEMAS} \
         ORDER BY s.name, o.name"
    );
    for row in query_rows(client, &routine_sql, &[]).await? {
        let schema = row_text(&row, 0)?.unwrap_or_default();
        let name = row_text(&row, 1)?.unwrap_or_default();
        let ty = row_text(&row, 2)?.unwrap_or_default();
        let kind = if ty.trim() == "P" {
            ObjectKind::Procedure
        } else {
            ObjectKind::Function
        };
        objects.push(DbObject {
            kind,
            name: format!("{schema}.{name}"),
            table: None,
            signature: None,
        });
    }

    Ok(objects)
}

pub(crate) async fn completion_schema(
    client: &mut MssqlClient,
) -> Result<Vec<SchemaEntry>, OpError> {
    let sql = format!(
        "SELECT s.name, o.name, o.type, c.name \
         FROM sys.objects o \
         INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         INNER JOIN sys.columns c ON c.object_id = o.object_id \
         WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 AND s.name NOT IN {SYSTEM_SCHEMAS} \
         ORDER BY s.name, o.name, c.column_id"
    );
    let mut entries: Vec<SchemaEntry> = Vec::new();
    for row in query_rows(client, &sql, &[]).await? {
        let schema = row_text(&row, 0)?.unwrap_or_default();
        let tbl = row_text(&row, 1)?.unwrap_or_default();
        let ty = row_text(&row, 2)?.unwrap_or_default();
        let col = row_text(&row, 3)?.unwrap_or_default();
        let full = format!("{schema}.{tbl}");
        let kind = if ty.trim() == "V" {
            ObjectKind::View
        } else {
            ObjectKind::Table
        };
        if let Some(last) = entries.last_mut().filter(|e| e.name == full) {
            last.columns.push(col);
        } else {
            entries.push(SchemaEntry {
                kind,
                name: full,
                columns: vec![col],
            });
        }
    }
    Ok(entries)
}

pub(crate) async fn table_structure(
    client: &mut MssqlClient,
    name: &str,
) -> Result<TableStructure, OpError> {
    let (info, _) = table_columns(client, name).await?;
    Ok(info)
}

pub(crate) async fn table_columns(
    client: &mut MssqlClient,
    name: &str,
) -> Result<(TableStructure, TableColumns), OpError> {
    let (schema_name, table_name) = resolve_name(client, name).await?;
    let obj_rows = query_rows(
        client,
        "SELECT s.name, o.name, o.type \
         FROM sys.objects o \
         INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE s.name = @P1 AND o.name = @P2 AND o.type IN ('U', 'V')",
        &[
            DbValue::Text(schema_name.clone()),
            DbValue::Text(table_name.clone()),
        ],
    )
    .await?;
    let Some(obj_row) = obj_rows.first() else {
        return Err(OpError::fatal(AppError::new(
            ErrorCode::NotFound,
            format!("数据库里没有叫「{name}」的表或视图"),
        )));
    };
    let actual_schema = row_text(obj_row, 0)?.unwrap_or(schema_name);
    let actual_table = row_text(obj_row, 1)?.unwrap_or(table_name);
    let is_view = row_text(obj_row, 2)?.unwrap_or_default().trim() == "V";

    // 列元数据（同时读取底层系统类型以支持 UDT 别名类型）
    let col_rows = query_rows(
        client,
        "SELECT c.name, ty.name, sty.name, CAST(c.max_length AS BIGINT), CAST(c.precision AS BIGINT), \
                CAST(c.scale AS BIGINT), CAST(c.is_nullable AS INT), CAST(c.is_identity AS INT), \
                CAST(c.is_computed AS INT), dc.definition, c.collation_name \
         FROM sys.columns c \
         INNER JOIN sys.objects o ON o.object_id = c.object_id \
         INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         INNER JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
         INNER JOIN sys.types sty ON sty.user_type_id = c.system_type_id \
         LEFT JOIN sys.default_constraints dc ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id \
         WHERE s.name = @P1 AND o.name = @P2 \
         ORDER BY c.column_id",
        &[
            DbValue::Text(actual_schema.clone()),
            DbValue::Text(actual_table.clone()),
        ],
    )
    .await?;

    let mut raw_cols = Vec::with_capacity(col_rows.len());
    for row in col_rows {
        raw_cols.push(RawColumn {
            name: row_text(&row, 0)?.unwrap_or_default(),
            data_type: row_text(&row, 1)?.unwrap_or_default(),
            system_type: row_text(&row, 2)?.unwrap_or_default(),
            max_length: row_text(&row, 3)?.and_then(|s| s.parse().ok()).unwrap_or(0),
            precision: row_text(&row, 4)?.and_then(|s| s.parse().ok()).unwrap_or(0),
            scale: row_text(&row, 5)?.and_then(|s| s.parse().ok()).unwrap_or(0),
            nullable: row_text(&row, 6)?.as_deref() == Some("1"),
            is_identity: row_text(&row, 7)?.as_deref() == Some("1"),
            is_computed: row_text(&row, 8)?.as_deref() == Some("1"),
            default_value: row_text(&row, 9)?,
            collation: row_text(&row, 10)?,
        });
    }

    // 索引与主键（只读 B-Tree 键列：i.type IN (1, 2) 且 ic.key_ordinal > 0，排除 INCLUDE 列与分区列）
    let idx_rows = query_rows(
        client,
        "SELECT i.name, CAST(i.is_unique AS INT), CAST(i.is_primary_key AS INT), \
                CAST(i.is_unique_constraint AS INT), c.name, CAST(ic.key_ordinal AS INT) \
         FROM sys.indexes i \
         INNER JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
         INNER JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         INNER JOIN sys.objects o ON o.object_id = i.object_id \
         INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE s.name = @P1 AND o.name = @P2 AND i.type IN (1, 2) \
           AND ic.is_included_column = 0 AND ic.key_ordinal > 0 AND i.name IS NOT NULL \
         ORDER BY i.is_primary_key DESC, i.name, ic.key_ordinal",
        &[
            DbValue::Text(actual_schema.clone()),
            DbValue::Text(actual_table.clone()),
        ],
    )
    .await?;

    let mut index_map: BTreeMap<String, (bool, &'static str, Vec<Option<String>>)> =
        BTreeMap::new();
    let mut pk_cols: Vec<String> = Vec::new();
    for row in idx_rows {
        let idx_name = row_text(&row, 0)?.unwrap_or_default();
        let unique = row_text(&row, 1)?.as_deref() == Some("1");
        let is_pk = row_text(&row, 2)?.as_deref() == Some("1");
        let is_uq_constraint = row_text(&row, 3)?.as_deref() == Some("1");
        let col_name = row_text(&row, 4)?.unwrap_or_default();
        if is_pk {
            pk_cols.push(col_name.clone());
        }
        let origin = if is_pk {
            "pk"
        } else if is_uq_constraint {
            "u"
        } else {
            "c"
        };
        let entry = index_map
            .entry(idx_name)
            .or_insert_with(|| (unique, origin, Vec::new()));
        entry.2.push(Some(col_name));
    }

    let indexes: Vec<TableIndex> = index_map
        .into_iter()
        .map(|(idx_name, (unique, origin, cols))| TableIndex {
            name: idx_name,
            unique,
            origin: origin.to_string(),
            columns: cols,
        })
        .collect();

    // 外键
    let fk_rows = query_rows(
        client,
        "SELECT c.name, rs.name, rt.name, rc.name \
         FROM sys.foreign_key_columns fkc \
         INNER JOIN sys.foreign_keys fk ON fk.object_id = fkc.constraint_object_id \
         INNER JOIN sys.objects o ON o.object_id = fkc.parent_object_id \
         INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
         INNER JOIN sys.columns c ON c.object_id = fkc.parent_object_id AND c.column_id = fkc.parent_column_id \
         INNER JOIN sys.objects rt ON rt.object_id = fkc.referenced_object_id \
         INNER JOIN sys.schemas rs ON rs.schema_id = rt.schema_id \
         INNER JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id \
         WHERE s.name = @P1 AND o.name = @P2 \
         ORDER BY fk.name, fkc.constraint_column_id",
        &[
            DbValue::Text(actual_schema.clone()),
            DbValue::Text(actual_table.clone()),
        ],
    )
    .await?;

    let mut foreign_keys = Vec::with_capacity(fk_rows.len());
    for row in fk_rows {
        let col = row_text(&row, 0)?.unwrap_or_default();
        let ref_schema = row_text(&row, 1)?.unwrap_or_default();
        let ref_table = row_text(&row, 2)?.unwrap_or_default();
        let ref_col = row_text(&row, 3)?.unwrap_or_default();
        foreign_keys.push(ForeignKey {
            column: col,
            references_table: format!("{ref_schema}.{ref_table}"),
            references_column: (!ref_col.is_empty()).then_some(ref_col),
        });
    }

    let mut columns = Vec::with_capacity(raw_cols.len());
    let mut sql_cols = Vec::with_capacity(raw_cols.len());
    let mut kinds = Vec::with_capacity(raw_cols.len());
    let mut has_identity = false;

    for raw in &raw_cols {
        let pk_pos = pk_cols
            .iter()
            .position(|k| k == &raw.name)
            .map_or(0i64, |pos| (pos + 1) as i64);
        let declared_type =
            format_declared_type(&raw.data_type, raw.max_length, raw.precision, raw.scale);
        let (kind, select, order, text) = column_exprs(raw);
        if raw.is_identity {
            has_identity = true;
        }
        columns.push(TableColumn {
            name: raw.name.clone(),
            declared_type,
            nullable: raw.nullable,
            default_value: raw.default_value.clone(),
            primary_key: pk_pos > 0,
            primary_key_position: pk_pos,
            generated: raw.is_computed,
            extras: Some(ColumnExtras {
                auto_increment: raw.is_identity,
                on_update: false,
                default_generated: false,
                comment: false,
                collation: raw.collation.clone(),
            }),
        });
        sql_cols.push(ColumnSql {
            select,
            order,
            text,
        });
        kinds.push(kind);
    }

    let locator = if is_view || pk_cols.is_empty() {
        RowLocator::None
    } else {
        let indices: Vec<usize> = pk_cols
            .iter()
            .filter_map(|k| columns.iter().position(|c| &c.name == k))
            .collect();
        if indices.len() == pk_cols.len() {
            RowLocator::Key { columns: indices }
        } else {
            RowLocator::None
        }
    };

    let editable = !is_view && !matches!(locator, RowLocator::None);
    let key_columns = if pk_cols.is_empty() {
        None
    } else {
        Some(pk_cols)
    };

    let structure = TableStructure {
        kind: if is_view {
            ObjectKind::View
        } else {
            ObjectKind::Table
        },
        columns,
        indexes,
        foreign_keys,
        key_columns,
        editable,
        autoincrement: has_identity,
    };

    let system_types: Vec<String> = raw_cols.iter().map(|r| r.system_type.clone()).collect();
    let canonical = format!("{actual_schema}.{actual_table}");
    let qualified = format!(
        "{}.{}",
        Dialect::Mssql.quote_ident(&actual_schema),
        Dialect::Mssql.quote_ident(&actual_table)
    );

    Ok((
        structure,
        TableColumns {
            canonical,
            qualified,
            sql: sql_cols,
            locator,
            kinds,
            system_types,
        },
    ))
}

pub(crate) async fn object_ddl(
    client: &mut MssqlClient,
    object: &DbObject,
) -> Result<String, OpError> {
    match object.kind {
        ObjectKind::Table => {
            let (structure, cols) = table_columns(client, &object.name).await?;
            let (actual_schema, actual_table) = split_name(&cols.canonical)?;
            // 查自增种子/步长与计算列定义以生成更保真的 DDL
            let extra_rows = query_rows(
                client,
                "SELECT c.name, CAST(idc.seed_value AS NVARCHAR(64)), \
                        CAST(idc.increment_value AS NVARCHAR(64)), cc.definition \
                 FROM sys.columns c \
                 INNER JOIN sys.objects o ON o.object_id = c.object_id \
                 INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 LEFT JOIN sys.identity_columns idc ON idc.object_id = c.object_id AND idc.column_id = c.column_id \
                 LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
                 WHERE s.name = @P1 AND o.name = @P2",
                &[
                    DbValue::Text(actual_schema.to_string()),
                    DbValue::Text(actual_table.to_string()),
                ],
            )
            .await?;
            let mut id_meta: BTreeMap<String, (String, String)> = BTreeMap::new();
            let mut comp_meta: BTreeMap<String, String> = BTreeMap::new();
            for row in extra_rows {
                let cname = row_text(&row, 0)?.unwrap_or_default();
                if let (Some(seed), Some(inc)) = (row_text(&row, 1)?, row_text(&row, 2)?) {
                    id_meta.insert(cname.clone(), (seed, inc));
                }
                if let Some(def) = row_text(&row, 3)? {
                    comp_meta.insert(cname, def);
                }
            }
            let qual = cols.qualified;
            let mut lines = Vec::new();
            for col in &structure.columns {
                if col.generated {
                    if let Some(expr) = comp_meta.get(&col.name) {
                        lines.push(format!(
                            "  {} AS {expr}",
                            Dialect::Mssql.quote_ident(&col.name)
                        ));
                        continue;
                    }
                }
                let mut parts = vec![format!(
                    "  {} {}",
                    Dialect::Mssql.quote_ident(&col.name),
                    col.declared_type
                )];
                if col.extras.as_ref().is_some_and(|e| e.auto_increment) {
                    let (seed, inc) = id_meta
                        .get(&col.name)
                        .map(|(s, i)| (s.as_str(), i.as_str()))
                        .unwrap_or(("1", "1"));
                    parts.push(format!("IDENTITY({seed},{inc})"));
                }
                parts.push(if col.nullable { "NULL" } else { "NOT NULL" }.to_string());
                if let Some(def) = &col.default_value {
                    parts.push(format!("DEFAULT {def}"));
                }
                lines.push(parts.join(" "));
            }
            if let Some(pk) = &structure.key_columns {
                if !pk.is_empty() {
                    let cols = pk
                        .iter()
                        .map(|c| Dialect::Mssql.quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ");
                    lines.push(format!("  PRIMARY KEY ({cols})"));
                }
            }
            for fk in &structure.foreign_keys {
                let ref_q =
                    quoted(&fk.references_table).unwrap_or_else(|_| fk.references_table.clone());
                let ref_col = fk
                    .references_column
                    .as_deref()
                    .map(|c| format!(" ({})", Dialect::Mssql.quote_ident(c)))
                    .unwrap_or_default();
                lines.push(format!(
                    "  FOREIGN KEY ({}) REFERENCES {ref_q}{ref_col}",
                    Dialect::Mssql.quote_ident(&fk.column),
                ));
            }
            let mut ddl = format!("CREATE TABLE {qual} (\n{}\n);", lines.join(",\n"));
            for idx in &structure.indexes {
                if idx.origin == "pk" {
                    continue;
                }
                let unique = if idx.unique { "UNIQUE " } else { "" };
                let cols = idx
                    .columns
                    .iter()
                    .filter_map(|c| c.as_deref().map(|n| Dialect::Mssql.quote_ident(n)))
                    .collect::<Vec<_>>()
                    .join(", ");
                ddl.push_str(&format!(
                    "\nCREATE {unique}INDEX {} ON {qual} ({cols});",
                    Dialect::Mssql.quote_ident(&idx.name)
                ));
            }
            Ok(ddl)
        }
        ObjectKind::Index => {
            let table_name = object.table.as_deref().ok_or_else(|| not_found(object))?;
            let idx_short = object
                .name
                .strip_prefix(&format!("{table_name}."))
                .unwrap_or(&object.name);
            let structure = table_structure(client, table_name).await?;
            let idx = structure
                .indexes
                .iter()
                .find(|i| i.name == idx_short)
                .ok_or_else(|| not_found(object))?;
            let unique = if idx.unique { "UNIQUE " } else { "" };
            let qual = quoted(table_name)?;
            let cols = idx
                .columns
                .iter()
                .filter_map(|c| c.as_deref().map(|n| Dialect::Mssql.quote_ident(n)))
                .collect::<Vec<_>>()
                .join(", ");
            Ok(format!(
                "CREATE {unique}INDEX {} ON {qual} ({cols});",
                Dialect::Mssql.quote_ident(&idx.name)
            ))
        }
        ObjectKind::View | ObjectKind::Trigger | ObjectKind::Function | ObjectKind::Procedure => {
            let (schema_name, obj_name) = resolve_name(client, &object.name).await?;
            let rows = query_rows(
                client,
                "SELECT m.definition \
                 FROM sys.sql_modules m \
                 INNER JOIN sys.objects o ON o.object_id = m.object_id \
                 INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE s.name = @P1 AND o.name = @P2",
                &[DbValue::Text(schema_name), DbValue::Text(obj_name)],
            )
            .await?;
            let def = rows
                .first()
                .and_then(|r| row_text(r, 0).ok().flatten())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| not_found(object))?;
            Ok(def.trim().to_string())
        }
    }
}
