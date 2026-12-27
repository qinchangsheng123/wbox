// 皮肤层：对齐生产 skins.py 的 token 模型 + 外部皮肤包加载。
// 三条硬约束（生产 skins.py 头注）：
//   1. 皮肤是纯数据，只读 json，不执行任何代码。
//   2. #RRGGBBAA 预合成：glass 先叠舞台色，其余 token 再叠 glass 结果（顺序不能反）。
//   3. 内置配色写死在代码里（plain / kuan / google，对齐生产 skins.py）；
//      用户皮肤仍可走 skins/<id>/skin.json + 校验。

use std::collections::HashMap;
use std::path::Path;

/// 轻量 4 字节 RGBA 色值（替代 egui::Color32，彻底移除 egui 依赖链）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Color32([u8; 4]);

impl Color32 {
    pub const GRAY: Self = Self([160, 160, 160, 255]);
    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self([r, g, b, 255])
    }
    pub const fn r(self) -> u8 { self.0[0] }
    pub const fn g(self) -> u8 { self.0[1] }
    pub const fn b(self) -> u8 { self.0[2] }
    pub const fn a(self) -> u8 { self.0[3] }
}

/// 26 个颜色 token（skins.py:28-38，含 glass_edge）
pub const TOKENS: &[&str] = &[
    "fg", "t2", "t3", "t4", "hair", "hair_strong", "fill", "fill_2", "press", "inset",
    "glass", "glass_hi", "glass_line", "glass_edge", "switch_off", "knob", "on", "on_knob",
    "icon_bg", "icon_fg", "menu_base", "pop_base", "amb0", "amb1", "amb2", "amb3",
];
const DESIGN_ONLY: &[&str] = &["amb0", "amb1", "amb2", "amb3"];
const STAGE_LIGHT: (u8, u8, u8) = (0xED, 0xED, 0xF1);
const STAGE_DARK: (u8, u8, u8) = (0x10, 0x10, 0x14);
pub const API_VERSION: i64 = 1;
/// 功能插件占用的 id，皮肤不许重名（skins.py:51）
const PLUGIN_IDS: &[&str] = &["ace", "afterburner", "gamepp", "popup", "desktop_hud"];

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub bg: Color32,
    pub title_bg: Color32,
    pub row_bg: Color32,
    pub fill: Color32,
    pub press: Color32,
    pub inset: Color32,
    pub text: Color32,
    pub text2: Color32,
    pub text3: Color32,
    pub text4: Color32,
    pub hair: Color32,
    pub hair_strong: Color32,
    pub switch_off: Color32,
    pub knob: Color32,
    pub on: Color32,
    pub on_knob: Color32,
    pub danger: Color32,
}

/// 皮肤尺寸（skin.json metrics，逻辑 px）
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct Metrics {
    pub row: f32,
    pub font: f32,
    pub icon: f32,
    pub titlebar: f32,
}

impl Default for Metrics {
    fn default() -> Self {
        Metrics { row: 40.0, font: 13.0, icon: 16.0, titlebar: 36.0 }
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Skin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub builtin: bool,
    pub metrics: Metrics,
    light: HashMap<String, Color32>,
    dark: HashMap<String, Color32>,
}

/// 目录条目：api 过新的包 skin=None + reason="api"（生产 catalog：不能假装它不存在）
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct SkinEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub builtin: bool,
    /// 生产 v2.23+ 面板：外部包只有带 panel.json 才作为「当前面板」条目；
    /// 旧 .wbskin 颜色包没有 panel.json，不再进入设置页（内置三配色保留）。
    pub panel: bool,
    pub reason: String,
    pub skin: Option<Skin>,
}

// ---- 颜色工具（skins.py:121-176） ----

