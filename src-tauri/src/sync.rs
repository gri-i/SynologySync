use crate::synology::{norm_file, SessionManager, SynoError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, RwLock};

const TOLERANCE_SEC: i64 = 2;

pub fn is_valid_mode(mode: &str) -> bool {
    matches!(mode, "up" | "down" | "both")
}

fn is_ignored(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "thumbs.db"
            | "desktop.ini"
            | ".ds_store"
            | ".appledouble"
            | "__macosx"
            | ".spotlight-v100"
            | ".trashes"
            | ".fseventsd"
            | ".temporaryitems"
            | "#recycle"
            | "@eadir"
            | "$recycle.bin"
            | "system volume information"
    ) {
        return true;
    }
    lower.starts_with("._")
        || lower.starts_with("~$")
        || lower.starts_with(".~lock.")
        || lower.ends_with(".syno-part")
}

pub fn compute_retry_delay_ms(consecutive_errors: u32, interval_min: u64) -> Option<i64> {
    if interval_min == 0 || consecutive_errors == 0 {
        return None;
    }
    let max_ms = (interval_min as i64).saturating_mul(60_000);
    let exp = consecutive_errors.saturating_sub(1).min(5);
    let delay_ms = 30_000i64.saturating_mul(1i64 << exp);
    Some(delay_ms.min(max_ms))
}

#[derive(Debug, Clone, Copy)]
struct FileMeta {
    size: u64,
    mtime: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Up,
    Down,
    Conflict,
}

