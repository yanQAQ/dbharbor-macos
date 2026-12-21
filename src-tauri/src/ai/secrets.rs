//! 渠道的密钥：API Key 与自定义请求头。只进系统钥匙串，不进 JSON、日志和错误信息。
//!
//! 自定义请求头整体当作密钥：网关的鉴权头（`api-key`、`x-auth-token` 之类）里装的往往就是密钥，
//! 所以它们和 API Key 一样存进钥匙串，配置文件里连名字都不留。
//!
//! 钥匙串里的账户名：`provider:<id>:key`、`provider:<id>:headers`（服务名仍是 `DBHarbor`），
//! 与连接的 `connection:<id>…` 互不相干。

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::{
    error::{AppError, ErrorCode},
    vault::{optional_change, SecretStore},
};

/// 一个渠道最多带多少个自定义请求头。
const MAX_HEADERS: usize = 32;
const MAX_HEADER_NAME: usize = 200;
const MAX_HEADER_VALUE: usize = 4_096;

/// 渠道在钥匙串里用到的两项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSlot {
    /// API Key。
    Key,
    /// 自定义请求头（JSON 文本）。
    Headers,
}

impl ProviderSlot {
    pub const ALL: [ProviderSlot; 2] = [ProviderSlot::Key, ProviderSlot::Headers];

    /// 这一项在钥匙串里的账户名。带前缀，避免和别的条目撞名。
    pub fn account(self, provider_id: &str) -> String {
        match self {
            ProviderSlot::Key => format!("provider:{provider_id}:key"),
            ProviderSlot::Headers => format!("provider:{provider_id}:headers"),
        }
    }
}

/// 表单提交上来的密钥变更。每一项：缺省 = 不改动，`null` = 清除，有值 = 写入钥匙串。
///
/// 自定义请求头按名字给：清单里有值的写入；值为 `null` 的沿用钥匙串里已存的同名请求头——已存的值
/// 不会回传给界面，没有这一条，用户编辑渠道时只要碰了清单、没重填的请求头就丢了。
/// 不在清单里的名字删除；整个清单是 `null` 表示全部清除。
///
/// 没有 `Debug`：密钥不进日志。
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSecrets {
    #[serde(default, with = "optional_change")]
    pub api_key: Option<Option<String>>,
    #[serde(default, with = "optional_change")]
    pub headers: Option<Option<BTreeMap<String, Option<String>>>>,
}

impl ProviderSecrets {
    pub fn is_empty(&self) -> bool {
        self.api_key.is_none() && self.headers.is_none()
    }

    /// 把表单里的变更覆盖到已取出的密钥上：用于"测试连接""拉取模型"——没填的项沿用已保存的。
    pub fn overlay(&self, resolved: &mut ResolvedSecrets) -> Result<(), AppError> {
        if let Some(change) = &self.api_key {
            resolved.api_key = clean_key(change.as_deref());
        }
        if let Some(change) = &self.headers {
            resolved.headers = match change {
                None => BTreeMap::new(),
                Some(changes) => resolve_headers(changes, &resolved.headers)?,
            };
        }
        Ok(())
    }

    /// 逐项写进钥匙串，返回实际动过的项（失败时调用方据此收回）。
    ///
    /// 先把每一项都校验一遍再动手：任何一项不合法，钥匙串里一个字节都不改。
    pub fn apply(
        &self,
        store: &dyn SecretStore,
        provider_id: &str,
    ) -> Result<Vec<ProviderSlot>, AppError> {
        if let Some(Some(key)) = &self.api_key {
            // 留空的密钥表示"清除"，不算校验失败
            if !key.trim().is_empty() {
                check_key(key.trim())?;
            }
        }
        // 沿用已存值的那些请求头，要先从钥匙串里读出来才知道是什么
        let stored = load_headers(store, provider_id)?;
        let headers = match &self.headers {
            Some(Some(changes)) => Some(resolve_headers(changes, &stored)?),
            _ => None,
        };
        if let Some(headers) = &headers {
            check_headers(headers)?;
        }
        let mut touched = Vec::new();
        let account = ProviderSlot::Key.account(provider_id);
        if let Some(change) = &self.api_key {
            match clean_key(change.as_deref()) {
                None => store.delete(&account)?,
                Some(key) => store.set(&account, &key)?,
            }
            touched.push(ProviderSlot::Key);
        }
        let account = ProviderSlot::Headers.account(provider_id);
        if self.headers.is_some() {
            match headers {
                // 空的请求头清单等于没有
                Some(headers) if !headers.is_empty() => {
                    let text = serde_json::to_string(&headers).map_err(|err| {
                        AppError::internal(format!("序列化自定义请求头失败：{err}"))
                    })?;
                    store.set(&account, &text)?
                }
                _ => store.delete(&account)?,
            }
            touched.push(ProviderSlot::Headers);
        }
        Ok(touched)
    }
}

