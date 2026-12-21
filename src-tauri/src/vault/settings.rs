//! 安全阈值的落盘与读取：`<数据目录>/config/safety.json`。
//!
//! 全局阈值一份；每个连接可以覆盖其中的若干项（按连接 id 存放）。闸门每次分级、执行前都从这里
//! 取当时的生效值，所以改了设置立刻生效——只有语句超时与锁超时是连接建立时设在会话上的，
//! 改了之后要重新连接才生效。
//!
//! 文件读不懂时一律报错，不悄悄退回默认值：用户可能把阈值调得比默认更严，退回默认值等于悄悄放宽。

use std::{collections::BTreeMap, path::PathBuf, sync::Mutex, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    drivers::SessionLimits,
    error::{AppError, ErrorCode},
};

/// 配置文件格式的版本。改结构时递增它，旧文件会被明确拒绝而不是被误读。
const FILE_VERSION: u32 = 1;

/// 查询一次最多能取回的行数的硬上限（设置里只能在这个范围之内调）。
pub const MAX_QUERY_ROW_LIMIT: u64 = 100_000;

/// 安全阈值。每一项的合法范围见 [`FIELDS`]，保存时和加载时都按它校验。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Thresholds {
    /// 写操作的影响行数超过它就是 L2（高风险写）。
    pub affected_row_threshold: u64,
    /// 单条语句允许执行的时间。
    pub statement_timeout_secs: u64,
    /// 等待锁的时间。
    pub lock_timeout_secs: u64,
    /// 只读查询一次最多返回的行数。
    pub query_row_limit: u64,
    /// 整表快照的大小上限：超过就不执行需要快照的操作（拿不到快照就不动手）。
    pub snapshot_limit_mb: u64,
    /// 变更历史与快照保留的天数。
    pub retention_days: u64,
    /// 变更历史与快照总共能占的空间。
    pub storage_limit_mb: u64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            affected_row_threshold: 1_000,
            statement_timeout_secs: 30,
            lock_timeout_secs: 10,
            query_row_limit: 1_000,
            snapshot_limit_mb: 256,
            retention_days: 90,
            storage_limit_mb: 2_048,
        }
    }
}

/// 一项阈值的名字、合法范围与说明。设置页与校验共用同一份。
pub struct FieldSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    pub min: u64,
    pub max: u64,
}

pub const FIELDS: &[FieldSpec] = &[
    FieldSpec {
        key: "affectedRowThreshold",
        label: "高风险写的影响行数阈值",
        unit: "行",
        min: 1,
        max: 1_000_000,
    },
    FieldSpec {
        key: "statementTimeoutSecs",
        label: "语句超时",
        unit: "秒",
        min: 1,
        max: 600,
    },
    FieldSpec {
        key: "lockTimeoutSecs",
        label: "等待锁的超时",
        unit: "秒",
        min: 1,
        max: 300,
    },
    FieldSpec {
        key: "queryRowLimit",
        label: "查询最多返回的行数",
        unit: "行",
        min: 1,
        max: MAX_QUERY_ROW_LIMIT,
    },
    FieldSpec {
        key: "snapshotLimitMb",
        label: "整表快照的大小上限",
        unit: "MB",
        min: 1,
        max: 10_000,
    },
    FieldSpec {
        key: "retentionDays",
        label: "变更历史与快照的保留时间",
        unit: "天",
        min: 1,
        max: 3_650,
    },
    FieldSpec {
        key: "storageLimitMb",
        label: "历史与快照的总占用上限",
        unit: "MB",
        min: 16,
        max: 1_048_576,
    },
];

fn field_of(key: &str) -> &'static FieldSpec {
    FIELDS
        .iter()
        .find(|field| field.key == key)
        .unwrap_or_else(|| panic!("未登记的阈值 {key}"))
}

fn out_of_range(field: &FieldSpec, value: u64) -> AppError {
    AppError::new(
        ErrorCode::Validation,
        format!(
            "{}必须在 {} 到 {} {}之间（现在是 {}）",
            field.label, field.min, field.max, field.unit, value
        ),
    )
}

