// ACE 服务状态查询平台实现（P0-1）：替代 ace_native.py 的服务部分
// crate: windows-service（mullvad/windows-service-rs，627 stars）
// 核心/插件通过 AceServicePlatform trait 或本模块门面函数访问，不直接触达 Win32 SCM API。

use windows_service::service::ServiceAccess;
use windows_service::service::ServiceState;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

/// WBOX 监控的 ACE 服务名（L2：服务 AntiCheatExpert Service/Protection，Manual 启动）
pub const ACE_SERVICES: &[&str] = &["AntiCheatExpert Service", "AntiCheatExpert Protection"];

#[derive(Debug)]
pub enum AceState {
    Running,
    Stopped,
    StartPending,
    StopPending,
    PausePending,
    Paused,
    ContinuePending,
}

impl AceState {
    fn from(s: ServiceState) -> Self {
        match s {
            ServiceState::Running => AceState::Running,
            ServiceState::Stopped => AceState::Stopped,
            ServiceState::StartPending => AceState::StartPending,
            ServiceState::StopPending => AceState::StopPending,
            ServiceState::PausePending => AceState::PausePending,
            ServiceState::Paused => AceState::Paused,
            ServiceState::ContinuePending => AceState::ContinuePending,
        }
    }
}

/// ACE 服务控制平台抽象：核心规则/插件按 trait 依赖，便于测试注入内存实现。
pub trait AceServicePlatform: Send + Sync {
    fn query_all(&self, names: &[&str]) -> Vec<(String, Result<AceState, String>)>;
    fn stop_service(&self, name: &str) -> Result<String, String>;
    fn services_running_all(&self, names: &[String]) -> Vec<(String, String)>;
}

pub struct WindowsAceService;

impl AceServicePlatform for WindowsAceService {
    fn query_all(&self, names: &[&str]) -> Vec<(String, Result<AceState, String>)> {
        let manager = match ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        {
            Ok(m) => m,
            Err(e) => {
                return names
                    .iter()
                    .map(|n| (n.to_string(), Err(format!("scm: {}", e))))
                    .collect()
            }
        };
        names
            .iter()
            .map(|name| {
                let r = manager
                    .open_service(name, ServiceAccess::QUERY_STATUS)
                    .and_then(|svc| Ok(svc.query_status()?.current_state))
                    .map(AceState::from)
                    .map_err(|e: windows_service::Error| e.to_string());
                (name.to_string(), r)
            })
            .collect()
    }

    fn stop_service(&self, name: &str) -> Result<String, String> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(|e| format!("scm: {}", e))?;
        let svc = manager
            .open_service(name, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)
            .map_err(|e| {
                let s = e.to_string();
                if s.contains("1060") || s.contains("does not exist") {
                    "服务不存在".to_string()
                } else {
                    format!("打开失败: {}", s)
                }
            })?;
        let st = svc.query_status().map_err(|e| e.to_string())?;
        if st.current_state == ServiceState::Stopped {
            return Ok("本来就是 stopped".into());
        }
        svc.stop()
            .map_err(|e| format!("ControlService: {}", e))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if std::time::Instant::now() >= deadline {
                return Err("停止超时（仍在运行/挂起）".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(400));
            let q = svc.query_status().map_err(|e| e.to_string())?;
            if q.current_state == ServiceState::Stopped {
                return Ok("已停止".into());
            }
        }
    }

    fn services_running_all(&self, names: &[String]) -> Vec<(String, String)> {
        let manager = match ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        {
            Ok(m) => m,
            Err(e) => {
                return names
                    .iter()
                    .map(|n| (n.clone(), format!("scm: {}", e)))
                    .collect()
            }
        };
        names
            .iter()
            .filter_map(|name| {
                let r = manager
                    .open_service(name, ServiceAccess::QUERY_STATUS)
                    .and_then(|svc| Ok(svc.query_status()?.current_state));
                match r {
                    Ok(ServiceState::Stopped) => None,
                    Ok(state) => Some((name.clone(), format!("{:?}", state))),
                    Err(e) => {
                        let s = e.to_string();
                        if s.contains("1060") || s.contains("does not exist") {
                            None // 服务不存在 = 无需清理
                        } else {
                            Some((name.clone(), s))
                        }
                    }
                }
            })
            .collect()
    }
}

pub fn default_ace_service_platform() -> &'static dyn AceServicePlatform {
    static PLATFORM: WindowsAceService = WindowsAceService;
    &PLATFORM
}

/// 查询全部 ACE 服务：返回 (服务名, Ok(状态) | Err(原因))
pub fn query_all() -> Vec<(String, Result<AceState, String>)> {
    default_ace_service_platform().query_all(ACE_SERVICES)
}

/// 停服务并等待进入 stopped（对齐 ace_native.stop_service；返回 (ok, 说明)）
pub fn stop_service(name: &str) -> Result<String, String> {
    default_ace_service_platform().stop_service(name)
}

/// 查一批服务的运行状态：返回非 stopped 的 (服务名, 状态/原因)
pub fn services_running_all(names: &[String]) -> Vec<(String, String)> {
    default_ace_service_platform().services_running_all(names)
}
