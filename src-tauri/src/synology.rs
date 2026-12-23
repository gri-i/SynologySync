use bytes::Bytes;
use futures_util::stream;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, SET_COOKIE};
use reqwest::{Body, Client, Response, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::RwLock;
use tokio::task::JoinSet;

const QUICKCONNECT_GLOBAL: &str = "https://global.quickconnect.to/Serv.php";

fn syno_error_desc(code: i64) -> &'static str {
    match code {
        100 => "Unknown error",
        101 => "No parameter of API, method or version",
        102 => "Requested API does not exist",
        103 => "Requested method does not exist",
        104 => "Requested version does not support the functionality",
        105 => "Logged in session does not have permission",
        106 => "Session timeout",
        107 => "Session interrupted by duplicate login",
        119 => "SID not found / expired",
        400 => "No such account or incorrect password",
        401 => "Account disabled",
        402 => "Permission denied",
        403 => "2-step verification (OTP) code required",
        404 => "Failed to authenticate 2-step verification code",
        406 => "Enforce 2-step verification",
        408 => "No such file or directory",
        409 => "File already exists / invalid parameter",
        414 => "File already exists",
        415 => "Failed to upload file",
        416 => "No space left on the device",
        417 => "Input/output error",
        418 => "Illegal name or path",
        419 => "Illegal file name",
        420 => "Illegal file name on FAT file system",
        421 => "Device or resource busy",
        1100 => "Failed to create folder (already exists or permission denied)",
        1101 => "Number of folders exceeds system limit",
        _ => "API error",
    }
}

#[derive(Debug, Clone)]
pub struct SynoError {
    pub message: String,
    pub syno_code: Option<i64>,
    pub status: Option<u16>,
}

impl SynoError {
    pub fn network(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            syno_code: None,
            status: None,
        }
    }

    pub fn http(status: u16, msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            syno_code: None,
            status: Some(status),
        }
    }

    pub fn api(code: Option<i64>, context: &str) -> Self {
        let desc = code.map(syno_error_desc).unwrap_or("API error");
        let code_str = code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        Self {
            message: format!("{context} failed: {desc} (code {code_str})"),
            syno_code: code,
            status: None,
        }
    }

    pub fn is_fatal_auth(&self) -> bool {
        matches!(self.syno_code, Some(106 | 107 | 119)) || self.status == Some(401)
    }

    pub fn is_network_retryable(&self) -> bool {
        (self.syno_code.is_none() && self.status.is_none())
            || matches!(self.status, Some(408 | 502 | 503 | 504))
    }
}

pub fn redact_sid(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find("_sid=") {
        out.push_str(&rest[..idx + 5]);
        out.push_str("***");
        let after = &rest[idx + 5..];
        if let Some(end) = after.find(|c: char| matches!(c, '&' | ' ' | ')' | '"' | '\'' | '\r' | '\n')) {
            rest = &after[end..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

impl fmt::Display for SynoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for SynoError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionData {
    pub qc_id: Option<String>,
    pub user: String,
    pub base_url: String,
    pub route: String,
    pub sid: String,
    pub syno_token: Option<String>,
    pub cookie_header: Option<String>,
}

pub fn log_diag(msg: &str) {
    let dir = crate::sync::app_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("app.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 1_048_576 {
            let backup = dir.join("app.log.1");
            let _ = std::fs::remove_file(&backup);
            let _ = std::fs::rename(&path, &backup);
        }
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let clean = redact_sid(msg);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write;
        let _ = writeln!(f, "[{secs}] {clean}");
    }
}

pub fn session_file_path() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".synology_drive_session.json")
}

pub async fn load_session_file() -> Option<SessionData> {
    let raw = tokio::fs::read_to_string(session_file_path()).await.ok()?;
    serde_json::from_str(&raw).ok()
}

pub async fn save_session_file(data: &SessionData) {
    if let Ok(json) = serde_json::to_string_pretty(data) {
        let _ = tokio::fs::write(session_file_path(), json).await;
    }
}

pub async fn remove_session_file() {
    let _ = tokio::fs::remove_file(session_file_path()).await;
}

#[derive(Clone)]
pub struct HttpClients {
    strict: Client,
    insecure: Client,
}

impl HttpClients {
    pub fn new() -> Result<Self, SynoError> {
        let strict = Client::builder()
            .use_rustls_tls()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| SynoError::network(format!("HTTP client init error: {e}")))?;
        let insecure = Client::builder()
            .use_rustls_tls()
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| SynoError::network(format!("HTTP client init error: {e}")))?;
        Ok(Self { strict, insecure })
    }

    pub fn for_url(&self, url_str: &str) -> &Client {
        if should_allow_insecure(url_str) {
            &self.insecure
        } else {
            &self.strict
        }
    }
}

