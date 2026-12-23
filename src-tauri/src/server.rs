use crate::autostart;
use crate::downloads::DownloadManager;
use crate::sync::{is_valid_mode, SyncManager, SyncTask};
use crate::synology::{
    norm_file, remove_session_file, resolve_quick_connect, save_session_file, FileEntry,
    SessionData, SessionManager, SynoError, SynologyClient,
};
use crate::updater::UpdateManager;
use crate::uploads::UploadManager;
use axum::{
    body::Body,
    extract::{Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

const INDEX_HTML: &str = include_str!("../../public/index.html");

#[derive(Clone)]
pub struct AppState {
    pub session_mgr: SessionManager,
    pub sync_mgr: SyncManager,
    pub download_mgr: DownloadManager,
    pub upload_mgr: UploadManager,
    pub update_mgr: UpdateManager,
    pub app_handle: tauri::AppHandle,
    pub on_autostart_changed: Arc<dyn Fn(bool) + Send + Sync>,
}

struct ApiErr {
    status: StatusCode,
    message: String,
}

impl ApiErr {
    fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self {
            status,
            message: msg.into(),
        }
    }
}

impl From<SynoError> for ApiErr {
    fn from(e: SynoError) -> Self {
        let status = e
            .status
            .and_then(|s| StatusCode::from_u16(s).ok())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self {
            status,
            message: e.message,
        }
    }
}

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (
            self.status,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "error": self.message })),
        )
            .into_response()
    }
}

fn json_no_store(val: Value) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(val),
    )
        .into_response()
}

async fn security_guard(req: Request, next: Next) -> Result<Response, ApiErr> {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let host_name = host.split(':').next().unwrap_or("");
    if host_name != "127.0.0.1" && host_name != "localhost" {
        return Err(ApiErr::new(StatusCode::FORBIDDEN, "Forbidden host"));
    }

    if req.uri().path().starts_with("/api/") {
        if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            let ok_origin = reqwest::Url::parse(origin)
                .ok()
                .and_then(|u| {
                    let oh = u.host_str()?;
                    let op = u.port_or_known_default();
                    let hp = host.split(':').nth(1).and_then(|s| s.parse::<u16>().ok());
                    Some((oh == "127.0.0.1" || oh == "localhost") && op == hp)
                })
                .unwrap_or(false);
            if !ok_origin {
                return Err(ApiErr::new(
                    StatusCode::FORBIDDEN,
                    "Cross-origin request blocked",
                ));
            }
        }
        if req.method() == Method::POST {
            let hdr = req
                .headers()
                .get("x-requested-with")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if hdr != "ui" {
                return Err(ApiErr::new(StatusCode::FORBIDDEN, "Missing header"));
            }
        }
    }

    Ok(next.run(req).await)
}

async fn serve_index() -> impl IntoResponse {
    Html(INDEX_HTML)
}

