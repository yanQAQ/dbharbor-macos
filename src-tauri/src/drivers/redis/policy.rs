//! Redis 安全策略与命令分级（严格 fail-closed）。
//!
//! - **只读白名单（L0）**：仅明确列入纯只读列表且无写副作用的命令才归为 `ReadOnly`
//!   （注意 `PFCOUNT` 在 Redis 内部标为 `write` 会改写 HLL 缓存，故不列入 L0）；
//!   可在只读连接和免确认控制台直接执行。
//! - **硬禁止（Blocked）**：会破坏连接状态（`SELECT`/`AUTH`/`MULTI`/`SUBSCRIBE`/`MONITOR`）、
//!   泄露或改动服务端配置与凭据（`CONFIG`/`ACL`/`CLIENT`/`SHUTDOWN`/`DEBUG`）、
//!   会阻塞主线程（`KEYS`）、跨库写（`COPY ... DB`）、服务端任意脚本（`EVAL`/`EVALSHA`/`FCALL`
//!   可在 Redis 7 内绕过分级调用 `FLUSHALL`/`KEYS`/`SELECT`），以及任何不在已知分类中的命令一律拒绝。
//! - **写操作（L1 / L2 / L3）**：全部必须经 `SafetyService` 出确认卡片，由用户确认后执行并记录审计；
//!   删键、立即过期、批量覆盖、截断范围均升为 L2；清库升为 L3；在只读连接上直接拒绝。

use serde::{Deserialize, Serialize};

use crate::{
    error::{AppError, ErrorCode},
    sql::Level,
};

use super::resp::format_arg_display;

/// 过期时间上限（10 年，防溢出和误输入极大数字）。
pub const MAX_TTL_SECS: i64 = 315_360_000;
/// 键名最大字节数（64 KiB）。
pub const MAX_KEY_BYTES: usize = 64 * 1024;
/// 单个值最大字节数（8 MiB）。
pub const MAX_VALUE_BYTES: usize = 8 * 1024 * 1024;
/// 审计和确认卡片展示时，单个参数最大展示字符数。
const DISPLAY_ARG_MAX_CHARS: usize = 160;

/// 命令分级结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandClass {
    /// L0 纯只读，无副作用。
    ReadOnly,
    /// 需要经安全闸门确认的写操作。
    Write(WriteSpec),
    /// 明确禁止执行（含未知命令 fail-closed）。
    Blocked(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteSpec {
    pub level: Level,
    /// `update` / `insert` / `delete` / `admin`。
    pub kind: &'static str,
    /// 单键目标（L2 单键删改且键名可无损输入时要求输入该键名；多键操作为 `None`，回退输入 `dbN`）。
    pub target_key: Option<String>,
    /// 本次写入涉及的全部键名（用于确认卡片完整展示，防多键命令漏报）。
    pub affected_keys: Vec<String>,
    /// 若设置，确认卡片要求输入的确认短语直接采用它（如 `FLUSHALL`）。
    pub explicit_phrase: Option<String>,
    pub reasons: Vec<String>,
}

/// 界面上结构化的 Redis 编辑操作。后端负责校验并编译为二进制安全参数数组，不拼接命令行。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RedisMutation {
    /// 新建或修改 String 键。`ttl_secs` 为 `Some(n)` 时同步设置 `EX n`；
    /// `keep_ttl` 为真且未指定新 TTL 时对已有键追加 `KEEPTTL`。
    SetString {
        key: String,
        value: String,
        #[serde(default, rename = "ttlSecs")]
        ttl_secs: Option<i64>,
        #[serde(default, rename = "keepTtl")]
        keep_ttl: bool,
    },
    /// 设置过期时间（`Some(secs)` → `EXPIRE`）或移除过期（`None` → `PERSIST`）。
    SetTtl {
        key: String,
        #[serde(default, rename = "ttlSecs")]
        ttl_secs: Option<i64>,
    },
    /// 重命名键：默认 `RENAMENX`（目标键已存在则拒绝）；`overwrite: true` 使用 `RENAME`（L2）。
    RenameKey {
        key: String,
        #[serde(rename = "newKey")]
        new_key: String,
        #[serde(default)]
        overwrite: bool,
    },
    /// 删除单个键（L2，需输入键名或逻辑库确认）。
    DeleteKey { key: String },
    /// Hash 设置字段。
    HashSet {
        key: String,
        field: String,
        value: String,
    },
    /// Hash 删除字段。
    HashDelete { key: String, field: String },
    /// List 头部或尾部追加元素。
    ListPush {
        key: String,
        value: String,
        #[serde(default)]
        head: bool,
    },
    /// List 按索引修改元素。
    ListSet {
        key: String,
        index: i64,
        value: String,
    },
    /// List 删除首个匹配元素（`LREM key 1 value`）。
    ListRemove { key: String, value: String },
    /// Set 新增成员。
    SetAdd { key: String, member: String },
    /// Set 移除成员。
    SetRemove { key: String, member: String },
    /// ZSet 新增或更新成员分值。
    #[serde(rename = "zset_add")]
    ZSetAdd {
        key: String,
        member: String,
        score: f64,
    },
    /// ZSet 移除成员。
    #[serde(rename = "zset_remove")]
    ZSetRemove { key: String, member: String },
}

/// 由 [`compile_mutation`] 编译出的可执行命令与安全元数据。
#[derive(Debug, Clone)]
pub struct CompiledMutation {
    pub args: Vec<Vec<u8>>,
    pub display: Vec<String>,
    pub spec: WriteSpec,
}