/// 连接级的覆盖：只写与全局不同的项。没写的项不出现在文件里（不是写成 `null`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ThresholdsOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affected_row_threshold: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_row_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_limit_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_limit_mb: Option<u64>,
}

impl Thresholds {
    /// 按连接级的覆盖算出生效值。
    pub fn overridden(&self, over: &ThresholdsOverride) -> Thresholds {
        Thresholds {
            affected_row_threshold: over
                .affected_row_threshold
                .unwrap_or(self.affected_row_threshold),
            statement_timeout_secs: over
                .statement_timeout_secs
                .unwrap_or(self.statement_timeout_secs),
            lock_timeout_secs: over.lock_timeout_secs.unwrap_or(self.lock_timeout_secs),
            query_row_limit: over.query_row_limit.unwrap_or(self.query_row_limit),
            snapshot_limit_mb: over.snapshot_limit_mb.unwrap_or(self.snapshot_limit_mb),
            retention_days: over.retention_days.unwrap_or(self.retention_days),
            storage_limit_mb: over.storage_limit_mb.unwrap_or(self.storage_limit_mb),
        }
    }

    /// 建连接时设在会话上的时间上限。
    pub fn session_limits(&self) -> SessionLimits {
        SessionLimits {
            statement_timeout: Duration::from_secs(self.statement_timeout_secs),
            lock_timeout: Duration::from_secs(self.lock_timeout_secs),
        }
    }

    fn pairs(&self) -> [(&'static FieldSpec, u64); 7] {
        [
            (
                field_of("affectedRowThreshold"),
                self.affected_row_threshold,
            ),
            (
                field_of("statementTimeoutSecs"),
                self.statement_timeout_secs,
            ),
            (field_of("lockTimeoutSecs"), self.lock_timeout_secs),
            (field_of("queryRowLimit"), self.query_row_limit),
            (field_of("snapshotLimitMb"), self.snapshot_limit_mb),
            (field_of("retentionDays"), self.retention_days),
            (field_of("storageLimitMb"), self.storage_limit_mb),
        ]
    }

    /// 每一项都要在合法范围内：保存时防手滑，加载时防文件被改坏。
    pub fn validate(&self) -> Result<(), AppError> {
        for (field, value) in self.pairs() {
            check_value(field, value)?;
        }
        Ok(())
    }
}

fn check_value(field: &'static FieldSpec, value: u64) -> Result<(), AppError> {
    if (field.min..=field.max).contains(&value) {
        Ok(())
    } else {
        Err(out_of_range(field, value))
    }
}

impl ThresholdsOverride {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// 写了的项各自在合法范围内。
    pub fn validate(&self) -> Result<(), AppError> {
        for (field, value) in self.pairs() {
            if let Some(value) = value {
                check_value(field, value)?;
            }
        }
        Ok(())
    }

