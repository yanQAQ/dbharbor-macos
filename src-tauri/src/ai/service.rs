//! 渠道服务：配置的增删改复制与默认渠道，以及建立在配置和密钥之上的联网操作
//! （测试连接、拉取模型列表、对话请求）。
//!
//! 密钥只经 [`super::secrets`] 进出钥匙串；交给界面的一律是 [`ProviderView`]——
//! 里面只有"有没有密钥""存了哪些请求头"这样的标志，没有密钥本身。
//!
//! 一次对话请求（[`ProviderService::chat`]）发出去之前过三道闸：请求本身合法（[`validate_request`]）、
//! 内容放得进上下文预算（[`super::budget`]）、今天的用量预算还够（[`super::usage`]，先落账再发）。

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    budget,
    config::{ConfigFile, ProviderConfig, ProviderInput, ProviderSettings, ProvidersFile},
    http::{endpoint_missing, Http},
    protocol::{
        adapter_for, relay, validate_request, AssistantOutput, ChatRequest, EventSink, Usage,
    },
    secrets::{self, check_resolved, ProviderSecrets, ProviderSlot, ResolvedSecrets},
    usage::{self, DayUsage, Ledger, Limits, Prices},
};
use crate::{
    error::{AppError, ErrorCode},
    vault::SecretStore,
};

/// 测试连接的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestReport {
    pub latency_ms: u64,
    /// 渠道列出了多少个模型；列不出来时为空。
    pub model_count: Option<usize>,
    /// 配置的模型在不在渠道的列表里；没法确认时为空。
    pub model_found: Option<bool>,
    /// 列表里靠前的几个模型名，给界面挑。
    pub sample: Vec<String>,
    /// 没法确认模型时的说明。
    pub note: Option<String>,
}

/// 配置的模型名算不算在渠道的列表里。
///
/// 先按原样比，再不分大小写比。带标签的名字（`llama3:8b`）还认它的完整标签：Ollama 列出的是
/// `llama3:8b-instruct-q4_K_M` 这样的全名，填短标签时它会自己挑一个最接近的。
/// 这条规矩只给带标签的名字——`gpt-4o` 和 `gpt-4o-mini` 是两个不同的模型，不能这么认。
fn model_is_listed(model: &str, models: &[String]) -> bool {
    models.iter().any(|listed| {
        listed == model
            || listed.eq_ignore_ascii_case(model)
            || (model.contains(':')
                && listed
                    .strip_prefix(model)
                    .is_some_and(|rest| rest.starts_with('-')))
    })
}

/// 交给界面的渠道：全部设置项，外加几个只读的标志。密钥本身永远不在这里。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderView {
    #[serde(flatten)]
    pub config: ProviderConfig,
    pub is_default: bool,
    pub has_api_key: bool,
    /// 存了哪些自定义请求头（只有名字）。
    pub header_names: Vec<String>,
}

/// 一次对话请求里上下文预算的执行情况。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextReport {
    /// 实际发出去的输入大约多少 tokens（裁剪之后，含工具定义）。
    pub estimated_input_tokens: u64,
    /// 可以用来装输入的 tokens（上下文窗口减去输出上限和余量）。
    pub available_tokens: u64,
    /// 放不下而被裁掉的轮数、消息数。界面据此告诉用户"较早的对话没有带上"。
    pub dropped_turns: usize,
    pub dropped_messages: usize,
}

/// 一次对话请求的结局：回复本身，加上这一次的账。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatOutcome {
    pub output: AssistantOutput,
    pub context: ContextReport,
    /// 这个渠道今天的用量（结账之后的数）。账本写不进去时为空。
    pub usage: Option<DayUsage>,
    /// 回答已经拿到、但有事情要告诉用户（比如用量没能记进账本）。
    pub warning: Option<String>,
}

/// 某个渠道的用量，给设置页看。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageReport {
    /// 今天的一定有：还没用过就是 0。
    pub today: DayUsage,
    /// 最近几天里有记录的日子（含今天），按日期从旧到新。
    pub recent: Vec<DayUsage>,
}

pub struct ProviderService {
    config: ConfigFile,
    secrets: Arc<dyn SecretStore>,
    /// 让"读文件 → 修改 → 写回"串行执行，避免两次并发保存互相覆盖。
    write_lock: Mutex<()>,
    /// 用量账本，与渠道配置放在同一个目录。
    usage: Ledger,
}

pub(super) fn lock(mutex: &Mutex<()>) -> Result<MutexGuard<'_, ()>, AppError> {
    // 锁被"毒化"说明上一次持有它的操作中途崩溃了，状态不可信，宁可报错也不继续
    mutex
        .lock()
        .map_err(|_| AppError::internal("内部状态异常，请重启应用"))
}

