use std::{ffi::OsStr, fs, path::Path};

/// 只接受当前平台的绝对文件路径。Windows 上还要排除设备、命名管道和备用数据流。
pub(crate) fn is_absolute_file_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut parts = path.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return false;
        };
        let disk_or_share = match prefix.kind() {
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => true,
            Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share) => {
                !share.eq_ignore_ascii_case(OsStr::new("pipe"))
            }
            _ => false,
        };
        if !disk_or_share {
            return false;
        }
        for part in parts {
            if let Component::Normal(name) = part {
                let name = name.to_string_lossy();
                // NUL.db、COM1.csv 等名称即使带扩展名也可能指向设备。
                let stem = name
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .trim_end()
                    .to_ascii_uppercase();
                let device = matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                ) || matches!(
                    stem.as_bytes(),
                    [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
                );
                if device || name.contains(':') || name.ends_with(['.', ' ']) {
                    return false;
                }
            }
        }
    }
    true
}

fn same_fs_path(a: &str, b: &str) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn same_or_sidecar(dst_str: &str, src_str: &str) -> bool {
    if same_fs_path(dst_str, src_str) {
        return true;
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        if same_fs_path(dst_str, &format!("{src_str}{suffix}")) {
            return true;
        }
    }
    false
}

/// 导出与备份必须同时保护源库和 SQLite 的伴随文件。目标还不存在时只解析父目录。
pub(crate) fn points_to_sqlite_source(
    dest: &Path,
    dest_parent: &Path,
    dest_name: &OsStr,
    src: &Path,
) -> bool {
    let Ok(canon_src) = fs::canonicalize(src) else {
        return same_or_sidecar(&dest.to_string_lossy(), &src.to_string_lossy());
    };
    let canon_dest = if dest.exists() {
        fs::canonicalize(dest).ok()
    } else {
        fs::canonicalize(dest_parent)
            .ok()
            .map(|p| p.join(dest_name))
    };
    let Some(canon_dest) = canon_dest else {
        return same_or_sidecar(&dest.to_string_lossy(), &src.to_string_lossy());
    };
    same_or_sidecar(&canon_dest.to_string_lossy(), &canon_src.to_string_lossy())
}