fn parse_color(s: &str) -> Result<(u8, u8, u8, f64), String> {
    let s = s.trim();
    let body = s.strip_prefix('#').ok_or_else(|| format!("颜色必须以 # 开头：{}", s))?;
    if !body.is_ascii() {
        return Err(format!("颜色含非法字符：{}", s));
    }
    let body: String = if body.len() == 3 {
        body.chars().flat_map(|c| [c, c]).collect()
    } else {
        body.to_string()
    };
    if body.len() != 6 && body.len() != 8 {
        return Err(format!("颜色长度必须是 6 或 8 位十六进制：{}", s));
    }
    let mut vals = [0u8; 4];
    vals[3] = 255;
    for i in 0..body.len() / 2 {
        vals[i] = u8::from_str_radix(&body[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("颜色含非法十六进制字符：{}", s))?;
    }
    Ok((vals[0], vals[1], vals[2], vals[3] as f64 / 255.0))
}

fn over(fg: &str, bg: (u8, u8, u8)) -> Result<Color32, String> {
    let (r, g, b, a) = parse_color(fg)?;
    if a >= 1.0 {
        return Ok(Color32::from_rgb(r, g, b));
    }
    let mix = |f: u8, b: u8| (f as f64 * a + b as f64 * (1.0 - a)).round() as u8;
    Ok(Color32::from_rgb(mix(r, bg.0), mix(g, bg.1), mix(b, bg.2)))
}

/// 原始 token（可带 alpha）→ 不透明色。glass 先叠舞台，其余叠 glass 结果。
fn flatten(raw: &serde_json::Map<String, serde_json::Value>, dark: bool) -> Result<HashMap<String, Color32>, String> {
    let stage = if dark { STAGE_DARK } else { STAGE_LIGHT };
    let glass_s = raw.get("glass").and_then(|v| v.as_str()).ok_or("缺少 glass")?;
    let (r, g, b, _) = parse_color(glass_s)?;
    let base = over(glass_s, stage)?;
    let base_rgb = (base.r(), base.g(), base.b());
    let _ = (r, g, b);
    let mut out = HashMap::new();
    for (key, val) in raw {
        if DESIGN_ONLY.contains(&key.as_str()) {
            continue;
        }
        let s = val.as_str().ok_or_else(|| format!("{} 必须是字符串", key))?;
        let c = if key == "glass" {
            Color32::from_rgb(base_rgb.0, base_rgb.1, base_rgb.2)
        } else {
            over(s, base_rgb)?
        };
        out.insert(key.clone(), c);
    }
    Ok(out)
}

// ---- 校验（skins.py:233-302） ----

pub fn id_ok(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 2 || b.len() > 32 || !b[0].is_ascii_lowercase() {
        return false;
    }
    b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

pub fn validate(data: &serde_json::Value, expect_id: Option<&str>) -> Result<(), String> {
    let obj = data.as_object().ok_or("skin.json 顶层必须是对象")?;
    for key in ["id", "name", "version", "api", "engine", "performance", "chrome", "metrics", "radius", "light"] {
        if !obj.contains_key(key) {
            return Err(format!("skin.json 缺少必填字段 {}", key));
        }
    }
    let sid = obj["id"].as_str().ok_or("id 必须是字符串")?;
    if !id_ok(sid) {
        return Err(format!("id 必须是小写字母开头、只含小写字母数字连字符：{}", sid));
    }
    if let Some(expect) = expect_id {
        if sid != expect {
            return Err(format!("id ({}) 与目录名 ({}) 不一致", sid, expect));
        }
    }
    if PLUGIN_IDS.contains(&sid) {
        return Err(format!("id {} 与功能插件重名", sid));
    }
    let name = obj["name"].as_str().ok_or("name 必须是非空字符串")?;
    if name.trim().is_empty() || name.chars().count() > 12 {
        return Err("name 必须是非空且不超过 12 个字".into());
    }
    let ver = obj["version"].as_str().ok_or("version 必须是字符串")?;
    let parts: Vec<&str> = ver.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit())) {
        return Err(format!("version 必须是三段式 X.Y.Z：{}", ver));
    }
    let api = obj["api"].as_i64().filter(|_| !obj["api"].is_boolean()).ok_or("api 必须是正整数")?;
    if api <= 0 {
        return Err("api 必须是正整数".into());
    }
    if api > API_VERSION {
        return Err(format!("皮肤要求 api={}，当前只支持 api={}", api, API_VERSION));
    }
    let engine = obj["engine"].as_str().unwrap_or("");
    if engine != "flat" && engine != "bitmap" {
        return Err("engine 只能是 flat / bitmap".into());
    }
    let perf = obj["performance"].as_str().unwrap_or("");
    if perf != "minimal" && perf != "standard" {
        return Err("performance 只能是 minimal / standard".into());
    }
    let chrome = obj["chrome"].as_str().unwrap_or("");
    if chrome != "system" && chrome != "custom" {
        return Err("chrome 只能是 system / custom".into());
    }
    let metrics = obj["metrics"].as_object().ok_or("metrics 必须是对象")?;
    for key in ["row", "font", "icon", "titlebar"] {
        let v = metrics.get(key).and_then(|v| v.as_i64()).filter(|_| !metrics.get(key).map(|v| v.is_boolean()).unwrap_or(false));
        match v {
            Some(n) if n > 0 => {}
            _ => return Err(format!("metrics.{} 必须是正整数", key)),
        }
    }
    let radius = obj["radius"].as_object().ok_or("radius 必须是对象")?;
    for key in ["window", "card", "row"] {
        match radius.get(key).and_then(|v| v.as_i64()) {
            Some(n) if n >= 0 => {}
            _ => return Err(format!("radius.{} 必须是非负整数", key)),
        }
    }
    for key in ["light", "dark"] {
        let Some(block) = obj.get(key) else { continue };
        let block = block.as_object().ok_or_else(|| format!("{} 必须是对象", key))?;
        let missing: Vec<&str> = TOKENS.iter().filter(|t| !block.contains_key(**t)).copied().collect();
        if !missing.is_empty() {
            return Err(format!("{} 缺少 {} 个 token：{}", key, missing.len(), missing.join(", ")));
        }
        for tok in TOKENS {
            let s = block[*tok].as_str().ok_or_else(|| format!("{} 必须是字符串", tok))?;
            parse_color(s)?;
        }
    }
    let row = metrics.get("row").and_then(|v| v.as_i64()).unwrap_or(0);
    if perf == "minimal" {
        if obj.get("assets").map(|a| !a.is_null()).unwrap_or(false) {
            return Err("performance=minimal 的皮肤不许带 assets".into());
        }
        if row > 44 {
            return Err("performance=minimal 的行高不得超过 44".into());
        }
    } else if perf == "standard" && row > 56 {
        return Err("performance=standard 的行高不得超过 56".into());
    }
    Ok(())
}