async fn api_status(State(st): State<AppState>) -> Response {
    let guard = st.session_mgr.session.read().await;
    if let Some(s) = guard.as_ref().filter(|s| !s.sid.is_empty()) {
        json_no_store(json!({
            "loggedIn": true,
            "user": s.user,
            "qcId": s.qc_id.as_deref().unwrap_or(""),
            "route": s.route,
        }))
    } else {
        json_no_store(json!({
            "loggedIn": false,
            "qcId": guard.as_ref().and_then(|s| s.qc_id.as_deref()).unwrap_or(""),
            "user": guard.as_ref().map(|s| s.user.as_str()).unwrap_or(""),
        }))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginBody {
    qc_id: Option<String>,
    user: Option<String>,
    pass: Option<String>,
    otp: Option<String>,
}

fn normalize_qc_id(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let s = s.split('/').next().unwrap_or(s);
    s.strip_suffix(".quickconnect.to")
        .or_else(|| s.strip_suffix(".QuickConnect.to"))
        .unwrap_or(s)
        .trim()
        .to_string()
}

async fn api_login(
    State(st): State<AppState>,
    Json(body): Json<LoginBody>,
) -> Result<Response, ApiErr> {
    let qc_id = normalize_qc_id(body.qc_id.as_deref().unwrap_or(""));
    let user = body.user.unwrap_or_default().trim().to_string();
    let pass = body.pass.unwrap_or_default();
    if qc_id.is_empty() || user.is_empty() || pass.is_empty() {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "QuickConnect ID, user and password are required",
        ));
    }
    crate::synology::log_diag(&format!("login start qcId={qc_id} user={user}"));
    let route = resolve_quick_connect(&st.session_mgr.clients, &qc_id).await.map_err(|e| {
        crate::synology::log_diag(&format!("resolve_quick_connect failed: {}", e.message));
        e
    })?;
    crate::synology::log_diag(&format!("resolved route={} base_url={}", route.route, route.base_url));
    let mut client = SynologyClient::new(st.session_mgr.clients.clone(), &route.base_url);
    let otp = body.otp.as_deref().filter(|s| !s.is_empty());
    if let Err(e) = client.login(&user, &pass, otp).await {
        crate::synology::log_diag(&format!("client.login err: {}", e.message));
        if matches!(e.syno_code, Some(403 | 406)) {
            return Ok(json_no_store(json!({ "needOtp": true })));
        }
        return Err(ApiErr::new(StatusCode::UNAUTHORIZED, e.message));
    }
    crate::synology::log_diag(&format!(
        "login ok sid_len={} has_token={} has_cookie={}",
        client.sid.as_ref().map(|s| s.len()).unwrap_or(0),
        client.syno_token.is_some(),
        client.cookie_header.is_some()
    ));

    let sess = SessionData {
        qc_id: Some(qc_id),
        user,
        base_url: client.base_url.clone(),
        route: route.route,
        sid: client.sid.clone().unwrap_or_default(),
        syno_token: client.syno_token.clone(),
        cookie_header: client.cookie_header.clone(),
    };
    save_session_file(&sess).await;
    *st.session_mgr.api_info_cache.write().await =
        Some((client.base_url, client.api_info));
    let resp_json = json!({
        "loggedIn": true,
        "user": sess.user,
        "qcId": sess.qc_id,
        "route": sess.route,
    });
    *st.session_mgr.session.write().await = Some(sess);
    Ok(json_no_store(resp_json))
}

async fn api_logout(State(st): State<AppState>) -> Response {
    if let Ok(mut client) = st.session_mgr.make_client().await {
        let _ = client.logout().await;
    }
    *st.session_mgr.session.write().await = None;
    remove_session_file().await;
    json_no_store(json!({ "ok": true }))
}

