//! 安装器 CLI（v0.9.11，P0 文件层 + P1 校验链 + P2 只读任务查询）。
//! 真实任务**启停动作**未接 CLI（P3 才接线），当前唯一真实任务交互是
//! `task-status` 只读查询——绝不修改任何计划任务。
//!
//! 用法：
//!   wbox_installer <ROOT> init
//!   wbox_installer gen-release <VERSION> <EXE_PATH> <PLUGINS_DIR> <OUT_BUNDLE_DIR>
//!   wbox_installer task-status <TASK_NAME>        （只读 COM 查询，红线内）
//!   wbox_installer <ROOT> add-version <VER> <BUNDLE_DIR>
//!   wbox_installer <ROOT> verify <VER>
//!   wbox_installer <ROOT> switch <VER>
//!   wbox_installer <ROOT> switch <VER> --real <TASK> <RUN_DIR> <PIPE> <LOG> [N]
//!   wbox_installer <ROOT> rollback
//!   wbox_installer <ROOT> status
//!   wbox_installer <ROOT> uninstall [--real <TASK> <RUN_DIR>] [--purge <CONFIRM>]
//!   wbox_installer /S /DIR=<ROOT> --icon=red|black   （安装；缺省 red）
//!   wbox_installer /DIR=<ROOT> ...                    （交互式：原生单选图标风格）
//!
//! 卸载（P4）：固定顺序 优雅停→删 bin/→data/ 策略→注销任务；
//! 默认保留用户数据（config.json + data/ 全部）；--purge 删 data/
//! 必须带二次确认参数 WBOX-P4-PURGE-CONFIRM；幂等（重跑直接成功）。
//!
//! 红线：current 在指向任何版本前，该版本必须整包通过 P1 校验链
//! （release.json → 公钥指纹 → sha256 → minisign，全部 fail-closed）。
//! 环境变量 WBOX_MOCK_TASK_FAIL=stop|start|verify 注入 mock 失败点。

#[path = "../installer.rs"]
mod installer;
#[path = "../plugin_sign.rs"]
mod plugin_sign;

use installer::{Layout, MockTask, TaskCtl};
use std::path::{Path, PathBuf};

struct SetupOpts {
    silent: bool,
    dir: Option<PathBuf>,
    auto: bool,
    launch: bool,
    task: Option<String>,
    no_task: bool,
    uninstall: bool,
    icon_style: Option<IconStyle>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IconStyle {
    Red,
    Black,
}

impl IconStyle {
    fn as_str(self) -> &'static str {
        match self { IconStyle::Red => "red", IconStyle::Black => "black" }
    }
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "red" => Ok(IconStyle::Red),
            "black" => Ok(IconStyle::Black),
            other => Err(format!("ICON 只接受 red 或 black，收到 {:?}", other)),
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn quote_arg(s: &str) -> String {
    if !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c == '"') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 4);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in s.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            out.push(ch);
            backslashes = 0;
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn is_admin() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

fn elevate_self(args: &[String]) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = std::env::current_exe().map_err(|e| format!("取当前 exe 失败：{}", e))?;
    let mut full = Vec::with_capacity(args.len() + 1);
    if args.first().map(|a| !a.eq_ignore_ascii_case("setup")).unwrap_or(true) {
        full.push("setup".to_string());
    }
    full.extend(args.iter().cloned());
    let params = full.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");
    let exe_w = wide(&exe.to_string_lossy());
    let op_w = wide("runas");
    let params_w = wide(&params);
    let h = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(op_w.as_ptr()),
            PCWSTR::from_raw(exe_w.as_ptr()),
            PCWSTR::from_raw(params_w.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if h.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!("请求管理员权限失败（ShellExecute={}）", h.0 as isize))
    }
}

fn parse_setup(args: &[String]) -> Result<SetupOpts, String> {
    let mut o = SetupOpts {
        silent: false,
        dir: None,
        auto: true,
        launch: false,
        task: None,
        no_task: false,
        uninstall: false,
        icon_style: None,
    };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let low = a.to_ascii_lowercase();
        if low == "/s" {
            o.silent = true;
        } else if low == "/uninstall" {
            o.uninstall = true;
        } else if low == "/notask" {
            o.no_task = true;
        } else if let Some((name, val)) = a.split_once('=') {
            match name.to_ascii_lowercase().as_str() {
                "/dir" => o.dir = Some(PathBuf::from(val)),
                "/auto" => {
                    o.auto = match val {
                        "0" => false,
                        "1" => true,
                        _ => return Err(format!("/AUTO 只接受 0 或 1，收到 {:?}", val)),
                    };
                }
                "/launch" => {
                    o.launch = match val {
                        "0" => false,
                        "1" => true,
                        _ => return Err(format!("/LAUNCH 只接受 0 或 1，收到 {:?}", val)),
                    };
                }
                "/task" => {
                    if val.trim().is_empty() {
                        return Err("/TASK 不能为空".into());
                    }
                    o.task = Some(val.to_string());
                }
                "/icon" | "--icon" => {
                    o.icon_style = Some(IconStyle::parse(val)?);
                }
                _ => return Err(format!("未知 Setup 参数：{}", a)),
            }
        } else {
            return Err(format!("未知 Setup 参数：{}", a));
        }
        i += 1;
    }
    Ok(o)
}

