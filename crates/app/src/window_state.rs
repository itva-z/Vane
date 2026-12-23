//! 主窗口尺寸/位置/最大化状态的持久化（实施方案 U-03）。
//!
//! 只在窗口关闭时写一次：用户改完窗口直接退出也不会丢，比每次 move/resize 写库便宜得多。
//! 还原时做屏幕边界校验——拔掉副屏或改了分辨率后，保存的坐标可能已经落在屏幕外，
//! 直接还原会让窗口「消失」，用户只能删配置。

use serde::{Deserialize, Serialize};
use vane_storage::{settings::SettingsRepository, Database};

const KEY: &str = "window.state";

/// 与 `create_main_window` 的 `min_inner_size` 保持一致。
pub const MIN_WIDTH: u32 = 860;
pub const MIN_HEIGHT: u32 = 560;

/// 窗口与某块屏幕至少重叠这么多像素（横向）／这么高（纵向）才算「找得到」。
/// 只露出几像素的窗口和完全看不见没有区别。
const MIN_VISIBLE_X: i32 = 80;
const MIN_VISIBLE_Y: i32 = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub maximized: bool,
}

/// 屏幕矩形（物理像素），与 Tauri `Monitor` 解耦，便于单测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl WindowState {
    fn rect(&self) -> ScreenRect {
        ScreenRect {
            x: self.x,
            y: self.y,
            width: self.width as i32,
            height: self.height as i32,
        }
    }
}

/// 尺寸下限修正：早期版本可能存过比最小尺寸更小的值。
fn clamp_size(state: &mut WindowState) {
    state.width = state.width.max(MIN_WIDTH);
    state.height = state.height.max(MIN_HEIGHT);
}

/// 窗口是否仍与至少一块屏幕重叠。
pub fn is_reachable(rect: ScreenRect, screens: &[ScreenRect]) -> bool {
    screens.iter().any(|screen| {
        let overlap_x = (rect.x + rect.width).min(screen.x + screen.width) - rect.x.max(screen.x);
        let overlap_y = (rect.y + rect.height).min(screen.y + screen.height) - rect.y.max(screen.y);
        overlap_x >= MIN_VISIBLE_X && overlap_y >= MIN_VISIBLE_Y
    })
}

/// 从设置表读取窗口状态；尺寸做下限修正，位置越界则整体丢弃（回落默认窗口）。
pub fn restore_from(db: &Database, screens: &[ScreenRect]) -> Option<WindowState> {
    let raw = SettingsRepository::new(db).get(KEY).ok().flatten()?;
    let mut state: WindowState = serde_json::from_str(&raw).ok()?;
    clamp_size(&mut state);
    if !is_reachable(state.rect(), screens) {
        // 位置不可达：只保留尺寸，位置交给系统居中。
        tracing::info!(
            "窗口位置 ({}, {}) 不在任何屏幕内，回落到默认位置",
            state.x,
            state.y
        );
        return None;
    }
    Some(state)
}

/// 写入窗口状态；失败只记日志——保存窗口位置不值得阻塞退出流程。
pub fn save(db: &Database, state: &WindowState) {
    match serde_json::to_string(state) {
        Ok(json) => {
            if let Err(error) = SettingsRepository::new(db).set(KEY, &json) {
                tracing::warn!("保存窗口状态失败: {error}");
            }
        }
        Err(error) => tracing::warn!("序列化窗口状态失败: {error}"),
    }
}

/// 读取上一次保存的状态（不做校验，供调用方在窗口最大化时沿用还原态尺寸）。
pub fn previous(db: &Database) -> Option<WindowState> {
    SettingsRepository::new(db)
        .get(KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<WindowState>(&raw).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(x: i32, y: i32, width: i32, height: i32) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn state(width: u32, height: u32, x: i32, y: i32) -> WindowState {
        WindowState {
            width,
            height,
            x,
            y,
            maximized: false,
        }
    }

    #[test]
    fn window_inside_primary_screen_is_reachable() {
        let screens = [screen(0, 0, 1920, 1080)];
        assert!(is_reachable(state(1080, 720, 100, 80).rect(), &screens));
    }

    #[test]
    fn unplugged_secondary_screen_position_is_rejected() {
        // 副屏拔掉后，保存的 x 落在主屏右侧之外
        let screens = [screen(0, 0, 1920, 1080)];
        assert!(!is_reachable(state(1080, 720, 2400, 200).rect(), &screens));
    }

    #[test]
    fn mostly_offscreen_window_is_rejected() {
        let screens = [screen(0, 0, 1920, 1080)];
        // 只剩 20px 露在屏幕内，抓不住标题栏
        assert!(!is_reachable(state(1080, 720, -1060, 300).rect(), &screens));
    }

    #[test]
    fn negative_origin_second_screen_is_supported() {
        let screens = [screen(0, 0, 1920, 1080), screen(-1920, 0, 1920, 1080)];
        assert!(is_reachable(state(1080, 720, -1500, 100).rect(), &screens));
    }

    #[test]
    fn undersized_state_is_clamped() {
        let db = Database::open(":memory:").unwrap();
        let tiny = state(320, 200, 10, 10);
        save(&db, &tiny);
        let restored = restore_from(&db, &[screen(0, 0, 1920, 1080)]).unwrap();
        assert_eq!(restored.width, MIN_WIDTH);
        assert_eq!(restored.height, MIN_HEIGHT);
    }

    #[test]
    fn corrupted_state_is_ignored() {
        let db = Database::open(":memory:").unwrap();
        SettingsRepository::new(&db).set(KEY, "not json").unwrap();
        assert!(restore_from(&db, &[screen(0, 0, 1920, 1080)]).is_none());
    }
}
