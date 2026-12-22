//! 连接配置的落盘：`<数据目录>/config/connections.json`。
//!
//! 这里只放非敏感信息；密码等凭据永远走 [`super::secrets`]，不进这个文件。

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    drivers::{endpoint::SshAuth, Dialect},
    error::{AppError, ErrorCode},
};

use super::secrets::SecretSlot;

/// 配置文件格式的版本。改结构时递增它，旧文件会被明确拒绝而不是被误读。
const FILE_VERSION: u32 = 1;
const MAX_NAME_CHARS: usize = 200;
const MAX_COLOR_LEN: usize = 32;

pub use crate::drivers::endpoint::ServerTarget;

/// 连接到哪里。`kind` 是判别字段，平铺在连接配置里。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectionTarget {
    Sqlite {
        path: String,
    },
    Mysql(ServerTarget),
    Postgres(ServerTarget),
    Mssql(ServerTarget),
    Redis(ServerTarget),
    Mongo {
        #[serde(flatten)]
        server: ServerTarget,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            rename = "authSource"
        )]
        auth_source: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    /// 只读连接：以只读方式打开数据库，任何来源都不能通过它写入。
    #[serde(default)]
    pub read_only: bool,
    #[serde(flatten)]
    pub target: ConnectionTarget,
    /// 创建时间（Unix 毫秒）。
    pub created_at: u64,
}

impl ConnectionConfig {
    /// 这条连接如果是 SQL 数据源，返回它的 SQL 方言；Redis 等非 SQL 数据源返回 `None`。
    pub fn sql_dialect(&self) -> Option<Dialect> {
        match &self.target {
            ConnectionTarget::Sqlite { .. } => Some(Dialect::Sqlite),
            ConnectionTarget::Mysql(_) => Some(Dialect::Mysql),
            ConnectionTarget::Postgres(_) => Some(Dialect::Postgres),
            ConnectionTarget::Mssql(_) => Some(Dialect::Mssql),
            ConnectionTarget::Redis(_) | ConnectionTarget::Mongo { .. } => None,
        }
    }

    /// 这条连接的数据源中文类别名（供报错与展示使用）。
    pub fn kind_label(&self) -> &'static str {
        match &self.target {
            ConnectionTarget::Sqlite { .. } => "SQLite",
            ConnectionTarget::Mysql(_) => "MySQL / MariaDB",
            ConnectionTarget::Postgres(_) => "PostgreSQL",
            ConnectionTarget::Mssql(_) => "SQL Server",
            ConnectionTarget::Redis(_) => "Redis",
            ConnectionTarget::Mongo { .. } => "MongoDB",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct FileContents {
    version: u32,
    #[serde(default)]
    connections: Vec<ConnectionConfig>,
}

fn validation(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 校验名称、颜色标签和连接目标。保存时和加载时都用它：加载时不过关的条目视为文件损坏。
pub fn check_common_fields(
    name: &str,
    color: Option<&str>,
    target: &ConnectionTarget,
) -> Result<(), AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(validation("请填写连接名称"));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(validation(format!("连接名称最多 {MAX_NAME_CHARS} 个字符")));
    }
    if let Some(color) = color {
        let simple = !color.is_empty()
            && color.len() <= MAX_COLOR_LEN
            && color
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '#');
        if !simple {
            return Err(validation("颜色标签只能是字母、数字、连字符或 #"));
        }
    }
    target.validate()
}

/// 校验 SQLite 文件路径并原样返回（只去掉首尾空白用于判空，不改写路径本身）。
pub fn sqlite_path(path: &str) -> Result<PathBuf, AppError> {
    if path.trim().is_empty() {
        return Err(validation("请选择 SQLite 数据库文件"));
    }
    if path.contains('\0') {
        return Err(validation("数据库文件路径里有无效字符"));
    }
    if !crate::file_paths::is_absolute_file_path(Path::new(path)) {
        return Err(validation("数据库文件需要绝对路径"));
    }
    Ok(PathBuf::from(path))
}

impl ConnectionTarget {
    pub fn validate(&self) -> Result<(), AppError> {
        match self {
            ConnectionTarget::Sqlite { path } => sqlite_path(path).map(|_| ()),
            ConnectionTarget::Mysql(server)
            | ConnectionTarget::Postgres(server)
            | ConnectionTarget::Mssql(server) => server.validate(),
            ConnectionTarget::Redis(server) => server.validate_redis(),
            ConnectionTarget::Mongo {
                server,
                auth_source,
            } => server.validate_mongo(auth_source.as_deref()),
        }
    }

