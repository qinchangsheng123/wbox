// afterburner 插件：游戏 ↔ MSI Afterburner/RTSS 联动（实现见 linkage.rs 通用模块）
// 语义：开局拉起小飞机；中途退出 30s 后重开；会话结束只关自己拉起的 + 本局新出现的 RTSS 家族

use wbox_core::linkage::{Linkage, LinkageSpec};
use wbox_core::plugin::Plugin;

pub fn build() -> Box<dyn Plugin> {
    Box::new(Linkage::new(LinkageSpec {
        id: "afterburner",
        names: &["msiafterburner.exe"],
        manage_family: true,
    }))
}
