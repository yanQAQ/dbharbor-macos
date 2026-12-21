//! 脱敏：把密钥从即将离开 AI 模块的文字里抹掉。
//!
//! 后端至今没有任何日志输出，所以这里守的是每一个出口：返回给界面的报错和它的 `details`、
//! 落盘的记录。渠道的报错原文尤其要过一遍——有的网关会把收到的请求头原样回显。
//!
//! 两道防线：已知的密钥值逐个替换（发请求时带出去的 API Key 和每一个请求头的值），
//! 再按几种常见的密钥写法打码（`Bearer …`、`sk-…`、`api_key=…`、各家密钥的固定格式），
//! 万一密钥换了副样子回来（比如编成了 base64）也不至于原样露出去。

use std::fmt;

/// 打码后的样子。
pub const MASK: &str = "〈已隐藏〉";

/// 持有一组已知的密钥值。没有 `Debug`：派生出来的会把密钥原样打出来。
pub struct Redactor {
    /// 按长度从长到短：先替换长的密钥，免得短的先匹配、把长的截成认不出来的半截。
    secrets: Vec<String>,
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 只报有几把，不报是什么
        f.debug_struct("Redactor")
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut secrets: Vec<String> = secrets.into_iter().filter(|s| !s.is_empty()).collect();
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets.dedup();
        Self { secrets }
    }

    pub fn scrub(&self, text: &str) -> String {
        let mut out = text.to_string();
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), MASK);
            }
        }
        scrub_generic(&out)
    }

    /// 报错里引用渠道原文时用：先脱敏、再去掉控制字符、截到 `max_chars`。
    ///
    /// 次序不能反：先截断会把一个密钥截成半截，剩下的一半照样是泄漏。
    pub fn excerpt(&self, text: &str, max_chars: usize) -> String {
        truncate(&single_line(&self.scrub(text)), max_chars)
    }
}

/// 压成一行：换行、制表符都换成空格，连续的空白并成一个，控制字符去掉。
fn single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !out.is_empty();
        } else if pending_space {
            out.push(' ');
            out.push(ch);
            pending_space = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut cut: String = text.chars().take(max_chars).collect();
    if cut.len() == text.len() {
        return cut;
    }
    // 截断点落在打码记号中间时，把剩下的半截记号也去掉
    let partial = (1..MASK.chars().count()).rev().find_map(|n| {
        let prefix: String = MASK.chars().take(n).collect();
        cut.ends_with(prefix.as_str()).then_some(prefix.len())
    });
    if let Some(len) = partial {
        cut.truncate(cut.len() - len);
    }
    format!("{cut}…")
}

// ---------------------------------------------------------------------------
// 通用写法
// ---------------------------------------------------------------------------

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// `at` 是不是一个词的开头（前一个字节不是字母、数字、连字符、下划线）。
fn word_start(bytes: &[u8], at: usize) -> bool {
    at == 0 || !is_word(bytes[at - 1])
}

fn starts_with_ci(bytes: &[u8], word: &str) -> bool {
    bytes.len() >= word.len() && bytes[..word.len()].eq_ignore_ascii_case(word.as_bytes())
}

fn run_end(bytes: &[u8], keep: impl Fn(u8) -> bool) -> usize {
    let mut end = 0;
    while end < bytes.len() && keep(bytes[end]) {
        end += 1;
    }
    end
}

/// 一次打码：从当前位置起，先原样抄 `verbatim` 个字节，再写一个打码记号，
/// 一直到 `end`，最后补上 `suffix`（被换掉的带引号的值要把收尾的引号补回去）。
struct Masked {
    verbatim: usize,
    end: usize,
    suffix: &'static str,
}

const SECRET_NAMES: &[&str] = &[
    "proxy-authorization",
    "authorization",
    "x-goog-api-key",
    "x-api-key",
    "client_secret",
    "client-secret",
    "access_token",
    "access-token",
    "refresh_token",
    "refresh-token",
    "id_token",
    "id-token",
    "api_key",
    "apikey",
    "api-key",
    "password",
    "passwd",
    "pwd",
    "secret",
];

