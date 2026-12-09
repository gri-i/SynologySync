use crate::sync::app_data_dir;
use crate::synology::{log_diag, redact_sid, SessionManager};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::{watch, Mutex, RwLock, Semaphore};

const MAX_CONCURRENT_DOWNLOADS: usize = 2;
const MAX_HISTORY_ITEMS: usize = 50;
const PART_SUFFIX: &str = ".syno-dl-part";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DownloadStatus {
    Queued,
    Downloading,
    Done,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadItem {
    pub id: String,
    pub remote_path: String,
    pub name: String,
    #[serde(default)]
    pub is_dir: bool,
    pub local_path: String,
    pub status: DownloadStatus,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub downloaded_bytes: u64,
    #[serde(default)]
    pub speed_bps: u64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadsSnapshot {
    pub download_dir: String,
    pub items: Vec<DownloadItem>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadsStore {
    #[serde(default)]
    download_dir: String,
    #[serde(default)]
    items: Vec<DownloadItem>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn downloads_store_path() -> PathBuf {
    app_data_dir().join("downloads.json")
}

pub fn default_download_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        if let Ok(hkcu) = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders")
        {
            if let Ok(val) = hkcu.get_value::<String, _>("{374DE290-123F-4565-9164-39C4925E467B}") {
                let p = PathBuf::from(val.trim());
                if !p.as_os_str().is_empty() {
                    return p;
                }
            }
        }
    }

    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let p = PathBuf::from(home).join("Downloads");
        if !p.as_os_str().is_empty() {
            return p;
        }
    }

    app_data_dir().join("Downloads")
}

pub fn sanitize_filename(raw: &str, is_dir: bool) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let mut clean: String = base
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    clean = clean.trim_matches(['.', ' ']).to_string();
    if clean.is_empty() {
        clean = "download".to_string();
    }
    if is_dir && !clean.to_ascii_lowercase().ends_with(".zip") {
        clean.push_str(".zip");
    }
    clean
}

pub fn pick_unique_dest_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    let part_candidate = PathBuf::from(format!("{}{}", candidate.display(), PART_SUFFIX));
    if !candidate.exists() && !part_candidate.exists() {
        return candidate;
    }

    let path_obj = Path::new(filename);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(filename);
    let ext = path_obj
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty());

    for n in 1..=9999u32 {
        let numbered = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let cand = dir.join(&numbered);
        let part = PathBuf::from(format!("{}{}", cand.display(), PART_SUFFIX));
        if !cand.exists() && !part.exists() {
            return cand;
        }
    }

    dir.join(format!("{}_{}", now_ms(), filename))
}