fn skin_from(data: &serde_json::Value, builtin: bool) -> Result<Skin, String> {
    validate(data, None)?;
    let obj = data.as_object().ok_or("skin.json 顶层必须是对象")?;
    let m = &obj["metrics"];
    let metrics = Metrics {
        row: m["row"].as_i64().unwrap_or(40) as f32,
        font: m["font"].as_i64().unwrap_or(13) as f32,
        icon: m["icon"].as_i64().unwrap_or(16) as f32,
        titlebar: m["titlebar"].as_i64().unwrap_or(36) as f32,
    };
    let light_raw = obj["light"].as_object().ok_or("light 必须是对象")?;
    let dark_raw = obj.get("dark").and_then(|v| v.as_object()).unwrap_or(light_raw);
    Ok(Skin {
        id: obj["id"].as_str().unwrap_or("plain").to_string(),
        name: obj["name"].as_str().unwrap_or("默认").to_string(),
        version: obj["version"].as_str().unwrap_or("1.0.0").to_string(),
        description: obj.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        builtin,
        metrics,
        light: flatten(light_raw, false)?,
        dark: flatten(dark_raw, true)?,
    })
}

impl Skin {
    pub fn palette(&self, dark: bool) -> Palette {
        let t = if dark { &self.dark } else { &self.light };
        let g = |k: &str| t.get(k).copied().unwrap_or(Color32::GRAY);
        Palette {
            bg: g("glass"),
            title_bg: g("glass_hi"),
            row_bg: g("fill_2"),
            fill: g("fill"),
            press: g("press"),
            inset: g("inset"),
            text: g("fg"),
            text2: g("t2"),
            text3: g("t3"),
            text4: g("t4"),
            hair: g("hair"),
            hair_strong: g("hair_strong"),
            switch_off: g("switch_off"),
            knob: g("knob"),
            on: g("on"),
            on_knob: g("on_knob"),
            danger: if dark { Color32::from_rgb(255, 138, 128) } else { Color32::from_rgb(179, 38, 30) },
        }
    }
}

