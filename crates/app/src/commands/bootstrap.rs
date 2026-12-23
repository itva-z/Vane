//! 首屏聚合、自检与数据维护命令（设计文档 §A2）——薄壳，编排见 [`crate::service::bootstrap`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use serde::Serialize;
use std::time::UNIX_EPOCH;
use tauri::State;

#[tauri::command]
pub async fn bootstrap(state: State<'_, AppState>) -> CommandResult<svc::BootstrapDto> {
    svc::bootstrap::bootstrap_snapshot(&state)
        .await
        .map_err(|e| CommandError::new("PROXY_STATE_FAILED", e))
}

/// 开机自启状态（默认关闭）。
#[tauri::command]
pub async fn get_autostart() -> crate::autostart::AutostartStatus {
    // 注册表读取是同步阻塞的：放到阻塞线程池，避免卡住 WebView2 的 UI 线程。
    tokio::task::spawn_blocking(crate::autostart::status)
        .await
        .unwrap_or_else(|_| crate::autostart::status())
}

/// 开启/关闭开机自启（写 HKCU Run 项，开机启动只驻留托盘）。
#[tauri::command]
pub async fn set_autostart(enabled: bool) -> CommandResult<String> {
    tokio::task::spawn_blocking(move || crate::autostart::set_enabled(enabled))
        .await
        .map_err(|e| CommandError::new("AUTOSTART_FAILED", format!("设置开机自启失败: {e}")))?
        .map_err(|e| CommandError::new("AUTOSTART_FAILED", e))
}

/// 重新跑一次自检（修复后刷新用）。
#[tauri::command]
pub async fn checkup(state: State<'_, AppState>) -> Result<Vec<crate::doctor::CheckItem>, String> {
    Ok(crate::doctor::run(&state).await)
}

/// 诊断页「当前生效配置」视图：原文 + 结构化摘要。
#[derive(Serialize)]
pub struct RuntimeConfigView {
    /// 内核实际加载的配置（凭据已脱敏）。
    pub yaml: String,
    /// 落盘时间（Unix 秒）：用来判断这份配置是不是本次连接刚生成的。
    pub generated_at: u64,
    /// 配置文件绝对路径，方便用户自己定位。
    pub path: String,
    pub summary: RuntimeConfigSummary,
}

/// 从 YAML 反解出来的关键事实。
///
/// 用户真正关心的是「端口是多少、DNS 用什么、规则有多少条」，
/// 而不是在几百行 YAML 里自己翻找；解析失败时给出全空的摘要，
/// 原文仍然可用。
#[derive(Serialize, Default)]
pub struct RuntimeConfigSummary {
    pub mixed_port: Option<u16>,
    pub log_level: Option<String>,
    pub allow_lan: Option<bool>,
    pub dns_mode: Option<String>,
    pub dns_nameservers: Vec<String>,
    pub tun_enabled: Option<bool>,
    pub proxy_count: usize,
    pub group_count: usize,
    pub rule_count: usize,
    pub rule_provider_count: usize,
}

/// 读取当前生效的内核配置（已脱敏的 YAML）及其摘要。
///
/// 回答「我到底在被怎么路由、用了什么 DNS」这个最基本的问题：
/// 配置由 `service::enhance::write_runtime_config` 在每次连接/热加载后落盘，
/// 密码/UUID/私钥已替换为占位符，可以直接展示给用户。
///
/// 未连接时文件不存在（停止代理会删除），返回 `None` 而不是报错——
/// 「没连接所以没有生效配置」是正常状态，不是故障。
#[tauri::command]
pub async fn get_runtime_config(
    state: State<'_, AppState>,
) -> Result<Option<RuntimeConfigView>, String> {
    let path = state.data_dir.join("configs").join("runtime-config.yaml");
    let yaml = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取生效配置失败: {error}")),
    };
    let generated_at = tokio::fs::metadata(&path)
        .await
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    Ok(Some(RuntimeConfigView {
        summary: summarize_runtime_config(&yaml),
        generated_at,
        path: path.display().to_string(),
        yaml,
    }))
}

