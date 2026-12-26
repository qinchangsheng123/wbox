//! 自解压安装包外包壳（SFX）：将 release bundle ZIP 追加到本 exe 尾部，
//! 双击时静默自解到临时目录、提权并调用内置 `wbox_installer.exe setup`，安装完即自动清理临时目录。
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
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

/// 定位追加在可执行文件尾部的 zip 起始偏移。
///
/// zip crate 的自动探测会从 EOCD 给出的相对偏移向后搜首个中央目录头
/// `PK\x01\x02`；真实 wbox_setup.exe 的 PE 资源里就可能含该字节序列（实测
/// 本机 release 构建在偏移 4792/359312 处含 EOCD、8207/359456 处含 CDFH），
/// 自动探测会误命中 PE 内伪签名导致解包失败。这里直接按 EOCD 公式
/// `中央目录结束位置 = 归档起点 + 中央目录偏移 + 中央目录长度`
/// 反推归档起点，并校验该位置确有 CDFH 签名，再以 Known(offset) 交给 zip crate。
fn find_payload_offset<R: Read + Seek>(reader: &mut R) -> Result<u64, String> {
    const EOCD_SIG: [u8; 4] = *b"PK\x05\x06";
    const EOCD64_SIG: [u8; 4] = *b"PK\x06\x06";
    const LOCATOR64_SIG: [u8; 4] = *b"PK\x06\x07";
    const CDFH_SIG: [u8; 4] = *b"PK\x01\x02";
    // 单个中央目录条目固定头 46 字节；真实安装包至少含一个条目。
    const MIN_CD_SIZE: u64 = 46;

    let file_len = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("读取内置安装包失败：{}", e))?;
    if file_len < 22 {
        return Err("读取内置安装包失败：文件过短".into());
    }
    // EOCD(22) + 最大 zip 注释(64KiB)；再向前多留 128 字节覆盖 zip64 定位器/EOCD64。
    let tail_len = file_len.min(22 + 65_535 + 128) as usize;
    let tail_start = file_len - tail_len as u64;
    reader
        .seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("读取内置安装包失败：{}", e))?;
    let mut tail = vec![0u8; tail_len];
    reader
        .read_exact(&mut tail)
        .map_err(|e| format!("读取内置安装包失败：{}", e))?;

    for i in (0..=tail.len().saturating_sub(22)).rev() {
        if tail[i..i + 4] != EOCD_SIG {
            continue;
        }
        let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
        // 内嵌 payload 以 zip 结尾；EOCD 必须刚好落在自解压文件末尾，跳过 PE 资源里的伪 EOCD。
        if i + 22 + comment_len != tail.len() {
            continue;
        }
        let eocd_abs = tail_start + i as u64;
        let entries = u16::from_le_bytes([tail[i + 10], tail[i + 11]]);
        let cd_size32 = u32::from_le_bytes([tail[i + 12], tail[i + 13], tail[i + 14], tail[i + 15]]) as u64;
        let cd_off32 = u32::from_le_bytes([tail[i + 16], tail[i + 17], tail[i + 18], tail[i + 19]]) as u64;
        let (cd_size, cd_offset, cd_end_abs) =
            if entries == u16::MAX || cd_size32 == u32::MAX as u64 || cd_off32 == u32::MAX as u64 {
                // zip64：EOCD 前 20 字节是 EOCD64 locator，其前面紧邻 EOCD64（可能带可扩展段）。
                if i < 20 || tail[i - 20..i - 16] != LOCATOR64_SIG {
                    continue;
                }
                let locator_abs = eocd_abs - 20;
                let loc_start = (locator_abs.saturating_sub(tail_start)) as usize;
                let Some(max_k) = loc_start.checked_sub(56) else {
                    continue;
                };
                let Some(k) = (0..=max_k)
                    .rev()
                    .find(|&j| tail[j..j + 4] == EOCD64_SIG)
                else {
                    continue;
                };
                let eocd64_abs = tail_start + k as u64;
                (
                    u64::from_le_bytes(tail[k + 40..k + 48].try_into().unwrap()),
                    u64::from_le_bytes(tail[k + 48..k + 56].try_into().unwrap()),
                    eocd64_abs,
                )
            } else {
                (cd_size32, cd_off32, eocd_abs)
            };
        if cd_size < MIN_CD_SIZE || cd_size > cd_end_abs {
            continue;
        }
        let cd_abs = cd_end_abs - cd_size;
        let Some(archive_offset) = cd_abs.checked_sub(cd_offset) else {
            continue;
        };
        // 校验反推出的中央目录起点确有 CDFH 签名，避免被伪造/损坏的 EOCD 误导。
        let mut sig = [0u8; 4];
        if cd_abs >= tail_start && (cd_abs - tail_start) as usize + 4 <= tail.len() {
            let rel = (cd_abs - tail_start) as usize;
            sig.copy_from_slice(&tail[rel..rel + 4]);
        } else {
            if reader.seek(SeekFrom::Start(cd_abs)).is_err() || reader.read_exact(&mut sig).is_err() {
                continue;
            }
        }
        if sig == CDFH_SIG {
            return Ok(archive_offset);
        }
    }
    Err("读取内置安装包失败：未找到内置 zip payload".into())
}

/// 从追加在可执行文件尾部的 ZIP payload 解压全部条目到目标目录，返回解压文件数。
fn extract_payload<R: Read + Seek>(mut reader: R, dst: &Path) -> Result<usize, String> {
    let offset = find_payload_offset(&mut reader)?;
    let config = zip::read::Config {
        archive_offset: zip::read::ArchiveOffset::Known(offset),
    };
    let mut archive = zip::ZipArchive::with_config(config, reader)
        .map_err(|e| format!("读取内置安装包失败：{}", e))?;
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
        // 回归：真实 wbox_setup.exe 的 PE 资源里含伪 zip 签名（PK\x05\x06 / PK\x01\x02），
        // 自动探测曾被这些前置伪命中误导；前缀必须带同类字节仍能定位尾部真 payload。
        let mut combined = b"MZ\x90\x00FAKE_PE_HEADER_BYTESPK\x01\x02FAKE_CDFH_PK\x05\x06FAKE_EOCD".to_vec();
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
