// GPU 数据源：PDH 英文计数器（对齐生产 hud_metrics.py）
// 关键：中文 Windows 上 PdhAddCounterW 用本地化名（\GPU 引擎）找不到计数器，
// 必须用 PdhAddEnglishCounterW。显存同理用 \GPU Adapter Memory(*)\Dedicated Usage
// 拿全局用量（DXGI QueryVideoMemoryInfo 的 CurrentUsage 只是单进程用量，会恒 0）。
// 总量走 DXGI GetDesc().DedicatedVideoMemory（选独显/显存最大的适配器）。

use crate::win_util::wide;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1,
};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCollectQueryData, PdhCloseQuery, PdhGetFormattedCounterArrayW,
    PdhGetFormattedCounterValue, PdhOpenQueryW, PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W,
    PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};

/// 适配器信息（DXGI EnumAdapters1）：LUID 键与 PDH 实例名里的 luid_0x…_0x… 对齐
#[derive(Clone, Debug)]
pub struct AdapterInfo {
    pub luid: String,
    pub name: String,
    pub vram: u64,
}

pub fn adapters() -> Vec<AdapterInfo> {
    let mut out = Vec::new();
    unsafe {
        let Ok(factory): Result<IDXGIFactory1, _> = CreateDXGIFactory1() else { return out };
        let mut idx = 0u32;
        loop {
            let Ok(adapter) = factory.EnumAdapters1(idx) else { break };
            if let Ok(desc) = adapter.GetDesc1() {
                let name = String::from_utf16_lossy(
                    &desc.Description[..desc.Description.iter().position(|c| *c == 0).unwrap_or(desc.Description.len())],
                );
                out.push(AdapterInfo {
                    luid: format!("luid_0x{:08X}_0x{:08X}", desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart),
                    name,
                    vram: desc.DedicatedVideoMemory as u64,
                });
            }
            idx += 1;
        }
    }
    out
}

/// 显存总量（字节）：枚举适配器取 DedicatedVideoMemory 最大者（独显优先）
fn vram_total_bytes() -> Option<u64> {
    adapters().iter().map(|a| a.vram).max().filter(|v| *v > 0)
}

/// PDH 长驻查询：两个计数器（GPU Engine 聚合 + Adapter Memory）
struct PdhQuery {
    query: PDH_HQUERY,
    engine: PDH_HCOUNTER,
    memory: PDH_HCOUNTER,
    warmed: bool,
    /// 最近一次数组读取的 (rc, count)，排障用（写进「GPU 采样诊断」日志）
    pub dbg: (u32, u32, u32, u32),
}
// PDH query 只在 HUD 窗口线程使用；HudState 通过 Mutex 共享需 Send。
unsafe impl Send for PdhQuery {}

impl PdhQuery {
    fn new() -> Option<Self> {
        unsafe {
            let mut query = PDH_HQUERY(std::ptr::null_mut());
            if PdhOpenQueryW(None, 0, &mut query) != 0 {
                return None;
            }
            let mut engine = PDH_HCOUNTER(std::ptr::null_mut());
            let mut memory = PDH_HCOUNTER(std::ptr::null_mut());
            let p_engine = wide(r"\GPU Engine(*)\Utilization Percentage");
            let p_mem = wide(r"\GPU Adapter Memory(*)\Dedicated Usage");
            let ok_e = PdhAddEnglishCounterW(
                query, PCWSTR::from_raw(p_engine.as_ptr()), 0, &mut engine,
            ) == 0;
            let ok_m = PdhAddEnglishCounterW(
                query, PCWSTR::from_raw(p_mem.as_ptr()), 0, &mut memory,
            ) == 0;
            if !ok_e && !ok_m {
                let _ = PdhCloseQuery(query);
                return None;
            }
            Some(PdhQuery {
                query,
                engine: if ok_e { engine } else { PDH_HCOUNTER(std::ptr::null_mut()) },
                memory: if ok_m { memory } else { PDH_HCOUNTER(std::ptr::null_mut()) },
                warmed: false,
                dbg: (if ok_e { 1 } else { 0 }, 0, if ok_m { 1 } else { 0 }, 0),
            })
        }
    }