fn validation(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn check_key(key: &str) -> Result<(), AppError> {
    if key.is_empty() {
        return Err(validation("键名不能为空"));
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(validation("键名过长（最多 64 KiB）"));
    }
    if key.contains('\0') {
        return Err(validation("键名不能包含空字符"));
    }
    Ok(())
}

fn check_value_size(label: &str, value: &str) -> Result<(), AppError> {
    if value.len() > MAX_VALUE_BYTES {
        return Err(validation(format!("{label}过长（最多 8 MiB）")));
    }
    Ok(())
}

fn check_ttl(ttl: i64) -> Result<(), AppError> {
    if !(1..=MAX_TTL_SECS).contains(&ttl) {
        return Err(validation(format!(
            "TTL 必须是 1 到 {MAX_TTL_SECS} 之间的正整数（秒）"
        )));
    }
    Ok(())
}

fn single_key_spec(
    level: Level,
    kind: &'static str,
    key: String,
    reasons: Vec<String>,
) -> WriteSpec {
    WriteSpec {
        level,
        kind,
        affected_keys: vec![key.clone()],
        target_key: Some(key),
        explicit_phrase: None,
        reasons,
    }
}

/// 将结构化 Redis 编辑请求校验并编译成二进制安全命令参数与分级元数据。
pub fn compile_mutation(mutation: &RedisMutation) -> Result<CompiledMutation, AppError> {
    match mutation {
        RedisMutation::SetString {
            key,
            value,
            ttl_secs,
            keep_ttl,
        } => {
            check_key(key)?;
            check_value_size("字符串值", value)?;
            let mut args = vec![
                b"SET".to_vec(),
                key.as_bytes().to_vec(),
                value.as_bytes().to_vec(),
            ];
            let mut reasons = vec![format!("写入 String 键「{key}」")];
            if let Some(ttl) = ttl_secs {
                check_ttl(*ttl)?;
                args.push(b"EX".to_vec());
                args.push(ttl.to_string().into_bytes());
                reasons.push(format!("同时设置过期时间为 {ttl} 秒"));
            } else if *keep_ttl {
                args.push(b"KEEPTTL".to_vec());
            }
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(Level::L1, "update", key.clone(), reasons),
            })
        }
        RedisMutation::SetTtl { key, ttl_secs } => {
            check_key(key)?;
            let (args, reason) = match ttl_secs {
                Some(ttl) => {
                    check_ttl(*ttl)?;
                    (
                        vec![
                            b"EXPIRE".to_vec(),
                            key.as_bytes().to_vec(),
                            ttl.to_string().into_bytes(),
                        ],
                        format!("将键「{key}」的过期时间设为 {ttl} 秒"),
                    )
                }
                None => (
                    vec![b"PERSIST".to_vec(), key.as_bytes().to_vec()],
                    format!("移除键「{key}」的过期时间（改为永不过期）"),
                ),
            };
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(Level::L1, "update", key.clone(), vec![reason]),
            })
        }
        RedisMutation::RenameKey {
            key,
            new_key,
            overwrite,
        } => {
            check_key(key)?;
            check_key(new_key)?;
            if key == new_key {
                return Err(validation("新键名与原键名相同"));
            }
            let cmd = if *overwrite { "RENAME" } else { "RENAMENX" };
            let args = vec![
                cmd.as_bytes().to_vec(),
                key.as_bytes().to_vec(),
                new_key.as_bytes().to_vec(),
            ];
            let (level, reasons) = if *overwrite {
                (
                    Level::L2,
                    vec![
                        format!("将键「{key}」重命名为「{new_key}」"),
                        "允许覆盖目标键：若新键名已存在，原有数据会被直接覆盖".to_string(),
                    ],
                )
            } else {
                (
                    Level::L1,
                    vec![format!(
                        "安全重命名键「{key}」为「{new_key}」（若目标键已存在则不执行）"
                    )],
                )
            };
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: WriteSpec {
                    level,
                    kind: "update",
                    target_key: Some(key.clone()),
                    affected_keys: vec![key.clone(), new_key.clone()],
                    explicit_phrase: None,
                    reasons,
                },
            })
        }
        RedisMutation::DeleteKey { key } => {
            check_key(key)?;
            let args = vec![b"DEL".to_vec(), key.as_bytes().to_vec()];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L2,
                    "delete",
                    key.clone(),
                    vec![
                        format!("永久删除键「{key}」"),
                        "Redis 删除操作无法自动撤销，请核对键名后输入确认".to_string(),
                    ],
                ),
            })
        }
        RedisMutation::HashSet { key, field, value } => {
            check_key(key)?;
            if field.is_empty() {
                return Err(validation("Hash 字段名不能为空"));
            }
            check_value_size("字段名", field)?;
            check_value_size("字段值", value)?;
            let args = vec![
                b"HSET".to_vec(),
                key.as_bytes().to_vec(),
                field.as_bytes().to_vec(),
                value.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "update",
                    key.clone(),
                    vec![format!("写入 Hash 键「{key}」的字段「{field}」")],
                ),
            })
        }
        RedisMutation::HashDelete { key, field } => {
            check_key(key)?;
            if field.is_empty() {
                return Err(validation("Hash 字段名不能为空"));
            }
            check_value_size("字段名", field)?;
            let args = vec![
                b"HDEL".to_vec(),
                key.as_bytes().to_vec(),
                field.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "delete",
                    key.clone(),
                    vec![format!("删除 Hash 键「{key}」的字段「{field}」")],
                ),
            })
        }
        RedisMutation::ListPush { key, value, head } => {
            check_key(key)?;
            check_value_size("列表元素", value)?;
            let cmd = if *head { "LPUSH" } else { "RPUSH" };
            let args = vec![
                cmd.as_bytes().to_vec(),
                key.as_bytes().to_vec(),
                value.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "insert",
                    key.clone(),
                    vec![format!(
                        "向 List 键「{key}」{}插入元素",
                        if *head { "头部" } else { "尾部" }
                    )],
                ),
            })
        }
        RedisMutation::ListSet { key, index, value } => {
            check_key(key)?;
            if *index < 0 {
                return Err(validation("列表索引不能为负数"));
            }
            check_value_size("列表元素", value)?;
            let args = vec![
                b"LSET".to_vec(),
                key.as_bytes().to_vec(),
                index.to_string().into_bytes(),
                value.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "update",
                    key.clone(),
                    vec![format!("修改 List 键「{key}」第 {index} 项的值")],
                ),
            })
        }
        RedisMutation::ListRemove { key, value } => {
            check_key(key)?;
            check_value_size("列表元素", value)?;
            let args = vec![
                b"LREM".to_vec(),
                key.as_bytes().to_vec(),
                b"1".to_vec(),
                value.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "delete",
                    key.clone(),
                    vec![format!("从 List 键「{key}」按值移除首个匹配项（LREM 1）")],
                ),
            })
        }
        RedisMutation::SetAdd { key, member } => {
            check_key(key)?;
            check_value_size("集合成员", member)?;
            let args = vec![
                b"SADD".to_vec(),
                key.as_bytes().to_vec(),
                member.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "insert",
                    key.clone(),
                    vec![format!("向 Set 键「{key}」添加成员")],
                ),
            })
        }
        RedisMutation::SetRemove { key, member } => {
            check_key(key)?;
            check_value_size("集合成员", member)?;
            let args = vec![
                b"SREM".to_vec(),
                key.as_bytes().to_vec(),
                member.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "delete",
                    key.clone(),
                    vec![format!("从 Set 键「{key}」移除成员")],
                ),
            })
        }
        RedisMutation::ZSetAdd { key, member, score } => {
            check_key(key)?;
            check_value_size("有序集合成员", member)?;
            if !score.is_finite() {
                return Err(validation("有序集合分值必须是有限数值"));
            }
            let score_text = ryu::Buffer::new().format(*score).to_string();
            let args = vec![
                b"ZADD".to_vec(),
                key.as_bytes().to_vec(),
                score_text.into_bytes(),
                member.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "update",
                    key.clone(),
                    vec![format!("更新 ZSet 键「{key}」的成员分值")],
                ),
            })
        }
        RedisMutation::ZSetRemove { key, member } => {
            check_key(key)?;
            check_value_size("有序集合成员", member)?;
            let args = vec![
                b"ZREM".to_vec(),
                key.as_bytes().to_vec(),
                member.as_bytes().to_vec(),
            ];
            let display = vec![format_command_display(&args)];
            Ok(CompiledMutation {
                args,
                display,
                spec: single_key_spec(
                    Level::L1,
                    "delete",
                    key.clone(),
                    vec![format!("从 ZSet 键「{key}」移除成员")],
                ),
            })
        }
    }
}