/// C23：交互式安装的原生单选。TaskDialogIndirect 来自 comctl32 v6
/// （app.manifest 已加 Common-Controls 依赖），不引第三方 GUI 依赖。
fn choose_icon_style(initial: IconStyle) -> Result<IconStyle, String> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Controls::{
        TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOG_BUTTON,
        TDCBF_CANCEL_BUTTON, TDCBF_OK_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
    };
    let title = wide("WBOX-RS 安装");
    let main = wide("选择图标风格");
    let content = wide("之后可在设置页的「外观 › 图标风格」中修改。");
    let red_text = wide("红色（WBOX 测试版特色，默认）");
    let black_text = wide("黑色（与正式版一致）");
    let radios = [
        TASKDIALOG_BUTTON {
            nButtonID: 101,
            pszButtonText: PCWSTR::from_raw(red_text.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 102,
            pszButtonText: PCWSTR::from_raw(black_text.as_ptr()),
        },
    ];
    let config = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        dwCommonButtons: TDCBF_OK_BUTTON | TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR::from_raw(title.as_ptr()),
        pszMainInstruction: PCWSTR::from_raw(main.as_ptr()),
        pszContent: PCWSTR::from_raw(content.as_ptr()),
        cRadioButtons: radios.len() as u32,
        pRadioButtons: radios.as_ptr(),
        nDefaultRadioButton: if initial == IconStyle::Black { 102 } else { 101 },
        ..Default::default()
    };
    let mut button = 0i32;
    let mut radio = 0i32;
    unsafe {
        TaskDialogIndirect(&config, Some(&mut button), Some(&mut radio), None)
            .map_err(|e| format!("图标选择对话框失败：{}", e))?;
    }
    if button != 1 {
        // IDOK=1，IDCANCEL=2；取消时不创建/覆盖任何安装文件
        return Err("用户取消安装".into());
    }
    match radio {
        101 => Ok(IconStyle::Red),
        102 => Ok(IconStyle::Black),
        x => Err(format!("图标选择对话框返回未知选项 {}", x)),
    }
}

fn read_icon_style(target: &Path) -> IconStyle {
    std::fs::read_to_string(target.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("icon_style").and_then(|x| x.as_str()).map(str::to_string))
        .and_then(|s| IconStyle::parse(&s).ok())
        .unwrap_or(IconStyle::Red)
}

fn set_config_icon_style(target: &Path, style: IconStyle) -> Result<(), String> {
    let path = target.join("config.json");
    let mut value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    value["icon_style"] = serde_json::json!(style.as_str());
    let text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    let tmp = target.join("config.json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写 config.json 失败：{}", e))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("替换 config.json 失败：{}", e))
}

fn default_root() -> PathBuf {
    let base = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    PathBuf::from(base).join("WBOX")
}

fn copy_dir_overwrite(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("建目录 {} 失败：{}", dst.display(), e))?;
    let rd = std::fs::read_dir(src).map_err(|e| format!("读目录 {} 失败：{}", src.display(), e))?;
    for e in rd.flatten() {
        let p = e.path();
        let d = dst.join(e.file_name());
        if p.is_dir() {
            copy_dir_overwrite(&p, &d)?;
        } else {
            std::fs::copy(&p, &d)
                .map_err(|err| format!("复制 {} -> {} 失败：{}", p.display(), d.display(), err))?;
        }
    }
    Ok(())
}

fn copy_root_files(source: &Path, target: &Path) -> Result<(), String> {
    std::fs::create_dir_all(target).map_err(|e| e.to_string())?;
    // 用户配置：已有则保留；data/ 同样不覆盖
    let cfg_src = source.join("config.json");
    let cfg_dst = target.join("config.json");
    if cfg_src.is_file() && !cfg_dst.exists() {
        std::fs::copy(&cfg_src, &cfg_dst).map_err(|e| format!("复制 config.json 失败：{}", e))?;
    }
    let data_src = source.join("data");
    let data_dst = target.join("data");
    if data_src.is_dir() && !data_dst.exists() {
        copy_dir_overwrite(&data_src, &data_dst)?;
    }
    // 程序资源：assets 随版本覆盖；skins 仅首次复制
    let assets_src = source.join("assets");
    if assets_src.is_dir() {
        copy_dir_overwrite(&assets_src, &target.join("assets"))?;
    }
    let skins_src = source.join("skins");
    let skins_dst = target.join("skins");
    if skins_src.is_dir() && !skins_dst.exists() {
        copy_dir_overwrite(&skins_src, &skins_dst)?;
    }
    // C13：插件开发文档随包，升级时跟随版本覆盖。
    let docs_src = source.join("docs");
    if docs_src.is_dir() {
        copy_dir_overwrite(&docs_src, &target.join("docs"))?;
    }
    std::fs::create_dir_all(target.join("tasks")).map_err(|e| e.to_string())?;
    // 根目录放一份安装器，注册表卸载项和后续修复都从它启动
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let installer_dst = target.join("wbox_installer.exe");
    if exe != installer_dst {
        std::fs::copy(&exe, &installer_dst)
            .map_err(|e| format!("复制安装器到 {} 失败：{}", installer_dst.display(), e))?;
    }
    Ok(())
}

// ── C13：开始菜单 / 桌面快捷方式 ───────────────────────────────────────────

fn known_folder(id: &windows::core::GUID) -> Result<PathBuf, String> {
    unsafe {
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)
            .map_err(|e| format!("取已知文件夹失败：{}", e))?;
        let s = p
            .to_string()
            .map_err(|e| format!("转换已知文件夹路径失败：{}", e))?;
        CoTaskMemFree(Some(p.0 as *const core::ffi::c_void));
        Ok(PathBuf::from(s))
    }
}

fn shortcut_dirs() -> Result<(PathBuf, PathBuf), String> {
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Programs};
    Ok((known_folder(&FOLDERID_Programs)?, known_folder(&FOLDERID_Desktop)?))
}

fn with_com<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let owns = init.is_ok();
        let r = f();
        if owns {
            CoUninitialize();
        }
        r
    }
}