    /// 读计数器全部实例 (实例名, 值)。wildcard counter 必须用 Array API。
    /// 对齐生产 hud_metrics._collect_array：第一次必须返回 PDH_MORE_DATA(0x800007D2)。
    unsafe fn items_counter(counter: PDH_HCOUNTER) -> (u32, u32, Option<Vec<(String, f64)>>) {
        if counter.0.is_null() {
            return (0xFFFF_FFFF, 0, None);
        }
        const PDH_MORE_DATA: u32 = 0x8000_07D2;
        for _attempt in 0..3 {
            let mut size = 0u32;
            let mut count = 0u32;
            let rc = PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, None);
            if rc != PDH_MORE_DATA || size == 0 || count == 0 {
                return (rc, count, None);
            }
            // 使用 u64 对齐缓冲，满足 PDH_FMT_COUNTERVALUE_ITEM_W 8 字节对齐要求
            let words = ((size as usize) + 7) / 8;
            let mut buf = vec![0u64; words];
            let rc = PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                Some(buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W),
            );
            if rc == PDH_MORE_DATA {
                continue;
            }
            if rc != 0 {
                return (rc, count, None);
            }
            let item_size = std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            let byte_len = buf.len() * 8;
            let base = buf.as_ptr() as *const u8;
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..(count as usize).min(byte_len / item_size) {
                let item = &*(base.add(i * item_size) as *const PDH_FMT_COUNTERVALUE_ITEM_W);
                if item.FmtValue.CStatus != 0 {
                    continue;
                }
                let v = item.FmtValue.Anonymous.doubleValue;
                if !v.is_finite() || v < 0.0 {
                    continue;
                }
                let name = windows::core::PCWSTR::from_raw(item.szName.as_ptr())
                    .to_string()
                    .unwrap_or_default();
                out.push((name, v));
            }
            return (0, count, Some(out));
        }
        (PDH_MORE_DATA, 0, None)
    }

    /// 采样一次：PDH 需两次 collect 才有有效值，第一次仅预热。
    fn sample_items(&mut self) -> Option<(Vec<(String, f64)>, Vec<(String, f64)>)> {
        unsafe {
            // 同样每拍只采一次（见 SingleCounter::value 注释），连采两次会把
            // 瞬时百分比算飞。GPU 占用/显存目前是「平均」型计数器，间隔必须 =
            // 真实刷新间隔（HUD 1s）。
            if PdhCollectQueryData(self.query) != 0 {
                self.warmed = false;
                return None;
            }
            if !self.warmed {
                self.warmed = true;
                return None;
            }
            let (rc_e, cnt_e, eng) = Self::items_counter(self.engine);
            let (rc_m, cnt_m, mem) = Self::items_counter(self.memory);
            self.dbg = (rc_e, cnt_e, rc_m, cnt_m);
            Some((eng.unwrap_or_default(), mem.unwrap_or_default()))
        }
    }
}

impl Drop for PdhQuery {
    fn drop(&mut self) {
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

/// 从 PDH 实例名提取 luid 键（"pid_…_luid_0x…_0x…_phys_…" → "luid_0x…_0x…"）
fn instance_luid(name: &str) -> Option<&str> {
    let start = name.find("luid_")?;
    let rest = &name[start..];
    Some(rest.split("_phys").next().unwrap_or(rest))
}

fn sum_for(items: &[(String, f64)], luid: Option<&str>) -> Option<f64> {
    let mut total = 0.0;
    let mut any = false;
    for (name, v) in items {
        let hit = match luid {
            Some(key) => instance_luid(name).map(|l| l == key).unwrap_or(false),
            None => true,
        };
        if hit {
            total += v;
            any = true;
        }
    }
    if any { Some(total) } else { None }
}

/// GPU 采样器（长驻 PDH 查询 + DXGI 选卡）
/// gpu_select：auto=显存最大 / load=占用最大 / luid:<键>=精确指定（连续 3 轮消失回落 auto）
pub struct GpuSampler {
    query: Option<PdhQuery>,
    adapters: Vec<AdapterInfo>,
    select: String,
    miss: u32,
}

impl GpuSampler {
    pub fn new() -> Self {
        GpuSampler {
            query: PdhQuery::new(),
            adapters: adapters(),
            select: "auto".into(),
            miss: 0,
        }
    }

    pub fn set_select(&mut self, s: &str) {
        if s != self.select {
            self.select = s.to_string();
            self.miss = 0;
        }
    }

    fn auto_luid(&self) -> Option<String> {
        self.adapters.iter().max_by_key(|a| a.vram).map(|a| a.luid.clone())
    }

    /// 采样一次：返回 (gpu_pct, vram_pct, 已用字节, 总量字节)
    pub fn sample(&mut self) -> (Option<f64>, Option<f64>, Option<u64>, Option<u64>) {
        let Some((eng, mem)) = self.query.as_mut().and_then(|q| q.sample_items()) else {
            return (None, None, None, None);
        };
        let target: Option<String> = if self.select == "load" {
            // 按 luid 分组求和，取占用最大者
            let mut groups: Vec<(String, f64)> = Vec::new();
            for (name, v) in &eng {
                if let Some(key) = instance_luid(name) {
                    match groups.iter_mut().find(|(k, _)| k == key) {
                        Some(g) => g.1 += v,
                        None => groups.push((key.to_string(), *v)),
                    }
                }
            }
            groups.into_iter().max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal)).map(|(k, _)| k)
        } else if let Some(key) = self.select.strip_prefix("luid:") {
            if self.adapters.iter().any(|a| a.luid == key) {
                self.miss = 0;
                Some(key.to_string())
            } else {
                self.miss += 1;
                if self.miss >= 3 { self.auto_luid() } else { Some(key.to_string()) }
            }
        } else {
            self.auto_luid()
        };
        let gpu = sum_for(&eng, target.as_deref()).map(|v| v.clamp(0.0, 100.0));
        let used = sum_for(&mem, target.as_deref());
        let cached_max_vram = self.adapters.iter().map(|a| a.vram).max().filter(|v| *v > 0);
        let total = target.as_deref()
            .and_then(|k| self.adapters.iter().find(|a| a.luid == k).map(|a| a.vram))
            .filter(|v| *v > 0)
            .or(cached_max_vram)
            .or_else(vram_total_bytes);
        let vram = match (used, total) {
            (Some(u), Some(t)) if t > 0 => Some((u / t as f64 * 100.0).clamp(0.0, 100.0)),
            _ => None,
        };
        (gpu, vram, used.map(|u| u as u64), total)
    }