async fn api_list(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiErr> {
    let dir = q.get("path").cloned().unwrap_or_default();
    let val = st
        .session_mgr
        .with_client(|mut c| {
            let d = dir.clone();
            async move {
                if d.is_empty() || d == "/" {
                    let s = c.list_shares().await?;
                    let files: Vec<Value> = s
                        .get("shares")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .map(|x| {
                                    json!({
                                        "name": x.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                                        "path": x.get("path").and_then(|v| v.as_str()).unwrap_or(""),
                                        "isdir": true
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Ok(json!({ "path": "/", "files": files }))
                } else {
                    let l = c.list_dir(&d, 0, 1000).await?;
                    let files: Vec<FileEntry> = l
                        .get("files")
                        .and_then(|v| v.as_array())
                        .map(|arr| arr.iter().map(norm_file).collect())
                        .unwrap_or_default();
                    Ok(json!({
                        "path": d,
                        "total": l.get("total").cloned().unwrap_or(Value::Null),
                        "files": files
                    }))
                }
            }
        })
        .await?;
    Ok(json_no_store(val))
}

async fn api_search(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiErr> {
    let pattern = q.get("q").cloned().unwrap_or_default();
    let dir = q
        .get("path")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "/home".to_string());
    if pattern.is_empty() {
        return Err(ApiErr::new(StatusCode::BAD_REQUEST, "Empty query"));
    }
    let pat = if pattern.contains('*') {
        pattern
    } else {
        format!("*{pattern}*")
    };
    let val = st
        .session_mgr
        .with_client(|mut c| {
            let d = dir.clone();
            let p = pat.clone();
            async move {
                let data = c.search_files(&d, &p).await?;
                let files: Vec<FileEntry> = data
                    .get("files")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().map(norm_file).collect())
                    .unwrap_or_default();
                Ok(json!({ "files": files }))
            }
        })
        .await?;
    Ok(json_no_store(val))
}

async fn api_download(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiErr> {
    let remote = q.get("path").cloned().unwrap_or_default();
    if remote.is_empty() {
        return Err(ApiErr::new(StatusCode::BAD_REQUEST, "No path"));
    }
    let is_dir = q.get("dir").map(|s| s == "1").unwrap_or(false);
    let resp = st
        .session_mgr
        .with_client(|c| {
            let rp = remote.clone();
            async move { c.open_download_stream(&rp).await }
        })
        .await?;

    let base_name = remote.rsplit('/').next().unwrap_or("download");
    let filename = if is_dir {
        format!("{base_name}.zip")
    } else {
        base_name.to_string()
    };
    let encoded_name: String =
        percent_encoding::utf8_percent_encode(&filename, percent_encoding::NON_ALPHANUMERIC)
            .to_string();

    let mut headers = HeaderMap::new();
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");
    if let Ok(v) = HeaderValue::from_str(ct) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    if let Some(cl) = resp.headers().get(reqwest::header::CONTENT_LENGTH) {
        if let Ok(s) = cl.to_str() {
            if let Ok(v) = HeaderValue::from_str(s) {
                headers.insert(header::CONTENT_LENGTH, v);
            }
        }
    }
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{encoded_name}")) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }

    let body = Body::from_stream(resp.bytes_stream());
    Ok((StatusCode::OK, headers, body).into_response())
}

async fn api_upload(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
    req: Request,
) -> Result<Response, ApiErr> {
    let dir = q.get("dir").cloned().unwrap_or_default();
    let raw_name = q.get("name").cloned().unwrap_or_default();
    let name = PathBuf::from(&raw_name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if dir.is_empty() || name.is_empty() {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "dir and name are required",
        ));
    }

    let tmp_dir = std::env::temp_dir().join(format!("syno-ui-{}", uuid::Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(&tmp_dir)
        .await
        .map_err(|e| ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let tmp_file = tmp_dir.join(&name);

    let write_res: Result<(), ApiErr> = async {
        let mut out = tokio::fs::File::create(&tmp_file)
            .await
            .map_err(|e| ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut stream = req.into_body().into_data_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk
                .map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, format!("Upload read error: {e}")))?;
            out.write_all(&bytes)
                .await
                .map_err(|e| ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        out.flush()
            .await
            .map_err(|e| ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(())
    }
    .await;

    let upload_res = if let Err(e) = write_res {
        Err(e)
    } else {
        st.session_mgr
            .with_client(|c| {
                let tf = tmp_file.clone();
                let d = dir.clone();
                async move { c.upload_file(&tf, &d, None).await.map(|_| ()) }
            })
            .await
            .map_err(ApiErr::from)
    };

    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    upload_res?;
    Ok(json_no_store(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ShareBody {
    path: String,
    password: Option<String>,
    expire: Option<String>,
}

async fn api_share(
    State(st): State<AppState>,
    Json(body): Json<ShareBody>,
) -> Result<Response, ApiErr> {
    let val = st
        .session_mgr
        .with_client(|mut c| {
            let p = body.path.clone();
            let pw = body.password.clone();
            let ex = body.expire.clone();
            async move {
                let r = c
                    .create_share_link(&p, pw.as_deref(), ex.as_deref())
                    .await?;
                Ok(json!({ "links": r.get("links").cloned().unwrap_or(json!([])) }))
            }
        })
        .await?;
    Ok(json_no_store(val))
}

async fn api_links(State(st): State<AppState>) -> Result<Response, ApiErr> {
    let val = st
        .session_mgr
        .with_client(|mut c| async move {
            let r = c.list_share_links().await?;
            Ok(json!({ "links": r.get("links").cloned().unwrap_or(json!([])) }))
        })
        .await?;
    Ok(json_no_store(val))
}

#[derive(Deserialize)]
struct IdBody {
    id: String,
}

async fn api_unshare(
    State(st): State<AppState>,
    Json(body): Json<IdBody>,
) -> Result<Response, ApiErr> {
    st.session_mgr
        .with_client(|mut c| {
            let id = body.id.clone();
            async move { c.delete_share_link(&id).await.map(|_| ()) }
        })
        .await?;
    Ok(json_no_store(json!({ "ok": true })))
}

#[derive(Deserialize, Default)]
struct PickNativeBody {
    #[serde(default)]
    initial: String,
}

async fn api_fs_pick_native(
    State(st): State<AppState>,
    Json(body): Json<PickNativeBody>,
) -> Result<Response, ApiErr> {
    let app = st.app_handle.clone();
    let initial = body.initial;
    let picked = tokio::task::spawn_blocking(move || {
        use tauri::Manager;
        use tauri_plugin_dialog::DialogExt;

        let mut dlg = app.dialog().file().set_title("Выберите папку");
        if let Some(win) = app.get_webview_window("main") {
            dlg = dlg.set_parent(&win);
        }
        let trimmed = initial.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_dir() {
                dlg = dlg.set_directory(&p);
            }
        }
        dlg.blocking_pick_folder()
            .and_then(|fp| fp.into_path().ok())
            .map(|p| {
                let s = p.to_string_lossy().to_string();
                s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
            })
    })
    .await
    .map_err(|e| ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, format!("Ошибка диалога: {e}")))?;

    Ok(json_no_store(json!({
        "path": picked,
        "cancelled": picked.is_none()
    })))
}

async fn api_fs_list(Query(q): Query<HashMap<String, String>>) -> Result<Response, ApiErr> {
    let p = q.get("path").cloned().unwrap_or_default();
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if p.is_empty() {
        let mut dirs = Vec::new();
        #[cfg(windows)]
        for c in b'A'..=b'Z' {
            let drive = format!("{}:\\", c as char);
            if tokio::fs::metadata(&drive).await.is_ok() {
                dirs.push(json!({ "name": drive, "path": drive }));
            }
        }
        #[cfg(not(windows))]
        {
            dirs.push(json!({ "name": "/", "path": "/" }));
            if let Ok(mut rd) = tokio::fs::read_dir("/Volumes").await {
                let mut vols = Vec::new();
                while let Ok(Some(entry)) = rd.next_entry().await {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let full = format!("/Volumes/{name}");
                    vols.push((name, full));
                }
                vols.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
                for (name, full) in vols {
                    dirs.push(json!({ "name": name, "path": full }));
                }
            }
        }
        return Ok(json_no_store(json!({
            "path": "",
            "parent": Value::Null,
            "home": home,
            "dirs": dirs
        })));
    }

    let abs = std::fs::canonicalize(&p)
        .map(|pb| {
            let s = pb.to_string_lossy().to_string();
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
        })
        .unwrap_or_else(|_| p.clone());
    let abs_path = PathBuf::from(&abs);

    let mut rd = tokio::fs::read_dir(&abs_path)
        .await
        .map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, format!("Не удалось открыть папку: {e}")))?;
    let mut dirs = Vec::new();
    while let Ok(Some(entry)) = rd.next_entry().await {
        let Ok(ft) = entry.file_type().await else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('$') || name.eq_ignore_ascii_case("System Volume Information") {
            continue;
        }
        let full = abs_path.join(&name).to_string_lossy().to_string();
        dirs.push((name, full));
    }
    dirs.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let dirs_json: Vec<Value> = dirs
        .into_iter()
        .map(|(name, path)| json!({ "name": name, "path": path }))
        .collect();
    let parent = abs_path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    Ok(json_no_store(json!({
        "path": abs,
        "parent": parent,
        "home": home,
        "dirs": dirs_json
    })))
}

async fn api_sync_list(State(st): State<AppState>) -> Response {
    let tasks = st.sync_mgr.views().await;
    json_no_store(json!({ "tasks": tasks }))
}

async fn api_sync_log(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let id = q.get("id").map(|s| s.as_str()).unwrap_or("");
    let log = st.sync_mgr.get_log(id).await;
    json_no_store(json!({ "log": log }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveSyncBody {
    id: Option<String>,
    name: Option<String>,
    local: Option<String>,
    remote: Option<String>,
    mode: Option<String>,
    interval_min: Option<u64>,
    enabled: Option<bool>,
}

async fn api_sync_save(
    State(st): State<AppState>,
    Json(b): Json<SaveSyncBody>,
) -> Result<Response, ApiErr> {
    let local_raw = b.local.unwrap_or_default();
    let local_pb = PathBuf::from(local_raw.trim());
    let local_ok = !local_raw.trim().is_empty()
        && tokio::fs::metadata(&local_pb)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false);
    if !local_ok {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "Локальная папка не найдена",
        ));
    }
    let local = std::fs::canonicalize(&local_pb)
        .map(|p| {
            let s = p.to_string_lossy().to_string();
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
        })
        .unwrap_or_else(|_| local_pb.to_string_lossy().to_string());

    let remote = b
        .remote
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
    if !remote.starts_with('/') || remote.len() < 2 {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "Выберите папку на NAS внутри общей папки",
        ));
    }

    let mode = b.mode.unwrap_or_default();
    if !is_valid_mode(&mode) {
        return Err(ApiErr::new(StatusCode::BAD_REQUEST, "Неверный режим"));
    }

    let fallback_name = PathBuf::from(&local)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| local.clone());
    let name = b
        .name
        .unwrap_or_default()
        .trim()
        .to_string();
    let name = if name.is_empty() { fallback_name } else { name };
    let interval_min = b.interval_min.unwrap_or(0).min(1440);
    let enabled = b.enabled.unwrap_or(true);

    let task_id = {
        let mut tasks = st.sync_mgr.tasks.write().await;
        if let Some(ref existing_id) = b.id.filter(|s| !s.is_empty()) {
            if let Some(t) = tasks.iter_mut().find(|t| &t.id == existing_id) {
                t.name = name;
                t.local = local;
                t.remote = remote;
                t.mode = mode;
                t.interval_min = interval_min;
                t.enabled = enabled;
                existing_id.clone()
            } else {
                let new_id = uuid::Uuid::new_v4().to_string();
                tasks.push(SyncTask {
                    id: new_id.clone(),
                    name,
                    local,
                    remote,
                    mode,
                    interval_min,
                    enabled,
                    last_run: None,
                    last_result: None,
                });
                new_id
            }
        } else {
            let new_id = uuid::Uuid::new_v4().to_string();
            tasks.push(SyncTask {
                id: new_id.clone(),
                name,
                local,
                remote,
                mode,
                interval_min,
                enabled,
                last_run: None,
                last_result: None,
            });
            new_id
        }
    };

    st.sync_mgr.save().await;
    let views = st.sync_mgr.views().await;
    let view = views.into_iter().find(|v| v.task.id == task_id);
    Ok(json_no_store(json!({ "task": view })))
}

async fn api_sync_delete(
    State(st): State<AppState>,
    Json(body): Json<IdBody>,
) -> Response {
    st.sync_mgr.stop_sync(&body.id).await;
    {
        let mut tasks = st.sync_mgr.tasks.write().await;
        tasks.retain(|t| t.id != body.id);
    }
    st.sync_mgr.save().await;
    json_no_store(json!({ "ok": true }))
}

async fn api_sync_run(
    State(st): State<AppState>,
    Json(body): Json<IdBody>,
) -> Result<Response, ApiErr> {
    let exists = st
        .sync_mgr
        .tasks
        .read()
        .await
        .iter()
        .any(|t| t.id == body.id);
    if !exists {
        return Err(ApiErr::new(StatusCode::NOT_FOUND, "Задача не найдена"));
    }
    let logged_in = st
        .session_mgr
        .session
        .read()
        .await
        .as_ref()
        .map(|s| !s.sid.is_empty())
        .unwrap_or(false);
    if !logged_in {
        return Err(ApiErr::new(StatusCode::UNAUTHORIZED, "Not logged in"));
    }
    st.sync_mgr.queue_sync(&body.id).await;
    Ok(json_no_store(json!({ "ok": true })))
}

async fn api_sync_stop(
    State(st): State<AppState>,
    Json(body): Json<IdBody>,
) -> Response {
    st.sync_mgr.stop_sync(&body.id).await;
    json_no_store(json!({ "ok": true }))
}

async fn api_autostart_get() -> Response {
    json_no_store(json!({
        "supported": autostart::is_supported(),
        "enabled": autostart::is_enabled()
    }))
}

#[derive(Deserialize)]
struct AutostartBody {
    enabled: bool,
}

async fn api_autostart_set(
    State(st): State<AppState>,
    Json(body): Json<AutostartBody>,
) -> Result<Response, ApiErr> {
    autostart::set_enabled(body.enabled)
        .map_err(|e| ApiErr::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    (st.on_autostart_changed)(body.enabled);
    Ok(json_no_store(json!({
        "supported": autostart::is_supported(),
        "enabled": autostart::is_enabled()
    })))
}

async fn api_update_status(State(st): State<AppState>) -> Response {
    let status = st.update_mgr.status().await;
    json_no_store(serde_json::to_value(status).unwrap_or_else(|_| json!({})))
}

async fn api_update_check(State(st): State<AppState>) -> Result<Response, ApiErr> {
    let status = st
        .update_mgr
        .check()
        .await
        .map_err(|e| ApiErr::new(StatusCode::BAD_GATEWAY, e))?;
    Ok(json_no_store(
        serde_json::to_value(status).unwrap_or_else(|_| json!({})),
    ))
}

async fn api_update_install(State(st): State<AppState>) -> Result<Response, ApiErr> {
    st.update_mgr
        .start_download_and_install(st.app_handle.clone())
        .await
        .map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, e))?;
    Ok(json_no_store(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct OpenUrlBody {
    url: String,
}

fn open_external_url(raw: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(raw.trim()).map_err(|_| "Некорректная ссылка".to_string())?;
    if !matches!(parsed.scheme(), "https" | "http") || parsed.host_str().is_none() {
        return Err("Разрешены только http/https ссылки".to_string());
    }
    let url_str = parsed.as_str();

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url_str])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Не удалось открыть ссылку: {e}"))?;
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url_str)
            .spawn()
            .map_err(|e| format!("Не удалось открыть ссылку: {e}"))?;
        return Ok(());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url_str)
            .spawn()
            .map_err(|e| format!("Не удалось открыть ссылку: {e}"))?;
        return Ok(());
    }

    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = url_str;
        Err("Открытие ссылок не поддерживается на этой ОС".to_string())
    }
}

