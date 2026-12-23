//! `error.rs` 的测试镜像（app 的 lib 测试在 Windows 上跑不起来，纯逻辑模块
//! 统一走 `#[path]` 镜像参与 `cargo test`，见 README「测试门禁」）。

#[allow(dead_code)]
#[path = "../src/diagnostics.rs"]
mod diagnostics;
#[allow(dead_code)]
#[path = "../src/error.rs"]
mod error;

use error::{CommandError, CODE_TABLE};

/// 错误码是前端分支与诊断聚合的稳定契约，必须唯一、全大写蛇形。
#[test]
fn every_code_is_unique_upper_snake_case() {
    let mut seen = std::collections::BTreeSet::new();
    for spec in CODE_TABLE {
        assert!(
            spec.code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
            "错误码必须是大写蛇形: {}",
            spec.code
        );
        assert!(
            !spec.code.starts_with('_') && !spec.code.ends_with('_'),
            "错误码不能以下划线开头或结尾: {}",
            spec.code
        );
        assert!(
            seen.insert(spec.code),
            "错误码重复登记（前端分支会互相覆盖）: {}",
            spec.code
        );
    }
    assert!(!CODE_TABLE.is_empty(), "错误码表不能为空");
}

/// 建议文案要能照着做：不许出现「请稍后重试」这类废话，也不许为空串。
#[test]
fn hints_are_actionable_not_placeholder() {
    const BANNED: [&str; 3] = ["请稍后重试", "未知错误", "请联系管理员"];
    for spec in CODE_TABLE {
        let Some(hint) = spec.hint else { continue };
        assert!(!hint.trim().is_empty(), "{} 的 hint 是空串", spec.code);
        for banned in BANNED {
            assert!(
                !hint.contains(banned),
                "{} 的 hint 写了废话「{banned}」",
                spec.code
            );
        }
    }
}

/// 不重试的码要给用户一条别的出路（否则界面只剩一个灰按钮）。
///
/// `INVALID_INPUT` 是唯一豁免：它的「该怎么做」由调用点写进 `message`
/// （例如「代理端口必须是 1 到 65535 之间的整数」），再补一条通用建议
/// 只会把具体原因稀释成噪音。
#[test]
fn non_retryable_codes_still_explain_what_to_do() {
    const HINT_FROM_MESSAGE_ONLY: [&str; 1] = ["INVALID_INPUT"];
    for spec in CODE_TABLE {
        if spec.retryable {
            continue;
        }
        if HINT_FROM_MESSAGE_ONLY.contains(&spec.code) {
            continue;
        }
        assert!(
            spec.hint.is_some(),
            "{} 不可重试，但没有任何可执行建议",
            spec.code
        );
    }
}

/// 表与 `CommandError` 的实际行为必须一致——两边漂移会让界面显示矛盾的状态。
#[test]
fn command_error_reads_the_table() {
    for spec in CODE_TABLE {
        let error = CommandError::new(spec.code, "测试消息");
        assert_eq!(error.code, spec.code);
        assert_eq!(
            error.hint.as_deref(),
            spec.hint,
            "{} 的 hint 与表不一致",
            spec.code
        );
        assert_eq!(
            error.retryable, spec.retryable,
            "{} 的 retryable 与表不一致",
            spec.code
        );
    }
}

/// 未登记的码走兜底：INTERNAL + 可重试，且 hint 不为 None（用户总得知道下一步）。
#[test]
fn unknown_codes_fall_back_to_internal() {
    let error = CommandError::new("SOMETHING_UNREGISTERED", "出错了");
    assert_eq!(error.code, "SOMETHING_UNREGISTERED");
    assert!(error.hint.is_none(), "未登记码没有建议");
    assert!(error.retryable, "未登记码默认允许重试");
}

/// 从 `String` 提升的错误统一落到 INTERNAL，不能把裸消息当 code。
#[test]
fn string_errors_become_internal() {
    let error: CommandError = "启动失败: 端口占用".to_string().into();
    assert_eq!(error.code, "INTERNAL");
    assert!(error.message.contains("端口占用"));
    assert!(error.hint.is_some(), "INTERNAL 必须给出下一步建议");
}
