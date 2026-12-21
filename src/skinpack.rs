// 面板包/皮肤包安装/卸载：对齐生产 skin_package.py 的 zip 层校验。
// .wbskin 或纯 Rust 数据型 .wbpanel = zip，根目录 skin.json/preview.png/README.md
// + 可选 panel.json + assets/；生产 wbpanel 里的 panel.py 代码在纯 Rust 版不执行。
// 白名单 .json/.png/.md，≤32 文件 / 实际解压字节 ≤4MB；拒加密/穿越/尾点空格。

use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_FILES: usize = 32;
const MAX_TOTAL: u64 = 4 * 1024 * 1024;
const MAX_ARCHIVE: u64 = 4 * 1024 * 1024;

fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.starts_with('/') || name.starts_with('\\') || name.contains(':') {
        return Err(format!("非法路径：{}", name));
    }
    for comp in name.split(['/', '\\']) {
        if comp == ".." || comp.ends_with('.') || comp.ends_with(' ') {
            return Err(format!("非法路径成分：{}", name));
        }
    }
    Ok(())
}

/// 安装 .wbskin/.zip：使用 zip::ZipArchive 校验并按真实解压字节限流 → 原子替换 skins/<id>/ → 返回皮肤。
pub fn install(archive: &Path, base: &Path) -> Result<super::skin::Skin, String> {
    let meta = std::fs::metadata(archive).map_err(|e| format!("读不到文件：{}", e))?;
    if meta.len() > MAX_ARCHIVE {
        return Err("皮肤包超过 4MB 上限".into());
    }
    let file = std::fs::File::open(archive).map_err(|e| format!("读包失败：{}", e))?;
    let mut z = zip::ZipArchive::new(file).map_err(|e| format!("不是有效的 zip：{}", e))?;
    if z.len() > MAX_FILES {
        return Err(format!("包内文件数 {} 超过上限 {}", z.len(), MAX_FILES));
    }
    let mut total: u64 = 0;
    let mut manifest: Option<Vec<u8>> = None;
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for idx in 0..z.len() {
        let entry = z.by_index(idx).map_err(|e| format!("zip 条目损坏：{}", e))?;
        let name = entry.name().to_string();
        if entry.is_dir() || name.ends_with('/') {
            continue;
        }
        if entry.encrypted() {
            return Err(format!("不支持加密 zip：{}", name));
        }
        check_name(&name)?;
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".py") {
            return Err("Python 面板代码不能在纯 Rust 版本执行；Rust 面板包只支持数据型（根目录 skin.json）".into());
        }
        let ext_ok = lower.ends_with(".json") || lower.ends_with(".png") || lower.ends_with(".md");
        if !ext_ok {
            return Err(format!("白名单外文件：{}（只许 .json/.png/.md）", name));
        }
        let root_ok = name == "skin.json" || name == "panel.json" || name == "preview.png" || name == "README.md"
            || name.starts_with("assets/");
        if !root_ok {
            return Err(format!("只许根目录 skin.json/preview.png/README.md 与 assets/：{}", name));
        }
        let remain = MAX_TOTAL.saturating_sub(total);
        let mut bytes = Vec::new();
        entry
            .take(remain + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("解压失败 {}：{}", name, err))?;
        if bytes.len() as u64 > remain {
            return Err("包内文件总大小超过 4MB 上限".into());
        }
        total += bytes.len() as u64;
        if name == "skin.json" {
            manifest = Some(bytes.clone());
        }
        files.push((name, bytes));
    }
    let manifest = manifest.ok_or("包内缺少根目录 skin.json")?;
    let text = String::from_utf8(manifest).map_err(|_| "skin.json 必须是 UTF-8".to_string())?;
    let value: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("skin.json 解析失败：{}", e))?;
    super::skin::validate(&value, None)?;
    let id = value["id"].as_str().unwrap_or("").to_string();
    if matches!(id.as_str(), "plain" | "kuan" | "google") {
        return Err(format!("内置皮肤 {} 不允许被外部包覆盖", id));
    }

    let skins_root = base.join("skins");
    std::fs::create_dir_all(&skins_root).map_err(|e| format!("建目录失败：{}", e))?;
    let staging = skins_root.join(format!(".tmp-{}-{}", id, std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    for (name, bytes) in &files {
        let dest = staging.join(name);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                let _ = std::fs::remove_dir_all(&staging);
                format!("建目录失败：{}", e)
            })?;
        }
        std::fs::write(&dest, bytes).map_err(|e| {
            let _ = std::fs::remove_dir_all(&staging);
            format!("写 {} 失败：{}", name, e)
        })?;
    }
    let loaded = match super::skin::load_dir(&staging, &id) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    let target = skins_root.join(&id);
    let backup = skins_root.join(format!(".bak-{}-{}", id, std::process::id()));
    let _ = std::fs::remove_dir_all(&backup);
    let had_old = target.exists();
    if had_old {
        if let Err(e) = std::fs::rename(&target, &backup) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!("替换旧皮肤失败：{}", e));
        }
    }
    if let Err(e) = std::fs::rename(&staging, &target) {
        if had_old {
            let _ = std::fs::rename(&backup, &target);
        }
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("提交皮肤目录失败：{}", e));
    }
    if had_old {
        let _ = std::fs::remove_dir_all(&backup);
    }
    Ok(loaded)
}

