//! 宿主/平台状态文件抽象（P0-1）：核心规则通过 trait 读取平台状态，不直接访问文件路径。

use std::path::Path;

/// 冷却状态来源：读取插件落盘的最近一次 ACE 清理时间戳（epoch 秒）。
pub trait AceStateSource: Send + Sync {
    fn last_clean_ts(&self, app_dir: &Path) -> Option<f64>;
}

/// 平台默认实现：只读 `data/ace_state.json` 的 `last_clean_ts`。
/// P1-1 将进一步改为由宿主注入状态，核心闸门不再触达该文件。
pub struct FileAceStateSource;

impl AceStateSource for FileAceStateSource {
    fn last_clean_ts(&self, app_dir: &Path) -> Option<f64> {
        let text = std::fs::read_to_string(app_dir.join("data").join("ace_state.json")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        v.get("last_clean_ts").and_then(|x| x.as_f64())
    }
}

pub fn default_ace_state_source() -> &'static dyn AceStateSource {
    static SOURCE: FileAceStateSource = FileAceStateSource;
    &SOURCE
}