async fn api_open_url(Json(body): Json<OpenUrlBody>) -> Result<Response, ApiErr> {
    open_external_url(&body.url).map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, e))?;
    Ok(json_no_store(json!({ "ok": true })))
}

async fn api_downloads_list(State(st): State<AppState>) -> Response {
    let snap = st.download_mgr.snapshot().await;
    json_no_store(serde_json::to_value(snap).unwrap_or_else(|_| json!({})))
}

#[derive(Deserialize)]
struct StartDownloadBody {
    path: String,
    name: Option<String>,
    #[serde(default)]
    isdir: bool,
    #[serde(default)]
    size: u64,
}

async fn api_downloads_start(
    State(st): State<AppState>,
    Json(body): Json<StartDownloadBody>,
) -> Result<Response, ApiErr> {
    let item = st
        .download_mgr
        .enqueue(body.path, body.name, body.isdir, body.size)
        .await
        .map_err(|e| {
            let code = if e == "Требуется вход" {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::BAD_REQUEST
            };
            ApiErr::new(code, e)
        })?;
    Ok(json_no_store(json!({ "item": item })))
}

async fn api_downloads_cancel(
    State(st): State<AppState>,
    Json(body): Json<IdBody>,
) -> Response {
    st.download_mgr.cancel(&body.id).await;
    json_no_store(json!({ "ok": true }))
}

