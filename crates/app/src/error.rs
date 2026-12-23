//! 结构化命令错误（实施方案 §4.6）。
//!
//! 命令层对外只返回 [`CommandError`]：`code` 供前端分支与去重，`message` 已脱敏，
//! `hint` 是可执行建议，`retryable` 决定界面是否给「重试」。
//!
//! 迁移是渐进的：已迁移的命令用本模块，未迁移的仍返回 `String`，前端统一归一化为
//! `LEGACY_ERROR`。新增命令一律用本模块，不要再返回裸字符串。

use serde::Serialize;

pub type CommandResult<T> = Result<T, CommandError>;

#[derive(Debug, Clone, Serialize)]
pub struct CommandError {
    /// 稳定的机器可读错误码（`PROXY_START_FAILED` 等）。
    pub code: &'static str,
    /// 已脱敏的一句话；界面直接展示，不要再拼接原始 `Err`。
    pub message: String,
    /// 可执行建议；没有把握时留空，不要写「请稍后重试」这类废话。
    pub hint: Option<String>,
    /// 同样的操作立刻重试是否可能成功。
    pub retryable: bool,
}

impl CommandError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        let message = message.into();
        // 诊断页按错误码聚合依赖这一行：命令失败不写进日志，聚合永远是空的。
        // 文件日志不走界面那层脱敏，所以这里先脱一次再写。
        let logged = crate::diagnostics::redact(&message);
        tracing::warn!(code, "{logged}");
        Self {
            code,
            message,
            hint: default_hint(code).map(str::to_owned),
            retryable: default_retryable(code),
        }
    }

    /// 由底层 `anyhow` 错误构造：消息脱敏 + 压成一行，避免界面出现多行栈式文本。
    pub fn from_anyhow(code: &'static str, error: &anyhow::Error) -> Self {
        Self::new(code, cleanup(&format!("{error:#}")))
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// 仅用于日志/托盘文案：`Display` 只给 message，不带 code。
    pub fn internal(context: &str, error: impl std::fmt::Display) -> Self {
        Self::new(
            "INTERNAL",
            format!("{context}：{}", cleanup(&error.to_string())),
        )
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<anyhow::Error> for CommandError {
    fn from(error: anyhow::Error) -> Self {
        Self::from_anyhow("INTERNAL", &error)
    }
}

/// 供仍以 `String` 返回的内部函数使用。
///
/// 显式实现是有意为之：`?` 仍然可用，但语义上等于「未分类错误」，
/// 需要分类的调用点必须自己 `.map_err(|e| CommandError::new(CODE, ...))`。
impl From<String> for CommandError {
    fn from(message: String) -> Self {
        Self::new("INTERNAL", cleanup(&message))
    }
}

/// 脱敏 + 单行化。
///
/// `anyhow` 的 `{:#}` 会把链路用 `: ` 串起来，可能带上完整 URL / 订阅地址；
/// 统一走 `diagnostics::redact`，再压掉换行。
fn cleanup(text: &str) -> String {
    let redacted = crate::diagnostics::redact(text);
    let mut out = String::with_capacity(redacted.len());
    let mut last_space = false;
    for ch in redacted.chars() {
        let ch = if ch == '\n' || ch == '\r' || ch == '\t' {
            ' '
        } else {
            ch
        };
        if ch == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

/// 一个错误码的规格：码本身 + 给用户的建议 + 是否值得立刻重试。
pub struct CodeSpec {
    pub code: &'static str,
    pub hint: Option<&'static str>,
    pub retryable: bool,
}

/// 全部错误码的单一事实来源。
///
/// 以前 `default_hint` 和 `default_retryable` 是两个各自维护的 `match`：
/// 新增一个码时只补了一处、另一处静默落到默认值，界面上就会出现
/// 「有建议但显示不可重试」或反之的矛盾。现在两处都从这张表读，
/// 并由 `tests/error.rs` 的快照测试保证：码唯一、全大写蛇形、hint 不写废话。
pub const CODE_TABLE: &[CodeSpec] = &[
    // ---- 连接生命周期 ----
    CodeSpec { code: "PROXY_START_FAILED", hint: Some("检查内核是否存在、端口是否被占用；诊断页可查看内核日志"), retryable: true },
    CodeSpec { code: "PROXY_STOP_FAILED", hint: Some("若系统代理未恢复，可在首页「系统代理」处手动关闭"), retryable: true },
    CodeSpec { code: "PROXY_NOT_RUNNING", hint: Some("先在首页点「连接」，再开启系统代理"), retryable: true },
    CodeSpec { code: "PROXY_STATE_FAILED", hint: Some("重启应用后重试；若仍失败，请在诊断页导出日志"), retryable: true },
    CodeSpec { code: "ROUTING_SET_FAILED", hint: Some("原路由偏好已恢复；可先断开代理再切换模式"), retryable: true },
    CodeSpec { code: "CONFIG_RELOAD_FAILED", hint: Some("热加载未生效，原配置已保留；可断开后重新连接，或查看诊断日志"), retryable: true },
    CodeSpec { code: "KERNEL_CRASH_LOOP", hint: Some("内核连续异常退出，请查看诊断日志后重新连接"), retryable: true },
    CodeSpec { code: "PORT_IN_USE", hint: Some("在设置页换一个空闲端口后重试"), retryable: true },
    CodeSpec { code: "PORT_SET_FAILED", hint: Some("先断开代理再修改端口；端口被占用时换一个空闲端口"), retryable: false },
    // ---- 内核与配置 ----
    CodeSpec { code: "KERNEL_MISSING", hint: Some("在设置页重新下载内核，或确认 kernels/ 目录完整"), retryable: false },
    CodeSpec { code: "KERNEL_CONFIG_INVALID", hint: Some("自建规则或节点参数可能导致配置非法，可先停用规则再重试"), retryable: true },
    CodeSpec { code: "KERNEL_UPDATE_FAILED", hint: Some("检查网络后重试；也可手动替换 kernels/ 下的内核"), retryable: true },
    CodeSpec { code: "KERNEL_UPDATE_BLOCKED", hint: Some("先断开代理，再更新内核"), retryable: true },
    // ---- 应用自更新 ----
    CodeSpec { code: "APP_UPDATE_FAILED", hint: Some("检查网络后重试；也可从发布页手动下载新版便携包"), retryable: true },
    CodeSpec { code: "APP_UPDATE_NOT_WRITABLE", hint: Some("把应用移到用户可写目录（如 D:\\Apps\\Vane）后重试"), retryable: false },
    CodeSpec { code: "APP_UPDATE_UNSUPPORTED", hint: Some("自更新仅适用于发布包里的 Vane.exe；开发构建请手动替换"), retryable: false },
    // ---- 凭据 ----
    CodeSpec { code: "KEYRING_UNAVAILABLE", hint: Some("确认数据目录可写、安全软件未拦截；到顶部自检点「重新检测」"), retryable: true },
    CodeSpec { code: "CREDENTIAL_MISSING", hint: Some("该线路的登录凭据不在本机（可能换过电脑或清理过凭据文件）；请在订阅页「更新」重新导入该线路"), retryable: false },
    // ---- 节点与订阅 ----
    CodeSpec { code: "NO_USABLE_NODE", hint: Some("先在订阅页更新订阅，或在节点页导入线路"), retryable: true },
    CodeSpec { code: "NODE_NOT_FOUND", hint: Some("刷新节点列表后重新选择线路"), retryable: false },
    CodeSpec { code: "NODE_LIST_FAILED", hint: Some("下拉刷新节点列表；凭据缺失的线路会在列表里标出来"), retryable: true },
    CodeSpec { code: "SELECTION_FAILED", hint: Some("刷新节点列表后重新选择线路"), retryable: true },
    CodeSpec { code: "IMPORT_PARSE_FAILED", hint: Some("订阅地址请到订阅页添加；分享链接需以 ss:// vmess:// 等开头"), retryable: true },
    CodeSpec { code: "IMPORT_SAVE_FAILED", hint: Some("确认数据目录可写后重试；导入失败不会影响已有线路"), retryable: true },
    CodeSpec { code: "IMPORT_FILE_FAILED", hint: Some("确认文件存在、为 UTF-8 文本的 Clash/mihomo YAML 或分享链接列表，且不超过 2 MiB"), retryable: true },
    CodeSpec { code: "SUBSCRIPTION_NOT_FOUND", hint: Some("刷新订阅列表后重试"), retryable: false },
    CodeSpec { code: "SUBSCRIPTION_URL_CONFLICT", hint: Some("每个订阅地址只能添加一次；换个地址，或删掉重复的那个订阅"), retryable: false },
    CodeSpec { code: "SUBSCRIPTION_FETCH_FAILED", hint: Some("检查订阅地址与网络；地址被墙时可开启「经代理下载」"), retryable: true },
    CodeSpec { code: "SUBSCRIPTION_PARSE_FAILED", hint: Some("订阅内容不是受支持的格式，请联系服务商确认"), retryable: false },
    CodeSpec { code: "SUB_WRITE_FAILED", hint: Some("刷新订阅列表后重试；地址被墙时可开启「经代理下载」"), retryable: true },
    // ---- 系统集成 ----
    CodeSpec { code: "SYSTEM_PROXY_FAILED", hint: Some("组策略可能锁定了代理设置；可在设置页关闭「连接时接管系统代理」"), retryable: true },
    CodeSpec { code: "SYSPROXY_READ_FAILED", hint: Some("组策略可能锁定了代理设置；可在设置页关闭「连接时接管系统代理」"), retryable: true },
    CodeSpec { code: "TUN_UAC_DENIED", hint: Some("创建虚拟网卡需要管理员授权，重新开启并同意 UAC 即可"), retryable: true },
    CodeSpec { code: "TUN_NOT_READY", hint: Some("再次开启虚拟网卡以重新拉起提权助手"), retryable: true },
    CodeSpec { code: "AUTOSTART_FAILED", hint: Some("检查组策略或安全软件是否拦截了开机启动项（HKCU\\Run）"), retryable: true },
    // ---- 诊断 ----
    CodeSpec { code: "DIAGNOSTICS_EXPORT_FAILED", hint: Some("确认数据目录可写、磁盘空间充足后重试"), retryable: true },
    CodeSpec { code: "DB_READ_FAILED", hint: Some("读取本地数据失败：确认数据目录可写、磁盘空间充足；重启应用后重试"), retryable: true },
    CodeSpec { code: "OPEN_DIR_FAILED", hint: Some("确认该目录仍然存在，且当前用户有访问权限"), retryable: true },
    CodeSpec { code: "PREF_LOAD_FAILED", hint: Some("重启应用后重试；设置文件损坏时可在诊断页导出日志"), retryable: true },
    CodeSpec { code: "PREF_SAVE_FAILED", hint: Some("设置未保存；确认数据目录可写后重试"), retryable: true },
    CodeSpec { code: "LOG_LEVEL_FAILED", hint: Some("重新选择日志级别；若仍失败，重启应用后会按配置文件恢复"), retryable: true },
    // ---- 观测 ----
    CodeSpec { code: "DOH_STATUS_FAILED", hint: Some("先连接代理，再查看 DoH 优选状态"), retryable: false },
    CodeSpec { code: "HEALTH_PROBE_FAILED", hint: Some("确认代理已连接；未连接时没有可探测的出口"), retryable: false },
    CodeSpec { code: "ENTRY_PROBE_FAILED", hint: Some("先点「连接」再试；端口被占用时在设置页换一个端口"), retryable: false },
    CodeSpec { code: "ROUTE_EXPLAIN_FAILED", hint: Some("目标格式应为 域名:端口，例如 example.com:443"), retryable: false },
    CodeSpec { code: "LATENCY_TEST_FAILED", hint: Some("确认内核已就绪后重试；未连接时测速只影响延迟显示，不影响可用性"), retryable: true },
    CodeSpec { code: "LATENCY_CANCEL_FAILED", hint: Some("测速会在已开始的探测返回后自动收尾；可稍后再点一次取消"), retryable: false },
    // ---- 规则 ----
    CodeSpec { code: "RULE_WRITE_FAILED", hint: Some("连接中修改会热重启内核；失败时原配置已回滚，可稍后重试"), retryable: true },
    // ---- 兜底 ----
    CodeSpec { code: "INVALID_INPUT", hint: None, retryable: false },
    CodeSpec { code: "INTERNAL", hint: Some("出现未分类错误；可在诊断页导出日志后反馈"), retryable: true },
];

fn spec_for(code: &str) -> Option<&'static CodeSpec> {
    CODE_TABLE.iter().find(|spec| spec.code == code)
}

/// 每个错误码的默认建议。集中在这张表里，避免调用点各写一份措辞不同的提示。
fn default_hint(code: &str) -> Option<&'static str> {
    spec_for(code).and_then(|spec| spec.hint)
}

fn default_retryable(code: &str) -> bool {
    // 未登记的码按「可重试」处理：宁可多给一个重试按钮，也不要让用户卡死。
    spec_for(code).map(|spec| spec.retryable).unwrap_or(true)
}

/// 把「启动代理」失败归类成可被界面分支处理的错误码。
///
/// 过渡手段：`start_single_locked` 及其下游目前返回 `String`，没有类型化错误，
/// 只能按消息特征归类。等错误模型下沉到 core-manager 后应改为直接携带 code。
pub fn classify_start(message: String) -> CommandError {
    let text = message.as_str();
    // 顺序敏感：「凭据缺失」是「凭据」的子串，必须先判。
    let code = if text.contains("凭据缺失") {
        "CREDENTIAL_MISSING"
    } else if text.contains("内核未注册") || text.contains("可执行文件不存在") {
        "KERNEL_MISSING"
    } else if text.contains("端口") && (text.contains("不可用") || text.contains("占用")) {
        "PORT_IN_USE"
    } else if text.contains("配置校验失败") {
        "KERNEL_CONFIG_INVALID"
    } else if text.contains("凭据") || text.contains("秘密") {
        "KEYRING_UNAVAILABLE"
    } else if text.contains("没有当前内核支持且可用的节点") || text.contains("没有可用")
    {
        "NO_USABLE_NODE"
    } else {
        "PROXY_START_FAILED"
    };
    CommandError::new(code, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_is_redacted_and_single_line() {
        let error = anyhow::anyhow!(
            "拉取失败: https://sub.example.com/api?token=SECRET\n第二行 https://a.b/c?x=1"
        );
        let mapped = CommandError::from_anyhow("SUBSCRIPTION_FETCH_FAILED", &error);
        assert!(!mapped.message.contains('\n'), "{}", mapped.message);
        assert!(!mapped.message.contains("SECRET"), "{}", mapped.message);
        // 订阅地址（含 token）整条被抹掉，而不是只抹 query——这是有意的隐私边界。
        assert!(!mapped.message.contains("https://"), "{}", mapped.message);
        assert!(mapped.message.contains("拉取失败"), "{}", mapped.message);
    }

    #[test]
    fn codes_carry_hint_and_retryability() {
        let start = CommandError::new("PROXY_START_FAILED", "启动失败");
        assert!(start.hint.is_some());
        assert!(start.retryable);

        let invalid = CommandError::new("INVALID_INPUT", "端口必须为 1-65535");
        assert!(invalid.hint.is_none());
        assert!(!invalid.retryable);
    }

    #[test]
    fn explicit_code_beats_generic_from() {
        let mapped: CommandError = "订阅 URL 不能为空".to_string().into();
        assert_eq!(mapped.code, "INTERNAL");
        let explicit = CommandError::new("INVALID_INPUT", "订阅 URL 不能为空");
        assert_eq!(explicit.code, "INVALID_INPUT");
    }

    #[test]
    fn start_failures_are_classified_by_cause() {
        assert_eq!(
            classify_start("内核未注册: mihomo，请先调用 register_kernel".into()).code,
            "KERNEL_MISSING"
        );
        assert_eq!(
            classify_start("入站端口 127.0.0.1:7890 不可用: 拒绝访问".into()).code,
            "PORT_IN_USE"
        );
        assert_eq!(
            classify_start("配置校验失败: rules 非法".into()).code,
            "KERNEL_CONFIG_INVALID"
        );
        assert_eq!(
            classify_start("读取节点凭据超时".into()).code,
            "KEYRING_UNAVAILABLE"
        );
        // 「凭据缺失」是「凭据」的子串：分支顺序写错就会被吞成 KEYRING_UNAVAILABLE。
        assert_eq!(
            classify_start("凭据缺失：香港 01（node/xxx/password）".into()).code,
            "CREDENTIAL_MISSING"
        );
        assert_eq!(
            classify_start("读取 Windows 凭据 node/xxx/password 失败".into()).code,
            "KEYRING_UNAVAILABLE"
        );
        assert_eq!(
            classify_start("没有当前内核支持且可用的节点，请检查网络".into()).code,
            "NO_USABLE_NODE"
        );
        assert_eq!(
            classify_start("内核启动后立即退出".into()).code,
            "PROXY_START_FAILED"
        );
    }
}
