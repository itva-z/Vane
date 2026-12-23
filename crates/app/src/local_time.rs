//! 本地时区时间格式化：日志落盘与导出用系统时区，而不是 tracing 默认的 UTC。
//!
//! 不引入 chrono：Windows 下用 GetLocalTime 取时区偏移（含 DST），
//! 配合 civil-from-days 换算把 epoch 格式化成本地时间。

use std::time::{SystemTime, UNIX_EPOCH};

/// 当前时区偏移（秒，含夏令时）。非 Windows 平台退化为 UTC（0）。
fn local_offset_secs() -> i64 {
    #[cfg(windows)]
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let st = get_local_time();
        let as_if_utc = days_from_civil(st.year, st.month, st.day) * 86_400
            + st.hour * 3_600
            + st.minute * 60
            + st.second;
        as_if_utc - now
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// epoch 秒 → `YYYY-MM-DD HH:MM:SS`（本地时区）。
pub fn format_local(epoch_secs: i64) -> String {
    format_local_ms(epoch_secs * 1000)
}

/// epoch 毫秒 → `YYYY-MM-DD HH:MM:SS.mmm`（本地时区）。
pub fn format_local_ms(epoch_ms: i64) -> String {
    let local_ms = epoch_ms + local_offset_secs() * 1000;
    let days = local_ms.div_euclid(86_400_000);
    let rem = local_ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        year,
        month,
        day,
        rem / 3_600_000,
        (rem % 3_600_000) / 60_000,
        (rem % 60_000) / 1000,
        rem % 1000
    )
}

/// Howard Hinnant 的 civil-from-days 逆运算（1970-01-01 为 0）。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(windows)]
struct SystemTimeFields {
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
}

#[cfg(windows)]
fn get_local_time() -> SystemTimeFields {
    #[repr(C)]
    struct WinSystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(st: *mut WinSystemTime);
    }
    let mut st = WinSystemTime {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    unsafe {
        GetLocalTime(&mut st);
    }
    SystemTimeFields {
        year: st.year as i64,
        month: st.month as i64,
        day: st.day as i64,
        hour: st.hour as i64,
        minute: st.minute as i64,
        second: st.second as i64,
    }
}

/// tracing 落盘时间格式化器：输出本地时区。
pub struct LocalTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        let epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        write!(w, "{}", format_local_ms(epoch_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrip_and_epoch_baseline() {
        // 1970-01-01 → days 0
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        // 2000-02-29（闰日）
        let days = days_from_civil(2000, 2, 29);
        assert_eq!(civil_from_days(days), (2000, 2, 29));
    }

    #[test]
    fn formats_without_panicking() {
        let text = format_local(0);
        assert!(text.len() >= 19, "{text}");
        let ms = format_local_ms(1_000);
        assert!(ms.ends_with(".000") || ms.contains(":"), "{ms}");
    }
}
