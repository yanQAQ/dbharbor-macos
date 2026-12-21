//! 用量账本：每个渠道每天花了多少 token、多少钱，以及每日预算怎么把关。
//! 落在 `<数据目录>/config/ai-usage.json`，与渠道配置放在一起。
//!
//! 几条规矩：
//! - **先落账再发请求**。发请求之前先把"这一次最坏要花多少"写进账本（在途的预留），发完再按渠道
//!   实报的用量改成实数。中途崩溃或者进程被杀，账上留下的是最坏情况——宁可多记，不能少记。
//! - **读不出来、写不进去就不发**。账本坏了意味着不知道今天花了多少，这时唯一稳妥的做法是先不发。
//! - 记的是**按天汇总**：一个渠道一天一行，不留逐次请求的明细，对话内容更是一个字都不记。
//! - 费用按渠道设置里的单价（每 100 万 tokens）算。命中缓存的输入 token 没有单独的价格，按原价算。

use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};

use chrono::Local;
use serde::{Deserialize, Serialize};

use super::{
    budget::estimate_text,
    config::{write_atomically, ProviderSettings},
    protocol::{AssistantOutput, Usage},
};
use crate::error::{AppError, ErrorCode};

/// 账本格式的版本。改结构时递增它，旧文件会被明确拒绝而不是被误读。
const FILE_VERSION: u32 = 1;
/// 账本里留多少天（含今天）。更早的在写入时丢掉，账本不会越长越大。
const KEPT_DAYS: u64 = 60;
/// 一次请求至少要给输出留这么多 token。剩下的预算连这个都不够时不发——发了也只能得到半截话。
pub const MIN_OUTPUT_TOKENS: u64 = 64;
/// 单价是"每 100 万 tokens 多少钱"。
const PRICE_UNIT: f64 = 1_000_000.0;

/// 每 100 万 tokens 的单价。没填的按 0 算。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub output: f64,
}

/// 每日预算。没设上限的那一项是 `None`。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Limits {
    /// 每天最多用多少 tokens（输入 + 输出）。
    pub tokens: Option<u64>,
    /// 每天最多花多少钱。
    pub cost: Option<f64>,
}

impl Prices {
    pub fn of(settings: &ProviderSettings) -> Self {
        Self {
            input: settings.input_price.unwrap_or(0.0),
            output: settings.output_price.unwrap_or(0.0),
        }
    }

    fn of_usage(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        (self.input * input_tokens as f64 + self.output * output_tokens as f64) / PRICE_UNIT
    }
}

impl Limits {
    pub fn of(settings: &ProviderSettings) -> Self {
        Self {
            tokens: settings.daily_token_limit,
            cost: settings.daily_cost_limit,
        }
    }
}

/// 某个渠道某一天的用量（给界面看的）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DayUsage {
    /// 这一天，`YYYY-MM-DD`（本地日期）。
    pub date: String,
    /// 结清了的请求数。
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    /// 结清的请求花了多少钱。
    pub cost: f64,
    /// 还在途的请求最坏要花多少 token、多少钱。已经算在 `tokens` 和 `total_cost` 里。
    pub reserved_tokens: u64,
    pub reserved_cost: f64,
    /// 一共用了多少 token：实报的加上在途的最坏情况。拿它跟上限比。
    pub tokens: u64,
    /// 一共花了多少钱：实报的加上在途的最坏情况。
    pub total_cost: f64,
    pub token_limit: Option<u64>,
    pub cost_limit: Option<f64>,
}

impl DayUsage {
    fn of(date: String, entry: ProviderDay, limits: Limits) -> Self {
        let tokens = entry
            .input_tokens
            .saturating_add(entry.output_tokens)
            .saturating_add(entry.reserved_tokens);
        Self {
            date,
            requests: entry.requests,
            input_tokens: entry.input_tokens,
            output_tokens: entry.output_tokens,
            cached_input_tokens: entry.cached_input_tokens,
            cost: entry.cost,
            reserved_tokens: entry.reserved_tokens,
            reserved_cost: entry.reserved_cost,
            tokens,
            total_cost: entry.cost + entry.reserved_cost,
            token_limit: limits.tokens,
            cost_limit: limits.cost,
        }
    }
}