    fn pairs(&self) -> [(&'static FieldSpec, Option<u64>); 7] {
        [
            (
                field_of("affectedRowThreshold"),
                self.affected_row_threshold,
            ),
            (
                field_of("statementTimeoutSecs"),
                self.statement_timeout_secs,
            ),
            (field_of("lockTimeoutSecs"), self.lock_timeout_secs),
            (field_of("queryRowLimit"), self.query_row_limit),
            (field_of("snapshotLimitMb"), self.snapshot_limit_mb),
            (field_of("retentionDays"), self.retention_days),
            (field_of("storageLimitMb"), self.storage_limit_mb),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileContents {
    version: u32,
    #[serde(default)]
    thresholds: Thresholds,
    /// 连接 id → 覆盖。
    #[serde(default)]
    connections: BTreeMap<String, ThresholdsOverride>,
}

/// 安全阈值：读取、保存、按连接覆盖。
pub struct SettingsService {
    path: PathBuf,
    /// 让"读文件 → 修改 → 写回"串行执行，避免两次并发保存互相覆盖。
    write_lock: Mutex<()>,
}

impl SettingsService {
    /// `config_dir` 是存放配置文件的目录（与 `connections.json` 同级）。
    pub fn new(config_dir: PathBuf) -> Self {
        Self {
            path: config_dir.join("safety.json"),
            write_lock: Mutex::new(()),
        }
    }

    fn load(&self) -> Result<FileContents, AppError> {
        let defaults = FileContents {
            version: FILE_VERSION,
            thresholds: Thresholds::default(),
            connections: BTreeMap::new(),
        };
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(defaults),
            Err(err) => return Err(self.io_error("读取安全阈值失败", &err)),
        };
        let contents: FileContents = serde_json::from_slice(&bytes).map_err(|err| {
            AppError::with_details(
                ErrorCode::Config,
                format!(
                    "安全阈值文件无法解析，已停止使用写入功能以免按错误的阈值执行：{}（在设置页重新保存即可覆盖它）",
                    self.path.display()
                ),
                serde_json::json!({ "reason": err.to_string() }),
            )
        })?;
        if contents.version != FILE_VERSION {
            return Err(AppError::new(
                ErrorCode::Config,
                format!(
                    "安全阈值文件的版本是 {}，当前版本只认识 {FILE_VERSION}：{}",
                    contents.version,
                    self.path.display()
                ),
            ));
        }
        contents.thresholds.validate()?;
        for (id, over) in &contents.connections {
            if id.trim().is_empty() {
                return Err(AppError::new(
                    ErrorCode::Config,
                    "安全阈值文件里有空的连接 id",
                ));
            }
            over.validate()?;
        }
        Ok(contents)
    }

    /// 全局阈值。文件读不懂时报错，调用方必须把它当成"不能继续"。
    pub fn thresholds(&self) -> Result<Thresholds, AppError> {
        Ok(self.load()?.thresholds)
    }

    /// 某个连接上生效的阈值。
    pub fn effective(&self, connection_id: &str) -> Result<Thresholds, AppError> {
        let contents = self.load()?;
        Ok(contents.thresholds.overridden(
            contents
                .connections
                .get(connection_id)
                .unwrap_or(&ThresholdsOverride::default()),
        ))
    }

    /// 建连接时用的时间上限。
    pub fn session_limits(&self, connection_id: &str) -> Result<SessionLimits, AppError> {
        Ok(self.effective(connection_id)?.session_limits())
    }

    pub fn override_for(&self, connection_id: &str) -> Result<ThresholdsOverride, AppError> {
        Ok(self
            .load()?
            .connections
            .get(connection_id)
            .copied()
            .unwrap_or_default())
    }

    /// 保存全局阈值。这是用户在设置页的明确操作：文件已经损坏时（读不出连接级覆盖）
    /// 以新值为准覆盖它，连接级覆盖随之清空——否则损坏的文件永远没有修复的办法。
    pub fn save_thresholds(&self, thresholds: Thresholds) -> Result<(), AppError> {
        thresholds.validate()?;
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| AppError::internal("内部状态异常，请重启应用"))?;
        let mut contents = self.load().unwrap_or_else(|_| FileContents {
            version: FILE_VERSION,
            thresholds,
            connections: BTreeMap::new(),
        });
        contents.thresholds = thresholds;
        self.save(&contents)
    }

    /// 保存某个连接的覆盖；`over` 为空表示不再覆盖（删掉这一条）。
    pub fn save_override(
        &self,
        connection_id: &str,
        over: ThresholdsOverride,
    ) -> Result<(), AppError> {
        over.validate()?;
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| AppError::internal("内部状态异常，请重启应用"))?;
        let mut contents = self.load()?;
        if over.is_empty() {
            contents.connections.remove(connection_id);
        } else {
            contents.connections.insert(connection_id.to_string(), over);
        }
        self.save(&contents)
    }

    /// 连接被删除时清掉它的覆盖。
    pub fn forget(&self, connection_id: &str) -> Result<(), AppError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| AppError::internal("内部状态异常，请重启应用"))?;
        let mut contents = self.load()?;
        if contents.connections.remove(connection_id).is_some() {
            self.save(&contents)?;
        }
        Ok(())
    }

