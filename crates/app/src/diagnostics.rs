use regex::Regex;
use serde::Serialize;
use std::collections::VecDeque;
use std::fmt::{self, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// 日志中心环形缓冲容量（实施方案 §4.6：500 → 2000）。
const MAX_ENTRIES: usize = 2000;
const MAX_MESSAGE_BYTES: usize = 2048;

/// 日志里某一类错误出现了多少次。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ErrorCodeCount {
    pub code: String,
    pub count: u32,
}

/// 从一条日志里取结构化错误码。
///
/// 认两种写法：手写的 `code=PROXY_START_FAILED`，以及 tracing 字段
/// 用 Debug 打印出来的 `code="PROXY_START_FAILED"`。引号后面不是错误码就当没有。
fn error_code_in(message: &str) -> Option<String> {
    let rest = message.split("code=").nth(1)?;
    let rest = rest.trim_start_matches(['"', '\'']);
    let token: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || *ch == '_')
        .collect();
    // 至少要有一个字母，纯数字不是错误码。
    token
        .chars()
        .any(|ch| ch.is_ascii_uppercase())
        .then_some(token)
}

#[derive(Clone, Debug, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub timestamp: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}

#[derive(Default)]
struct Buffer {
    next_id: u64,
    entries: VecDeque<LogEntry>,
}

#[derive(Clone, Default)]
pub struct DiagnosticLog(Arc<Mutex<Buffer>>);

impl DiagnosticLog {
    /// 按级别与模块过滤。`target` 是子串匹配（`super` 可匹配所有 supervisor 日志）。
    pub fn entries(&self, min_level: &str, target: Option<&str>) -> Result<Vec<LogEntry>, String> {
        let threshold = level_rank(min_level).ok_or("未知日志级别")?;
        let needle = target.unwrap_or_default().trim().to_ascii_lowercase();
        let buffer = self.0.lock().unwrap();
        Ok(buffer
            .entries
            .iter()
            .filter(|entry| level_rank(&entry.level).unwrap_or(0) >= threshold)
            .filter(|entry| {
                needle.is_empty() || entry.target.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect())
    }

    /// 按错误码聚合（只统计 WARN 及以上）。
    ///
    /// 日志里的结构化错误形如 `code=PROXY_START_FAILED`，排障时逐条翻 2000 行
    /// 看不出「到底是哪一类在反复失败」。这里只数码、不回放原文：
    /// 次数多的排前面，同次数按错误码字典序，结果稳定可复现。
    pub fn error_code_counts(&self) -> Vec<ErrorCodeCount> {
        let buffer = self.0.lock().unwrap();
        let mut counts: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
        for entry in &buffer.entries {
            if level_rank(&entry.level).unwrap_or(0) < level_rank("WARN").unwrap_or(0) {
                continue;
            }
            if let Some(code) = error_code_in(&entry.message) {
                *counts.entry(code).or_insert(0) += 1;
            }
        }
        let mut out: Vec<ErrorCodeCount> = counts
            .into_iter()
            .map(|(code, count)| ErrorCodeCount { code, count })
            .collect();
        out.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then(left.code.cmp(&right.code))
        });
        out
    }

