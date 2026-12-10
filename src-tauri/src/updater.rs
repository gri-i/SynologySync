use crate::sync::app_data_dir;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, RwLock};

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/gri-i/SynologySync/releases/latest";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub current_version: String,
    pub checking: bool,
    pub available: bool,
    pub latest_version: Option<String>,
    pub release_url: Option<String>,
    pub release_notes: Option<String>,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
    pub expected_sha256: Option<String>,
    pub downloading: bool,
    pub downloaded: u64,
    pub total: u64,
    pub installing: bool,
    pub last_checked_ms: i64,
    pub error: Option<String>,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            checking: false,
            available: false,
            latest_version: None,
            release_url: None,
            release_notes: None,
            asset_name: None,
            asset_url: None,
            asset_size: None,
            expected_sha256: None,
            downloading: false,
            downloaded: 0,
            total: 0,
            installing: false,
            last_checked_ms: 0,
            error: None,
        }
    }
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Clone)]
pub struct UpdateManager {
    pub status: Arc<RwLock<UpdateStatus>>,
    http: reqwest::Client,
    install_lock: Arc<Mutex<()>>,
    on_available: Arc<dyn Fn(Option<String>) + Send + Sync>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn fmt_err_chain(err: &dyn std::error::Error) -> String {
    let mut msg = err.to_string();
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !s.is_empty() && !msg.contains(&s) {
            msg.push_str(": ");
            msg.push_str(&s);
        }
        cur = src.source();
    }
    msg
}

fn parse_version(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let (core, is_pre) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch, !is_pre))
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn select_platform_asset(assets: &[GhAsset]) -> Option<&GhAsset> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    let patterns: &[&str] = &["_windows-x64-setup.exe", "_x64-setup.exe", "-setup.exe"];

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let patterns: &[&str] = &["_macos-arm64.dmg", "_aarch64.dmg"];

    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    let patterns: &[&str] = &["_macos-x64.dmg", "_x64.dmg"];

    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
    )))]
    let patterns: &[&str] = &[];

    for pat in patterns {
        if let Some(asset) = assets
            .iter()
            .find(|a| a.name.to_lowercase().ends_with(&pat.to_lowercase()))
        {
            return Some(asset);
        }
    }
    None
}

fn find_sha256_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    let target_norm = asset_name.replace(' ', ".").to_lowercase();
    for line in sums_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim();
        let file = parts.next().unwrap_or("").trim().trim_start_matches('*');
        if hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
            && (file.eq_ignore_ascii_case(asset_name)
                || file.replace(' ', ".").to_lowercase() == target_norm)
        {
            return Some(hash.to_lowercase());
        }
    }
    None
}