// ---- 内置 plain（skins.py:67-108，唯一内置） ----

const PLAIN_LIGHT_RAW: &str = r##"{
 "fg":"#000000","t2":"#595959","t3":"#767676","t4":"#A3A3A3",
 "hair":"#E6E6E6","hair_strong":"#CFCFCF","fill":"#F0F0F0","fill_2":"#F7F7F7","press":"#E6E6E6",
 "inset":"#FAFAFA","glass":"#FFFFFF","glass_hi":"#FFFFFF","glass_line":"#E6E6E6","glass_edge":"#B0B0B0",
 "switch_off":"#C9C9C9","knob":"#FFFFFF","on":"#111111","on_knob":"#FFFFFF",
 "icon_bg":"#111111","icon_fg":"#FFFFFF","menu_base":"#FFFFFF","pop_base":"#FFFFFF",
 "amb0":"#FFFFFF","amb1":"#F5F5F5","amb2":"#E8E8E8","amb3":"#FAFAFA"}"##;
const PLAIN_DARK_RAW: &str = r##"{
 "fg":"#F2F2F2","t2":"#B3B3B3","t3":"#8C8C8C","t4":"#5E5E5E",
 "hair":"#242424","hair_strong":"#333333","fill":"#1E1E1E","fill_2":"#181818","press":"#2A2A2A",
 "inset":"#141414","glass":"#111111","glass_hi":"#111111","glass_line":"#2A2A2A","glass_edge":"#3A3A3A",
 "switch_off":"#3A3A3A","knob":"#EDEDED","on":"#EDEDED","on_knob":"#111111",
 "icon_bg":"#FFFFFF","icon_fg":"#000000","menu_base":"#111111","pop_base":"#111111",
  "amb0":"#0A0A0A","amb1":"#141414","amb2":"#000000","amb3":"#111111"}"##;

// 生产 skins.py v2.27.1：kuan（酷安绿）与 google（谷歌蓝）只覆盖 token，不动 metrics/radius。
const KUAN_LIGHT_RAW: &str = r##"{
 "fg":"#0A2216","t2":"#40584A","t3":"#5F7368","t4":"#93A69A",
 "hair":"#DCE9E1","hair_strong":"#BFD3C6","fill":"#E9F2EC","fill_2":"#F3F9F5","press":"#DCEAE2",
 "inset":"#F3F9F5","glass":"#FCFEFD","glass_hi":"#FCFEFD","glass_line":"#DCE9E1","glass_edge":"#9DB5A5",
 "switch_off":"#C2D2C6","knob":"#FFFFFF","on":"#0C8040","on_knob":"#FFFFFF",
 "icon_bg":"#0C8040","icon_fg":"#FFFFFF",
 "amb0":"#F2F7F3","amb1":"#FFFFFF","amb2":"#DCEAE0","amb3":"#F8FBF9"}"##;
const KUAN_DARK_RAW: &str = r##"{
 "fg":"#E7EFE9","t2":"#A2B4A9","t3":"#7E918A","t4":"#566A5F",
 "hair":"#1B2620","hair_strong":"#293830","fill":"#16211B","fill_2":"#121A16","press":"#1F2C25",
 "inset":"#0F1613","glass":"#0C1310","glass_hi":"#0C1310","glass_line":"#1F2C25","glass_edge":"#2A3A31",
 "switch_off":"#2C3D34","knob":"#DCE8E1","on":"#34D07A","on_knob":"#08130D",
 "icon_bg":"#34D07A","icon_fg":"#08130D",
 "amb0":"#070D09","amb1":"#0F1A14","amb2":"#040807","amb3":"#0C1712"}"##;