    /// 这种连接会在钥匙串里用到的凭据项。其余几项即使还存着，这条连接也永远不会去读。
    pub fn used_slots(&self) -> Vec<SecretSlot> {
        let mut slots = Vec::new();
        if let ConnectionTarget::Mysql(server)
        | ConnectionTarget::Postgres(server)
        | ConnectionTarget::Mssql(server)
        | ConnectionTarget::Redis(server)
        | ConnectionTarget::Mongo { server, .. } = self
        {
            slots.push(SecretSlot::Password);
            if let Some(ssh) = &server.ssh {
                // chain() 从最外层排到最里层：只有最后一跳是"SSH 服务器"，前面的都是跳板机
                let hops = ssh.chain();
                for (index, hop) in hops.iter().enumerate() {
                    let innermost = index + 1 == hops.len();
                    slots.push(match (&hop.auth, innermost) {
                        (SshAuth::Password, true) => SecretSlot::SshPassword,
                        (SshAuth::Password, false) => SecretSlot::JumpPassword,
                        (SshAuth::PrivateKey { .. }, true) => SecretSlot::SshKeyPassphrase,
                        (SshAuth::PrivateKey { .. }, false) => SecretSlot::JumpKeyPassphrase,
                    });
                }
            }
        }
        slots
    }
}

pub struct ConfigFile {
    path: PathBuf,
}

