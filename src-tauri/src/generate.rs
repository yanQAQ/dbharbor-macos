//! 数据生成器：按每一列的规则造出指定行数的值，走批量写入的闸门通道（`SafetyService::propose_load`）。
//!
//! 规则本身不碰数据库、不拼 SQL："引用另一张表的值"那种规则由服务层先把值读出来（只读，只认内省到的
//! 表和列），再当作一组候选值交给这里。造出来的值与导入走同一条路：以文本交给服务器按列的类型解析，
//! 评估时先按内省到的列类型逐格校验、暂存，用户确认之后才写。
//! 同一份规则、同一个种子造出来的行一模一样——种子随预览和提议带回，想复现就填同一个。

use chrono::Datelike;
use serde::{Deserialize, Serialize};

use crate::{
    drivers::{CellKind, DbCell},
    error::{AppError, ErrorCode},
    import::{cut, ImportProblem, MAX_PROBLEMS, PROBLEM_CHARS},
    safety::load::{typed_cell, LoadMode},
};

/// 一次最多生成这么多行（比导入的上限小两个数量级：生成的数据多半是测试用的）。
pub const MAX_ROWS: u64 = 100_000;
/// 预览给前这么多行。
pub const PREVIEW_ROWS: usize = 5;
/// 种子最多这么多个字符。
pub const MAX_SEED: usize = 64;
/// "从一组值里挑"最多这么多个值，每个值最多这么长。
pub const MAX_PICK: usize = 1000;
pub const MAX_PICK_CHARS: usize = 200;
/// 生成的文本最长这么多个字符。
pub const MAX_TEXT_LEN: usize = 1000;
/// 小数位数最多这么多。
pub const MAX_DIGITS: u32 = 10;
/// "引用另一张表的值"最多取回这么多个不同的值。
pub const MAX_REFERENCE_VALUES: u64 = 100_000;
/// 固定值最多这么长。
pub const MAX_FIXED_CHARS: usize = 64 * 1024;

/// 随机文本用哪些字符。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Alphabet {
    /// 小写字母。
    Letters,
    /// 小写字母和数字。
    LettersDigits,
    /// 十六进制（0–9、a–f）。
    Hex,
}

/// 一列的生成规则。线上的形状是 `{ "kind": "…", …参数 }`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Generator {
    /// 这一次不写这一列（留给数据库的默认值，或者留空）。
    Skip,
    Fixed {
        value: String,
    },
    /// 整数：从 `start` 起，每行加 `step`。
    Sequence {
        start: String,
        step: String,
    },
    /// 整数：`min`–`max` 之间随机（含两端）。
    IntRange {
        min: String,
        max: String,
    },
    /// 小数：`min`–`max` 之间随机，保留 `digits` 位小数。
    FloatRange {
        min: String,
        max: String,
        digits: u32,
    },
    Text {
        min_len: u32,
        max_len: u32,
        alphabet: Alphabet,
    },
    /// 随机的中文姓名。
    Name,
    /// 随机的邮箱地址（`example.com` 这类保留给示例用的域名，不会真的是谁的邮箱）。
    Email,
    /// 随机的 UUID（第 4 版的写法）。
    Uuid,
    /// 布尔值：`truePercent` 这么多比例的行是 true。
    Bool {
        true_percent: u32,
    },
    /// 日期：`from`–`to` 之间随机的一天（`YYYY-MM-DD`）。
    Date {
        from: String,
        to: String,
    },
    /// 日期时间：`from`–`to` 之间的随机一天，加上随机的时刻（`YYYY-MM-DD HH:MM:SS`）。
    DateTime {
        from: String,
        to: String,
    },
    /// 从一组值里随机挑一个。
    Pick {
        values: Vec<String>,
    },
    /// 从另一张表现有的值里随机挑一个（只读那一张表）。
    Reference {
        table: String,
        column: String,
    },
}

/// 一列的规则，加上留空的比例。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnRule {
    #[serde(flatten)]
    pub generator: Generator,
    /// 这么多百分比（0–100）的行留空（NULL）。只能用在允许为空的列上。
    #[serde(default)]
    pub null_percent: u32,
}

/// 一次生成要用的东西。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateRequest {
    /// 目标表在对象树里的名字。
    pub table: String,
    pub rows: u64,
    pub mode: LoadMode,
    /// 与目标表的列一一对应（下标就是列）。`None` 表示这一列不写。
    pub columns: Vec<Option<ColumnRule>>,
    /// 随机种子；不给时由后端生成，随预览和提议带回。
    #[serde(default)]
    pub seed: Option<String>,
}

/// 预览：前几行的样子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneratePreview {
    pub seed: String,
    /// 要写的列（目标表的列名）。
    pub columns: Vec<String>,
    /// 前 [`PREVIEW_ROWS`] 行，与 `columns` 对齐；NULL 是 `None`。
    pub sample: Vec<Vec<Option<String>>>,
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 生成出来的数据对不上目标列的类型：整批不算数。说辞与导入的 `problems_error` 同一个形状、详情也在
/// `details.problems` 里，只是不提"文件"。
pub(crate) fn generated_error(problems: Vec<ImportProblem>) -> AppError {
    let capped = problems.len() >= MAX_PROBLEMS;
    let message = match problems.as_slice() {
        [] => "生成的数据对不上目标列的类型。没有执行任何操作".to_string(),
        // 暂存写不下去（比如超过了大小上限）：`generate` 记下的那一处没有列名，带着后端给的原因
        [one] if one.column.is_empty() => format!(
            "生成的数据没能全部放进暂存：{}。没有执行任何操作",
            one.reason
        ),
        [one] => format!(
            "生成的数据有一处对不上目标列的类型：{}。没有执行任何操作",
            one.describe()
        ),
        _ => format!(
            "生成的数据有 {} 处对不上目标列的类型{}。没有执行任何操作",
            problems.len(),
            if capped {
                "（只列出了前面几处）"
            } else {
                ""
            }
        ),
    };
    AppError::with_details(
        ErrorCode::Validation,
        message,
        serde_json::json!({ "problems": problems }),
    )
}

/// 把读回来的候选值整理好：只留值、排好序。读的时候多读一行用来判断超没超——不同的值超过
/// [`MAX_REFERENCE_VALUES`]、一个值都没有，都直接报错：不悄悄只取前面的一部分，也不换成 NULL。
/// `what` 是"「表」的「列」"，报错时说明是哪里。
pub(crate) fn candidates(rows: Vec<Vec<DbCell>>, what: &str) -> Result<Vec<String>, AppError> {
    if rows.len() as u64 > MAX_REFERENCE_VALUES {
        return Err(invalid(format!(
            "{what}里不同的值超过 {MAX_REFERENCE_VALUES} 个，没法都当候选值：换成固定值，或者自己列一组值"
        )));
    }
    let mut values: Vec<String> = rows
        .iter()
        .filter_map(|row| row.first().and_then(|cell| cell.value.clone()))
        .collect();
    // 排好序：候选值的次序决定同一个种子挑到哪一个，不能跟着数据库返回的次序变
    values.sort();
    if values.is_empty() {
        return Err(invalid(format!("{what}里一个值都没有，没法引用")));
    }
    Ok(values)
}

// ---------------------------------------------------------------------------
// 随机数：xoshiro256**。种子经 FNV-1a 与 SplitMix64 摊开成四个状态字。同样的种子，同样的序列。
// ---------------------------------------------------------------------------

