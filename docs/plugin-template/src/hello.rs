use wbox_core::config::Config;
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};

pub struct HelloPlugin {
    enabled: bool,
    ticks: u64,
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(HelloPlugin { enabled: true, ticks: 0 })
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
    }

    fn on_start(&mut self, _env: &mut TickEnv) {}

    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        log("hello plugin exit");
    }
}
