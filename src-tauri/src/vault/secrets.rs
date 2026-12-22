//! 凭据存取。密码只进系统钥匙串，不进 JSON、日志和错误信息。
//!
//! 上层只依赖 [`SecretStore`] 这个抽象：生产环境用 macOS 钥匙串或 Windows 凭据管理器，测试用进程内实现。

use serde::Deserialize;

use crate::{drivers::endpoint::Secrets, error::AppError};

pub trait SecretStore: Send + Sync {
    fn set(&self, account: &str, secret: &str) -> Result<(), AppError>;
    /// 没有存过时返回 `None`。
    fn get(&self, account: &str) -> Result<Option<String>, AppError>;
    fn delete(&self, account: &str) -> Result<(), AppError>;
}

/// 一条连接可能在钥匙串里存着的凭据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretSlot {
    /// 数据库密码。
    Password,
    SshPassword,
    SshKeyPassphrase,
    JumpPassword,
    JumpKeyPassphrase,
}

impl SecretSlot {
    pub const ALL: [SecretSlot; 5] = [
        SecretSlot::Password,
        SecretSlot::SshPassword,
        SecretSlot::SshKeyPassphrase,
        SecretSlot::JumpPassword,
        SecretSlot::JumpKeyPassphrase,
    ];

    /// 这项凭据在钥匙串里的账户名。带前缀，避免和别的条目撞名。
    pub fn account(self, connection_id: &str) -> String {
        let suffix = match self {
            SecretSlot::Password => String::new(),
            SecretSlot::SshPassword => ":ssh:password".to_string(),
            SecretSlot::SshKeyPassphrase => ":ssh:key".to_string(),
            SecretSlot::JumpPassword => ":jump:password".to_string(),
            SecretSlot::JumpKeyPassphrase => ":jump:key".to_string(),
        };
        format!("connection:{connection_id}{suffix}")
    }
}

/// 缺省 / null / 值 三态：serde 的 `Option` 分不清"字段没出现"和"显式为 null"，这里分开。
///
/// 没出现表示不改动已存的凭据，`null` 表示清除，字符串表示写入钥匙串。
pub(crate) mod optional_change {
    use serde::{Deserialize, Deserializer};

    /// 对任意可以反序列化的类型都适用（连接的凭据是字符串，渠道的请求头是一个映射）。
    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

/// 表单提交上来的凭据变更。每一项：缺省 = 不改动，`null` = 清除，字符串 = 写入。
///
/// 没有 `Debug`：凭据不进日志。
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionSecrets {
    #[serde(default, with = "optional_change")]
    pub password: Option<Option<String>>,
    #[serde(default, with = "optional_change")]
    pub ssh_password: Option<Option<String>>,
    #[serde(default, with = "optional_change")]
    pub ssh_key_passphrase: Option<Option<String>>,
    #[serde(default, with = "optional_change")]
    pub jump_password: Option<Option<String>>,
    #[serde(default, with = "optional_change")]
    pub jump_key_passphrase: Option<Option<String>>,
}

impl ConnectionSecrets {
    fn changes(&self) -> [(SecretSlot, &Option<Option<String>>); 5] {
        [
            (SecretSlot::Password, &self.password),
            (SecretSlot::SshPassword, &self.ssh_password),
            (SecretSlot::SshKeyPassphrase, &self.ssh_key_passphrase),
            (SecretSlot::JumpPassword, &self.jump_password),
            (SecretSlot::JumpKeyPassphrase, &self.jump_key_passphrase),
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.touched().next().is_none()
    }

    /// 这次会动到的凭据项。
    pub fn touched(&self) -> impl Iterator<Item = SecretSlot> + '_ {
        self.changes()
            .into_iter()
            .filter(|(_, change)| change.is_some())
            .map(|(slot, _)| slot)
    }

    /// 逐项写进钥匙串，返回实际动过的项（失败时调用方据此收回）。
    ///
    /// 空字符串当作"没有凭据"：表单里留空提交，不需要在钥匙串里存一个空密码。
    pub fn apply(
        &self,
        store: &dyn SecretStore,
        connection_id: &str,
    ) -> Result<Vec<SecretSlot>, AppError> {
        let mut touched = Vec::new();
        for (slot, change) in self.changes() {
            let Some(value) = change else { continue };
            let account = slot.account(connection_id);
            match value.as_deref().map(str::trim) {
                None | Some("") => store.delete(&account)?,
                Some(secret) => store.set(&account, secret)?,
            }
            touched.push(slot);
        }
        Ok(touched)
    }

    /// 按变更覆盖到已取出的凭据上：用于"测试连接"——没填的项沿用已保存的。
    pub fn overlay(&self, secrets: &mut Secrets) {
        for (slot, change) in self.changes() {
            if let Some(value) = change {
                let value = value
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string);
                match slot {
                    SecretSlot::Password => secrets.password = value,
                    SecretSlot::SshPassword => secrets.ssh_password = value,
                    SecretSlot::SshKeyPassphrase => secrets.ssh_key_passphrase = value,
                    SecretSlot::JumpPassword => secrets.jump_password = value,
                    SecretSlot::JumpKeyPassphrase => secrets.jump_key_passphrase = value,
                }
            }
        }
    }
}