fn summarize_runtime_config(yaml: &str) -> RuntimeConfigSummary {
    let Ok(doc) = serde_yaml::from_str::<serde_json::Value>(yaml) else {
        return RuntimeConfigSummary::default();
    };
    let dns = doc.get("dns");
    RuntimeConfigSummary {
        mixed_port: doc
            .get("mixed-port")
            .and_then(serde_json::Value::as_u64)
            .map(|port| port as u16),
        log_level: doc
            .get("log-level")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        allow_lan: doc.get("allow-lan").and_then(serde_json::Value::as_bool),
        dns_mode: dns
            .and_then(|dns| dns.get("enhanced-mode"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        dns_nameservers: dns
            .and_then(|dns| dns.get("nameserver"))
            .map(nameserver_list)
            .unwrap_or_default(),
        tun_enabled: doc
            .get("tun")
            .and_then(|tun| tun.get("enable"))
            .and_then(serde_json::Value::as_bool),
        proxy_count: array_len(doc.get("proxies")),
        group_count: array_len(doc.get("proxy-groups")),
        rule_count: array_len(doc.get("rules")),
        rule_provider_count: doc
            .get("rule-providers")
            .and_then(serde_json::Value::as_object)
            .map_or(0, |map| map.len()),
    }
}

fn array_len(value: Option<&serde_json::Value>) -> usize {
    value
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len)
}

/// nameserver 既可以是字符串，也可以是 `{ address: ... }` 形式的对象。
fn nameserver_list(value: &serde_json::Value) -> Vec<String> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.as_str().map(str::to_owned).or_else(|| {
                item.get("address")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
        })
        .collect()
}

/// 逐项修复；返回每项的修复结果说明。
#[tauri::command]
pub async fn repair_issues(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<Vec<String>, String> {
    let mut results = Vec::new();
    for id in ids {
        let message = match crate::doctor::repair(&state, &id).await {
            Ok(msg) => msg,
            Err(error) => error,
        };
        results.push(message);
    }
    Ok(results)
}

#[tauri::command]
pub async fn get_diagnostic_logs(
    state: State<'_, AppState>,
    min_level: Option<String>,
    target: Option<String>,
) -> Result<Vec<crate::diagnostics::LogEntry>, String> {
    let diagnostics = state.diagnostics.clone();
    let min_level = min_level.unwrap_or_else(|| "INFO".to_string());
    // 最多 2000 条的克隆与过滤在阻塞线程池做，别占着 UI 线程。
    tokio::task::spawn_blocking(move || diagnostics.entries(&min_level, target.as_deref()))
        .await
        .map_err(|e| format!("读取日志失败: {e}"))?
}

/// 日志里出现过的模块名，供界面做过滤下拉。
#[tauri::command]
pub fn list_log_targets(state: State<'_, AppState>) -> Vec<String> {
    state.diagnostics.targets()
}

/// 日志按错误码聚合（WARN 及以上）。次数多的在前，供诊断页一眼看出哪一类在反复失败。
#[tauri::command]
pub fn error_code_summary(state: State<'_, AppState>) -> Vec<crate::diagnostics::ErrorCodeCount> {
    state.diagnostics.error_code_counts()
}

/// 运行时切换日志级别（`reload::Layer`，1 秒内生效）。
#[tauri::command]
pub fn set_log_level(level: String) -> CommandResult<()> {
    crate::logctl::set(&level).map_err(|e| CommandError::new("LOG_LEVEL_FAILED", e))
}

/// 打开日志目录（文件日志，含界面上被过滤掉的模块）。
#[tauri::command]
pub async fn open_log_dir(state: State<'_, AppState>) -> CommandResult<()> {
    let dir = state.data_dir.join("logs");
    // 显式标注闭包返回类型：Windows 分支只有 `Ok(())`，错误类型全靠内层
    // `map_err(...)` 推导；而外层 `CommandError::new` 接受 `impl Into<String>`，
    // 推导会在这里断链（E0282）。`#[cfg(not(windows))]` 分支会掩盖这个问题的原因，
    // 所以只能靠显式标注——它也确实是这条链上唯一能钉死类型的地方。
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        #[cfg(windows)]
        {
            if !dir.is_dir() {
                std::fs::create_dir_all(&dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
            }
            std::process::Command::new("explorer.exe")
                .arg(&dir)
                .spawn()
                .map_err(|e| format!("打开日志目录失败: {e}"))?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err("当前平台暂不支持打开日志目录".to_string())
        }
    })
    .await
    .map_err(|e| CommandError::new("OPEN_DIR_FAILED", format!("打开日志目录失败: {e}")))?
    .map_err(|e| CommandError::new("OPEN_DIR_FAILED", e))
}

