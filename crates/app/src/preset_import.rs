//! 订阅输入框的预置导入：输入与关键词完全一致时，替换为构建期注入的订阅列表。
//!
//! 关键词与订阅地址来自本地文件（`VANE_PRESET_FILE`，默认仓库根的 `presets.local.json`），
//! 该文件不入库；缺失时本模块不生效，也不会在界面或日志里留下痕迹。

include!(concat!(env!("OUT_DIR"), "/preset_import.rs"));

#[derive(serde::Deserialize)]
struct Preset {
    keyword: String,
    #[serde(default)]
    subscriptions: Vec<PresetSubscription>,
}

#[derive(serde::Deserialize)]
struct PresetSubscription {
    url: String,
}

/// 输入命中关键词时返回每行一条的订阅地址。
pub fn expand(input: &str) -> Option<String> {
    expand_with(PRESET_IMPORT, input)
}

fn expand_with(raw: Option<&str>, input: &str) -> Option<String> {
    // PowerShell 的 `Set-Content -Encoding utf8` 会写 BOM，编辑器也可能保留。
    let raw = raw?.trim_start_matches('\u{feff}');
    let preset: Preset = serde_json::from_str(raw).ok()?;
    if preset.keyword.trim().is_empty() || input.trim() != preset.keyword.trim() {
        return None;
    }
    let urls: Vec<&str> = preset
        .subscriptions
        .iter()
        .map(|item| item.url.trim())
        .filter(|url| !url.is_empty())
        .collect();
    if urls.is_empty() {
        return None;
    }
    Some(urls.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"keyword":"vane-home","subscriptions":[{"url":"https://a.example/sub?token=1"},{"url":"https://b.example/sub"}]}"#;

    #[test]
    fn matches_keyword_and_returns_urls() {
        assert_eq!(
            expand_with(Some(SAMPLE), "  vane-home \n").as_deref(),
            Some("https://a.example/sub?token=1\nhttps://b.example/sub")
        );
    }

    #[test]
    fn ignores_other_input() {
        assert!(expand_with(Some(SAMPLE), "https://c.example/sub").is_none());
        assert!(expand_with(Some(SAMPLE), "vane-home-extra").is_none());
    }

    #[test]
    fn tolerates_utf8_bom() {
        let with_bom = format!("\u{feff}{}", SAMPLE);
        assert!(expand_with(Some(&with_bom), "vane-home").is_some());
    }

    #[test]
    fn tolerates_missing_or_invalid_config() {
        assert!(expand_with(None, "vane-home").is_none());
        assert!(expand_with(Some("not json"), "vane-home").is_none());
        assert!(expand_with(Some(r#"{"keyword":"vane-home"}"#), "vane-home").is_none());
        assert!(expand_with(Some(r#"{"keyword":"","subscriptions":[{"url":"x"}]}"#), "").is_none());
    }
}
