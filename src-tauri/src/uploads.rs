use crate::synology::{log_diag, SessionManager, SynoError};
use serde::Serialize;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Mutex, RwLock};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn is_upload_junk(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "thumbs.db" | "desktop.ini" | ".ds_store" | ".appledouble" | "__macosx"
    ) || lower.starts_with("._")
}

#[derive(Debug, Clone)]
enum UploadEntry {
    Dir {
        remote_parent: String,
        name: String,
    },
    File {
        local_path: PathBuf,
        remote_dir: String,
        name: String,
        size: u64,
    },
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadStatus {
    pub running: bool,
    pub cancelled: bool,
    pub target_dir: String,
    pub total_files: usize,
    pub done_files: usize,
    pub total_folders: usize,
    pub done_folders: usize,
    pub total_bytes: u64,
    pub uploaded_bytes: u64,
    pub current: String,
    pub errors: usize,
    pub last_error: Option<String>,
    pub finished_at_ms: i64,
}

#[derive(Clone)]
pub struct UploadManager {
    session_mgr: SessionManager,
    status: Arc<RwLock<UploadStatus>>,
    queue: Arc<Mutex<VecDeque<UploadEntry>>>,
    worker_running: Arc<Mutex<bool>>,
    cancel_tx: Arc<RwLock<Option<watch::Sender<bool>>>>,
}

impl UploadManager {
    pub fn new(session_mgr: SessionManager) -> Self {
        Self {
            session_mgr,
            status: Arc::new(RwLock::new(UploadStatus::default())),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            worker_running: Arc::new(Mutex::new(false)),
            cancel_tx: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn status(&self) -> UploadStatus {
        self.status.read().await.clone()
    }

    pub async fn cancel(&self) {
        if let Some(tx) = self.cancel_tx.read().await.as_ref() {
            let _ = tx.send(true);
        }
        self.queue.lock().await.clear();
        let mut st = self.status.write().await;
        if st.running {
            st.cancelled = true;
        }
    }

    pub async fn enqueue_paths(
        &self,
        target_dir: String,
        raw_paths: Vec<String>,
    ) -> Result<UploadStatus, String> {
        let dir = target_dir.trim().trim_end_matches('/').to_string();
        if !dir.starts_with('/') || dir.len() < 2 {
            return Err("Откройте папку на NAS, чтобы загрузить файлы".to_string());
        }
        if raw_paths.is_empty() {
            return Err("Не выбраны файлы для загрузки".to_string());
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

        let local_paths: Vec<PathBuf> = raw_paths
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();

        let entries = tokio::task::spawn_blocking(move || collect_entries(&dir, &local_paths))
            .await
            .map_err(|e| format!("Ошибка чтения файлов: {e}"))??;

        if entries.is_empty() {
            return Err("В выбранных элементах нет файлов или папок для загрузки".to_string());
        }

        let mut add_files = 0usize;
        let mut add_folders = 0usize;
        let mut add_bytes = 0u64;
        for e in &entries {
            match e {
                UploadEntry::Dir { .. } => add_folders += 1,
                UploadEntry::File { size, .. } => {
                    add_files += 1;
                    add_bytes += *size;
                }
            }
        }

        {
            let mut q = self.queue.lock().await;
            for e in entries {
                q.push_back(e);
            }
        }

        let mut should_spawn = false;
        {
            let mut running = self.worker_running.lock().await;
            let mut st = self.status.write().await;
            if !*running {
                *st = UploadStatus {
                    running: true,
                    cancelled: false,
                    target_dir: target_dir.trim().trim_end_matches('/').to_string(),
                    total_files: add_files,
                    done_files: 0,
                    total_folders: add_folders,
                    done_folders: 0,
                    total_bytes: add_bytes,
                    uploaded_bytes: 0,
                    current: String::new(),
                    errors: 0,
                    last_error: None,
                    finished_at_ms: 0,
                };
                *running = true;
                should_spawn = true;
            } else {
                st.target_dir = target_dir.trim().trim_end_matches('/').to_string();
                st.total_files += add_files;
                st.total_folders += add_folders;
                st.total_bytes += add_bytes;
                st.cancelled = false;
            }
        }

        if should_spawn {
            let (tx, rx) = watch::channel(false);
            *self.cancel_tx.write().await = Some(tx);
            let mgr = self.clone();
            tokio::spawn(async move {
                mgr.run_worker(rx).await;
            });
        }

        Ok(self.status().await)
    }

    async fn run_worker(&self, mut cancel_rx: watch::Receiver<bool>) {
        loop {
            if *cancel_rx.borrow() {
                self.queue.lock().await.clear();
                break;
            }

            let next_entry = self.queue.lock().await.pop_front();
            let Some(entry) = next_entry else {
                break;
            };

            match entry {
                UploadEntry::Dir {
                    remote_parent,
                    name,
                } => {
                    let remote_full = format!("{remote_parent}/{name}");
                    {
                        let mut st = self.status.write().await;
                        st.current = format!("📁 {name}");
                    }
                    let res = tokio::select! {
                        r = self.ensure_remote_dir(&remote_parent, &name) => Some(r),
                        _ = wait_cancelled(&mut cancel_rx) => None,
                    };
                    match res {
                        None => {
                            self.queue.lock().await.clear();
                            break;
                        }
                        Some(Ok(())) => {
                            let mut st = self.status.write().await;
                            st.done_folders += 1;
                        }
                        Some(Err(e)) => {
                            log_diag(&format!("upload mkdir err path={remote_full} err={}", e.message));
                            let mut st = self.status.write().await;
                            st.errors += 1;
                            st.last_error = Some(e.message);
                        }
                    }
                }
                UploadEntry::File {
                    local_path,
                    remote_dir,
                    name,
                    size,
                } => {
                    {
                        let mut st = self.status.write().await;
                        st.current = name.clone();
                    }
                    let mtime_ms = tokio::fs::metadata(&local_path)
                        .await
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64);

                    let res = tokio::select! {
                        r = self.session_mgr.with_client(|c| {
                            let lp = local_path.clone();
                            let rd = remote_dir.clone();
                            async move { c.upload_file(&lp, &rd, mtime_ms).await.map(|_| ()) }
                        }) => Some(r),
                        _ = wait_cancelled(&mut cancel_rx) => None,
                    };

                    match res {
                        None => {
                            self.queue.lock().await.clear();
                            break;
                        }
                        Some(Ok(())) => {
                            let mut st = self.status.write().await;
                            st.done_files += 1;
                            st.uploaded_bytes += size;
                        }
                        Some(Err(e)) => {
                            log_diag(&format!(
                                "upload file err local={} remote={remote_dir} err={}",
                                local_path.display(),
                                e.message
                            ));
                            let mut st = self.status.write().await;
                            st.errors += 1;
                            st.last_error = Some(format!("{name}: {}", e.message));
                        }
                    }
                }
            }
        }

        {
            let mut running = self.worker_running.lock().await;
            *running = false;
            *self.cancel_tx.write().await = None;
            let mut st = self.status.write().await;
            st.running = false;
            st.current.clear();
            st.finished_at_ms = now_ms();
        }
    }

    async fn ensure_remote_dir(&self, parent: &str, name: &str) -> Result<(), SynoError> {
        let p = parent.to_string();
        let n = name.to_string();
        let res = self
            .session_mgr
            .with_client(|mut c| {
                let p = p.clone();
                let n = n.clone();
                async move { c.create_folder(&p, &n, false).await.map(|_| ()) }
            })
            .await;

        match res {
            Ok(()) => Ok(()),
            Err(e) if matches!(e.syno_code, Some(409 | 414)) => Ok(()),
            Err(e) if e.syno_code == Some(1100) => {
                // Verify whether the folder already exists on NAS
                let full = format!("{parent}/{name}");
                let exists = self
                    .session_mgr
                    .with_client(|mut c| {
                        let full = full.clone();
                        async move { c.list_dir(&full, 0, 1).await.map(|_| ()) }
                    })
                    .await
                    .is_ok();
                if exists {
                    Ok(())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }
}

fn collect_entries(target_dir: &str, paths: &[PathBuf]) -> Result<Vec<UploadEntry>, String> {
    let mut out = Vec::new();
    for p in paths {
        let meta = match std::fs::metadata(p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let Some(name) = p.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        if name.is_empty() || is_upload_junk(&name) {
            continue;
        }
        if meta.is_file() {
            out.push(UploadEntry::File {
                local_path: p.clone(),
                remote_dir: target_dir.to_string(),
                name,
                size: meta.len(),
            });
        } else if meta.is_dir() {
            out.push(UploadEntry::Dir {
                remote_parent: target_dir.to_string(),
                name: name.clone(),
            });
            let next_remote = format!("{target_dir}/{name}");
            walk_dir_recursive(p, &next_remote, &mut out)?;
        }
    }
    Ok(out)
}

fn walk_dir_recursive(
    local_dir: &Path,
    remote_dir: &str,
    out: &mut Vec<UploadEntry>,
) -> Result<(), String> {
    let rd = std::fs::read_dir(local_dir)
        .map_err(|e| format!("Не удалось прочитать папку {}: {e}", local_dir.display()))?;
    let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    children.sort();

    for child in children {
        let Ok(meta) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = child.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        if name.is_empty() || is_upload_junk(&name) {
            continue;
        }
        if meta.is_file() {
            out.push(UploadEntry::File {
                local_path: child,
                remote_dir: remote_dir.to_string(),
                name,
                size: meta.len(),
            });
        } else if meta.is_dir() {
            out.push(UploadEntry::Dir {
                remote_parent: remote_dir.to_string(),
                name: name.clone(),
            });
            let sub_remote = format!("{remote_dir}/{name}");
            walk_dir_recursive(&child, &sub_remote, out)?;
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synology::{HttpClients, SessionData};
    use std::sync::Mutex as StdMutex;

    #[test]
    fn test_collect_entries_recursive_and_junk_filter() {
        let base = std::env::temp_dir().join(format!("nas-up-walk-{}", uuid::Uuid::new_v4().simple()));
        let sub = base.join("Docs");
        let empty_sub = sub.join("EmptyFolder");
        std::fs::create_dir_all(&empty_sub).unwrap();
        std::fs::write(base.join("root.txt"), b"hello").unwrap();
        std::fs::write(sub.join("note.md"), b"world123").unwrap();
        std::fs::write(sub.join("Thumbs.db"), b"junk").unwrap();
        std::fs::write(sub.join(".DS_Store"), b"junk").unwrap();

        let entries = collect_entries(
            "/home",
            &[base.join("root.txt"), sub.clone()],
        )
        .unwrap();

        let dirs: Vec<String> = entries
            .iter()
            .filter_map(|e| match e {
                UploadEntry::Dir { remote_parent, name } => Some(format!("{remote_parent}/{name}")),
                _ => None,
            })
            .collect();
        let files: Vec<(String, String)> = entries
            .iter()
            .filter_map(|e| match e {
                UploadEntry::File { remote_dir, name, .. } => Some((remote_dir.clone(), name.clone())),
                _ => None,
            })
            .collect();

        assert_eq!(dirs, vec!["/home/Docs", "/home/Docs/EmptyFolder"]);
        assert_eq!(
            files,
            vec![
                ("/home".to_string(), "root.txt".to_string()),
                ("/home/Docs".to_string(), "note.md".to_string()),
            ]
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn test_upload_manager_e2e_folder_and_files() {
        use axum::{
            body::Bytes,
            extract::Query,
            routing::{get, post},
            Json, Router,
        };
        use serde_json::json;

        let created_dirs = Arc::new(StdMutex::new(Vec::<String>::new()));
        let uploaded_files = Arc::new(StdMutex::new(Vec::<(String, usize)>::new()));

        let cd_clone = created_dirs.clone();
        let uf_clone = uploaded_files.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let app = Router::new()
            .route(
                "/webapi/query.cgi",
                get(|| async {
                    Json(json!({
                        "success": true,
                        "data": {
                            "SYNO.FileStation.CreateFolder": { "path": "entry.cgi", "maxVersion": 2 },
                            "SYNO.FileStation.Upload": { "path": "entry.cgi", "maxVersion": 2 },
                            "SYNO.FileStation.List": { "path": "entry.cgi", "maxVersion": 2 }
                        }
                    }))
                }),
            )
            .route(
                "/webapi/entry.cgi",
                post(move |Query(q): Query<std::collections::HashMap<String, String>>, body: Bytes| {
                    let cd = cd_clone.clone();
                    let uf = uf_clone.clone();
                    async move {
                        let body_str = String::from_utf8_lossy(&body).to_string();
                        if q.get("api").map(String::as_str) == Some("SYNO.FileStation.Upload")
                            || body_str.contains("SYNO.FileStation.Upload")
                        {
                            uf.lock().unwrap().push((
                                q.get("path").cloned().unwrap_or_else(|| "multipart".into()),
                                body.len(),
                            ));
                            return Json(json!({ "success": true, "data": { "blSkip": false } }));
                        }
                        if body_str.contains("SYNO.FileStation.CreateFolder") {
                            cd.lock().unwrap().push(body_str);
                            return Json(json!({
                                "success": true,
                                "data": { "folders": [{ "name": "MyFolder", "path": "/home/MyFolder" }] }
                            }));
                        }
                        Json(json!({ "success": true, "data": {} }))
                    }
                }),
            );

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = std::env::temp_dir().join(format!("nas-up-e2e-{}", uuid::Uuid::new_v4().simple()));
        let folder = base.join("MyFolder");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), b"abc").unwrap();
        std::fs::write(base.join("single.txt"), b"12345").unwrap();

        let clients = HttpClients::new().unwrap();
        let sess_mgr = SessionManager {
            clients,
            session: Arc::new(RwLock::new(Some(SessionData {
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

        let mgr = UploadManager::new(sess_mgr);
        mgr.enqueue_paths(
            "/home".into(),
            vec![
                folder.to_string_lossy().to_string(),
                base.join("single.txt").to_string_lossy().to_string(),
            ],
        )
        .await
        .unwrap();

        for _ in 0..50 {
            let st = mgr.status().await;
            if !st.running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }

        let st = mgr.status().await;
        assert!(!st.running);
        assert_eq!(st.errors, 0, "unexpected error: {:?}", st.last_error);
        assert_eq!(st.total_folders, 1);
        assert_eq!(st.done_folders, 1);
        assert_eq!(st.total_files, 2);
        assert_eq!(st.done_files, 2);
        assert_eq!(st.uploaded_bytes, 8);
        assert_eq!(created_dirs.lock().unwrap().len(), 1);
        assert_eq!(uploaded_files.lock().unwrap().len(), 2);

        srv.abort();
        let _ = std::fs::remove_dir_all(&base);
    }
}