pub(crate) struct Rng {
    state: [u64; 4],
}

impl Rng {
    pub(crate) fn new(seed: &str) -> Self {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in seed.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        let mut state = [0u64; 4];
        let mut extra = hash;
        for word in &mut state {
            extra = extra.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = extra;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            *word = z ^ (z >> 31);
        }
        Self { state }
    }

    fn next_u64(&mut self) -> u64 {
        let [a, b, c, d] = self.state;
        let result = b.wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = b << 17;
        // 参考实现（Blackman 与 Vigna）的状态更新是原地改的：
        // s2 ^= s0; s3 ^= s1; s1 ^= s2; s0 ^= s3; s2 ^= t; s3 = rotl(s3, 45)
        self.state = [a ^ d ^ b, b ^ c ^ a, c ^ a ^ t, (d ^ b).rotate_left(45)];
        result
    }

    /// `0..bound` 之间的随机数，每个取值一样可能（舍掉取模之后多出来的那一截，不偏向小的数）。
    /// `bound` 是 0 或 1 时都是 0：调用方的规则已经保证范围有意义，这里不崩。
    fn below(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        let zone = u64::MAX - (u64::MAX % bound);
        loop {
            let value = self.next_u64();
            if value < zone {
                return value % bound;
            }
        }
    }

    /// `0.0..1.0` 之间的随机小数：取随机数的第 62..11 位当 52 位的小数（最高那一位落在指数上，不参与）。
    /// 浏览器预览的替身按同样的位数取，两边造出来的小数一样。
    fn unit(&mut self) -> f64 {
        f64::from_bits(0x3ff0_0000_0000_0000 | (self.next_u64() >> 11)) - 1.0
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let index = self.below(items.len() as u64) as usize;
        &items[index]
    }
}

// ---------------------------------------------------------------------------
// 规则编译成能直接出值的样子
// ---------------------------------------------------------------------------

/// "引用另一张表的值"的候选值从哪里来：(表, 列) → 这一列里不同的值。
pub(crate) type Lookup<'a> = &'a dyn Fn(&str, &str) -> Result<Vec<String>, AppError>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Resolved {
    Fixed(String),
    Sequence(i128, i128),
    IntRange(i128, i128),
    FloatRange(f64, f64, u32),
    Text(u32, u32, Alphabet),
    Name,
    Email,
    Uuid,
    Bool(u32),
    /// 起止都是"从 1970-01-01 起的天数"，含两端。
    Date(i64, i64),
    DateTime(i64, i64),
    Pick(Vec<String>),
    Reference(Vec<String>),
}

impl Resolved {
    /// 第 `row` 行（从 0 数）这一列的值。
    fn value(&self, row: u64, rng: &mut Rng) -> String {
        match self {
            Resolved::Fixed(value) => value.clone(),
            Resolved::Sequence(start, step) => (start + step * i128::from(row)).to_string(),
            Resolved::IntRange(min, max) => {
                // 范围最多是整个 64 位（2^64 个值）：一个随机数铺不满这么宽，拆成高低两半各取 32 位
                let span = max - min + 1;
                let offset = if span > i128::from(u64::MAX) {
                    let high = rng.below(1 << 32);
                    let low = rng.below(1 << 32);
                    (i128::from(high) << 32) | i128::from(low)
                } else {
                    i128::from(rng.below(span as u64))
                };
                (*min + offset).to_string()
            }
            Resolved::FloatRange(min, max, digits) => {
                format!("{:.*}", *digits as usize, min + (max - min) * rng.unit())
            }
            Resolved::Text(min_len, max_len, alphabet) => {
                let length = min_len + rng.below(u64::from(max_len - min_len + 1)) as u32;
                let mut text = String::with_capacity(length as usize);
                for _ in 0..length {
                    text.push(match alphabet {
                        Alphabet::Letters => char::from(b'a' + rng.below(26) as u8),
                        Alphabet::LettersDigits => {
                            let index = rng.below(36);
                            char::from(if index < 26 {
                                b'a' + index as u8
                            } else {
                                b'0' + (index - 26) as u8
                            })
                        }
                        Alphabet::Hex => char::from_digit(rng.below(16) as u32, 16).unwrap_or('0'),
                    });
                }
                text
            }
            Resolved::Name => {
                let mut name = rng.pick(&SURNAMES).to_string();
                for _ in 0..1 + rng.below(2) {
                    let given: &str = rng.pick::<&str>(&GIVEN);
                    name.push_str(given);
                }
                name
            }
            Resolved::Email => {
                let mut local = String::new();
                for _ in 0..6 + rng.below(5) {
                    local.push(char::from(b'a' + rng.below(26) as u8));
                }
                format!("{local}{}@{}", rng.below(100), rng.pick(&DOMAINS))
            }
            Resolved::Uuid => uuid_v4(rng),
            Resolved::Bool(percent) => (rng.below(100) < u64::from(*percent)).to_string(),
            Resolved::Date(from, to) => day_text(random_day(*from, *to, rng)),
            Resolved::DateTime(from, to) => {
                let (hour, minute, second) = (rng.below(24), rng.below(60), rng.below(60));
                format!(
                    "{} {hour:02}:{minute:02}:{second:02}",
                    day_text(random_day(*from, *to, rng))
                )
            }
            Resolved::Pick(values) | Resolved::Reference(values) => rng.pick(values).clone(),
        }
    }
}

fn random_day(from: i64, to: i64, rng: &mut Rng) -> i64 {
    from + rng.below((to - from + 1) as u64) as i64
}

/// `days` 是从 1970-01-01 起的天数。
fn day_text(days: i64) -> String {
    chrono::DateTime::from_timestamp(days * 86_400, 0)
        .map(|at| at.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string())
}