/// 一次在途的请求：哪一天、哪个渠道、最坏要花多少。请求结束时交回给 [`Ledger::settle`]。
#[derive(Debug, Clone)]
pub struct Reservation {
    date: String,
    provider_id: String,
    input_tokens: u64,
    /// 这一次实际允许的最大输出（预算不多时会被压小）。
    output_tokens: u64,
    cost: f64,
    prices: Prices,
    limits: Limits,
}

impl Reservation {
    /// 这一次请求允许的最大输出 tokens。发请求时把它交给适配器。
    pub fn max_output(&self) -> u64 {
        self.output_tokens
    }
}

/// 账本文件。
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct File {
    version: u32,
    /// 按本地日期（`YYYY-MM-DD`）。
    #[serde(default)]
    days: BTreeMap<String, Day>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Day {
    /// 按渠道 id。
    providers: BTreeMap<String, ProviderDay>,
}

#[derive(Default, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ProviderDay {
    requests: u64,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cost: f64,
    reserved_tokens: u64,
    reserved_cost: f64,
}

pub struct Ledger {
    path: PathBuf,
    /// 账本的"读 → 改 → 写"串行执行：在途的预留和结算不能互相踩。
    lock: Mutex<()>,
}

fn today() -> String {
    Local::now().date_naive().to_string()
}

fn days_ago(days: u64) -> Option<String> {
    Local::now()
        .date_naive()
        .checked_sub_days(chrono::Days::new(days))
        .map(|date| date.to_string())
}

fn exhausted(provider: &str, used: DayUsage, needed: u64, input_tokens: u64) -> AppError {
    let mut message = format!("渠道「{provider}」今天的预算不够这一次请求，没有发出去。");
    if let Some(limit) = used.token_limit {
        message.push_str(&format!(
            "今天已用 {} tokens（上限 {limit}），这一次至少还要 {needed}；",
            used.tokens
        ));
    }
    if let Some(limit) = used.cost_limit {
        message.push_str(&format!(
            "今天已花 {:.6}（上限 {limit:.6}）；",
            used.total_cost
        ));
    }
    message.push_str("想继续用，请调高这个渠道的每日预算，或者等明天");
    AppError::with_details(
        ErrorCode::BudgetExhausted,
        message,
        serde_json::json!({
            "usedTokens": used.tokens,
            "tokenLimit": used.token_limit,
            "usedCost": used.total_cost,
            "costLimit": used.cost_limit,
            "inputTokens": input_tokens,
        }),
    )
}

impl Ledger {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    fn broken(&self, what: &str, reason: &str) -> AppError {
        AppError::with_details(
            ErrorCode::Config,
            format!(
                "{what}（{reason}）：{}。不知道今天花了多少，就不能再往渠道发请求：\
                 请修复这个文件，或者删掉它让账本重新开始",
                self.path.display()
            ),
            serde_json::json!({ "reason": reason, "path": self.path.to_string_lossy() }),
        )
    }