fn strip_win_prefix(p: PathBuf) -> String {
    let s = p.to_string_lossy().to_string();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

#[derive(Clone)]
pub struct DownloadManager {
    session_mgr: SessionManager,
    store_path: PathBuf,
    download_dir: Arc<RwLock<PathBuf>>,
    items: Arc<RwLock<Vec<DownloadItem>>>,
    cancels: Arc<RwLock<HashMap<String, watch::Sender<bool>>>>,
    semaphore: Arc<Semaphore>,
    dest_lock: Arc<Mutex<()>>,
}

impl DownloadManager {
    pub async fn init(session_mgr: SessionManager) -> Self {
        Self::init_with_store(session_mgr, downloads_store_path()).await
    }

    async fn init_with_store(session_mgr: SessionManager, path: PathBuf) -> Self {
        let loaded = tokio::fs::read_to_string(&path)
            .await
            .ok()
            .and_then(|raw| serde_json::from_str::<DownloadsStore>(&raw).ok())
            .unwrap_or_default();

        let dir = if !loaded.download_dir.trim().is_empty() {
            PathBuf::from(loaded.download_dir.trim())
        } else {
            default_download_dir()
        };

        let mut items = loaded.items;
        let mut changed = false;
        for item in &mut items {
            if matches!(
                item.status,
                DownloadStatus::Queued | DownloadStatus::Downloading
            ) {
                item.status = DownloadStatus::Cancelled;
                item.speed_bps = 0;
                item.error = Some("Прервано при закрытии приложения".to_string());
                item.finished_at_ms = Some(now_ms());
                changed = true;
            }
        }
        if items.len() > MAX_HISTORY_ITEMS {
            items.truncate(MAX_HISTORY_ITEMS);
            changed = true;
        }

        let mgr = Self {
            session_mgr,
            store_path: path,
            download_dir: Arc::new(RwLock::new(dir)),
            items: Arc::new(RwLock::new(items)),
            cancels: Arc::new(RwLock::new(HashMap::new())),
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
            dest_lock: Arc::new(Mutex::new(())),
        };

        if changed {
            mgr.save().await;
        }
        mgr
    }

    async fn save(&self) {
        let dir = self.download_dir.read().await;
        let items = self.items.read().await;
        let store = DownloadsStore {
            download_dir: strip_win_prefix(dir.clone()),
            items: items.iter().take(MAX_HISTORY_ITEMS).cloned().collect(),
        };
        drop(items);
        drop(dir);

        if let Some(parent) = self.store_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        if let Ok(json) = serde_json::to_string_pretty(&store) {
            let _ = tokio::fs::write(&self.store_path, json).await;
        }
    }

    pub async fn snapshot(&self) -> DownloadsSnapshot {
        let dir = self.download_dir.read().await.clone();
        let items = self.items.read().await.clone();
        DownloadsSnapshot {
            download_dir: strip_win_prefix(dir),
            items,
        }
    }

    pub async fn active_count(&self) -> usize {
        self.items
            .read()
            .await
            .iter()
            .filter(|i| matches!(i.status, DownloadStatus::Queued | DownloadStatus::Downloading))
            .count()
    }

    pub async fn set_download_dir(&self, raw: &str) -> Result<String, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Укажите папку для сохранения".to_string());
        }
        let pb = PathBuf::from(trimmed);
        let meta = tokio::fs::metadata(&pb)
            .await
            .map_err(|_| "Папка не найдена".to_string())?;
        if !meta.is_dir() {
            return Err("Указанный путь не является папкой".to_string());
        }
        let canon = std::fs::canonicalize(&pb)
            .map(strip_win_prefix)
            .unwrap_or_else(|_| strip_win_prefix(pb));
        *self.download_dir.write().await = PathBuf::from(&canon);
        self.save().await;
        Ok(canon)
    }

    pub async fn enqueue(
        &self,
        remote_path: String,
        name: Option<String>,
        is_dir: bool,
        size_hint: u64,
    ) -> Result<DownloadItem, String> {
        let rp = remote_path.trim().to_string();
        if !rp.starts_with('/') || rp.len() < 2 {
            return Err("Некорректный путь на NAS".to_string());
        }

        let logged_in = self
            .session_mgr
            .session
            .read()
            .await
            .as_ref()
            .map(|s| !s.sid.is_empty())
            .unwrap_or(false);
        if !logged_in {
            return Err("Требуется вход".to_string());
        }

        let raw_name = name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| rp.rsplit('/').next().unwrap_or("download"));
        let filename = sanitize_filename(raw_name, is_dir);

        let id = uuid::Uuid::new_v4().to_string();
        let item = DownloadItem {
            id: id.clone(),
            remote_path: rp,
            name: filename,
            is_dir,
            local_path: String::new(),
            status: DownloadStatus::Queued,
            total_bytes: if is_dir { 0 } else { size_hint },
            downloaded_bytes: 0,
            speed_bps: 0,
            error: None,
            created_at_ms: now_ms(),
            finished_at_ms: None,
        };

        let (tx, rx) = watch::channel(false);
        self.cancels.write().await.insert(id.clone(), tx);

        {
            let mut items = self.items.write().await;
            items.insert(0, item.clone());
            if items.len() > MAX_HISTORY_ITEMS {
                items.truncate(MAX_HISTORY_ITEMS);
            }
        }
        self.save().await;

        let mgr = self.clone();
        tokio::spawn(async move {
            mgr.run_download(id, rx).await;
        });

        Ok(item)
    }

    pub async fn retry(&self, id: &str) -> Result<DownloadItem, String> {
        let logged_in = self
            .session_mgr
            .session
            .read()
            .await
            .as_ref()
            .map(|s| !s.sid.is_empty())
            .unwrap_or(false);
        if !logged_in {
            return Err("Требуется вход".to_string());
        }

        let updated = {
            let mut items = self.items.write().await;
            let Some(item) = items.iter_mut().find(|i| i.id == id) else {
                return Err("Загрузка не найдена".to_string());
            };
            if matches!(
                item.status,
                DownloadStatus::Queued | DownloadStatus::Downloading
            ) {
                return Ok(item.clone());
            }
            item.status = DownloadStatus::Queued;
            item.downloaded_bytes = 0;
            item.speed_bps = 0;
            item.error = None;
            item.finished_at_ms = None;
            item.local_path.clear();
            item.clone()
        };

        let (tx, rx) = watch::channel(false);
        self.cancels
            .write()
            .await
            .insert(updated.id.clone(), tx);
        self.save().await;

        let mgr = self.clone();
        let item_id = updated.id.clone();
        tokio::spawn(async move {
            mgr.run_download(item_id, rx).await;
        });

        Ok(updated)
    }

    pub async fn cancel(&self, id: &str) {
        if let Some(tx) = self.cancels.read().await.get(id) {
            let _ = tx.send(true);
        }
        let mut changed = false;
        {
            let mut items = self.items.write().await;
            if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                if item.status == DownloadStatus::Queued {
                    item.status = DownloadStatus::Cancelled;
                    item.speed_bps = 0;
                    item.finished_at_ms = Some(now_ms());
                    changed = true;
                }
            }
        }
        if changed {
            self.cancels.write().await.remove(id);
            self.save().await;
        }
    }

    pub async fn remove(&self, id: &str) {
        self.cancel(id).await;
        {
            let mut items = self.items.write().await;
            items.retain(|i| i.id != id);
        }
        self.save().await;
    }

    pub async fn clear_finished(&self) {
        {
            let mut items = self.items.write().await;
            items.retain(|i| {
                matches!(
                    i.status,
                    DownloadStatus::Queued | DownloadStatus::Downloading
                )
            });
        }
        self.save().await;
    }

    pub async fn open_item(&self, id: &str, reveal_in_folder: bool) -> Result<(), String> {
        let item = self
            .items
            .read()
            .await
            .iter()
            .find(|i| i.id == id)
            .cloned()
            .ok_or_else(|| "Загрузка не найдена".to_string())?;
        if item.local_path.is_empty() {
            return Err("Файл ещё не сохранён".to_string());
        }
        let p = PathBuf::from(&item.local_path);
        if !tokio::fs::try_exists(&p).await.unwrap_or(false) {
            return Err("Файл не найден на диске".to_string());
        }
        if reveal_in_folder {
            reveal_path(&p)
        } else {
            open_path(&p)
        }
    }

    pub async fn open_download_dir(&self) -> Result<(), String> {
        let dir = self.download_dir.read().await.clone();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("Не удалось открыть папку: {e}"))?;
        open_path(&dir)
    }

    async fn run_download(&self, id: String, mut cancel_rx: watch::Receiver<bool>) {
        let permit = tokio::select! {
            p = self.semaphore.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return,
            },
            _ = wait_cancelled(&mut cancel_rx) => {
                self.mark_cancelled(&id).await;
                return;
            }
        };

        if *cancel_rx.borrow() {
            drop(permit);
            self.mark_cancelled(&id).await;
            return;
        }

        let (remote_path, filename, is_dir) = {
            let mut items = self.items.write().await;
            let Some(item) = items.iter_mut().find(|i| i.id == id) else {
                drop(permit);
                self.cancels.write().await.remove(&id);
                return;
            };
            if item.status == DownloadStatus::Cancelled {
                drop(permit);
                self.cancels.write().await.remove(&id);
                return;
            }
            item.status = DownloadStatus::Downloading;
            item.downloaded_bytes = 0;
            item.speed_bps = 0;
            item.error = None;
            (item.remote_path.clone(), item.name.clone(), item.is_dir)
        };

        let dir = self.download_dir.read().await.clone();
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            drop(permit);
            self.mark_error(&id, format!("Не удалось создать папку загрузок: {e}"))
                .await;
            return;
        }

        let stream_res = tokio::select! {
            res = self.session_mgr.with_client(|c| {
                let rp = remote_path.clone();
                async move { c.open_download_stream(&rp).await }
            }) => Some(res),
            _ = wait_cancelled(&mut cancel_rx) => None,
        };

        let mut resp = match stream_res {
            None => {
                drop(permit);
                self.mark_cancelled(&id).await;
                return;
            }
            Some(Ok(r)) => r,
            Some(Err(e)) => {
                drop(permit);
                log_diag(&format!(
                    "download failed path={remote_path} err={}",
                    e.message
                ));
                self.mark_error(&id, e.message).await;
                return;
            }
        };

        if let Some(cl) = resp.content_length() {
            if cl > 0 {
                let mut items = self.items.write().await;
                if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                    item.total_bytes = cl;
                }
            }
        } else if is_dir {
            let mut items = self.items.write().await;
            if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                item.total_bytes = 0;
            }
        }

        let (dest_path, part_path, mut out) = {
            let _guard = self.dest_lock.lock().await;
            let dest = pick_unique_dest_path(&dir, &filename);
            let part = PathBuf::from(format!("{}{}", dest.display(), PART_SUFFIX));
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&part)
                .await
            {
                Ok(f) => (dest, part, f),
                Err(e) => {
                    drop(permit);
                    self.mark_error(&id, format!("Не удалось создать файл: {e}"))
                        .await;
                    return;
                }
            }
        };

        let dest_str = strip_win_prefix(dest_path.clone());
        {
            let mut items = self.items.write().await;
            if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                item.local_path = dest_str;
            }
        }

        let mut downloaded: u64 = 0;
        let mut last_tick = Instant::now();
        let mut bytes_since_tick: u64 = 0;
        let mut cancelled = false;
        let mut err_msg: Option<String> = None;

        loop {
            let chunk_res = tokio::select! {
                res = tokio::time::timeout(Duration::from_secs(45), resp.chunk()) => res,
                _ = wait_cancelled(&mut cancel_rx) => {
                    cancelled = true;
                    break;
                }
            };

            match chunk_res {
                Err(_) => {
                    err_msg = Some("Таймаут загрузки файла".to_string());
                    break;
                }
                Ok(Err(e)) => {
                    err_msg = Some(format!(
                        "Ошибка передачи: {}",
                        redact_sid(&e.to_string())
                    ));
                    break;
                }
                Ok(Ok(None)) => break,
                Ok(Ok(Some(bytes))) => {
                    if let Err(e) = out.write_all(&bytes).await {
                        err_msg = Some(format!("Ошибка записи на диск: {e}"));
                        break;
                    }
                    let n = bytes.len() as u64;
                    downloaded += n;
                    bytes_since_tick += n;

                    let elapsed = last_tick.elapsed();
                    if elapsed >= Duration::from_millis(350) {
                        let bps = ((bytes_since_tick as f64) / elapsed.as_secs_f64()) as u64;
                        last_tick = Instant::now();
                        bytes_since_tick = 0;
                        let mut items = self.items.write().await;
                        if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                            item.downloaded_bytes = downloaded;
                            item.speed_bps = bps;
                        }
                    }
                }
            }
        }

        if cancelled {
            drop(out);
            let _ = tokio::fs::remove_file(&part_path).await;
            drop(permit);
            self.mark_cancelled(&id).await;
            return;
        }

        if let Some(msg) = err_msg {
            drop(out);
            let _ = tokio::fs::remove_file(&part_path).await;
            drop(permit);
            log_diag(&format!("download stream err path={remote_path} err={msg}"));
            self.mark_error(&id, msg).await;
            return;
        }

        if let Err(e) = out.flush().await {
            drop(out);
            let _ = tokio::fs::remove_file(&part_path).await;
            drop(permit);
            self.mark_error(&id, format!("Ошибка сохранения файла: {e}"))
                .await;
            return;
        }
        drop(out);

        if let Err(e) = tokio::fs::rename(&part_path, &dest_path).await {
            let _ = tokio::fs::remove_file(&part_path).await;
            drop(permit);
            self.mark_error(&id, format!("Не удалось сохранить файл: {e}"))
                .await;
            return;
        }

        drop(permit);
        self.cancels.write().await.remove(&id);
        {
            let mut items = self.items.write().await;
            if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                item.status = DownloadStatus::Done;
                item.downloaded_bytes = downloaded;
                if item.total_bytes == 0 {
                    item.total_bytes = downloaded;
                }
                item.speed_bps = 0;
                item.error = None;
                item.finished_at_ms = Some(now_ms());
            }
        }
        self.save().await;
    }

    async fn mark_cancelled(&self, id: &str) {
        self.cancels.write().await.remove(id);
        {
            let mut items = self.items.write().await;
            if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                item.status = DownloadStatus::Cancelled;
                item.speed_bps = 0;
                item.finished_at_ms = Some(now_ms());
            }
        }
        self.save().await;
    }

    async fn mark_error(&self, id: &str, msg: String) {
        self.cancels.write().await.remove(id);
        {
            let mut items = self.items.write().await;
            if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                item.status = DownloadStatus::Error;
                item.speed_bps = 0;
                item.error = Some(msg);
                item.finished_at_ms = Some(now_ms());
            }
        }
        self.save().await;
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

