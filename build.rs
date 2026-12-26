// v0.9.4: exe 资源编译期嵌入（图标 / VERSIONINFO / DPI manifest）；v0.9.8 同步版本号。
// v0.9.5: 内置 windres 探针——之前只靠调用方 PATH，漏带就 panic（NotAttempted("windres")），
// 与 vendor 离线可复现目标冲突。按 WINDRES > PATH > 已知本机路径的顺序解析。
// manifest 必嵌：缺了会退回系统默认 DPI 感知，破坏 v0.7.6 以来 place() 的矩形实测口径。
use std::path::PathBuf;
use std::process::Command;

fn windres_available() -> bool {
    std::env::var_os("WINDRES").is_some()
        || std::env::var_os("PATH")
            .map(|p| {
                std::env::split_paths(&p)
                    .any(|d| d.join("windres.exe").is_file() || d.join("windres").is_file())
            })
            .unwrap_or(false)
}

fn ensure_windres() {
    if windres_available() {
        return;
    }
    for candidate in ["C:/Tools/mingw64/bin", "D:/01-Tools/mingw64/bin", "C:/msys64/mingw64/bin", "C:/MinGW/bin"] {
        let dir = PathBuf::from(candidate);
        if !dir.join("windres.exe").is_file() {
            continue;
        }
        let mut paths: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        paths.insert(0, dir);
        if let Ok(joined) = std::env::join_paths(paths) {
            std::env::set_var("PATH", joined);
        }
        return;
    }
}

/// C21：MinGW GCC 的 specs 自动把 `default-manifest.o`（含 longPathAware 清单）
/// 加进链接。Rust 1.100 也自带默认清单，于是和我们 app.rc 的 PerMonitorV2
/// 清单冲突（ld: .rsrc merge failure: multiple non-default manifests）。
/// 在 OUT_DIR 放一个同名、只含无害 RCDATA、不含 manifest 的 `default-manifest.o`，
/// 并把该目录放到 GCC 的 startfile 搜索路径最前面（-B），让 GCC 的
/// `%:if-exists(default-manifest.o%s)` 命中这个对象，从而只保留 app.rc 中的
/// 自定义清单。用 windres 生成，避免在构建机额外依赖可执行 cc1 的 gcc 前端。
fn mask_mingw_default_manifest() -> Option<PathBuf> {
    if std::env::var("CARGO_CFG_TARGET_ENV").ok().as_deref() != Some("gnu") {
        return None;
    }
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").ok()?);
    let src = out_dir.join("c21-default-manifest-mask.rc");
    // 无害 RCDATA：没有 RT_MANIFEST，不参与 ld 的 manifest 合并。
    std::fs::write(&src, "1001 RCDATA { 0 }\n").ok()?;
    let obj = out_dir.join("default-manifest.o");
    let status = Command::new("windres")
        .arg("-i")
        .arg(&src)
        .arg("-o")
        .arg(&obj)
        .arg("--target")
        .arg("pe-x86-64")
        .status()
        .ok()?;
    if status.success() {
        Some(out_dir)
    } else {
        None
    }
}

fn main() {
    ensure_windres();
    embed_resource::compile("resources/app.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
    if let Some(dir) = mask_mingw_default_manifest() {
        println!("cargo:rustc-link-arg=-B{}", dir.display());
    }

    println!("cargo:rerun-if-changed=resources/app.rc");
    println!("cargo:rerun-if-changed=resources/app.manifest");
    println!("cargo:rerun-if-changed=assets/icon.ico");
}