    /// 读出账本。文件不存在当作空账本；存在但读不懂、版本不认识、数说不通，都报错。
    fn load(&self) -> Result<File, AppError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(File {
                    version: FILE_VERSION,
                    days: BTreeMap::new(),
                })
            }
            Err(err) => return Err(self.broken("读取 AI 用量账本失败", &err.to_string())),
        };
        let file: File = serde_json::from_slice(&bytes)
            .map_err(|err| self.broken("AI 用量账本无法解析", &err.to_string()))?;
        if file.version != FILE_VERSION {
            return Err(self.broken(
                "AI 用量账本的版本不认识",
                &format!("版本 {}，当前只认识 {FILE_VERSION}", file.version),
            ));
        }
        for (date, day) in &file.days {
            for (id, entry) in &day.providers {
                let sane = !id.is_empty()
                    && entry.cost.is_finite()
                    && entry.reserved_cost.is_finite()
                    && entry.cost >= 0.0
                    && entry.reserved_cost >= 0.0;
                if !sane {
                    return Err(
                        self.broken("AI 用量账本里有说不通的数", &format!("{date} 的渠道 {id}"))
                    );
                }
            }
        }
        Ok(file)
    }

    fn save(&self, mut file: File) -> Result<(), AppError> {
        file.version = FILE_VERSION;
        // 只留最近这些天。日期是 `YYYY-MM-DD`，按字面比大小就是按时间先后
        if let Some(oldest) = days_ago(KEPT_DAYS - 1) {
            file.days.retain(|date, _| *date >= oldest);
        }
        let mut json = serde_json::to_string_pretty(&file)
            .map_err(|err| AppError::internal(format!("序列化 AI 用量账本失败：{err}")))?;
        json.push('\n');
        write_atomically(&self.path, json.as_bytes(), "AI 用量账本")
    }

    /// 某个渠道今天的用量，连同在途的预留。
    pub fn today(&self, provider_id: &str, limits: Limits) -> Result<DayUsage, AppError> {
        let _guard = super::service::lock(&self.lock)?;
        let file = self.load()?;
        let date = today();
        let entry = file
            .days
            .get(&date)
            .and_then(|day| day.providers.get(provider_id))
            .copied()
            .unwrap_or_default();
        Ok(DayUsage::of(date, entry, limits))
    }

    /// 某个渠道最近 `days` 天（含今天）的用量，按日期从旧到新；没有记录的日子不列。
    pub fn history(
        &self,
        provider_id: &str,
        days: u32,
        limits: Limits,
    ) -> Result<Vec<DayUsage>, AppError> {
        let _guard = super::service::lock(&self.lock)?;
        let file = self.load()?;
        let oldest = days_ago(u64::from(days.max(1)) - 1);
        Ok(file
            .days
            .iter()
            .filter(|(date, _)| oldest.as_ref().is_none_or(|oldest| *date >= oldest))
            .filter_map(|(date, day)| {
                day.providers
                    .get(provider_id)
                    .map(|entry| DayUsage::of(date.clone(), *entry, limits))
            })
            .collect())
    }

    /// 发请求之前调用：看看今天的预算够不够这一次，够就把最坏情况记成在途的预留——**先写盘，再发请求**。
    ///
    /// `wanted_output` 是渠道设置里的最大输出。预算所剩不多时，这次允许的输出会被压小到刚好不超预算
    /// （见 [`Reservation::max_output`]）；连 [`MIN_OUTPUT_TOKENS`] 都留不出来就拒绝，一个字节都不发。
    /// 请求结束（不管成败）都要用 [`Self::settle`] 把预留换成实数。
    pub fn reserve(
        &self,
        provider: &str,
        provider_id: &str,
        input_tokens: u64,
        wanted_output: u64,
        prices: Prices,
        limits: Limits,
    ) -> Result<Reservation, AppError> {
        let _guard = super::service::lock(&self.lock)?;
        let mut file = self.load()?;
        let date = today();
        let entry = file
            .days
            .get(&date)
            .and_then(|day| day.providers.get(provider_id))
            .copied()
            .unwrap_or_default();
        let used = DayUsage::of(date.clone(), entry, limits);

        // 预算之内，这次请求的输出还能占多少 token
        let by_tokens = limits.tokens.map_or(u64::MAX, |limit| {
            limit
                .saturating_sub(used.tokens)
                .saturating_sub(input_tokens)
        });
        let input_cost = prices.of_usage(input_tokens, 0);
        let by_cost = limits.cost.map_or(u64::MAX, |limit| {
            let room = limit - used.total_cost - input_cost;
            if room <= 0.0 {
                0
            } else if prices.output <= 0.0 {
                // 输出不要钱：只要输入花得起就行
                u64::MAX
            } else {
                (room / prices.output * PRICE_UNIT).floor() as u64
            }
        });
        let allowed = wanted_output.min(by_tokens).min(by_cost);
        let minimum = MIN_OUTPUT_TOKENS.min(wanted_output);
        if allowed < minimum {
            let needed = input_tokens.saturating_add(minimum);
            return Err(exhausted(provider, used, needed, input_tokens));
        }
        let reservation = Reservation {
            date: date.clone(),
            provider_id: provider_id.to_string(),
            input_tokens,
            output_tokens: allowed,
            cost: prices.of_usage(input_tokens, allowed),
            prices,
            limits,
        };
        let entry = file
            .days
            .entry(date)
            .or_default()
            .providers
            .entry(provider_id.to_string())
            .or_default();
        entry.reserved_tokens = entry
            .reserved_tokens
            .saturating_add(input_tokens.saturating_add(allowed));
        entry.reserved_cost += reservation.cost;
        self.save(file)?;
        Ok(reservation)
    }

    /// 请求结束时调用：在途的那笔预留换成实际用量。渠道没报用量时，调用方按估算填 `usage`。
    ///
    /// 预留是哪一天记的就回到哪一天去：跨过午夜才结束的请求，钱算在开始的那天。
    pub fn settle(&self, reservation: Reservation, usage: Usage) -> Result<DayUsage, AppError> {
        let _guard = super::service::lock(&self.lock)?;
        let mut file = self.load()?;
        let entry = file
            .days
            .entry(reservation.date.clone())
            .or_default()
            .providers
            .entry(reservation.provider_id)
            .or_default();
        // 用量是渠道报的数，多大都可能：一律按饱和加法记，不让一个离谱的数把账算翻
        entry.reserved_tokens = entry.reserved_tokens.saturating_sub(
            reservation
                .input_tokens
                .saturating_add(reservation.output_tokens),
        );
        entry.reserved_cost = (entry.reserved_cost - reservation.cost).max(0.0);
        entry.requests += 1;
        entry.input_tokens = entry.input_tokens.saturating_add(usage.input_tokens);
        entry.output_tokens = entry.output_tokens.saturating_add(usage.output_tokens);
        entry.cached_input_tokens = entry
            .cached_input_tokens
            .saturating_add(usage.cached_input_tokens.unwrap_or(0));
        entry.cost += reservation
            .prices
            .of_usage(usage.input_tokens, usage.output_tokens);
        let settled = DayUsage::of(reservation.date, *entry, reservation.limits);
        self.save(file)?;
        Ok(settled)
    }
}

