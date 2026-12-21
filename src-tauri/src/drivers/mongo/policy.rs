//! MongoDB 安全策略、Extended JSON 解析与聚合管道 fail-closed 分级。
//!
//! 核心安全防线：
//! - **严格禁止服务端任意 JS 执行**：任何筛选条件或聚合管道（含嵌套表达式与子管道）中出现
//!   `$where`、`$function`、`$accumulator` 一律拒绝（防 NoSQL JS 注入）。
//! - **系统库与内部集合写保护**：禁止向 `admin` / `local` / `config` 或 `system.*` 集合执行任何写、删、
//!   `$out` / `$merge` 输出。
//! - **聚合管道 fail-closed 分级**：
//!   - 仅白名单内的只读阶段可归为 L0（含 `$lookup` / `$graphLookup` / `$unionWith` / `$facet` 的递归子管道校验）；
//!   - `$out` 与 `$merge` 仅允许位于最末阶段，一律归为 L2 写操作（只读连接硬拒绝，可写连接走确认卡片与审计）；
//!   - 未知阶段、运维敏感阶段（`$currentOp` / `$listSessions` / `$listLocalSessions`）或结构非法的阶段一律拒绝。

use bson::{Bson, Document};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::{
    drivers::endpoint::check_mongo_db_name,
    error::{AppError, ErrorCode},
    sql::Level,
};

/// 单文档 / 写载荷 JSON 上限（4 MiB，远低于 BSON 16 MiB 上限，防卡死界面与内存峰值）。
pub const MAX_DOC_JSON_BYTES: usize = 4 * 1024 * 1024;
/// 筛选条件 / 排序 JSON 上限（64 KiB）。
pub const MAX_FILTER_JSON_BYTES: usize = 64 * 1024;
/// 聚合管道 JSON 上限（512 KiB）。
pub const MAX_PIPELINE_JSON_BYTES: usize = 512 * 1024;
/// 聚合管道最多阶段数（含递归子管道总计）。
pub const MAX_PIPELINE_STAGES: usize = 64;
/// 递归检查嵌套表达式最大深度（防栈溢出）。
const MAX_JSON_DEPTH: usize = 64;
/// 集合名最大字节数。
const MAX_COLLECTION_BYTES: usize = 120;

const SYSTEM_DATABASES: [&str; 3] = ["admin", "local", "config"];

/// 安全只读聚合阶段白名单（L0）。
const READONLY_STAGES: [&str; 29] = [
    "$match",
    "$project",
    "$addFields",
    "$set",
    "$unset",
    "$group",
    "$sort",
    "$limit",
    "$skip",
    "$count",
    "$unwind",
    "$lookup",
    "$graphLookup",
    "$facet",
    "$bucket",
    "$bucketAuto",
    "$sortByCount",
    "$sample",
    "$replaceRoot",
    "$replaceWith",
    "$redact",
    "$unionWith",
    "$densify",
    "$fill",
    "$setWindowFields",
    "$geoNear",
    "$documents",
    "$collStats",
    "$indexStats",
];

/// 明确拦截的服务端诊断 / 会话敏感阶段（即使不写库也可能暴露其他用户的查询或凭据上下文）。
const BLOCKED_ADMIN_STAGES: [&str; 4] = [
    "$currentOp",
    "$listSessions",
    "$listLocalSessions",
    "$planCacheStats",
];

/// 结构化 MongoDB 写操作（全部经 `SafetyService::propose_mongo_mutation` 出确认卡片，绝不直写）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MongoMutation {
    /// 插入单条文档（L1）。
    InsertDocument {
        database: String,
        collection: String,
        document: String,
    },
    /// 按精确 `_id`（Canonical Extended JSON）整文档替换（L1，禁止改动 `_id`）。
    ReplaceDocument {
        database: String,
        collection: String,
        #[serde(rename = "idJson")]
        id_json: String,
        document: String,
    },
    /// 按精确 `_id` 删除单条文档（L2，输入集合名确认）。
    DeleteDocument {
        database: String,
        collection: String,
        #[serde(rename = "idJson")]
        id_json: String,
    },
    /// 按筛选条件批量删除文档（非空筛选 L2；空筛选 `{}` 清空全集合升 L3）。
    DeleteMany {
        database: String,
        collection: String,
        #[serde(rename = "filterJson")]
        filter_json: String,
    },
    /// 新建集合（L1）。
    CreateCollection {
        database: String,
        collection: String,
    },
    /// 删除整个集合及其中全部文档（L2，输入集合名确认）。
    DropCollection {
        database: String,
        collection: String,
    },
}

