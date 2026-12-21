//! AI 助手的本地偏好：每条连接的"允许发送示例数据"开关。
//!
//! 存在数据目录的 `config/chat.json` 里，只有连接 id 和布尔值。开关**默认关闭**：文件里没有的连接
//! 一律当作关闭。文件读不懂（损坏、版本不认识）时同样全部当作关闭，并且不允许修改——
//! 宁可不发示例数据，也不在一份看不懂的文件上覆盖着写。
//!
//! 它只管 `get_sample_rows` 这一个工具：关着时模型要示例数据会被拒绝，请求里不会出现任何一行数据。
//! 模型自己用 `run_readonly_sql` 查出来的结果不归它管（那是用户让 AI 查的）。

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};

use super::super::config::write_atomically;
use crate::error::{AppError, ErrorCode};

const VERSION: u64 = 1;
/// 连接 id 最长这么多字符。
const MAX_ID_CHARS: usize = 64;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileContents {
    version: u64,
    /// 只有明确打开的连接才在这里（值恒为 true）。
    #[serde(default)]
    sample_data: BTreeMap<String, bool>,
}

/// 交给界面的偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    /// 这条连接允许 AI 看示例数据。
    pub sample_data: bool,
}

fn broken(err: impl std::fmt::Display) -> AppError {
    AppError::new(
        ErrorCode::Config,
        format!(
            "AI 助手的本地设置不可用（{err}）。对话、查询不受影响，只是「允许发送示例数据」的开关用不了，\
             并且一律按关闭处理；请检查应用数据目录里的 config/chat.json"
        ),
    )
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

pub struct PreferenceStore {
    path: PathBuf,
    /// 让"读文件 → 修改 → 写回"串行执行。
    write_lock: Mutex<()>,
}

fn lock(mutex: &Mutex<()>) -> Result<MutexGuard<'_, ()>, AppError> {
    // 锁被"毒化"说明上一次持有它的操作中途崩溃了，状态不可信，宁可报错也不继续
    mutex
        .lock()
        .map_err(|_| AppError::internal("内部状态异常，请重启应用"))
}

fn check_id(id: &str) -> Result<(), AppError> {
    let simple = !id.is_empty()
        && id.chars().count() <= MAX_ID_CHARS
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if simple {
        Ok(())
    } else {
        Err(invalid("连接的标识无效"))
    }
}

impl PreferenceStore {
    /// `path` 是 `config/chat.json`。
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            write_lock: Mutex::new(()),
        }
    }

    /// 读出整个文件。文件不存在当作全关；读不懂、版本不认识一律报错，不当成空的。
    fn load(&self) -> Result<FileContents, AppError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(FileContents {
                    version: VERSION,
                    sample_data: BTreeMap::new(),
                })
            }
            Err(err) => return Err(broken(format!("读不出 chat.json：{err}"))),
        };
        let contents: FileContents = serde_json::from_slice(&bytes)
            .map_err(|err| broken(format!("chat.json 不是合法的 JSON：{err}")))?;
        if contents.version != VERSION {
            return Err(broken(format!(
                "chat.json 的版本是 {}，本版本只认 {VERSION}",
                contents.version
            )));
        }
        for id in contents.sample_data.keys() {
            check_id(id).map_err(|_| broken("chat.json 里有认不出的连接标识"))?;
        }
        Ok(contents)
    }

    /// 一条连接的偏好。读不出来时示例数据按**关闭**算（fail-closed）。
    pub fn of(&self, connection_id: &str) -> Preferences {
        let on = self
            .load()
            .ok()
            .and_then(|contents| contents.sample_data.get(connection_id).copied())
            .unwrap_or(false);
        Preferences { sample_data: on }
    }

    /// 打开或关上某条连接的"允许发送示例数据"。
    pub fn set_sample_data(
        &self,
        connection_id: &str,
        enabled: bool,
    ) -> Result<Preferences, AppError> {
        check_id(connection_id)?;
        let _guard = lock(&self.write_lock)?;
        let mut contents = self.load()?;
        if enabled {
            contents.sample_data.insert(connection_id.to_string(), true);
        } else {
            contents.sample_data.remove(connection_id);
        }
        let json = serde_json::to_vec_pretty(&contents)
            .map_err(|err| AppError::internal(format!("设置序列化失败：{err}")))?;
        write_atomically(&self.path, &json, "AI 助手的设置")?;
        Ok(Preferences {
            sample_data: enabled,
        })
    }
}

/// 多个服务共用的一份。
pub type Shared = Arc<PreferenceStore>;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn store(dir: &Path) -> PreferenceStore {
        PreferenceStore::new(dir.join("config").join("chat.json"))
    }

    #[test]
    fn sample_data_is_off_until_someone_turns_it_on() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        // 文件还不存在：全关
        assert_eq!(store.of("c1"), Preferences { sample_data: false });

        // 打开一条连接：只有它在文件里，值是 true
        let saved = store.set_sample_data("c1", true).unwrap();
        assert_eq!(saved, Preferences { sample_data: true });
        assert!(store.of("c1").sample_data);
        assert!(!store.of("c2").sample_data, "别的连接不受影响");
        let text = std::fs::read_to_string(dir.path().join("config/chat.json")).unwrap();
        assert!(text.contains(r#""version": 1"#), "{text}");
        assert!(text.contains(r#""c1": true"#), "{text}");

        // 关掉：从文件里移除
        store.set_sample_data("c1", false).unwrap();
        assert!(!store.of("c1").sample_data);
        let text = std::fs::read_to_string(dir.path().join("config/chat.json")).unwrap();
        assert!(text.contains(r#""sampleData": {}"#), "{text}");
        assert!(
            !dir.path().join("config/chat.json.tmp").exists(),
            "不留临时文件"
        );
    }

    /// 文件坏了：读不出来就当作全关，也不许在它上面改。
    #[test]
    fn a_broken_file_means_off_and_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/chat.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let store = PreferenceStore::new(path.clone());
        for text in [
            "not json at all",
            r#"{"version": 9, "sampleData": {"c1": true}}"#,
            r#"{"version": 1, "sampleData": {"bad id!": true}}"#,
            r#"{"sampleData": {"c1": true}}"#,
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(!store.of("c1").sample_data, "{text}");
            let err = store.set_sample_data("c1", true).unwrap_err();
            assert_eq!(err.code, ErrorCode::Config, "{text}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                text,
                "坏文件原样留着，没有被覆盖"
            );
        }
    }

    #[test]
    fn connection_ids_are_checked_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        for id in [
            "",
            "a b",
            "a/b",
            "x".repeat(MAX_ID_CHARS + 1).as_str(),
            "有汉字",
        ] {
            let err = store.set_sample_data(id, true).unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{id:?}");
        }
        assert!(
            !dir.path().join("config").exists(),
            "不合法的输入连目录都没建"
        );
        // 值不是布尔：json 里只有 true / false 之外的写法读不回来
        let path = dir.path().join("config/chat.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"version": 1, "sampleData": {"c1": "yes"}}"#).unwrap();
        assert!(!store.of("c1").sample_data);
    }
}