const GOOGLE_LIGHT_RAW: &str = r##"{
 "fg":"#0A1A2C","t2":"#3C516B","t3":"#5C7189","t4":"#92A3B6",
 "hair":"#E1E8F1","hair_strong":"#C4D0DE","fill":"#E3EAF3","fill_2":"#ECF1F8","press":"#D6E0EC",
 "inset":"#ECF1F8","glass":"#F4F7FB","glass_hi":"#FAFCFF","glass_line":"#DEE6F0","glass_edge":"#A6B4C6",
 "switch_off":"#C2CEDC","knob":"#FFFFFF","on":"#1A73E8","on_knob":"#FFFFFF",
 "icon_bg":"#1A73E8","icon_fg":"#FFFFFF",
 "amb0":"#E9EEF5","amb1":"#F7FAFD","amb2":"#D3DEEB","amb3":"#EFF4F9"}"##;
const GOOGLE_DARK_RAW: &str = r##"{
 "fg":"#E8EFF7","t2":"#A7B8CB","t3":"#7E92A9","t4":"#53667C",
 "hair":"#1A2534","hair_strong":"#2A3A50","fill":"#16202E","fill_2":"#111A26","press":"#1E2C3E",
 "inset":"#0E1724","glass":"#0B131F","glass_hi":"#121C2B","glass_line":"#22334A","glass_edge":"#33465F",
 "switch_off":"#32445C","knob":"#DCE6F0","on":"#8AB4F8","on_knob":"#06121F",
 "icon_bg":"#8AB4F8","icon_fg":"#06121F",
 "amb0":"#060B12","amb1":"#0E1826","amb2":"#03060B","amb3":"#0B1520"}"##;

fn parse_builtin_value(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| {
        serde_json::Value::Object(serde_json::Map::new())
    })
}

fn fallback_plain_skin() -> Skin {
    Skin {
        id: "plain".into(),
        name: "默认".into(),
        version: "1.2.0".into(),
        description: "内置皮肤常量异常时的最小回退".into(),
        builtin: true,
        metrics: Metrics::default(),
        light: HashMap::new(),
        dark: HashMap::new(),
    }
}

pub fn builtin_plain() -> Skin {
    let data = serde_json::json!({
        "id": "plain", "name": "默认", "version": "1.2.0", "api": 1,
        "engine": "flat", "performance": "minimal", "chrome": "custom",
        "author": "WBOX", "description": "方角纯色，零位图零动画",
        "metrics": {"row": 40, "font": 13, "icon": 16, "titlebar": 36},
        "radius": {"window": 0, "card": 0, "row": 0},
        "light": parse_builtin_value(PLAIN_LIGHT_RAW),
        "dark": parse_builtin_value(PLAIN_DARK_RAW),
    });
    match skin_from(&data, true) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[skin] 内置 plain 配置异常，使用最小回退: {}", e);
            fallback_plain_skin()
        }
    }
}

fn merge_tokens(dst: &mut serde_json::Value, over: &str) -> Result<(), String> {
    let over: serde_json::Value =
        serde_json::from_str(over).map_err(|e| format!("内置配色 JSON 非法: {}", e))?;
    if let (Some(dst), Some(src)) = (dst.as_object_mut(), over.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    Ok(())
}

fn builtin_variant_skin(
    id: &str,
    name: &str,
    description: &str,
    light_over: &str,
    dark_over: &str,
) -> Result<Skin, String> {
    let mut light: serde_json::Value = serde_json::from_str(PLAIN_LIGHT_RAW)
        .map_err(|e| format!("内置 plain light JSON 非法: {}", e))?;
    let mut dark: serde_json::Value = serde_json::from_str(PLAIN_DARK_RAW)
        .map_err(|e| format!("内置 plain dark JSON 非法: {}", e))?;
    merge_tokens(&mut light, light_over)?;
    merge_tokens(&mut dark, dark_over)?;
    let data = serde_json::json!({
        "id": id, "name": name, "version": "1.0.0", "api": 1,
        "engine": "flat", "performance": "minimal", "chrome": "custom",
        "author": "WBOX", "description": description,
        "metrics": {"row": 40, "font": 13, "icon": 16, "titlebar": 36},
        "radius": {"window": 0, "card": 0, "row": 0},
        "light": light, "dark": dark,
    });
    skin_from(&data, true)
}

fn builtin_variant(id: &str, name: &str, description: &str, light_over: &str, dark_over: &str) -> Skin {
    match builtin_variant_skin(id, name, description, light_over, dark_over) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[skin] 内置配色 {} 构建失败，回退 plain: {}", id, e);
            builtin_plain()
        }
    }
}