/// 从钥匙串读出一条连接的全部凭据。
pub fn load_secrets(store: &dyn SecretStore, connection_id: &str) -> Result<Secrets, AppError> {
    let mut values: Vec<Option<String>> = Vec::with_capacity(SecretSlot::ALL.len());
    for slot in SecretSlot::ALL {
        values.push(store.get(&slot.account(connection_id))?);
    }
    let mut it = values.into_iter();
    Ok(Secrets {
        password: it.next().flatten(),
        ssh_password: it.next().flatten(),
        ssh_key_passphrase: it.next().flatten(),
        jump_password: it.next().flatten(),
        jump_key_passphrase: it.next().flatten(),
    })
}

/// 交给应用使用的实现。
pub fn system_secret_store() -> Box<dyn SecretStore> {
    #[cfg(any(target_os = "macos", windows))]
    {
        Box::new(keychain::KeychainSecrets::new("DBHarbor"))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Box::new(unsupported::UnsupportedSecrets)
    }
}

#[cfg(any(target_os = "macos", windows))]
mod keychain {
    use keyring::{Entry, Error};

    use super::SecretStore;
    use crate::error::{AppError, ErrorCode};

    /// 系统凭据库。同一个 service 下的条目按账户名区分。
    pub struct KeychainSecrets {
        service: String,
    }

    impl KeychainSecrets {
        pub fn new(service: impl Into<String>) -> Self {
            Self {
                service: service.into(),
            }
        }
    }

    fn failed(action: &str, err: Error) -> AppError {
        // keyring 的错误文本只含服务名、账户名和系统原因，不含密码本身
        AppError::new(
            ErrorCode::Keychain,
            format!("系统凭据库{action}失败：{err}"),
        )
    }

    impl SecretStore for KeychainSecrets {
        fn set(&self, account: &str, secret: &str) -> Result<(), AppError> {
            Entry::new(&self.service, account)
                .and_then(|entry| entry.set_password(secret))
                .map_err(|err| failed("写入", err))
        }

        fn get(&self, account: &str) -> Result<Option<String>, AppError> {
            match Entry::new(&self.service, account).and_then(|entry| entry.get_password()) {
                Ok(secret) => Ok(Some(secret)),
                Err(Error::NoEntry) => Ok(None),
                Err(err) => Err(failed("读取", err)),
            }
        }