fn is_private_ip(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".local") {
        return true;
    }
    if host.starts_with("10.") || host.starts_with("192.168.") {
        return true;
    }
    if let Some(rest) = host.strip_prefix("172.") {
        if let Some(second) = rest.split('.').next() {
            if let Ok(n) = second.parse::<u8>() {
                if (16..=31).contains(&n) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok())
}

fn should_allow_insecure(url_str: &str) -> bool {
    let Ok(u) = Url::parse(url_str) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    if host.ends_with(".quickconnect.to") {
        return false;
    }
    is_private_ip(host) || is_ipv4(host)
}

async fn request_json(
    clients: &HttpClients,
    url_str: &str,
    method: reqwest::Method,
    headers: HeaderMap,
    body: Option<String>,
    timeout_ms: u64,
) -> Result<(u16, HeaderMap, Value), SynoError> {
    let client = clients.for_url(url_str);
    let mut req = client
        .request(method, url_str)
        .headers(headers)
        .timeout(Duration::from_millis(timeout_ms));
    if let Some(b) = body {
        req = req.body(b);
    }
    let safe_url = redact_sid(url_str);
    let resp = req
        .send()
        .await
        .map_err(|e| SynoError::network(format!("Request error ({safe_url}): {}", redact_sid(&e.to_string()))))?;
    let status = resp.status().as_u16();
    let resp_headers = resp.headers().clone();
    let text = tokio::time::timeout(Duration::from_millis(timeout_ms.max(15_000)), resp.text())
        .await
        .map_err(|_| SynoError::network(format!("Read timeout ({safe_url})")))?
        .map_err(|e| SynoError::network(format!("Read error ({safe_url}): {}", redact_sid(&e.to_string()))))?;
    let json: Value = serde_json::from_str(&text).map_err(|_| {
        let preview: String = text.chars().take(200).collect();
        SynoError::network(format!(
            "Invalid JSON from {safe_url} (HTTP {status}): {preview}"
        ))
    })?;
    Ok((status, resp_headers, json))
}

async fn qc_command(clients: &HttpClients, endpoint: &str, command_obj: Value) -> Result<Value, SynoError> {
    let payload = serde_json::to_string(&vec![command_obj])
        .map_err(|e| SynoError::network(e.to_string()))?;
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let (_, _, data) = request_json(
        clients,
        endpoint,
        reqwest::Method::POST,
        headers,
        Some(payload),
        10_000,
    )
    .await?;
    Ok(if let Some(arr) = data.as_array() {
        arr.first().cloned().unwrap_or(Value::Null)
    } else {
        data
    })
}

async fn probe_dsm_endpoint(clients: &HttpClients, base_url: &str) -> Result<(), SynoError> {
    let probe_url = format!(
        "{base_url}/webapi/query.cgi?api=SYNO.API.Info&version=1&method=query&query=SYNO.API.Auth"
    );
    let (_, _, data) = request_json(
        clients,
        &probe_url,
        reqwest::Method::GET,
        HeaderMap::new(),
        None,
        2500,
    )
    .await?;
    if data.get("success").and_then(|v| v.as_bool()) == Some(true) {
        Ok(())
    } else {
        Err(SynoError::network("Probe returned success=false"))
    }
}

#[derive(Debug, Clone)]
pub struct RouteResult {
    pub base_url: String,
    pub route: String,
}

pub async fn resolve_quick_connect(
    clients: &HttpClients,
    qc_id: &str,
) -> Result<RouteResult, SynoError> {
    let payload = json!({
        "version": 1,
        "command": "get_server_info",
        "stop_when_error": false,
        "stop_when_success": false,
        "id": "dsm_portal_https",
        "serverID": qc_id,
    });
    let mut info_https = qc_command(clients, QUICKCONNECT_GLOBAL, payload.clone()).await?;
    let mut fallback_control_host: Option<String> = None;

    if info_https.get("server").is_none() {
        if let Some(sites) = info_https.get("sites").and_then(|v| v.as_array()) {
            for site in sites.iter().filter_map(|s| s.as_str()).filter(|s| !s.is_empty()) {
                let ep = format!("https://{site}/Serv.php");
                if let Ok(res) = qc_command(clients, &ep, payload.clone()).await {
                    if res.get("server").is_some() {
                        fallback_control_host = Some(site.to_string());
                        info_https = res;
                        break;
                    }
                }
            }
        }
    }

    if info_https.get("errno").and_then(|v| v.as_i64()).unwrap_or(0) != 0
        && info_https.get("server").is_none()
    {
        let errno = info_https.get("errno").cloned().unwrap_or(Value::Null);
        return Err(SynoError::http(
            400,
            format!("QuickConnect lookup failed (errno={errno}). Check QuickConnect ID."),
        ));
    }

    let service = info_https.get("service").unwrap_or(&Value::Null);
    let server = info_https.get("server").unwrap_or(&Value::Null);
    let env = info_https.get("env").unwrap_or(&Value::Null);

    let https_port = service.get("port").and_then(|v| v.as_u64()).unwrap_or(5001);
    let ext_port = service
        .get("ext_port")
        .and_then(|v| v.as_u64())
        .filter(|&p| p > 0)
        .unwrap_or(https_port);

    let mut candidates: Vec<(String, String)> = Vec::new();
    if let Some(ifaces) = server.get("interface").and_then(|v| v.as_array()) {
        for iface in ifaces {
            if let Some(ip) = iface.get("ip").and_then(|v| v.as_str()) {
                if !ip.is_empty() {
                    candidates.push(("LAN".to_string(), format!("https://{ip}:{https_port}")));
                }
            }
        }
    }
    if let Some(ext_ip) = server
        .get("external")
        .and_then(|e| e.get("ip"))
        .and_then(|v| v.as_str())
    {
        if !ext_ip.is_empty() && ext_ip != "0.0.0.0" {
            candidates.push((
                "Direct WAN".to_string(),
                format!("https://{ext_ip}:{ext_port}"),
            ));
        }
    }

    if !candidates.is_empty() {
        let mut set = JoinSet::new();
        for (kind, url) in candidates {
            let c = clients.clone();
            set.spawn(async move {
                probe_dsm_endpoint(&c, &url).await?;
                Ok::<RouteResult, SynoError>(RouteResult {
                    base_url: url,
                    route: kind,
                })
            });
        }
        while let Some(res) = set.join_next().await {
            if let Ok(Ok(route)) = res {
                set.abort_all();
                return Ok(route);
            }
        }
    }

    let control_endpoint = env
        .get("control_host")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or(fallback_control_host)
        .map(|h| format!("https://{h}/Serv.php"))
        .unwrap_or_else(|| QUICKCONNECT_GLOBAL.to_string());

    let mut last_err = SynoError::network("QuickConnect Relay failed");
    for attempt in 1..=3 {
        let tunnel_res = qc_command(
            clients,
            &control_endpoint,
            json!({
                "version": 1,
                "command": "request_tunnel",
                "stop_when_error": false,
                "stop_when_success": true,
                "id": "dsm_portal_https",
                "serverID": qc_id,
                "is_gofile": false,
            }),
        )
        .await;

        match tunnel_res {
            Ok(tunnel) => {
                let t_svc = tunnel.get("service").unwrap_or(&Value::Null);
                let relay_host = t_svc
                    .get("relay_dn")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        t_svc
                            .get("relay_ip")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                    });
                let relay_port = t_svc.get("relay_port").and_then(|v| v.as_u64());
                if let (Some(host), Some(port)) = (relay_host, relay_port) {
                    let relay_url = format!("https://{host}:{port}");
                    match probe_dsm_endpoint(clients, &relay_url).await {
                        Ok(()) => {
                            return Ok(RouteResult {
                                base_url: relay_url,
                                route: "QuickConnect Relay".to_string(),
                            });
                        }
                        Err(e) => last_err = e,
                    }
                } else {
                    last_err = SynoError::network(
                        "QuickConnect Relay unavailable. Ensure \"Enable QuickConnect Relay Service\" is enabled in DSM.",
                    );
                }
            }
            Err(e) => last_err = e,
        }

        tokio::time::sleep(Duration::from_millis(1000 * attempt)).await;
    }

    Err(last_err)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiMeta {
    pub path: String,
    pub max_version: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub isdir: bool,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
}