/// 把表单里的请求头清单变成真正要存的：值留空的沿用已存的同名请求头。
///
/// 表单要沿用、钥匙串里却没有的，说明两边的清单对不上：报错，不悄悄把这个请求头丢掉。
fn resolve_headers(
    changes: &BTreeMap<String, Option<String>>,
    stored: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, AppError> {
    let mut headers = BTreeMap::new();
    for (name, value) in changes {
        let value = match value {
            Some(value) => value.clone(),
            None => stored.get(name).cloned().ok_or_else(|| {
                AppError::new(
                    ErrorCode::Validation,
                    format!(
                        "自定义请求头「{name}」要沿用已保存的值，但这个渠道还没有保存过它：请重新填写它的值"
                    ),
                )
            })?,
        };
        headers.insert(name.clone(), value);
    }
    Ok(headers)
}

/// 表单里留空、或者只有空白的 API Key 当作"没有"。
fn clean_key(key: Option<&str>) -> Option<String> {
    key.map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
}

/// API Key 要能原样放进 HTTP 请求头：可见的 ASCII 字符，中间不能有空格、换行或中文。
/// 各家的密钥都是这样一串；粘贴时带进来的换行已经在外层去掉了。
fn check_key(key: &str) -> Result<(), AppError> {
    const MAX_KEY_LEN: usize = 4_096;
    let simple = !key.trim().is_empty()
        && key.len() <= MAX_KEY_LEN
        && key.bytes().all(|b| (0x21..=0x7e).contains(&b));
    if simple {
        Ok(())
    } else {
        Err(AppError::new(
            ErrorCode::Validation,
            "API Key 只能由可见的 ASCII 字符组成，中间不能有空格或换行",
        ))
    }
}

/// 即将发出去的密钥也要过保存时的那套校验：测试连接、拉取模型用的是还没保存的表单，
/// 不合法的密钥一个字节都不发。
pub fn check_resolved(resolved: &ResolvedSecrets) -> Result<(), AppError> {
    if let Some(key) = &resolved.api_key {
        check_key(key)?;
    }
    check_headers(&resolved.headers)
}

/// 一条请求头的名字是不是合法的 HTTP token（RFC 9110 的 tchar）。
fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// 这些请求头由适配器自己设置（鉴权、版本、消息格式），覆盖它们只会把请求弄坏或者绕开密钥的保管。
const RESERVED_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "x-goog-api-key",
    "anthropic-version",
    "host",
    "content-type",
    "content-length",
    "content-encoding",
    "accept",
    "accept-encoding",
    "connection",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "expect",
    "proxy-connection",
];

/// 校验一组自定义请求头。值里不许有换行：否则一条请求头能被拆成两条（请求头注入）。
pub fn check_headers(headers: &BTreeMap<String, String>) -> Result<(), AppError> {
    if headers.len() > MAX_HEADERS {
        return Err(AppError::new(
            ErrorCode::Validation,
            format!("自定义请求头最多 {MAX_HEADERS} 个"),
        ));
    }
    for (name, value) in headers {
        let problem = if !is_token(name) || name.len() > MAX_HEADER_NAME {
            Some("请求头的名字只能用字母、数字和 - _ . 等符号")
        } else if RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
            Some("这个请求头由 DBHarbor 自己设置，不能覆盖；API Key 请填在专用的字段里")
        } else if value.len() > MAX_HEADER_VALUE {
            Some("请求头的值太长了")
        } else if value
            .bytes()
            .any(|b| !(b == b'\t' || (0x20..=0x7e).contains(&b)))
        {
            Some("请求头的值只能用可打印的 ASCII 字符，不能换行")
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(AppError::new(
                ErrorCode::Validation,
                format!("自定义请求头「{name}」不合法：{problem}"),
            ));
        }
    }
    Ok(())
}