impl UpdateManager {
    pub fn init(on_available: Arc<dyn Fn(Option<String>) + Send + Sync>) -> Self {
        let ua = format!("NAS-Drive/{}", env!("CARGO_PKG_VERSION"));
        let http = reqwest::Client::builder()
            .user_agent(ua)
            .connect_timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            status: Arc::new(RwLock::new(UpdateStatus::default())),
            http,
            install_lock: Arc::new(Mutex::new(())),
            on_available,
        }
    }

    pub async fn status(&self) -> UpdateStatus {
        self.status.read().await.clone()
    }

    pub async fn check(&self) -> Result<UpdateStatus, String> {
        {
            let mut st = self.status.write().await;
            if st.downloading || st.installing {
                return Ok(st.clone());
            }
            st.checking = true;
            st.error = None;
        }

        let res = self.check_inner().await;
        let mut st = self.status.write().await;
        st.checking = false;
        st.last_checked_ms = now_ms();
        match res {
            Ok(updated) => {
                let notify_ver = if updated.available {
                    updated.latest_version.clone()
                } else {
                    None
                };
                *st = updated;
                let out = st.clone();
                drop(st);
                (self.on_available)(notify_ver);
                Ok(out)
            }
            Err(e) => {
                st.error = Some(e.clone());
                Err(e)
            }
        }
    }

    async fn check_inner(&self) -> Result<UpdateStatus, String> {
        let resp = self
            .http
            .get(LATEST_RELEASE_URL)
            .header("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("Не удалось проверить обновления: {}", fmt_err_chain(&e)))?;

        if !resp.status().is_success() {
            return Err(format!("GitHub API вернул статус {}", resp.status()));
        }

        let release: GhRelease = resp
            .json()
            .await
            .map_err(|e| format!("Ошибка разбора ответа GitHub: {e}"))?;

        if release.draft || release.prerelease {
            let mut st = self.status.read().await.clone();
            st.checking = false;
            st.available = false;
            st.last_checked_ms = now_ms();
            return Ok(st);
        }

        let current = env!("CARGO_PKG_VERSION").to_string();
        let latest_clean = release.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
        let is_newer = is_newer_version(&latest_clean, &current);
        let asset = select_platform_asset(&release.assets);

        let expected_sha256 = if is_newer {
            if let (Some(a), Some(sums)) = (
                asset,
                release.assets.iter().find(|x| x.name == "SHA256SUMS.txt"),
            ) {
                if let Ok(r) = self
                    .http
                    .get(&sums.browser_download_url)
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                {
                    if let Ok(txt) = r.text().await {
                        find_sha256_for_asset(&txt, &a.name)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let available = is_newer && asset.is_some();
        Ok(UpdateStatus {
            current_version: current,
            checking: false,
            available,
            latest_version: Some(latest_clean),
            release_url: Some(release.html_url),
            release_notes: release.body,
            asset_name: asset.map(|a| a.name.clone()),
            asset_url: asset.map(|a| a.browser_download_url.clone()),
            asset_size: asset.map(|a| a.size),
            expected_sha256,
            downloading: false,
            downloaded: 0,
            total: asset.map(|a| a.size).unwrap_or(0),
            installing: false,
            last_checked_ms: now_ms(),
            error: if is_newer && asset.is_none() {
                Some("В релизе нет сборки для текущей платформы".to_string())
            } else {
                None
            },
        })
    }

    pub async fn start_download_and_install(&self, app: AppHandle) -> Result<(), String> {
        {
            let st = self.status.read().await;
            if st.downloading || st.installing {
                return Err("Обновление уже загружается".to_string());
            }
        }

        let current_st = {
            let st = self.status.read().await;
            st.clone()
        };
        if !current_st.available || current_st.asset_url.is_none() {
            let checked = self.check().await?;
            if !checked.available || checked.asset_url.is_none() {
                return Err("Новых обновлений не найдено".to_string());
            }
        }

        let mgr = self.clone();
        tokio::spawn(async move {
            if let Err(e) = mgr.run_download_and_install(app).await {
                let mut st = mgr.status.write().await;
                st.downloading = false;
                st.installing = false;
                st.error = Some(e);
            }
        });
        Ok(())
    }

    async fn run_download_and_install(&self, app: AppHandle) -> Result<(), String> {
        let _guard = self.install_lock.lock().await;
        let (asset_name, asset_url, asset_size, expected_sha) = {
            let mut st = self.status.write().await;
            let Some(name) = st.asset_name.clone() else {
                return Err("Файл обновления не найден".to_string());
            };
            let Some(url) = st.asset_url.clone() else {
                return Err("Ссылка на обновление не найдена".to_string());
            };
            st.downloading = true;
            st.downloaded = 0;
            st.total = st.asset_size.unwrap_or(0);
            st.error = None;
            (name, url, st.asset_size.unwrap_or(0), st.expected_sha256.clone())
        };

        let updates_dir = app_data_dir().join("updates");
        tokio::fs::create_dir_all(&updates_dir)
            .await
            .map_err(|e| format!("Не удалось создать папку обновлений: {e}"))?;
        let dest_path = updates_dir.join(&asset_name);
        let part_path = updates_dir.join(format!("{asset_name}.part"));

        let resp = self
            .http
            .get(&asset_url)
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .map_err(|e| format!("Ошибка загрузки обновления: {}", fmt_err_chain(&e)))?;

        if !resp.status().is_success() {
            return Err(format!("Сервер вернул статус {}", resp.status()));
        }

        let total = resp.content_length().unwrap_or(asset_size);
        {
            let mut st = self.status.write().await;
            st.total = total;
        }

        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| format!("Не удалось создать файл обновления: {e}"))?;

        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res
                .map_err(|e| format!("Ошибка скачивания: {}", fmt_err_chain(&e)))?;
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("Ошибка записи на диск: {e}"))?;
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;
            let mut st = self.status.write().await;
            st.downloaded = downloaded;
        }
        file.flush()
            .await
            .map_err(|e| format!("Ошибка сброса файла на диск: {e}"))?;
        drop(file);

        let digest_hex: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if let Some(expected) = expected_sha {
            if !digest_hex.eq_ignore_ascii_case(&expected) {
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err("Контрольная сумма SHA-256 не совпала".to_string());
            }
        }

        if tokio::fs::metadata(&dest_path).await.is_ok() {
            let _ = tokio::fs::remove_file(&dest_path).await;
        }
        tokio::fs::rename(&part_path, &dest_path)
            .await
            .map_err(|e| format!("Не удалось сохранить файл обновления: {e}"))?;

        {
            let mut st = self.status.write().await;
            st.downloading = false;
            st.installing = true;
        }

        let install_res = tokio::task::spawn_blocking(move || launch_installer(&dest_path))
            .await
            .map_err(|e| format!("Ошибка запуска установщика: {e}"))?;
        let should_exit = install_res?;

        if should_exit {
            app.exit(0);
        } else {
            let mut st = self.status.write().await;
            st.installing = false;
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn launch_installer(installer_path: &Path) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let current_exe = std::env::current_exe()
        .map(|p| {
            let s = p.to_string_lossy();
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
        })
        .unwrap_or_else(|_| {
            let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
            format!(r"{local}\NAS Drive\NAS Drive.exe")
        });

    let installer_str = {
        let s = installer_path.to_string_lossy();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    };
    let pid = std::process::id().to_string();

    let ps_cmd = concat!(
        "Wait-Process -Id ([int]$env:NAS_UPD_PID) -Timeout 15 -ErrorAction SilentlyContinue; ",
        "Start-Sleep -Milliseconds 500; ",
        "$p = Start-Process -FilePath $env:NAS_UPD_INSTALLER -ArgumentList '/S' -Wait -PassThru; ",
        "if ($p -and $p.ExitCode -eq 0) { ",
        "Remove-Item -LiteralPath $env:NAS_UPD_INSTALLER -Force -ErrorAction SilentlyContinue; ",
        "$exe = if (Test-Path -LiteralPath $env:NAS_UPD_EXE) { $env:NAS_UPD_EXE } else { Join-Path $env:LOCALAPPDATA 'NAS Drive\\NAS Drive.exe' }; ",
        "if (Test-Path -LiteralPath $exe) { Start-Process -FilePath $exe } ",
        "}"
    );

    std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            ps_cmd,
        ])
        .env("NAS_UPD_PID", &pid)
        .env("NAS_UPD_INSTALLER", &installer_str)
        .env("NAS_UPD_EXE", &current_exe)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Не удалось запустить установщик: {e}"))?;

    Ok(true)
}

#[cfg(target_os = "macos")]
fn current_app_bundle() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app_dir = exe.parent()?.parent()?.parent()?;
    if app_dir.extension().and_then(|s| s.to_str()) == Some("app") {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".nasdrive-write-test-{}", std::process::id()));
    if std::fs::write(&probe, b"").is_ok() {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

#[cfg(target_os = "macos")]
fn launch_installer(dmg_path: &Path) -> Result<bool, String> {
    use std::process::Command;

    let mnt = dmg_path
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join("mnt");
    let _ = Command::new("hdiutil")
        .args(["detach", &mnt.to_string_lossy(), "-quiet"])
        .status();
    let _ = std::fs::create_dir_all(&mnt);

    let attach = Command::new("hdiutil")
        .args([
            "attach",
            &dmg_path.to_string_lossy(),
            "-nobrowse",
            "-readonly",
            "-mountpoint",
            &mnt.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("Не удалось запустить hdiutil: {e}"))?;

    if !attach.status.success() {
        let _ = Command::new("open").arg(dmg_path).spawn();
        return Ok(false);
    }

    let mounted_app = std::fs::read_dir(&mnt)
        .ok()
        .and_then(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| p.extension().and_then(|s| s.to_str()) == Some("app"))
        });

    let Some(src_app) = mounted_app else {
        let _ = Command::new("hdiutil")
            .args(["detach", &mnt.to_string_lossy(), "-quiet"])
            .status();
        let _ = Command::new("open").arg(dmg_path).spawn();
        return Ok(false);
    };

    let target_app = current_app_bundle();
    let can_replace = target_app
        .as_ref()
        .and_then(|p| p.parent())
        .map(is_dir_writable)
        .unwrap_or(false);

    if let (Some(dst_app), true) = (target_app, can_replace) {
        let pid = std::process::id().to_string();
        let script = r#"
pid="$1"; src="$2"; dst="$3"; mnt="$4"; dmg="$5"
while kill -0 "$pid" 2>/dev/null; do sleep 0.2; done
if rm -rf "$dst" && ditto "$src" "$dst"; then
  xattr -dr com.apple.quarantine "$dst" 2>/dev/null || true
  hdiutil detach "$mnt" -quiet || true
  rm -f "$dmg" || true
  open -n "$dst"
else
  hdiutil detach "$mnt" -quiet || true
  open "$dmg"
fi
"#;
        Command::new("sh")
            .args([
                "-c",
                script,
                "nas-drive-updater",
                &pid,
                &src_app.to_string_lossy(),
                &dst_app.to_string_lossy(),
                &mnt.to_string_lossy(),
                &dmg_path.to_string_lossy(),
            ])
            .spawn()
            .map_err(|e| format!("Не удалось запустить скрипт обновления: {e}"))?;
        Ok(true)
    } else {
        let _ = Command::new("hdiutil")
            .args(["detach", &mnt.to_string_lossy(), "-quiet"])
            .status();
        Command::new("open")
            .arg(dmg_path)
            .spawn()
            .map_err(|e| format!("Не удалось открыть образ .dmg: {e}"))?;
        Ok(false)
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn launch_installer(_path: &Path) -> Result<bool, String> {
    Err("Автоустановка обновлений поддерживается только на Windows и macOS".to_string())
}
