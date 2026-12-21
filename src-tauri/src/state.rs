use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    ai::{
        chat::{history::ChatHistory, PreferenceStore},
        ChatService, ProviderService,
    },
    editor::EditorStore,
    error::AppError,
    safety::SafetyService,
    vault::{system_secret_store, ConnectionService, SettingsService},
};

/// 全局应用状态。command 层通过 `State<'_, AppState>` 拿到它。
///
/// 可以廉价克隆（内部是 Arc）。连接服务被安全闸门持有：闸门按连接取会话、读阈值，
/// 所以这里是 `Arc`——全应用只有这一份会话登记，不会出现第二套。
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

/// 改数据目录的环境变量。只在调试构建里生效（见 [`resolve_data_dir`]）。
pub const DATA_DIR_ENV: &str = "DBHARBOR_DATA_DIR";

/// 应用实际使用的数据目录。
///
/// 调试构建里（`pnpm tauri dev`、`cargo test`）先看环境变量 [`DATA_DIR_ENV`]：给自动化冒烟用，
/// 让它在一次性的目录里跑，不碰用户真正的数据目录（里面可能有用户录入的渠道）。给的必须是绝对路径。
/// 正式构建不认这个变量：数据目录只由系统按应用的标识决定。
pub fn resolve_data_dir<E: std::fmt::Display>(
    system_dir: Result<PathBuf, E>,
    override_dir: Option<OsString>,
) -> Result<PathBuf, AppError> {
    let system =
        || system_dir.map_err(|err| AppError::internal(format!("无法确定应用数据目录: {err}")));
    #[cfg(not(debug_assertions))]
    {
        let _ = override_dir;
        system()
    }
    #[cfg(debug_assertions)]
    {
        match override_dir {
            Some(given) if !given.is_empty() => {
                let path = PathBuf::from(given);
                if !path.is_absolute() {
                    return Err(AppError::new(
                        crate::error::ErrorCode::Validation,
                        format!("{DATA_DIR_ENV} 必须是绝对路径"),
                    ));
                }
                std::fs::create_dir_all(&path)?;
                Ok(path)
            }
            _ => system(),
        }
    }
}

struct Inner {
    jobs: crate::jobs::Jobs,
    started_at: Instant,
    data_dir: PathBuf,
    connections: Arc<ConnectionService>,
    settings: Arc<SettingsService>,
    /// 闸门被对话服务共用（AI 的写提议也经它）：这里是 `Arc`，全应用只有这一份闸门。
    safety: Arc<SafetyService>,
    /// 打不开也不妨碍启动：编辑器照常可用，只是历史、草稿和收藏不可用（见 `editor::store`）。
    editor: Result<Arc<EditorStore>, Arc<AppError>>,
    ai: Arc<ProviderService>,
    /// AI 对话：工具循环、与闸门的联动、对话历史。历史打不开时对话照常可用，只是存不下来。
    chat: Arc<ChatService>,
}

impl AppState {
    /// `data_dir` 是应用的数据目录：连接配置与安全阈值在它下面的 `config/`，
    /// 审计库是 `harbor.db`，整表快照在 `snapshots/`。
    ///
    /// 审计库打不开也不妨碍启动：读数据的命令照常可用，写操作由闸门如实拒绝。
    /// `editor.db` / `chat.db` 打不开同样不妨碍启动，只是查询历史、草稿、收藏和对话历史不可用。
    pub fn new(data_dir: PathBuf) -> Self {
        let config_dir = data_dir.join("config");
        let settings = Arc::new(SettingsService::new(config_dir.clone()));
        let connections = Arc::new(ConnectionService::new(
            config_dir.clone(),
            system_secret_store(),
            Arc::clone(&settings),
        ));
        let safety = Arc::new(SafetyService::new(
            Arc::clone(&connections),
            Arc::clone(&settings),
            &data_dir,
        ));
        let editor = EditorStore::open(&data_dir.join("editor.db"))
            .map(Arc::new)
            .map_err(Arc::new);
        let ai = Arc::new(ProviderService::new(
            config_dir.clone(),
            Arc::from(system_secret_store()),
        ));
        let chat_history = ChatHistory::open(&data_dir.join("chat.db"))
            .map(Arc::new)
            .map_err(Arc::new);
        let chat = Arc::new(ChatService::new(
            Arc::clone(&connections),
            Arc::clone(&settings),
            Arc::clone(&safety),
            Arc::clone(&ai),
            chat_history,
            Arc::new(PreferenceStore::new(config_dir.join("chat.json"))),
        ));
        Self {
            inner: Arc::new(Inner {
                jobs: Default::default(),
                started_at: Instant::now(),
                data_dir,
                connections,
                settings,
                safety,
                editor,
                ai,
                chat,
            }),
        }
    }

    pub fn jobs(&self) -> &crate::jobs::Jobs {
        &self.inner.jobs
    }

    pub fn uptime(&self) -> Duration {
        self.inner.started_at.elapsed()
    }

    /// 实际在用的数据目录（调试构建里可能是环境变量指定的那个）。状态栏显示的就是它。
    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    pub fn connections(&self) -> &ConnectionService {
        &self.inner.connections
    }

    pub fn settings(&self) -> &SettingsService {
        &self.inner.settings
    }

    /// 安全闸门：所有写操作唯一的入口。
    pub fn safety(&self) -> &SafetyService {
        &self.inner.safety
    }

    /// AI 对话：工具循环、与闸门的联动、对话历史。
    pub fn chat(&self) -> &ChatService {
        &self.inner.chat
    }

    /// AI 渠道服务：渠道配置、密钥，以及发往渠道的请求。
    pub fn ai(&self) -> &ProviderService {
        &self.inner.ai
    }

    /// SQL 编辑器的本地存储。打不开时每次都如实报错。
    pub fn editor(&self) -> Result<&Arc<EditorStore>, AppError> {
        match &self.inner.editor {
            Ok(store) => Ok(store),
            Err(err) => Err(AppError::new(err.code, err.message.clone())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    const SYSTEM: &str = "/系统给的数据目录";

    /// 系统算出来的数据目录。错误类型写死：留成推断的话求解器会在 `E: Display` 上打转。
    fn system() -> Result<PathBuf, std::io::Error> {
        Ok(PathBuf::from(SYSTEM))
    }

    #[test]
    fn without_the_variable_the_system_directory_is_used() {
        let dir = resolve_data_dir(system(), None).unwrap();
        assert_eq!(dir, PathBuf::from(SYSTEM));
        // 设了但是空的：按没设处理
        let dir = resolve_data_dir(system(), Some(OsString::new())).unwrap();
        assert_eq!(dir, PathBuf::from(SYSTEM));
    }

    #[test]
    fn a_system_directory_that_cannot_be_determined_is_an_error() {
        let err = resolve_data_dir(Err(std::io::Error::other("应用没有标识")), None).unwrap_err();
        assert_eq!(err.code, ErrorCode::Internal);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn the_variable_must_name_an_absolute_path_and_the_directory_is_created() {
        let work = tempfile::tempdir().unwrap();
        let given = work.path().join("一次性的数据目录");
        let dir = resolve_data_dir(system(), Some(given.clone().into_os_string())).unwrap();
        assert_eq!(dir, given);
        assert!(given.is_dir(), "目录不存在时由应用建出来");
        let err =
            resolve_data_dir(system(), Some(OsString::from("相对路径/数据目录"))).unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
    }
}