pub fn norm_file(v: &Value) -> FileEntry {
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let isdir = v.get("isdir").and_then(|x| x.as_bool()).unwrap_or(false);
    let size = v
        .get("additional")
        .and_then(|a| a.get("size"))
        .and_then(|x| x.as_u64());
    let mtime = v
        .get("additional")
        .and_then(|a| a.get("time"))
        .and_then(|t| t.get("mtime"))
        .and_then(|x| x.as_i64());
    FileEntry {
        name,
        path,
        isdir,
        size,
        mtime,
    }
}

#[derive(Clone)]
pub struct SynologyClient {
    pub clients: HttpClients,
    pub base_url: String,
    pub sid: Option<String>,
    pub syno_token: Option<String>,
    pub cookie_header: Option<String>,
    pub api_info: HashMap<String, ApiMeta>,
}

impl SynologyClient {
    pub fn new(clients: HttpClients, base_url: &str) -> Self {
        Self {
            clients,
            base_url: base_url.trim_end_matches('/').to_string(),
            sid: None,
            syno_token: None,
            cookie_header: None,
            api_info: HashMap::new(),
        }
    }

    pub async fn load_api_info(&mut self) -> Result<(), SynoError> {
        let query = [
            "SYNO.API.Auth",
            "SYNO.FileStation.Info",
            "SYNO.FileStation.List",
            "SYNO.FileStation.Search",
            "SYNO.FileStation.Download",
            "SYNO.FileStation.Upload",
            "SYNO.FileStation.CreateFolder",
            "SYNO.FileStation.Sharing",
        ]
        .join(",");
        let encoded: String = percent_encoding::utf8_percent_encode(
            &query,
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        let url = format!(
            "{}/webapi/query.cgi?api=SYNO.API.Info&version=1&method=query&query={encoded}",
            self.base_url
        );
        let (_, _, data) = request_json(
            &self.clients,
            &url,
            reqwest::Method::GET,
            HeaderMap::new(),
            None,
            15_000,
        )
        .await?;
        if data.get("success").and_then(|v| v.as_bool()) == Some(true) {
            if let Some(map) = data.get("data").and_then(|d| d.as_object()) {
                let mut parsed = HashMap::new();
                for (k, v) in map {
                    if let Ok(meta) = serde_json::from_value::<ApiMeta>(v.clone()) {
                        parsed.insert(k.clone(), meta);
                    }
                }
                self.api_info = parsed;
            }
        }
        Ok(())
    }

    fn get_api_meta(&self, api_name: &str, fallback_version: u32) -> (String, u32) {
        if let Some(meta) = self.api_info.get(api_name) {
            let ver = meta
                .max_version
                .unwrap_or(fallback_version)
                .min(fallback_version);
            (meta.path.clone(), ver)
        } else {
            ("entry.cgi".to_string(), fallback_version)
        }
    }

    fn build_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(c) = &self.cookie_header {
            if let Ok(val) = HeaderValue::from_str(c) {
                headers.insert(COOKIE, val);
            }
        }
        if let Some(t) = &self.syno_token {
            if let Ok(val) = HeaderValue::from_str(t) {
                headers.insert("X-SYNO-TOKEN", val);
            }
        }
        headers
    }

