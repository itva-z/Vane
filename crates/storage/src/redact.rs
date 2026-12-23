//! 文本脱敏：抹掉 URL 的 query / fragment。
//!
//! 订阅 token 几乎总是放在 query 里（`...?token=xxx`），而各类错误信息
//! （reqwest 的 Display、我们自己的上下文）会原样带上完整 URL。
//! 日志与数据库都是明文落盘的，一旦带出去就等于交出账号。
//!
//! 放在 storage 这一层是为了让下层的存储与上层的网络层共用同一份实现：
//! core-manager 依赖 storage，app 又依赖 core-manager，反向不成立。

/// 抹掉文本中所有 URL 的 query 与 fragment。
///
/// 只动 URL 的 `?`/`#` 之后的部分，主机与路径保留——排查问题时
/// 「是哪个订阅的地址」比 token 本身有用得多。
///
/// 非 URL 文本原样返回；换行会被压成空格，便于写进单行日志。
pub fn redact_url_query(text: &str) -> String {
    let flat = text.replace(['\n', '\r'], " ");
    let mut out = String::with_capacity(flat.len());
    let mut rest = flat.as_str();
    while let Some(head_end) = find_scheme(rest) {
        out.push_str(&rest[..head_end]);
        let tail = &rest[head_end..];
        // 从 scheme 开始截一个「词」（到空白为止）作为 URL 候选。
        // 错误信息里 URL 常带前后缀（`url(https://…?token=…)`、`<https://…>`），
        // 不能要求候选以空白开头；真正要防的是「词里的第一个 http 不是 scheme」
        // （例如 `https-error:https://a.com?token=…`），所以用 find_scheme 定位。
        let word_end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let (word, tail) = tail.split_at(word_end);
        match word.find(['?', '#']) {
            Some(cut) => {
                out.push_str(&word[..cut]);
                out.push('…');
            }
            // 没有 query 的 URL 原样保留：加个省略号会让人以为它被截断了。
            None => out.push_str(word),
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// 找到第一个真正的 URL scheme 起点（`http://` 或 `https://`）。
///
/// `find("http")` 会命中 `https-error`、`http2` 这类片段；跳过它们，
/// 直到遇到带 `://` 的真 scheme，避免把含 URL 的整个词原样透传出去。
fn find_scheme(text: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(pos) = text[from..].find("http") {
        let abs = from + pos;
        let after = &text[abs..];
        if after.starts_with("http://") || after.starts_with("https://") {
            return Some(abs);
        }
        from = abs + "http".len();
    }
    None
}

/// 脱敏 + 截断，供写入数据库的错误摘要使用。
///
/// 长度上限避免一条超长错误把库撑大；超长时以省略号收尾。
pub fn sanitize_error(raw: &str, max_chars: usize) -> String {
    let mut out = redact_url_query(raw);
    if out.chars().count() > max_chars {
        let mut truncated: String = out.chars().take(max_chars).collect();
        truncated.push('…');
        out = truncated;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_query_and_fragment_from_urls() {
        let text = redact_url_query(
            "error sending request for url (https://sub.example.com/api?token=abc&uid=1)",
        );
        assert!(!text.contains("token="), "{text}");
        assert!(text.contains("https://sub.example.com/api"), "{text}");
    }

    #[test]
    fn strips_query_inside_wrappers() {
        // 括号/尖括号包裹不是词边界，但 URL 仍必须被剥——这正是
        // reqwest 错误信息（url (…)）的常见形态。
        let text = redact_url_query("url(https://a.example.com/sub?token=abc&uid=1)");
        assert!(!text.contains("token="), "{text}");
        assert!(text.contains("https://a.example.com/sub"), "{text}");

        let text = redact_url_query("<https://a.example.com/sub?token=abc&uid=1> 继续");
        assert!(!text.contains("token="), "{text}");
    }

    #[test]
    fn strips_query_when_first_http_in_word_is_not_a_scheme() {
        // 回归：词里第一个 "http" 不是 scheme（https-error / http2 等）时，
        // 旧实现把整个词原样透传，query 里的 token 会落库泄漏。
        let text = redact_url_query("https-error:https://a.example.com/x?token=abc&uid=1");
        assert!(!text.contains("token="), "{text}");
        assert!(text.contains("https://a.example.com/x"), "{text}");

        let text = redact_url_query("http2 fallback https://a.example.com/y?token=abc&uid=1");
        assert!(!text.contains("token="), "{text}");
    }

    #[test]
    fn keeps_urls_without_query_unchanged() {
        let text = redact_url_query("订阅请求失败: https://a.example.com/sub");
        assert_eq!(text, "订阅请求失败: https://a.example.com/sub");
    }

    #[test]
    fn leaves_plain_text_untouched() {
        assert_eq!(redact_url_query("读取订阅内容失败"), "读取订阅内容失败");
        assert_eq!(redact_url_query(""), "");
    }

    #[test]
    fn sanitize_truncates_long_text() {
        let long = "x".repeat(500);
        let out = sanitize_error(&long, 200);
        assert!(out.chars().count() <= 201, "{}", out.chars().count());
        assert!(out.ends_with('…'));
    }

    #[test]
    fn sanitize_also_flattens_newlines() {
        let out = sanitize_error("第一行\n第二行", 200);
        assert!(!out.contains('\n'), "{out}");
    }
}