/// 从钥匙串读出来的密钥，只在发请求的那一刻存在于内存里。
pub struct ResolvedSecrets {
    pub api_key: Option<String>,
    pub headers: BTreeMap<String, String>,
}

impl ResolvedSecrets {
    /// 发请求时真正带上的密钥值：API Key 和每一个请求头的值。它们都不许出现在任何出口的文字里。
    pub fn secret_values(&self) -> Vec<String> {
        let mut values: Vec<String> = self.headers.values().cloned().collect();
        values.extend(self.api_key.iter().cloned());
        values
    }
}

impl std::fmt::Debug for ResolvedSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 只报有哪些请求头，不报任何值
        f.debug_struct("ResolvedSecrets")
            .field("api_key", &self.api_key.as_deref().map(|_| "〈已隐藏〉"))
            .field("header_names", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// 从钥匙串读出一个渠道的全部密钥。
pub fn load(store: &dyn SecretStore, provider_id: &str) -> Result<ResolvedSecrets, AppError> {
    Ok(ResolvedSecrets {
        headers: load_headers(store, provider_id)?,
        api_key: store
            .get(&ProviderSlot::Key.account(provider_id))?
            .filter(|key| !key.trim().is_empty()),
    })
}

fn load_headers(
    store: &dyn SecretStore,
    provider_id: &str,
) -> Result<BTreeMap<String, String>, AppError> {
    match store.get(&ProviderSlot::Headers.account(provider_id))? {
        None => Ok(BTreeMap::new()),
        Some(text) => serde_json::from_str(&text).map_err(|err| {
            AppError::new(
                ErrorCode::Keychain,
                format!("渠道的自定义请求头读不出来，请在设置里重新填写（{err}）"),
            )
        }),
    }
}

/// 复制渠道时把两项密钥原样搬过去，返回实际搬了的项。
/// 只搬值、不解析（写入时已经校验过），副本不带走任何东西也不算错。
pub fn copy_for_duplicate(
    store: &dyn SecretStore,
    from: &str,
    to: &str,
) -> Result<Vec<ProviderSlot>, AppError> {
    let mut copied = Vec::new();
    for slot in ProviderSlot::ALL {
        if let Some(value) = store.get(&slot.account(from))? {
            store.set(&slot.account(to), &value)?;
            copied.push(slot);
        }
    }
    Ok(copied)
}

impl ProviderSecrets {
    /// 测试用：只改 API Key 的变更。
    #[cfg(test)]
    pub fn key(value: &str) -> Self {
        Self {
            api_key: Some(Some(value.to_string())),
            headers: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::MemorySecrets;

    fn stored(secrets: &MemorySecrets) -> BTreeMap<String, String> {
        secrets.stored().into_iter().collect()
    }

    #[test]
    fn the_three_states_of_a_change_are_told_apart() {
        let changes: ProviderSecrets =
            serde_json::from_str(r#"{"apiKey":"new-key-123","headers":null}"#).unwrap();
        assert_eq!(changes.api_key, Some(Some("new-key-123".to_string())));
        assert_eq!(changes.headers, Some(None));
        assert!(ProviderSecrets::default().is_empty());
        assert!(!changes.is_empty());

        let headers: ProviderSecrets =
            serde_json::from_str(r#"{"headers":{"X-Tenant":"t1","X-Trace":"a b","X-Keep":null}}"#)
                .unwrap();
        assert_eq!(
            headers.headers,
            Some(Some(BTreeMap::from([
                ("X-Tenant".to_string(), Some("t1".to_string())),
                ("X-Trace".to_string(), Some("a b".to_string())),
                ("X-Keep".to_string(), None),
            ])))
        );
        assert!(headers.api_key.is_none());
    }

    #[test]
    fn changes_are_written_cleared_or_left_alone_under_provider_accounts() {
        let secrets = MemorySecrets::new();
        let id = "prov-1";
        assert_eq!(ProviderSlot::Key.account(id), "provider:prov-1:key");
        assert_eq!(ProviderSlot::Headers.account(id), "provider:prov-1:headers");

        let changes: ProviderSecrets =
            serde_json::from_str(r#"{"apiKey":"  key-abc123 ","headers":{"X-Tenant":"t1"}}"#)
                .unwrap();
        let touched = changes.apply(&secrets, id).unwrap();
        assert_eq!(touched, [ProviderSlot::Key, ProviderSlot::Headers]);
        assert_eq!(
            stored(&secrets),
            BTreeMap::from([
                (
                    "provider:prov-1:headers".to_string(),
                    r#"{"X-Tenant":"t1"}"#.to_string()
                ),
                ("provider:prov-1:key".to_string(), "key-abc123".to_string()),
            ]),
            "API Key 去掉首尾空白后存进钥匙串"
        );

        // 没提到的项原样保留
        let rename: ProviderSecrets = serde_json::from_str(r#"{"apiKey":"second-key"}"#).unwrap();
        assert_eq!(rename.apply(&secrets, id).unwrap(), [ProviderSlot::Key]);
        assert_eq!(stored(&secrets).len(), 2);

        // 空白等于清除；空的请求头清单等于没有
        let clear_key: ProviderSecrets = serde_json::from_str(r#"{"apiKey":"   "}"#).unwrap();
        clear_key.apply(&secrets, id).unwrap();
        assert!(!stored(&secrets).contains_key("provider:prov-1:key"));
        let clear_headers: ProviderSecrets = serde_json::from_str(r#"{"headers":{}}"#).unwrap();
        clear_headers.apply(&secrets, id).unwrap();
        assert!(stored(&secrets).is_empty());

        // 清除本来就没有的项不算错误
        let none: ProviderSecrets =
            serde_json::from_str(r#"{"apiKey":null,"headers":null}"#).unwrap();
        assert_eq!(
            none.apply(&secrets, id).unwrap(),
            [ProviderSlot::Key, ProviderSlot::Headers]
        );
    }

    #[test]
    fn keys_must_fit_an_http_header() {
        let secrets = MemorySecrets::new();
        for bad in [
            "sk-live 中间有空格",
            "sk-live\nInjected: 1",
            "sk-live\t-injected",
            "密钥",
        ] {
            let err = ProviderSecrets::key(bad).apply(&secrets, "a").unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{bad:?}");
            assert!(err.message.contains("API Key"), "{bad:?} → {}", err.message);
            assert!(secrets.stored().is_empty(), "{bad:?}");
        }
        // 只有空白的密钥等于"清除"
        assert!(ProviderSecrets::key("   ").apply(&secrets, "b").unwrap() == [ProviderSlot::Key]);

        // 首尾的空白是粘贴时带进来的：去掉后照常保存
        ProviderSecrets::key("  sk-live-abc123\n")
            .apply(&secrets, "a")
            .unwrap();
        assert_eq!(
            load(&secrets, "a").unwrap().api_key.as_deref(),
            Some("sk-live-abc123")
        );
        assert!(check_key(&"k".repeat(4_097)).is_err());
        assert!(check_key(&"k".repeat(4_096)).is_ok());
    }

    #[test]
    fn load_and_overlay_follow_the_form_semantics() {
        let secrets = MemorySecrets::new();
        let id = "prov-1";
        ProviderSecrets::key("stored-key-001")
            .apply(&secrets, id)
            .unwrap();
        let with_headers: ProviderSecrets =
            serde_json::from_str(r#"{"headers":{"X-Tenant":"t1"}}"#).unwrap();
        with_headers.apply(&secrets, id).unwrap();

        let resolved = load(&secrets, id).unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some("stored-key-001"));
        assert_eq!(resolved.headers.len(), 1);
        // 调试输出里只有请求头的名字，没有任何值
        let debug = format!("{resolved:?}");
        assert!(
            !debug.contains("stored-key-001") && !debug.contains("t1"),
            "{debug}"
        );
        assert!(
            debug.contains("〈已隐藏〉") && debug.contains("X-Tenant"),
            "{debug}"
        );
        assert_eq!(resolved.headers["X-Tenant"], "t1");
        assert_eq!(resolved.secret_values(), ["t1", "stored-key-001"]);

        // 测试连接：没填的沿用已保存的，填了的用新值，留空的等于不带
        let mut form = load(&secrets, id).unwrap();
        let changes: ProviderSecrets =
            serde_json::from_str(r#"{"apiKey":"form-key-002"}"#).unwrap();
        changes.overlay(&mut form).unwrap();
        assert_eq!(form.api_key.as_deref(), Some("form-key-002"));
        assert_eq!(form.headers.len(), 1, "请求头没填，沿用已保存的");
        let blank: ProviderSecrets = serde_json::from_str(r#"{"apiKey":" "}"#).unwrap();
        blank.overlay(&mut form).unwrap();
        assert_eq!(form.api_key, None);
        let replace: ProviderSecrets = serde_json::from_str(r#"{"headers":null}"#).unwrap();
        replace.overlay(&mut form).unwrap();
        assert!(form.headers.is_empty());
    }

    #[test]
    fn a_header_left_blank_keeps_its_stored_value() {
        let secrets = MemorySecrets::new();
        let id = "prov-1";
        let first: ProviderSecrets =
            serde_json::from_str(r#"{"headers":{"X-Tenant":"t1","X-Other":"t2"}}"#).unwrap();
        first.apply(&secrets, id).unwrap();

        // 编辑渠道：X-Tenant 的值表单里没有（不会回传），留空表示沿用；X-New 是新加的；
        // 没再提到的 X-Other 删掉
        let edit: ProviderSecrets =
            serde_json::from_str(r#"{"headers":{"X-Tenant":null,"X-New":"n1"}}"#).unwrap();
        assert_eq!(edit.apply(&secrets, id).unwrap(), [ProviderSlot::Headers]);
        assert_eq!(
            load(&secrets, id).unwrap().headers,
            BTreeMap::from([
                ("X-New".to_string(), "n1".to_string()),
                ("X-Tenant".to_string(), "t1".to_string()),
            ])
        );

        // 沿用的是一个从没保存过的请求头：报错，钥匙串一个字节不动
        let orphan: ProviderSecrets =
            serde_json::from_str(r#"{"apiKey":"key-new","headers":{"X-Never":null}}"#).unwrap();
        let err = orphan.apply(&secrets, id).unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("X-Never"), "{}", err.message);
        assert!(load(&secrets, id).unwrap().api_key.is_none());

        // 测试连接用的是同一套规矩
        let mut form = load(&secrets, id).unwrap();
        let keep: ProviderSecrets =
            serde_json::from_str(r#"{"headers":{"X-Tenant":null}}"#).unwrap();
        keep.overlay(&mut form).unwrap();
        assert_eq!(
            form.headers,
            BTreeMap::from([("X-Tenant".to_string(), "t1".to_string())])
        );

        // 新建渠道时留空的请求头没有可沿用的值
        let mut fresh = ResolvedSecrets {
            api_key: None,
            headers: BTreeMap::new(),
        };
        assert_eq!(
            keep.overlay(&mut fresh).unwrap_err().code,
            ErrorCode::Validation
        );
    }

    #[test]
    fn an_invalid_header_leaves_the_keychain_untouched() {
        let secrets = MemorySecrets::new();
        let id = "prov-1";
        for (headers, needle) in [
            (r#"{"X Bad":"v"}"#, "名字"),
            (r#"{"X-Lf":"a\r\nInjected: 1"}"#, "换行"),
            (r#"{"X-Nul":"a\u0000b"}"#, "ASCII"),
            (r#"{"X-NonAscii":"值"}"#, "ASCII"),
            (r#"{"Authorization":"Bearer x"}"#, "不能覆盖"),
            (r#"{"authorization":"Bearer x"}"#, "不能覆盖"),
            (r#"{"X-Api-Key":"k"}"#, "不能覆盖"),
            (r#"{"Content-Length":"1"}"#, "不能覆盖"),
            (r#"{"Host":"evil"}"#, "不能覆盖"),
            (r#"{"/bad":"v"}"#, "名字"),
            (r#"{"":""}"#, "名字"),
        ] {
            let changes: ProviderSecrets =
                serde_json::from_str(&format!(r#"{{"apiKey":"key-abc","headers":{headers}}}"#))
                    .unwrap();
            let err = changes.apply(&secrets, id).unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{headers}");
            assert!(err.message.contains(needle), "{headers} → {}", err.message);
            // 请求头不合法时，同一份表单里的 API Key 也不写：不留半截状态
            assert!(secrets.stored().is_empty(), "{headers}");
            // 报错里不回显请求头的值
            assert!(
                !err.message.contains("Injected") && !err.message.contains("Bearer"),
                "{}",
                err.message
            );
        }

        // 由适配器自己设置的请求头，一个都不许覆盖，不管大小写怎么写
        for name in RESERVED_HEADERS {
            for spelled in [
                (*name).to_string(),
                name.to_ascii_uppercase(),
                format!("{}{}", name[..1].to_ascii_uppercase(), &name[1..]),
            ] {
                let changes: ProviderSecrets = serde_json::from_str(&format!(
                    r#"{{"apiKey":"key-abc","headers":{}}}"#,
                    serde_json::json!({ spelled.clone(): "x" })
                ))
                .unwrap();
                let err = changes.apply(&secrets, id).unwrap_err();
                assert_eq!(err.code, ErrorCode::Validation, "{spelled}");
                assert!(
                    err.message.contains("不能覆盖"),
                    "{spelled} → {}",
                    err.message
                );
                assert!(secrets.stored().is_empty(), "{spelled}");
            }
        }

        let too_many: BTreeMap<String, String> = (0..MAX_HEADERS + 1)
            .map(|i| (format!("X-{i}"), "v".to_string()))
            .collect();
        assert!(check_headers(&too_many)
            .unwrap_err()
            .message
            .contains("最多"));
        let long_name = format!("X-{}", "a".repeat(MAX_HEADER_NAME));
        assert!(check_headers(&BTreeMap::from([(long_name, "v".to_string())])).is_err());
        let long_value = "v".repeat(MAX_HEADER_VALUE + 1);
        assert!(
            check_headers(&BTreeMap::from([("X-Ok".to_string(), long_value)]))
                .unwrap_err()
                .message
                .contains("太长")
        );

        // 正常的请求头都收：大小写、数字、符号，带制表符的值
        let fine: ProviderSecrets = serde_json::from_str(
            r#"{"headers":{"X-Tenant":"t1","traceparent":"00-abc-def-01","x_custom":"a\tb"}}"#,
        )
        .unwrap();
        assert_eq!(fine.apply(&secrets, id).unwrap(), [ProviderSlot::Headers]);
        assert_eq!(load(&secrets, id).unwrap().headers.len(), 3);
    }

    #[test]
    fn duplicating_copies_both_slots_and_skips_absent_ones() {
        let secrets = MemorySecrets::new();
        ProviderSecrets::key("key-abc")
            .apply(&secrets, "a")
            .unwrap();
        assert_eq!(
            copy_for_duplicate(&secrets, "a", "b").unwrap(),
            [ProviderSlot::Key]
        );
        assert_eq!(
            load(&secrets, "b").unwrap().api_key.as_deref(),
            Some("key-abc")
        );
        assert!(load(&secrets, "b").unwrap().headers.is_empty());

        let headers: ProviderSecrets =
            serde_json::from_str(r#"{"headers":{"X-Tenant":"t1"}}"#).unwrap();
        headers.apply(&secrets, "a").unwrap();
        assert_eq!(
            copy_for_duplicate(&secrets, "a", "c").unwrap(),
            [ProviderSlot::Key, ProviderSlot::Headers]
        );
        assert_eq!(
            load(&secrets, "c")
                .unwrap()
                .headers
                .into_keys()
                .collect::<Vec<_>>(),
            ["X-Tenant"]
        );
        // 什么都没存过的渠道：什么都不复制
        assert!(copy_for_duplicate(&secrets, "none", "d")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_corrupted_headers_entry_is_reported_not_guessed() {
        let secrets = MemorySecrets::new();
        secrets
            .set(&ProviderSlot::Headers.account("a"), "{这不是 JSON")
            .unwrap();
        let err = load(&secrets, "a").unwrap_err();
        assert_eq!(err.code, ErrorCode::Keychain);
        assert!(err.message.contains("自定义请求头"), "{}", err.message);
    }
}