fn uuid_v4(rng: &mut Rng) -> String {
    let mut bytes = [0u8; 16];
    for chunk in bytes.chunks_mut(8) {
        chunk.copy_from_slice(&rng.next_u64().to_be_bytes()[..chunk.len()]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

const SURNAMES: [&str; 50] = [
    "王", "李", "张", "刘", "陈", "杨", "黄", "赵", "吴", "周", "徐", "孙", "马", "朱", "胡", "郭",
    "何", "林", "罗", "高", "郑", "梁", "谢", "宋", "唐", "许", "邓", "冯", "韩", "曹", "曾", "彭",
    "萧", "蔡", "潘", "田", "董", "袁", "于", "余", "叶", "蒋", "杜", "苏", "魏", "程", "吕", "丁",
    "沈", "任",
];
const GIVEN: [&str; 53] = [
    "伟", "芳", "娜", "敏", "静", "丽", "强", "磊", "军", "洋", "勇", "艳", "杰", "娟", "涛", "明",
    "超", "霞", "平", "刚", "华", "飞", "鑫", "波", "斌", "宇", "浩", "凯", "文", "欣", "婷", "玉",
    "兰", "梅", "晨", "阳", "思", "雨", "子", "轩", "琪", "颖", "慧", "佳", "俊", "健", "宁", "泽",
    "瑞", "祥", "博", "乐", "嘉",
];
/// 示例专用的域名（RFC 2606 / RFC 6761 留给示例和测试的）：不会真的是谁的邮箱。
const DOMAINS: [&str; 4] = ["example.com", "example.org", "example.net", "example.test"];

/// 编译好的一次生成：每一列的目标下标、名字、类型和规则。
#[derive(Debug, Clone)]
pub(crate) struct Compiled {
    pub rows: u64,
    pub seed: String,
    /// 要写的列：目标表里列的下标。
    pub columns: Vec<usize>,
    pub names: Vec<String>,
    pub kinds: Vec<CellKind>,
    /// 留空的百分比。
    pub null_percent: Vec<u32>,
    pub rules: Vec<Resolved>,
}

fn integer(text: &str, what: &str, column: &str) -> Result<i128, AppError> {
    text.trim()
        .parse::<i128>()
        .map_err(|_| invalid(format!("「{column}」的{what}不是整数：{text}")))
}

/// `YYYY-MM-DD` → 从 1970-01-01 起的天数。
fn day(text: &str, what: &str, column: &str) -> Result<i64, AppError> {
    let not_a_date = || {
        invalid(format!(
            "「{column}」的{what}要写成 2026-01-31 这样的日期：{text}"
        ))
    };
    let date =
        chrono::NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").map_err(|_| not_a_date())?;
    // 年份限定在 4 位：生成的值是 YYYY-MM-DD，年份更长或带负号的写出来对不上目标列的类型。
    // 1970-01-01 是公元纪年的第 719163 天
    match date.year() {
        1000..=9999 => Ok(i64::from(date.num_days_from_ce()) - 719_163),
        _ => Err(not_a_date()),
    }
}

/// 把一条规则编译成能出值的样子。`rows` 是这一次要生成的行数（序列要看得到最后一行还在不在范围内）；
/// `reference` 给出"引用另一张表的值"要的候选值。
fn resolve(
    column: &str,
    rule: &ColumnRule,
    rows: u64,
    reference: Lookup<'_>,
) -> Result<Resolved, AppError> {
    let number = |text: &str, what: &str| integer(text, what, column);
    Ok(match &rule.generator {
        Generator::Skip => return Err(invalid(format!("「{column}」没有选生成规则"))),
        Generator::Fixed { value } => {
            if value.chars().count() > MAX_FIXED_CHARS {
                return Err(invalid(format!(
                    "「{column}」的固定值太长（最多 {MAX_FIXED_CHARS} 个字符）"
                )));
            }
            Resolved::Fixed(value.clone())
        }
        Generator::Sequence { start, step } => {
            let start = number(start, "起点")?;
            let step = number(step, "步长")?;
            // 步长可以是很大的数：乘上去、加起来都可能超出 128 位，所以用会检查的运算。
            // 值以文本交给服务器，由服务器按列的类型解析：超出 64 位整数的话任何一种数据库都存不下
            let too_far = || {
                invalid(format!(
                    "「{column}」的序列超出了 64 位整数的范围（第 1 行是 {start}，步长 {step}，共 {rows} 行）"
                ))
            };
            let last = step
                .checked_mul(i128::from(rows.saturating_sub(1)))
                .and_then(|product| start.checked_add(product))
                .ok_or_else(too_far)?;
            if start < i128::from(i64::MIN)
                || start > i128::from(i64::MAX)
                || last < i128::from(i64::MIN)
                || last > i128::from(i64::MAX)
            {
                return Err(too_far());
            }
            Resolved::Sequence(start, step)
        }
        Generator::IntRange { min, max } => {
            let min = number(min, "最小值")?;
            let max = number(max, "最大值")?;
            if min > max {
                return Err(invalid(format!(
                    "「{column}」的最小值 {min} 比最大值 {max} 大"
                )));
            }
            if min < i128::from(i64::MIN) || max > i128::from(i64::MAX) {
                return Err(invalid(format!("「{column}」的范围超出了 64 位整数")));
            }
            Resolved::IntRange(min, max)
        }
        Generator::FloatRange { min, max, digits } => {
            let parse = |text: &str, what: &str| {
                text.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| invalid(format!("「{column}」的{what}不是数值：{text}")))
            };
            let min = parse(min, "最小值")?;
            let max = parse(max, "最大值")?;
            if min > max {
                return Err(invalid(format!("「{column}」的最小值比最大值大")));
            }
            if *digits > MAX_DIGITS {
                return Err(invalid(format!(
                    "「{column}」的小数位数最多 {MAX_DIGITS} 位"
                )));
            }
            Resolved::FloatRange(min, max, *digits)
        }
        Generator::Text {
            min_len,
            max_len,
            alphabet,
        } => {
            if *min_len == 0 || *max_len < *min_len || *max_len as usize > MAX_TEXT_LEN {
                return Err(invalid(format!(
                    "「{column}」的文本长度要在 1 到 {MAX_TEXT_LEN} 之间，最短不能比最长长"
                )));
            }
            Resolved::Text(*min_len, *max_len, *alphabet)
        }
        Generator::Name => Resolved::Name,
        Generator::Email => Resolved::Email,
        Generator::Uuid => Resolved::Uuid,
        Generator::Bool { true_percent } => {
            if *true_percent > 100 {
                return Err(invalid(format!("「{column}」为真的比例要在 0 到 100 之间")));
            }
            Resolved::Bool(*true_percent)
        }
        Generator::Date { from, to } => {
            let (from, to) = (day(from, "起始日期", column)?, day(to, "结束日期", column)?);
            if from > to {
                return Err(invalid(format!("「{column}」的起始日期比结束日期晚")));
            }
            Resolved::Date(from, to)
        }
        Generator::DateTime { from, to } => {
            let (from, to) = (day(from, "起始日期", column)?, day(to, "结束日期", column)?);
            if from > to {
                return Err(invalid(format!("「{column}」的起始日期比结束日期晚")));
            }
            Resolved::DateTime(from, to)
        }
        Generator::Pick { values } => {
            if values.is_empty() || values.len() > MAX_PICK {
                return Err(invalid(format!(
                    "「{column}」要在 1 到 {MAX_PICK} 个值里挑，现在给了 {} 个",
                    values.len()
                )));
            }
            if values
                .iter()
                .any(|value| value.chars().count() > MAX_PICK_CHARS)
            {
                return Err(invalid(format!(
                    "「{column}」里有的值超过 {MAX_PICK_CHARS} 个字符"
                )));
            }
            Resolved::Pick(values.clone())
        }
        Generator::Reference {
            table,
            column: referenced,
        } => Resolved::Reference(reference(table, referenced)?),
    })
}

/// 把一次生成的规则对着目标表的列编译好。这里的检查都在生成之前（"引用"的候选值由 `reference` 当场去读）。
///
/// `names`、`nullable`、`generated`、`kinds` 是目标表各列的名字、可不可为空、是不是生成列、类型。
pub(crate) fn compile(
    request: &GenerateRequest,
    names: &[String],
    nullable: &[bool],
    generated: &[bool],
    kinds: &[CellKind],
    reference: Lookup<'_>,
) -> Result<Compiled, AppError> {
    if request.rows == 0 || request.rows > MAX_ROWS {
        return Err(invalid(format!(
            "一次生成 1 到 {MAX_ROWS} 行（这次是 {} 行）：要更多请分几次生成",
            request.rows
        )));
    }
    if request.columns.len() != names.len() {
        return Err(invalid(format!(
            "规则与目标表的列对不上（规则 {} 条，表有 {} 列），目标表可能变了，请重新打开",
            request.columns.len(),
            names.len()
        )));
    }
    let seed = match request.seed.as_deref() {
        None => uuid::Uuid::new_v4().simple().to_string(),
        Some(seed) => {
            if seed.chars().count() > MAX_SEED {
                return Err(invalid(format!("种子最多 {MAX_SEED} 个字符")));
            }
            seed.to_string()
        }
    };
    let mut compiled = Compiled {
        rows: request.rows,
        seed,
        columns: Vec::new(),
        names: Vec::new(),
        kinds: Vec::new(),
        null_percent: Vec::new(),
        rules: Vec::new(),
    };
    for (index, rule) in request.columns.iter().enumerate() {
        let Some(rule) = rule else {
            continue;
        };
        if matches!(rule.generator, Generator::Skip) {
            continue;
        }
        if generated[index] {
            return Err(invalid(format!(
                "「{}」是生成列，不能直接写入",
                names[index]
            )));
        }
        if rule.null_percent > 100 {
            return Err(invalid(format!(
                "「{}」留空的比例要在 0 到 100 之间",
                names[index]
            )));
        }
        if rule.null_percent > 0 && !nullable[index] {
            return Err(invalid(format!("「{}」不允许为空，不能留空", names[index])));
        }
        let resolved = resolve(&names[index], rule, request.rows, reference)?;
        compiled.columns.push(index);
        compiled.names.push(names[index].clone());
        compiled.kinds.push(kinds[index]);
        compiled.null_percent.push(rule.null_percent);
        compiled.rules.push(resolved);
    }
    if compiled.columns.is_empty() {
        return Err(invalid("没有选择要生成的列"));
    }
    Ok(compiled)
}

/// 造出前 `limit` 行，每一格按目标列的类型校验后交给 `sink`。对不上的地方逐处记下来（最多
/// [`MAX_PROBLEMS`] 处）：第几行、哪一列、什么值、为什么。有一处对不上，这一批就不算数。
pub(crate) fn generate(
    compiled: &Compiled,
    limit: u64,
    mut sink: impl FnMut(&[DbCell]) -> Result<(), AppError>,
) -> Result<(), Vec<ImportProblem>> {
    let mut rng = Rng::new(&compiled.seed);
    let mut problems: Vec<ImportProblem> = Vec::new();
    let mut row: Vec<DbCell> = Vec::with_capacity(compiled.columns.len());
    for index in 0..limit {
        row.clear();
        let mut bad = false;
        for (at, rule) in compiled.rules.iter().enumerate() {
            let null_percent = compiled.null_percent[at];
            let text = (null_percent == 0 || rng.below(100) >= u64::from(null_percent))
                .then(|| rule.value(index, &mut rng));
            match typed_cell(compiled.kinds[at], text.as_deref()) {
                Ok(cell) => row.push(cell),
                Err(reason) => {
                    bad = true;
                    if problems.len() < MAX_PROBLEMS {
                        problems.push(ImportProblem {
                            row: index + 1,
                            column: compiled.names[at].clone(),
                            value: text.as_deref().map(|text| cut(text, PROBLEM_CHARS)),
                            // 问题列表里自己写明了是哪一列，去掉"单元格的值无效："这个前缀
                            reason: reason
                                .strip_prefix("单元格的值无效：")
                                .unwrap_or(&reason)
                                .to_string(),
                        });
                    }
                }
            }
        }
        if bad {
            continue;
        }
        if let Err(err) = sink(&row) {
            // 暂存写不下去（比如超过了大小上限）：当作出错，带上后端给的原因
            problems.push(ImportProblem {
                row: index + 1,
                column: String::new(),
                value: None,
                reason: err.message,
            });
            return Err(problems);
        }
        if problems.len() >= MAX_PROBLEMS {
            break;
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// 预览的前几行。要的行数不到 [`PREVIEW_ROWS`] 时就只有要的那几行。
pub(crate) fn preview_of(compiled: &Compiled) -> Result<GeneratePreview, Vec<ImportProblem>> {
    let mut sample: Vec<Vec<Option<String>>> = Vec::new();
    generate(compiled, compiled.rows.min(PREVIEW_ROWS as u64), |row| {
        sample.push(row.iter().map(|cell| cell.value.clone()).collect());
        Ok(())
    })?;
    Ok(GeneratePreview {
        seed: compiled.seed.clone(),
        columns: compiled.names.clone(),
        sample,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(rules: Vec<Option<ColumnRule>>, rows: u64) -> GenerateRequest {
        GenerateRequest {
            table: "t".to_string(),
            rows,
            mode: LoadMode::Append,
            columns: rules,
            seed: Some("种子".to_string()),
        }
    }

    fn rule(generator: Generator) -> Option<ColumnRule> {
        Some(ColumnRule {
            generator,
            null_percent: 0,
        })
    }

    fn shape(count: usize) -> (Vec<String>, Vec<bool>, Vec<bool>) {
        (
            (0..count).map(|index| format!("c{index}")).collect(),
            vec![true; count],
            vec![false; count],
        )
    }

    fn compiled_of(request: &GenerateRequest, kinds: &[CellKind], nullable: &[bool]) -> Compiled {
        let (names, _, generated) = shape(kinds.len());
        compile(request, &names, nullable, &generated, kinds, &|_, _| {
            Ok(vec!["ref".to_string()])
        })
        .unwrap()
    }

    /// 造 `request.rows` 行，返回每一格的文本。
    fn rows_of(
        request: &GenerateRequest,
        kinds: &[CellKind],
        nullable: &[bool],
    ) -> Vec<Vec<Option<String>>> {
        let compiled = compiled_of(request, kinds, nullable);
        let mut out = Vec::new();
        generate(&compiled, request.rows, |row| {
            out.push(row.iter().map(|cell| cell.value.clone()).collect());
            Ok(())
        })
        .unwrap();
        out
    }

    #[test]
    fn the_same_seed_gives_the_same_rows_and_another_seed_gives_others() {
        let kinds = [CellKind::Int, CellKind::Text, CellKind::Bool];
        let nullable = [false, false, false];
        let request = request(
            vec![
                rule(Generator::IntRange {
                    min: "0".to_string(),
                    max: "9".to_string(),
                }),
                rule(Generator::Text {
                    min_len: 3,
                    max_len: 8,
                    alphabet: Alphabet::Letters,
                }),
                rule(Generator::Bool { true_percent: 50 }),
            ],
            200,
        );
        let first = rows_of(&request, &kinds, &nullable);
        let again = rows_of(&request, &kinds, &nullable);
        assert_eq!(first, again);
        let mut other = request.clone();
        other.seed = Some("另一个种子".to_string());
        assert_ne!(first, rows_of(&other, &kinds, &nullable));
        let mut trues = 0;
        for row in &first {
            let number: i64 = row[0].as_deref().unwrap().parse().unwrap();
            assert!((0..=9).contains(&number));
            let length = row[1].as_deref().unwrap().chars().count();
            assert!((3..=8).contains(&length));
            assert!(matches!(row[2].as_deref(), Some("true") | Some("false")));
            trues += u32::from(row[2].as_deref() == Some("true"));
        }
        // 各占一半左右：200 行里 true 在 70–130 之间
        assert!((70..=130).contains(&trues), "true 有 {trues} 个");
    }

    #[test]
    fn a_preview_has_no_more_rows_than_were_asked_for() {
        let rules = vec![
            rule(Generator::Sequence {
                start: "1".to_string(),
                step: "1".to_string(),
            }),
            None,
        ];
        let compiled = compiled_of(
            &request(rules.clone(), 3),
            &[CellKind::Int, CellKind::Text],
            &[true; 2],
        );
        let preview = preview_of(&compiled).unwrap();
        assert_eq!(
            preview
                .sample
                .iter()
                .map(|row| row[0].clone())
                .collect::<Vec<_>>(),
            [
                Some("1".to_string()),
                Some("2".to_string()),
                Some("3".to_string())
            ]
        );
        // 要的行数够了才是 5 行
        let compiled = compiled_of(
            &request(rules, 40),
            &[CellKind::Int, CellKind::Text],
            &[true; 2],
        );
        assert_eq!(preview_of(&compiled).unwrap().sample.len(), PREVIEW_ROWS);
    }

    #[test]
    fn referenced_values_are_sorted_capped_and_never_empty() {
        let cell = |value: &str| DbCell {
            kind: CellKind::Text,
            value: Some(value.to_string()),
        };
        // 排好序（按码点）：不跟着读回来的次序
        let values = candidates(
            vec![vec![cell("乙")], vec![cell("甲")], vec![cell("丙")]],
            "「t」的「c」",
        )
        .unwrap();
        assert_eq!(values, ["丙", "乙", "甲"]);
        // 一个值都没有：空表、只有 NULL
        let rows = [
            Vec::new(),
            vec![vec![DbCell {
                kind: CellKind::Null,
                value: None,
            }]],
        ];
        for rows in rows {
            let err = candidates(rows, "「t」的「c」").unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);
            assert_eq!(err.message, "「t」的「c」里一个值都没有，没法引用");
        }
        // 恰好到上限可以，多一个就不行——不悄悄只取前面的一部分
        let counted = |count: u64| {
            (0..count)
                .map(|index| vec![cell(&index.to_string())])
                .collect::<Vec<_>>()
        };
        assert_eq!(
            candidates(counted(MAX_REFERENCE_VALUES), "「t」的「c」")
                .unwrap()
                .len() as u64,
            MAX_REFERENCE_VALUES
        );
        let err = candidates(counted(MAX_REFERENCE_VALUES + 1), "「t」的「c」").unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(
            err.message
                .starts_with("「t」的「c」里不同的值超过 100000 个，没法都当候选值"),
            "{}",
            err.message
        );
    }

    #[test]
    fn every_bound_on_the_rules_is_checked_before_anything_is_generated() {
        let one = |generator: Generator| {
            let (names, nullable, generated) = shape(1);
            compile(
                &request(vec![rule(generator)], 10),
                &names,
                &nullable,
                &generated,
                &[CellKind::Text],
                &|_, _| Ok(vec!["ref".to_string()]),
            )
            .map(|_| ())
            .unwrap_err()
            .message
        };
        // 整数：要是整数、在 64 位之内
        assert!(one(Generator::Sequence {
            start: "一".to_string(),
            step: "1".to_string()
        })
        .contains("不是整数"));
        for (min, max) in [("1", "9223372036854775808"), ("-9223372036854775809", "1")] {
            assert!(one(Generator::IntRange {
                min: min.to_string(),
                max: max.to_string()
            })
            .contains("超出了 64 位整数"));
        }
        // 小数：最小值不比最大值大；小数位数有上限；inf、十六进制不算数值
        let float = |min: &str, max: &str, digits: u32| Generator::FloatRange {
            min: min.to_string(),
            max: max.to_string(),
            digits,
        };
        assert!(one(float("2", "1", 2)).contains("最小值比最大值大"));
        assert!(one(float("0", "1", MAX_DIGITS + 1)).contains("小数位数最多"));
        assert!(one(float("inf", "1", 2)).contains("不是数值"));
        assert!(one(float("0x10", "1", 2)).contains("不是数值"));
        // 文本：最短至少 1、最长不超过上限
        assert!(one(Generator::Text {
            min_len: 0,
            max_len: 3,
            alphabet: Alphabet::Letters
        })
        .contains("长度"));
        assert!(one(Generator::Text {
            min_len: 1,
            max_len: MAX_TEXT_LEN as u32 + 1,
            alphabet: Alphabet::Letters
        })
        .contains("长度"));
        // 从一组值里挑：个数与每个值的长度都有上限
        assert!(one(Generator::Pick {
            values: vec!["甲".to_string(); MAX_PICK + 1]
        })
        .contains("1 到"));
        assert!(one(Generator::Pick {
            values: vec!["x".repeat(MAX_PICK_CHARS + 1)]
        })
        .contains("超过"));
        // 固定值：太长的不收
        assert!(one(Generator::Fixed {
            value: "x".repeat(MAX_FIXED_CHARS + 1)
        })
        .contains("固定值太长"));
        // 日期时间：结束不早于起始；日期要真实存在
        assert!(one(Generator::DateTime {
            from: "2026-03-01".to_string(),
            to: "2026-02-01".to_string()
        })
        .contains("起始日期比结束日期晚"));
        assert!(one(Generator::DateTime {
            from: "2026-02-30".to_string(),
            to: "2026-03-01".to_string()
        })
        .contains("这样的日期"));
        // 留空的比例：0 到 100
        let (names, nullable, generated) = shape(1);
        let err = compile(
            &request(
                vec![Some(ColumnRule {
                    generator: Generator::Uuid,
                    null_percent: 101,
                })],
                3,
            ),
            &names,
            &nullable,
            &generated,
            &[CellKind::Uuid],
            &|_, _| Ok(vec![]),
        )
        .unwrap_err();
        assert!(
            err.message.contains("留空的比例要在 0 到 100 之间"),
            "{}",
            err.message
        );
    }

    #[test]
    fn an_integer_range_spanning_all_64_bits_is_not_silently_collapsed() {
        let kinds = [CellKind::Int];
        let request = request(
            vec![rule(Generator::IntRange {
                min: i64::MIN.to_string(),
                max: i64::MAX.to_string(),
            })],
            300,
        );
        let rows = rows_of(&request, &kinds, &[true]);
        let values: Vec<i64> = rows
            .iter()
            .map(|row| row[0].as_deref().unwrap().parse().unwrap())
            .collect();
        let distinct: std::collections::BTreeSet<i64> = values.iter().copied().collect();
        // 没有被截成一个常数：三百个值几乎各不相同，也离最小值很远（种子是固定的，这个结果每次一样）
        assert!(distinct.len() > 290, "{} 个不同的值", distinct.len());
        assert!(
            *values.iter().min().unwrap() > i64::MIN + (1 << 40),
            "{}",
            values.iter().min().unwrap()
        );
        assert!(values.iter().any(|value| *value > 0) && values.iter().any(|value| *value < 0));
    }

    #[test]
    fn a_sequence_that_overflows_128_bits_is_refused_like_any_other_overflow() {
        let (names, nullable, generated) = shape(1);
        let err = compile(
            &request(
                vec![rule(Generator::Sequence {
                    start: i128::MAX.to_string(),
                    step: i128::MAX.to_string(),
                })],
                10,
            ),
            &names,
            &nullable,
            &generated,
            &[CellKind::Int],
            &|_, _| Ok(vec![]),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(
            err.message.contains("序列超出了 64 位整数的范围"),
            "{}",
            err.message
        );

        // 乘出来超出 128 位、绕回来的那一头正好落在 64 位里面：照样按溢出拒绝，
        // 不能拿绕回来的数去比范围（那样就会放行一个到第二行就存不下的序列）
        let err = compile(
            &request(
                vec![rule(Generator::Sequence {
                    start: "0".to_string(),
                    step: i128::MAX.to_string(),
                })],
                3,
            ),
            &names,
            &nullable,
            &generated,
            &[CellKind::Int],
            &|_, _| Ok(vec![]),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(
            err.message.contains("序列超出了 64 位整数的范围"),
            "{}",
            err.message
        );
    }

    #[test]
    fn dates_stay_inside_four_digit_years_and_a_staging_failure_is_not_called_a_type_problem() {
        let (names, nullable, generated) = shape(1);
        let one = |generator: Generator| {
            compile(
                &request(vec![rule(generator)], 10),
                &names,
                &nullable,
                &generated,
                &[CellKind::Text],
                &|_, _| Ok(vec![]),
            )
            .map(|_| ())
            .unwrap_err()
            .message
        };
        // 年份不是 4 位的日期：解析得出也不收——生成的值过不了目标列的类型
        assert!(one(Generator::Date {
            from: "0999-12-31".to_string(),
            to: "1000-01-01".to_string(),
        })
        .contains("起始日期要写成"));
        assert!(one(Generator::DateTime {
            from: "2026-01-01".to_string(),
            to: "+10000-01-01".to_string(),
        })
        .contains("结束日期要写成"));
        // 暂存写不下去：说成"没能全部放进暂存"，不说成对不上类型
        let problem = ImportProblem {
            row: 3,
            column: String::new(),
            value: None,
            reason: "要写入的数据太大，超过暂存的上限".to_string(),
        };
        let err = generated_error(vec![problem]);
        assert_eq!(err.code, ErrorCode::Validation);
        assert_eq!(
            err.message,
            "生成的数据没能全部放进暂存：要写入的数据太大，超过暂存的上限。没有执行任何操作"
        );
    }

    /// 钉住一组样例：浏览器预览的替身（`mockGenerate.ts`）照同样的规则、种子算出来必须是这几行
    /// （冒烟页对着示例库的 customers 核对同一组）。哪一边改了随机数、取小数的位数或者规则，
    /// 这里或者冒烟会变红——两边要一起改。
    /// 浏览器预览的替身（`mockGenerate.ts`）照同样的规则、种子算出来必须是这两组行：
    /// `scripts/check-mock-parity.mjs` 拿这里的常量去比对。哪一边改了随机数、取数的次序或者规则，
    /// 这里或者那个脚本会变红——两边要一起改。
    #[test]
    fn preview_sample_is_shared_with_the_browser_preview() {
        let sample_of = |seed: &str, rules: Vec<Option<ColumnRule>>, kinds: &[CellKind]| {
            let mut request = request(rules, 5);
            request.seed = Some(seed.to_string());
            let (names, _, generated) = shape(kinds.len());
            let compiled = compile(
                &request,
                &names,
                &vec![true; kinds.len()],
                &generated,
                kinds,
                &|_, _| Ok(vec!["丙".to_string(), "甲".to_string(), "乙".to_string()]),
            )
            .unwrap();
            let preview = preview_of(&compiled).unwrap();
            assert_eq!(preview.seed, seed);
            preview
                .sample
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| cell.as_deref().unwrap_or("\u{2400}"))
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect::<Vec<String>>()
        };
        // 第一组：示例库 customers 的几列（递增的整数、姓名、邮箱、小数、随机文本、日期时间）
        let first = sample_of(
            "种子-1",
            vec![
                rule(Generator::Sequence {
                    start: "1".to_string(),
                    step: "1".to_string(),
                }),
                rule(Generator::Name),
                rule(Generator::Email),
                rule(Generator::FloatRange {
                    min: "0".to_string(),
                    max: "100".to_string(),
                    digits: 2,
                }),
                None,
                None,
                rule(Generator::Text {
                    min_len: 5,
                    max_len: 12,
                    alphabet: Alphabet::Letters,
                }),
                rule(Generator::DateTime {
                    from: "2020-01-01".to_string(),
                    to: "2026-12-31".to_string(),
                }),
            ],
            &[
                CellKind::Int,
                CellKind::Text,
                CellKind::Text,
                CellKind::Float,
                CellKind::Json,
                CellKind::Bytes,
                CellKind::Text,
                CellKind::Text,
            ],
        );
        assert_eq!(
            first,
            [
                "1|许静|jqaqmkj13@example.com|14.89|oaefdfqfs|2022-11-28 15:38:12",
                "2|黄静嘉|exxulyxbbl6@example.test|7.53|qdaqdl|2025-11-21 19:18:43",
                "3|胡磊|ftqvrg97@example.org|73.32|wrmiidfqzni|2020-02-06 05:04:02",
                "4|黄嘉乐|fhrtmj56@example.org|72.61|ngpqmeastsro|2022-04-05 15:59:26",
                "5|程勇|qhdclj69@example.test|62.16|xeplyncrade|2021-04-20 02:10:04",
            ]
        );
        // 第二组：其余的规则（固定值、随机整数、另两种字符的随机文本、UUID、留空、布尔、日期、从一组值里挑）。
        // NULL 记作 ␀
        let second = sample_of(
            "种子-2",
            vec![
                rule(Generator::Fixed {
                    value: "固定".to_string(),
                }),
                rule(Generator::IntRange {
                    min: "-5".to_string(),
                    max: "9".to_string(),
                }),
                rule(Generator::Text {
                    min_len: 1,
                    max_len: 4,
                    alphabet: Alphabet::LettersDigits,
                }),
                rule(Generator::Text {
                    min_len: 3,
                    max_len: 6,
                    alphabet: Alphabet::Hex,
                }),
                rule(Generator::Uuid),
                Some(ColumnRule {
                    generator: Generator::Bool { true_percent: 30 },
                    null_percent: 40,
                }),
                rule(Generator::Date {
                    from: "2024-02-27".to_string(),
                    to: "2024-03-02".to_string(),
                }),
                rule(Generator::Pick {
                    values: vec!["甲".to_string(), "乙".to_string(), "丙".to_string()],
                }),
            ],
            &[CellKind::Text; 8],
        );
        assert_eq!(
            second,
            [
                "固定|9|t|3897|badbc524-1abc-4fe7-b3ce-4d6932678a68|\u{2400}|2024-03-02|丙",
                "固定|-2|o|5813|7e009984-0907-4a4a-9e30-f103b93cd2c7|false|2024-02-29|乙",
                "固定|6|jku|f2a445|f1f7ca2c-3434-4a13-bd06-e54f8f6126c5|\u{2400}|2024-02-28|乙",
                "固定|-1|4|394|e71f0b24-9d5d-493a-8c67-91f561a7a59a|\u{2400}|2024-02-28|甲",
                "固定|-2|37|394|cb778877-faf0-41c9-82e0-10e1e234ae01|\u{2400}|2024-03-02|甲",
            ]
        );
    }

    #[test]
    fn the_random_numbers_match_the_reference_implementation() {
        // 对照值由照参考实现（Blackman 与 Vigna 的 xoshiro256**）另写的一个程序算出：
        // 种子经 FNV-1a 与 SplitMix64 摊开成四个状态字
        let mut rng = Rng::new("种子-1");
        assert_eq!(
            [
                rng.next_u64(),
                rng.next_u64(),
                rng.next_u64(),
                rng.next_u64()
            ],
            [
                10_553_653_700_027_036_725,
                8_339_370_441_354_311_790,
                8_861_769_134_675_504_571,
                17_305_086_751_281_983_846
            ]
        );
        let mut rng = Rng::new("种子-1");
        let units: Vec<String> = (0..3).map(|_| format!("{:.17}", rng.unit())).collect();
        assert_eq!(
            units,
            [
                "0.14422942692289942",
                "0.90415635496777447",
                "0.96079493478801692"
            ]
        );
        let mut rng = Rng::new("种子-1");
        let picks: Vec<u64> = (0..12).map(|_| rng.below(100)).collect();
        assert_eq!(picks, [25, 90, 71, 46, 79, 8, 44, 86, 68, 20, 19, 13]);
    }

    #[test]
    fn sequences_count_up_and_every_kind_stays_inside_its_rules() {
        let kinds = [
            CellKind::Int,
            CellKind::Date,
            CellKind::DateTime,
            CellKind::Uuid,
            CellKind::Text,
            CellKind::Text,
            CellKind::Numeric,
            CellKind::Text,
            CellKind::Text,
            CellKind::Bool,
            CellKind::Bool,
        ];
        let nullable = [false; 11];
        let request = request(
            vec![
                rule(Generator::Sequence {
                    start: "100".to_string(),
                    step: "5".to_string(),
                }),
                rule(Generator::Date {
                    from: "2024-02-27".to_string(),
                    to: "2024-03-02".to_string(),
                }),
                rule(Generator::DateTime {
                    from: "2026-01-01".to_string(),
                    to: "2026-01-01".to_string(),
                }),
                rule(Generator::Uuid),
                rule(Generator::Name),
                rule(Generator::Email),
                rule(Generator::FloatRange {
                    min: "0.5".to_string(),
                    max: "1.5".to_string(),
                    digits: 3,
                }),
                rule(Generator::Text {
                    min_len: 4,
                    max_len: 4,
                    alphabet: Alphabet::Hex,
                }),
                rule(Generator::Pick {
                    values: vec!["甲".to_string(), "乙".to_string()],
                }),
                rule(Generator::Bool { true_percent: 100 }),
                rule(Generator::Bool { true_percent: 0 }),
            ],
            300,
        );
        let rows = rows_of(&request, &kinds, &nullable);
        let numbers: Vec<&str> = rows.iter().map(|row| row[0].as_deref().unwrap()).collect();
        assert_eq!(
            numbers[..7],
            ["100", "105", "110", "115", "120", "125", "130"]
        );
        let mut days = std::collections::BTreeSet::new();
        let mut names = std::collections::BTreeSet::new();
        let mut picks = std::collections::BTreeSet::new();
        for row in &rows {
            let date = row[1].as_deref().unwrap();
            assert!(*date >= *"2024-02-27" && *date <= *"2024-03-02", "{date}");
            days.insert(date.to_string());
            assert!(row[2].as_deref().unwrap().starts_with("2026-01-01 "));
            let uuid = row[3].as_deref().unwrap();
            assert_eq!(uuid.len(), 36, "{uuid}");
            assert_eq!(&uuid[14..15], "4");
            assert!(uuid.starts_with(|first: char| first.is_ascii_hexdigit()));
            let name = row[4].as_deref().unwrap();
            assert!((2..=3).contains(&name.chars().count()), "{name}");
            names.insert(name.to_string());
            // 域名只会是那几个留给示例用的
            assert!(
                [
                    "@example.com",
                    "@example.org",
                    "@example.net",
                    "@example.test"
                ]
                .iter()
                .any(|domain| row[5].as_deref().unwrap().ends_with(domain)),
                "{row:?}"
            );
            let decimal: f64 = row[6].as_deref().unwrap().parse().unwrap();
            assert!((0.5..=1.5).contains(&decimal));
            assert_eq!(row[7].as_deref().unwrap().len(), 4);
            assert!(row[7]
                .as_deref()
                .unwrap()
                .chars()
                .all(|c| c.is_ascii_hexdigit()));
            picks.insert(row[8].as_deref().unwrap().to_string());
            assert_eq!(row[9].as_deref(), Some("true"));
            assert_eq!(row[10].as_deref(), Some("false"));
        }
        // 范围里的五天都出现过；姓名不全是同一个；两个候选值都挑过
        assert_eq!(days.len(), 5, "{days:?}");
        assert!(names.len() > 20, "{} 个不同的姓名", names.len());
        assert_eq!(picks.len(), 2);
    }

    #[test]
    fn a_null_percentage_leaves_that_share_of_rows_empty_and_is_refused_on_a_required_column() {
        let kinds = [CellKind::Int];
        let request = request(
            vec![Some(ColumnRule {
                generator: Generator::IntRange {
                    min: "1".to_string(),
                    max: "9".to_string(),
                },
                null_percent: 100,
            })],
            10,
        );
        let rows = rows_of(&request, &kinds, &[true]);
        assert!(rows.iter().all(|row| row[0].is_none()));
        let mut some = request.clone();
        some.columns[0] = Some(ColumnRule {
            generator: Generator::IntRange {
                min: "1".to_string(),
                max: "9".to_string(),
            },
            null_percent: 50,
        });
        let rows = rows_of(&some, &kinds, &[true]);
        let empty = rows.iter().filter(|row| row[0].is_none()).count();
        assert!((1..9).contains(&empty), "10 行里空了 {empty} 行");
        let (names, _, generated) = shape(1);
        let err = compile(&request, &names, &[false], &generated, &kinds, &|_, _| {
            Ok(vec![])
        })
        .unwrap_err();
        assert!(err.message.contains("不允许为空"), "{}", err.message);
    }

    #[test]
    fn values_that_do_not_fit_the_column_are_reported_with_their_row_and_column() {
        let kinds = [CellKind::Int];
        let request = request(
            vec![rule(Generator::Text {
                min_len: 3,
                max_len: 3,
                alphabet: Alphabet::Letters,
            })],
            30,
        );
        let compiled = compiled_of(&request, &kinds, &[true]);
        let mut written = 0;
        let problems = generate(&compiled, 30, |_| {
            written += 1;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(problems.len(), MAX_PROBLEMS, "最多报 20 处");
        assert_eq!((problems[0].row, problems[0].column.as_str()), (1, "c0"));
        assert_eq!(problems[0].reason, "不是合法的 64 位整数");
        assert_eq!(written, 0, "对不上的行一行都不交出去");
        assert_eq!(problems[19].row, 20);
    }

    #[test]
    fn a_sink_failure_is_reported_as_a_problem() {
        let kinds = [CellKind::Int];
        let request = request(
            vec![rule(Generator::Sequence {
                start: "1".to_string(),
                step: "1".to_string(),
            })],
            5,
        );
        let compiled = compiled_of(&request, &kinds, &[true]);
        let problems = generate(&compiled, 5, |_| {
            Err(AppError::new(ErrorCode::Validation, "暂存超过了大小上限"))
        })
        .unwrap_err();
        assert_eq!(problems.len(), 1);
        assert_eq!(
            (problems[0].row, problems[0].reason.as_str()),
            (1, "暂存超过了大小上限")
        );
    }

    #[test]
    fn rules_are_checked_before_anything_is_generated() {
        let one = |generator: Generator| {
            let (names, nullable, generated) = shape(1);
            compile(
                &request(vec![rule(generator)], 10),
                &names,
                &nullable,
                &generated,
                &[CellKind::Text],
                &|_, _| Ok(vec!["ref".to_string()]),
            )
            .map(|_| ())
            .unwrap_err()
            .message
        };
        assert!(one(Generator::IntRange {
            min: "5".to_string(),
            max: "1".to_string(),
        })
        .contains("比最大值"));
        assert!(one(Generator::Sequence {
            start: "9223372036854775800".to_string(),
            step: "1".to_string(),
        })
        .contains("超出"));
        assert!(one(Generator::Text {
            min_len: 8,
            max_len: 3,
            alphabet: Alphabet::Hex,
        })
        .contains("长度"));
        assert!(one(Generator::Pick { values: Vec::new() }).contains("1 到"));
        assert!(one(Generator::Bool { true_percent: 101 }).contains("0 到 100"));
        assert!(one(Generator::Date {
            from: "2026-02-30".to_string(),
            to: "2026-03-01".to_string(),
        })
        .contains("这样的日期"));
        assert!(one(Generator::Date {
            from: "2026-03-01".to_string(),
            to: "2026-02-01".to_string(),
        })
        .contains("起始日期比结束日期晚"));
        assert!(one(Generator::FloatRange {
            min: "abc".to_string(),
            max: "1".to_string(),
            digits: 2,
        })
        .contains("不是数值"));
        // "引用"取不到候选值：原样报出来
        let (names, nullable, generated) = shape(1);
        let err = compile(
            &request(
                vec![rule(Generator::Reference {
                    table: "p".to_string(),
                    column: "id".to_string(),
                })],
                10,
            ),
            &names,
            &nullable,
            &generated,
            &[CellKind::Int],
            &|table, column| Err(invalid(format!("「{table}」的「{column}」里没有值"))),
        )
        .unwrap_err();
        assert_eq!(err.message, "「p」的「id」里没有值");

        let check = |rules: Vec<Option<ColumnRule>>, rows: u64, needle: &str| {
            let err = compile(
                &request(rules, rows),
                &names,
                &nullable,
                &generated,
                &[CellKind::Text],
                &|_, _| Ok(vec![]),
            )
            .unwrap_err();
            assert!(err.message.contains(needle), "{}", err.message);
        };
        check(vec![rule(Generator::Uuid)], 0, "1 到");
        check(vec![rule(Generator::Uuid)], MAX_ROWS + 1, "1 到");
        check(vec![], 3, "对不上");
        check(vec![rule(Generator::Skip)], 3, "没有选择");
        check(vec![None], 3, "没有选择");
        // 种子太长
        let mut long = request(vec![rule(Generator::Uuid)], 3);
        long.seed = Some("x".repeat(MAX_SEED + 1));
        let err = compile(
            &long,
            &names,
            &nullable,
            &generated,
            &[CellKind::Text],
            &|_, _| Ok(vec![]),
        )
        .unwrap_err();
        assert!(err.message.contains("种子最多"), "{}", err.message);
        // 生成列不能写
        let err = compile(
            &request(vec![rule(Generator::Uuid)], 3),
            &names,
            &nullable,
            &[true],
            &[CellKind::Text],
            &|_, _| Ok(vec![]),
        )
        .unwrap_err();
        assert!(err.message.contains("生成列"), "{}", err.message);
    }

    #[test]
    fn without_a_seed_one_is_made_up_and_comes_back_with_the_preview() {
        let kinds = [CellKind::Int];
        let mut request = request(
            vec![rule(Generator::Sequence {
                start: "7".to_string(),
                step: "1".to_string(),
            })],
            50,
        );
        request.seed = None;
        let first = compiled_of(&request, &kinds, &[true]);
        let second = compiled_of(&request, &kinds, &[true]);
        assert_ne!(first.seed, second.seed, "每次一个不一样的种子");
        assert!((16..=36).contains(&first.seed.len()));
        let preview = preview_of(&first).unwrap();
        assert_eq!(preview.seed, first.seed);
        assert_eq!(preview.columns, ["c0"]);
        // 预览就是这一批的前 5 行
        let rows = rows_of(
            &GenerateRequest {
                seed: Some(first.seed.clone()),
                ..request
            },
            &kinds,
            &[true],
        );
        let heads: Vec<Vec<Option<String>>> = rows[..5].to_vec();
        assert_eq!(preview.sample, heads);
        assert_eq!(preview.sample[0][0].as_deref(), Some("7"));
    }

    #[test]
    fn the_wire_format_matches_the_frontend_types() {
        let request: GenerateRequest = serde_json::from_value(serde_json::json!({
            "table": "public.t",
            "rows": 10,
            "mode": "append",
            "columns": [
                null,
                { "kind": "skip" },
                { "kind": "fixed", "value": "x", "nullPercent": 50 },
                { "kind": "int_range", "min": "1", "max": "9" },
                { "kind": "float_range", "min": "0", "max": "1", "digits": 2 },
                { "kind": "text", "minLen": 1, "maxLen": 4, "alphabet": "letters_digits" },
                { "kind": "sequence", "start": "1", "step": "2" },
                { "kind": "reference", "table": "public.p", "column": "id" },
                { "kind": "date_time", "from": "2020-01-01", "to": "2020-01-02" },
                { "kind": "bool", "truePercent": 30 }
            ],
            "seed": "s"
        }))
        .unwrap();
        assert!(request.columns[0].is_none());
        assert!(matches!(
            request.columns[1],
            Some(ColumnRule {
                generator: Generator::Skip,
                null_percent: 0
            })
        ));
        assert_eq!(
            request.columns[2],
            Some(ColumnRule {
                generator: Generator::Fixed {
                    value: "x".to_string()
                },
                null_percent: 50,
            })
        );
        assert!(matches!(
            &request.columns[6],
            Some(ColumnRule { generator: Generator::Sequence { start, step }, .. })
                if start == "1" && step == "2"
        ));
        assert!(matches!(
            &request.columns[5],
            Some(ColumnRule {
                generator: Generator::Text {
                    alphabet: Alphabet::LettersDigits,
                    min_len: 1,
                    max_len: 4
                },
                ..
            })
        ));
        assert!(matches!(
            &request.columns[8],
            Some(ColumnRule { generator: Generator::DateTime { from, to }, null_percent: 0 }) if from == "2020-01-01" && to == "2020-01-02"
        ));
        // 发出去的形状：字段名驼峰、标签 snake_case、留空的比例与规则平铺在一起
        let json = serde_json::to_value(&request.columns[2..3]).unwrap();
        assert_eq!(
            json,
            serde_json::json!([{ "kind": "fixed", "value": "x", "nullPercent": 50 }])
        );
        let json = serde_json::to_value(GeneratePreview {
            seed: "s".to_string(),
            columns: vec!["a".to_string()],
            sample: vec![vec![None, Some("x".to_string())]],
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "seed": "s", "columns": ["a"], "sample": [[null, "x"]] })
        );
    }
}