/// 渠道没报用量、或者回答到一半断掉时，按已经产生的内容估算输出用了多少 token。
/// 输入那一头没法事后知道，由调用方用发出去之前的估算。
pub fn estimated_output(output: &AssistantOutput) -> u64 {
    let mut tokens = estimate_text(&output.text) + estimate_text(&output.reasoning);
    for call in &output.tool_calls {
        tokens += estimate_text(&call.name) + estimate_text(&call.arguments) + 8;
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "官方";
    const ID: &str = "prov-1";

    fn open(dir: &std::path::Path) -> Ledger {
        Ledger::new(dir.join("config/ai-usage.json"))
    }

    fn on_disk(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("config/ai-usage.json")).unwrap()
    }

    fn reserve(
        ledger: &Ledger,
        input: u64,
        output: u64,
        prices: Prices,
        limits: Limits,
    ) -> Result<Reservation, AppError> {
        ledger.reserve(NAME, ID, input, output, prices, limits)
    }

    fn settle(
        ledger: &Ledger,
        reservation: Reservation,
        input: u64,
        output: u64,
    ) -> Result<DayUsage, AppError> {
        ledger.settle(
            reservation,
            Usage {
                input_tokens: input,
                output_tokens: output,
                ..Usage::default()
            },
        )
    }

    fn token_limit(tokens: u64) -> Limits {
        Limits {
            tokens: Some(tokens),
            cost: None,
        }
    }

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 1e-9
    }

    #[test]
    fn a_missing_ledger_starts_empty_and_nothing_is_written_until_a_request_is_reserved() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let today = ledger.today(ID, Limits::default()).unwrap();
        assert_eq!(today.date, super::today());
        assert_eq!(
            (
                today.requests,
                today.tokens,
                today.input_tokens,
                today.output_tokens
            ),
            (0, 0, 0, 0)
        );
        assert_eq!((today.total_cost, today.reserved_tokens), (0.0, 0));
        assert_eq!((today.token_limit, today.cost_limit), (None, None));
        assert!(ledger.history(ID, 7, Limits::default()).unwrap().is_empty());
        assert!(!dir.path().join("config").exists(), "没发请求就不建文件");
    }

    #[test]
    fn a_reservation_is_on_the_books_before_the_request_and_settled_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let limits = Limits {
            tokens: Some(10_000),
            cost: Some(1.0),
        };
        let prices = Prices {
            input: 2.0,
            output: 8.0,
        };
        let reservation = reserve(&open(dir.path()), 1_000, 500, prices, limits).unwrap();
        assert_eq!(reservation.max_output(), 500);

        // 发请求之前就已经落盘：重新打开一个账本也看得见这笔在途的
        let written = on_disk(dir.path());
        assert!(written.contains("\"reservedTokens\": 1500"), "{written}");
        let reopened = open(dir.path());
        let today = reopened.today(ID, limits).unwrap();
        assert_eq!(
            (today.requests, today.input_tokens, today.output_tokens),
            (0, 0, 0),
            "还没结清，不算实报"
        );
        assert_eq!((today.reserved_tokens, today.tokens), (1_500, 1_500));
        assert!(close(today.total_cost, 0.006), "{}", today.total_cost);
        assert_eq!(
            (today.token_limit, today.cost_limit),
            (Some(10_000), Some(1.0))
        );

        let today = settle(&reopened, reservation, 900, 200).unwrap();
        assert_eq!(
            (
                today.requests,
                today.input_tokens,
                today.output_tokens,
                today.tokens
            ),
            (1, 900, 200, 1_100)
        );
        assert_eq!((today.reserved_tokens, today.reserved_cost), (0, 0.0));
        assert!(close(today.cost, 0.0034), "{}", today.cost);
        let written = on_disk(dir.path());
        assert!(written.contains("\"requests\": 1"), "{written}");
        assert!(written.contains("\"inputTokens\": 900"), "{written}");
        assert!(!written.contains("reservedTokens\": 1500"), "{written}");
    }

    #[test]
    fn the_daily_token_limit_caps_the_output_then_refuses_further_requests() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let free = Prices::default();
        let limits = token_limit(10_000);

        let reservation = reserve(&ledger, 1_000, 8_192, free, limits).unwrap();
        assert_eq!(reservation.max_output(), 8_192, "预算宽裕时不压");
        settle(&ledger, reservation, 1_000, 1_000).unwrap();

        // 剩下的只够 7_000 的输出：压小，但照发
        let reservation = reserve(&ledger, 1_000, 8_192, free, limits).unwrap();
        assert_eq!(reservation.max_output(), 7_000);
        settle(&ledger, reservation, 1_000, 7_000).unwrap();
        assert_eq!(ledger.today(ID, limits).unwrap().tokens, 10_000);

        // 用完了：再小的请求也一个字节都不发，报错里说清楚用了多少、还差多少
        let err = reserve(&ledger, 10, 8_192, free, limits).unwrap_err();
        assert_eq!(err.code, ErrorCode::BudgetExhausted);
        assert!(
            err.message.contains("预算不够") && err.message.contains("没有发出去"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("今天已用 10000 tokens（上限 10000）"),
            "{}",
            err.message
        );
        assert_eq!(
            err.details,
            Some(serde_json::json!({
                "usedTokens": 10_000,
                "tokenLimit": 10_000,
                "usedCost": 0.0,
                "costLimit": null,
                "inputTokens": 10,
            }))
        );
        assert_eq!(
            err.message,
            "渠道「官方」今天的预算不够这一次请求，没有发出去。今天已用 10000 tokens（上限 10000），\
             这一次至少还要 74；想继续用，请调高这个渠道的每日预算，或者等明天"
        );

        // 剩下的预算连一句话的输出都留不出来：也不发
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let reservation = reserve(&ledger, 4_900, 5_000, free, limits).unwrap();
        settle(&ledger, reservation, 4_900, 5_000).unwrap();
        assert_eq!(
            reserve(&ledger, 50, 8_192, free, limits).unwrap_err().code,
            ErrorCode::BudgetExhausted
        );
        // 刚好留得出一句话的输出：发，输出上限就是剩下的那点
        let reservation = reserve(&ledger, 30, 8_192, free, limits).unwrap();
        assert_eq!(reservation.max_output(), 70);
    }

    #[test]
    fn the_daily_cost_limit_works_the_same_way() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let prices = Prices {
            input: 2.0,
            output: 7.0,
        };
        let limits = Limits {
            tokens: None,
            cost: Some(0.5),
        };

        // 输入 100_000 tokens 要 0.2；剩下 0.3 按 7 元 / 百万只放得下 42_857 个输出 token
        let reservation = reserve(&ledger, 100_000, 200_000, prices, limits).unwrap();
        assert_eq!(reservation.max_output(), 42_857);
        let today = settle(&ledger, reservation, 100_000, 42_857).unwrap();
        assert!(
            close(today.cost, 0.2 + 42_857.0 * 7.0 / 1_000_000.0),
            "{}",
            today.cost
        );
        assert_eq!((today.tokens, today.token_limit), (142_857, None));

        // 花完了：再发就被拒，报错里说的是钱
        let err = reserve(&ledger, 100_000, 200_000, prices, limits).unwrap_err();
        assert_eq!(err.code, ErrorCode::BudgetExhausted);
        assert!(err.message.contains("今天已花"), "{}", err.message);
        assert!(err.message.contains("上限 0.500000"), "{}", err.message);

        // 输出不要钱的渠道：只看输入花不花得起
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let prices = Prices {
            input: 2.0,
            output: 0.0,
        };
        let limits = Limits {
            tokens: None,
            cost: Some(0.3),
        };
        let reservation = reserve(&ledger, 100_000, 8_192, prices, limits).unwrap();
        assert_eq!(reservation.max_output(), 8_192);
        settle(&ledger, reservation, 100_000, 8_192).unwrap();
        assert_eq!(
            reserve(&ledger, 100_000, 8_192, prices, limits)
                .unwrap_err()
                .code,
            ErrorCode::BudgetExhausted
        );
    }

    #[test]
    fn requests_in_flight_count_against_the_same_budget() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let free = Prices::default();
        let limits = token_limit(10_000);

        let first = reserve(&ledger, 4_000, 4_000, free, limits).unwrap();
        // 第二个请求在第一个结清之前就来：能用的只剩 2_000，输出只分到 500
        let second = reserve(&ledger, 1_500, 8_192, free, limits).unwrap();
        assert_eq!(second.max_output(), 500);
        let today = ledger.today(ID, limits).unwrap();
        assert_eq!((today.reserved_tokens, today.tokens), (10_000, 10_000));
        // 第三个挤不进来
        assert_eq!(
            reserve(&ledger, 1, 8_192, free, limits).unwrap_err().code,
            ErrorCode::BudgetExhausted
        );

        // 第一个结清：按实报算，第二个的预留还挂着
        let today = settle(&ledger, first, 4_000, 1_000).unwrap();
        assert_eq!(
            (today.requests, today.tokens, today.reserved_tokens),
            (1, 7_000, 2_000)
        );
    }

    #[test]
    fn a_crash_leaves_the_worst_case_on_the_books() {
        let dir = tempfile::tempdir().unwrap();
        let free = Prices::default();
        let limits = token_limit(10_000);
        // 记了预留之后进程没了（预留没有被结清）
        drop(reserve(&open(dir.path()), 4_000, 6_000, free, limits).unwrap());

        let restarted = open(dir.path());
        assert_eq!(restarted.today(ID, limits).unwrap().tokens, 10_000);
        assert_eq!(
            reserve(&restarted, 10, 8_192, free, limits)
                .unwrap_err()
                .code,
            ErrorCode::BudgetExhausted,
            "宁可多记：这笔账按最坏情况算"
        );
    }

    #[test]
    fn an_unreadable_or_unwritable_ledger_refuses_everything() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let path = dir.path().join("config/ai-usage.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let free = Prices::default();
        let limits = token_limit(10_000);

        for (contents, needle) in [
            ("{ 这不是 JSON", "无法解析"),
            (r#"{"version":99,"days":{}}"#, "版本 99"),
            (
                r#"{"version":1,"days":{"2026-01-01":{"providers":{"":{"requests":1}}}}}"#,
                "说不通的数",
            ),
            (
                r#"{"version":1,"days":{"2026-01-01":{"providers":{"p":{"cost":-1}}}}}"#,
                "说不通的数",
            ),
        ] {
            std::fs::write(&path, contents).unwrap();
            let err = ledger.today(ID, limits).unwrap_err();
            assert_eq!(err.code, ErrorCode::Config, "{needle}");
            assert!(err.message.contains(needle), "{}", err.message);
            let err = reserve(&ledger, 10, 8_192, free, limits).unwrap_err();
            assert_eq!(err.code, ErrorCode::Config, "{needle}");
            assert!(
                err.message.contains("就不能再往渠道发请求") && err.message.contains("删掉它"),
                "{}",
                err.message
            );
            assert!(err.message.contains("ai-usage.json"), "{}", err.message);
            // 看不懂的账本不被覆盖
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }

        // 写不进去：同样不发，而且失败的那一次不留痕
        std::fs::write(&path, r#"{"version":1,"days":{}}"#).unwrap();
        std::fs::create_dir_all(dir.path().join("config/ai-usage.json.tmp")).unwrap();
        let err = reserve(&ledger, 10, 8_192, free, limits).unwrap_err();
        assert_eq!(err.code, ErrorCode::Io, "{}", err.message);
        assert!(err.message.contains("AI 用量账本"), "{}", err.message);
        std::fs::remove_dir(dir.path().join("config/ai-usage.json.tmp")).unwrap();
        let reservation = reserve(&ledger, 10, 8_192, free, limits).unwrap();
        assert_eq!(
            reservation.max_output(),
            8_192,
            "上一回没记上，这一回从头记"
        );
    }

    #[test]
    fn only_recent_days_are_kept_and_each_day_stands_alone() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let path = dir.path().join("config/ai-usage.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let yesterday = days_ago(1).unwrap();
        let ancient = days_ago(400).unwrap();
        let contents = serde_json::json!({
            "version": 1,
            "days": {
                ancient.clone(): { "providers": { ID: { "requests": 9, "inputTokens": 999_999 } } },
                yesterday.clone(): { "providers": { ID: { "requests": 3, "inputTokens": 9_000, "cost": 0.25 } } },
            }
        });
        std::fs::write(&path, serde_json::to_string_pretty(&contents).unwrap()).unwrap();

        // 昨天用了多少不算在今天头上
        let limits = token_limit(10_000);
        let today = ledger.today(ID, limits).unwrap();
        assert_eq!(today.tokens, 0);
        let reservation = reserve(&ledger, 1_000, 8_192, Prices::default(), limits).unwrap();
        assert_eq!(reservation.max_output(), 8_192);

        // 写过一次之后，太久以前的按天汇总丢掉了，昨天的还在
        let written = on_disk(dir.path());
        assert!(!written.contains(&ancient), "{written}");
        assert!(written.contains(&yesterday), "{written}");

        let week = ledger.history(ID, 7, limits).unwrap();
        assert_eq!(
            week.iter().map(|day| day.date.as_str()).collect::<Vec<_>>(),
            [yesterday.as_str(), super::today().as_str()]
        );
        assert_eq!((week[0].requests, week[0].cost), (3, 0.25));
        assert_eq!(week[1].reserved_tokens, 9_192);
        let only_today = ledger.history(ID, 1, limits).unwrap();
        assert_eq!(only_today.len(), 1);
        assert_eq!(only_today[0].date, super::today());
    }

    #[test]
    fn cached_tokens_are_recorded_but_charged_at_the_full_price() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = open(dir.path());
        let prices = Prices {
            input: 2.0,
            output: 0.0,
        };
        let reservation = reserve(&ledger, 1_000, 10, prices, Limits::default()).unwrap();
        let today = ledger
            .settle(
                reservation,
                Usage {
                    input_tokens: 1_000,
                    output_tokens: 0,
                    cached_input_tokens: Some(500),
                    ..Usage::default()
                },
            )
            .unwrap();
        assert_eq!(today.cached_input_tokens, 500);
        assert!(close(today.cost, 0.002), "{}", today.cost);

        // 渠道一分钱没花的请求（比如一开始就被拒了）：记一次请求，不记用量
        let reservation = reserve(&ledger, 1_000, 10, prices, Limits::default()).unwrap();
        let today = settle(&ledger, reservation, 0, 0).unwrap();
        assert_eq!((today.requests, today.tokens), (2, 1_000));
    }

    #[test]
    fn estimated_output_counts_what_was_produced() {
        let mut output = AssistantOutput::default();
        assert_eq!(estimated_output(&output), 0);
        output.text = "abc".to_string();
        output.reasoning = "想一想".to_string();
        output.tool_calls.push(crate::ai::protocol::ToolCall {
            id: "call_a".to_string(),
            name: "count".to_string(),
            arguments: "{}".to_string(),
        });
        assert_eq!(
            estimated_output(&output),
            1 + 3 + 2 + 1 + 8,
            "正文 + 思考 + （工具名 + 实参 + 包装）"
        );
    }

    #[test]
    fn prices_and_limits_come_from_the_settings() {
        let mut settings = ProviderSettings::default();
        assert_eq!(
            (Prices::of(&settings), Limits::of(&settings)),
            (Prices::default(), Limits::default())
        );
        settings.input_price = Some(2.0);
        settings.output_price = Some(8.0);
        settings.daily_token_limit = Some(50_000);
        settings.daily_cost_limit = Some(1.0);
        assert_eq!(
            (Prices::of(&settings), Limits::of(&settings)),
            (
                Prices {
                    input: 2.0,
                    output: 8.0
                },
                Limits {
                    tokens: Some(50_000),
                    cost: Some(1.0)
                }
            )
        );
    }
}
