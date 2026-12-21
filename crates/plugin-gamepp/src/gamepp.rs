// gamepp 插件：游戏 ↔ GamePP 联动（实现见 linkage.rs 通用模块）
// 对齐生产 v1.2.0：开局已在跑则不接管；一并关闭这次新起的子程序；
// 中途退出「本次不再自动拉起」（relaunch_sec 强制 0）；会话结束只关自己拉起的。

use wbox_core::linkage::{Linkage, LinkageSpec};
use wbox_core::plugin::Plugin;

pub fn build() -> Box<dyn Plugin> {
    Box::new(Linkage::new(LinkageSpec {
        id: "gamepp",
        names: &["gamepp.exe", "gamepplite.exe", "gamepplauncher.exe"],
        manage_family: true,
    }))
}