fn decide(mode: &str, l: Option<FileMeta>, r: Option<FileMeta>) -> Option<Decision> {
    match (l, r) {
        (Some(_), None) => {
            if mode == "down" {
                None
            } else {
                Some(Decision::Up)
            }
        }
        (None, Some(_)) => {
            if mode == "up" {
                None
            } else {
                Some(Decision::Down)
            }
        }
        (None, None) => None,
        (Some(lv), Some(rv)) => {
            if lv.size == rv.size && (lv.mtime - rv.mtime).abs() <= TOLERANCE_SEC {
                return None;
            }
            if mode == "up" {
                return Some(Decision::Up);
            }
            if mode == "down" {
                return Some(Decision::Down);
            }
            if lv.mtime > rv.mtime + TOLERANCE_SEC {
                Some(Decision::Up)
            } else if rv.mtime > lv.mtime + TOLERANCE_SEC {
                Some(Decision::Down)
            } else {
                Some(Decision::Conflict)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResult {
    pub ok: bool,
    #[serde(default)]
    pub up: u64,
    #[serde(default)]
    pub down: u64,
    #[serde(default)]
    pub same: u64,
    #[serde(default)]
    pub conflicts: u64,
    #[serde(default)]
    pub errors: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncTask {
    pub id: String,
    pub name: String,
    pub local: String,
    pub remote: String,
    pub mode: String,
    pub interval_min: u64,
    pub enabled: bool,
    pub last_run: Option<i64>,
    pub last_result: Option<SyncResult>,
}

#[derive(Debug, Clone, Default)]
pub struct SyncRuntime {
    pub running: bool,
    pub queued: bool,
    pub phase: String,
    pub current: String,
    pub done: u64,
    pub total: u64,
    pub log: Vec<String>,
    pub cancel: bool,
    pub consecutive_net_errors: u32,
    pub retry_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncTaskView {
    #[serde(flatten)]
    pub task: SyncTask,
    pub running: bool,
    pub queued: bool,
    pub phase: String,
    pub current: String,
    pub done: u64,
    pub total: u64,
    pub retry_at: Option<i64>,
}

pub fn app_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .map(|p| p.join("AppData").join("Roaming"))
        })
        .unwrap_or_else(|| PathBuf::from("."));

    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|p| p.join("Library").join("Application Support"))
        .unwrap_or_else(|| PathBuf::from("."));

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));

    base.join("SynologyDriveUI")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn timestamp_slug() -> String {
    let ms = now_ms();
    format!("{ms}")
}

#[derive(Clone)]
pub struct SyncManager {
    pub tasks: Arc<RwLock<Vec<SyncTask>>>,
    pub runtime: Arc<RwLock<HashMap<String, SyncRuntime>>>,
    pub config_file: PathBuf,
    pub backup_root: PathBuf,
    tx: mpsc::UnboundedSender<String>,
}

impl SyncManager {
    pub async fn init(session_mgr: SessionManager) -> Self {
        let data_dir = app_data_dir();
        let _ = tokio::fs::create_dir_all(&data_dir).await;
        let config_file = data_dir.join("sync-config.json");
        let backup_root = data_dir.join("sync-backup");

        let mut loaded: Vec<SyncTask> = match tokio::fs::read_to_string(&config_file).await {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(_) => {
                // Migrate from legacy Node project directory if present
                let legacy = PathBuf::from("sync-config.json");
                if let Ok(raw) = tokio::fs::read_to_string(&legacy).await {
                    serde_json::from_str(&raw).unwrap_or_default()
                } else {
                    Vec::new()
                }
            }
        };
        for t in &mut loaded {
            if !is_valid_mode(&t.mode) {
                t.mode = "up".to_string();
            }
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let mgr = Self {
            tasks: Arc::new(RwLock::new(loaded)),
            runtime: Arc::new(RwLock::new(HashMap::new())),
            config_file,
            backup_root,
            tx,
        };

        // Sequential worker loop (mirrors syncChain in server.mjs)
        let worker_mgr = mgr.clone();
        let worker_sess = session_mgr.clone();
        tokio::spawn(async move {
            while let Some(id) = rx.recv().await {
                worker_mgr.exec_sync(&worker_sess, &id).await;
            }
        });

        // Periodic scheduler every 20 seconds
        let sched_mgr = mgr.clone();
        let sched_sess = session_mgr;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(20));
            ticker.tick().await; // skip immediate tick at startup
            loop {
                ticker.tick().await;
                let logged_in = sched_sess
                    .session
                    .read()
                    .await
                    .as_ref()
                    .map(|s| !s.sid.is_empty())
                    .unwrap_or(false);
                if !logged_in {
                    continue;
                }
                let now = now_ms();
                let due_ids: Vec<String> = {
                    let tasks = sched_mgr.tasks.read().await;
                    let rt_map = sched_mgr.runtime.read().await;
                    tasks
                        .iter()
                        .filter(|t| {
                            if !t.enabled || t.interval_min == 0 {
                                return false;
                            }
                            if let Some(r) = rt_map.get(&t.id) {
                                if r.running || r.queued {
                                    return false;
                                }
                                if let Some(ra) = r.retry_at {
                                    return now >= ra;
                                }
                            }
                            t.last_run
                                .map(|lr| now - lr >= (t.interval_min as i64) * 60_000)
                                .unwrap_or(true)
                        })
                        .map(|t| t.id.clone())
                        .collect()
                };
                for id in due_ids {
                    sched_mgr.queue_sync(&id).await;
                }
            }
        });

        mgr
    }

    pub async fn save(&self) {
        let tasks = self.tasks.read().await;
        if let Ok(json) = serde_json::to_string_pretty(&*tasks) {
            let _ = tokio::fs::write(&self.config_file, json).await;
        }
    }

    pub async fn views(&self) -> Vec<SyncTaskView> {
        let tasks = self.tasks.read().await;
        let rt_map = self.runtime.read().await;
        tasks
            .iter()
            .map(|t| {
                let r = rt_map.get(&t.id).cloned().unwrap_or_default();
                SyncTaskView {
                    task: t.clone(),
                    running: r.running,
                    queued: r.queued,
                    phase: r.phase,
                    current: r.current,
                    done: r.done,
                    total: r.total,
                    retry_at: r.retry_at,
                }
            })
            .collect()
    }

    pub async fn has_retry_pending(&self) -> bool {
        self.runtime
            .read()
            .await
            .values()
            .any(|r| r.retry_at.is_some())
    }

    pub async fn get_log(&self, id: &str) -> Vec<String> {
        self.runtime
            .read()
            .await
            .get(id)
            .map(|r| r.log.clone())
            .unwrap_or_default()
    }

    pub async fn is_any_running(&self) -> bool {
        self.runtime
            .read()
            .await
            .values()
            .any(|r| r.running || r.queued)
    }

    pub async fn queue_sync(&self, id: &str) -> bool {
        let mut rt = self.runtime.write().await;
        let entry = rt.entry(id.to_string()).or_default();
        if entry.running || entry.queued {
            return false;
        }
        entry.queued = true;
        entry.retry_at = None;
        drop(rt);
        let _ = self.tx.send(id.to_string());
        true
    }

    pub async fn stop_sync(&self, id: &str) {
        let mut rt = self.runtime.write().await;
        let entry = rt.entry(id.to_string()).or_default();
        entry.cancel = true;
        entry.retry_at = None;
        entry.consecutive_net_errors = 0;
    }

    async fn is_cancelled(&self, id: &str) -> bool {
        self.runtime
            .read()
            .await
            .get(id)
            .map(|r| r.cancel)
            .unwrap_or(false)
    }

    async fn set_progress(&self, id: &str, phase: Option<String>, current: Option<String>, done: Option<u64>, total: Option<u64>) {
        let mut rt = self.runtime.write().await;
        let entry = rt.entry(id.to_string()).or_default();
        if let Some(p) = phase {
            entry.phase = p;
        }
        if let Some(c) = current {
            entry.current = c;
        }
        if let Some(d) = done {
            entry.done = d;
        }
        if let Some(t) = total {
            entry.total = t;
        }
    }

    async fn push_log(&self, id: &str, line: String) {
        let mut rt = self.runtime.write().await;
        let entry = rt.entry(id.to_string()).or_default();
        entry.log.push(line);
        if entry.log.len() > 200 {
            entry.log.remove(0);
        }
    }

    async fn run_cancellable<F, T>(&self, id: &str, fut: F) -> Result<T, SynoError>
    where
        F: std::future::Future<Output = Result<T, SynoError>>,
    {
        tokio::pin!(fut);
        let mut ticker = tokio::time::interval(Duration::from_millis(300));
        ticker.tick().await;
        loop {
            tokio::select! {
                res = &mut fut => return res,
                _ = ticker.tick() => {
                    if self.is_cancelled(id).await {
                        return Err(SynoError::network("Cancelled"));
                    }
                }
            }
        }
    }

    async fn exec_sync(&self, session_mgr: &SessionManager, id: &str) {
        let task_opt = self
            .tasks
            .read()
            .await
            .iter()
            .find(|t| t.id == id)
            .cloned();

        {
            let mut rt = self.runtime.write().await;
            let entry = rt.entry(id.to_string()).or_default();
            entry.queued = false;
            entry.retry_at = None;
            if task_opt.is_none() {
                return;
            }
            entry.running = true;
            entry.cancel = false;
            entry.phase = "Запуск…".to_string();
            entry.current.clear();
            entry.done = 0;
            entry.total = 0;
            entry.log.clear();
        }

        let Some(task) = task_opt else {
            return;
        };
        crate::synology::log_diag(&format!("sync start id={} name={}", task.id, task.name));
        session_mgr.prefer_lan_if_needed().await;
        let backup_dir = self.backup_root.join(id).join(timestamp_slug());

        let result = self
            .run_sync_task(session_mgr, &task, &backup_dir)
            .await;

        let mut schedule_retry = false;
        let last_result = match result {
            Ok((res, had_net_err)) => {
                crate::synology::log_diag(&format!(
                    "sync done id={} ok={} up={} down={} same={} conflicts={} errors={}",
                    task.id, res.ok, res.up, res.down, res.same, res.conflicts, res.errors
                ));
                if had_net_err && task.enabled && task.interval_min > 0 {
                    schedule_retry = true;
                }
                res
            }
            Err(e) => {
                let cancelled = e.message == "Cancelled";
                let retryable = !cancelled && !e.is_fatal_auth() && e.is_network_retryable();
                let msg = if cancelled {
                    "Остановлено".to_string()
                } else {
                    crate::synology::redact_sid(&e.message)
                };
                crate::synology::log_diag(&format!("sync failed id={} err={msg}", task.id));
                self.push_log(id, msg.clone()).await;
                if retryable && task.enabled && task.interval_min > 0 {
                    schedule_retry = true;
                }
                SyncResult {
                    ok: false,
                    up: 0,
                    down: 0,
                    same: 0,
                    conflicts: 0,
                    errors: 1,
                    bytes: 0,
                    message: msg,
                }
            }
        };

        let retry_delay_sec = {
            let mut rt = self.runtime.write().await;
            let entry = rt.entry(id.to_string()).or_default();
            entry.running = false;
            entry.phase.clear();
            entry.current.clear();
            if schedule_retry {
                entry.consecutive_net_errors = entry.consecutive_net_errors.saturating_add(1);
                if let Some(delay_ms) =
                    compute_retry_delay_ms(entry.consecutive_net_errors, task.interval_min)
                {
                    entry.retry_at = Some(now_ms() + delay_ms);
                    Some(delay_ms / 1000)
                } else {
                    entry.retry_at = None;
                    None
                }
            } else {
                entry.consecutive_net_errors = 0;
                entry.retry_at = None;
                None
            }
        };

        if let Some(sec) = retry_delay_sec {
            self.push_log(
                id,
                format!("Автоповтор синхронизации через {sec} сек"),
            )
            .await;
        }

        {
            let mut tasks = self.tasks.write().await;
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                t.last_result = Some(last_result);
                t.last_run = Some(now_ms());
            }
        }
        self.save().await;
    }

    async fn run_sync_task(
        &self,
        session_mgr: &SessionManager,
        task: &SyncTask,
        backup_dir: &Path,
    ) -> Result<(SyncResult, bool), SynoError> {
        let root = PathBuf::from(&task.local);
        let remote_root = task.remote.trim_end_matches('/').to_string();

        let root_meta = tokio::fs::metadata(&root).await.ok();
        if !root_meta.map(|m| m.is_dir()).unwrap_or(false) {
            return Err(SynoError::http(
                400,
                format!("Локальная папка не найдена: {}", root.display()),
            ));
        }

        self.set_progress(&task.id, Some("Сканирую локальную папку…".into()), None, None, None)
            .await;
        let local = self.scan_local(&task.id, &root).await?;

        self.set_progress(&task.id, Some("Сканирую папку на NAS…".into()), None, None, None)
            .await;
        let remote = match self
            .run_cancellable(&task.id, self.scan_remote(&task.id, session_mgr, &remote_root))
            .await
        {
            Ok(map) => map,
            Err(e) if e.syno_code == Some(408) && task.mode != "down" => HashMap::new(),
            Err(e) => return Err(e),
        };

        let mut all_keys: HashSet<String> = local.keys().cloned().collect();
        all_keys.extend(remote.keys().cloned());

        struct PlanItem {
            rel: String,
            dir: Decision,
            size: u64,
            local_meta: Option<FileMeta>,
            remote_meta: Option<FileMeta>,
        }

        let mut stats = SyncResult {
            ok: true,
            up: 0,
            down: 0,
            same: 0,
            conflicts: 0,
            errors: 0,
            bytes: 0,
            message: String::new(),
        };

        let mut plan_map: BTreeMap<String, PlanItem> = BTreeMap::new();
        for rel in all_keys {
            let l = local.get(&rel).copied();
            let r = remote.get(&rel).copied();
            match decide(&task.mode, l, r) {
                Some(Decision::Conflict) => {
                    stats.conflicts += 1;
                    self.push_log(
                        &task.id,
                        format!("Конфликт (одинаковое время, разный размер) — пропущен: {rel}"),
                    )
                    .await;
                }
                Some(dir) => {
                    let size = match dir {
                        Decision::Up => l.map(|x| x.size).unwrap_or(0),
                        Decision::Down => r.map(|x| x.size).unwrap_or(0),
                        Decision::Conflict => 0,
                    };
                    plan_map.insert(
                        rel.clone(),
                        PlanItem {
                            rel,
                            dir,
                            size,
                            local_meta: l,
                            remote_meta: r,
                        },
                    );
                }
                None => {
                    stats.same += 1;
                }
            }
        }

        let plan: Vec<PlanItem> = plan_map.into_values().collect();
        let total = plan.len() as u64;
        let phase = if total > 0 {
            "Синхронизирую…".to_string()
        } else {
            "Всё актуально".to_string()
        };
        self.set_progress(&task.id, Some(phase), None, Some(0), Some(total))
            .await;

        let mut done: u64 = 0;
        let mut had_net_err = false;
        let mut consecutive_net_errs: u32 = 0;
        for item in plan {
            if self.is_cancelled(&task.id).await {
                return Err(SynoError::network("Cancelled"));
            }

            let mut local_path = root.clone();
            for part in item.rel.split('/') {
                local_path.push(part);
            }
            let remote_path = format!("{remote_root}/{}", item.rel);
            let arrow = if item.dir == Decision::Up { "⬆" } else { "⬇" };
            self.set_progress(
                &task.id,
                None,
                Some(format!("{arrow} {}", item.rel)),
                Some(done),
                Some(total),
            )
            .await;

            let step_fut = async {
                if item.dir == Decision::Up {
                    let mtime_ms = item.local_meta.map(|m| m.mtime * 1000);
                    let remote_dir = match remote_path.rsplit_once('/') {
                        Some((parent, _)) if !parent.is_empty() => parent.to_string(),
                        _ => "/".to_string(),
                    };
                    let lp = local_path.clone();
                    session_mgr
                        .with_client(|c| {
                            let lp = lp.clone();
                            let rd = remote_dir.clone();
                            async move { c.upload_file(&lp, &rd, mtime_ms).await.map(|_| ()) }
                        })
                        .await
                } else {
                    self.download_sync_file(
                        session_mgr,
                        &remote_path,
                        &local_path,
                        item.remote_meta.unwrap(),
                        item.local_meta.is_some(),
                        backup_dir,
                        &item.rel,
                    )
                    .await
                }
            };
            let step_res = self.run_cancellable(&task.id, step_fut).await;

            match step_res {
                Ok(()) => {
                    consecutive_net_errs = 0;
                    if item.dir == Decision::Up {
                        stats.up += 1;
                    } else {
                        stats.down += 1;
                    }
                    stats.bytes += item.size;
                }
                Err(e) => {
                    if e.message == "Cancelled" {
                        return Err(e);
                    }
                    stats.errors += 1;
                    let clean_msg = crate::synology::redact_sid(&e.message);
                    self.push_log(&task.id, format!("Ошибка {}: {clean_msg}", item.rel))
                        .await;
                    if e.is_fatal_auth() {
                        return Err(e);
                    }
                    if e.is_network_retryable() {
                        had_net_err = true;
                        consecutive_net_errs += 1;
                        if consecutive_net_errs >= 3 {
                            self.push_log(
                                &task.id,
                                "Связь с NAS потеряна — синхронизация приостановлена до автоповтора"
                                    .to_string(),
                            )
                            .await;
                            return Err(e);
                        }
                    } else {
                        consecutive_net_errs = 0;
                    }
                }
            }
            done += 1;
        }

        self.set_progress(&task.id, None, Some(String::new()), Some(done), Some(total))
            .await;
        stats.ok = stats.errors == 0;
        Ok((stats, had_net_err))
    }

    async fn download_sync_file(
        &self,
        session_mgr: &SessionManager,
        remote_path: &str,
        local_path: &Path,
        remote_meta: FileMeta,
        had_local: bool,
        backup_dir: &Path,
        rel: &str,
    ) -> Result<(), SynoError> {
        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| SynoError::http(500, format!("mkdir failed: {e}")))?;
        }
        let tmp = PathBuf::from(format!("{}.syno-part", local_path.display()));
        let res = session_mgr
            .with_client(|c| {
                let rp = remote_path.to_string();
                let tp = tmp.clone();
                async move { c.download_file(&rp, &tp).await }
            })
            .await;
        if let Err(e) = res {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }

        let got = tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(0);
        if got != remote_meta.size {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(SynoError::network(format!(
                "неполная загрузка ({got} из {} байт)",
                remote_meta.size
            )));
        }

        if had_local {
            let mut bk = backup_dir.to_path_buf();
            for part in rel.split('/') {
                bk.push(part);
            }
            if let Some(p) = bk.parent() {
                let _ = tokio::fs::create_dir_all(p).await;
            }
            if let Err(e) = tokio::fs::copy(local_path, &bk).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(SynoError::http(500, format!("Backup failed: {e}")));
            }
        }

        if let Err(e) = tokio::fs::rename(&tmp, local_path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(SynoError::http(500, format!("Rename failed: {e}")));
        }

        if remote_meta.mtime > 0 {
            let lp = local_path.to_path_buf();
            let secs = remote_meta.mtime as u64;
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&lp) {
                    let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(secs));
                }
            })
            .await;
        }
        Ok(())
    }

    async fn scan_local(&self, id: &str, root: &Path) -> Result<HashMap<String, FileMeta>, SynoError> {
        let mut out = HashMap::new();
        let mut queue: VecDeque<(PathBuf, String)> = VecDeque::new();
        queue.push_back((root.to_path_buf(), String::new()));

        while let Some((dir, rel)) = queue.pop_front() {
            if self.is_cancelled(id).await {
                return Err(SynoError::network("Cancelled"));
            }
            let mut rd = match tokio::fs::read_dir(&dir).await {
                Ok(r) => r,
                Err(e) => {
                    if rel.is_empty() {
                        return Err(SynoError::http(500, format!("Read dir failed: {e}")));
                    }
                    continue;
                }
            };
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if is_ignored(&name) {
                    continue;
                }
                let Ok(ft) = entry.file_type().await else {
                    continue;
                };
                let full = entry.path();
                let r = if rel.is_empty() {
                    name
                } else {
                    format!("{rel}/{name}")
                };
                if ft.is_dir() {
                    queue.push_back((full, r));
                } else if ft.is_file() {
                    if let Ok(st) = tokio::fs::metadata(&full).await {
                        let mtime = st
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        out.insert(
                            r,
                            FileMeta {
                                size: st.len(),
                                mtime,
                            },
                        );
                    }
                }
            }
        }
        Ok(out)
    }

    async fn scan_remote(
        &self,
        id: &str,
        session_mgr: &SessionManager,
        root: &str,
    ) -> Result<HashMap<String, FileMeta>, SynoError> {
        let mut out = HashMap::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(String::new());

        while let Some(rel) = queue.pop_front() {
            if self.is_cancelled(id).await {
                return Err(SynoError::network("Cancelled"));
            }
            let dir = if rel.is_empty() {
                root.to_string()
            } else {
                format!("{root}/{rel}")
            };
            let mut offset: u64 = 0;
            loop {
                let page = session_mgr
                    .with_client(|mut c| {
                        let d = dir.clone();
                        async move { c.list_dir(&d, offset, 1000).await }
                    })
                    .await?;
                let files = page
                    .get("files")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let count = files.len() as u64;
                let total = page
                    .get("total")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(count);
                for f in files {
                    let nf = norm_file(&f);
                    if is_ignored(&nf.name) {
                        continue;
                    }
                    let r = if rel.is_empty() {
                        nf.name
                    } else {
                        format!("{rel}/{}", nf.name)
                    };
                    if nf.isdir {
                        queue.push_back(r);
                    } else {
                        out.insert(
                            r,
                            FileMeta {
                                size: nf.size.unwrap_or(0),
                                mtime: nf.mtime.unwrap_or(0),
                            },
                        );
                    }
                }
                offset += count;
                if count == 0 || offset >= total {
                    break;
                }
            }
            self.set_progress(
                id,
                Some(format!("Сканирую папку на NAS… ({})", out.len())),
                None,
                None,
                None,
            )
            .await;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_ignored() {
        assert!(is_ignored("Thumbs.db"));
        assert!(is_ignored("desktop.ini"));
        assert!(is_ignored(".DS_Store"));
        assert!(is_ignored("._101_PITER_OSN_ZASTAVKA.mov"));
        assert!(is_ignored("._GENSTUFF.c4d"));
        assert!(is_ignored(".AppleDouble"));
        assert!(is_ignored("__MACOSX"));
        assert!(is_ignored("~$report.docx"));
        assert!(is_ignored("file.txt.syno-part"));
        assert!(is_ignored("@eaDir"));
        assert!(!is_ignored("report.pdf"));
        assert!(!is_ignored(".gitignore"));
    }

    #[test]
    fn test_compute_retry_delay_ms() {
        assert_eq!(compute_retry_delay_ms(1, 0), None);
        assert_eq!(compute_retry_delay_ms(0, 10), None);
        assert_eq!(compute_retry_delay_ms(1, 10), Some(30_000));
        assert_eq!(compute_retry_delay_ms(2, 10), Some(60_000));
        assert_eq!(compute_retry_delay_ms(3, 10), Some(120_000));
        assert_eq!(compute_retry_delay_ms(4, 10), Some(240_000));
        assert_eq!(compute_retry_delay_ms(5, 10), Some(480_000));
        assert_eq!(compute_retry_delay_ms(6, 10), Some(600_000));
        assert_eq!(compute_retry_delay_ms(3, 1), Some(60_000));
    }

    #[test]
    fn test_decide_modes() {
        let l = Some(FileMeta { size: 10, mtime: 100 });
        let r = Some(FileMeta { size: 10, mtime: 101 });
        assert_eq!(decide("both", l, r), None);
        assert_eq!(decide("up", l, None), Some(Decision::Up));
        assert_eq!(decide("down", l, None), None);
        assert_eq!(decide("down", None, r), Some(Decision::Down));
        assert_eq!(decide("up", None, r), None);

        let r_newer = Some(FileMeta { size: 20, mtime: 200 });
        assert_eq!(decide("both", l, r_newer), Some(Decision::Down));
        assert_eq!(decide("up", l, r_newer), Some(Decision::Up));

        let r_conflict = Some(FileMeta { size: 20, mtime: 100 });
        assert_eq!(decide("both", l, r_conflict), Some(Decision::Conflict));
    }
}