#[allow(clippy::too_many_arguments)]
fn write_lnk(
    path: &Path,
    target: &Path,
    args: Option<&str>,
    workdir: Option<&Path>,
    description: &str,
    icon: Option<&Path>,
) -> Result<(), String> {
    unsafe {
        use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER};
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
        use windows::core::{Interface, PCWSTR};
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("创建 ShellLink 失败：{}", e))?;
        let target_w = wide(&target.to_string_lossy());
        link.SetPath(PCWSTR::from_raw(target_w.as_ptr()))
            .map_err(|e| format!("设置快捷方式目标失败：{}", e))?;
        if let Some(a) = args {
            let args_w = wide(a);
            link.SetArguments(PCWSTR::from_raw(args_w.as_ptr()))
                .map_err(|e| format!("设置快捷方式参数失败：{}", e))?;
        }
        if let Some(wd) = workdir {
            let wd_w = wide(&wd.to_string_lossy());
            link.SetWorkingDirectory(PCWSTR::from_raw(wd_w.as_ptr()))
                .map_err(|e| format!("设置快捷方式工作目录失败：{}", e))?;
        }
        let desc_w = wide(description);
        link.SetDescription(PCWSTR::from_raw(desc_w.as_ptr()))
            .map_err(|e| format!("设置快捷方式描述失败：{}", e))?;
        if let Some(ic) = icon {
            let ic_w = wide(&ic.to_string_lossy());
            link.SetIconLocation(PCWSTR::from_raw(ic_w.as_ptr()), 0)
                .map_err(|e| format!("设置快捷方式图标失败：{}", e))?;
        }
        let file: IPersistFile = link
            .cast()
            .map_err(|e| format!("取 IPersistFile 失败：{}", e))?;
        let path_w = wide(&path.to_string_lossy());
        file.Save(PCWSTR::from_raw(path_w.as_ptr()), true)
            .map_err(|e| format!("写快捷方式 {} 失败：{}", path.display(), e))?;
        Ok(())
    }
}

fn create_shortcuts_at(target: &Path, programs: &Path, _desktop: &Path) -> Result<(), String> {
    let menu = programs.join("WBOX-RS");
    std::fs::create_dir_all(&menu).map_err(|e| format!("建开始菜单目录失败：{}", e))?;
    let exe = target.join("bin").join("current").join("wbox-rs.exe");
    // C23：快捷方式不指向依赖明暗的 exe 资源，而指向安装根 assets 下所选 ico；
    // 红色 icon-test.ico / 黑色 icon-light.ico。卸载后重装会按新选择重写。
    // C29（R5）：仅创建开始菜单 WBOX-RS\ 三项快捷方式，不再创建桌面「WBOX 设置.lnk」。
    let shortcut_icon = target.join("assets").join(match read_icon_style(target) {
        IconStyle::Red => "icon-test.ico",
        IconStyle::Black => "icon-light.ico",
    });
    let guide = target.join("docs").join("插件开发指南.html");
    with_com(|| {
        write_lnk(
            &menu.join("WBOX 设置.lnk"),
            &exe,
            Some("gui"),
            Some(target),
            "WBOX-RS 设置",
            Some(&shortcut_icon),
        )?;
        write_lnk(
            &menu.join("查看运行日志.lnk"),
            target,
            None,
            Some(target),
            "查看 WBOX-RS 运行日志（安装根目录）",
            None,
        )?;
        write_lnk(
            &menu.join("插件开发指南.lnk"),
            &guide,
            None,
            Some(target),
            "打开 WBOX-RS 插件开发指南",
            None,
        )?;
        Ok(())
    })
}

fn remove_shortcuts_at(programs: &Path, desktop: &Path) -> Result<(), String> {
    let menu = programs.join("WBOX-RS");
    for name in ["WBOX 设置.lnk", "查看运行日志.lnk", "插件开发指南.lnk"] {
        let p = menu.join(name);
        if p.exists() {
            std::fs::remove_file(&p).map_err(|e| format!("删快捷方式 {} 失败：{}", p.display(), e))?;
        }
    }
    let desk = desktop.join("WBOX 设置.lnk");
    if desk.exists() {
        std::fs::remove_file(&desk).map_err(|e| format!("删桌面快捷方式失败：{}", e))?;
    }
    if menu.is_dir() {
        let empty = std::fs::read_dir(&menu).map(|mut d| d.next().is_none()).unwrap_or(false);
        if empty {
            let _ = std::fs::remove_dir(&menu);
        }
    }
    Ok(())
}

fn create_shortcuts(target: &Path) -> Result<(), String> {
    let (programs, desktop) = shortcut_dirs()?;
    create_shortcuts_at(target, &programs, &desktop)
}

fn remove_shortcuts() -> Result<(), String> {
    let (programs, desktop) = shortcut_dirs()?;
    remove_shortcuts_at(&programs, &desktop)
}

fn target_pipe_name(target: &Path) -> String {
    std::fs::read_to_string(target.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("pipe_name").and_then(|x| x.as_str()).map(String::from))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| r"\\.\pipe\wbox-rs-beat".into())
}

/// Setup/卸载共用：stop 永远优雅停（即使任务未创建也按 guard.pid 判活），
/// start/verify/unregister 是否走真实任务由调用方开关决定。
struct SetupTask {
    real: installer::RealTask,
    start_enabled: bool,
    unregister_enabled: bool,
}

impl TaskCtl for SetupTask {
    fn stop(&self) -> Result<(), String> {
        self.real.stop()
    }
    fn start(&self) -> Result<(), String> {
        if self.start_enabled { self.real.start() } else { Ok(()) }
    }
    fn verify_running(&self) -> Result<(), String> {
        if self.start_enabled { self.real.verify_running() } else { Ok(()) }
    }
    fn unregister(&self) -> Result<(), String> {
        if self.unregister_enabled { self.real.unregister() } else { Ok(()) }
    }
}

