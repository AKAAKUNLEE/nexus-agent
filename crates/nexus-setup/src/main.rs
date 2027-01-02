//! 阶段一自解压安装器（零外部依赖）：内嵌 ZIP_STORED 便携载荷，解压到用户目录。
//!
//! 由 `scripts/build-release.py` 在生成便携包后注入 `assets/payload.zip` 再编译；
//! 默认安装到 `%LOCALAPPDATA%\NexusAgent`，可用 `NEXUS_INSTALL_DIR` 或首个位置参数覆盖。
//! 只接受 ZIP stored（method=0）条目并校验 CRC32，拒绝绝对路径与 `..` 越界。
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

const PAYLOAD: &[u8] = include_bytes!("../assets/payload.zip");

fn main() {
    let target = match env::args().nth(1) {
        Some(dir) => PathBuf::from(dir),
        None => env::var_os("NEXUS_INSTALL_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                env::var_os("LOCALAPPDATA")
                    .map(|p| PathBuf::from(p).join("NexusAgent"))
                    .unwrap_or_else(|| PathBuf::from(r"C:\NexusAgent"))
            }),
    };
    match install(PAYLOAD, &target) {
        Ok(count) => {
            let msg = format!(
                "NexusAgent 已安装到 {}\n解压 {count} 个文件。\n双击 NexusAgent.exe 直接打开工作台（无控制台窗口）。",
                target.display()
            );
            println!("{msg}");
            alert(&msg);
        }
        Err(err) => {
            let msg = format!("install failed: {err}");
            eprintln!("{msg}");
            alert(&msg);
            std::process::exit(1);
        }
    }
}

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, u_type: u32) -> i32;
}

#[cfg(windows)]
fn alert(message: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = OsStr::new(message).encode_wide().chain(Some(0)).collect();
    let caption: Vec<u16> = OsStr::new("NexusAgent Setup").encode_wide().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(0, wide.as_ptr(), caption.as_ptr(), 0x40);
    }
}

#[cfg(not(windows))]
fn alert(_message: &str) {}

fn install(zip: &[u8], target: &Path) -> Result<usize, String> {
    let eocd = find_eocd(zip).ok_or("invalid payload: ZIP end-of-central-directory not found")?;
    let total = u16_at(zip, eocd + 10) as usize;
    let cd_size = u32_at(zip, eocd + 12) as usize;
    let cd_offset = u32_at(zip, eocd + 16) as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or("invalid payload: central directory overflow")?;
    if cd_end > zip.len() {
        return Err("invalid payload: central directory out of bounds".into());
    }

    let mut pos = cd_offset;
    let mut count = 0;
    for _ in 0..total {
        if pos + 46 > zip.len() || u32_at(zip, pos) != 0x0201_4b50 {
            return Err("invalid payload: bad central directory signature".into());
        }
        let method = u16_at(zip, pos + 10);
        let expected_crc = u32_at(zip, pos + 16);
        let comp_size = u32_at(zip, pos + 20) as usize;
        let uncomp_size = u32_at(zip, pos + 24) as usize;
        let name_len = u16_at(zip, pos + 28) as usize;
        let extra_len = u16_at(zip, pos + 30) as usize;
        let comment_len = u16_at(zip, pos + 32) as usize;
        let local_offset = u32_at(zip, pos + 42) as usize;
        let name_start = pos + 46;
        let name_end = name_start + name_len;
        if name_end > zip.len() {
            return Err("invalid payload: file name out of bounds".into());
        }
        let name = String::from_utf8_lossy(&zip[name_start..name_end]).into_owned();
        pos = name_end + extra_len + comment_len;

        let rel = safe_relative(&name).ok_or_else(|| format!("unsafe payload entry: {name}"))?;
        if method != 0 || comp_size != uncomp_size {
            return Err(format!("unsupported payload compression for {name} (method={method})"));
        }
        if local_offset + 30 > zip.len() || u32_at(zip, local_offset) != 0x0403_4b50 {
            return Err(format!("invalid local header for {name}"));
        }
        let l_name_len = u16_at(zip, local_offset + 26) as usize;
        let l_extra_len = u16_at(zip, local_offset + 28) as usize;
        let data_start = local_offset + 30 + l_name_len + l_extra_len;
        let data_end = data_start.checked_add(uncomp_size).ok_or("data size overflow")?;
        if data_end > zip.len() {
            return Err(format!("payload data out of bounds for {name}"));
        }
        let data = &zip[data_start..data_end];
        if crc32(data) != expected_crc {
            return Err(format!("CRC32 mismatch for {name}"));
        }
        let dest = target.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        fs::write(&dest, data).map_err(|e| format!("write {}: {e}", dest.display()))?;
        count += 1;
    }
    Ok(count)
}

fn find_eocd(zip: &[u8]) -> Option<usize> {
    let floor = zip.len().saturating_sub(65_557);
    for i in (floor..zip.len()).rev() {
        if i + 22 <= zip.len() && u32_at(zip, i) == 0x0605_4b50 {
            let comment_len = u16_at(zip, i + 20) as usize;
            if i + 22 + comment_len == zip.len() {
                return Some(i);
            }
        }
    }
    None
}

fn safe_relative(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.as_os_str().is_empty() || name.ends_with('/') || name.ends_with('\\') {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            _ => return None,
        }
    }
    Some(out)
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_absolute_names() {
        assert!(safe_relative("Config/model.toml").is_some());
        assert!(safe_relative("../evil.exe").is_none());
        assert!(safe_relative("/etc/passwd").is_none());
        assert!(safe_relative("dir/").is_none());
    }

    #[test]
    fn crc32_matches_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }
}