    fn save(&self, contents: &FileContents) -> Result<(), AppError> {
        let mut json = serde_json::to_string_pretty(contents)
            .map_err(|err| AppError::internal(format!("序列化安全阈值失败：{err}")))?;
        json.push('\n');
        self.write_atomically(json.as_bytes())
    }

    /// 先写到同目录的临时文件，再原子地改名覆盖。中途崩溃也不会留下半截配置。
    fn write_atomically(&self, bytes: &[u8]) -> Result<(), AppError> {
        let directory = match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => std::path::Path::new("."),
        };
        std::fs::create_dir_all(directory)
            .map_err(|err| self.io_error("创建配置目录失败", &err))?;
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes).map_err(|err| self.io_error("写入安全阈值失败", &err))?;
        if let Err(err) = std::fs::rename(&temporary, &self.path) {
            let _ = std::fs::remove_file(&temporary);
            return Err(self.io_error("保存安全阈值失败", &err));
        }
        Ok(())
    }

    fn io_error(&self, action: &str, err: &std::io::Error) -> AppError {
        AppError::with_details(
            ErrorCode::Io,
            format!("{action}：{}", self.path.display()),
            serde_json::json!({ "reason": err.to_string() }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_settings(dir: &std::path::Path) -> SettingsService {
        SettingsService::new(dir.join("config"))
    }

    /// 每一项的值，按字段名索引，方便断言。
    fn values_of(thresholds: &Thresholds) -> BTreeMap<&'static str, u64> {
        [
            ("affectedRowThreshold", thresholds.affected_row_threshold),
            ("statementTimeoutSecs", thresholds.statement_timeout_secs),
            ("lockTimeoutSecs", thresholds.lock_timeout_secs),
            ("queryRowLimit", thresholds.query_row_limit),
            ("snapshotLimitMb", thresholds.snapshot_limit_mb),
            ("retentionDays", thresholds.retention_days),
            ("storageLimitMb", thresholds.storage_limit_mb),
        ]
        .into_iter()
        .collect()
    }

    fn file_text(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("config/safety.json")).unwrap()
    }

    fn over(values: &[(&str, u64)]) -> ThresholdsOverride {
        let mut over = ThresholdsOverride::default();
        for (key, value) in values {
            match *key {
                "affectedRowThreshold" => over.affected_row_threshold = Some(*value),
                "statementTimeoutSecs" => over.statement_timeout_secs = Some(*value),
                "lockTimeoutSecs" => over.lock_timeout_secs = Some(*value),
                "queryRowLimit" => over.query_row_limit = Some(*value),
                "snapshotLimitMb" => over.snapshot_limit_mb = Some(*value),
                "retentionDays" => over.retention_days = Some(*value),
                "storageLimitMb" => over.storage_limit_mb = Some(*value),
                _ => unreachable!(),
            }
        }
        over
    }

    #[test]
    fn defaults_are_the_documented_values() {
        let thresholds = Thresholds::default();
        assert_eq!(
            values_of(&thresholds),
            BTreeMap::from([
                ("affectedRowThreshold", 1_000),
                ("statementTimeoutSecs", 30),
                ("lockTimeoutSecs", 10),
                ("queryRowLimit", 1_000),
                ("snapshotLimitMb", 256),
                ("retentionDays", 90),
                ("storageLimitMb", 2_048),
            ])
        );
        let limits = thresholds.session_limits();
        assert_eq!(limits.statement_timeout, Duration::from_secs(30));
        assert_eq!(limits.lock_timeout, Duration::from_secs(10));
        // 每一项都登记了名字、单位与范围，错误信息据此生成
        for key in values_of(&thresholds).keys() {
            let field = field_of(key);
            assert!(field.min >= 1 && field.max > field.min && !field.unit.is_empty());
        }
    }

    #[test]
    fn a_missing_file_means_defaults_and_nothing_is_written_until_saved() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_settings(dir.path());
        assert_eq!(service.thresholds().unwrap(), Thresholds::default());
        assert_eq!(
            service.override_for("c1").unwrap(),
            ThresholdsOverride::default()
        );
        assert!(!dir.path().join("config").exists(), "读取不该创建文件");
    }

    #[test]
    fn saved_thresholds_and_overrides_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_settings(dir.path());
        let changed = Thresholds {
            affected_row_threshold: 50,
            retention_days: 7,
            ..Thresholds::default()
        };
        service.save_thresholds(changed).unwrap();
        service
            .save_override(
                "prod",
                over(&[("affectedRowThreshold", 5), ("queryRowLimit", 100)]),
            )
            .unwrap();

        // 重新启动相当于新建一个服务实例
        let restarted = open_settings(dir.path());
        assert_eq!(restarted.thresholds().unwrap(), changed);
        assert_eq!(
            restarted.effective("prod").unwrap().affected_row_threshold,
            5
        );
        assert_eq!(restarted.effective("prod").unwrap().query_row_limit, 100);
        // 没覆盖的项沿用全局
        assert_eq!(restarted.effective("prod").unwrap().retention_days, 7);
        assert_eq!(restarted.effective("other").unwrap(), changed);
        assert_eq!(
            restarted.session_limits("prod").unwrap(),
            changed.session_limits()
        );
        assert_eq!(
            restarted.override_for("prod").unwrap(),
            over(&[("affectedRowThreshold", 5), ("queryRowLimit", 100)])
        );
    }

    #[test]
    fn the_file_is_readable_json_with_the_frontend_field_names() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_settings(dir.path());
        service.save_thresholds(Thresholds::default()).unwrap();
        let text = file_text(dir.path());
        assert!(text.contains(r#""version": 1"#), "{text}");
        assert!(text.contains(r#""affectedRowThreshold": 1000"#), "{text}");
        assert!(text.ends_with("}\n"));
        // 临时文件不能留在磁盘上
        let entries: Vec<_> = std::fs::read_dir(dir.path().join("config"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, ["safety.json"]);
    }

    #[test]
    fn every_field_is_bounded_on_both_sides() {
        for field in FIELDS {
            for value in [0, field.min - 1, field.max + 1, u64::MAX] {
                // 整份阈值与单项覆盖走同一套范围
                let err = check_value(field, value).unwrap_err();
                assert_eq!(err.code, ErrorCode::Validation, "{} = {value}", field.key);
                assert!(err.message.contains(field.label), "{}", err.message);
                assert!(err.message.contains(&value.to_string()), "{}", err.message);
                assert_eq!(
                    over(&[(field.key, value)]).validate().unwrap_err().code,
                    ErrorCode::Validation,
                    "{} = {value}",
                    field.key
                );
            }
            // 边界值合法
            for value in [field.min, field.max] {
                assert!(
                    over(&[(field.key, value)]).validate().is_ok(),
                    "{} = {value}",
                    field.key
                );
                check_value(field, value).unwrap();
            }
        }
        Thresholds::default().validate().unwrap();
    }

    #[test]
    fn invalid_values_are_rejected_without_touching_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_settings(dir.path());
        service.save_thresholds(Thresholds::default()).unwrap();
        let before = file_text(dir.path());

        let zero = Thresholds {
            query_row_limit: 0,
            ..Thresholds::default()
        };
        assert_eq!(
            service.save_thresholds(zero).unwrap_err().code,
            ErrorCode::Validation
        );
        assert_eq!(
            service
                .save_override("c", over(&[("statementTimeoutSecs", 601)]))
                .unwrap_err()
                .code,
            ErrorCode::Validation
        );
        assert_eq!(
            service.override_for("c").unwrap(),
            ThresholdsOverride::default()
        );
        assert_eq!(file_text(dir.path()), before, "校验不过时文件不能被改动");
    }

    #[test]
    fn an_empty_override_removes_the_entry_and_forget_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_settings(dir.path());
        service
            .save_override("c", over(&[("retentionDays", 30)]))
            .unwrap();
        service
            .save_override("c", ThresholdsOverride::default())
            .unwrap();
        assert_eq!(
            service.override_for("c").unwrap(),
            ThresholdsOverride::default()
        );
        assert!(!file_text(dir.path()).contains(r#""c""#));

        service
            .save_override("gone", over(&[("retentionDays", 30)]))
            .unwrap();
        service.forget("gone").unwrap();
        assert!(!file_text(dir.path()).contains("gone"));
        // 本来就没有的连接：无事发生，也不报错
        service.forget("never").unwrap();
    }

    #[test]
    fn a_corrupt_file_is_reported_and_never_overwritten_by_reads() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_settings(dir.path());
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/safety.json"), "{ 这不是 JSON").unwrap();

        let err = service.thresholds().unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert!(err.message.contains("无法解析"), "{}", err.message);
        assert!(err.message.contains("写入功能"), "{}", err.message);
        // 生效值与会话参数同样拒绝给出：不能按猜出来的阈值执行
        assert_eq!(service.effective("c").unwrap_err().code, ErrorCode::Config);
        assert_eq!(
            service.session_limits("c").unwrap_err().code,
            ErrorCode::Config
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config/safety.json")).unwrap(),
            "{ 这不是 JSON"
        );
        // 保存连接级覆盖不行：它会覆盖掉读不出来的其他连接的覆盖
        assert_eq!(
            service
                .save_override("c", over(&[("retentionDays", 30)]))
                .unwrap_err()
                .code,
            ErrorCode::Config
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config/safety.json")).unwrap(),
            "{ 这不是 JSON"
        );

        // 用户在设置页重新保存全局阈值：以新值为准，覆盖损坏的文件
        let shorter = Thresholds {
            retention_days: 30,
            ..Thresholds::default()
        };
        service.save_thresholds(shorter).unwrap();
        assert_eq!(service.thresholds().unwrap(), shorter);
        // 读不出来的连接级覆盖随之清空，之后可以重新设置
        assert_eq!(
            service.override_for("c").unwrap(),
            ThresholdsOverride::default()
        );
        service
            .save_override("c", over(&[("retentionDays", 7)]))
            .unwrap();
        assert_eq!(service.effective("c").unwrap().retention_days, 7);
    }

    #[test]
    fn out_of_range_or_foreign_versions_in_the_file_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_settings(dir.path());
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        let path = dir.path().join("config/safety.json");

        std::fs::write(&path, r#"{"version": 99}"#).unwrap();
        assert!(service
            .thresholds()
            .unwrap_err()
            .message
            .contains("版本是 99"));

        std::fs::write(
            &path,
            r#"{"version": 1, "thresholds": {"queryRowLimit": 0}}"#,
        )
        .unwrap();
        assert_eq!(
            service.thresholds().unwrap_err().code,
            ErrorCode::Validation
        );

        std::fs::write(
            &path,
            r#"{"version": 1, "connections": {"": {"retentionDays": 1}}}"#,
        )
        .unwrap();
        assert!(service
            .thresholds()
            .unwrap_err()
            .message
            .contains("空的连接 id"));

        // 部分字段缺失的旧文件按默认值补齐
        std::fs::write(
            &path,
            r#"{"version": 1, "thresholds": {"retentionDays": 14}}"#,
        )
        .unwrap();
        let expected = Thresholds {
            retention_days: 14,
            ..Thresholds::default()
        };
        assert_eq!(service.thresholds().unwrap(), expected);
    }

    #[test]
    fn overrides_are_serialized_only_for_the_fields_that_are_set() {
        let json = serde_json::to_string(&over(&[("queryRowLimit", 200)])).unwrap();
        assert_eq!(json, r#"{"queryRowLimit":200}"#);
        let parsed: ThresholdsOverride = serde_json::from_str(r#"{"queryRowLimit":200}"#).unwrap();
        assert_eq!(parsed, over(&[("queryRowLimit", 200)]));
        assert!(serde_json::from_str::<ThresholdsOverride>(r#"{"nope":1}"#).is_err());
    }
}