/// 卸载 = 删目录（校验 id 格式并保护内置 ID）
pub fn uninstall(base: &Path, id: &str) -> Result<(), String> {
    if !super::skin::id_ok(id) || matches!(id, "plain" | "kuan" | "google") {
        return Err(format!("非法或内置皮肤 id：{}", id));
    }
    let target = base.join("skins").join(id);
    if !target.exists() {
        return Err("皮肤目录不存在".into());
    }
    std::fs::remove_dir_all(&target).map_err(|e| format!("删除失败：{}", e))
}

/// 原生文件选择框（.wbpanel / .wbskin / .zip）。取消返回 None。
pub fn pick_archive() -> Option<PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OPENFILENAMEW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST};
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
    let filter = wide("面板包 (*.wbpanel;*.zip)\0*.wbpanel;*.zip\0所有文件\0*.*\0");
    let title = wide("安装面板");
    let mut file = [0u16; 2048];
    let mut ofn = OPENFILENAMEW::default();
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = PCWSTR::from_raw(filter.as_ptr());
    ofn.lpstrFile = windows::core::PWSTR::from_raw(file.as_mut_ptr());
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrTitle = PCWSTR::from_raw(title.as_ptr());
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    let ok = unsafe { GetOpenFileNameW(&mut ofn).as_bool() };
    if !ok {
        return None;
    }
    let end = file.iter().position(|c| *c == 0).unwrap_or(file.len());
    let s = String::from_utf16_lossy(&file[..end]);
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手写 zip（STORED / DEFLATE 可选）供安装测试
    fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let triples: Vec<(&str, &[u8], Vec<u8>)> = files.iter().map(|(n, d)| (*n, *d, d.to_vec())).collect();
        zip_with(&triples, 0)
    }

    fn deflate_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let triples: Vec<(&str, &[u8], Vec<u8>)> = files.iter().map(|(n, d)| {
            let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(d).unwrap();
            (*n, *d, enc.finish().unwrap())
        }).collect();
        zip_with(&triples, 8)
    }

    fn zip_with(files: &[(&str, &[u8], Vec<u8>)], method: u16) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        let mut offset = 0u32;
        for (name, uncomp, comp) in files {
            let nb = name.as_bytes();
            let crc = crc32(uncomp);
            let mut h = Vec::new();
            h.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&method.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            h.extend_from_slice(&(uncomp.len() as u32).to_le_bytes());
            h.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(nb);
            h.extend_from_slice(comp);
            let local_len = h.len() as u32;
            out.extend_from_slice(&h);
            let mut c = Vec::new();
            c.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            c.extend_from_slice(&20u16.to_le_bytes());
            c.extend_from_slice(&20u16.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&method.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&crc.to_le_bytes());
            c.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            c.extend_from_slice(&(uncomp.len() as u32).to_le_bytes());
            c.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&0u16.to_le_bytes());
            c.extend_from_slice(&0u32.to_le_bytes());
            c.extend_from_slice(&offset.to_le_bytes());
            c.extend_from_slice(nb);
            central.extend_from_slice(&c);
            offset += local_len;
        }
        let cd_off = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        crc ^ 0xFFFF_FFFF
    }

    fn tmpbase(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wbox-rs-skinpack-{}", tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_valid_package() {
        let base = tmpbase("ok");
        let skin_json = std::fs::read("tests/skin_ok.json").unwrap();
        // fixture id=kuan-green；改 id 避免与目录名校验冲突不需要（install 不校验目录名一致）
        let zip = stored_zip(&[("skin.json", &skin_json), ("README.md", b"# hi")]);
        let arc = base.join("pkg.wbskin");
        std::fs::write(&arc, &zip).unwrap();
        let skin = install(&arc, &base).unwrap();
        assert_eq!(skin.id, "kuan-green");
        assert!(base.join("skins/kuan-green/skin.json").exists());
        uninstall(&base, "kuan-green").unwrap();
        assert!(!base.join("skins/kuan-green").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn install_deflate_package() {
        let base = tmpbase("deflate");
        let skin_json = std::fs::read("tests/skin_ok.json").unwrap();
        let zip = deflate_zip(&[("skin.json", &skin_json), ("README.md", b"# hi")]);
        let arc = base.join("pkg.wbskin");
        std::fs::write(&arc, &zip).unwrap();
        let skin = install(&arc, &base).unwrap();
        assert_eq!(skin.id, "kuan-green");
        assert_eq!(std::fs::read(base.join("skins/kuan-green/README.md")).unwrap(), b"# hi");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn install_real_compressed_archive() {
        let arc = std::path::Path::new(r"C:\Users\YourName\Documents\Qoder\2026-12-02\6807931b\skinpkg\test-skin.wbskin");
        if !arc.exists() {
            return;
        }
        let base = tmpbase("real");
        match install(arc, &base) {
            Ok(s) => assert_eq!(s.id, "test-skin"),
            Err(e) => panic!("real archive rejected: {}", e),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn reject_traversal_and_whitelist() {
        let base = tmpbase("bad");
        let skin_json = std::fs::read("tests/skin_ok.json").unwrap();
        let zip = stored_zip(&[("skin.json", &skin_json), ("../evil.json", b"{}")]);
        let arc = base.join("bad.wbskin");
        std::fs::write(&arc, &zip).unwrap();
        assert!(install(&arc, &base).is_err());
        let zip2 = stored_zip(&[("skin.json", &skin_json), ("tool.exe", b"MZ")]);
        std::fs::write(&arc, &zip2).unwrap();
        assert!(install(&arc, &base).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn reject_missing_manifest() {
        let base = tmpbase("nomanifest");
        let zip = stored_zip(&[("README.md", b"# hi")]);
        let arc = base.join("x.zip");
        std::fs::write(&arc, &zip).unwrap();
        assert!(install(&arc, &base).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn install_rust_data_panel_and_reject_python_panel() {
        let base = tmpbase("panel");
        let skin_json = std::fs::read("tests/skin_ok.json").unwrap();
        let panel = br#"{"format":"wbox-panel-rust-v1","id":"kuan-green"}"#;
        let zip = stored_zip(&[("skin.json", &skin_json), ("panel.json", panel)]);
        let arc = base.join("pkg.wbpanel");
        std::fs::write(&arc, &zip).unwrap();
        let s = install(&arc, &base).unwrap();
        assert_eq!(s.id, "kuan-green");
        assert!(base.join("skins/kuan-green/panel.json").exists());
        uninstall(&base, "kuan-green").unwrap();

        let zip2 = stored_zip(&[("skin.json", &skin_json), ("panel.py", b"print('x')")]);
        let arc2 = base.join("py.wbpanel");
        std::fs::write(&arc2, &zip2).unwrap();
        let e = install(&arc2, &base).unwrap_err();
        assert!(e.contains("Python"), "{}", e);
        assert!(uninstall(&base, "../escape").is_err());
        assert!(uninstall(&base, "plain").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