/// 渲染命令参数数组为单行展示字符串（用于确认卡片、控制台回显与审计落盘）。
pub fn format_command_display(args: &[Vec<u8>]) -> String {
    args.iter()
        .enumerate()
        .map(|(idx, arg)| {
            if idx == 0 {
                std::str::from_utf8(arg)
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_else(|_| format_arg_display(arg, DISPLAY_ARG_MAX_CHARS))
            } else {
                format_arg_display(arg, DISPLAY_ARG_MAX_CHARS)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn arg_utf8(args: &[Vec<u8>], idx: usize) -> Option<String> {
    args.get(idx)
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::to_string)
}

/// 对控制台输入的命令参数数组进行严格 fail-closed 安全分级。
pub fn classify_command(args: &[Vec<u8>]) -> CommandClass {
    let Some(first) = args.first() else {
        return CommandClass::Blocked("命令不能为空".to_string());
    };
    let Ok(cmd_raw) = std::str::from_utf8(first) else {
        return CommandClass::Blocked("命令名包含非法字符，已拒绝执行".to_string());
    };
    if cmd_raw.is_empty()
        || !cmd_raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return CommandClass::Blocked(format!("无法识别的命令名「{cmd_raw}」，已拒绝执行"));
    }
    let cmd = cmd_raw.to_ascii_uppercase();
    let sub = args
        .get(1)
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::to_ascii_uppercase);

    // 1. 明确拦截的危险 / 会话污染 / 凭据敏感 / 可绕过分级脚本命令
    match cmd.as_str() {
        "KEYS" => {
            return CommandClass::Blocked(
                "`KEYS` 会全量扫描并阻塞 Redis 服务，已禁止在控制台直接执行；请使用左侧键浏览器（基于 `SCAN`）或执行 `SCAN 0 MATCH 模式 COUNT 100`"
                    .to_string(),
            );
        }
        "SELECT" => {
            return CommandClass::Blocked(
                "请使用左侧顶部的逻辑库下拉框切换数据库，避免控制台与界面显示的当前库不一致"
                    .to_string(),
            );
        }
        "AUTH" | "HELLO" | "QUIT" | "RESET" | "CLIENT" => {
            return CommandClass::Blocked(format!(
                "`{cmd}` 会改动连接认证或会话状态，已禁止在控制台执行"
            ));
        }
        "MULTI" | "EXEC" | "DISCARD" | "WATCH" | "UNWATCH" => {
            return CommandClass::Blocked(format!(
                "`{cmd}` 会使单条连接进入事务挂起状态，控制台暂不支持交互式事务命令"
            ));
        }
        "SUBSCRIBE" | "PSUBSCRIBE" | "SSUBSCRIBE" | "UNSUBSCRIBE" | "PUNSUBSCRIBE"
        | "SUNSUBSCRIBE" | "MONITOR" | "SYNC" | "PSYNC" | "REPLCONF" => {
            return CommandClass::Blocked(format!(
                "`{cmd}` 会将连接切为持久阻塞/推送流，已禁止在控制台执行"
            ));
        }
        "EVAL" | "EVALSHA" | "EVAL_RO" | "EVALSHA_RO" | "FCALL" | "FCALL_RO" => {
            return CommandClass::Blocked(format!(
                "`{cmd}` 执行服务器端脚本，可能绕过命令分级调用 FLUSHALL / KEYS / SELECT，已禁止通过控制台执行"
            ));
        }
        "CONFIG" | "ACL" | "MODULE" | "DEBUG" | "SHUTDOWN" | "SLAVEOF" | "REPLICAOF"
        | "MIGRATE" | "FAILOVER" | "CLUSTER" | "SWAPDB" | "SAVE" | "BGSAVE" | "BGREWRITEAOF"
        | "LATENCY" | "SLOWLOG" | "RESTORE" | "RESTORE-ASKING" | "SCRIPT" | "FUNCTION" => {
            return CommandClass::Blocked(format!(
                "`{cmd}` 属于服务端运维、凭据或高危管理命令，已禁止通过控制台执行"
            ));
        }
        _ => {}
    }

    // 2. 带子命令的精细只读白名单
    match cmd.as_str() {
        "OBJECT" => {
            return match sub.as_deref() {
                Some("ENCODING" | "FREQ" | "IDLETIME" | "REFCOUNT") => CommandClass::ReadOnly,
                _ => CommandClass::Blocked(
                    "`OBJECT` 仅允许只读子命令 `ENCODING` / `FREQ` / `IDLETIME` / `REFCOUNT`"
                        .to_string(),
                ),
            };
        }
        "MEMORY" => {
            return match sub.as_deref() {
                Some("USAGE" | "STATS" | "DOCTOR") => CommandClass::ReadOnly,
                _ => CommandClass::Blocked(
                    "`MEMORY` 仅允许只读子命令 `USAGE` / `STATS` / `DOCTOR`".to_string(),
                ),
            };
        }
        "XINFO" => {
            return match sub.as_deref() {
                Some("STREAM" | "GROUPS" | "CONSUMERS") => CommandClass::ReadOnly,
                _ => CommandClass::Blocked(
                    "`XINFO` 仅允许只读子命令 `STREAM` / `GROUPS` / `CONSUMERS`".to_string(),
                ),
            };
        }
        "INFO" => {
            if args.len() > 2 {
                return CommandClass::Blocked("`INFO` 最多接受一个分段名参数".to_string());
            }
            if let Some(section) = sub.as_deref() {
                if !section
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    return CommandClass::Blocked(
                        "`INFO` 分段名只能包含字母、数字和连字符".to_string(),
                    );
                }
            }
            return CommandClass::ReadOnly;
        }
        _ => {}
    }

    // 3. 严格只读命令白名单（L0，不含 PFCOUNT——Redis 内部将其标为 write）
    if matches!(
        cmd.as_str(),
        "PING"
            | "ECHO"
            | "DBSIZE"
            | "TIME"
            | "LASTSAVE"
            | "ROLE"
            | "RANDOMKEY"
            | "EXISTS"
            | "TYPE"
            | "TTL"
            | "PTTL"
            | "EXPIRETIME"
            | "PEXPIRETIME"
            | "SCAN"
            | "HSCAN"
            | "SSCAN"
            | "ZSCAN"
            | "GET"
            | "MGET"
            | "STRLEN"
            | "GETRANGE"
            | "SUBSTR"
            | "GETBIT"
            | "BITCOUNT"
            | "BITPOS"
            | "LCS"
            | "BITFIELD_RO"
            | "SORT_RO"
            | "HGET"
            | "HMGET"
            | "HGETALL"
            | "HKEYS"
            | "HVALS"
            | "HLEN"
            | "HEXISTS"
            | "HSTRLEN"
            | "HRANDFIELD"
            | "LRANGE"
            | "LLEN"
            | "LINDEX"
            | "LPOS"
            | "SMEMBERS"
            | "SCARD"
            | "SISMEMBER"
            | "SMISMEMBER"
            | "SRANDMEMBER"
            | "SINTER"
            | "SINTERCARD"
            | "SUNION"
            | "SDIFF"
            | "ZRANGE"
            | "ZREVRANGE"
            | "ZRANGEBYSCORE"
            | "ZREVRANGEBYSCORE"
            | "ZRANGEBYLEX"
            | "ZREVRANGEBYLEX"
            | "ZCARD"
            | "ZCOUNT"
            | "ZLEXCOUNT"
            | "ZSCORE"
            | "ZMSCORE"
            | "ZRANK"
            | "ZREVRANK"
            | "ZRANDMEMBER"
            | "XLEN"
            | "XRANGE"
            | "XREVRANGE"
            | "XPENDING"
            | "GEOHASH"
            | "GEOPOS"
            | "GEODIST"
            | "GEOSEARCH"
    ) {
        return CommandClass::ReadOnly;
    }

    // 4. L3 灾难级清空命令
    if matches!(cmd.as_str(), "FLUSHDB" | "FLUSHALL") {
        let explicit_phrase = if cmd == "FLUSHALL" {
            Some("FLUSHALL".to_string())
        } else {
            None
        };
        let reason = if cmd == "FLUSHALL" {
            "FLUSHALL 会清空当前 Redis 实例里的全部逻辑库，且无法撤销"
        } else {
            "FLUSHDB 会清空当前逻辑库里的全部键，且无法撤销"
        };
        return CommandClass::Write(WriteSpec {
            level: Level::L3,
            kind: "admin",
            target_key: None,
            affected_keys: Vec::new(),
            explicit_phrase,
            reasons: vec![reason.to_string()],
        });
    }

    // 5. 特殊细粒度判定的命令：COPY / EXPIRE* / MSET* / 删键 / 截断 / 覆盖存储
    match cmd.as_str() {
        "COPY" => {
            if args.len() < 3 {
                return CommandClass::Blocked("`COPY` 至少需要源键名和目标键名".to_string());
            }
            let opts: Vec<String> = args[3..]
                .iter()
                .filter_map(|a| std::str::from_utf8(a).ok())
                .map(str::to_ascii_uppercase)
                .collect();
            if opts.iter().any(|o| o == "DB") {
                return CommandClass::Blocked(
                    "`COPY ... DB` 会跨逻辑库写入，绕过当前库保护，已禁止通过控制台执行"
                        .to_string(),
                );
            }
            let src = arg_utf8(args, 1);
            let dst = arg_utf8(args, 2);
            let affected: Vec<String> = [src.clone(), dst.clone()].into_iter().flatten().collect();
            if opts.iter().any(|o| o == "REPLACE") {
                return CommandClass::Write(WriteSpec {
                    level: Level::L2,
                    kind: "update",
                    target_key: dst,
                    affected_keys: affected,
                    explicit_phrase: None,
                    reasons: vec![
                        "COPY ... REPLACE 会在目标键已存在时直接覆盖原有数据，且无法撤销"
                            .to_string(),
                    ],
                });
            }
            return CommandClass::Write(WriteSpec {
                level: Level::L1,
                kind: "insert",
                target_key: dst,
                affected_keys: affected,
                explicit_phrase: None,
                reasons: vec!["执行 Redis 写入命令 `COPY`（目标键已存在时不会覆盖）".to_string()],
            });
        }
        "DEL" | "UNLINK" => {
            if args.len() < 2 {
                return CommandClass::Blocked(format!("`{cmd}` 至少需要指定一个键名"));
            }
            let keys: Vec<String> = (1..args.len()).filter_map(|i| arg_utf8(args, i)).collect();
            let target_key = if args.len() == 2 {
                arg_utf8(args, 1)
            } else {
                None
            };
            let count = args.len() - 1;
            return CommandClass::Write(WriteSpec {
                level: Level::L2,
                kind: "delete",
                target_key,
                affected_keys: keys,
                explicit_phrase: None,
                reasons: vec![
                    format!("{cmd} 将永久删除 {count} 个键，且无法自动撤销"),
                    "请核对命令和当前逻辑库后输入确认短语".to_string(),
                ],
            });
        }
        "GETDEL" => {
            if args.len() != 2 {
                return CommandClass::Blocked("`GETDEL` 需要指定一个键名".to_string());
            }
            let key = arg_utf8(args, 1);
            return CommandClass::Write(WriteSpec {
                level: Level::L2,
                kind: "delete",
                affected_keys: key.iter().cloned().collect(),
                target_key: key,
                explicit_phrase: None,
                reasons: vec!["GETDEL 会在读取后永久删除该键，且无法自动撤销".to_string()],
            });
        }
        "RENAME" => {
            if args.len() != 3 {
                return CommandClass::Blocked("`RENAME` 需要两个参数：原键名和新键名".to_string());
            }
            let src = arg_utf8(args, 1);
            let dst = arg_utf8(args, 2);
            return CommandClass::Write(WriteSpec {
                level: Level::L2,
                kind: "update",
                target_key: src.clone(),
                affected_keys: [src, dst].into_iter().flatten().collect(),
                explicit_phrase: None,
                reasons: vec!["RENAME 会在目标键已存在时直接覆盖原有数据，且无法撤销".to_string()],
            });
        }
        "EXPIRE" | "PEXPIRE" => {
            let key = arg_utf8(args, 1);
            let ttl_ok = args
                .get(2)
                .and_then(|b| std::str::from_utf8(b).ok())
                .and_then(|s| s.parse::<i64>().ok())
                .is_some_and(|n| n > 0);
            if !ttl_ok {
                return CommandClass::Write(WriteSpec {
                    level: Level::L2,
                    kind: "delete",
                    affected_keys: key.iter().cloned().collect(),
                    target_key: key,
                    explicit_phrase: None,
                    reasons: vec![format!(
                        "`{cmd}` 设置非正过期时间会立即删除该键，按高风险删除确认"
                    )],
                });
            }
            return CommandClass::Write(WriteSpec {
                level: Level::L1,
                kind: "update",
                affected_keys: key.iter().cloned().collect(),
                target_key: key,
                explicit_phrase: None,
                reasons: vec![format!(
                    "执行 Redis 写入命令 `{cmd}`（执行后将记录到变更历史）"
                )],
            });
        }
        "EXPIREAT" | "PEXPIREAT" => {
            let key = arg_utf8(args, 1);
            return CommandClass::Write(WriteSpec {
                level: Level::L2,
                kind: "update",
                affected_keys: key.iter().cloned().collect(),
                target_key: key,
                explicit_phrase: None,
                reasons: vec![format!(
                    "`{cmd}` 使用绝对时间戳，若填成过去时间会立即删除该键，需按高风险确认"
                )],
            });
        }
        "MSET" | "MSETNX" => {
            let keys: Vec<String> = (1..args.len())
                .step_by(2)
                .filter_map(|i| arg_utf8(args, i))
                .collect();
            let multi_overwrite = cmd == "MSET" && keys.len() > 1;
            return CommandClass::Write(WriteSpec {
                level: if multi_overwrite {
                    Level::L2
                } else {
                    Level::L1
                },
                kind: "update",
                target_key: if keys.len() == 1 {
                    keys.first().cloned()
                } else {
                    None
                },
                affected_keys: keys.clone(),
                explicit_phrase: None,
                reasons: if multi_overwrite {
                    vec![format!(
                        "MSET 将无条件覆盖 {} 个键，无法自动撤销，需按高风险确认",
                        keys.len()
                    )]
                } else {
                    vec![format!(
                        "执行 Redis 写入命令 `{cmd}`（执行后将记录到变更历史）"
                    )]
                },
            });
        }
        "LTRIM" | "ZREMRANGEBYRANK" | "ZREMRANGEBYSCORE" | "ZREMRANGEBYLEX" | "SINTERSTORE"
        | "SUNIONSTORE" | "SDIFFSTORE" | "ZUNIONSTORE" | "ZINTERSTORE" | "ZDIFFSTORE"
        | "ZRANGESTORE" | "GEOSEARCHSTORE" | "PFMERGE" => {
            let key = arg_utf8(args, 1);
            let is_trim = matches!(
                cmd.as_str(),
                "LTRIM" | "ZREMRANGEBYRANK" | "ZREMRANGEBYSCORE" | "ZREMRANGEBYLEX"
            );
            return CommandClass::Write(WriteSpec {
                level: Level::L2,
                kind: if is_trim { "delete" } else { "update" },
                affected_keys: key.iter().cloned().collect(),
                target_key: key,
                explicit_phrase: None,
                reasons: vec![if is_trim {
                    format!("`{cmd}` 会批量删除范围内的元素（可能清空整键），需按高风险确认")
                } else {
                    format!("`{cmd}` 会直接覆写目标键原有内容，无法自动撤销，需按高风险确认")
                }],
            });
        }
        _ => {}
    }

    // 6. L1 常规写命令白名单（含 PFCOUNT——Redis 内部标为 write）
    if matches!(
        cmd.as_str(),
        "SET"
            | "SETNX"
            | "SETEX"
            | "PSETEX"
            | "GETSET"
            | "GETEX"
            | "APPEND"
            | "INCR"
            | "DECR"
            | "INCRBY"
            | "DECRBY"
            | "INCRBYFLOAT"
            | "SETRANGE"
            | "SETBIT"
            | "HSET"
            | "HSETNX"
            | "HMSET"
            | "HDEL"
            | "HINCRBY"
            | "HINCRBYFLOAT"
            | "LPUSH"
            | "LPUSHX"
            | "RPUSH"
            | "RPUSHX"
            | "LPOP"
            | "RPOP"
            | "LSET"
            | "LREM"
            | "LINSERT"
            | "LMOVE"
            | "RPOPLPUSH"
            | "SADD"
            | "SREM"
            | "SPOP"
            | "SMOVE"
            | "ZADD"
            | "ZREM"
            | "ZINCRBY"
            | "ZPOPMIN"
            | "ZPOPMAX"
            | "XADD"
            | "XDEL"
            | "XTRIM"
            | "PERSIST"
            | "RENAMENX"
            | "PFADD"
            | "PFCOUNT"
            | "GEOADD"
    ) {
        let target_key = arg_utf8(args, 1);
        let kind = if matches!(
            cmd.as_str(),
            "HDEL"
                | "LPOP"
                | "RPOP"
                | "LREM"
                | "SREM"
                | "SPOP"
                | "ZREM"
                | "ZPOPMIN"
                | "ZPOPMAX"
                | "XDEL"
                | "XTRIM"
        ) {
            "delete"
        } else {
            "update"
        };
        let reason = if cmd == "PFCOUNT" {
            "Redis 内部将 `PFCOUNT` 标记为写命令（可能更新 HLL 内部缓存），不归入只读白名单"
                .to_string()
        } else {
            format!("执行 Redis 写入命令 `{cmd}`（执行后将记录到变更历史）")
        };
        return CommandClass::Write(WriteSpec {
            level: Level::L1,
            kind,
            affected_keys: target_key.iter().cloned().collect(),
            target_key,
            explicit_phrase: None,
            reasons: vec![reason],
        });
    }

    // 7. 未知命令一律 fail-closed 拒绝
    CommandClass::Blocked(format!(
        "命令 `{cmd}` 不在允许的安全清单里，已按默认拒绝原则拦截"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::redis::resp::parse_command_line;

    fn classify_str(line: &str) -> CommandClass {
        let args = parse_command_line(line).unwrap();
        classify_command(&args)
    }

    #[test]
    fn classifies_readonly_write_and_blocked_commands_fail_closed() {
        for ro in [
            "PING",
            "get user:1",
            "HGETALL session:abc",
            "LRANGE queue 0 20",
            "SMEMBERS tags",
            "ZRANGE rank 0 9 WITHSCORES",
            "SCAN 0 MATCH user:* COUNT 100",
            "INFO server",
            "OBJECT ENCODING user:1",
            "MEMORY USAGE user:1",
            "XINFO STREAM events",
            "SORT_RO mylist",
            "BITFIELD_RO bits GET u8 0",
        ] {
            assert_eq!(classify_str(ro), CommandClass::ReadOnly, "{ro}");
        }

        // 隐蔽带副作用、跨库、Lua 脚本或危险的命令绝对不能放进只读或绕过限制
        for blocked in [
            "KEYS *",
            "SELECT 2",
            "CONFIG GET requirepass",
            "ACL LIST",
            "CLIENT LIST",
            "SHUTDOWN NOSAVE",
            "DEBUG SEGFAULT",
            "MULTI",
            "SUBSCRIBE ch",
            "MONITOR",
            "MEMORY PURGE",
            "OBJECT HELP",
            "XINFO HELP",
            "SORT mylist STORE out",
            "BITFIELD k SET u8 0 1",
            "COPY src dst DB 5 REPLACE",
            "EVAL \"return redis.call('FLUSHALL')\" 0",
            "EVALSHA abc 0",
            "FCALL fn 0",
            "UNKNOWN_CUSTOM_CMD foo",
        ] {
            assert!(
                matches!(classify_str(blocked), CommandClass::Blocked(_)),
                "必须拦截：{blocked}"
            );
        }

        // H3: PFCOUNT 绝不进 L0 只读
        assert!(matches!(
            classify_str("PFCOUNT hll"),
            CommandClass::Write(WriteSpec {
                level: Level::L1,
                ..
            })
        ));

        // L1 常规写入与安全 COPY
        match classify_str("SET k v EX 60") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L1);
                assert_eq!(spec.target_key.as_deref(), Some("k"));
            }
            other => panic!("期望 L1，得到 {other:?}"),
        }
        assert!(matches!(
            classify_str("COPY a b"),
            CommandClass::Write(WriteSpec {
                level: Level::L1,
                ..
            })
        ));

        // H1/H2: COPY REPLACE、GETDEL、EXPIRE 0/-1、EXPIREAT、LTRIM、多键 MSET 均升 L2
        match classify_str("COPY a b REPLACE") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L2);
                assert_eq!(spec.target_key.as_deref(), Some("b"));
            }
            other => panic!("{other:?}"),
        }
        for l2_cmd in [
            "GETDEL secret",
            "EXPIRE k 0",
            "EXPIRE k -5",
            "PEXPIRE k 0",
            "EXPIREAT k 100",
            "LTRIM list 1 0",
            "ZREMRANGEBYRANK z 0 -1",
            "SINTERSTORE dst a b",
            "MSET k1 v1 k2 v2",
        ] {
            assert!(
                matches!(
                    classify_str(l2_cmd),
                    CommandClass::Write(WriteSpec {
                        level: Level::L2,
                        ..
                    })
                ),
                "应升为 L2：{l2_cmd}"
            );
        }
        // MSET 多键应列出全部键名
        match classify_str("MSET k1 v1 k2 v2 k3 v3") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.affected_keys, vec!["k1", "k2", "k3"]);
                assert!(spec.target_key.is_none());
            }
            other => panic!("{other:?}"),
        }

        // L2 单键 DEL vs 多键 DEL
        match classify_str("DEL session:1") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L2);
                assert_eq!(spec.target_key.as_deref(), Some("session:1"));
            }
            other => panic!("期望 L2，得到 {other:?}"),
        }
        match classify_str("DEL a b") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L2);
                assert!(spec.target_key.is_none());
                assert_eq!(spec.affected_keys, vec!["a", "b"]);
            }
            other => panic!("期望 L2，得到 {other:?}"),
        }

        // L3 清库
        match classify_str("FLUSHDB") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L3);
                assert!(spec.explicit_phrase.is_none());
            }
            other => panic!("期望 L3，得到 {other:?}"),
        }
        match classify_str("FLUSHALL") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L3);
                assert_eq!(spec.explicit_phrase.as_deref(), Some("FLUSHALL"));
            }
            other => panic!("期望 L3，得到 {other:?}"),
        }
    }

    #[test]
    fn mutation_compiler_validates_inputs_and_builds_safe_args() {
        let compiled = compile_mutation(&RedisMutation::SetString {
            key: "k with space".into(),
            value: "v\r\nDEL x".into(),
            ttl_secs: Some(120),
            keep_ttl: false,
        })
        .unwrap();
        assert_eq!(
            compiled.args,
            vec![
                b"SET".to_vec(),
                b"k with space".to_vec(),
                b"v\r\nDEL x".to_vec(),
                b"EX".to_vec(),
                b"120".to_vec(),
            ]
        );
        assert_eq!(compiled.spec.level, Level::L1);

        // 非法 TTL / 空键 / 非有限 ZSet score / 负 List 索引 / 超大 HashDelete 字段名都必须拒绝
        assert!(compile_mutation(&RedisMutation::SetTtl {
            key: "a".into(),
            ttl_secs: Some(0),
        })
        .is_err());
        assert!(compile_mutation(&RedisMutation::SetTtl {
            key: "a".into(),
            ttl_secs: Some(MAX_TTL_SECS + 1),
        })
        .is_err());
        assert!(compile_mutation(&RedisMutation::DeleteKey { key: String::new() }).is_err());
        assert!(compile_mutation(&RedisMutation::ZSetAdd {
            key: "z".into(),
            member: "m".into(),
            score: f64::NAN,
        })
        .is_err());
        assert!(compile_mutation(&RedisMutation::ListSet {
            key: "l".into(),
            index: -1,
            value: "x".into(),
        })
        .is_err());
        assert!(compile_mutation(&RedisMutation::HashDelete {
            key: "h".into(),
            field: "x".repeat(MAX_VALUE_BYTES + 1),
        })
        .is_err());

        // Rename overwrite 升 L2
        let r = compile_mutation(&RedisMutation::RenameKey {
            key: "old".into(),
            new_key: "new".into(),
            overwrite: true,
        })
        .unwrap();
        assert_eq!(r.spec.level, Level::L2);
        assert_eq!(r.args[0], b"RENAME");
    }

    #[test]
    fn mutation_wire_format_matches_frontend_op_names() {
        let samples = [
            (
                r#"{"op":"set_string","key":"k","value":"v","ttlSecs":60,"keepTtl":false}"#,
                "set_string",
            ),
            (r#"{"op":"set_ttl","key":"k","ttlSecs":null}"#, "set_ttl"),
            (
                r#"{"op":"rename_key","key":"a","newKey":"b","overwrite":true}"#,
                "rename_key",
            ),
            (r#"{"op":"delete_key","key":"k"}"#, "delete_key"),
            (
                r#"{"op":"hash_set","key":"h","field":"f","value":"v"}"#,
                "hash_set",
            ),
            (
                r#"{"op":"hash_delete","key":"h","field":"f"}"#,
                "hash_delete",
            ),
            (
                r#"{"op":"list_push","key":"l","value":"v","head":true}"#,
                "list_push",
            ),
            (
                r#"{"op":"list_set","key":"l","index":0,"value":"v"}"#,
                "list_set",
            ),
            (
                r#"{"op":"list_remove","key":"l","value":"v"}"#,
                "list_remove",
            ),
            (r#"{"op":"set_add","key":"s","member":"m"}"#, "set_add"),
            (
                r#"{"op":"set_remove","key":"s","member":"m"}"#,
                "set_remove",
            ),
            (
                r#"{"op":"zset_add","key":"z","member":"m","score":1.5}"#,
                "zset_add",
            ),
            (
                r#"{"op":"zset_remove","key":"z","member":"m"}"#,
                "zset_remove",
            ),
        ];
        for (raw, expected_op) in samples {
            let parsed: RedisMutation = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("反序列化 {expected_op} 失败：{e}"));
            let encoded = serde_json::to_value(&parsed).unwrap();
            assert_eq!(encoded["op"], expected_op);
        }
    }

    /// 与浏览器预览 `src/lib/mockRedis.ts` 共享的对账样例（由 `scripts/check-mock-parity.mjs` 逐字核对）。
    #[test]
    fn parity_samples_are_shared_with_the_browser_preview() {
        assert_eq!(
            classify_str("KEYS *"),
            CommandClass::Blocked(
                "`KEYS` 会全量扫描并阻塞 Redis 服务，已禁止在控制台直接执行；请使用左侧键浏览器（基于 `SCAN`）或执行 `SCAN 0 MATCH 模式 COUNT 100`"
                    .to_string()
            )
        );
        assert_eq!(
            classify_str("SELECT 1"),
            CommandClass::Blocked(
                "请使用左侧顶部的逻辑库下拉框切换数据库，避免控制台与界面显示的当前库不一致"
                    .to_string()
            )
        );
        assert_eq!(
            classify_str("CONFIG GET requirepass"),
            CommandClass::Blocked(
                "`CONFIG` 属于服务端运维、凭据或高危管理命令，已禁止通过控制台执行".to_string()
            )
        );
        assert_eq!(
            classify_str("COPY a b DB 2"),
            CommandClass::Blocked(
                "`COPY ... DB` 会跨逻辑库写入，绕过当前库保护，已禁止通过控制台执行".to_string()
            )
        );
        assert_eq!(
            classify_str("EVAL \"return 1\" 0"),
            CommandClass::Blocked(
                "`EVAL` 执行服务器端脚本，可能绕过命令分级调用 FLUSHALL / KEYS / SELECT，已禁止通过控制台执行"
                    .to_string()
            )
        );
        assert_eq!(
            classify_str("FOOBAR 123"),
            CommandClass::Blocked(
                "命令 `FOOBAR` 不在允许的安全清单里，已按默认拒绝原则拦截".to_string()
            )
        );
        assert_eq!(
            parse_command_line("GET a\nDEL b").unwrap_err().message,
            "控制台一次只能执行一条命令，请不要包含换行符"
        );
        assert_eq!(
            parse_command_line(r#"SET k "\x00""#).unwrap_err().message,
            "Redis 命令不能通过 \\x00 写入空字符"
        );
        match classify_str("DEL session:42") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L2);
                assert_eq!(spec.target_key.as_deref(), Some("session:42"));
                assert_eq!(spec.reasons[0], "DEL 将永久删除 1 个键，且无法自动撤销");
            }
            other => panic!("{other:?}"),
        }
        match classify_str("GETDEL secret") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L2);
                assert_eq!(spec.target_key.as_deref(), Some("secret"));
            }
            other => panic!("{other:?}"),
        }
        match classify_str("FLUSHALL") {
            CommandClass::Write(spec) => {
                assert_eq!(spec.level, Level::L3);
                assert_eq!(spec.explicit_phrase.as_deref(), Some("FLUSHALL"));
                assert_eq!(
                    spec.reasons[0],
                    "FLUSHALL 会清空当前 Redis 实例里的全部逻辑库，且无法撤销"
                );
            }
            other => panic!("{other:?}"),
        }
    }
}