#[tauri::command]
pub async fn open_data_dir(state: State<'_, AppState>) -> CommandResult<()> {
    let dir = state.data_dir.clone();
    // 同上：显式标注返回类型，避免 Windows 分支的错误类型推导失败（E0282）。
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        #[cfg(windows)]
        {
            std::process::Command::new("explorer.exe")
                .arg(&dir)
                .spawn()
                .map_err(|e| format!("打开数据目录失败: {e}"))?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err("当前平台暂不支持打开数据目录".to_string())
        }
    })
    .await
    .map_err(|e| CommandError::new("OPEN_DIR_FAILED", format!("打开数据目录失败: {e}")))?
    .map_err(|e| CommandError::new("OPEN_DIR_FAILED", e))
}

/// 导出会话诊断文本（已脱敏）。
#[tauri::command]
pub async fn export_diagnostics(
    state: State<'_, AppState>,
    min_level: Option<String>,
) -> CommandResult<String> {
    svc::bootstrap::export_diagnostics_inner(&state, min_level.as_deref())
        .await
        .map_err(|e| CommandError::new("DIAGNOSTICS_EXPORT_FAILED", e))
}

#[cfg(test)]
mod tests {
    use super::summarize_runtime_config;

    const SAMPLE: &str = concat!(
        "mixed-port: 7890\n",
        "allow-lan: false\n",
        "mode: rule\n",
        "log-level: warning\n",
        "dns:\n",
        "  enable: true\n",
        "  enhanced-mode: fake-ip\n",
        "  nameserver:\n",
        "  - https://1.1.1.1/dns-query\n",
        "  - tls://8.8.4.4:853\n",
        "tun:\n",
        "  enable: true\n",
        "proxies:\n",
        "- name: a\n",
        "  type: ss\n",
        "- name: b\n",
        "  type: ss\n",
        "proxy-groups:\n",
        "- name: PROXY\n",
        "  type: select\n",
        "rules:\n",
        "- MATCH,PROXY\n",
        "rule-providers:\n",
        "  p1: {}\n",
    );

    #[test]
    fn summary_reads_key_facts() {
        let summary = summarize_runtime_config(SAMPLE);
        assert_eq!(summary.mixed_port, Some(7890));
        assert_eq!(summary.log_level.as_deref(), Some("warning"));
        assert_eq!(summary.allow_lan, Some(false));
        assert_eq!(summary.dns_mode.as_deref(), Some("fake-ip"));
        assert_eq!(
            summary.dns_nameservers,
            vec!["https://1.1.1.1/dns-query", "tls://8.8.4.4:853"]
        );
        assert_eq!(summary.tun_enabled, Some(true));
        assert_eq!(summary.proxy_count, 2);
        assert_eq!(summary.group_count, 1);
        assert_eq!(summary.rule_count, 1);
        assert_eq!(summary.rule_provider_count, 1);
    }

    /// 旧版本/手工改坏的 YAML 不能让整张卡片报错：摘要为空，原文仍可看。
    #[test]
    fn summary_tolerates_broken_yaml() {
        let summary = summarize_runtime_config("mixed-port: [");
        assert_eq!(summary.mixed_port, None);
        assert!(summary.dns_nameservers.is_empty());
    }
}