fn open_path(path: &Path) -> Result<(), String> {
    let target = strip_win_prefix(path.to_path_buf());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        std::process::Command::new("explorer")
            .arg(&target)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Не удалось открыть: {e}"))?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("Не удалось открыть: {e}"))?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("Не удалось открыть: {e}"))?;
        return Ok(());
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = target;
        Err("Не поддерживается на этой ОС".to_string())
    }
}

fn reveal_path(path: &Path) -> Result<(), String> {
    let target = strip_win_prefix(path.to_path_buf());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        std::process::Command::new("explorer")
            .arg(format!("/select,{target}"))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Не удалось открыть папку: {e}"))?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R", &target])
            .spawn()
            .map_err(|e| format!("Не удалось открыть папку: {e}"))?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = path.parent().unwrap_or(path);
        return open_path(dir);
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = target;
        Err("Не поддерживается на этой ОС".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("report: 2026?.pdf", false), "report_ 2026_.pdf");
        assert_eq!(sanitize_filename("Photos", true), "Photos.zip");
        assert_eq!(sanitize_filename("archive.zip", true), "archive.zip");
        assert_eq!(sanitize_filename("   ...  ", false), "download");
    }

    #[test]
    fn test_pick_unique_dest_path() {
        let base = std::env::temp_dir().join(format!("nas-dl-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&base).unwrap();

        let p1 = pick_unique_dest_path(&base, "doc.txt");
        assert_eq!(p1.file_name().unwrap().to_str().unwrap(), "doc.txt");
        std::fs::write(&p1, b"1").unwrap();

        let p2 = pick_unique_dest_path(&base, "doc.txt");
        assert_eq!(p2.file_name().unwrap().to_str().unwrap(), "doc (1).txt");

        let part2 = PathBuf::from(format!("{}{}", p2.display(), PART_SUFFIX));
        std::fs::write(&part2, b"partial").unwrap();
        let p3 = pick_unique_dest_path(&base, "doc.txt");
        assert_eq!(p3.file_name().unwrap().to_str().unwrap(), "doc (2).txt");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn test_download_manager_e2e_and_cancel() {
        use axum::{
            body::Body,
            extract::Query,
            http::{header, StatusCode},
            response::{IntoResponse, Response},
            routing::get,
            Json, Router,
        };
        use bytes::Bytes;
        use serde_json::json;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let app = Router::new()
            .route(
                "/webapi/query.cgi",
                get(|| async {
                    Json(json!({
                        "success": true,
                        "data": {
                            "SYNO.FileStation.Download": { "path": "entry.cgi", "maxVersion": 2 }
                        }
                    }))
                }),
            )
            .route(
                "/webapi/entry.cgi",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let path = q.get("path").cloned().unwrap_or_default();
                    if path.contains("slow") {
                        let stream = futures_util::stream::unfold(0u32, |n| async move {
                            if n >= 20 {
                                return None;
                            }
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            Some((Ok::<Bytes, std::io::Error>(Bytes::from_static(b"chunk-data")), n + 1))
                        });
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/octet-stream")
                            .body(Body::from_stream(stream))
                            .unwrap()
                    } else {
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/octet-stream")],
                            "hello-nas-bytes",
                        )
                            .into_response()
                    }
                }),
            );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = std::env::temp_dir().join(format!("nas-dl-e2e-{}", uuid::Uuid::new_v4().simple()));
        let dl_dir = base.join("downloads");
        tokio::fs::create_dir_all(&dl_dir).await.unwrap();

        let clients = crate::synology::HttpClients::new().unwrap();
        let sess_mgr = SessionManager {
            clients,
            session: Arc::new(RwLock::new(Some(crate::synology::SessionData {
                qc_id: None,
                user: "tester".into(),
                base_url: format!("http://127.0.0.1:{port}"),
                route: "LAN".into(),
                sid: "test-sid".into(),
                syno_token: None,
                cookie_header: None,
            }))),
            api_info_cache: Arc::new(RwLock::new(None)),
        };

        let mgr = DownloadManager::init_with_store(sess_mgr, base.join("downloads.json")).await;
        mgr.set_download_dir(&dl_dir.to_string_lossy()).await.unwrap();

        let item = mgr
            .enqueue("/home/hello.txt".into(), Some("hello.txt".into()), false, 15)
            .await
            .unwrap();

        for _ in 0..40 {
            let snap = mgr.snapshot().await;
            if snap.items[0].status == DownloadStatus::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let snap = mgr.snapshot().await;
        assert_eq!(snap.items[0].status, DownloadStatus::Done);
        assert_eq!(snap.items[0].downloaded_bytes, 15);
        assert_eq!(
            tokio::fs::read_to_string(dl_dir.join("hello.txt")).await.unwrap(),
            "hello-nas-bytes"
        );

        let slow = mgr
            .enqueue("/home/slow.bin".into(), Some("slow.bin".into()), false, 0)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        mgr.cancel(&slow.id).await;
        for _ in 0..20 {
            let snap = mgr.snapshot().await;
            let found = snap.items.iter().find(|i| i.id == slow.id).unwrap();
            if found.status == DownloadStatus::Cancelled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let snap = mgr.snapshot().await;
        let found = snap.items.iter().find(|i| i.id == slow.id).unwrap();
        assert_eq!(found.status, DownloadStatus::Cancelled);
        assert!(!dl_dir.join("slow.bin").exists());
        assert!(!dl_dir.join(format!("slow.bin{PART_SUFFIX}")).exists());

        let _ = item;
        srv.abort();
        let _ = tokio::fs::remove_dir_all(&base).await;
    }
}