/// 值到这里为止（没加引号的值）。
fn is_value_byte(b: u8) -> bool {
    !b.is_ascii_whitespace() && !b"&,}\"';<>".contains(&b) && b != 0x7f
}

/// `bytes` 从当前位置起能不能打码；能的话说明怎么打。
fn mask_at(bytes: &[u8]) -> Option<Masked> {
    // `Authorization: Bearer …`、`Proxy-Authorization: Basic …`
    for scheme in ["bearer", "basic"] {
        if starts_with_ci(bytes, scheme) {
            let scheme_end = scheme.len();
            let token_start =
                scheme_end + run_end(&bytes[scheme_end..], |b| b == b' ' || b == b'\t');
            let token_end = token_start
                + run_end(&bytes[token_start..], |b| {
                    b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b)
                });
            // 至少 8 个字符才算记号，免得把 "Bearer the" 这种普通句子打掉
            if token_end - token_start >= 8 {
                return Some(Masked {
                    verbatim: token_start,
                    end: token_end,
                    suffix: "",
                });
            }
        }
    }

    // OpenAI / OpenRouter / DeepSeek / Moonshot / Anthropic：`sk-…`、`sk-ant-…`
    if starts_with_ci(bytes, "sk-") {
        let end = run_end(bytes, is_word);
        if end >= 16 {
            return Some(Masked {
                verbatim: 0,
                end,
                suffix: "",
            });
        }
    }
    // Google：`AIza` 加 35 个字符
    if starts_with_ci(bytes, "AIza") {
        let end = run_end(bytes, is_word);
        if end >= 39 {
            return Some(Masked {
                verbatim: 0,
                end,
                suffix: "",
            });
        }
    }
    // AWS：`AKIA` 加 16 个大写字母或数字
    if starts_with_ci(bytes, "AKIA") {
        let end = run_end(bytes, |b| b.is_ascii_uppercase() || b.is_ascii_digit());
        if end == 20 {
            return Some(Masked {
                verbatim: 0,
                end,
                suffix: "",
            });
        }
    }
    // GitHub：`ghp_…`、`gho_…` 等
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        if starts_with_ci(bytes, prefix) {
            let end = run_end(bytes, is_word);
            if end >= 40 {
                return Some(Masked {
                    verbatim: 0,
                    end,
                    suffix: "",
                });
            }
        }
    }
    // 智谱：32 位十六进制、一个点、16 位字母数字
    let hex_end = run_end(bytes, |b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    if hex_end == 32
        && bytes.get(32) == Some(&b'.')
        && run_end(&bytes[33..], |b| b.is_ascii_alphanumeric()) == 16
    {
        return Some(Masked {
            verbatim: 0,
            end: 49,
            suffix: "",
        });
    }

    // `api_key=…`、`"apiKey": "…"`、`X-Api-Key: …`
    let name_len = SECRET_NAMES
        .iter()
        .filter(|name| starts_with_ci(bytes, name))
        .map(|name| name.len())
        .max()?;
    let mut at = name_len;
    while matches!(bytes.get(at), Some(b'"' | b'\'' | b' ' | b'\t')) {
        at += 1;
    }
    let separator = *bytes.get(at)?;
    if separator != b'=' && separator != b':' {
        return None;
    }
    at += 1;
    while matches!(bytes.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    if bytes.get(at) == Some(&b'"') {
        // 带引号的值：找到没被转义的收尾引号
        let mut end = at + 1;
        while end < bytes.len() {
            match bytes[end] {
                b'\\' => end += 2,
                b'"' => {
                    if end > at + 1 {
                        return Some(Masked {
                            verbatim: at + 1,
                            end,
                            suffix: "\"",
                        });
                    }
                    return None;
                }
                _ => end += 1,
            }
        }
        None
    } else {
        // `Authorization: Bearer …`：值的第一个词是 scheme，密钥在它后面
        let value = &bytes[at..];
        let scheme = ["bearer", "basic"]
            .iter()
            .find(|scheme| starts_with_ci(value, scheme))
            .filter(|scheme| matches!(value.get(scheme.len()), Some(b' ' | b'\t')))
            .map(|scheme| scheme.len());
        let value_start = match scheme {
            Some(len) => at + len + run_end(&value[len..], |b| b == b' ' || b == b'\t'),
            None => at,
        };
        let end = value_start + run_end(&bytes[value_start..], is_value_byte);
        // 太短的不像是密钥（"a=b" 这种），不打
        (end - value_start >= 4).then_some(Masked {
            verbatim: value_start,
            end,
            suffix: "",
        })
    }
}

/// 不依赖具体密钥的通用规则。逐字节扫描，只在 ASCII 上做匹配，
/// 所以切出来的位置一定落在字符边界上（多字节字符的后续字节都 ≥ 0x80）。
pub fn scrub_generic(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let masked = if word_start(bytes, i) {
            mask_at(&bytes[i..])
        } else {
            None
        };
        match masked {
            Some(masked) => {
                out.push_str(&text[i..i + masked.verbatim]);
                out.push_str(MASK);
                out.push_str(masked.suffix);
                i += masked.end + masked.suffix.len();
            }
            None => {
                let step = match bytes[i] {
                    0..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
                out.push_str(&text[i..i + step]);
                i += step;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 仓库里不该有真的密钥。把源码、脚本、配置、文档逐行扫一遍，找几家渠道密钥的固定格式
    /// （前缀加一段足够长的字符）和私钥文件的开头。它挡的是手滑：把调试用的真密钥粘进了代码或文档。
    ///
    /// 例外只有一种：测试里故意照着真实格式写的假密钥，在那一行（或它上面一行）写上「假密钥」
    /// 两个字来说明。
    /// 这条扫描看不懂内容是真是假，只认形状——所以例外必须显式声明，而不是悄悄放行某个文件。
    #[test]
    fn no_real_provider_keys_are_committed() {
        /// （前缀，后面至少还要有这么多个字符）。长度取真实密钥的量级，测试里那些短的假货不会被误伤。
        const SHAPES: &[(&str, usize)] = &[
            ("sk-proj-", 40),
            ("sk-ant-", 40),
            ("AIza", 35),
            ("ghp_", 36),
            ("gho_", 36),
            ("ghu_", 36),
            ("ghs_", 36),
            ("ghr_", 36),
            ("github_pat_", 40),
            ("AKIA", 16),
            ("hf_", 34),
            ("xoxa-", 20),
            ("xoxb-", 20),
            ("xoxp-", 20),
            ("xoxr-", 20),
            ("xoxs-", 20),
        ];
        fn run_of(text: &str, keep: impl Fn(u8) -> bool) -> usize {
            text.bytes().take_while(|byte| keep(*byte)).count()
        }
        /// 这一行像不像藏着一把真密钥；像的话说出是哪一种（不回显内容）。
        const PEM_BEGIN: &str = "-----BEGIN ";
        const PEM_END: &str = "PRIVATE KEY-----";
        fn key_shape_in(line: &str) -> Option<&'static str> {
            if line.contains(PEM_BEGIN) && line.contains(PEM_END) {
                return Some("私钥文件");
            }
            for (prefix, least) in SHAPES {
                for (at, _) in line.match_indices(prefix) {
                    let rest = &line[at + prefix.len()..];
                    let run = run_of(rest, |byte| {
                        byte.is_ascii_alphanumeric() || b"._-".contains(&byte)
                    });
                    if run >= *least {
                        return Some("渠道密钥的固定格式");
                    }
                }
            }
            // DeepSeek：sk- 加 32 位十六进制
            for (at, _) in line.match_indices("sk-") {
                if run_of(&line[at + 3..], |byte| byte.is_ascii_hexdigit()) >= 32 {
                    return Some("sk- 加 32 位十六进制");
                }
            }
            // 智谱：32 位十六进制、一个点、再一串字母数字
            for (at, _) in line.match_indices('.') {
                let hex = run_of(&line[..at].chars().rev().collect::<String>(), |byte| {
                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                });
                if hex >= 32 && run_of(&line[at + 1..], |byte| byte.is_ascii_alphanumeric()) >= 16 {
                    return Some("32 位十六进制.字母数字");
                }
            }
            None
        }

        // 扫描器自己得先认得出真密钥。对照用的样例在运行时由几段拼成：这个文件的任何一行上
        // 都不该出现一把完整的（哪怕是假的）密钥，扫描器扫到自己时才不会绕不开例外
        let controls = [
            (
                format!(
                    "key = \"sk-proj-{}{}{}\"",
                    "AbCdEfGhIjKlMnOpQrStUvWx", "Yz0123456789", "AbCdEfGhIjKlMnOpQrStUvWx"
                ),
                "渠道密钥的固定格式",
            ),
            (
                format!("AIza{}", "SyA1234567890abcdefghijklmnopqrstuvw"),
                "渠道密钥的固定格式",
            ),
            (format!("AK{}", "IAABCDEFGHIJKLMNOP"), "渠道密钥的固定格式"),
            (format!("{PEM_BEGIN}RSA {PEM_END}"), "私钥文件"),
            (
                format!("sk-{}", "0123456789abcdef0123456789abcdef"),
                "sk- 加 32 位十六进制",
            ),
            (
                format!(
                    "{}.{}",
                    "0123456789abcdef0123456789abcdef", "AbCdEfGhIjKlMnOp"
                ),
                "32 位十六进制.字母数字",
            ),
        ];
        for (line, shape) in controls {
            assert_eq!(key_shape_in(&line), Some(shape), "{line}");
        }

        // 测试里那些短的假密钥、普通的标识符，不该被误伤
        for line in [
            "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx",
            "sk-ant-api03-AbCdEfGhIjKlMnOp",
            "sk-test-provider-key-not-in-any-file-00",
            "AKIAKEYID",
            "primary-key",
        ] {
            assert_eq!(key_shape_in(line), None, "{line}");
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("仓库根目录")
            .to_path_buf();
        let text_files = [
            "rs",
            "ts",
            "tsx",
            "js",
            "mjs",
            "cjs",
            "json",
            "toml",
            "md",
            "py",
            "sh",
            "yaml",
            "yml",
            "html",
            "css",
            "swift",
            "txt",
            "applescript",
        ];
        let skipped_dirs = ["target", "node_modules", ".git", "dist"];
        let mut found = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(directory) = stack.pop() {
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() {
                    if !skipped_dirs.contains(&name.as_str()) {
                        stack.push(path);
                    }
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                if text.len() > 4 << 20 || text.contains('\0') {
                    continue;
                }
                let is_text = path.extension().is_some_and(|extension| {
                    text_files.contains(&extension.to_string_lossy().as_ref())
                });
                if !is_text {
                    continue;
                }
                let mut previous = "";
                for (index, line) in text.lines().enumerate() {
                    let declared = line.contains("假密钥") || previous.contains("假密钥");
                    previous = line;
                    if declared {
                        continue;
                    }
                    if let Some(shape) = key_shape_in(line) {
                        let shown = path.strip_prefix(&root).unwrap_or(&path);
                        found.push(format!("{}:{} 像是{shape}", shown.display(), index + 1));
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "仓库里有像密钥的东西：\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn known_secrets_are_replaced_wherever_they_appear() {
        let redactor = Redactor::new([
            "sk-live-abcdef123456".to_string(),
            "tenant-secret-value".to_string(),
        ]);
        let text = "请求头是 Authorization: Bearer sk-live-abcdef123456，X-Tenant: tenant-secret-value，结尾 sk-live-abcdef123456";
        let scrubbed = redactor.scrub(text);
        assert!(!scrubbed.contains("sk-live-abcdef123456"), "{scrubbed}");
        assert!(!scrubbed.contains("tenant-secret-value"), "{scrubbed}");
        assert_eq!(scrubbed.matches(MASK).count(), 3, "{scrubbed}");
        // 没有密钥的文字原样不动
        assert_eq!(
            redactor.scrub("模型不存在，请检查名称"),
            "模型不存在，请检查名称"
        );
    }

    #[test]
    fn longer_secrets_go_first_and_overlapping_ones_are_not_left_behind() {
        let redactor = Redactor::new(["abc".to_string(), "abcdef".to_string(), "z".to_string()]);
        // 长的先替换：否则 "abcdef" 会被 "abc" 先截掉一半，剩下 "def" 认不出来
        assert_eq!(
            redactor.scrub("xxabcdefyy abc zz"),
            "xx〈已隐藏〉yy 〈已隐藏〉 〈已隐藏〉〈已隐藏〉"
        );
        assert_eq!(
            Redactor::new(["abc".to_string()]).scrub("xxabcdefyy"),
            "xx〈已隐藏〉defyy",
            "只登记了短的密钥时，长串里与它无关的后半截原样保留"
        );
        // 空的密钥不参与（否则每个字符之间都会插一个记号）
        assert_eq!(Redactor::new(["".to_string()]).scrub("abc"), "abc");
    }

    #[test]
    fn debug_output_never_shows_the_secrets() {
        let redactor = Redactor::new(["sk-live-abcdef123456".to_string()]);
        let debug = format!("{redactor:?}");
        assert!(!debug.contains("abcdef"), "{debug}");
        assert!(debug.contains("1"), "{debug}");
    }

    #[test]
    fn generic_key_shapes_are_masked_without_knowing_the_secret() {
        // 根据各供应商的长度约束生成占位值，仅用于本地脱敏单测。
        let google = format!("AIza{}", "x".repeat(35));
        let google_message = format!("Google: {google}");
        let google_header = format!("x-goog-api-key: {google}");
        let aws = format!("AWS AKIA{}", "0".repeat(16));
        let github = format!("token ghp_{} used", "x".repeat(36));
        let cases = [
            (
                "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
                "Authorization: Bearer 〈已隐藏〉",
            ),
            (
                "authorization: bearer AbCdEfGh12345678",
                "authorization: bearer 〈已隐藏〉",
            ),
            (
                "Proxy-Authorization: Basic dXNlcjpwYXNzd29yZA==",
                "Proxy-Authorization: Basic 〈已隐藏〉",
            ),
            (
                "Incorrect API key provided: sk-proj-AbCdEfGhIjKlMnOpQrStUvWx",
                "Incorrect API key provided: 〈已隐藏〉",
            ),
            (
                "key sk-ant-api03-AbCdEfGhIjKlMnOp rejected",
                "key 〈已隐藏〉 rejected",
            ),
            (
                // 假密钥
                google_message.as_str(),
                "Google: 〈已隐藏〉",
            ),
            // 假密钥
            (aws.as_str(), "AWS 〈已隐藏〉"),
            (
                // 假密钥
                github.as_str(),
                "token 〈已隐藏〉 used",
            ),
            (
                // 假密钥
                "智谱 0123456789abcdef0123456789abcdef.AbCdEfGhIjKlMnOp",
                "智谱 〈已隐藏〉",
            ),
            (
                r#"{"error":{"message":"bad api_key: mock_value"}}"#,
                r#"{"error":{"message":"bad api_key: 〈已隐藏〉"}}"#,
            ),
            (r#""api_key": "mock_value""#, r#""api_key": "〈已隐藏〉""#),
            (
                r#""apiKey":"mock_value","x":1"#,
                r#""apiKey":"〈已隐藏〉","x":1"#,
            ),
            ("X-Api-Key: mock_value", "X-Api-Key: 〈已隐藏〉"),
            (
                "https://a.example/v1?api_key=mock_value&x=1",
                "https://a.example/v1?api_key=〈已隐藏〉&x=1",
            ),
            ("?key=", "?key="),
            ("password=hunter42", "password=〈已隐藏〉"),
            ("PASSWORD: 密码是中文的", "PASSWORD: 〈已隐藏〉"),
            ("refresh_token=mock.test-1", "refresh_token=〈已隐藏〉"),
            (
                // 假密钥
                google_header.as_str(),
                "x-goog-api-key: 〈已隐藏〉",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(scrub_generic(text), expected, "{text}");
        }
    }

    #[test]
    fn ordinary_words_that_merely_look_like_keys_are_left_alone() {
        for text in [
            "primary key: users.id",
            "token usage: 123",
            "the secret to good SQL is practice",
            "password",
            "password: a=b",
            "api-key",
            "Bearer the access token",
            "x-api-key-version: 2",
            "client_secret: 'quoted'",
            "task-1234567890abcdef",
            "sk-short",
            "sk-是中文的密钥",
            "AKIAshort",
            "0123456789ABCDEF0123456789abcdef.0123456789012345",
            "ghp_short",
            "risk-assessment",
            "https://a.example/v1?api_key=",
        ] {
            assert_eq!(scrub_generic(text), text, "{text}");
        }
    }

    #[test]
    fn multi_byte_text_around_masks_survives() {
        let text = "中文 emoji 🚀 sk-abcdefghijklmnopqrstu 中文 🚀";
        let scrubbed = scrub_generic(text);
        assert_eq!(scrubbed, "中文 emoji 🚀 〈已隐藏〉 中文 🚀");
        let redactor = Redactor::new(["密码值".to_string()]);
        assert_eq!(redactor.scrub("前后密码值后面"), "前后〈已隐藏〉后面");
        assert_eq!(redactor.scrub("密码值密码值"), "〈已隐藏〉〈已隐藏〉");
    }

    #[test]
    fn scanning_never_splits_a_multi_byte_character() {
        // 逐字节扫描的每个位置都必须落在字符边界上，否则切片会 panic。
        // 在每个字符边界切开分别脱敏：切点不在密钥里时，拼回去与整体脱敏相同
        let text = "张三的 api_key: 张三密码123456 🚀 sk-abcdefghijklmnop 中文 emoji";
        let whole = scrub_generic(text);
        let first = text.find("api_key").unwrap();
        let second = text.find("sk-").unwrap();
        let inside_a_mask = |at: usize| {
            (first..first + "api_key: 张三密码123456".len()).contains(&at)
                || (second..second + "sk-abcdefghijklmnop".len()).contains(&at)
        };
        for cut in 0..=text.len() {
            if !text.is_char_boundary(cut) {
                continue;
            }
            let (a, b) = text.split_at(cut);
            let joined = format!("{}{}", scrub_generic(a), scrub_generic(b));
            if !inside_a_mask(cut) {
                assert_eq!(joined, whole, "{cut}");
            }
        }
        assert_eq!(scrub_generic(""), "");
    }

    #[test]
    fn excerpts_are_scrubbed_before_they_are_cut() {
        let redactor = Redactor::new(["sk-live-abcdef1234567890".to_string()]);
        // 密钥正好横在截断位置上：先脱敏再截断，不会露出半截
        let text = format!("{}.{}", "x".repeat(38), "sk-live-abcdef1234567890");
        let excerpt = redactor.excerpt(&text, 40);
        assert!(excerpt.ends_with('…'), "{excerpt}");
        assert!(
            !excerpt.contains("sk-live") && !excerpt.contains("abcdef"),
            "{excerpt}"
        );

        // 截断点落在打码记号中间时，半截的记号也去掉，不留下"〈已隐"这样的残片
        let text = format!("{}.{}", "x".repeat(20), "sk-live-abcdef1234567890");
        let excerpt = redactor.excerpt(&text, 24);
        assert_eq!(excerpt, format!("{}.…", "x".repeat(20)));

        // 截断点在记号之后时，它完整保留
        let excerpt = redactor.excerpt(&text, 40);
        assert!(excerpt.contains(MASK), "{excerpt}");
        assert!(!excerpt.contains("sk-live"), "{excerpt}");

        assert_eq!(redactor.excerpt("短文本", 40), "短文本");
        assert_eq!(redactor.excerpt("刚好四十个字符", 2), "刚好…");

        let noisy = "行1\r\n\t行2 \u{0}\u{1b}[31m行3\n\n";
        assert_eq!(redactor.excerpt(noisy, 100), "行1 行2 [31m行3");
        assert_eq!(redactor.excerpt("   ", 10), "");
        assert_eq!(
            redactor.excerpt("Bearer abcdefghijkl", 100),
            "Bearer 〈已隐藏〉"
        );
    }
}