        fn delete(&self, account: &str) -> Result<(), AppError> {
            match Entry::new(&self.service, account).and_then(|entry| entry.delete_credential()) {
                // 本来就没有，等于已经删掉
                Ok(()) | Err(Error::NoEntry) => Ok(()),
                Err(err) => Err(failed("删除", err)),
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod unsupported {
    //! 没有接入原生密钥库的平台：所有操作一律失败。
    //! 不悄悄把密码丢掉，也不降级存到别处。
    use super::SecretStore;
    use crate::error::{AppError, ErrorCode};

    pub struct UnsupportedSecrets;

    const MESSAGE: &str = "这个平台还没有接入系统密钥库，无法保存凭据";

    impl SecretStore for UnsupportedSecrets {
        fn set(&self, _: &str, _: &str) -> Result<(), AppError> {
            Err(AppError::new(ErrorCode::Keychain, MESSAGE))
        }

        fn get(&self, _: &str) -> Result<Option<String>, AppError> {
            Err(AppError::new(ErrorCode::Keychain, MESSAGE))
        }

        fn delete(&self, _: &str) -> Result<(), AppError> {
            Err(AppError::new(ErrorCode::Keychain, MESSAGE))
        }
    }
}

#[cfg(test)]
pub(crate) mod memory {
    //! 测试用的进程内实现。
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use super::SecretStore;
    use crate::error::AppError;

    #[derive(Clone, Default)]
    pub struct MemorySecrets {
        entries: Arc<Mutex<HashMap<String, String>>>,
    }

    impl MemorySecrets {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn stored(&self) -> HashMap<String, String> {
            self.entries.lock().unwrap().clone()
        }
    }

    impl SecretStore for MemorySecrets {
        fn set(&self, account: &str, secret: &str) -> Result<(), AppError> {
            self.entries
                .lock()
                .unwrap()
                .insert(account.to_string(), secret.to_string());
            Ok(())
        }

        fn get(&self, account: &str) -> Result<Option<String>, AppError> {
            Ok(self.entries.lock().unwrap().get(account).cloned())
        }

        fn delete(&self, account: &str) -> Result<(), AppError> {
            self.entries.lock().unwrap().remove(account);
            Ok(())
        }
    }

    /// 什么都写不进去的实现，用来验证"钥匙串失败时配置不保存"。
    pub struct FailingSecrets;

    impl SecretStore for FailingSecrets {
        fn set(&self, _: &str, _: &str) -> Result<(), AppError> {
            Err(AppError::new(
                crate::error::ErrorCode::Keychain,
                "模拟：钥匙串不可用",
            ))
        }

        fn get(&self, _: &str) -> Result<Option<String>, AppError> {
            Ok(None)
        }

        fn delete(&self, _: &str) -> Result<(), AppError> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;
    use crate::vault::secrets::memory::MemorySecrets;

    #[test]
    fn the_three_states_of_a_change_are_told_apart() {
        let changes: ConnectionSecrets =
            serde_json::from_str(r#"{"password":"新密码","sshPassword":null}"#).unwrap();
        assert_eq!(changes.password, Some(Some("新密码".to_string())));
        assert_eq!(changes.ssh_password, Some(None));
        assert_eq!(changes.ssh_key_passphrase, None);
        assert!(!changes.is_empty());
        assert!(ConnectionSecrets::default().is_empty());
    }

    #[test]
    fn changes_are_written_cleared_or_left_alone() {
        let secrets = MemorySecrets::new();
        let id = "conn-1";
        for slot in SecretSlot::ALL {
            secrets.set(&slot.account(id), "旧值").unwrap();
        }
        // P1 存的数据库密码账户名不变，其余几项各带自己的后缀
        assert_eq!(SecretSlot::Password.account(id), "connection:conn-1");
        assert_eq!(
            SecretSlot::SshPassword.account(id),
            "connection:conn-1:ssh:password"
        );

        let changes: ConnectionSecrets = serde_json::from_str(
            r#"{"password":"新密码","sshPassword":null,"jumpKeyPassphrase":"  "}"#,
        )
        .unwrap();
        let touched = changes.apply(&secrets, id).unwrap();
        assert_eq!(
            touched,
            [
                SecretSlot::Password,
                SecretSlot::SshPassword,
                SecretSlot::JumpKeyPassphrase
            ]
        );
        let stored = secrets.stored();
        assert_eq!(stored[&SecretSlot::Password.account(id)], "新密码");
        assert!(!stored.contains_key(&SecretSlot::SshPassword.account(id)));
        // 空白等于没有
        assert!(!stored.contains_key(&SecretSlot::JumpKeyPassphrase.account(id)));
        // 没提到的项原样保留
        assert_eq!(stored[&SecretSlot::SshKeyPassphrase.account(id)], "旧值");

        let loaded = load_secrets(&secrets, id).unwrap();
        assert_eq!(loaded.password.as_deref(), Some("新密码"));
        assert_eq!(loaded.ssh_password, None);
        assert_eq!(loaded.ssh_key_passphrase.as_deref(), Some("旧值"));
        assert_eq!(loaded.jump_password.as_deref(), Some("旧值"));
        assert!(!format!("{loaded:?}").contains("新密码"));
    }

    #[test]
    fn overlaying_a_change_onto_stored_secrets_keeps_untouched_fields() {
        let mut stored = Secrets {
            password: Some("旧".to_string()),
            ssh_password: Some("ssh".to_string()),
            ..Secrets::default()
        };
        let changes: ConnectionSecrets =
            serde_json::from_str(r#"{"password":"","sshKeyPassphrase":"k"}"#).unwrap();
        changes.overlay(&mut stored);
        assert_eq!(stored.password, None, "留空表示不带密码");
        assert_eq!(stored.ssh_password.as_deref(), Some("ssh"));
        assert_eq!(stored.ssh_key_passphrase.as_deref(), Some("k"));
    }
}

#[cfg(all(test, any(target_os = "macos", windows)))]
mod tests {
    //! 真实系统凭据库的往返测试。默认不跑（标记为 ignore），因为它会在用户的系统凭据库里创建条目。
    //! 需要时显式运行：`cargo test keychain -- --ignored`。
    //!
    //! 条目在创建它的同一个进程里读取，macOS 不会弹授权提示；
    //! 名字里带进程号和时间，避免和以前遗留的条目冲突。

    use super::*;

    #[test]
    #[ignore = "会写入真实的系统凭据库；需要时用 cargo test keychain -- --ignored 运行"]
    fn keychain_round_trip() {
        let store = keychain::KeychainSecrets::new("DBHarbor-test");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let account = format!("test:{}:{stamp}", std::process::id());

        assert_eq!(store.get(&account).unwrap(), None);
        store.set(&account, "第一版").unwrap();
        assert_eq!(store.get(&account).unwrap().as_deref(), Some("第一版"));
        store.set(&account, "第二版").unwrap();
        assert_eq!(store.get(&account).unwrap().as_deref(), Some("第二版"));
        store.delete(&account).unwrap();
        assert_eq!(store.get(&account).unwrap(), None);
        // 删除不存在的条目不算错误
        store.delete(&account).unwrap();
    }
}