    fn check_syno_response(data: &Value, context: &str) -> Result<Value, SynoError> {
        if data.get("success").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(data.get("data").cloned().unwrap_or(Value::Null));
        }
        let err_obj = data.get("error");
        let outer_code = err_obj.and_then(|e| e.get("code")).and_then(|c| c.as_i64());
        let inner_code = err_obj
            .and_then(|e| e.get("errors"))
            .and_then(|arr| arr.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("code"))
            .and_then(|c| c.as_i64());
        Err(SynoError::api(inner_code.or(outer_code), context))
    }

    pub async fn call_api(
        &mut self,
        api_name: &str,
        method: &str,
        params: Vec<(&str, String)>,
        post: bool,
        fallback_version: u32,
    ) -> Result<Value, SynoError> {
        let (path, ver) = self.get_api_meta(api_name, fallback_version);
        let mut pairs: Vec<(String, String)> = vec![
            ("api".to_string(), api_name.to_string()),
            ("version".to_string(), ver.to_string()),
            ("method".to_string(), method.to_string()),
        ];
        for (k, v) in params {
            pairs.push((k.to_string(), v));
        }
        if let Some(sid) = &self.sid {
            pairs.push(("_sid".to_string(), sid.clone()));
        }

        let encoded = form_urlencoded(&pairs);
        let endpoint = format!("{}/webapi/{path}", self.base_url);
        let mut headers = self.build_headers();

        let (_, resp_headers, data) = if post {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/x-www-form-urlencoded"),
            );
            request_json(
                &self.clients,
                &endpoint,
                reqwest::Method::POST,
                headers,
                Some(encoded),
                20_000,
            )
            .await?
        } else {
            let full_url = format!("{endpoint}?{encoded}");
            request_json(
                &self.clients,
                &full_url,
                reqwest::Method::GET,
                headers,
                None,
                20_000,
            )
            .await?
        };

        let cookies: Vec<String> = resp_headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|s| s.split(';').next())
            .map(|s| s.to_string())
            .collect();
        if !cookies.is_empty() {
            self.cookie_header = Some(cookies.join("; "));
        }

        Self::check_syno_response(&data, &format!("{api_name}.{method}"))
    }

    pub async fn login(
        &mut self,
        account: &str,
        passwd: &str,
        otp_code: Option<&str>,
    ) -> Result<(), SynoError> {
        self.load_api_info().await?;
        let mut params = vec![
            ("account", account.to_string()),
            ("passwd", passwd.to_string()),
            ("session", "FileStation".to_string()),
            ("format", "sid".to_string()),
            ("enable_syno_token", "yes".to_string()),
        ];
        if let Some(otp) = otp_code {
            if !otp.is_empty() {
                params.push(("otp_code", otp.to_string()));
            }
        }
        let data = self
            .call_api("SYNO.API.Auth", "login", params, true, 6)
            .await?;
        self.sid = data
            .get("sid")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        self.syno_token = data
            .get("synotoken")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        Ok(())
    }

    pub async fn logout(&mut self) -> Result<(), SynoError> {
        if self.sid.is_none() {
            return Ok(());
        }
        self.call_api(
            "SYNO.API.Auth",
            "logout",
            vec![("session", "FileStation".to_string())],
            false,
            6,
        )
        .await?;
        self.sid = None;
        self.syno_token = None;
        Ok(())
    }

    pub async fn list_shares(&mut self) -> Result<Value, SynoError> {
        self.call_api(
            "SYNO.FileStation.List",
            "list_share",
            vec![("additional", r#"["real_path","size","owner","time"]"#.to_string())],
            false,
            2,
        )
        .await
    }

    pub async fn list_dir(&mut self, folder_path: &str, offset: u64, limit: u64) -> Result<Value, SynoError> {
        self.call_api(
            "SYNO.FileStation.List",
            "list",
            vec![
                ("folder_path", folder_path.to_string()),
                ("offset", offset.to_string()),
                ("limit", limit.to_string()),
                ("sort_by", "name".to_string()),
                ("additional", r#"["size","time","type"]"#.to_string()),
            ],
            false,
            2,
        )
        .await
    }

    pub async fn create_folder(
        &mut self,
        folder_path: &str,
        name: &str,
        force_parent: bool,
    ) -> Result<Value, SynoError> {
        let folder_json =
            serde_json::to_string(&vec![folder_path]).unwrap_or_else(|_| "[]".into());
        let name_json = serde_json::to_string(&vec![name]).unwrap_or_else(|_| "[]".into());
        self.call_api(
            "SYNO.FileStation.CreateFolder",
            "create",
            vec![
                ("folder_path", folder_json),
                ("name", name_json),
                (
                    "force_parent",
                    if force_parent { "true" } else { "false" }.to_string(),
                ),
            ],
            true,
            2,
        )
        .await
    }

    pub async fn search_files(&mut self, folder_path: &str, pattern: &str) -> Result<Value, SynoError> {
        let start = self
            .call_api(
                "SYNO.FileStation.Search",
                "start",
                vec![
                    ("folder_path", folder_path.to_string()),
                    ("pattern", pattern.to_string()),
                    ("recursive", "true".to_string()),
                ],
                false,
                2,
            )
            .await?;
        let taskid = start
            .get("taskid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut result = Err(SynoError::network("Search timed out before finishing."));
        for _ in 0..60 {
            let res = self
                .call_api(
                    "SYNO.FileStation.Search",
                    "list",
                    vec![
                        ("taskid", taskid.clone()),
                        ("limit", "500".to_string()),
                        ("additional", r#"["size","time"]"#.to_string()),
                    ],
                    false,
                    2,
                )
                .await;
            match res {
                Ok(v) => {
                    if v.get("finished").and_then(|f| f.as_bool()) == Some(true) {
                        result = Ok(v);
                        break;
                    }
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        let _ = self
            .call_api(
                "SYNO.FileStation.Search",
                "clean",
                vec![("taskid", taskid)],
                false,
                2,
            )
            .await;

        result
    }

    pub async fn open_download_stream(&self, remote_path: &str) -> Result<Response, SynoError> {
        let (path, ver) = self.get_api_meta("SYNO.FileStation.Download", 2);
        let sid = self.sid.as_deref().unwrap_or("");
        let path_json = serde_json::to_string(&vec![remote_path]).unwrap_or_else(|_| "[]".into());
        let query = form_urlencoded(&[
            ("api".into(), "SYNO.FileStation.Download".into()),
            ("version".into(), ver.to_string()),
            ("method".into(), "download".into()),
            ("path".into(), path_json),
            ("mode".into(), "download".into()),
            ("_sid".into(), sid.to_string()),
        ]);
        let url_str = format!("{}/webapi/{path}?{query}", self.base_url);
        let client = self.clients.for_url(&url_str);
        let resp = tokio::time::timeout(
            Duration::from_secs(90),
            client.get(&url_str).headers(self.build_headers()).send(),
        )
        .await
        .map_err(|_| SynoError::network("Download connect timeout"))?
        .map_err(|e| SynoError::network(format!("Download request error: {}", redact_sid(&e.to_string()))))?;

        let status = resp.status().as_u16();
        let ct = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if status >= 400 || ct.contains("application/json") {
            let txt = tokio::time::timeout(Duration::from_secs(15), resp.text())
                .await
                .unwrap_or_else(|_| Ok(String::new()))
                .unwrap_or_default();
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                Self::check_syno_response(&v, "Download")?;
            }
            return Err(SynoError::network(format!(
                "Download failed (HTTP {status}): {}",
                txt.chars().take(200).collect::<String>()
            )));
        }
        Ok(resp)
    }

    pub async fn download_file(&self, remote_path: &str, local_path: &Path) -> Result<(), SynoError> {
        let mut resp = self.open_download_stream(remote_path).await?;
        let mut out = File::create(local_path)
            .await
            .map_err(|e| SynoError::http(500, format!("Create file failed: {e}")))?;
        while let Some(chunk) = tokio::time::timeout(Duration::from_secs(45), resp.chunk())
            .await
            .map_err(|_| SynoError::network("Download stalled (timeout)"))?
            .map_err(|e| SynoError::network(format!("Download stream error: {}", redact_sid(&e.to_string()))))?
        {
            out.write_all(&chunk)
                .await
                .map_err(|e| SynoError::http(500, format!("Write error: {e}")))?;
        }
        out.flush()
            .await
            .map_err(|e| SynoError::http(500, format!("Flush error: {e}")))?;
        Ok(())
    }

    pub async fn upload_file(
        &self,
        local_path: &Path,
        dest_folder: &str,
        mtime_ms: Option<i64>,
    ) -> Result<Value, SynoError> {
        let meta_fs = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| SynoError::http(400, format!("Cannot stat {}: {e}", local_path.display())))?;
        if !meta_fs.is_file() {
            return Err(SynoError::http(
                400,
                format!("Not a file: {}", local_path.display()),
            ));
        }
        let file_size = meta_fs.len();

        let (api_path, ver) = self.get_api_meta("SYNO.FileStation.Upload", 2);
        let sid = self.sid.as_deref().unwrap_or("");
        let boundary = format!("----SynoBoundary{}", uuid::Uuid::new_v4().simple());

        let mut fields = vec![
            ("api", "SYNO.FileStation.Upload".to_string()),
            ("version", ver.to_string()),
            ("method", "upload".to_string()),
            ("path", dest_folder.to_string()),
            ("create_parents", "true".to_string()),
            ("overwrite", "true".to_string()),
            ("_sid", sid.to_string()),
        ];
        if let Some(ms) = mtime_ms {
            if ms > 0 {
                fields.push(("mtime", ms.to_string()));
            }
        }

        let mut preamble = Vec::new();
        for (k, v) in fields {
            preamble.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        let file_name = local_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .replace('"', "_");
        // Synology requires `file` to be the final multipart section
        preamble.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        let epilogue = format!("\r\n--{boundary}--\r\n").into_bytes();

        let content_length = preamble.len() as u64 + file_size + epilogue.len() as u64;

        let file = File::open(local_path)
            .await
            .map_err(|e| SynoError::http(500, format!("Open file failed: {e}")))?;

        enum Stage {
            Preamble(Bytes),
            Reading,
            Done,
        }

        let now_secs = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        };
        let last_activity = Arc::new(AtomicI64::new(now_secs()));
        let body_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let last_act_stream = last_activity.clone();
        let body_done_stream = body_done.clone();

        let state = (Stage::Preamble(Bytes::from(preamble)), Some(file), epilogue);
        let body_stream = stream::unfold(state, move |(stage, mut file_opt, epi)| {
            let last_act = last_act_stream.clone();
            let done_flag = body_done_stream.clone();
            async move {
                last_act.store(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0),
                    Ordering::Relaxed,
                );
                match stage {
                    Stage::Preamble(b) => Some((Ok::<Bytes, std::io::Error>(b), (Stage::Reading, file_opt, epi))),
                    Stage::Reading => {
                        let Some(ref mut f) = file_opt else {
                            return None;
                        };
                        let mut buf = vec![0u8; 64 * 1024];
                        match f.read(&mut buf).await {
                            Ok(0) => {
                                done_flag.store(true, Ordering::Relaxed);
                                Some((Ok(Bytes::from(epi.clone())), (Stage::Done, None, epi)))
                            }
                            Ok(n) => {
                                buf.truncate(n);
                                Some((Ok(Bytes::from(buf)), (Stage::Reading, file_opt, epi)))
                            }
                            Err(e) => Some((Err(e), (Stage::Done, None, epi))),
                        }
                    }
                    Stage::Done => None,
                }
            }
        });

        let sid_enc: String = percent_encoding::utf8_percent_encode(
            sid,
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        let url_str = format!("{}/webapi/{api_path}?_sid={sid_enc}", self.base_url);
        let client = self.clients.for_url(&url_str);
        let mut headers = self.build_headers();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
                .map_err(|e| SynoError::network(e.to_string()))?,
        );
        headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&content_length.to_string())
                .map_err(|e| SynoError::network(e.to_string()))?,
        );

        let req_fut = async {
            let resp = client
                .post(&url_str)
                .headers(headers)
                .body(Body::wrap_stream(body_stream))
                .send()
                .await
                .map_err(|e| SynoError::network(format!("Upload error: {}", redact_sid(&e.to_string()))))?;

            let status = resp.status().as_u16();
            let text = tokio::time::timeout(Duration::from_secs(60), resp.text())
                .await
                .map_err(|_| SynoError::network("Upload response timeout"))?
                .map_err(|e| SynoError::network(format!("Upload response error: {}", redact_sid(&e.to_string()))))?;
            Ok::<(u16, String), SynoError>((status, text))
        };

        let watchdog_fut = async {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let idle = now_secs() - last_activity.load(Ordering::Relaxed);
                let limit = if body_done.load(Ordering::Relaxed) { 90 } else { 45 };
                if idle >= limit {
                    return;
                }
            }
        };

        let (status, text) = tokio::select! {
            res = req_fut => res?,
            _ = watchdog_fut => return Err(SynoError::network("Upload stalled (timeout)")),
        };
        let json: Value = serde_json::from_str(&text).map_err(|_| {
            let preview: String = text.chars().take(300).collect();
            SynoError::network(format!("Upload unexpected response ({status}): {preview}"))
        })?;
        Self::check_syno_response(&json, "SYNO.FileStation.Upload")
    }

    pub async fn create_share_link(
        &mut self,
        remote_path: &str,
        password: Option<&str>,
        date_expired: Option<&str>,
    ) -> Result<Value, SynoError> {
        let mut params = vec![("path", remote_path.to_string())];
        if let Some(p) = password {
            if !p.is_empty() {
                params.push(("password", p.to_string()));
            }
        }
        if let Some(d) = date_expired {
            if !d.is_empty() {
                params.push(("date_expired", d.to_string()));
            }
        }
        self.call_api("SYNO.FileStation.Sharing", "create", params, false, 3)
            .await
    }

    pub async fn list_share_links(&mut self) -> Result<Value, SynoError> {
        self.call_api(
            "SYNO.FileStation.Sharing",
            "list",
            vec![("limit", "200".to_string())],
            false,
            3,
        )
        .await
    }

    pub async fn delete_share_link(&mut self, id: &str) -> Result<Value, SynoError> {
        self.call_api(
            "SYNO.FileStation.Sharing",
            "delete",
            vec![("id", id.to_string())],
            false,
            3,
        )
        .await
    }
}

const FORM_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn form_urlencoded(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| {
            let ek: String =
                percent_encoding::utf8_percent_encode(k, FORM_ENCODE_SET).to_string();
            let ev: String =
                percent_encoding::utf8_percent_encode(v, FORM_ENCODE_SET).to_string();
            format!("{ek}={ev}")
        })
        .collect::<Vec<_>>()
        .join("&")
}