/// 已编译、校验通过并可直接由 `MongoDriver::exec_guarded_write` 执行的原子写原语。
#[derive(Debug, Clone)]
pub enum CompiledMongoOp {
    InsertOne {
        database: String,
        collection: String,
        document: Document,
    },
    ReplaceOne {
        database: String,
        collection: String,
        id: Bson,
        replacement: Document,
    },
    DeleteOne {
        database: String,
        collection: String,
        id: Bson,
    },
    DeleteMany {
        database: String,
        collection: String,
        filter: Document,
    },
    CreateCollection {
        database: String,
        collection: String,
    },
    DropCollection {
        database: String,
        collection: String,
    },
    AggregateWrite {
        database: String,
        collection: String,
        pipeline: Vec<Document>,
        output_target: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MongoWriteSpec {
    pub level: Level,
    /// `insert` / `update` / `delete` / `ddl` / `admin`。
    pub kind: &'static str,
    pub database: String,
    pub collection: String,
    /// 目标标识（`database.collection` 或输出目标）。
    pub target: String,
    pub tables: Vec<String>,
    /// 若设置，确认短语强制采用它（如跨库 `$out`/`$merge` 要求输入目标库名，或空条件清空要求输入库名）。
    pub explicit_phrase: Option<String>,
    /// 展示在确认卡片与审计里的可读操作摘要。
    pub statements: Vec<String>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CompiledMongoWrite {
    pub op: CompiledMongoOp,
    pub spec: MongoWriteSpec,
}

#[derive(Debug, Clone)]
pub enum PipelineClass {
    ReadOnly(Vec<Document>),
    Write(Box<CompiledMongoWrite>),
    Blocked(String),
}

fn validation(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn blocked(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Blocked, message)
}

pub fn is_system_database(name: &str) -> bool {
    SYSTEM_DATABASES
        .iter()
        .any(|sys| sys.eq_ignore_ascii_case(name))
}

pub fn validate_read_target(database: &str, collection: &str) -> Result<(), AppError> {
    check_mongo_db_name("数据库名", database)?;
    validate_collection_name(collection)?;
    Ok(())
}

pub fn validate_write_target(database: &str, collection: &str) -> Result<(), AppError> {
    check_mongo_db_name("数据库名", database)?;
    if is_system_database(database) {
        return Err(blocked(format!(
            "不能修改或删除 MongoDB 系统库「{database}」中的数据或集合"
        )));
    }
    validate_collection_name(collection)?;
    Ok(())
}

pub fn validate_collection_name(name: &str) -> Result<(), AppError> {
    if name.trim().is_empty() {
        return Err(validation("集合名不能为空或仅包含空白字符"));
    }
    if name.len() > MAX_COLLECTION_BYTES {
        return Err(validation(format!(
            "集合名过长（最多 {MAX_COLLECTION_BYTES} 字节）"
        )));
    }
    if name.contains('\0') || name.contains('$') || name.chars().any(char::is_control) {
        return Err(validation("集合名不能包含 `$`、空字符或控制字符"));
    }
    if name.starts_with("system.") {
        return Err(blocked("不允许操作 MongoDB 内部系统集合（system.*）"));
    }
    Ok(())
}

/// 递归扫描 JSON 值中是否包含服务端 JS 执行操作符（`$where` / `$function` / `$accumulator`）。
pub fn forbid_js_operators(value: &JsonValue) -> Result<(), AppError> {
    forbid_js_depth(value, 0)
}

fn forbid_js_depth(value: &JsonValue, depth: usize) -> Result<(), AppError> {
    if depth > MAX_JSON_DEPTH {
        return Err(validation("JSON 嵌套层数过深（最多 64 层）"));
    }
    match value {
        JsonValue::Object(map) => {
            for (k, v) in map {
                if matches!(k.as_str(), "$where" | "$function" | "$accumulator") {
                    return Err(blocked(format!(
                        "禁止使用 `{k}`：该操作符会在 MongoDB 服务端执行任意 JavaScript，已按安全策略拦截"
                    )));
                }
                forbid_js_depth(v, depth + 1)?;
            }
            Ok(())
        }
        JsonValue::Array(items) => {
            for item in items {
                forbid_js_depth(item, depth + 1)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// 解析单个 JSON 对象字符串为 BSON `Document`（支持 Canonical / Relaxed Extended JSON）。
pub fn parse_json_document(
    raw: &str,
    label: &str,
    max_bytes: usize,
    reject_js: bool,
) -> Result<Document, AppError> {
    if raw.len() > max_bytes {
        return Err(validation(format!(
            "{label}过大（最多 {} KiB）",
            max_bytes / 1024
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Document::new());
    }
    let val: JsonValue = serde_json::from_str(trimmed)
        .map_err(|err| validation(format!("{label}不是合法 JSON：{err}")))?;
    if !val.is_object() {
        return Err(validation(format!(
            "{label}必须是 JSON 对象（例如 {{ ... }}）"
        )));
    }
    if reject_js {
        forbid_js_operators(&val)?;
    }
    json_object_to_document(val, label)
}

/// 解析非空文档 JSON（插入 / 替换时不允许空字符串）。
pub fn parse_non_empty_document(raw: &str, label: &str) -> Result<Document, AppError> {
    if raw.trim().is_empty() {
        return Err(validation(format!("{label}不能为空")));
    }
    parse_json_document(raw, label, MAX_DOC_JSON_BYTES, false)
}

/// 解析 Extended JSON 形式的单个 `_id` 值（拦截嵌套深度与剩余 `$` 查询操作符键）。
pub fn parse_id_bson(raw: &str) -> Result<Bson, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return Err(validation("文档 _id 不能为空或过长"));
    }
    let val: JsonValue = serde_json::from_str(trimmed)
        .map_err(|err| validation(format!("文档 _id 不是合法 Extended JSON：{err}")))?;
    forbid_js_operators(&val)?;
    let parsed = Bson::try_from(val)
        .map_err(|err| validation(format!("文档 _id 无法解析为 BSON：{err}")))?;
    forbid_dollar_keys_in_bson(&parsed)?;
    Ok(parsed)
}

/// 合法 Extended JSON 标签（`$oid`/`$numberLong`/`$date` 等）已被 `Bson::try_from` 转为对应标量；
/// 若结果中仍残留 `$` 开头的文档键，说明是类似 `{"$ne": null}` 的查询操作符，拒绝作为 `_id`。
fn forbid_dollar_keys_in_bson(value: &Bson) -> Result<(), AppError> {
    match value {
        Bson::Document(doc) => {
            for (k, v) in doc {
                if k.starts_with('$') {
                    return Err(validation(format!(
                        "文档 _id 不能包含未解析的 `$` 操作符字段「{k}」"
                    )));
                }
                forbid_dollar_keys_in_bson(v)?;
            }
            Ok(())
        }
        Bson::Array(items) => {
            for item in items {
                forbid_dollar_keys_in_bson(item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// 精确比较两个 BSON 值是否相等（正确处理 `Double(NaN)` 与 `serde_json` 键顺序差异）。
pub fn bson_exact_eq(a: &Bson, b: &Bson) -> bool {
    match (a, b) {
        (Bson::Double(x), Bson::Double(y)) => {
            (x.is_nan() && y.is_nan()) || x.to_bits() == y.to_bits()
        }
        (Bson::Array(xs), Bson::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys.iter()).all(|(x, y)| bson_exact_eq(x, y))
        }
        (Bson::Document(xd), Bson::Document(yd)) => {
            xd.len() == yd.len()
                && xd
                    .iter()
                    .all(|(k, xv)| yd.get(k).is_some_and(|yv| bson_exact_eq(xv, yv)))
        }
        _ => a == b,
    }
}

/// 将 BSON 转为"可读且无损可编辑"的 Extended JSON：
/// - `Int64` 显式保留为 `{"$numberLong": "..."}`（防止 `i32` 范围内的 64 位整数回写时降级为 `Int32`）；
/// - 非有限浮点数（`NaN`/`Infinity`）与整数值 `Double`（如 `1.0`）保留 `{"$numberDouble": "..."}`；
/// - 其余类型按 Relaxed Extended JSON 展示，保持日常可读性。
pub fn bson_to_lossless_edit_json(value: &Bson) -> JsonValue {
    match value {
        Bson::Int64(n) => serde_json::json!({ "$numberLong": n.to_string() }),
        Bson::Double(f) if !f.is_finite() || f.fract() == 0.0 => {
            Bson::Double(*f).into_canonical_extjson()
        }
        Bson::Document(doc) => {
            let mut map = serde_json::Map::with_capacity(doc.len());
            for (k, v) in doc {
                map.insert(k.clone(), bson_to_lossless_edit_json(v));
            }
            JsonValue::Object(map)
        }
        Bson::Array(items) => {
            JsonValue::Array(items.iter().map(bson_to_lossless_edit_json).collect())
        }
        other => other.clone().into_relaxed_extjson(),
    }
}

/// 判断筛选条件是否恒为真（匹配全集合，如 `{}`、`{"$comment":"x"}`、`{"$and":[{}]}`、
/// `{"$or":[{}]}`、`{"$expr":true}`、`{"_id":{"$exists":true}}` 等），用于升级 L3 灾难级清空确认。
pub fn is_match_all_filter(filter: &Document) -> bool {
    is_match_all_depth(filter, 0)
}

fn is_match_all_depth(filter: &Document, depth: usize) -> bool {
    if depth > MAX_JSON_DEPTH {
        return false;
    }
    let meaningful: Vec<(&String, &Bson)> = filter
        .iter()
        .filter(|(k, _)| k.as_str() != "$comment")
        .collect();
    if meaningful.is_empty() {
        return true;
    }
    meaningful.iter().all(|(k, v)| match k.as_str() {
        "$and" => match v {
            Bson::Array(arr) => {
                arr.is_empty()
                    || arr.iter().all(|item| match item {
                        Bson::Document(sub) => is_match_all_depth(sub, depth + 1),
                        _ => false,
                    })
            }
            _ => false,
        },
        "$or" => match v {
            Bson::Array(arr) => arr.iter().any(|item| match item {
                Bson::Document(sub) => is_match_all_depth(sub, depth + 1),
                _ => false,
            }),
            _ => false,
        },
        "$expr" => match v {
            Bson::Boolean(true) => true,
            Bson::Int32(n) => *n != 0,
            Bson::Int64(n) => *n != 0,
            Bson::Double(f) => *f != 0.0 && !f.is_nan(),
            Bson::String(s) => !s.is_empty() && !s.starts_with('$'),
            _ => false,
        },
        "_id" => match v {
            Bson::Document(sub) => {
                !sub.is_empty()
                    && sub.iter().all(|(op, rhs)| match op.as_str() {
                        "$exists" => {
                            matches!(rhs, Bson::Boolean(true) | Bson::Int32(1) | Bson::Int64(1))
                        }
                        "$ne" => matches!(rhs, Bson::Null),
                        _ => false,
                    })
            }
            _ => false,
        },
        _ => false,
    })
}

fn json_object_to_document(val: JsonValue, label: &str) -> Result<Document, AppError> {
    let bson_val = Bson::try_from(val)
        .map_err(|err| validation(format!("{label}包含无法转换的 Extended JSON：{err}")))?;
    match bson_val {
        Bson::Document(doc) => Ok(doc),
        _ => Err(validation(format!("{label}必须是 JSON 对象"))),
    }
}

/// 将一段筛选条件 JSON 规范化为截断安全的单行摘要，用于确认卡片与审计。
fn compact_preview(raw: &str, max_chars: usize) -> String {
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (count, ch) in compact.chars().enumerate() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// 校验并编译结构化 MongoDB 写操作（不含实时行数估算，行数估算由 `SafetyService` 在评估阶段补齐）。
pub fn compile_mutation(mutation: &MongoMutation) -> Result<CompiledMongoWrite, AppError> {
    match mutation {
        MongoMutation::InsertDocument {
            database,
            collection,
            document,
        } => {
            validate_write_target(database, collection)?;
            let doc = parse_non_empty_document(document, "新文档")?;
            let target = format!("{database}.{collection}");
            let preview = compact_preview(document, 240);
            Ok(CompiledMongoWrite {
                op: CompiledMongoOp::InsertOne {
                    database: database.clone(),
                    collection: collection.clone(),
                    document: doc,
                },
                spec: MongoWriteSpec {
                    level: Level::L1,
                    kind: "insert",
                    database: database.clone(),
                    collection: collection.clone(),
                    target: target.clone(),
                    tables: vec![target],
                    explicit_phrase: None,
                    statements: vec![format!("db.{collection}.insertOne({preview})")],
                    reasons: vec![format!("向集合「{database}.{collection}」插入 1 条新文档")],
                },
            })
        }
        MongoMutation::ReplaceDocument {
            database,
            collection,
            id_json,
            document,
        } => {
            validate_write_target(database, collection)?;
            let exact_id = parse_id_bson(id_json)?;
            let mut doc = parse_non_empty_document(document, "修改后的文档")?;
            // 防止用户无意或恶意修改不可变的 `_id`；若文档里带了不同的 `_id` 直接拒绝
            if let Some(provided) = doc.get("_id") {
                if !bson_exact_eq(provided, &exact_id) {
                    return Err(validation(
                        "MongoDB 文档的 `_id` 是不可变主键，不能在编辑文档时修改 `_id`",
                    ));
                }
            }
            doc.insert("_id", exact_id.clone());
            let target = format!("{database}.{collection}");
            let id_preview = compact_preview(id_json, 120);
            let doc_preview = compact_preview(document, 200);
            Ok(CompiledMongoWrite {
                op: CompiledMongoOp::ReplaceOne {
                    database: database.clone(),
                    collection: collection.clone(),
                    id: exact_id,
                    replacement: doc,
                },
                spec: MongoWriteSpec {
                    level: Level::L1,
                    kind: "update",
                    database: database.clone(),
                    collection: collection.clone(),
                    target: target.clone(),
                    tables: vec![target],
                    explicit_phrase: None,
                    statements: vec![format!(
                        "db.{collection}.replaceOne({{ _id: {id_preview} }}, {doc_preview})"
                    )],
                    reasons: vec![format!(
                        "按主键 _id 替换集合「{database}.{collection}」中的 1 条文档"
                    )],
                },
            })
        }
        MongoMutation::DeleteDocument {
            database,
            collection,
            id_json,
        } => {
            validate_write_target(database, collection)?;
            let exact_id = parse_id_bson(id_json)?;
            let target = format!("{database}.{collection}");
            let id_preview = compact_preview(id_json, 120);
            Ok(CompiledMongoWrite {
                op: CompiledMongoOp::DeleteOne {
                    database: database.clone(),
                    collection: collection.clone(),
                    id: exact_id,
                },
                spec: MongoWriteSpec {
                    level: Level::L2,
                    kind: "delete",
                    database: database.clone(),
                    collection: collection.clone(),
                    target: target.clone(),
                    tables: vec![target],
                    explicit_phrase: None,
                    statements: vec![format!(
                        "db.{collection}.deleteOne({{ _id: {id_preview} }})"
                    )],
                    reasons: vec![
                        format!(
                            "永久删除集合「{database}.{collection}」中 _id = {id_preview} 的文档"
                        ),
                        "MongoDB 删除操作无法自动撤销，请核对集合名后确认".to_string(),
                    ],
                },
            })
        }
        MongoMutation::DeleteMany {
            database,
            collection,
            filter_json,
        } => {
            validate_write_target(database, collection)?;
            let filter =
                parse_json_document(filter_json, "删除筛选条件", MAX_FILTER_JSON_BYTES, true)?;
            let is_match_all = is_match_all_filter(&filter);
            let target = format!("{database}.{collection}");
            let preview = if filter.is_empty() {
                "{}".to_string()
            } else {
                compact_preview(filter_json, 200)
            };
            let (level, explicit_phrase, reasons) = if is_match_all {
                (
                    Level::L3,
                    Some(database.clone()),
                    vec![
                        format!(
                            "筛选条件会匹配全集合（{preview}），将清空集合「{database}.{collection}」中的全部文档"
                        ),
                        "此操作为灾难级清空且无法自动撤销，请输入数据库名确认".to_string(),
                    ],
                )
            } else {
                (
                    Level::L2,
                    None,
                    vec![
                        format!("按筛选条件批量删除集合「{database}.{collection}」中匹配的文档"),
                        "MongoDB 批量删除无法自动撤销，请核对预计命中文档数与集合名".to_string(),
                    ],
                )
            };
            Ok(CompiledMongoWrite {
                op: CompiledMongoOp::DeleteMany {
                    database: database.clone(),
                    collection: collection.clone(),
                    filter,
                },
                spec: MongoWriteSpec {
                    level,
                    kind: "delete",
                    database: database.clone(),
                    collection: collection.clone(),
                    target: target.clone(),
                    tables: vec![target],
                    explicit_phrase,
                    statements: vec![format!("db.{collection}.deleteMany({preview})")],
                    reasons,
                },
            })
        }
        MongoMutation::CreateCollection {
            database,
            collection,
        } => {
            validate_write_target(database, collection)?;
            let target = format!("{database}.{collection}");
            Ok(CompiledMongoWrite {
                op: CompiledMongoOp::CreateCollection {
                    database: database.clone(),
                    collection: collection.clone(),
                },
                spec: MongoWriteSpec {
                    level: Level::L1,
                    kind: "ddl",
                    database: database.clone(),
                    collection: collection.clone(),
                    target: target.clone(),
                    tables: vec![target],
                    explicit_phrase: None,
                    statements: vec![format!("db.createCollection(\"{collection}\")")],
                    reasons: vec![format!("在数据库「{database}」下新建集合「{collection}」")],
                },
            })
        }
        MongoMutation::DropCollection {
            database,
            collection,
        } => {
            validate_write_target(database, collection)?;
            let target = format!("{database}.{collection}");
            Ok(CompiledMongoWrite {
                op: CompiledMongoOp::DropCollection {
                    database: database.clone(),
                    collection: collection.clone(),
                },
                spec: MongoWriteSpec {
                    level: Level::L2,
                    kind: "ddl",
                    database: database.clone(),
                    collection: collection.clone(),
                    target: target.clone(),
                    tables: vec![target],
                    explicit_phrase: None,
                    statements: vec![format!("db.{collection}.drop()")],
                    reasons: vec![
                        format!("永久删除整个集合「{database}.{collection}」及其全部文档和索引"),
                        "此操作无法自动撤销，请输入集合名确认".to_string(),
                    ],
                },
            })
        }
    }
}

/// 对聚合管道 JSON 数组执行严格 fail-closed 分类：
/// - 任何含 `$where`/`$function`/`$accumulator`、运维敏感阶段、未知阶段或语法错误的管道 -> `Blocked`；
/// - 末阶段含 `$out` 或 `$merge` -> `Write`（L2，校验目标库与集合不得为系统库/集合，跨库输出要求确认目标库名）；
/// - 其余全部落入只读白名单（含子管道递归校验）-> `ReadOnly`。
pub fn classify_pipeline(database: &str, collection: &str, pipeline_json: &str) -> PipelineClass {
    if let Err(err) = validate_read_target(database, collection) {
        return PipelineClass::Blocked(err.message);
    }
    if pipeline_json.len() > MAX_PIPELINE_JSON_BYTES {
        return PipelineClass::Blocked(format!(
            "聚合管道 JSON 过长（最多 {} KiB）",
            MAX_PIPELINE_JSON_BYTES / 1024
        ));
    }
    let trimmed = pipeline_json.trim();
    if trimmed.is_empty() {
        return PipelineClass::Blocked(
            "请输入聚合管道 JSON 数组（例如 [{\"$limit\": 20}]）".to_string(),
        );
    }
    let val: JsonValue = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(err) => {
            return PipelineClass::Blocked(format!("聚合管道不是合法 JSON：{err}"));
        }
    };
    let Some(stages) = val.as_array() else {
        return PipelineClass::Blocked(
            "聚合管道必须是 JSON 数组（例如 [{ \"$match\": {} }]）".to_string(),
        );
    };
    if stages.is_empty() {
        return PipelineClass::ReadOnly(Vec::new());
    }
    if let Err(err) = forbid_js_operators(&val) {
        return PipelineClass::Blocked(err.message);
    }

    let mut stage_counter = 0usize;
    let mut write_output: Option<(String, String, &'static str)> = None;
    let mut docs = Vec::with_capacity(stages.len());

    for (idx, stage) in stages.iter().enumerate() {
        let is_last = idx + 1 == stages.len();
        match validate_stage(
            database,
            stage,
            is_last,
            false,
            &mut stage_counter,
            &mut write_output,
        ) {
            Ok(()) => {}
            Err(reason) => return PipelineClass::Blocked(reason),
        }
        match json_object_to_document(stage.clone(), "聚合阶段") {
            Ok(doc) => docs.push(doc),
            Err(err) => return PipelineClass::Blocked(err.message),
        }
    }

    if let Some((out_db, out_coll, stage_name)) = write_output {
        if let Err(err) = validate_write_target(&out_db, &out_coll) {
            return PipelineClass::Blocked(err.message);
        }
        let cross_db = out_db != database;
        let output_target = format!("{out_db}.{out_coll}");
        let preview = compact_preview(trimmed, 280);
        let mut reasons = vec![format!(
            "聚合管道末尾包含写入阶段 `{stage_name}`，会将结果写入集合「{output_target}」"
        )];
        if stage_name == "$out" {
            reasons.push("`$out` 会直接替换目标集合的原有全部文档，无法自动撤销".to_string());
        } else {
            reasons.push("`$merge` 会向目标集合写入或覆盖匹配文档，无法自动撤销".to_string());
        }
        if cross_db {
            reasons.push(format!(
                "注意：本次输出跨越到另一个数据库「{out_db}」，需输入目标数据库名确认"
            ));
        }
        let mut tables = vec![format!("{database}.{collection}")];
        if !tables.contains(&output_target) {
            tables.push(output_target.clone());
        }
        return PipelineClass::Write(Box::new(CompiledMongoWrite {
            op: CompiledMongoOp::AggregateWrite {
                database: database.to_string(),
                collection: collection.to_string(),
                pipeline: docs,
                output_target: output_target.clone(),
            },
            spec: MongoWriteSpec {
                level: Level::L2,
                kind: "update",
                database: out_db.clone(),
                collection: out_coll,
                target: output_target,
                tables,
                explicit_phrase: cross_db.then_some(out_db),
                statements: vec![format!("db.{collection}.aggregate({preview})")],
                reasons,
            },
        }));
    }

    PipelineClass::ReadOnly(docs)
}

fn validate_stage(
    current_db: &str,
    stage: &JsonValue,
    is_last: bool,
    in_subpipeline: bool,
    counter: &mut usize,
    write_output: &mut Option<(String, String, &'static str)>,
) -> Result<(), String> {
    *counter += 1;
    if *counter > MAX_PIPELINE_STAGES {
        return Err(format!(
            "聚合管道阶段数过多（最多 {MAX_PIPELINE_STAGES} 个）"
        ));
    }
    let Some(obj) = stage.as_object() else {
        return Err("聚合管道的每个阶段都必须是 JSON 对象".to_string());
    };
    if obj.len() != 1 {
        return Err("聚合管道的每个阶段对象只能包含一个以 `$` 开头的阶段操作符".to_string());
    }
    let (op, body) = obj.iter().next().expect("已校验 len == 1");
    if !op.starts_with('$') {
        return Err(format!("聚合阶段名「{op}」必须以 `$` 开头"));
    }

    if BLOCKED_ADMIN_STAGES.contains(&op.as_str()) {
        return Err(format!(
            "`{op}` 属于服务端运维或会话诊断阶段，已按安全策略禁止执行"
        ));
    }

    if op == "$out" || op == "$merge" {
        if in_subpipeline {
            return Err(format!("子管道中禁止出现写入阶段 `{op}`"));
        }
        if !is_last {
            return Err(format!("写入阶段 `{op}` 只能出现在聚合管道的最后一个阶段"));
        }
        let (out_db, out_coll) = extract_write_stage_target(current_db, op, body)?;
        // `$merge.whenMatched` 允许传入子更新管道，必须同样经过白名单递归校验
        if op == "$merge" {
            if let Some(when_matched) = body.as_object().and_then(|m| m.get("whenMatched")) {
                if let Some(arr) = when_matched.as_array() {
                    for sub_stage in arr {
                        validate_stage(current_db, sub_stage, false, true, counter, write_output)?;
                    }
                } else if !when_matched.is_string() {
                    return Err("`$merge.whenMatched` 必须是策略字符串或阶段数组".to_string());
                }
            }
        }
        *write_output = Some((
            out_db,
            out_coll,
            if op == "$out" { "$out" } else { "$merge" },
        ));
        return Ok(());
    }

    if !READONLY_STAGES.contains(&op.as_str()) {
        return Err(format!(
            "聚合阶段 `{op}` 不在允许的安全白名单内，已按默认拒绝原则拦截"
        ));
    }

    // 校验跨集合读取的目标集合名（拦截通过 `$unionWith` / `$lookup` / `$graphLookup` 偷读 `system.*` 内部集合）
    // 以及递归校验嵌套子管道，防止夹带未知阶段或 `$out` / `$merge`
    match op.as_str() {
        "$unionWith" => {
            if let Some(coll) = body.as_str() {
                validate_collection_name(coll).map_err(|e| e.message)?;
            } else if let Some(m) = body.as_object() {
                let Some(coll) = m.get("coll").and_then(JsonValue::as_str) else {
                    return Err("`$unionWith` 对象写法必须指定字符串字段 `coll`".to_string());
                };
                validate_collection_name(coll).map_err(|e| e.message)?;
                if let Some(sub) = m.get("pipeline") {
                    let Some(arr) = sub.as_array() else {
                        return Err("`$unionWith.pipeline` 必须是数组".to_string());
                    };
                    for sub_stage in arr {
                        validate_stage(current_db, sub_stage, false, true, counter, write_output)?;
                    }
                }
            } else {
                return Err(
                    "`$unionWith` 必须是集合名字符串或 `{ coll, pipeline }` 对象".to_string(),
                );
            }
        }
        "$lookup" => {
            let Some(m) = body.as_object() else {
                return Err("`$lookup` 的值必须是对象".to_string());
            };
            if let Some(from_val) = m.get("from") {
                let Some(from) = from_val.as_str() else {
                    return Err("`$lookup.from` 必须是字符串集合名".to_string());
                };
                validate_collection_name(from).map_err(|e| e.message)?;
            }
            if let Some(sub) = m.get("pipeline") {
                let Some(arr) = sub.as_array() else {
                    return Err("`$lookup.pipeline` 必须是数组".to_string());
                };
                for sub_stage in arr {
                    validate_stage(current_db, sub_stage, false, true, counter, write_output)?;
                }
            }
        }
        "$graphLookup" => {
            let Some(m) = body.as_object() else {
                return Err("`$graphLookup` 的值必须是对象".to_string());
            };
            let Some(from) = m.get("from").and_then(JsonValue::as_str) else {
                return Err("`$graphLookup` 必须指定字符串字段 `from`".to_string());
            };
            validate_collection_name(from).map_err(|e| e.message)?;
        }
        "$facet" => {
            let Some(facets) = body.as_object() else {
                return Err("`$facet` 的值必须是对象".to_string());
            };
            for (branch_name, branch_val) in facets {
                let Some(arr) = branch_val.as_array() else {
                    return Err(format!("`$facet.{branch_name}` 必须是阶段数组"));
                };
                for sub_stage in arr {
                    validate_stage(current_db, sub_stage, false, true, counter, write_output)?;
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn extract_write_stage_target(
    current_db: &str,
    op: &str,
    body: &JsonValue,
) -> Result<(String, String), String> {
    if op == "$out" {
        if let Some(coll) = body.as_str() {
            return Ok((current_db.to_string(), coll.to_string()));
        }
        if let Some(obj) = body.as_object() {
            let db = match obj.get("db") {
                None => current_db,
                Some(JsonValue::String(s)) => s.as_str(),
                Some(_) => return Err("`$out.db` 字段必须是字符串".to_string()),
            };
            let Some(coll) = obj.get("coll").and_then(JsonValue::as_str) else {
                return Err("`$out` 对象写法必须指定字符串字段 `coll`".to_string());
            };
            return Ok((db.to_string(), coll.to_string()));
        }
        return Err("`$out` 必须是目标集合名字符串或 `{ db, coll }` 对象".to_string());
    }

    // `$merge`
    let Some(obj) = body.as_object() else {
        return Err("`$merge` 必须是包含 `into` 字段的对象".to_string());
    };
    let Some(into) = obj.get("into") else {
        return Err("`$merge` 必须指定 `into` 目标集合".to_string());
    };
    if let Some(coll) = into.as_str() {
        return Ok((current_db.to_string(), coll.to_string()));
    }
    if let Some(into_obj) = into.as_object() {
        let db = match into_obj.get("db") {
            None => current_db,
            Some(JsonValue::String(s)) => s.as_str(),
            Some(_) => return Err("`$merge.into.db` 字段必须是字符串".to_string()),
        };
        let Some(coll) = into_obj.get("coll").and_then(JsonValue::as_str) else {
            return Err("`$merge.into` 对象必须指定字符串字段 `coll`".to_string());
        };
        return Ok((db.to_string(), coll.to_string()));
    }
    Err("`$merge.into` 必须是集合名字符串或 `{ db, coll }` 对象".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_classifier_is_strictly_fail_closed() {
        // 合法只读管道
        assert!(matches!(
            classify_pipeline(
                "shop",
                "orders",
                r#"[{"$match":{"status":"paid"}},{"$group":{"_id":"$city","total":{"$sum":"$amount"}}},{"$sort":{"total":-1}},{"$limit":20}]"#
            ),
            PipelineClass::ReadOnly(stages) if stages.len() == 4
        ));

        // 含子管道的 $lookup / $facet 只读放行
        assert!(matches!(
            classify_pipeline(
                "shop",
                "orders",
                r#"[{"$lookup":{"from":"users","pipeline":[{"$match":{"active":true}}],"as":"u"}},{"$facet":{"top":[{"$limit":5}]}}]"#
            ),
            PipelineClass::ReadOnly(stages) if stages.len() == 2
        ));

        // $out / $merge 识别为 L2 写
        match classify_pipeline("shop", "orders", r#"[{"$match":{}},{"$out":"orders_bak"}]"#) {
            PipelineClass::Write(w) => {
                assert_eq!(w.spec.level, Level::L2);
                assert_eq!(w.spec.collection, "orders_bak");
                assert!(w.spec.explicit_phrase.is_none());
            }
            other => panic!("$out 必须判为 L2 写：{other:?}"),
        }
        match classify_pipeline(
            "shop",
            "orders",
            r#"[{"$merge":{"into":{"db":"archive","coll":"orders_2026"}}}]"#,
        ) {
            PipelineClass::Write(w) => {
                assert_eq!(w.spec.level, Level::L2);
                assert_eq!(w.spec.explicit_phrase.as_deref(), Some("archive"));
            }
            other => panic!("跨库 $merge 必须要求目标库名确认：{other:?}"),
        }

        // 服务端 JS / 运维阶段 / 未知阶段 / 非末尾 $out / 子管道 $out / 写入系统库全部拦截
        for bad in [
            r#"[{"$match":{"$where":"sleep(1000) || true"}}]"#,
            r#"[{"$addFields":{"x":{"$function":{"body":"function(){return 1;}","args":[],"lang":"js"}}}}]"#,
            r#"[{"$group":{"_id":null,"s":{"$accumulator":{"init":"function(){}","accumulate":"function(){}","accumulateArgs":[],"merge":"function(){}","lang":"js"}}}}]"#,
            r#"[{"$currentOp":{}}]"#,
            r#"[{"$evilUnknownStage":{}}]"#,
            r#"[{"$out":"a"},{"$limit":1}]"#,
            r#"[{"$facet":{"bad":[{"$out":"evil"}]}}]"#,
            r#"[{"$out":{"db":"admin","coll":"system.users"}}]"#,
            r#"[{"$merge":{"into":{"db":"local","coll":"oplog"}}}]"#,
        ] {
            assert!(
                matches!(
                    classify_pipeline("shop", "orders", bad),
                    PipelineClass::Blocked(_)
                ),
                "必须拦截：{bad}"
            );
        }
    }

    #[test]
    fn mutation_compiler_enforces_system_db_id_immutability_and_empty_delete_l3() {
        // 禁止写系统库和 system.* 集合
        assert!(compile_mutation(&MongoMutation::InsertDocument {
            database: "admin".into(),
            collection: "users".into(),
            document: r#"{"a":1}"#.into(),
        })
        .is_err());
        assert!(compile_mutation(&MongoMutation::CreateCollection {
            database: "shop".into(),
            collection: "system.profile".into(),
        })
        .is_err());

        // ReplaceDocument 禁止改 _id
        assert!(compile_mutation(&MongoMutation::ReplaceDocument {
            database: "shop".into(),
            collection: "orders".into(),
            id_json: r#"{"$numberInt":"1"}"#.into(),
            document: r#"{"_id":{"$numberInt":"2"},"name":"x"}"#.into(),
        })
        .is_err());

        // DeleteMany 空条件升 L3，非空条件为 L2
        let empty_del = compile_mutation(&MongoMutation::DeleteMany {
            database: "shop".into(),
            collection: "orders".into(),
            filter_json: "{}".into(),
        })
        .unwrap();
        assert_eq!(empty_del.spec.level, Level::L3);
        assert_eq!(empty_del.spec.explicit_phrase.as_deref(), Some("shop"));

        let filtered_del = compile_mutation(&MongoMutation::DeleteMany {
            database: "shop".into(),
            collection: "orders".into(),
            filter_json: r#"{"status":"draft"}"#.into(),
        })
        .unwrap();
        assert_eq!(filtered_del.spec.level, Level::L2);
        assert!(filtered_del.spec.explicit_phrase.is_none());

        // DeleteMany 含 $where 拦截
        assert!(compile_mutation(&MongoMutation::DeleteMany {
            database: "shop".into(),
            collection: "orders".into(),
            filter_json: r#"{"$where":"1==1"}"#.into(),
        })
        .is_err());
    }

    #[test]
    fn mutation_wire_format_matches_frontend_op_names() {
        let samples = [
            (
                r#"{"op":"insert_document","database":"shop","collection":"c","document":"{}"}"#,
                "insert_document",
            ),
            (
                r#"{"op":"replace_document","database":"shop","collection":"c","idJson":"1","document":"{}"}"#,
                "replace_document",
            ),
            (
                r#"{"op":"delete_document","database":"shop","collection":"c","idJson":"1"}"#,
                "delete_document",
            ),
            (
                r#"{"op":"delete_many","database":"shop","collection":"c","filterJson":"{}"}"#,
                "delete_many",
            ),
            (
                r#"{"op":"create_collection","database":"shop","collection":"c"}"#,
                "create_collection",
            ),
            (
                r#"{"op":"drop_collection","database":"shop","collection":"c"}"#,
                "drop_collection",
            ),
        ];
        for (raw, expected_op) in samples {
            let parsed: MongoMutation = serde_json::from_str(raw).unwrap();
            let encoded = serde_json::to_value(&parsed).unwrap();
            assert_eq!(encoded["op"], expected_op);
        }
    }

    /// 与浏览器预览 `src/lib/mockMongo.ts` 共享的对账样例（由 `scripts/check-mock-parity.mjs` 逐字核对）。
    #[test]
    fn parity_samples_are_shared_with_the_browser_preview() {
        assert!(matches!(
            classify_pipeline("shop", "orders", r#"[{"$match":{"$where":"1==1"}}]"#),
            PipelineClass::Blocked(ref msg)
                if msg == "禁止使用 `$where`：该操作符会在 MongoDB 服务端执行任意 JavaScript，已按安全策略拦截"
        ));
        assert!(matches!(
            classify_pipeline("shop", "orders", r#"[{"$currentOp":{}}]"#),
            PipelineClass::Blocked(ref msg)
                if msg == "`$currentOp` 属于服务端运维或会话诊断阶段，已按安全策略禁止执行"
        ));
        assert!(matches!(
            classify_pipeline("shop", "orders", r#"[{"$customBad":{}}]"#),
            PipelineClass::Blocked(ref msg)
                if msg == "聚合阶段 `$customBad` 不在允许的安全白名单内，已按默认拒绝原则拦截"
        ));
        assert!(matches!(
            classify_pipeline("shop", "orders", r#"[{"$out":"a"},{"$limit":1}]"#),
            PipelineClass::Blocked(ref msg)
                if msg == "写入阶段 `$out` 只能出现在聚合管道的最后一个阶段"
        ));
        assert!(matches!(
            classify_pipeline("shop", "orders", r#"[{"$out":{"db":"admin","coll":"x"}}]"#),
            PipelineClass::Blocked(ref msg)
                if msg == "不能修改或删除 MongoDB 系统库「admin」中的数据或集合"
        ));
        assert!(matches!(
            classify_pipeline("admin", "orders", r#"[{"$unionWith":"system.users"}]"#),
            PipelineClass::Blocked(ref msg)
                if msg == "不允许操作 MongoDB 内部系统集合（system.*）"
        ));
        assert!(matches!(
            classify_pipeline(
                "shop",
                "orders",
                r#"[{"$out":{"db":{"$symbol":"admin"},"coll":"x"}}]"#
            ),
            PipelineClass::Blocked(ref msg) if msg == "`$out.db` 字段必须是字符串"
        ));
        match classify_pipeline(
            "shop",
            "orders",
            r#"[{"$match":{}},{"$out":"orders_copy"}]"#,
        ) {
            PipelineClass::Write(w) => {
                assert_eq!(w.spec.level, Level::L2);
                assert_eq!(w.spec.target, "shop.orders_copy");
                assert_eq!(
                    w.spec.reasons[0],
                    "聚合管道末尾包含写入阶段 `$out`，会将结果写入集合「shop.orders_copy」"
                );
            }
            other => panic!("{other:?}"),
        }
        match classify_pipeline(
            "shop",
            "orders",
            r#"[{"$merge":{"into":{"db":"report","coll":"summary"}}}]"#,
        ) {
            PipelineClass::Write(w) => {
                assert_eq!(w.spec.level, Level::L2);
                assert_eq!(w.spec.explicit_phrase.as_deref(), Some("report"));
                assert_eq!(w.spec.target, "report.summary");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn audit_regression_tests_cover_system_read_bypass_id_injection_l3_and_lossless_edit() {
        // 1. 禁止通过 $unionWith / $lookup / $graphLookup 读取 system.* 内部集合
        for bad in [
            r#"[{"$unionWith":"system.users"}]"#,
            r#"[{"$unionWith":{"coll":"system.users","pipeline":[]}}]"#,
            r#"[{"$lookup":{"from":"system.users","localField":"a","foreignField":"b","as":"u"}}]"#,
            r#"[{"$graphLookup":{"from":"system.roles","startWith":"$r","connectFromField":"r","connectToField":"_id","as":"g"}}]"#,
            // 3. 禁止非字符串 db 绕过系统库与跨库确认（如 Extended JSON $symbol）
            r#"[{"$out":{"db":{"$symbol":"admin"},"coll":"x"}}]"#,
            r#"[{"$merge":{"into":{"db":{"$symbol":"admin"},"coll":"x"}}}]"#,
            r#"[{"$merge":{"into":"ok","whenMatched":[{"$currentOp":{}}]}}]"#,
        ] {
            assert!(
                matches!(
                    classify_pipeline("admin", "orders", bad),
                    PipelineClass::Blocked(_)
                ),
                "必须拦截：{bad}"
            );
        }

        // 2. 禁止在 DeleteDocument / ReplaceDocument 的 _id 中注入查询操作符
        for bad_id in [
            r#"{"$ne":null}"#,
            r#"{"$gte":{"$minKey":1}}"#,
            r#"{"a":{"$gt":0}}"#,
        ] {
            assert!(
                parse_id_bson(bad_id).is_err(),
                "必须拒绝含 $ 操作符的 _id：{bad_id}"
            );
        }
        // 合法 Extended JSON _id（ObjectId / Int64 / 复合对象）正常通过
        assert!(parse_id_bson(r#"{"$oid":"660100000000000000000101"}"#).is_ok());
        assert!(parse_id_bson(r#"{"$numberLong":"102"}"#).is_ok());
        assert!(parse_id_bson(r#"{"tenant":"t1","seq":{"$numberLong":"7"}}"#).is_ok());

        // 4. 无损编辑 JSON 精确往返保留 Int32 / Int64 / Double(1.0) / Double(NaN) / DateTime / 复合 _id
        let orig = bson::doc! {
            "_id": Bson::Int64(102),
            "i32": Bson::Int32(42),
            "i64": Bson::Int64(7),
            "d_int": Bson::Double(1.0),
            "d_frac": Bson::Double(3.25),
            "d_nan": Bson::Double(f64::NAN),
            "nested": { "big": Bson::Int64(9) },
        };
        let edit_text = serde_json::to_string_pretty(&bson_to_lossless_edit_json(&Bson::Document(
            orig.clone(),
        )))
        .unwrap();
        let reparsed = parse_non_empty_document(&edit_text, "doc").unwrap();
        assert!(bson_exact_eq(
            &Bson::Document(orig),
            &Bson::Document(reparsed)
        ));
        // 模拟 UI 用 edit_json 提交 ReplaceDocument（_id 为 Int64(102)）必须通过校验
        assert!(compile_mutation(&MongoMutation::ReplaceDocument {
            database: "shop".into(),
            collection: "orders".into(),
            id_json: r#"{"$numberLong":"102"}"#.into(),
            document: edit_text,
        })
        .is_ok());

        // 8. 恒真/空条件 DeleteMany 全部升 L3（输入数据库名确认）
        for tautology in [
            "{}",
            r#"{"$comment":"wipe"}"#,
            r#"{"$and":[{}]}"#,
            r#"{"$or":[{"status":"x"},{}]}"#,
            r#"{"$expr":true}"#,
            r#"{"_id":{"$exists":true}}"#,
            r#"{"_id":{"$ne":null}}"#,
        ] {
            let compiled = compile_mutation(&MongoMutation::DeleteMany {
                database: "shop".into(),
                collection: "orders".into(),
                filter_json: tautology.into(),
            })
            .unwrap();
            assert_eq!(compiled.spec.level, Level::L3, "必须升 L3：{tautology}");
            assert_eq!(compiled.spec.explicit_phrase.as_deref(), Some("shop"));
        }

        // 9. Unicode 空白数据库名与全空白集合名拒绝
        assert!(check_mongo_db_name("库名", "\u{3000}shop").is_err());
        assert!(check_mongo_db_name("库名", "admin\u{00A0}").is_err());
        assert!(validate_collection_name("   ").is_err());
    }
}
