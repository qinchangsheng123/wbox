// afterburner 插件：游戏 ↔ MSI Afterburner/RTSS 联动（共享实现见 wbox-plugin-linkage）
// 语义：开局拉起小飞机；中途退出 30s 后重开；会话结束只关自己拉起的 + 本局新出现的 RTSS 家族

use wbox_core::plugin::Plugin;
use wbox_plugin_linkage::{Linkage, LinkageSpec};

pub fn build() -> Box<dyn Plugin> {
    Box::new(Linkage::new(LinkageSpec {
        id: "afterburner",
        version: "1.1.4",
        names: &["msiafterburner.exe"],
        manage_family: true,
    }))
}