pub fn builtin_kuan() -> Skin {
    builtin_variant("kuan", "酷安绿", "酷安绿配色（对齐生产 skins.py v2.27.1）", KUAN_LIGHT_RAW, KUAN_DARK_RAW)
}

pub fn builtin_google() -> Skin {
    builtin_variant("google", "谷歌蓝", "谷歌蓝配色（对齐生产 skins.py v2.28.0）", GOOGLE_LIGHT_RAW, GOOGLE_DARK_RAW)
}

/// 读一个皮肤目录 `<base>/skins/<id>/skin.json`（skins.py:320-333）
pub fn load_dir(path: &Path, expect_id: &str) -> Result<Skin, String> {
    let manifest = path.join("skin.json");
    let text = std::fs::read_to_string(&manifest)
        .map_err(|e| format!("skin.json 读不出来：{}", e))?;
    let text = text.trim_start_matches('\u{feff}');
    let data: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| format!("skin.json 解析失败：{}", e))?;
    validate(&data, Some(expect_id))?;
    skin_from(&data, false)
}

fn builtin_entries() -> Vec<SkinEntry> {
    static BUILTINS: std::sync::OnceLock<[Skin; 3]> = std::sync::OnceLock::new();
    let arr = BUILTINS.get_or_init(|| [builtin_plain(), builtin_kuan(), builtin_google()]);
    arr.iter()
        .map(|s| SkinEntry {
            id: s.id.clone(),
            name: s.name.clone(),
            version: s.version.clone(),
            description: s.description.clone(),
            builtin: true,
            panel: false,
            reason: String::new(),
            skin: Some(s.clone()),
        })
        .collect()
}

