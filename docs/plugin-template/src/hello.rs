use wbox_core::config::Config;
use wbox_core::host_api::{HostHandle, NullHost};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use std::sync::Arc;

pub struct HelloPlugin {
    enabled: bool,
    ticks: u64,
    host: HostHandle,
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(HelloPlugin {
        enabled: true,
        ticks: 0,
        host: Arc::new(NullHost),
    })
}

impl Plugin for HelloPlugin {
    fn id(&self) -> &'static str {
        "hello"
    }

    fn version(&self) -> &'static str {
        "0.1.0"
    }

    fn enabled(&self) -> bool {
        self.enabled
    }

    fn bind_host(&mut self, host: HostHandle) {
        self.host = host;
    }

    fn on_config(&mut self, _cfg: &Config) {
        // 读取本插件需要的配置；当前清单中的 settings 面向内核已有配置键。
    }

    fn on_session(&mut self, ev: SessionEvent, env: &mut TickEnv) {
        env.log.write(
            "hello",
            &format!("session event {}", match ev {
                SessionEvent::Start => "start",
                SessionEvent::Resume => "resume",
                SessionEvent::End => "end",
            }),
        );
    }

    fn on_tick(&mut self, _env: &mut TickEnv) {
        self.ticks = self.ticks.wrapping_add(1);
        // 所有系统能力必须经 self.host（HostApi 回调）调用；插件不得链接 wbox_core::platform::*。
        let _ = &self.host;
    }

    fn on_start(&mut self, _env: &mut TickEnv) {}

    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        log("hello plugin exit");
    }
}