async fn api_downloads_retry(
    State(st): State<AppState>,
    Json(body): Json<IdBody>,
) -> Result<Response, ApiErr> {
    let item = st.download_mgr.retry(&body.id).await.map_err(|e| {
        let code = if e == "Требуется вход" {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::BAD_REQUEST
        };
        ApiErr::new(code, e)
    })?;
    Ok(json_no_store(json!({ "item": item })))
}

async fn api_downloads_remove(
    State(st): State<AppState>,
    Json(body): Json<IdBody>,
) -> Response {
    st.download_mgr.remove(&body.id).await;
    json_no_store(json!({ "ok": true }))
}

async fn api_downloads_clear(State(st): State<AppState>) -> Response {
    st.download_mgr.clear_finished().await;
    json_no_store(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct SetDownloadDirBody {
    dir: String,
}

async fn api_downloads_set_dir(
    State(st): State<AppState>,
    Json(body): Json<SetDownloadDirBody>,
) -> Result<Response, ApiErr> {
    let dir = st
        .download_mgr
        .set_download_dir(&body.dir)
        .await
        .map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, e))?;
    Ok(json_no_store(json!({ "downloadDir": dir })))
}

#[derive(Deserialize)]
struct OpenDownloadBody {
    id: String,
    #[serde(default)]
    reveal: bool,
}

