//! 构建时间：可执行文件自身的 mtime，即链接完成那一刻。
//!
//! # 为什么不用 `env!("VANE_BUILD_TS")`
//!
//! 历史实现是 `build.rs` 里 `cargo:rustc-env=MYPROXY_BUILD_TS=now()`（当时前缀尚未改为 `VANE`）。问题是
//! `cargo:rustc-env` 的值属于**整个包**的指纹输入，cargo 并不区分是 lib 还是
//! bin 用到了它；而 `build.rs` 又监听 `src`，于是：
//!
//! ```text
//! 改一行 main.rs → build.rs 重跑 → 吐出新时间戳 → lib 指纹失效 → 整个 lib 重新 codegen
//! ```
//!
//! 实测这一步在增量 release 构建里占 **62 s**（`codegen-units=4`），
//! `codegen-units=1` 时更是 **180 s**——是「改一行要等几分钟」的最大单点。
//!
//! 改成读 exe 的 mtime 后：
//!
//! - 语义一致甚至更准：它就是真正的链接时刻（打包脚本的 `Copy-Item`、zip 解压
//!   都会保留 mtime，分发出去也仍是构建时间）；
//! - **完全不进编译指纹**：build.rs 重跑但输出逐字不变时，cargo 认为 lib 仍
//!   fresh，只重编 bin。
//!
//! 取不到（极端环境）时退回 `0`，UI 侧 `fmtBuildTime` 本就有兜底展示。
//!
//! 本函数从 `service::bootstrap` 抽出，便于 `tests/` 镜像覆盖对应单元测试。
pub(crate) fn exe_build_ts() -> i64 {
    std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
        .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    /// 回归：构建时间必须是**运行时**从可执行文件 mtime 读出来的，而不是编译期常量。
    ///
    /// 守住两件事：
    ///
    /// 1. **取值链路可用**——测试二进制必然存在，若断言失败说明
    ///    `current_exe → metadata → modified → UNIX_EPOCH` 里有一环断了，
    ///    UI 会退化成显示 1970-01-01；
    /// 2. **单位没写错**——`as_secs()` 一旦误写成 `as_millis()`，值会大 1000 倍，
    ///    设置页的「构建时间」会跳到几万年后。
    ///
    /// 同时它间接锁住了本次提速的关键约束：`exe_build_ts` 被移除、或构建时间
    /// 改回 `env!("VANE_BUILD_TS")` 时，本测试会直接编译失败。背景见该函数
    /// 的文档——编译期时间戳会让 `build.rs` 每次重跑都刷新 `cargo:rustc-env`，
    /// 进而把整个 lib 判脏、白重编 60~180 秒。
    #[test]
    fn build_timestamp_reads_exe_mtime_and_stays_plausible() {
        let ts = super::exe_build_ts();
        // 2020-01-01 00:00:00 UTC：早于此说明取值失败（退回了 0）。
        assert!(ts > 1_577_836_800, "build_ts={ts}，取值失败或早于合理下界");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间早于 1970 年")
            .as_secs() as i64;
        // 允许 1 天的时钟偏差；超出则多半是单位写错（秒 vs 毫秒/纳秒）。
        assert!(
            ts <= now + 86_400,
            "build_ts={ts} 超过当前时间 {now}，疑似单位错误"
        );
    }
}