    /// 当前缓冲里出现过的模块名（去重排序），供界面做过滤下拉。
    pub fn targets(&self) -> Vec<String> {
        let buffer = self.0.lock().unwrap();
        let mut out: Vec<String> = buffer
            .entries
            .iter()
            .map(|entry| entry.target.clone())
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    fn push(&self, level: &str, target: &str, message: &str) {
        let message = redact(message);
        let mut buffer = self.0.lock().unwrap();
        buffer.next_id += 1;
        let id = buffer.next_id;
        if buffer.entries.len() == MAX_ENTRIES {
            buffer.entries.pop_front();
        }
        buffer.entries.push_back(LogEntry {
            id,
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            level: level.to_owned(),
            target: bounded(target, 128),
            message,
        });
    }
}

fn level_rank(level: &str) -> Option<u8> {
    match level.to_ascii_uppercase().as_str() {
        "TRACE" => Some(0),
        "DEBUG" => Some(1),
        "INFO" => Some(2),
        "WARN" => Some(3),
        "ERROR" => Some(4),
        _ => None,
    }
}

fn bounded(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

pub fn redact(text: &str) -> String {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| vec![
        Regex::new(r#"(?i)\b(?:authorization|proxy-authorization|cookie|set-cookie)[\s\"']*[:=]\s*[^\r\n]+"#).unwrap(),
        Regex::new(r#"(?i)[a-z][a-z0-9+.-]*://[^\s<>\"']+"#).unwrap(),
        Regex::new(r#"(?i)\b(?:password|passwd|pwd|secret|token|access[_-]?token|refresh[_-]?token|api[_-]?key|private[_-]?key|uuid)[\s\"']*[:=]\s*(?:\"[^\"]*\"|'[^']*'|[^\s,;}]+)"#).unwrap(),
        Regex::new(r"(?i)\b[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b").unwrap(),
        Regex::new(r"(?i)\b(?:bearer|basic)\s+[a-z0-9+/=_-]+").unwrap(),
        Regex::new(r"(?i)[a-z]:[\\/]users[\\/][^\\/\s]+").unwrap(),
    ]);
    let mut safe = text.to_owned();
    for pattern in patterns {
        safe = pattern.replace_all(&safe, "[redacted]").into_owned();
    }
    // Keep exported records single-line and free of terminal control sequences.
    safe = safe
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    bounded(&safe, MAX_MESSAGE_BYTES)
}

struct Fields(String);

impl Write for Fields {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let remaining = MAX_MESSAGE_BYTES.saturating_sub(self.0.len());
        self.0.push_str(&bounded(value, remaining));
        Ok(())
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let name = field.name().to_ascii_lowercase();
        if [
            "password",
            "passwd",
            "secret",
            "token",
            "authorization",
            "cookie",
            "uuid",
            "key",
            "url",
            "uri",
            "config",
        ]
        .iter()
        .any(|sensitive| name.contains(sensitive))
        {
            let _ = write!(self, " {}=[redacted]", field.name());
        } else if field.name() == "message" {
            let _ = write!(self, "{value:?}");
        } else {
            let _ = write!(self, " {}={value:?}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for DiagnosticLog {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let target = metadata.target();
        // Raw kernel output and third-party request traces may contain complete
        // configurations. They are intentionally not copied into the UI/export.
        if !target.starts_with("vane_")
            && !matches!(
                target,
                "health"
                    | "dispatcher"
                    | "supervisor"
                    | "manager"
                    | "scheduler"
                    | "updater"
                    | "connect"
            )
        {
            return;
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.push(metadata.level().as_str(), target, &fields.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn removes_common_credentials_urls_and_user_paths() {
        let safe = redact(
            r#"url=https://example.test/subscribe?token=hidden ss://secret@host password="two words" uuid=550e8400-e29b-41d4-a716-446655440000 C:\Users\alice\logs"#,
        );
        for private in [
            "example.test",
            "hidden",
            "secret@host",
            "two words",
            "550e8400",
            "alice",
        ] {
            assert!(!safe.contains(private), "{safe}");
        }
        assert!(!redact("Authorization: Bearer credentials").contains("credentials"));
        assert!(!redact("token=credentials").contains("credentials"));
    }

    #[test]
    fn bounded_ring_and_level_filter() {
        let log = DiagnosticLog::default();
        for index in 0..MAX_ENTRIES + 20 {
            log.push(
                if index % 2 == 0 { "WARN" } else { "INFO" },
                "health",
                &"x".repeat(5000),
            );
        }
        let entries = log.entries("INFO", None).unwrap();
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries[0].id, 21);
        assert!(entries
            .iter()
            .all(|entry| entry.message.len() <= MAX_MESSAGE_BYTES));
        assert_eq!(log.entries("WARN", None).unwrap().len(), MAX_ENTRIES / 2);
        assert!(log.entries("invalid", None).is_err());
    }

    #[test]
    fn layer_excludes_raw_kernel_output_and_masks_structured_secrets() {
        let log = DiagnosticLog::default();
        let subscriber = tracing_subscriber::registry().with(log.clone());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "kernel", "unstructured credentials");
            tracing::warn!(target: "health", password = "sensitive", "request failed");
        });
        let entries = log.entries("INFO", None).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].message.contains("request failed"));
        assert!(!entries[0].message.contains("sensitive"));
    }

    #[test]
    fn error_codes_are_counted_from_warn_and_above() {
        let log = DiagnosticLog::default();
        log.push("INFO", "health", "code=PROXY_START_FAILED 不该被计入");
        log.push(
            "WARN",
            "health",
            "启动失败 code=PROXY_START_FAILED hint=检查端口",
        );
        log.push("ERROR", "connect", "code=PROXY_START_FAILED");
        log.push("ERROR", "connect", "code=NO_USABLE_NODE");
        log.push("WARN", "health", "普通告警，没有错误码");
        log.push("ERROR", "health", "code=123 纯数字不是错误码");
        // tracing 字段用 Debug 打印，错误码两边会多一对引号。
        log.push("ERROR", "error", r#"启动失败 code="KERNEL_MISSING""#);

        assert_eq!(
            log.error_code_counts(),
            vec![
                ErrorCodeCount {
                    code: "PROXY_START_FAILED".into(),
                    count: 2,
                },
                ErrorCodeCount {
                    code: "KERNEL_MISSING".into(),
                    count: 1,
                },
                ErrorCodeCount {
                    code: "NO_USABLE_NODE".into(),
                    count: 1,
                },
            ]
        );
    }

    #[test]
    fn connect_target_is_captured_for_log_center() {
        // P-04：六段耗时写进日志中心，界面按模块过滤 target=connect 就能看到。
        // 白名单里漏了 "connect" 就只能在文件日志里查，验收等于没做。
        let log = DiagnosticLog::default();
        let subscriber = tracing_subscriber::registry().with(log.clone());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "connect", "连接耗时 总=1843ms 读元数据=7ms");
        });
        let entries = log.entries("INFO", None).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].target, "connect");
        assert!(log.targets().contains(&"connect".to_string()));
    }
}
