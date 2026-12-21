//! 自解压安装包外包壳（SFX）：将 release bundle ZIP 追加到本 exe 尾部，
//! 双击时静默自解到临时目录、提权并调用内置 `wbox_installer.exe setup`，安装完即自动清理临时目录。
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

fn is_silent(args: &[String]) -> bool {
    args.iter().any(|a| a.eq_ignore_ascii_case("/s"))
}

fn build_forward_args(args: &[String]) -> Vec<String> {
    if args.is_empty() {
        vec!["setup".into(), "/LAUNCH=1".into()]
    } else if args[0].eq_ignore_ascii_case("setup") {
        args.to_vec()
    } else {
        let mut out = Vec::with_capacity(args.len() + 1);
        out.push("setup".into());
        out.extend(args.iter().cloned());
        out
    }
}

fn parse_extract_only(args: &[String]) -> Option<PathBuf> {
    if args.len() == 2 && args[0] == "--extract-only" {
        Some(PathBuf::from(&args[1]))
    } else {
        None
    }
}

/// 从追加在可执行文件尾部的 ZIP payload 解压全部条目到目标目录，返回解压文件数。
fn extract_payload<R: Read + Seek>(reader: R, dst: &Path) -> Result<usize, String> {
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| format!("读取内置安装包失败：{}", e))?;
    fs::create_dir_all(dst).map_err(|e| format!("创建临时目录失败：{}", e))?;
    let mut count = 0usize;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("读取压缩条目 #{} 失败：{}", i, e))?;
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!("拒绝非法路径条目：{}", entry.name()));
        };
        let out_path = dst.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| format!("创建目录失败：{}", e))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建父目录失败：{}", e))?;
        }
        let mut out_file = File::create(&out_path).map_err(|e| format!("写入文件 {} 失败：{}", out_path.display(), e))?;
        io::copy(&mut entry, &mut out_file).map_err(|e| format!("解压文件 {} 失败：{}", out_path.display(), e))?;
        count += 1;
    }
    Ok(count)
}

fn is_admin() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

fn elevate_self(args: &[String]) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe().map_err(|e| format!("获取当前路径失败：{}", e))?;
    let params = args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");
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

fn msg_box(title: &str, body: &str, error: bool) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK};

    let t = wide(title);
    let b = wide(body);
    let flags = MB_OK | if error { MB_ICONERROR } else { MB_ICONINFORMATION };
    unsafe {
        let _ = MessageBoxW(None, PCWSTR::from_raw(b.as_ptr()), PCWSTR::from_raw(t.as_ptr()), flags);
    }
}

fn run_main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(dst) = parse_extract_only(&args) {
        let Ok(exe) = std::env::current_exe() else { return 1 };
        let Ok(file) = File::open(exe) else { return 1 };
        return match extract_payload(file, &dst) {
            Ok(_) => 0,
            Err(_) => 1,
        };
    }

    let silent = is_silent(&args);
    if !is_admin() {
        let fwd = build_forward_args(&args);
        return match elevate_self(&fwd) {
            Ok(()) => 0,
            Err(e) => {
                if !silent {
                    msg_box("WBOX-RS 安装失败", &e, true);
                }
                1
            }
        };
    }

    let epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp_dir = std::env::temp_dir().join(format!("wbox-setup-{}-{}", std::process::id(), epoch_ms));

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            if !silent {
                msg_box("WBOX-RS 安装失败", &format!("获取安装程序路径失败：{}", e), true);
            }
            return 1;
        }
    };
    let file = match File::open(&exe) {
        Ok(f) => f,
        Err(e) => {
            if !silent {
                msg_box("WBOX-RS 安装失败", &format!("打开安装程序失败：{}", e), true);
            }
            return 1;
        }
    };
    if let Err(e) = extract_payload(file, &tmp_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        if !silent {
            msg_box("WBOX-RS 安装失败", &e, true);
        }
        return 1;
    }

    let installer = tmp_dir.join("wbox_installer.exe");
    let fwd = build_forward_args(&args);
    let res = Command::new(&installer)
        .args(&fwd)
        .current_dir(&tmp_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let _ = fs::remove_dir_all(&tmp_dir);

    match res {
        Ok(out) => {
            let code = out.status.code().unwrap_or(1);
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let msg = match (stdout.is_empty(), stderr.is_empty()) {
                (false, false) => format!("{}\n{}", stdout, stderr),
                (false, true) => stdout,
                (true, false) => stderr,
                (true, true) => {
                    if code == 0 { "安装完成。".to_string() } else { format!("安装器退出码 {}", code) }
                }
            };
            if !silent {
                if code == 0 {
                    msg_box("WBOX-RS 安装", &msg, false);
                } else if !msg.contains("用户取消安装") {
                    msg_box("WBOX-RS 安装失败", &msg, true);
                }
            }
            code
        }
        Err(e) => {
            if !silent {
                msg_box("WBOX-RS 安装失败", &format!("启动安装器失败：{}", e), true);
            }
            1
        }
    }
}

fn main() {
    std::process::exit(run_main());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    #[test]
    fn forward_args_defaults_and_passthrough() {
        assert_eq!(build_forward_args(&[]), vec!["setup", "/LAUNCH=1"]);
        assert_eq!(
            build_forward_args(&["/S".into(), "/DIR=C:\\WBOX-RS".into()]),
            vec!["setup", "/S", "/DIR=C:\\WBOX-RS"]
        );
        assert_eq!(
            build_forward_args(&["setup".into(), "/S".into()]),
            vec!["setup", "/S"]
        );
        assert_eq!(
            build_forward_args(&["SETUP".into(), "/AUTO=0".into()]),
            vec!["SETUP", "/AUTO=0"]
        );
    }

    #[test]
    fn extract_payload_reads_zip_appended_after_prefix_bytes() {
        let mut zip_buf = Cursor::new(Vec::<u8>::new());
        {
            let mut w = zip::ZipWriter::new(&mut zip_buf);
            let opts = SimpleFileOptions::default();
            w.start_file("wbox_installer.exe", opts).unwrap();
            w.write_all(b"dummy-installer").unwrap();
            w.start_file("plugins/ace-1.1.1.zip", opts).unwrap();
            w.write_all(b"PK-plugin-bytes").unwrap();
            w.finish().unwrap();
        }
        let mut combined = b"MZ\x90\x00FAKE_PE_HEADER_BYTES".to_vec();
        combined.extend_from_slice(&zip_buf.into_inner());

        let dst = std::env::temp_dir().join(format!("wbox-setup-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dst);
        let n = extract_payload(Cursor::new(combined), &dst).unwrap();
        assert_eq!(n, 2);
        assert_eq!(fs::read(dst.join("wbox_installer.exe")).unwrap(), b"dummy-installer");
        assert_eq!(fs::read(dst.join("plugins").join("ace-1.1.1.zip")).unwrap(), b"PK-plugin-bytes");
        let _ = fs::remove_dir_all(&dst);
    }
}