    /// 诊断信息（写日志用）
    pub fn diagnostics(&self) -> String {
        let dbg = match self.query.as_ref() {
            Some(q) => format!(
                "eng_rc={:#x} eng_n={} mem_rc={:#x} mem_n={}",
                q.dbg.0, q.dbg.1, q.dbg.2, q.dbg.3
            ),
            None => "eng_rc=-".to_string(),
        };
        format!(
            "pdh={} {} select={} adapters={} vram_total={}",
            if self.query.is_some() { "ok" } else { "fail" },
            dbg,
            self.select,
            self.adapters.len(),
            self.adapters.iter().map(|a| a.vram).max().filter(|v| *v > 0)
                .or_else(vram_total_bytes)
                .map(|v| format!("{}MB", v / 1024 / 1024))
                .unwrap_or_else(|| "?".into()),
        )
    }
}

/// 单个英文计数器（HUD 的 CPU 频率 = 注册表 ~MHz × % Processor Performance）
pub struct SingleCounter {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    warmed: bool,
}
unsafe impl Send for SingleCounter {}

impl SingleCounter {
    pub fn new(path: &str) -> Option<Self> {
        unsafe {
            let mut query = PDH_HQUERY(std::ptr::null_mut());
            if PdhOpenQueryW(None, 0, &mut query) != 0 { return None; }
            let mut counter = PDH_HCOUNTER(std::ptr::null_mut());
            let w = wide(path);
            if PdhAddEnglishCounterW(query, PCWSTR::from_raw(w.as_ptr()), 0, &mut counter) != 0 {
                let _ = PdhCloseQuery(query);
                return None;
            }
            Some(SingleCounter { query, counter, warmed: false })
        }
    }

    pub fn value(&mut self) -> Option<f64> {
        unsafe {
            // 每拍只采集一次：PDH 自己按「相邻两次采集」算速率/百分比。
            // v0.6.2 里这里连采两次（间隔几微秒），瞬时百分比会算成 130%~160%，
            // 直接表现成 CPU 频率跳到 5GHz 以上（实际 12600KF 上限 4.9GHz）。
            if PdhCollectQueryData(self.query) != 0 {
                self.warmed = false;
                return None;
            }
            if !self.warmed { self.warmed = true; return None; }
            let mut v = PDH_FMT_COUNTERVALUE::default();
            if PdhGetFormattedCounterValue(self.counter, PDH_FMT_DOUBLE, None, &mut v) != 0 {
                return None;
            }
            if v.CStatus != 0 { return None; }
            let x = v.Anonymous.doubleValue;
            if x.is_finite() { Some(x) } else { None }
        }
    }
}

impl Drop for SingleCounter {
    fn drop(&mut self) { unsafe { let _ = PdhCloseQuery(self.query); } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_luid_extracts_luid_prefix() {
        assert_eq!(
            instance_luid("pid_1234_luid_0x00000000_0x00012a3b_phys_0_eng_0_engtype_3D"),
            Some("luid_0x00000000_0x00012a3b")
        );
        assert_eq!(instance_luid("no_identifier_here"), None);
    }

    #[test]
    fn sum_for_filters_by_target_luid() {
        let items = vec![
            ("pid_1_luid_0x0_0x1_phys_0_eng_0".to_string(), 12.5),
            ("pid_2_luid_0x0_0x1_phys_0_eng_1".to_string(), 7.5),
            ("pid_3_luid_0x0_0x2_phys_0_eng_0".to_string(), 40.0),
        ];
        assert_eq!(sum_for(&items, Some("luid_0x0_0x1")), Some(20.0));
        assert_eq!(sum_for(&items, Some("luid_0x0_0x2")), Some(40.0));
        assert_eq!(sum_for(&items, Some("luid_0x0_0x9")), None);
        assert_eq!(sum_for(&items, None), Some(60.0));
    }
}