impl ConfigFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// 读出全部连接。文件不存在当作空列表；文件存在但读不懂则报错——
    /// 绝不把一份看不懂的配置当成"空"去覆盖。
    pub fn load(&self) -> Result<Vec<ConnectionConfig>, AppError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(self.io_error("读取连接配置失败", &err)),
        };

        let contents: FileContents = serde_json::from_slice(&bytes).map_err(|err| {
            AppError::with_details(
                ErrorCode::Config,
                format!(
                    "连接配置文件无法解析，已停止加载以免覆盖它：{}",
                    self.path.display()
                ),
                serde_json::json!({ "reason": err.to_string() }),
            )
        })?;
        if contents.version != FILE_VERSION {
            return Err(AppError::new(
                ErrorCode::Config,
                format!(
                    "连接配置文件的版本是 {}，当前版本只认识 {FILE_VERSION}：{}",
                    contents.version,
                    self.path.display()
                ),
            ));
        }

        let mut seen = std::collections::HashSet::new();
        for connection in &contents.connections {
            if connection.id.trim().is_empty() || !seen.insert(connection.id.as_str()) {
                return Err(AppError::new(
                    ErrorCode::Config,
                    format!("连接配置里有空的或重复的连接 id：{}", self.path.display()),
                ));
            }
            check_common_fields(
                &connection.name,
                connection.color.as_deref(),
                &connection.target,
            )
            .map_err(|err| {
                AppError::with_details(
                    ErrorCode::Config,
                    format!(
                        "连接配置里的条目「{}」不合法：{}",
                        connection.name, err.message
                    ),
                    serde_json::json!({ "path": self.path.to_string_lossy() }),
                )
            })?;
        }
        Ok(contents.connections)
    }

    pub fn save(&self, connections: &[ConnectionConfig]) -> Result<(), AppError> {
        let contents = FileContents {
            version: FILE_VERSION,
            connections: connections.to_vec(),
        };
        let mut json = serde_json::to_string_pretty(&contents)
            .map_err(|err| AppError::internal(format!("序列化连接配置失败：{err}")))?;
        json.push('\n');
        self.write_atomically(json.as_bytes())
    }

    /// 先写到同目录的临时文件，再原子地改名覆盖。中途崩溃也不会留下半截配置。
    fn write_atomically(&self, bytes: &[u8]) -> Result<(), AppError> {
        let directory = match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        fs::create_dir_all(directory).map_err(|err| self.io_error("创建配置目录失败", &err))?;

        let temporary = self.path.with_extension("json.tmp");
        fs::write(&temporary, bytes).map_err(|err| self.io_error("写入连接配置失败", &err))?;
        if let Err(err) = fs::rename(&temporary, &self.path) {
            // 改名失败就清掉临时文件，不留垃圾
            let _ = fs::remove_file(&temporary);
            return Err(self.io_error("保存连接配置失败", &err));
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
    use crate::drivers::endpoint::{SslMode, SslSettings};

    const DEMO: &str = if cfg!(windows) {
        "C:/tmp/demo.db"
    } else {
        "/tmp/demo.db"
    };

    fn file(dir: &Path) -> ConfigFile {
        ConfigFile::new(dir.join("config").join("connections.json"))
    }

    fn sample(id: &str) -> ConnectionConfig {
        ConnectionConfig {
            id: id.to_string(),
            name: "Demo".to_string(),
            color: Some("amber".to_string()),
            favorite: true,
            read_only: false,
            target: ConnectionTarget::Sqlite {
                path: DEMO.to_string(),
            },
            created_at: 1_700_000_000_000,
        }
    }

    #[test]
    fn a_missing_file_is_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        assert!(file(dir.path()).load().unwrap().is_empty());
    }

    #[test]
    fn save_then_load_round_trips_and_creates_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        file.save(&[sample("a"), sample("b")]).unwrap();

        let loaded = file.load().unwrap();
        assert_eq!(loaded, vec![sample("a"), sample("b")]);
        // 临时文件不能留在磁盘上
        let entries: Vec<_> = std::fs::read_dir(dir.path().join("config"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, ["connections.json"]);
    }

    #[test]
    fn the_file_is_readable_json_without_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        file.save(&[sample("a")]).unwrap();

        let text = std::fs::read_to_string(dir.path().join("config/connections.json")).unwrap();
        assert!(text.contains(r#""version": 1"#), "{text}");
        assert!(text.contains(r#""kind": "sqlite""#), "{text}");
        assert!(text.contains(r#""readOnly": false"#), "{text}");
        assert!(text.ends_with("}\n"));
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(parsed["connections"][0].get("password").is_none());
    }

    #[test]
    fn a_corrupt_file_is_reported_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        let path = dir.path().join("config/connections.json");
        std::fs::write(&path, "{ 这不是 JSON").unwrap();

        let err = file.load().unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert!(err.message.contains("无法解析"), "{}", err.message);
        // 文件原样保留
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ 这不是 JSON");
    }

    #[test]
    fn a_future_version_is_rejected_instead_of_misread() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(
            dir.path().join("config/connections.json"),
            r#"{"version": 99, "connections": []}"#,
        )
        .unwrap();

        let err = file.load().unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert!(err.message.contains("版本是 99"), "{}", err.message);
    }

    #[test]
    fn invalid_entries_in_the_file_are_treated_as_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        std::fs::create_dir_all(dir.path().join("config")).unwrap();

        let write = |body: &str| {
            std::fs::write(dir.path().join("config/connections.json"), body).unwrap();
            file.load().unwrap_err()
        };

        let duplicate = write(
            &serde_json::json!({
                "version": 1,
                "connections": [sample("x"), sample("x")]
            })
            .to_string(),
        );
        assert!(
            duplicate.message.contains("重复的连接 id"),
            "{}",
            duplicate.message
        );

        let relative = write(
            r#"{"version":1,"connections":[
            {"id":"x","name":"A","kind":"sqlite","path":"relative.db","createdAt":1}]}"#,
        );
        assert!(relative.message.contains("不合法"), "{}", relative.message);
        assert_eq!(relative.code, ErrorCode::Config);
    }

    #[test]
    fn fields_are_validated() {
        let target = ConnectionTarget::Sqlite {
            path: DEMO.to_string(),
        };
        let check = |name: &str, color: Option<&str>| {
            check_common_fields(name, color, &target)
                .unwrap_err()
                .message
        };

        assert!(check("   ", None).contains("连接名称"));
        assert!(check(&"长".repeat(MAX_NAME_CHARS + 1), None).contains("最多"));
        assert!(check("Demo", Some("")).contains("颜色标签"));
        assert!(check("Demo", Some("red; drop")).contains("颜色标签"));
        assert!(check_common_fields("Demo", Some("blue-2"), &target).is_ok());
        assert!(check_common_fields("Demo", None, &target).is_ok());
    }

    #[test]
    fn sqlite_paths_must_be_absolute_and_non_empty() {
        assert_eq!(sqlite_path("").unwrap_err().code, ErrorCode::Validation);
        assert_eq!(sqlite_path("  ").unwrap_err().code, ErrorCode::Validation);
        assert_eq!(
            sqlite_path("data.db").unwrap_err().code,
            ErrorCode::Validation
        );
        assert_eq!(
            sqlite_path("~/x.db").unwrap_err().code,
            ErrorCode::Validation
        );
        assert_eq!(
            sqlite_path("/tmp/a\0.db").unwrap_err().code,
            ErrorCode::Validation
        );
        let path = std::env::temp_dir().join("我的 数据库.db");
        assert_eq!(sqlite_path(path.to_str().unwrap()).unwrap(), path);
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_require_a_drive_root_or_a_share() {
        for path in [
            r"C:\数据 库\订单.db",
            "D:/data/test.db",
            r"\\server\share\test.db",
        ] {
            assert_eq!(sqlite_path(path).unwrap(), PathBuf::from(path));
        }
        for path in [
            r"C:relative.db",
            r"\rooted.db",
            "/tmp/test.db",
            r"\\.\pipe\name",
            r"C:\temp\NUL.db",
            r"C:\temp\com1.db",
            r"C:\temp\data.db:stream",
            r"C:\temp\live.db.",
        ] {
            assert_eq!(sqlite_path(path).unwrap_err().code, ErrorCode::Validation);
        }
    }

    #[test]
    fn server_targets_flatten_into_the_config_with_their_kind() {
        let target = ConnectionTarget::Mysql(ServerTarget {
            host: "db.internal".to_string(),
            port: 3306,
            user: "app".to_string(),
            database: "shop".to_string(),
            ssl: SslSettings {
                mode: SslMode::Required,
                ca_file: None,
            },
            ssh: None,
        });
        let config = ConnectionConfig {
            id: "m1".to_string(),
            name: "商店库".to_string(),
            color: None,
            favorite: false,
            read_only: true,
            target: target.clone(),
            created_at: 1,
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains(r#""kind":"mysql""#), "{json}");
        assert!(json.contains(r#""host":"db.internal""#), "{json}");
        assert!(json.contains(r#""ssl":{"mode":"required"}"#), "{json}");
        assert!(!json.contains("password"), "密码不能出现在配置里：{json}");
        let parsed: ConnectionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, config);

        // 字段缺失、多出来的未知字段都不会被悄悄接受成另一种连接
        let bad = serde_json::from_str::<ConnectionConfig>(
            r#"{"id":"x","name":"A","kind":"postgres","host":"h","port":5432,"user":"u","createdAt":1}"#,
        )
        .unwrap();
        assert_eq!(
            bad.target,
            ConnectionTarget::Postgres(ServerTarget {
                host: "h".to_string(),
                port: 5432,
                user: "u".to_string(),
                database: String::new(),
                ssl: SslSettings::default(),
                ssh: None,
            })
        );
        assert!(serde_json::from_str::<ConnectionConfig>(
            r#"{"id":"x","name":"A","kind":"oracle","host":"h","createdAt":1}"#
        )
        .is_err());
    }

    #[test]
    fn each_kind_of_target_uses_only_its_own_secret_slots() {
        use super::super::secrets::SecretSlot;
        use crate::drivers::endpoint::{ServerTarget, SshHop};

        assert!(
            ConnectionTarget::Sqlite {
                path: "/tmp/a.db".to_string()
            }
            .used_slots()
            .is_empty(),
            "SQLite 没有任何凭据"
        );

        let server = |ssh: Option<SshHop>| {
            ConnectionTarget::Postgres(ServerTarget {
                host: "db".to_string(),
                port: 5432,
                user: "u".to_string(),
                database: String::new(),
                ssl: SslSettings::default(),
                ssh,
            })
        };
        assert_eq!(server(None).used_slots(), [SecretSlot::Password]);

        let hop = |auth: SshAuth| SshHop {
            host: "bastion".to_string(),
            port: 22,
            user: "deploy".to_string(),
            auth,
            host_key: "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8".to_string(),
            jump: None,
        };
        // 只有 SSH 服务器、密码认证
        assert_eq!(
            server(Some(hop(SshAuth::Password))).used_slots(),
            [SecretSlot::Password, SecretSlot::SshPassword]
        );
        // 经跳板机：跳板机用密码，最里层用私钥
        let mut chain = hop(SshAuth::PrivateKey {
            file: "/keys/id".to_string(),
        });
        chain.jump = Some(Box::new(hop(SshAuth::Password)));
        assert_eq!(
            server(Some(chain)).used_slots(),
            [
                SecretSlot::Password,
                SecretSlot::JumpPassword,
                SecretSlot::SshKeyPassphrase
            ]
        );
    }

    #[test]
    fn invalid_server_targets_are_rejected_at_save_and_load() {
        let mut target = ServerTarget {
            host: "db".to_string(),
            port: 5432,
            user: "u".to_string(),
            database: String::new(),
            ssl: SslSettings::default(),
            ssh: None,
        };
        assert!(
            check_common_fields("Demo", None, &ConnectionTarget::Postgres(target.clone())).is_ok()
        );
        target.port = 0;
        let err =
            check_common_fields("Demo", None, &ConnectionTarget::Postgres(target)).unwrap_err();
        assert!(err.message.contains("端口"), "{}", err.message);
    }

    #[test]
    fn the_target_is_flattened_into_the_config() {
        let json = serde_json::to_string(&sample("a")).unwrap();
        assert!(json.contains(r#""kind":"sqlite""#), "{json}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap()["path"],
            DEMO
        );
        assert!(json.contains(r#""createdAt":1700000000000"#), "{json}");
        let parsed: ConnectionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, sample("a"));
    }
}