/// 内置在前、用户在后；坏包跳过，api 过新留「需要更新」条目（skins.py:369-410）
pub fn catalog(base: &Path) -> Vec<SkinEntry> {
    let mut found: Vec<SkinEntry> = builtin_entries();
    let root = base.join("skins");
    let Ok(rd) = std::fs::read_dir(&root) else { return found };
    let mut names: Vec<String> = rd.filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let sub = root.join(&name);
        match load_dir(&sub, &name) {
            Ok(s) => {
                if found.iter().any(|x| x.builtin && x.id == s.id) {
                    continue;
                }
                found.retain(|x| x.id != s.id);
                found.push(SkinEntry {
                    id: s.id.clone(), name: s.name.clone(), version: s.version.clone(),
                    description: s.description.clone(), builtin: false,
                    panel: sub.join("panel.json").is_file(), reason: String::new(),
                    skin: Some(s),
                });
            }
            Err(_) => {
                // api 过新：读原始 meta 留禁用条目，其余坏包静默跳过
                if let Ok(text) = std::fs::read_to_string(sub.join("skin.json")) {
                    if let Ok(raw) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
                        let api = raw.get("api").and_then(|v| v.as_i64()).unwrap_or(0);
                        if api > API_VERSION {
                            found.push(SkinEntry {
                                id: name.clone(),
                                name: raw.get("name").and_then(|v| v.as_str()).unwrap_or(&name).to_string(),
                                version: raw.get("version").and_then(|v| v.as_str()).unwrap_or("?").to_string(),
                                description: raw.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                builtin: false, panel: sub.join("panel.json").is_file(),
                                reason: "api".into(), skin: None,
                            });
                        }
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_builtin_valid() {
        let s = builtin_plain();
        assert_eq!(s.id, "plain");
        let p = s.palette(false);
        assert_eq!(p.bg, Color32::from_rgb(255, 255, 255));
        assert_eq!(p.on, Color32::from_rgb(17, 17, 17));
        let d = s.palette(true);
        assert_eq!(d.bg, Color32::from_rgb(17, 17, 17));
    }

    #[test]
    fn builtin_kuan_google_match_production() {
        let k = builtin_kuan();
        assert_eq!(k.id, "kuan");
        assert_eq!(k.palette(false).on, Color32::from_rgb(12, 128, 64));
        let g = builtin_google();
        assert_eq!(g.id, "google");
        assert_eq!(g.palette(false).on, Color32::from_rgb(26, 115, 232));
        assert_eq!(g.palette(true).on, Color32::from_rgb(138, 180, 248));
        let c = catalog(Path::new(r"Z:\definitely-missing-wbox-rs"));
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].id, "plain");
    }

    #[test]
    fn invalid_builtin_variant_falls_back_without_panic() {
        let s = builtin_variant("bad", "坏配色", "bad", "{broken", "[]");
        assert_eq!(s.id, "plain", "非法内置配色应回退到 plain 而不是 panic");
        let p = s.palette(false);
        assert_eq!(p.bg, Color32::from_rgb(255, 255, 255));
    }

    #[test]
    fn alpha_precompose_order() {
        // glass 半透明白叠舞台 → 其余 token 叠 glass 结果（不是舞台）
        let raw: serde_json::Value = serde_json::from_str(r##"{
            "glass":"#FFFFFF80","fill":"#00000080","fg":"#000000",
            "t2":"#000000","t3":"#000000","t4":"#000000","hair":"#000000","hair_strong":"#000000",
            "fill_2":"#000000","press":"#000000","inset":"#000000","glass_hi":"#FFFFFF",
            "glass_line":"#000000","glass_edge":"#000000","switch_off":"#000000","knob":"#FFFFFF",
            "on":"#000000","on_knob":"#FFFFFF","icon_bg":"#000000","icon_fg":"#FFFFFF",
            "menu_base":"#FFFFFF","pop_base":"#FFFFFF","amb0":"#FFFFFF","amb1":"#FFFFFF","amb2":"#FFFFFF","amb3":"#FFFFFF"}"##).unwrap();
        let out = flatten(raw.as_object().unwrap(), false).unwrap();
        // glass = 白 50% 叠 #EDEDF1 ≈ (246,246,248)
        let g = out["glass"];
        assert!(g.r() > 240 && g.r() < 252);
        // fill = 黑 50% 叠 glass（≈123），而不是叠舞台（≈118）
        let f = out["fill"];
        assert!((f.r() as i32 - g.r() as i32 / 2).abs() <= 1);
    }

    #[test]
    fn validate_rejects_bad() {
        let mut good: serde_json::Value = serde_json::from_str(include_str!("../tests/skin_ok.json")).unwrap();
        assert!(validate(&good, None).is_ok());
        good["id"] = serde_json::json!("ace");
        assert!(validate(&good, None).is_err());
        good["id"] = serde_json::json!("ok-skin");
        good["version"] = serde_json::json!("1.0");
        assert!(validate(&good, None).is_err());
        good["version"] = serde_json::json!("1.0.0");
        good["api"] = serde_json::json!(99);
        assert!(validate(&good, None).is_err());
    }

    #[test]
    fn color_forms() {
        assert!(parse_color("#ABC").is_ok());
        assert!(parse_color("#AABBCC").is_ok());
        assert!(parse_color("#AABBCC80").is_ok());
        assert!(parse_color("AABBCC").is_err());
        assert!(parse_color("#GGHHII").is_err());
    }

    #[test]
    fn catalog_marks_panel_packages_and_hides_legacy_skins() {
        let base = std::env::temp_dir().join(format!("wbox-rs-skin-panel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("skins/legacy-skin")).unwrap();
        std::fs::create_dir_all(base.join("skins/panel-skin")).unwrap();
        let src = include_str!("../tests/skin_ok.json");
        std::fs::write(base.join("skins/legacy-skin/skin.json"),
            src.replace("kuan-green", "legacy-skin")).unwrap();
        std::fs::write(base.join("skins/panel-skin/skin.json"),
            src.replace("kuan-green", "panel-skin")).unwrap();
        std::fs::write(base.join("skins/panel-skin/panel.json"),
            r#"{"format":"wbox-panel-rust-v1","id":"panel-skin"}"#).unwrap();
        let c = catalog(&base);
        let legacy = c.iter().find(|e| e.id == "legacy-skin").unwrap();
        assert!(!legacy.builtin && !legacy.panel);
        let panel = c.iter().find(|e| e.id == "panel-skin").unwrap();
        assert!(!panel.builtin && panel.panel);
        let _ = std::fs::remove_dir_all(&base);
    }
}