fn not_found(id: &str) -> AppError {
    AppError::new(ErrorCode::NotFound, format!("找不到渠道「{id}」"))
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 复制出来的渠道叫"原名 副本"；原名太长时先截断，保证总长不超限。
fn copy_name(name: &str) -> String {
    const LIMIT: usize = 100;
    const SUFFIX: &str = " 副本";
    let budget = LIMIT.saturating_sub(SUFFIX.chars().count());
    let base: String = name.chars().take(budget).collect();
    format!("{base}{SUFFIX}")
}

impl ProviderService {
    /// `config_dir` 是存放 `providers.json` 的目录（与 `connections.json` 同级），不存在时会自动创建。
    /// 用量账本 `ai-usage.json` 也放在这里。
    pub fn new(config_dir: impl Into<PathBuf>, secrets: Arc<dyn SecretStore>) -> Self {
        let config_dir = config_dir.into();
        Self {
            config: ConfigFile::new(config_dir.join("providers.json")),
            secrets,
            write_lock: Mutex::new(()),
            usage: Ledger::new(config_dir.join("ai-usage.json")),
        }
    }

    /// 全部渠道，连同"有没有密钥"的标志。
    pub fn list(&self) -> Result<Vec<ProviderView>, AppError> {
        let file = self.config.load()?;
        self.views(&file)
    }

    fn views(&self, file: &ProvidersFile) -> Result<Vec<ProviderView>, AppError> {
        file.providers
            .iter()
            .map(|provider| self.view(provider, file))
            .collect()
    }

    fn view(
        &self,
        provider: &ProviderConfig,
        file: &ProvidersFile,
    ) -> Result<ProviderView, AppError> {
        let stored = secrets::load(self.secrets.as_ref(), &provider.id)?;
        Ok(ProviderView {
            config: provider.clone(),
            is_default: file.default_provider_id.as_deref() == Some(provider.id.as_str()),
            has_api_key: stored.api_key.is_some(),
            header_names: stored.headers.into_keys().collect(),
        })
    }

    /// 按 id 取一个渠道的配置。
    pub fn get(&self, id: &str) -> Result<ProviderConfig, AppError> {
        self.config
            .load()?
            .providers
            .into_iter()
            .find(|provider| provider.id == id)
            .ok_or_else(|| not_found(id))
    }

    /// 测试连接：按表单里的内容去渠道列一次模型。不保存任何东西、不花 token。
    ///
    /// 能分清四种结局：连不上（网络、超时、证书）、密钥不对（鉴权失败）、地址或协议不对、
    /// 模型不在渠道的列表里。渠道没有模型列表接口时连接仍然算通，但没法确认模型——如实说出来。
    pub async fn test(
        &self,
        input: &ProviderInput,
        secrets: Option<&ProviderSecrets>,
    ) -> Result<TestReport, AppError> {
        let (settings, resolved) = self.resolve(input, secrets)?;
        let http = Http::new(&settings, &resolved)?;
        let started = Instant::now();
        let listed = adapter_for(settings.protocol).list_models(&http).await;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let unknown = |note: String| TestReport {
            latency_ms,
            model_count: None,
            model_found: None,
            sample: Vec::new(),
            note: Some(note),
        };
        let models = match listed {
            Ok(models) => models,
            // 这个地址上没有模型列表接口：连接是通的，但密钥和模型都没法确认——如实说，
            // 并提醒这也可能是地址少了一截
            Err(err) if endpoint_missing(&err).is_some() => {
                let status = endpoint_missing(&err).unwrap_or_default();
                return Ok(unknown(format!(
                    "渠道没有提供模型列表接口（HTTP {status}）：连接是通的，但没法确认密钥是否有效、\
                     模型「{}」是否存在。如果对话时也报 HTTP {status}，多半是 Base URL 少了一段\
                     （比如 /v1），或者协议类型选错了",
                    settings.model
                )));
            }
            Err(err) => return Err(err),
        };
        if models.is_empty() {
            return Ok(unknown(format!(
                "渠道列出的模型是空的：连接是通的，但没法确认模型「{}」是否存在",
                settings.model
            )));
        }
        let sample: Vec<String> = models.iter().take(5).cloned().collect();
        if !model_is_listed(&settings.model, &models) {
            return Err(AppError::with_details(
                ErrorCode::ProviderModel,
                format!(
                    "模型「{}」不在这个渠道的模型列表里（共 {} 个模型，例如 {}）。\
                     请点「拉取模型列表」挑一个，或者核对模型名",
                    settings.model,
                    models.len(),
                    sample.join("、")
                ),
                serde_json::json!({ "modelCount": models.len(), "sample": sample }),
            ));
        }
        Ok(TestReport {
            latency_ms,
            model_count: Some(models.len()),
            model_found: Some(true),
            sample,
            note: None,
        })
    }

    /// 拉取渠道的模型列表（给表单挑模型用）。同样不保存任何东西、不花 token。
    pub async fn models(
        &self,
        input: &ProviderInput,
        secrets: Option<&ProviderSecrets>,
    ) -> Result<Vec<String>, AppError> {
        let (settings, resolved) = self.resolve(input, secrets)?;
        let http = Http::new(&settings, &resolved)?;
        adapter_for(settings.protocol).list_models(&http).await
    }

    /// 一份（可能还没保存的）表单加上它的密钥，整理成可以直接发请求的样子。
    /// 编辑已有渠道时，表单里没填的密钥沿用系统凭据库里已保存的。
    fn resolve(
        &self,
        input: &ProviderInput,
        secrets: Option<&ProviderSecrets>,
    ) -> Result<(ProviderSettings, ResolvedSecrets), AppError> {
        let settings = input.settings.cleaned()?;
        let mut resolved = match input.id.as_deref() {
            Some(id) => {
                self.get(id)?;
                secrets::load(self.secrets.as_ref(), id)?
            }
            None => ResolvedSecrets {
                api_key: None,
                headers: BTreeMap::new(),
            },
        };
        if let Some(changes) = secrets {
            changes.overlay(&mut resolved)?;
        }
        // 表单里现填的密钥还没经过保存那一步的校验：发请求之前同样要过一遍，不合法的一个字节都不发
        check_resolved(&resolved)?;
        Ok((settings, resolved))
    }

    /// 发起一次对话请求：每一步事件交给 `sink`，返回完整的回复和这一次的账。
    /// 只用保存过的渠道（按 id 取配置和系统凭据库里的密钥）。
    ///
    /// 发出去之前过三道闸：请求本身合法；历史放不进上下文预算时从最旧的一轮起整轮裁掉；
    /// 今天的用量预算不够就不发——够的话先把最坏情况记进账本，再发。
    ///
    /// 请求结束（不管成败）都按实际用量结账：渠道报了用量就用它；没报、或者回答到一半断了，
    /// 按已经产生的内容估算；一开始就被拒、什么都没产生的请求不花钱。
    pub async fn chat(
        &self,
        provider_id: &str,
        request: &ChatRequest,
        sink: EventSink<'_>,
    ) -> Result<ChatOutcome, AppError> {
        validate_request(request)?;
        let settings = self.get(provider_id)?.settings;
        let resolved = secrets::load(self.secrets.as_ref(), provider_id)?;
        check_resolved(&resolved)?;
        let http = Http::new(&settings, &resolved)?;

        // 上下文预算：放不下就整轮整轮地裁
        let budget = budget::budget(settings.context_window, settings.max_output_tokens)?;
        let fitted = budget::fit(request, &budget)?;
        let sent = ChatRequest {
            messages: fitted.messages,
            tools: request.tools.clone(),
        };
        let context = ContextReport {
            estimated_input_tokens: fitted.estimated,
            available_tokens: budget.available,
            dropped_turns: fitted.dropped_turns,
            dropped_messages: fitted.dropped_messages,
        };

        // 每日预算：先落账，再发
        let reservation = self.usage.reserve(
            &settings.name,
            provider_id,
            fitted.estimated,
            settings.max_output_tokens,
            Prices::of(&settings),
            Limits::of(&settings),
        )?;

        let mut output = AssistantOutput::default();
        let result = relay(
            adapter_for(settings.protocol),
            &http,
            &settings,
            &sent,
            reservation.max_output(),
            &mut output,
            sink,
        )
        .await;

        // 结账：预留换成实际用量
        let produced = !output.text.is_empty()
            || !output.reasoning.is_empty()
            || !output.tool_calls.is_empty();
        let actual = match (result.is_ok(), output.usage) {
            (_, Some(reported)) => reported,
            (succeeded, None) if produced || succeeded => Usage {
                input_tokens: fitted.estimated,
                output_tokens: usage::estimated_output(&output),
                ..Usage::default()
            },
            (_, None) => Usage::default(),
        };
        let (usage, warning) = match self.usage.settle(reservation, actual) {
            Ok(today) => (Some(today), None),
            Err(err) => (
                None,
                Some(format!(
                    "用量没能记进账本（{}）：这一次按最坏情况留在今天的账上，明天不受影响",
                    err.message
                )),
            ),
        };
        result?;
        Ok(ChatOutcome {
            output,
            context,
            usage,
            warning,
        })
    }

    /// 某个渠道最近 `days` 天（含今天）的用量，给设置页看。账本读不出来时如实报错。
    pub fn usage(&self, provider_id: &str, days: u32) -> Result<UsageReport, AppError> {
        let limits = Limits::of(&self.get(provider_id)?.settings);
        Ok(UsageReport {
            today: self.usage.today(provider_id, limits)?,
            recent: self.usage.history(provider_id, days, limits)?,
        })
    }

    /// 新建或更新渠道。第一个渠道自动成为默认渠道。
    ///
    /// `secrets` 里的每一项：缺省表示不改动已存的密钥，`null` 表示清除，有值表示写入钥匙串。
    /// 密钥先落地再写配置：钥匙串写不进去就不保存，避免出现"有渠道却没有密钥"的半截状态；
    /// 配置写失败时把刚改过的密钥恢复原样。
    pub fn save(
        &self,
        input: ProviderInput,
        secrets: Option<ProviderSecrets>,
    ) -> Result<ProviderView, AppError> {
        // 校验在动任何东西之前：不合法的表单连钥匙串都不碰
        let settings = input.settings.cleaned()?;
        let secrets = secrets.filter(|changes| !changes.is_empty());

        let _guard = lock(&self.write_lock)?;
        let mut file = self.config.load()?;
        let existing = match input.id.as_deref() {
            Some(id) => Some(
                file.providers
                    .iter_mut()
                    .find(|provider| provider.id == id)
                    .ok_or_else(|| not_found(id))?,
            ),
            None => None,
        };
        let provider = match existing {
            Some(existing) => {
                existing.settings = settings;
                existing.clone()
            }
            None => {
                let provider = ProviderConfig {
                    id: Uuid::new_v4().to_string(),
                    created_at: now_millis(),
                    settings,
                };
                file.providers.push(provider.clone());
                provider
            }
        };
        // 还没有默认渠道时，第一个保存的渠道就是默认的
        if file.default_provider_id.is_none() {
            file.default_provider_id = Some(provider.id.clone());
        }

        // 记下原值，配置写不回去时好恢复
        let touched = match &secrets {
            Some(changes) => {
                let mut before = Vec::new();
                for slot in changes.touched() {
                    before.push((slot, self.secrets.get(&slot.account(&provider.id))?));
                }
                changes.apply(self.secrets.as_ref(), &provider.id)?;
                before
            }
            None => Vec::new(),
        };
        if let Err(err) = self.config.save(&file) {
            // 逐项恢复。一项恢复失败不该拦住其余项：能恢复的都恢复，最后把失败的那一项如实报告——
            // 配置没存上，但系统凭据库里有一项已经不是原来的了
            let mut unrecovered = None;
            for (slot, previous) in touched {
                let account = slot.account(&provider.id);
                let restored = match previous {
                    Some(value) => self.secrets.set(&account, &value),
                    None => self.secrets.delete(&account),
                };
                if let Err(cleanup) = restored {
                    unrecovered = Some(cleanup);
                }
            }
            return match unrecovered {
                Some(cleanup) => Err(AppError::new(
                    cleanup.code,
                    format!(
                        "渠道没有保存成功，而且系统凭据库里的密钥没能全部恢复原样（{}）：请打开渠道设置重新填写 API Key 和自定义请求头",
                        cleanup.message
                    ),
                )),
                None => Err(err),
            };
        }
        self.view(&provider, &file)
    }

    /// 复制一个渠道：设置和密钥一起带走，副本不成为默认渠道。
    pub fn duplicate(&self, id: &str) -> Result<ProviderView, AppError> {
        let _guard = lock(&self.write_lock)?;
        let mut file = self.config.load()?;
        let source = file
            .providers
            .iter()
            .find(|provider| provider.id == id)
            .ok_or_else(|| not_found(id))?
            .clone();

        let mut copy = ProviderConfig {
            id: Uuid::new_v4().to_string(),
            created_at: now_millis(),
            settings: source.settings.clone(),
        };
        copy.settings.name = copy_name(&source.settings.name);
        let copied = secrets::copy_for_duplicate(self.secrets.as_ref(), &source.id, &copy.id)?;
        file.providers.push(copy.clone());
        if let Err(err) = self.config.save(&file) {
            for slot in copied {
                let _ = self.secrets.delete(&slot.account(&copy.id));
            }
            return Err(err);
        }
        self.view(&copy, &file)
    }

    /// 删除渠道：配置、系统凭据库里的密钥一起清掉；它是默认渠道时默认渠道随之空出来。
    pub fn delete(&self, id: &str) -> Result<(), AppError> {
        let _guard = lock(&self.write_lock)?;
        let mut file = self.config.load()?;
        let index = file
            .providers
            .iter()
            .position(|provider| provider.id == id)
            .ok_or_else(|| not_found(id))?;
        file.providers.remove(index);
        if file.default_provider_id.as_deref() == Some(id) {
            file.default_provider_id = None;
        }
        self.config.save(&file)?;

        // 到这里渠道已经删除；密钥清不掉不该让整个操作失败，但要如实告诉用户
        for slot in ProviderSlot::ALL {
            self.secrets.delete(&slot.account(id)).map_err(|err| {
                AppError::new(
                    err.code,
                    format!("渠道已删除，但系统凭据库里的密钥没有清除：{}", err.message),
                )
            })?;
        }
        Ok(())
    }

    /// 指定默认渠道；传 `None` 表示不设默认。
    pub fn set_default(&self, id: Option<&str>) -> Result<(), AppError> {
        let _guard = lock(&self.write_lock)?;
        let mut file = self.config.load()?;
        match id {
            Some(id) => {
                if !file.providers.iter().any(|provider| provider.id == id) {
                    return Err(not_found(id));
                }
                file.default_provider_id = Some(id.to_string());
            }
            None => file.default_provider_id = None,
        }
        self.config.save(&file)
    }
}

impl ProviderSecrets {
    /// 这次会动到的密钥项。
    fn touched(&self) -> Vec<ProviderSlot> {
        let mut touched = Vec::with_capacity(2);
        if self.api_key.is_some() {
            touched.push(ProviderSlot::Key);
        }
        if self.headers.is_some() {
            touched.push(ProviderSlot::Headers);
        }
        touched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ai::config::{Protocol, ProviderSettings},
        vault::{FailingSecrets, MemorySecrets},
    };

    const KEY: &str = "sk-test-provider-key-not-in-any-file-00";

    fn new_service(dir: &std::path::Path, secrets: Arc<dyn SecretStore>) -> ProviderService {
        ProviderService::new(dir.join("config"), secrets)
    }

    fn memory() -> Arc<MemorySecrets> {
        Arc::new(MemorySecrets::new())
    }

    fn settings(name: &str) -> ProviderSettings {
        ProviderSettings {
            name: name.to_string(),
            protocol: Protocol::Anthropic,
            base_url: "https://api.anthropic.com/v1".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            ..ProviderSettings::default()
        }
    }

    fn input(id: Option<&str>, name: &str) -> ProviderInput {
        ProviderInput {
            id: id.map(str::to_string),
            settings: settings(name),
        }
    }

    fn headers(
        values: &[(&str, &str)],
    ) -> Option<Option<std::collections::BTreeMap<String, Option<String>>>> {
        Some(Some(
            values
                .iter()
                .map(|(name, value)| (name.to_string(), Some(value.to_string())))
                .collect(),
        ))
    }

    fn config_text(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("config/providers.json")).unwrap()
    }

    fn stored(secrets: &MemorySecrets) -> std::collections::BTreeMap<String, String> {
        secrets.stored().into_iter().collect()
    }

    #[tokio::test]
    async fn saving_assigns_ids_and_the_first_provider_becomes_default() {
        let dir = tempfile::tempdir().unwrap();
        let service = new_service(dir.path(), memory());

        let first = service.save(input(None, "官方"), None).unwrap();
        let second = service.save(input(None, "中转"), None).unwrap();
        assert_ne!(first.config.id, second.config.id);
        assert!(first.config.created_at > 0);
        assert!(
            first.is_default && !second.is_default,
            "第一个渠道自动成为默认渠道"
        );

        // 重新启动相当于新建一个服务实例
        let restarted = new_service(dir.path(), memory());
        assert_eq!(restarted.list().unwrap(), [first.clone(), second.clone()]);
    }

    #[tokio::test]
    async fn updating_keeps_identity_and_the_default_flag() {
        let dir = tempfile::tempdir().unwrap();
        let service = new_service(dir.path(), memory());
        let created = service.save(input(None, "官方"), None).unwrap();

        let mut edit = input(Some(&created.config.id), "  改名  ");
        edit.settings.model = "claude-opus-4-6".to_string();
        edit.settings.daily_token_limit = Some(50_000);
        let saved = service.save(edit, None).unwrap();
        assert_eq!(saved.config.id, created.config.id);
        assert_eq!(saved.config.created_at, created.config.created_at);
        assert_eq!(saved.config.settings.name, "改名");
        assert_eq!(saved.config.settings.model, "claude-opus-4-6");
        assert_eq!(saved.config.settings.daily_token_limit, Some(50_000));
        assert!(saved.is_default);
        assert_eq!(service.list().unwrap().len(), 1);

        assert_eq!(
            service
                .save(input(Some("nope"), "官方"), None)
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn the_default_provider_can_be_changed_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let service = new_service(dir.path(), memory());
        let a = service.save(input(None, "A"), None).unwrap();
        let b = service.save(input(None, "B"), None).unwrap();
        assert!(a.is_default, "第一个渠道先是默认的");

        service.set_default(Some(&b.config.id)).unwrap();
        let flags: Vec<(String, bool)> = service
            .list()
            .unwrap()
            .into_iter()
            .map(|view| (view.config.settings.name.clone(), view.is_default))
            .collect();
        assert_eq!(flags, [("A".to_string(), false), ("B".to_string(), true)]);

        assert_eq!(
            service.set_default(Some("nope")).unwrap_err().code,
            ErrorCode::NotFound
        );
        service.set_default(None).unwrap();
        assert!(service.list().unwrap().iter().all(|view| !view.is_default));
        // 重新启动后默认标记还在 / 空默认也还在
        service.set_default(Some(&b.config.id)).unwrap();
        assert!(new_service(dir.path(), memory()).list().unwrap()[1].is_default);
    }

    #[tokio::test]
    async fn invalid_input_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = memory();
        let service = new_service(dir.path(), secrets.clone());

        let mut bad = input(None, "   ");
        bad.settings.base_url = "http://api.example.com/v1".to_string();
        let err = service
            .save(bad, Some(ProviderSecrets::key(KEY)))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(service.list().unwrap().is_empty());
        assert!(!dir.path().join("config").exists(), "不该创建配置目录");
        assert!(secrets.stored().is_empty(), "校验不过时不该碰钥匙串");
    }

    #[tokio::test]
    async fn secrets_live_only_in_the_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = memory();
        let service = new_service(dir.path(), secrets.clone());

        let mut changes = ProviderSecrets::key(KEY);
        changes.headers = headers(&[
            ("X-Tenant", "tenant-secret-value"),
            ("api-key", "gateway-key-value"),
        ]);
        let saved = service.save(input(None, "官方"), Some(changes)).unwrap();
        let id = &saved.config.id;

        // 系统凭据库里是两项，账户名带 provider: 前缀
        assert_eq!(
            stored(&secrets),
            std::collections::BTreeMap::from([
                (
                    format!("provider:{id}:headers"),
                    r#"{"X-Tenant":"tenant-secret-value","api-key":"gateway-key-value"}"#
                        .to_string()
                ),
                (format!("provider:{id}:key"), KEY.to_string()),
            ])
        );

        // 配置文件、交给界面的视图里都找不到任何密钥
        let on_disk = config_text(dir.path());
        assert!(on_disk.contains("官方"), "{on_disk}");
        for secret in [
            KEY,
            "tenant-secret-value",
            "gateway-key-value",
            "apiKey",
            "apiKey",
            "headers",
        ] {
            assert!(
                !on_disk.contains(secret),
                "配置文件里不能出现 {secret:?}：{on_disk}"
            );
        }
        let view = serde_json::to_string(&service.list().unwrap()).unwrap();
        assert!(view.contains(r#""hasApiKey":true"#), "{view}");
        // 视图里与密钥有关的字段只有这两个标志：没有放密钥值的字段可写
        let fields: serde_json::Value = serde_json::from_str(&view).unwrap();
        let names: Vec<&str> = fields[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(names.contains(&"hasApiKey") && names.contains(&"headerNames"));
        for name in &names {
            let lower = name.to_ascii_lowercase();
            assert!(
                !lower.contains("secret")
                    && (*name == "hasApiKey" || !lower.contains("apikey"))
                    && *name != "headers",
                "多出来的字段 {name}"
            );
        }
        assert!(saved.has_api_key);
        assert_eq!(saved.header_names, ["X-Tenant", "api-key"]);
        for secret in [KEY, "tenant-secret-value", "gateway-key-value"] {
            assert!(!view.contains(secret), "视图里不能出现 {secret:?}：{view}");
        }

        let resolved = secrets::load(secrets.as_ref(), id).unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some(KEY));
        assert_eq!(resolved.headers.len(), 2);
        assert!(!format!("{resolved:?}").contains(KEY));

        // 不带密钥的更新不改动已有密钥
        service.save(input(Some(id), "官方"), None).unwrap();
        assert_eq!(secrets.stored().len(), 2);

        // 显式清除：系统凭据库里的项删掉，视图随之变化
        let clear: ProviderSecrets =
            serde_json::from_str(r#"{"apiKey":null,"headers":null}"#).unwrap();
        let saved = service.save(input(Some(id), "官方"), Some(clear)).unwrap();
        assert!(secrets.stored().is_empty());
        assert!(!saved.has_api_key && saved.header_names.is_empty());
    }

    #[tokio::test]
    async fn a_failing_keychain_leaves_no_half_saved_provider() {
        let dir = tempfile::tempdir().unwrap();
        let service = new_service(dir.path(), Arc::new(FailingSecrets));

        let err = service
            .save(input(None, "官方"), Some(ProviderSecrets::key(KEY)))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Keychain);
        assert!(service.list().unwrap().is_empty());
        assert!(!dir.path().join("config").exists());
    }

    #[tokio::test]
    async fn a_failed_config_write_restores_the_previous_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = memory();
        let service = new_service(dir.path(), secrets.clone());
        let saved = service
            .save(
                input(None, "官方"),
                Some(ProviderSecrets::key("old-key-001")),
            )
            .unwrap();
        let id = saved.config.id.clone();

        // 让配置写不回去：在临时文件的位置上放一个目录
        std::fs::create_dir_all(dir.path().join("config/providers.json.tmp")).unwrap();
        let changes: ProviderSecrets =
            serde_json::from_str(r#"{"apiKey":"new-key-002","headers":{"X-Tenant":"t"}}"#).unwrap();
        let err = service
            .save(input(Some(&id), "官方"), Some(changes))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Io, "{}", err.message);

        // 配置和钥匙串都还是原来的样子
        assert_eq!(
            stored(&secrets),
            std::collections::BTreeMap::from([(
                format!("provider:{id}:key"),
                "old-key-001".to_string()
            )])
        );
        assert_eq!(service.list().unwrap(), std::slice::from_ref(&saved));
    }

    /// 一个会在指定的地方出故障的钥匙串：`allow_sets(n)` 之后再写 n 次没问题，然后写入一律失败；
    /// `fail_deletes()` 之后删除一律失败。用来走"出错之后的补救也出错"的那几条路。
    struct TrippingSecrets {
        inner: MemorySecrets,
        sets_left: std::sync::Mutex<Option<usize>>,
        deletes_broken: std::sync::atomic::AtomicBool,
    }

    impl TrippingSecrets {
        fn new() -> Self {
            Self {
                inner: MemorySecrets::new(),
                sets_left: std::sync::Mutex::new(None),
                deletes_broken: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn allow_sets(&self, count: usize) {
            *self.sets_left.lock().unwrap() = Some(count);
        }

        fn fail_deletes(&self) {
            self.deletes_broken
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    impl SecretStore for TrippingSecrets {
        fn set(&self, account: &str, secret: &str) -> Result<(), AppError> {
            let mut left = self.sets_left.lock().unwrap();
            if let Some(count) = *left {
                if count == 0 {
                    return Err(AppError::new(
                        ErrorCode::Keychain,
                        "模拟：钥匙串在写入途中锁上了",
                    ));
                }
                *left = Some(count - 1);
            }
            self.inner.set(account, secret)
        }

        fn get(&self, account: &str) -> Result<Option<String>, AppError> {
            self.inner.get(account)
        }

        fn delete(&self, account: &str) -> Result<(), AppError> {
            if self
                .deletes_broken
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(AppError::new(
                    ErrorCode::Keychain,
                    "模拟：系统凭据库里的项删不掉",
                ));
            }
            self.inner.delete(account)
        }
    }

    #[tokio::test]
    async fn when_the_previous_secret_cannot_be_restored_it_is_said_out_loud() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(TrippingSecrets::new());
        let service = new_service(dir.path(), secrets.clone());
        let saved = service
            .save(
                input(None, "官方"),
                Some(ProviderSecrets::key("old-key-001")),
            )
            .unwrap();
        let id = saved.config.id.clone();

        // 配置写不回去；新密钥的两笔（密钥、请求头）写得进钥匙串，随后恢复旧密钥的那一笔写不进去
        std::fs::create_dir_all(dir.path().join("config/providers.json.tmp")).unwrap();
        secrets.allow_sets(2);
        let changes: ProviderSecrets =
            serde_json::from_str(r#"{"apiKey":"new-key-002","headers":{"X-Tenant":"t"}}"#).unwrap();
        let err = service
            .save(input(Some(&id), "官方"), Some(changes))
            .unwrap_err();
        assert!(
            err.message.contains("没能全部恢复原样") && err.message.contains("重新填写"),
            "{}",
            err.message
        );
        // 恢复密钥失败没有拦住另一项：新写的请求头被收回去了
        assert!(secrets
            .inner
            .get(&format!("provider:{id}:headers"))
            .unwrap()
            .is_none());
        // 报错里不带任何一把密钥
        assert!(
            !err.message.contains("old-key-001") && !err.message.contains("new-key-002"),
            "{}",
            err.message
        );
        // 配置没存上；系统凭据库里留着的是没来得及恢复的新密钥——所以才要让人重新填
        assert_eq!(service.list().unwrap(), std::slice::from_ref(&saved));
        assert_eq!(
            secrets
                .inner
                .get(&format!("provider:{id}:key"))
                .unwrap()
                .as_deref(),
            Some("new-key-002")
        );
    }

    #[tokio::test]
    async fn a_secret_that_cannot_be_removed_is_reported_after_the_provider_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(TrippingSecrets::new());
        let service = new_service(dir.path(), secrets.clone());
        let saved = service
            .save(input(None, "官方"), Some(ProviderSecrets::key(KEY)))
            .unwrap();
        let id = saved.config.id.clone();

        secrets.fail_deletes();
        let err = service.delete(&id).unwrap_err();
        assert_eq!(err.code, ErrorCode::Keychain);
        assert!(
            err.message
                .contains("渠道已删除，但系统凭据库里的密钥没有清除"),
            "{}",
            err.message
        );
        assert!(!err.message.contains(KEY), "{}", err.message);
        // 配置已经删掉了；系统凭据库里那一项还在——这正是要如实告诉用户的原因
        assert!(service.list().unwrap().is_empty());
        assert!(secrets
            .inner
            .get(&format!("provider:{id}:key"))
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn duplicating_copies_settings_and_secrets_but_not_the_default_flag() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = memory();
        let service = new_service(dir.path(), secrets.clone());
        let mut changes = ProviderSecrets::key(KEY);
        changes.headers = headers(&[("X-Tenant", "t1")]);
        let saved = service.save(input(None, "官方"), Some(changes)).unwrap();
        let other = service.save(input(None, "另一个"), None).unwrap();
        service.set_default(Some(&other.config.id)).unwrap();

        let copy = service.duplicate(&saved.config.id).unwrap();
        assert_ne!(copy.config.id, saved.config.id);
        assert_eq!(copy.config.settings.name, "官方 副本");
        assert!(!copy.is_default);
        assert!(copy.config.created_at >= saved.config.created_at);
        assert_eq!(copy.config.settings.model, saved.config.settings.model);
        assert!(copy.has_api_key);
        assert_eq!(copy.header_names, ["X-Tenant"]);
        assert_eq!(
            secrets::load(secrets.as_ref(), &copy.config.id)
                .unwrap()
                .api_key
                .as_deref(),
            Some(KEY)
        );
        assert_eq!(service.list().unwrap().len(), 3);
        assert_eq!(
            service.duplicate("nope").unwrap_err().code,
            ErrorCode::NotFound
        );

        assert_eq!(copy_name("官方"), "官方 副本");
        let copied = copy_name(&"长".repeat(100));
        assert_eq!(copied.chars().count(), 100);
        assert!(copied.ends_with(" 副本"));
    }

    #[tokio::test]
    async fn a_failed_config_write_removes_the_copied_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = memory();
        let service = new_service(dir.path(), secrets.clone());
        let saved = service
            .save(input(None, "官方"), Some(ProviderSecrets::key(KEY)))
            .unwrap();

        std::fs::create_dir_all(dir.path().join("config/providers.json.tmp")).unwrap();
        let err = service.duplicate(&saved.config.id).unwrap_err();
        assert_eq!(err.code, ErrorCode::Io);
        assert_eq!(service.list().unwrap().len(), 1);
        assert_eq!(secrets.stored().len(), 1, "副本的密钥收回去了");
    }

    #[tokio::test]
    async fn deleting_removes_config_secrets_and_the_default_flag() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = memory();
        let service = new_service(dir.path(), secrets.clone());
        let mut changes = ProviderSecrets::key(KEY);
        changes.headers = headers(&[("X-Tenant", "t1")]);
        let first = service.save(input(None, "官方"), Some(changes)).unwrap();
        let second = service
            .save(
                input(None, "另一个"),
                Some(ProviderSecrets::key("second-key")),
            )
            .unwrap();

        service.delete(&first.config.id).unwrap();
        assert_eq!(
            service.list().unwrap(),
            [ProviderView {
                config: second.config.clone(),
                is_default: false,
                has_api_key: true,
                header_names: Vec::new(),
            }]
        );
        assert!(
            service.list().unwrap().iter().all(|view| !view.is_default),
            "删掉的是默认渠道，默认随之空出来"
        );
        // 系统凭据库里只剩第二个渠道的密钥
        assert_eq!(stored(&secrets).len(), 1);
        assert!(secrets
            .stored()
            .contains_key(&format!("provider:{}:key", second.config.id)));

        service.delete(&second.config.id).unwrap();
        assert!(service.list().unwrap().is_empty() && secrets.stored().is_empty());
        assert_eq!(
            service.delete(&second.config.id).unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn a_corrupt_config_is_reported_and_never_treated_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let service = new_service(dir.path(), memory());
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/providers.json"), "{ 这不是 JSON").unwrap();

        assert_eq!(service.list().unwrap_err().code, ErrorCode::Config);
        // 保存也拒绝：不能把一份看不懂的配置覆盖成"只有这一个渠道"
        let err = service
            .save(input(None, "官方"), Some(ProviderSecrets::key(KEY)))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config/providers.json")).unwrap(),
            "{ 这不是 JSON"
        );
        assert_eq!(service.delete("x").unwrap_err().code, ErrorCode::Config);
        assert_eq!(
            service.set_default(None).unwrap_err().code,
            ErrorCode::Config
        );
    }
}

/// 联网操作（测试连接、拉取模型列表、对话请求）的测试。渠道一律是本机的 mock 服务。
#[cfg(test)]
mod online {
    use super::*;
    use crate::ai::{
        config::Protocol,
        protocol::{
            testing::{error_text, MockServer, Recorded, Scripted},
            ChatMessage, ChatRequest, StopReason, StreamEvent,
        },
    };
    use crate::vault::MemorySecrets;
    use std::time::Instant;

    /// 存进钥匙串的密钥。
    const KEY: &str = "sk-service-online-stored-key-0001";
    /// 表单里现填的密钥。
    const TYPED: &str = "sk-service-online-typed-key-0002";

    fn service(dir: &std::path::Path, secrets: Arc<MemorySecrets>) -> ProviderService {
        ProviderService::new(dir.join("config"), secrets)
    }

    fn form(protocol: Protocol, base_url: &str, model: &str) -> ProviderInput {
        ProviderInput {
            id: None,
            settings: ProviderSettings {
                name: "测试渠道".to_string(),
                protocol,
                base_url: base_url.to_string(),
                model: model.to_string(),
                ..ProviderSettings::default()
            },
        }
    }

    /// 存一个带密钥的渠道。
    fn saved(
        service: &ProviderService,
        protocol: Protocol,
        base_url: &str,
        model: &str,
    ) -> ProviderView {
        service
            .save(
                form(protocol, base_url, model),
                Some(ProviderSecrets::key(KEY)),
            )
            .unwrap()
    }

    /// 这个协议的模型列表接口的回应，列着 `ids`。
    fn listing(protocol: Protocol, ids: &[&str]) -> Scripted {
        let items: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| serde_json::json!({ "id": id, "name": id }))
            .collect();
        let body = match protocol {
            Protocol::Gemini | Protocol::Ollama => serde_json::json!({ "models": items }),
            _ => serde_json::json!({ "data": items }),
        };
        Scripted::json(body.to_string())
    }

    /// 请求里带出去的密钥（三种放法都认）。
    fn key_sent(request: &Recorded) -> Option<String> {
        if let Some(value) = request.header("authorization") {
            return Some(value.strip_prefix("Bearer ").unwrap_or(value).to_string());
        }
        request
            .header("x-api-key")
            .or_else(|| request.header("x-goog-api-key"))
            .map(str::to_string)
    }

    fn request() -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage::User {
                content: "数一下有多少客户".to_string(),
            }],
            tools: Vec::new(),
        }
    }

    #[tokio::test]
    async fn testing_a_connection_lists_models_for_every_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::new());
        let service = service(dir.path(), secrets.clone());

        for protocol in Protocol::ALL {
            let server =
                MockServer::start(vec![listing(protocol, &["test-model", "another"])]).await;
            let mut form = form(protocol, &server.base_url, "test-model");
            form.settings.timeout_secs = 10;
            // 还没保存的表单：密钥用表单里现填的
            let report = service
                .test(&form, Some(&ProviderSecrets::key(TYPED)))
                .await
                .unwrap_or_else(|err| panic!("{protocol:?}：{err}"));
            assert_eq!(report.model_count, Some(2), "{protocol:?}");
            assert_eq!(report.model_found, Some(true), "{protocol:?}");
            assert_eq!(report.sample, ["test-model", "another"], "{protocol:?}");
            assert_eq!(report.note, None, "{protocol:?}");
            assert!(
                report.latency_ms < 5_000,
                "{protocol:?}：{}",
                report.latency_ms
            );

            let request = server.last();
            assert_eq!(request.method, "GET", "{protocol:?}");
            let target = match protocol {
                Protocol::Ollama => "/api/tags",
                _ => "/models",
            };
            assert!(
                request.target.starts_with(target),
                "{protocol:?}：{}",
                request.target
            );
            assert_eq!(key_sent(&request).as_deref(), Some(TYPED), "{protocol:?}");
            assert!(request.body.is_empty(), "列模型不带请求体");
        }

        // 测试连接不落任何东西：配置目录没建、钥匙串没动
        assert!(!dir.path().join("config").exists());
        assert!(secrets.stored().is_empty());
    }

    #[tokio::test]
    async fn a_model_that_is_not_listed_is_reported_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));

        let server = MockServer::start(vec![listing(
            Protocol::OpenaiChat,
            &["gpt-4o-mini", "gpt-4.1"],
        )])
        .await;
        let err = service
            .test(
                &form(Protocol::OpenaiChat, &server.base_url, "gpt-4o"),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ProviderModel);
        assert!(
            err.message.contains("模型「gpt-4o」不在"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("共 2 个模型") && err.message.contains("gpt-4o-mini"),
            "{}",
            err.message
        );
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|details| details.get("modelCount")),
            Some(&serde_json::json!(2))
        );

        // 大小写不一样也算在列表里
        let server = MockServer::start(vec![listing(Protocol::OpenaiChat, &["GPT-4O"])]).await;
        let report = service
            .test(
                &form(Protocol::OpenaiChat, &server.base_url, "gpt-4o"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(report.model_found, Some(true));

        // Ollama 列的是完整的标签名：填短标签也认
        let server = MockServer::start(vec![listing(
            Protocol::Ollama,
            &["llama3:8b-instruct-q4_K_M"],
        )])
        .await;
        let report = service
            .test(&form(Protocol::Ollama, &server.base_url, "llama3:8b"), None)
            .await
            .unwrap();
        assert_eq!(report.model_found, Some(true));
    }

    #[tokio::test]
    async fn a_channel_without_a_listing_still_counts_as_connected() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));

        for status in [404, 405] {
            let server = MockServer::start(vec![Scripted::status(status, "not found")]).await;
            let report = service
                .test(&form(Protocol::OpenaiChat, &server.base_url, "m"), None)
                .await
                .unwrap_or_else(|err| panic!("{status}：{err}"));
            assert_eq!(report.model_count, None);
            assert_eq!(report.model_found, None, "没法确认就不说确认了");
            assert!(report.sample.is_empty());
            let note = report.note.unwrap();
            assert!(
                note.contains("没有提供模型列表接口")
                    && note.contains(&format!("HTTP {status}"))
                    && note.contains("没法确认密钥是否有效")
                    && note.contains("/v1"),
                "{note}"
            );
        }

        let server = MockServer::start(vec![listing(Protocol::OpenaiChat, &[])]).await;
        let report = service
            .test(&form(Protocol::OpenaiChat, &server.base_url, "m"), None)
            .await
            .unwrap();
        assert_eq!(report.model_found, None);
        assert!(
            report
                .note
                .as_deref()
                .is_some_and(|note| note.contains("模型是空的")),
            "{report:?}"
        );
    }

    /// 验收标准：连不上、密钥不对、地址或协议不对、模型不存在，四种结局各报各的。
    #[tokio::test]
    async fn network_auth_and_model_failures_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        // 渠道把收到的密钥原样回显出来：报错里也不能有它
        let echo = format!(r#"{{"error":{{"message":"Incorrect API key provided: {KEY}"}}}}"#);

        // 密钥不对
        for status in [401, 403] {
            let server = MockServer::start(vec![
                Scripted::status(status, echo.clone()),
                Scripted::status(status, echo.clone()),
            ])
            .await;
            let secrets = ProviderSecrets::key(KEY);
            let err = service
                .test(
                    &form(Protocol::OpenaiChat, &server.base_url, "m"),
                    Some(&secrets),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::ProviderAuth, "{status}");
            assert!(err.message.contains("鉴权失败"), "{}", err.message);
            assert!(err.message.contains("API Key"), "{}", err.message);
            assert!(
                !error_text(&err).contains(KEY),
                "{status}：{}",
                error_text(&err)
            );
            // 拉取模型列表撞上同样的情况，报的是同一个错
            let err = service
                .models(
                    &form(Protocol::OpenaiChat, &server.base_url, "m"),
                    Some(&secrets),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::ProviderAuth, "{status}");
        }

        // 连不上：端口上没有人在听
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = service
            .test(
                &form(
                    Protocol::OpenaiChat,
                    &format!("http://127.0.0.1:{port}"),
                    "m",
                ),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Connection, "{}", err.message);
        assert!(err.message.contains("连不上渠道"), "{}", err.message);
        assert!(
            err.message.contains("Base URL"),
            "要告诉用户去哪儿查：{}",
            err.message
        );

        // 地址填错了一截：拉取模型列表时报错，报错里点到路径。
        // （测试连接遇到同样的情况算"连接是通的但没法确认"，见上一个测试）
        let server =
            MockServer::start(vec![Scripted::status(404, r#"{"error":"no route"}"#)]).await;
        let err = service
            .models(&form(Protocol::OpenaiChat, &server.base_url, "m"), None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ProviderResponse);
        assert!(
            err.message.contains("HTTP 404") && err.message.contains("/models"),
            "{}",
            err.message
        );

        // 模型不存在：既不是鉴权失败，也不是没连上
        let server = MockServer::start(vec![listing(Protocol::OpenaiChat, &["other"])]).await;
        let err = service
            .test(&form(Protocol::OpenaiChat, &server.base_url, "m"), None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ProviderModel, "{}", err.message);
        assert!(
            !err.message.contains("鉴权") && !err.message.contains("连不上"),
            "{}",
            err.message
        );
        assert_eq!(
            err.details,
            Some(serde_json::json!({ "modelCount": 1, "sample": ["other"] }))
        );

        // 限流、服务端出错、要求重定向：各是各的说法
        for (script, needle) in [
            (Scripted::status(429, ""), "请求太频繁"),
            (
                Scripted::status(503, r#"{"error":{"message":"overloaded"}}"#),
                "服务端出错",
            ),
            (
                Scripted::redirect(302, "https://elsewhere.example/v1"),
                "重定向",
            ),
            (
                Scripted::text(200, "text/html", "<html>login</html>"),
                "不符合 OpenAI Chat Completions 协议",
            ),
        ] {
            let server = MockServer::start(vec![script]).await;
            let err = service
                .test(&form(Protocol::OpenaiChat, &server.base_url, "m"), None)
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::ProviderResponse, "{}", err.message);
            assert!(err.message.contains(needle), "{}", err.message);
            assert_eq!(server.requests().len(), 1, "不跟着重定向发第二个请求");
        }
    }

    #[tokio::test]
    async fn a_channel_that_never_answers_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        let server = MockServer::start(vec![Scripted::Hang, Scripted::Hang]).await;
        let mut form = form(Protocol::OpenaiChat, &server.base_url, "m");
        form.settings.timeout_secs = crate::ai::config::limits::TIMEOUT_SECS.0;

        // 两件事同时等着：测试连接、拉取模型列表
        let started = Instant::now();
        let (first, second) = tokio::join!(service.test(&form, None), service.models(&form, None));
        let err = first.unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout, "{}", err.message);
        assert!(err.message.contains("超时"), "{}", err.message);
        let err = second.unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout, "{}", err.message);
        assert!(
            started.elapsed().as_secs() >= 5 && started.elapsed().as_secs() < 15,
            "等满了响应超时（5 秒）才报、也不多等：{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn the_typed_key_wins_and_a_saved_one_fills_in_what_the_form_left_blank() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::new());
        let service = service(dir.path(), secrets.clone());
        let server = MockServer::start(vec![
            listing(Protocol::Anthropic, &["claude-sonnet-4-5"]),
            listing(Protocol::Anthropic, &["claude-sonnet-4-5"]),
            listing(Protocol::Anthropic, &["claude-sonnet-4-5"]),
        ])
        .await;
        let view = saved(
            &service,
            Protocol::Anthropic,
            &server.base_url,
            "claude-sonnet-4-5",
        );
        let mut form = form(Protocol::Anthropic, &server.base_url, "claude-sonnet-4-5");
        form.id = Some(view.config.id.clone());

        // 编辑已有渠道、表单里没填密钥：用系统凭据库里保存的
        service.test(&form, None).await.unwrap();
        assert_eq!(key_sent(&server.last()).as_deref(), Some(KEY));

        // 表单里现填了一把：用现填的
        service
            .test(&form, Some(&ProviderSecrets::key(TYPED)))
            .await
            .unwrap();
        assert_eq!(key_sent(&server.last()).as_deref(), Some(TYPED));
        // 拉取模型列表也是同一套规矩
        let models = service
            .models(&form, Some(&ProviderSecrets::key(TYPED)))
            .await
            .unwrap();
        assert_eq!(models, ["claude-sonnet-4-5"]);
        assert_eq!(key_sent(&server.last()).as_deref(), Some(TYPED));

        // 现填的密钥只在这一次请求里用：系统凭据库里还是原来那把
        let stored: std::collections::BTreeMap<String, String> =
            secrets.stored().into_iter().collect();
        assert_eq!(
            stored,
            std::collections::BTreeMap::from([(
                format!("provider:{}:key", view.config.id),
                KEY.to_string()
            )])
        );
    }

    #[tokio::test]
    async fn an_invalid_form_or_key_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::new());
        let service = service(dir.path(), secrets.clone());
        let server = MockServer::start(vec![Scripted::status(500, "")]).await;
        let view = saved(
            &service,
            Protocol::OpenaiChat,
            &server.base_url,
            "test-model",
        );

        let mut edits: Vec<(ProviderInput, Option<ProviderSecrets>)> = Vec::new();
        // 地址不合法：明文的 http、不是本机
        let mut candidate = form(Protocol::OpenaiChat, "http://api.example.com/v1", "m");
        candidate.id = Some(view.config.id.clone());
        edits.push((candidate, None));
        // 现填的密钥里有换行
        let mut candidate = form(Protocol::OpenaiChat, &server.base_url, "m");
        candidate.id = Some(view.config.id.clone());
        let mut bad_key = ProviderSecrets::key("line-one\nline-two");
        bad_key.headers = None;
        edits.push((candidate, Some(bad_key)));
        // 现填的请求头不合法
        let mut candidate = form(Protocol::OpenaiChat, &server.base_url, "m");
        candidate.id = Some(view.config.id.clone());
        let bad_header = ProviderSecrets {
            headers: Some(Some(std::collections::BTreeMap::from([(
                "Host".to_string(),
                Some("evil.example".to_string()),
            )]))),
            ..ProviderSecrets::default()
        };
        edits.push((candidate, Some(bad_header)));
        // 渠道不存在
        let mut candidate = form(Protocol::OpenaiChat, &server.base_url, "m");
        candidate.id = Some("no-such-provider".to_string());
        edits.push((candidate, None));

        for (form, secrets_in_form) in edits {
            let err = service
                .test(&form, secrets_in_form.as_ref())
                .await
                .unwrap_err();
            assert!(
                matches!(err.code, ErrorCode::Validation | ErrorCode::NotFound),
                "{}",
                err.message
            );
            let err = service
                .models(&form, secrets_in_form.as_ref())
                .await
                .unwrap_err();
            assert!(
                matches!(err.code, ErrorCode::Validation | ErrorCode::NotFound),
                "{}",
                err.message
            );
        }
        assert!(
            server.requests().is_empty(),
            "不合法的表单一个字节都不该发出去：{:?}",
            server
                .requests()
                .iter()
                .map(|request| request.target.clone())
                .collect::<Vec<_>>()
        );
        // 钥匙串和配置都没动
        assert_eq!(secrets.stored().len(), 1);
        assert_eq!(service.list().unwrap(), std::slice::from_ref(&view));
    }

    #[tokio::test]
    async fn chat_uses_the_saved_provider_and_relays_every_event() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        let stream = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"一共\"},\"finish_reason\":null}]}\n\n\
                      data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" 40 个。\"},\"finish_reason\":\"stop\"}]}\n\n\
                      data: {\"choices\":[],\"usage\":{\"prompt_tokens\":21,\"completion_tokens\":9}}\n\n\
                      data: [DONE]\n\n";
        let server = MockServer::start(vec![
            Scripted::sse(vec![(std::time::Duration::ZERO, stream)]),
            Scripted::status(
                401,
                format!(r#"{{"error\":{{"message":"bad key {KEY}"}}}}"#),
            ),
            Scripted::sse(vec![(
                std::time::Duration::ZERO,
                "data: {\"choices\":[{\"delta\":{\"content\":\"半截\"}}]}\n\n",
            )]),
        ])
        .await;
        let view = saved(
            &service,
            Protocol::OpenaiChat,
            &server.base_url,
            "test-model",
        );

        let mut events: Vec<StreamEvent> = Vec::new();
        let outcome = service
            .chat(&view.config.id, &request(), &mut |event| events.push(event))
            .await
            .unwrap();
        assert_eq!(outcome.output.text, "一共 40 个。");
        assert_eq!(outcome.output.stop_reason, Some(StopReason::Stop));
        assert_eq!(outcome.context.dropped_turns, 0, "放得下，不裁");
        assert_eq!(outcome.warning, None);
        // 渠道报的用量记进了账本
        assert_eq!(
            outcome
                .usage
                .map(|usage| (usage.requests, usage.tokens, usage.reserved_tokens)),
            Some((1, 30, 0))
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, StreamEvent::TextDelta { .. })));
        assert!(matches!(events.last(), Some(StreamEvent::Finished { .. })));
        let sent = server.last();
        assert_eq!(sent.target, "/chat/completions");
        assert_eq!(key_sent(&sent).as_deref(), Some(KEY));
        let body = sent.json();
        assert_eq!(body["model"], "test-model");
        assert_eq!(
            body["max_tokens"],
            ProviderSettings::default().max_output_tokens
        );
        assert_eq!(body["stream"], true);

        // 鉴权失败：照原样报出来，密钥不在报错里
        let err = service
            .chat(&view.config.id, &request(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ProviderAuth);
        assert!(!error_text(&err).contains(KEY), "{}", error_text(&err));

        // 流没收尾就断了：整次请求算失败
        let err = service
            .chat(&view.config.id, &request(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.message.contains("没有正常收尾"), "{}", err.message);

        // 渠道不存在、请求不合法：都不发出去
        let before = server.requests().len();
        let err = service
            .chat("no-such-provider", &request(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
        let err = service
            .chat(&view.config.id, &ChatRequest::default(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation, "{}", err.message);
        assert_eq!(server.requests().len(), before);
    }

    /// 一段带用量、正常收尾的流。
    fn reply(text: &str, input_tokens: u64, output_tokens: u64) -> Scripted {
        let stream = format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{input_tokens},\"completion_tokens\":{output_tokens}}}}}\n\n\
             data: [DONE]\n\n"
        );
        Scripted::Chunks {
            status: 200,
            content_type: "text/event-stream".to_string(),
            chunks: vec![(std::time::Duration::ZERO, stream.into_bytes())],
            headers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_reply_is_still_delivered_when_the_usage_cannot_be_settled() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        // 请求到了渠道那儿的时候把账本弄坏：预留已经记上了，结账时读不回来
        let ledger = dir.path().join("config/ai-usage.json");
        let server = MockServer::start(vec![Scripted::Hook(
            {
                let ledger = ledger.clone();
                Box::new(move || std::fs::write(&ledger, "{ 这不是 JSON").unwrap())
            },
            Box::new(reply("好", 100, 5)),
        )])
        .await;
        let view = saved(
            &service,
            Protocol::OpenaiChat,
            &server.base_url,
            "test-model",
        );

        let outcome = service
            .chat(&view.config.id, &request(), &mut |_| {})
            .await
            .unwrap();
        // 回答照给；账没能记上这件事要告诉用户，并说清账上现在是什么样
        assert_eq!(outcome.output.text, "好");
        assert_eq!(outcome.usage, None);
        let warning = outcome.warning.as_deref().unwrap_or_default();
        assert!(
            warning.contains("用量没能记进账本") && warning.contains("按最坏情况留在今天的账上"),
            "{warning}"
        );
        // 账本还是坏的：下一次请求不会发出去
        let err = service
            .chat(&view.config.id, &request(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert_eq!(server.requests().len(), 1, "账本坏了就不再发请求");
    }

    fn ledger_text(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("config/ai-usage.json")).unwrap()
    }

    #[tokio::test]
    async fn chat_trims_history_to_the_context_budget_and_reports_what_it_dropped() {
        use crate::ai::protocol::AssistantContent;

        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        let server = MockServer::start(vec![reply("好", 100, 5)]).await;
        let mut candidate = form(Protocol::OpenaiChat, &server.base_url, "test-model");
        candidate.settings.context_window = 2_000;
        candidate.settings.max_output_tokens = 200;
        let view = service
            .save(candidate, Some(ProviderSecrets::key(KEY)))
            .unwrap();

        // 12 轮历史，每轮一条很长的用户消息：全发出去放不进 1_600 tokens 的输入空间
        let mut messages = vec![ChatMessage::System {
            content: "你是数据库助手".to_string(),
        }];
        for at in 1..=12 {
            messages.push(ChatMessage::User {
                content: format!("第 {at} 轮：{}", "x".repeat(600)),
            });
            messages.push(ChatMessage::Assistant(AssistantContent {
                content: "好".to_string(),
                tool_calls: Vec::new(),
            }));
        }
        let req = ChatRequest {
            messages,
            tools: Vec::new(),
        };
        let expected = budget::fit(&req, &budget::budget(2_000, 200).unwrap()).unwrap();
        assert!(expected.dropped_turns > 0, "这份历史本来就该超预算");

        let outcome = service
            .chat(&view.config.id, &req, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(
            (
                outcome.context.estimated_input_tokens,
                outcome.context.available_tokens,
                outcome.context.dropped_turns,
                outcome.context.dropped_messages,
            ),
            (
                expected.estimated,
                1_600,
                expected.dropped_turns,
                expected.dropped_messages,
            )
        );
        // 发出去的正是裁剪后的那份：系统消息还在，后面是最新的几轮，内容原样都在
        let body = server.last().json();
        let sent_messages = body["messages"].as_array().unwrap();
        assert_eq!(sent_messages.len(), expected.messages.len());
        assert_eq!(sent_messages[0]["role"], "system");
        assert_eq!(sent_messages[0]["content"], "你是数据库助手");
        let contents: Vec<&str> = sent_messages
            .iter()
            .skip(1)
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        let wanted: Vec<String> = expected.messages[1..]
            .iter()
            .map(|message| match message {
                ChatMessage::User { content } => content.clone(),
                ChatMessage::Assistant(reply) => reply.content.clone(),
                ChatMessage::System { .. } | ChatMessage::Tool { .. } => {
                    unreachable!("这份历史里只有用户消息和回复")
                }
            })
            .collect();
        assert_eq!(contents, wanted);
        assert_eq!(body["max_tokens"], 200);
    }

    #[tokio::test]
    async fn chat_stops_when_the_daily_budget_is_used_up() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        let server = MockServer::start(vec![reply("好", 950, 30), reply("好", 950, 30)]).await;
        let mut candidate = form(Protocol::OpenaiChat, &server.base_url, "test-model");
        candidate.settings.daily_token_limit = Some(1_000);
        candidate.settings.max_output_tokens = 200;
        let view = service
            .save(candidate, Some(ProviderSecrets::key(KEY)))
            .unwrap();

        let outcome = service
            .chat(&view.config.id, &request(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(outcome.output.text, "好");
        assert_eq!(
            outcome
                .usage
                .map(|usage| (usage.requests, usage.tokens, usage.token_limit)),
            Some((1, 980, Some(1_000)))
        );

        // 第二次：剩下的预算连一句话的输出都不够，一个字节都不发
        let err = service
            .chat(&view.config.id, &request(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::BudgetExhausted, "{}", err.message);
        assert!(
            err.message.contains("渠道「测试渠道」") && err.message.contains("没有发出去"),
            "{}",
            err.message
        );
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("usedTokens")),
            Some(&serde_json::json!(980))
        );
        assert_eq!(server.requests().len(), 1, "被拒的请求没有发出去");
        // 被拒不留账：账上还是那一笔
        assert_eq!(service.usage(&view.config.id, 7).unwrap().today.requests, 1);
        assert_eq!(
            service
                .usage(&view.config.id, 7)
                .unwrap()
                .today
                .reserved_tokens,
            0
        );
    }

    #[tokio::test]
    async fn chat_caps_the_output_to_what_is_left_of_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        let server = MockServer::start(vec![reply("好", 20, 10)]).await;
        let mut candidate = form(Protocol::OpenaiChat, &server.base_url, "test-model");
        candidate.settings.daily_token_limit = Some(1_000);
        let view = service
            .save(candidate, Some(ProviderSecrets::key(KEY)))
            .unwrap();

        let outcome = service
            .chat(&view.config.id, &request(), &mut |_| {})
            .await
            .unwrap();
        // 默认的最大输出是 8_192，但今天只剩 1_000：输出上限被压到"预算减去输入"
        let body = server.last().json();
        assert_eq!(
            body["max_tokens"],
            1_000 - outcome.context.estimated_input_tokens
        );
        assert!(body["max_tokens"].as_u64().unwrap() < 8_192);
    }

    #[tokio::test]
    async fn requests_are_charged_by_what_they_actually_produced() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        let no_usage = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"一共 40 个。\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let cut_off = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"半截\"}}]}\n\n";
        let server = MockServer::start(vec![
            Scripted::sse(vec![(std::time::Duration::ZERO, no_usage)]),
            Scripted::status(401, format!(r#"{{"error":{{"message":"bad key {KEY}"}}}}"#)),
            Scripted::sse(vec![(std::time::Duration::ZERO, cut_off)]),
        ])
        .await;
        let view = saved(
            &service,
            Protocol::OpenaiChat,
            &server.base_url,
            "test-model",
        );
        let id = view.config.id.clone();

        // 渠道没报用量：输入按发出去之前的估算，输出按回答的字数估
        let outcome = service.chat(&id, &request(), &mut |_| {}).await.unwrap();
        let input = outcome.context.estimated_input_tokens;
        let produced = usage::estimated_output(&outcome.output);
        assert!(produced > 0);
        assert_eq!(
            outcome
                .usage
                .map(|usage| (usage.input_tokens, usage.output_tokens)),
            Some((input, produced))
        );

        // 一开始就被拒的请求：记一次请求，不花钱
        assert_eq!(
            service
                .chat(&id, &request(), &mut |_| {})
                .await
                .unwrap_err()
                .code,
            ErrorCode::ProviderAuth
        );
        let today = &service.usage(&id, 7).unwrap().today;
        assert_eq!((today.requests, today.tokens), (2, input + produced));

        // 回答到一半断掉：按已经产生的那半截估算
        assert!(service.chat(&id, &request(), &mut |_| {}).await.is_err());
        let today = &service.usage(&id, 7).unwrap().today;
        assert_eq!(today.requests, 3);
        assert_eq!(
            today.tokens,
            input + produced + input + 2,
            "第一次按估算（输入 + 回答的长度），被拒的那次不花钱，半截话：输入按估算、输出按那 2 个 token"
        );

        // 账本里只有数字：没有密钥、没有对话内容、没有模型名和地址
        let text = ledger_text(dir.path());
        for forbidden in [
            KEY,
            "数一下有多少客户",
            "一共 40 个",
            "半截",
            "test-model",
            "127.0.0.1",
        ] {
            assert!(
                !text.contains(forbidden),
                "账本里不能出现 {forbidden:?}：{text}"
            );
        }
        assert!(text.contains("\"requests\": 3"), "{text}");
    }

    #[tokio::test]
    async fn requests_that_cannot_be_sent_never_touch_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        let server = MockServer::start(vec![reply("好", 10, 1)]).await;

        // 最大输出占满了上下文窗口：输入没地方放
        let mut candidate = form(Protocol::OpenaiChat, &server.base_url, "test-model");
        candidate.settings.context_window = 1_000;
        candidate.settings.max_output_tokens = 950;
        let cramped = service
            .save(candidate, Some(ProviderSecrets::key(KEY)))
            .unwrap();
        let err = service
            .chat(&cramped.config.id, &request(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("最大输出"), "{}", err.message);

        // 最新的一轮自己就放不下
        let mut candidate = form(Protocol::OpenaiChat, &server.base_url, "test-model");
        candidate.settings.context_window = 2_000;
        candidate.settings.max_output_tokens = 200;
        let view = service
            .save(candidate, Some(ProviderSecrets::key(KEY)))
            .unwrap();
        let mut req = request();
        if let ChatMessage::User { content } = &mut req.messages[0] {
            *content = "长".repeat(3_000);
        }
        let err = service
            .chat(&view.config.id, &req, &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("最近这一轮"), "{}", err.message);

        assert!(server.requests().is_empty());
        assert!(
            !dir.path().join("config/ai-usage.json").exists(),
            "没发出去的请求不落账"
        );
    }

    #[tokio::test]
    async fn a_broken_ledger_means_no_request_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Arc::new(MemorySecrets::new()));
        let server = MockServer::start(vec![reply("好", 10, 1)]).await;
        let view = saved(
            &service,
            Protocol::OpenaiChat,
            &server.base_url,
            "test-model",
        );
        std::fs::write(dir.path().join("config/ai-usage.json"), "{ 坏了").unwrap();

        let err = service
            .chat(&view.config.id, &request(), &mut |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{}", err.message);
        assert!(err.message.contains("ai-usage.json"), "{}", err.message);
        assert!(server.requests().is_empty(), "不知道花了多少就不发");
        assert_eq!(
            service.usage(&view.config.id, 7).unwrap_err().code,
            ErrorCode::Config
        );
        // 看不懂的账本没有被覆盖
        assert_eq!(ledger_text(dir.path()), "{ 坏了");
    }
}