fn plugin_zips(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case("zip")).unwrap_or(false) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn official_plugin_files(ver_dir: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(ver_dir.join("release.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let arr = v.get("plugins")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|p| p.get("file").and_then(|x| x.as_str()).map(String::from))
            .collect(),
    )
}

fn is_official(name: &str, official: &[String]) -> bool {
    official.iter().any(|o| o == name)
}

/// 升级时把旧版本目录里「非官方包」的 zip 迁到新版本目录；官方包以新版本为准。
fn migrate_user_plugins(old_ver_dir: &Path, new_ver_dir: &Path) -> Result<usize, String> {
    let Some(official) = official_plugin_files(old_ver_dir) else {
        return Ok(0);
    };
    let new_plugins = new_ver_dir.join("plugins");
    std::fs::create_dir_all(&new_plugins).map_err(|e| e.to_string())?;
    let mut n = 0usize;
    for z in plugin_zips(&old_ver_dir.join("plugins")) {
        let Some(name) = z.file_name().and_then(|x| x.to_str()) else { continue };
        if is_official(name, &official) {
            continue;
        }
        let dst = new_plugins.join(name);
        if dst.exists() {
            continue;
        }
        std::fs::copy(&z, &dst)
            .map_err(|e| format!("迁移用户插件 {} 失败：{}", name, e))?;
        n += 1;
    }
    Ok(n)
}

fn local_appdata_dir() -> PathBuf {
    if let Ok(p) = std::env::var("LOCALAPPDATA") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let up = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Default".into());
    PathBuf::from(up).join("AppData").join("Local")
}

/// 卸载前备份用户自装插件（非官方 zip）到指定备份根下 removed-plugins-<epoch>/。
/// 返回 None 表示没有可备份内容。失败不阻止卸载。
fn backup_user_plugins(target: &Path, backup_parent: &Path) -> Result<Option<PathBuf>, String> {
    let l = Layout::new(target);
    let ver_dir = installer::read_state(&l)
        .ok()
        .map(|s| l.version_dir(&s.version))
        .filter(|d| d.is_dir());
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(vd) = &ver_dir {
        let official = official_plugin_files(vd).unwrap_or_default();
        for z in plugin_zips(&vd.join("plugins")) {
            let name = z.file_name().and_then(|x| x.to_str()).unwrap_or("");
            if !is_official(name, &official) {
                files.push(z);
            }
        }
    }
    // 根目录 plugins/ 也算用户自装（安装布局不使用它，但手动放置的 zip 要保住）
    files.extend(plugin_zips(&target.join("plugins")));
    if files.is_empty() {
        return Ok(None);
    }
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dst = backup_parent.join(format!("removed-plugins-{}", epoch));
    std::fs::create_dir_all(&dst).map_err(|e| format!("创建用户插件备份目录失败：{}", e))?;
    for f in &files {
        if let Some(name) = f.file_name() {
            std::fs::copy(f, dst.join(name))
                .map_err(|e| format!("备份用户插件 {} 失败：{}", name.to_string_lossy(), e))?;
        }
    }
    Ok(Some(dst))
}

fn setup_install(o: &SetupOpts) -> Result<String, String> {
    let source = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .ok_or("无法确定安装源目录")?
        .to_path_buf();
    let (man, _) = installer::verify_bundle(&source)?;
    let target = o.dir.clone().unwrap_or_else(default_root);
    // C23：静默 /S 绝不弹窗，--icon 缺省 red；交互式用原生单选（默认 red）。
    let icon_style = if o.silent {
        o.icon_style.unwrap_or(IconStyle::Red)
    } else {
        choose_icon_style(o.icon_style.unwrap_or(IconStyle::Red))?
    };
    copy_root_files(&source, &target)?;
    set_config_icon_style(&target, icon_style)?;
    let l = Layout::new(&target);
    let old_version = if l.state_path().exists() {
        installer::read_state(&l).ok().map(|s| s.version)
    } else {
        None
    };
    installer::init(&l)?;
    // 安全边界：默认/自定义安装根均显式收紧 bin/ ACL，data/ 与 config.json 保留当前用户读写。
    installer::apply_install_acl(&l)?;
    if l.version_dir(&man.version).is_dir() {
        installer::verify_installed_version(&l, &man.version)?;
    } else {
        // add_version 内部已完成落盘后的 verify_version 复验，无需重复验签
        installer::add_version(&l, &man.version, &source)?;
    }

    let task_name = if o.auto && !o.no_task {
        Some(o.task.clone().unwrap_or_else(|| "WBOX-RS".into()))
    } else {
        None
    };
    if let Some(name) = &task_name {
        let exe = l.current().join("wbox-rs.exe");
        installer::register_task_com(
            name,
            &exe.to_string_lossy(),
            "run",
            &target.to_string_lossy(),
            "WBOX-RS 守护（安装器创建）",
        )?;
    }

    let pipe = target_pipe_name(&target);
    let log = target.join("guard_rs.log");
    let launch_task = o.launch && task_name.is_some();
    let rt = installer::RealTask::new(
        task_name.as_deref().unwrap_or("WBOX-RS"),
        &target,
        &pipe,
        &log,
        man.plugins.len(),
    );
    let setup_task = SetupTask { real: rt, start_enabled: launch_task, unregister_enabled: false };
    let st = installer::switch_current(&l, &man.version, &setup_task)?;

    let mut migrated = 0usize;
    if let Some(ov) = old_version {
        if ov != "none" && ov != man.version {
            let old_dir = l.version_dir(&ov);
            if old_dir.is_dir() {
                migrated = migrate_user_plugins(&old_dir, &l.version_dir(&man.version))?;
                if migrated > 0 {
                    let _ = std::fs::write(target.join("plugins_reload.flag"), b"1");
                }
            }
        }
    }
    // add-version 落盘后再统一收紧一次，保证新版本 exe/plugins 的显式 DACL 到位。
    installer::apply_install_acl(&l)?;
    create_shortcuts(&target).map_err(|e| format!("创建快捷方式失败：{}", e))?;

    let mut launched = false;
    if let (Some(name), true) = (&task_name, launch_task) {
        // 幂等路径（已 Committed）可能没真正启动任务，这里补一次查活/启动
        let running = installer::query_task_state(name)
            .map(|(st, _)| st == installer::TaskState::Running)
            .unwrap_or(false);
        if !running {
            installer::start_task_com(name)?;
        }
        setup_task.verify_running()?;
        launched = true;
    } else if o.launch {
        // /AUTO=0 或 /NOTASK 时 /LAUNCH=1 直接起进程（不籍由计划任务）
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
        let exe = std::path::PathBuf::from(&target).join("bin").join("current").join("wbox-rs.exe");
        let exe_w = wide(&exe.to_string_lossy());
        let op_w = wide("open");
        let args_w = wide("run");
        let cwd_w = wide(&target.to_string_lossy());
        let h = unsafe {
            ShellExecuteW(
                None,
                PCWSTR::from_raw(op_w.as_ptr()),
                PCWSTR::from_raw(exe_w.as_ptr()),
                PCWSTR::from_raw(args_w.as_ptr()),
                PCWSTR::from_raw(cwd_w.as_ptr()),
                SW_HIDE,
            )
        };
        if h.0 as isize <= 32 {
            return Err(format!("直接启动守护失败（ShellExecute={}）", h.0 as isize));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut ok = false;
        while std::time::Instant::now() < deadline {
            // 管道线程在插件加载前就已启动；必须同时看到插件加载完成日志，
            // 否则安装器返回后立刻卸载会撞上守护启动阶段清 stop.flag 的窗口。
            if installer::pipe_ping(&pipe).is_ok()
                && installer::check_plugin_log(&log, man.plugins.len()).is_ok()
            {
                ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        if !ok {
            return Err("直接启动守护后 30s 内管道未响应".into());
        }
        launched = true;
    }
    let mut notes = Vec::new();
    let task_for_reg = task_name.clone().unwrap_or_else(|| "WBOX-RS".into());
    if let Err(e) = installer::write_uninstall_entry(&target, &man.version, &task_for_reg, task_name.is_none()) {
        notes.push(format!("注册表卸载项未写：{}", e));
    }
    if o.launch && !launched {
        notes.push("/LAUNCH=1 未确认启动".into());
    }
    notes.push(format!("图标风格={}", icon_style.as_str()));
    if o.silent {
        notes.push("静默模式：不弹窗口".into());
    }
    if migrated > 0 {
        notes.push(format!("迁移用户插件 {} 个", migrated));
    }
    Ok(format!(
        "安装完成：版本 {} -> {}；任务={}；已启动={}；{}",
        st.version,
        target.display(),
        task_name.as_deref().unwrap_or("(未创建)"),
        launched,
        notes.join("；")
    ))
}

fn setup_uninstall(o: &SetupOpts) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let target = o.dir.clone().or_else(|| {
        let parent = exe.parent()?;
        if parent.join("state.json").exists() || parent.join("bin").exists() {
            Some(parent.to_path_buf())
        } else {
            None
        }
    }).unwrap_or_else(default_root);
    let l = Layout::new(&target);
    let task_name = if o.no_task {
        None
    } else {
        Some(o.task.clone().unwrap_or_else(|| "WBOX-RS".into()))
    };
    let opts = installer::UninstallOpts {
        run_dir: target.clone(),
        purge: false,
        purge_confirm: String::new(),
    };
    let mut notes = Vec::new();
    let backup_parent = local_appdata_dir().join("WBOX-RS");
    match backup_user_plugins(&target, &backup_parent) {
        Ok(Some(p)) => notes.push(format!("用户插件已备份到 {}", p.display())),
        Ok(None) => {}
        Err(e) => notes.push(format!("用户插件备份失败：{}", e)),
    }
    let rt = installer::RealTask::new(
        task_name.as_deref().unwrap_or("WBOX-RS"),
        &target,
        &target_pipe_name(&target),
        &target.join("guard_rs.log"),
        0,
    );
    let setup_task = SetupTask { real: rt, start_enabled: false, unregister_enabled: task_name.is_some() };
    let msg = installer::uninstall(&l, &setup_task, &opts)?;
    if let Err(e) = remove_shortcuts() {
        notes.push(format!("删除快捷方式失败：{}", e));
    }
    if let Err(e) = installer::remove_uninstall_entry() {
        notes.push(e);
    }
    // 根目录那份安装器正在运行，安排重启后删除
    if let Some(parent) = exe.parent() {
        if parent == target {
            use windows::core::PCWSTR;
            use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
            let w = wide(&exe.to_string_lossy());
            let _ = unsafe {
                MoveFileExW(
                    PCWSTR::from_raw(w.as_ptr()),
                    PCWSTR::null(),
                    MOVEFILE_DELAY_UNTIL_REBOOT,
                )
            };
            notes.push("安装器本体已安排重启后删除".into());
        }
    }
    Ok(format!("{}（{}）", msg, notes.join("；")))
}

fn setup_main(args: &[String]) -> i32 {
    let o = match parse_setup(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{}", e);
            return 2;
        }
    };
    if !is_admin() {
        return match elevate_self(args) {
            Ok(()) => {
                eprintln!("已请求管理员权限（交接给提权后的安装器）");
                3
            }
            Err(e) => {
                eprintln!("{}", e);
                1
            }
        };
    }
    let r = if o.uninstall { setup_uninstall(&o) } else { setup_install(&o) };
    match r {
        Ok(msg) => {
            println!("{}", msg);
            0
        }
        Err(e) => {
            eprintln!("Setup 失败：{}", e);
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("用法见源码头注释");
        std::process::exit(2);
    }
    // 生产 Setup 风格入口：wbox_installer.exe [/S /DIR=... /AUTO=... /LAUNCH=... /TASK=... /NOTASK /uninstall] [--icon=red|black]
    if args[0].eq_ignore_ascii_case("setup") || args[0].starts_with('/') {
        let rest: &[String] = if args[0].eq_ignore_ascii_case("setup") { &args[1..] } else { &args[..] };
        std::process::exit(setup_main(rest));
    }
    // gen-release 不依赖安装根
    if args[0] == "gen-release" {
        if args.len() != 5 {
            eprintln!("gen-release 需要 <VERSION> <EXE_PATH> <PLUGINS_DIR> <OUT_BUNDLE_DIR>");
            std::process::exit(2);
        }
        match installer::gen_release(&args[1], Path::new(&args[2]), Path::new(&args[3]), Path::new(&args[4])) {
            Ok((man, n)) => {
                println!("gen-release ok: 版本 {} 插件 {} 个，清单 {}", args[1], n, man.display());
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("FAILED: {}", e);
                std::process::exit(1);
            }
        }
    }
    // task-status 不依赖安装根，纯只读查询（P2）
    if args[0] == "task-status" {
        if args.len() != 2 {
            eprintln!("task-status 需要 <TASK_NAME>");
            std::process::exit(2);
        }
        match installer::query_task_state(&args[1]) {
            Ok((st, enabled)) => {
                println!("{}: state={} enabled={}", args[1], st.as_str(), enabled);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("FAILED: {}", e);
                std::process::exit(1);
            }
        }
    }
    if args.len() < 2 {
        eprintln!("用法: wbox_installer <ROOT> <CMD> [args...]\nCMD: init | gen-release ... | add-version <VER> <BUNDLE> | verify <VER> | switch <VER> | rollback | status");
        std::process::exit(2);
    }
    let l = Layout::new(&PathBuf::from(&args[0]));
    let cmd = args[1].as_str();
    let code = match run(&l, cmd, &args[2..]) {
        Ok(msg) => {
            println!("{}", msg);
            0
        }
        Err(e) => {
            eprintln!("FAILED: {}", e);
            1
        }
    };
    std::process::exit(code);
}

fn run(l: &Layout, cmd: &str, rest: &[String]) -> Result<String, String> {
    match cmd {
        "init" => {
            let st = installer::init(l)?;
            installer::apply_install_acl(l)?;
            Ok(format!("init ok: {}", serde_json::to_string(&st).unwrap()))
        }
        "add-version" => {
            if rest.len() != 2 {
                return Err("add-version 需要 <VER> <BUNDLE_DIR>".into());
            }
            let (vdir, n) = installer::add_version(l, &rest[0], Path::new(&rest[1]))?;
            Ok(format!("add-version ok: {} 插件 {} 个（全链校验通过）-> {}", rest[0], n, vdir.display()))
        }
        "verify" => {
            if rest.len() != 1 {
                return Err("verify 需要 <VER>".into());
            }
            let n = installer::verify_version(l, &rest[0])?;
            Ok(format!("verify ok: 版本 {} 插件 {} 个全链通过（指纹+sha256+minisign）", rest[0], n))
        }
        "switch" => {
            if rest.is_empty() {
                return Err("switch 需要 <VER>".into());
            }
            // 红线（P3）：不带 --real 一律 MockTask，绝不碰真实任务；
            // --real 复用 installer::RealTask，不另写启停。
            let task: Box<dyn TaskCtl> = if rest.len() >= 2 && rest[1] == "--real" {
                // --real <TASK_NAME> <RUN_DIR> <PIPE_NAME> <LOG_PATH> [EXPECT_PLUGINS]
                if rest.len() < 6 {
                    return Err("--real 需要 <TASK_NAME> <RUN_DIR> <PIPE_NAME> <LOG_PATH> [EXPECT_PLUGINS]".into());
                }
                let expect = rest
                    .get(6)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(8);
                Box::new(installer::RealTask::new(
                    &rest[2],
                    Path::new(&rest[3]),
                    &rest[4],
                    Path::new(&rest[5]),
                    expect,
                ))
            } else {
                if rest.len() != 1 {
                    return Err("switch 需要 <VER>（真机接线用 switch <VER> --real <TASK> <RUN_DIR> <PIPE> <LOG> [N]）".into());
                }
                Box::new(mock_from_env()?)
            };
            let st = installer::switch_current(l, &rest[0], task.as_ref())?;
            Ok(format!("switch ok: {} -> {} ({:?})", st.prev_version, st.version, st.stage))
        }
        "rollback" => {
            let task = mock_from_env()?;
            let st = installer::rollback(l, &task)?;
            Ok(format!("rollback ok: 回到 {} ({:?})", st.version, st.stage))
        }
        "status" => {
            let st = installer::read_state(l)?;
            let cur = l.current();
            let cur_state = std::fs::symlink_metadata(&cur)
                .map(|_| "存在")
                .unwrap_or("不存在");
            Ok(format!(
                "{}\nbin/current: {}",
                serde_json::to_string_pretty(&st).unwrap(),
                cur_state
            ))
        }
        "uninstall" => {
            // 解析 [--real <TASK> <RUN_DIR>] [--purge <CONFIRM>]
            let mut task_name: Option<String> = None;
            let mut run_dir: Option<String> = None;
            let mut purge = false;
            let mut confirm = String::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--real" => {
                        if i + 2 >= rest.len() {
                            return Err("--real 需要 <TASK_NAME> <RUN_DIR>".into());
                        }
                        task_name = Some(rest[i + 1].clone());
                        run_dir = Some(rest[i + 2].clone());
                        i += 3;
                    }
                    "--purge" => {
                        if i + 1 >= rest.len() {
                            return Err("--purge 需要二次确认参数（WBOX-P4-PURGE-CONFIRM）".into());
                        }
                        purge = true;
                        confirm = rest[i + 1].clone();
                        i += 2;
                    }
                    x => return Err(format!("uninstall 未知参数 {:?}", x)),
                }
            }
            let rd = PathBuf::from(run_dir.as_deref().unwrap_or("."));
            let opts = installer::UninstallOpts {
                run_dir: rd.clone(),
                purge,
                purge_confirm: confirm,
            };
            // --real 复用 RealTask（stop 判活/COM 注销）；不带 --real 一律 MockTask
            let task: Box<dyn TaskCtl> = match task_name {
                Some(name) => Box::new(installer::RealTask::new(&name, &rd, "", Path::new(""), 0)),
                None => Box::new(mock_from_env()?),
            };
            installer::uninstall(l, task.as_ref(), &opts)
        }
        other => Err(format!("未知命令 {}", other)),
    }
}