async fn api_downloads_open(
    State(st): State<AppState>,
    Json(body): Json<OpenDownloadBody>,
) -> Result<Response, ApiErr> {
    st.download_mgr
        .open_item(&body.id, body.reveal)
        .await
        .map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, e))?;
    Ok(json_no_store(json!({ "ok": true })))
}

async fn api_downloads_open_dir(State(st): State<AppState>) -> Result<Response, ApiErr> {
    st.download_mgr
        .open_download_dir()
        .await
        .map_err(|e| ApiErr::new(StatusCode::BAD_REQUEST, e))?;
    Ok(json_no_store(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct MkdirBody {
    parent: String,
    name: String,
}

async fn api_mkdir(
    State(st): State<AppState>,
    Json(body): Json<MkdirBody>,
) -> Result<Response, ApiErr> {
    let parent = body.parent.trim().trim_end_matches('/').to_string();
    if !parent.starts_with('/') || parent.len() < 2 {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "Откройте общую папку, чтобы создать подпапку",
        ));
    }
    let name = body.name.trim().to_string();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.chars().any(|c| matches!(c, '/' | '\\' | '\0') || c.is_control())
    {
        return Err(ApiErr::new(
            StatusCode::BAD_REQUEST,
            "Некорректное имя папки",
        ));
    }

    let val = st
        .session_mgr
        .with_client(|mut c| {
            let p = parent.clone();
            let n = name.clone();
            async move { c.create_folder(&p, &n, false).await }
        })
        .await?;

    Ok(json_no_store(json!({
        "ok": true,
        "path": format!("{parent}/{name}"),
        "data": val
    })))
}

#[derive(Deserialize)]
struct UploadPathsBody {
    dir: String,
    paths: Vec<String>,
}

async fn api_upload_paths(
    State(st): State<AppState>,
    Json(body): Json<UploadPathsBody>,
) -> Result<Response, ApiErr> {
    let status = st
        .upload_mgr
        .enqueue_paths(body.dir, body.paths)
        .await
        .map_err(|e| {
            let code = if e == "Требуется вход" {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::BAD_REQUEST
            };
            ApiErr::new(code, e)
        })?;
    Ok(json_no_store(
        serde_json::to_value(status).unwrap_or_else(|_| json!({})),
    ))
}

async fn api_uploads_status(State(st): State<AppState>) -> Response {
    let status = st.upload_mgr.status().await;
    json_no_store(serde_json::to_value(status).unwrap_or_else(|_| json!({})))
}

async fn api_uploads_cancel(State(st): State<AppState>) -> Response {
    st.upload_mgr.cancel().await;
    json_no_store(json!({ "ok": true }))
}

pub async fn start_server(state: AppState) -> Result<u16, String> {
    let app = Router::new()
        .route("/", get(serve_index))
        .route("/api/status", get(api_status))
        .route("/api/login", post(api_login))
        .route("/api/logout", post(api_logout))
        .route("/api/list", get(api_list))
        .route("/api/search", get(api_search))
        .route("/api/download", get(api_download))
        .route("/api/upload", post(api_upload))
        .route("/api/upload-paths", post(api_upload_paths))
        .route("/api/uploads/status", get(api_uploads_status))
        .route("/api/uploads/cancel", post(api_uploads_cancel))
        .route("/api/mkdir", post(api_mkdir))
        .route("/api/share", post(api_share))
        .route("/api/links", get(api_links))
        .route("/api/unshare", post(api_unshare))
        .route("/api/fs/list", get(api_fs_list))
        .route("/api/fs/pick-native", post(api_fs_pick_native))
        .route("/api/sync", get(api_sync_list))
        .route("/api/sync/log", get(api_sync_log))
        .route("/api/sync/save", post(api_sync_save))
        .route("/api/sync/delete", post(api_sync_delete))
        .route("/api/sync/run", post(api_sync_run))
        .route("/api/sync/stop", post(api_sync_stop))
        .route("/api/autostart", get(api_autostart_get).post(api_autostart_set))
        .route("/api/update", get(api_update_status))
        .route("/api/update/check", post(api_update_check))
        .route("/api/update/install", post(api_update_install))
        .route("/api/open-url", post(api_open_url))
        .route("/api/downloads", get(api_downloads_list))
        .route("/api/downloads/start", post(api_downloads_start))
        .route("/api/downloads/cancel", post(api_downloads_cancel))
        .route("/api/downloads/retry", post(api_downloads_retry))
        .route("/api/downloads/remove", post(api_downloads_remove))
        .route("/api/downloads/clear", post(api_downloads_clear))
        .route("/api/downloads/dir", post(api_downloads_set_dir))
        .route("/api/downloads/open", post(api_downloads_open))
        .route("/api/downloads/open-dir", post(api_downloads_open_dir))
        .layer(middleware::from_fn(security_guard))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Failed to bind local server: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("local_addr failed: {e}"))?
        .port();

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    Ok(port)
}
