//! Only the native side can select a release. The UI confirms its version, never a URL or key.
use crate::state::AppState;
use serde::Serialize;
use std::{path::Path, time::Duration};
use tauri::{ipc::Channel, AppHandle, State};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::Mutex;

const RELEASES: &str = "https://github.com/yanQAQ/dbharbor-macos/releases";
const BUSY: &str = "更新操作正在进行中";
const CHECK_FAILED: &str = "无法从 GitHub 获取更新，请检查网络或前往发布页";
const INSTALL_FAILED: &str = "安装未完成，请将应用移入应用程序文件夹后再试，或从发布页手动安装";

#[derive(Default)]
pub struct PendingUpdate(Mutex<Option<Update>>);

#[derive(Serialize)]
pub struct Available {
    version: String,
    notes: String,
}

fn allowed(version: &str, url: &str) -> bool {
    version.split('.').count() == 3
        && version
            .split('.')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && url == format!("{RELEASES}/download/v{version}/DBHarbor_{version}_aarch64.app.tar.gz")
}

fn in_app(exe: &Path) -> bool {
    exe.parent().and_then(Path::parent).is_some_and(|contents| {
        contents.ends_with("Contents")
            && exe.parent().is_some_and(|p| p.ends_with("MacOS"))
            && contents
                .parent()
                .and_then(Path::extension)
                .is_some_and(|ext| ext == "app")
    })
}

fn ensure_idle(state: &AppState) -> Result<(), &'static str> {
    if state.jobs().is_busy() || state.chat().is_busy() || state.safety().has_pending_proposals() {
        return Err("请先等待后台任务、AI 对话完成，并处理待确认的写入");
    }
    Ok(())
}

#[tauri::command]
pub async fn check_update(
    app: AppHandle,
    pending: State<'_, PendingUpdate>,
) -> Result<Option<Available>, &'static str> {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Err("当前仅为 Apple Silicon Mac 提供应用内更新");
    }
    let mut slot = pending.0.try_lock().map_err(|_| BUSY)?;
    *slot = None;
    let updater = app
        .updater_builder()
        .timeout(Duration::from_secs(12))
        .configure_client(|client| {
            client
                .https_only(true)
                .connect_timeout(Duration::from_secs(6))
        })
        .build()
        .map_err(|_| CHECK_FAILED)?;
    let Some(update) = updater.check().await.map_err(|_| CHECK_FAILED)? else {
        return Ok(None);
    };
    if !allowed(&update.version, update.download_url.as_str()) || update.signature.is_empty() {
        return Err("更新包地址或签名信息不符合要求");
    }
    let info = Available {
        version: update.version.clone(),
        notes: update
            .body
            .as_deref()
            .unwrap_or_default()
            .chars()
            .take(1500)
            .collect(),
    };
    *slot = Some(update);
    Ok(Some(info))
}

#[tauri::command]
pub async fn install_update(
    version: String,
    progress: Channel<u8>,
    pending: State<'_, PendingUpdate>,
    state: State<'_, AppState>,
) -> Result<(), &'static str> {
    let mut slot = pending.0.try_lock().map_err(|_| BUSY)?;
    let mut update = slot
        .as_ref()
        .filter(|item| item.version == version)
        .ok_or("版本信息已失效，请重新检查更新")?
        .clone();
    if !std::env::current_exe().is_ok_and(|p| in_app(&p)) {
        return Err(INSTALL_FAILED);
    }
    ensure_idle(&state)?;
    update.timeout = Some(Duration::from_secs(180));
    let mut downloaded = 0u64;
    let mut previous = 0;
    let bytes = update
        .download(
            |len, total| {
                downloaded += len as u64;
                if let Some(size) = total.filter(|n| *n > 0) {
                    let percent = (downloaded.saturating_mul(100) / size).min(99) as u8;
                    if percent > previous {
                        previous = percent;
                        let _ = progress.send(percent);
                    }
                }
            },
            || {},
        )
        .await
        .map_err(|_| "下载失败或更新签名校验未通过，未执行安装")?;
    ensure_idle(&state)?;
    let _ = progress.send(100);
    // The updater verifies the signature and signed version again before replacing the bundle.
    // Never exit the process here. Users can finish work and relaunch when ready.
    tauri::async_runtime::spawn_blocking(move || update.install(bytes))
        .await
        .map_err(|_| INSTALL_FAILED)?
        .map_err(|_| INSTALL_FAILED)?;
    *slot = None;
    Ok(())
}

#[tauri::command]
pub async fn open_releases() -> Result<(), &'static str> {
    #[cfg(windows)]
    let opener = std::path::PathBuf::from(
        std::env::var_os("SystemRoot").ok_or("无法定位 Windows 系统目录")?,
    )
    .join("explorer.exe");
    #[cfg(target_os = "macos")]
    let opener = "/usr/bin/open";
    #[cfg(not(any(target_os = "macos", windows)))]
    let opener = "xdg-open";
    // GitHub 的 /latest 只显示正式版，Windows 预览包在完整发布列表中。
    let mut command = std::process::Command::new(opener);
    #[cfg(windows)]
    command.arg(RELEASES);
    #[cfg(not(windows))]
    command.arg(format!("{RELEASES}/latest"));
    command
        .spawn()
        .map(|_| ())
        .map_err(|_| "无法打开 GitHub 发布页")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pins_downloads_to_the_matching_release_and_architecture() {
        let url = format!("{RELEASES}/download/v1.2.3/DBHarbor_1.2.3_aarch64.app.tar.gz");
        assert!(allowed("1.2.3", &url));
        assert!(!allowed("1.2.4", &url));
        assert!(!allowed(
            "1.2.3",
            &url.replace("github.com", "github.com.example.org")
        ));
        assert!(!allowed("1.2.3", &url.replace("aarch64", "x64")));
        assert!(!allowed("1.2.3", &format!("{url}?next=other")));
        assert!(!allowed("1.2.3-beta", &url.replace("1.2.3", "1.2.3-beta")));
    }

    #[test]
    fn never_replace_a_development_directory() {
        assert!(in_app(Path::new(
            "/Applications/DBHarbor.app/Contents/MacOS/dbharbor"
        )));
        assert!(!in_app(Path::new("/project/target/debug/dbharbor")));
        assert!(!in_app(Path::new("/project/Contents/MacOS/dbharbor")));
    }
}