/// 支持环境变量注入 mock 失败点（干跑/联调用）：WBOX_MOCK_TASK_FAIL=stop|start|verify
fn mock_from_env() -> Result<MockTask, String> {
    match std::env::var("WBOX_MOCK_TASK_FAIL").ok().as_deref() {
        Some("stop") => Ok(MockTask::fail_at("stop")),
        Some("start") => Ok(MockTask::fail_at("start")),
        Some("verify") => Ok(MockTask::fail_at("verify")),
        Some(x) => Err(format!("WBOX_MOCK_TASK_FAIL 非法值 {:?}", x)),
        None => Ok(MockTask::ok()),
    }
}

#[cfg(test)]
mod setup_tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn setup_flags_parse() {
        let o = parse_setup(&v(&["/S", "/DIR=D:\\WBOX-RS", "/AUTO=0", "/LAUNCH=1", "/TASK=MyTask"]))
            .unwrap();
        assert!(o.silent);
        assert_eq!(o.dir.as_deref(), Some(std::path::Path::new("D:\\WBOX-RS")));
        assert!(!o.auto);
        assert!(o.launch);
        assert_eq!(o.task.as_deref(), Some("MyTask"));
        assert!(!o.no_task);
        assert!(!o.uninstall);
    }

    #[test]
    fn default_root_is_programfiles_wbox() {
        let expected_base =
            std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
        assert_eq!(default_root(), PathBuf::from(expected_base).join("WBOX"));
    }

    #[test]
    fn setup_flags_reject_conflicts_and_bad_values() {
        let o = parse_setup(&v(&["/NOTASK", "/LAUNCH=1"])).unwrap();
        assert!(o.no_task && o.launch);
        assert!(o.icon_style.is_none());
        assert!(parse_setup(&v(&["/AUTO=2"])).is_err());
        assert!(parse_setup(&v(&["/BOGUS"])).is_err());
        assert!(parse_setup(&v(&["/S", "--icon=blue"])).is_err());
        let o = parse_setup(&v(&["/uninstall", "/DIR=E:\\X", "/NOTASK"])).unwrap();
        assert!(o.uninstall && o.no_task);
    }

    #[test]
    fn setup_icon_flag_parses_red_and_black() {
        let o = parse_setup(&v(&["/S", "/DIR=E:\\WBOX-RS", "--icon=black"])).unwrap();
        assert_eq!(o.icon_style, Some(IconStyle::Black));
        let o = parse_setup(&v(&["/S", "--icon=RED"])).unwrap();
        assert_eq!(o.icon_style, Some(IconStyle::Red));
        assert_eq!(IconStyle::parse("red").unwrap(), IconStyle::Red);
        assert!(IconStyle::parse("green").is_err());
    }

    #[test]
    fn set_config_icon_style_preserves_other_keys() {
        let base = std::env::temp_dir().join(format!("wbox-installer-icon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("config.json"), r#"{"ui_theme":"dark","icon_style":"red"}"#).unwrap();
        set_config_icon_style(&base, IconStyle::Black).unwrap();
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(base.join("config.json")).unwrap(),
        ).unwrap();
        assert_eq!(v["ui_theme"], "dark");
        assert_eq!(v["icon_style"], "black");
        assert_eq!(read_icon_style(&base), IconStyle::Black);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_root_files_keeps_existing_config_and_data() {
        let base = std::env::temp_dir().join(format!("wbox-installer-setup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(src.join("assets")).unwrap();
        std::fs::create_dir_all(src.join("data")).unwrap();
        std::fs::create_dir_all(dst.join("data")).unwrap();
        std::fs::write(src.join("config.json"), "{\"new\":1}").unwrap();
        std::fs::write(src.join("assets").join("a.txt"), "a").unwrap();
        std::fs::write(src.join("data").join("x.json"), "new").unwrap();
        std::fs::write(dst.join("config.json"), "{\"old\":1}").unwrap();
        std::fs::write(dst.join("data").join("x.json"), "old").unwrap();
        copy_root_files(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("config.json")).unwrap(), "{\"old\":1}");
        assert_eq!(std::fs::read_to_string(dst.join("data").join("x.json")).unwrap(), "old");
        assert!(dst.join("assets").join("a.txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    fn write_release(dir: &Path, files: &[&str]) {
        std::fs::create_dir_all(dir).unwrap();
        let plugs: Vec<serde_json::Value> = files
            .iter()
            .map(|f| serde_json::json!({"id": "x", "file": f, "sha256": "", "signature": ""}))
            .collect();
        let man = serde_json::json!({
            "version": "1.0.0", "pubkey_fingerprint": "", "exe_sha256": "", "plugins": plugs
        });
        std::fs::write(dir.join("release.json"), serde_json::to_string(&man).unwrap()).unwrap();
    }

    #[test]
    fn migrates_only_user_plugins_on_upgrade() {
        let base = std::env::temp_dir().join(format!("wbox-installer-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let old = base.join("v1");
        let new = base.join("v2");
        write_release(&old, &["official-1.0.0.zip"]);
        std::fs::create_dir_all(old.join("plugins")).unwrap();
        std::fs::write(old.join("plugins").join("official-1.0.0.zip"), b"old-official").unwrap();
        std::fs::write(old.join("plugins").join("user-1.0.0.zip"), b"user").unwrap();
        std::fs::create_dir_all(new.join("plugins")).unwrap();
        std::fs::write(new.join("plugins").join("official-1.0.0.zip"), b"new-official").unwrap();
        let n = migrate_user_plugins(&old, &new).unwrap();
        assert_eq!(n, 1);
        assert_eq!(std::fs::read(new.join("plugins").join("official-1.0.0.zip")).unwrap(), b"new-official");
        assert_eq!(std::fs::read(new.join("plugins").join("user-1.0.0.zip")).unwrap(), b"user");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backs_up_user_plugins_before_uninstall() {
        let base = std::env::temp_dir().join(format!("wbox-installer-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("target");
        let backup_parent = base.join("roaming");
        let vdir = target.join("bin").join("v1.0.0");
        write_release(&vdir, &["official-1.0.0.zip"]);
        std::fs::create_dir_all(vdir.join("plugins")).unwrap();
        std::fs::write(vdir.join("plugins").join("official-1.0.0.zip"), b"official").unwrap();
        std::fs::write(vdir.join("plugins").join("user-1.0.0.zip"), b"user").unwrap();
        std::fs::create_dir_all(target.join("plugins")).unwrap();
        std::fs::write(target.join("plugins").join("root-user.zip"), b"root").unwrap();
        std::fs::write(
            target.join("state.json"),
            r#"{"version":"1.0.0","stage":"committed","prev_version":"none","installed_at":0}"#,
        ).unwrap();
        let p = backup_user_plugins(&target, &backup_parent).unwrap().expect("应有备份");
        assert!(p.join("user-1.0.0.zip").exists());
        assert!(p.join("root-user.zip").exists());
        assert!(!p.join("official-1.0.0.zip").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    fn read_shortcut(path: &Path) -> Result<(String, String), String> {
        with_com(|| unsafe {
            use windows::core::{Interface, PCWSTR};
            use windows::Win32::System::Com::{
                CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ,
            };
            use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| e.to_string())?;
            let file: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            let path_w = wide(&path.to_string_lossy());
            file.Load(PCWSTR::from_raw(path_w.as_ptr()), STGM_READ)
                .map_err(|e| e.to_string())?;
            let mut target = [0u16; 1024];
            link.GetPath(&mut target, std::ptr::null_mut(), 0)
                .map_err(|e| e.to_string())?;
            let target_len = target.iter().position(|&c| c == 0).unwrap_or(target.len());
            let mut args = [0u16; 512];
            link.GetArguments(&mut args).map_err(|e| e.to_string())?;
            let args_len = args.iter().position(|&c| c == 0).unwrap_or(args.len());
            Ok((
                String::from_utf16_lossy(&target[..target_len]),
                String::from_utf16_lossy(&args[..args_len]),
            ))
        })
    }

    fn read_shortcut_icon(path: &Path) -> Result<String, String> {
        with_com(|| unsafe {
            use windows::core::{Interface, PCWSTR};
            use windows::Win32::System::Com::{
                CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ,
            };
            use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| e.to_string())?;
            let file: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            let path_w = wide(&path.to_string_lossy());
            file.Load(PCWSTR::from_raw(path_w.as_ptr()), STGM_READ)
                .map_err(|e| e.to_string())?;
            let mut buf = [0u16; 1024];
            let mut idx = 0i32;
            link.GetIconLocation(&mut buf, &mut idx)
                .map_err(|e| e.to_string())?;
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Ok(String::from_utf16_lossy(&buf[..n]))
        })
    }

    #[test]
    fn shortcuts_create_expected_targets_and_remove() {
        let base = std::env::temp_dir().join(format!("wbox-installer-shortcuts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("target");
        let programs = base.join("programs");
        let desktop = base.join("desktop");
        create_shortcuts_at(&target, &programs, &desktop).unwrap();
        let menu = programs.join("WBOX-RS");
        for name in ["WBOX 设置.lnk", "查看运行日志.lnk", "插件开发指南.lnk"] {
            assert!(menu.join(name).is_file(), "missing start-menu shortcut {name}");
        }
        // C29：安装器不再创建桌面目录或桌面「WBOX 设置.lnk」
        assert!(!desktop.join("WBOX 设置.lnk").exists(), "desktop shortcut must not be created");
        assert!(!desktop.exists(), "desktop dir must not be created by create_shortcuts_at");
        let exe = target.join("bin").join("current").join("wbox-rs.exe");
        let (settings_target, settings_args) = read_shortcut(&menu.join("WBOX 设置.lnk")).unwrap();
        assert!(
            settings_target.eq_ignore_ascii_case(&exe.to_string_lossy()),
            "settings target {settings_target} != {}",
            exe.display()
        );
        assert_eq!(settings_args, "gui");
        let menu_icon = read_shortcut_icon(&menu.join("WBOX 设置.lnk")).unwrap();
        assert!(
            menu_icon.eq_ignore_ascii_case(&target.join("assets").join("icon-test.ico").to_string_lossy()),
            "red shortcut icon {menu_icon}"
        );
        let (logs_target, _) = read_shortcut(&menu.join("查看运行日志.lnk")).unwrap();
        assert!(
            logs_target.eq_ignore_ascii_case(&target.to_string_lossy()),
            "logs target {logs_target} != {}",
            target.display()
        );
        let (guide_target, _) = read_shortcut(&menu.join("插件开发指南.lnk")).unwrap();
        assert!(guide_target.ends_with("插件开发指南.html"), "guide target {guide_target}");
        // 模拟历史残留桌面快捷方式，验证卸载仍会清理它
        std::fs::create_dir_all(&desktop).unwrap();
        std::fs::write(desktop.join("WBOX 设置.lnk"), b"legacy").unwrap();
        remove_shortcuts_at(&programs, &desktop).unwrap();
        assert!(!menu.exists(), "empty WBOX-RS start-menu folder should be removed");
        assert!(!desktop.join("WBOX 设置.lnk").exists(), "legacy desktop shortcut should be removed on uninstall");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shortcuts_icon_follows_black_selection() {
        let base = std::env::temp_dir().join(format!("wbox-installer-shortcuts-black-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("target");
        let programs = base.join("programs");
        let desktop = base.join("desktop");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("config.json"), r#"{"icon_style":"black"}"#).unwrap();
        create_shortcuts_at(&target, &programs, &desktop).unwrap();
        assert!(!desktop.join("WBOX 设置.lnk").exists(), "desktop shortcut must not be created for black icon");
        let icon = read_shortcut_icon(&programs.join("WBOX-RS").join("WBOX 设置.lnk")).unwrap();
        assert!(icon.eq_ignore_ascii_case(&target.join("assets").join("icon-light.ico").to_string_lossy()), "black shortcut icon {icon}");
        remove_shortcuts_at(&programs, &desktop).unwrap();
        assert!(!programs.join("WBOX-RS").exists(), "start-menu folder should be removed after uninstall");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shortcuts_create_and_remove_are_idempotent() {
        let base = std::env::temp_dir().join(format!("wbox-installer-shortcuts-idem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("target");
        let programs = base.join("programs");
        let desktop = base.join("desktop");
        create_shortcuts_at(&target, &programs, &desktop).unwrap();
        create_shortcuts_at(&target, &programs, &desktop).unwrap();
        let menu = programs.join("WBOX-RS");
        assert_eq!(
            std::fs::read_dir(&menu).unwrap().filter_map(Result::ok).count(),
            3,
            "shortcut creation must not duplicate links"
        );
        remove_shortcuts_at(&programs, &desktop).unwrap();
        remove_shortcuts_at(&programs, &desktop).unwrap();
        assert!(!menu.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_root_files_copies_docs_tree() {
        let base = std::env::temp_dir().join(format!("wbox-installer-docs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(src.join("docs").join("plugin-template")).unwrap();
        std::fs::create_dir_all(src.join("data")).unwrap();
        std::fs::write(src.join("config.json"), "{}").unwrap();
        std::fs::write(src.join("docs").join("PLUGIN-SPEC.md"), "spec").unwrap();
        std::fs::write(src.join("docs").join("plugin-template").join("Cargo.toml"), "[package]").unwrap();
        copy_root_files(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("docs").join("PLUGIN-SPEC.md")).unwrap(), "spec");
        assert!(dst.join("docs").join("plugin-template").join("Cargo.toml").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }
}