#[derive(Clone)]
pub struct SessionManager {
    pub clients: HttpClients,
    pub session: Arc<RwLock<Option<SessionData>>>,
    pub api_info_cache: Arc<RwLock<Option<(String, HashMap<String, ApiMeta>)>>>,
}

impl SessionManager {
    pub async fn init(clients: HttpClients) -> Self {
        let loaded = load_session_file().await;
        Self {
            clients,
            session: Arc::new(RwLock::new(loaded)),
            api_info_cache: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn make_client(&self) -> Result<SynologyClient, SynoError> {
        let sess_opt = self.session.read().await.clone();
        let Some(sess) = sess_opt else {
            return Err(SynoError::http(401, "Not logged in"));
        };
        if sess.sid.is_empty() {
            return Err(SynoError::http(401, "Not logged in"));
        }
        let mut client = SynologyClient::new(self.clients.clone(), &sess.base_url);
        client.sid = Some(sess.sid.clone());
        client.syno_token = sess.syno_token.clone();
        client.cookie_header = sess.cookie_header.clone();
        if let Some((cached_url, cached_info)) = self.api_info_cache.read().await.as_ref() {
            if cached_url == &sess.base_url {
                client.api_info = cached_info.clone();
            }
        }
        Ok(client)
    }

    pub async fn prefer_lan_if_needed(&self) {
        let (qc_id, route, cur_url) = {
            let guard = self.session.read().await;
            let Some(s) = guard.as_ref() else {
                return;
            };
            if s.sid.is_empty() || s.route == "LAN" {
                return;
            }
            let Some(ref qc) = s.qc_id else {
                return;
            };
            (qc.clone(), s.route.clone(), s.base_url.clone())
        };

        if let Ok(resolved) = resolve_quick_connect(&self.clients, &qc_id).await {
            let should_switch = resolved.route == "LAN"
                || (route == "QuickConnect Relay" && resolved.base_url != cur_url);
            if should_switch {
                log_diag(&format!(
                    "route upgraded from {route} ({cur_url}) to {} ({})",
                    resolved.route, resolved.base_url
                ));
                let mut guard = self.session.write().await;
                if let Some(s) = guard.as_mut() {
                    s.base_url = resolved.base_url;
                    s.route = resolved.route;
                    save_session_file(s).await;
                }
                *self.api_info_cache.write().await = None;
            }
        }
    }

    pub async fn with_client<F, Fut, T>(&self, mut f: F) -> Result<T, SynoError>
    where
        F: FnMut(SynologyClient) -> Fut,
        Fut: std::future::Future<Output = Result<T, SynoError>>,
    {
        let mut last_err = SynoError::http(401, "Not logged in");
        for attempt in 0..3u64 {
            let mut candidate_route: Option<RouteResult> = None;
            if attempt > 0 {
                let qc_id = self
                    .session
                    .read()
                    .await
                    .as_ref()
                    .and_then(|s| s.qc_id.clone());
                let Some(qc_id) = qc_id else {
                    break;
                };
                tokio::time::sleep(Duration::from_millis(800 * attempt)).await;
                match resolve_quick_connect(&self.clients, &qc_id).await {
                    Ok(route) => {
                        candidate_route = Some(route);
                    }
                    Err(e) => {
                        log_diag(&format!("with_client attempt {attempt} resolve err: {}", e.message));
                        last_err = e;
                        continue;
                    }
                }
            }

            let mut client = self.make_client().await?;
            if let Some(ref route) = candidate_route {
                if client.base_url != route.base_url {
                    client.base_url = route.base_url.clone();
                    client.api_info.clear();
                }
            }

            let need_info = {
                let cache = self.api_info_cache.read().await;
                cache.as_ref().map(|(u, _)| u != &client.base_url).unwrap_or(true)
            };
            if need_info {
                if let Err(e) = client.load_api_info().await {
                    log_diag(&format!("with_client attempt {attempt} load_api_info err: {}", e.message));
                    last_err = e;
                    if !last_err.is_network_retryable() {
                        if last_err.is_fatal_auth() {
                            *self.session.write().await = None;
                            remove_session_file().await;
                            return Err(SynoError::http(401, "Session expired, please log in again"));
                        }
                        return Err(last_err);
                    }
                    continue;
                }
                *self.api_info_cache.write().await =
                    Some((client.base_url.clone(), client.api_info.clone()));
            }

            match f(client).await {
                Ok(val) => {
                    if let Some(route) = candidate_route {
                        let mut guard = self.session.write().await;
                        if let Some(s) = guard.as_mut() {
                            s.base_url = route.base_url;
                            s.route = route.route;
                            save_session_file(s).await;
                        }
                    }
                    return Ok(val);
                }
                Err(e) => {
                    log_diag(&format!("with_client attempt {attempt} err: {}", e.message));
                    if e.is_fatal_auth() {
                        *self.session.write().await = None;
                        remove_session_file().await;
                        return Err(SynoError::http(401, format!("Session expired ({})", e.message)));
                    }
                    if e.syno_code == Some(105) {
                        return Err(SynoError::http(403, e.message));
                    }
                    // Route itself worked (DSM responded with a file/API error), so persist upgraded route.
                    if !e.is_network_retryable() {
                        if let Some(route) = candidate_route {
                            let mut guard = self.session.write().await;
                            if let Some(s) = guard.as_mut() {
                                s.base_url = route.base_url;
                                s.route = route.route;
                                save_session_file(s).await;
                            }
                        }
                        return Err(e);
                    }
                    let has_qc = self
                        .session
                        .read()
                        .await
                        .as_ref()
                        .and_then(|s| s.qc_id.as_ref())
                        .is_some();
                    if !has_qc {
                        return Err(e);
                    }
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redact_sid_and_error_codes() {
        let raw = "Request error (https://192.168.2.47:52439/webapi/entry.cgi?api=SYNO.FileStation.List&_sid=SECRET123&limit=1000): fail";
        let red = redact_sid(raw);
        assert!(!red.contains("SECRET123"));
        assert!(red.contains("_sid=***&limit=1000"));

        let err = SynoError::api(Some(418), "SYNO.FileStation.Upload");
        assert!(err.message.contains("Illegal name or path"));
        assert!(!err.is_network_retryable());
        assert!(SynoError::network("timeout").is_network_retryable());
        assert!(SynoError::http(502, "bad gateway").is_network_retryable());
        assert!(!SynoError::http(500, "disk full").is_network_retryable());
    }

    #[tokio::test]
    #[ignore]
    async fn test_qc_resolve_live() {
        let clients = HttpClients::new().expect("clients");
        let route = resolve_quick_connect(&clients, "DL-cloud")
            .await
            .expect("resolve DL-cloud");
        println!("Resolved route: {} -> {}", route.route, route.base_url);
        let mut client = SynologyClient::new(clients, &route.base_url);
        client.load_api_info().await.expect("load_api_info");
        assert!(client.api_info.contains_key("SYNO.FileStation.List"));
    }
}
