mod autostart;
mod downloads;
mod server;
mod sync;
mod synology;
mod updater;
mod uploads;

use crate::downloads::DownloadManager;
use crate::server::{start_server, AppState};
use crate::sync::SyncManager;
use crate::synology::{HttpClients, SessionManager};
use crate::updater::UpdateManager;
use crate::uploads::UploadManager;
use std::sync::Arc;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, DragDropEvent, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};

fn show_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

pub fn run() {
    let start_minimized = std::env::args().any(|a| a == "--minimized");

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .setup(move |app| {
            let open_item =
                MenuItem::with_id(app, "open", "Открыть NAS Drive", true, None::<&str>)?;
            let sync_item =
                MenuItem::with_id(app, "sync_now", "Синхронизировать все", true, None::<&str>)?;
            let autostart_label = if cfg!(target_os = "macos") {
                "Запускать при входе"
            } else {
                "Запускать с Windows"
            };
            let autostart_item = CheckMenuItem::with_id(
                app,
                "autostart",
                autostart_label,
                true,
                autostart::is_enabled(),
                None::<&str>,
            )?;
            let update_item = MenuItem::with_id(
                app,
                "check_update",
                "Проверить обновления",
                true,
                None::<&str>,
            )?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;

            let menu = Menu::with_items(
                app,
                &[
                    &open_item,
                    &sync_item,
                    &autostart_item,
                    &update_item,
                    &sep,
                    &quit_item,
                ],
            )?;

            let autostart_menu_ref = autostart_item.clone();
            let update_menu_ref = update_item.clone();
            let update_mgr = UpdateManager::init(Arc::new(move |ver| {
                let text = match ver {
                    Some(v) => format!("Обновить до v{v}"),
                    None => "Проверить обновления".to_string(),
                };
                let _ = update_menu_ref.set_text(text);
            }));
            let clients = HttpClients::new().map_err(|e| e.message)?;

            let app_handle = app.handle().clone();
            let update_mgr_srv = update_mgr.clone();
            let (port, sync_mgr, download_mgr, session_mgr) = tauri::async_runtime::block_on(async move {
                let session_mgr = SessionManager::init(clients).await;
                let sync_mgr = SyncManager::init(session_mgr.clone()).await;
                let download_mgr = DownloadManager::init(session_mgr.clone()).await;
                let upload_mgr = UploadManager::new(session_mgr.clone());
                let state = AppState {
                    session_mgr: session_mgr.clone(),
                    sync_mgr: sync_mgr.clone(),
                    download_mgr: download_mgr.clone(),
                    upload_mgr,
                    update_mgr: update_mgr_srv,
                    app_handle,
                    on_autostart_changed: Arc::new(move |enabled| {
                        let _ = autostart_menu_ref.set_checked(enabled);
                    }),
                };
                let port = start_server(state).await?;
                Ok::<_, String>((port, sync_mgr, download_mgr, session_mgr))
            })?;

            let sync_mgr_menu = sync_mgr.clone();
            let sess_mgr_menu = session_mgr.clone();
            let autostart_item_click = autostart_item.clone();
            let update_mgr_menu = update_mgr.clone();

            let tray = TrayIconBuilder::with_id("main-tray")
                .icon(tauri::include_image!("icons/icon.png"))
                .tooltip("NAS Drive")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                })
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "open" => show_main_window(app),
                    "sync_now" => {
                        let sm = sync_mgr_menu.clone();
                        let sess = sess_mgr_menu.clone();
                        tauri::async_runtime::spawn(async move {
                            let logged_in = sess
                                .session
                                .read()
                                .await
                                .as_ref()
                                .map(|s| !s.sid.is_empty())
                                .unwrap_or(false);
                            if !logged_in {
                                return;
                            }
                            let ids: Vec<String> = sm
                                .tasks
                                .read()
                                .await
                                .iter()
                                .filter(|t| t.enabled)
                                .map(|t| t.id.clone())
                                .collect();
                            for id in ids {
                                sm.queue_sync(&id).await;
                            }
                        });
                    }
                    "autostart" => {
                        let target = !autostart::is_enabled();
                        if autostart::set_enabled(target).is_ok() {
                            let _ = autostart_item_click.set_checked(autostart::is_enabled());
                        }
                    }
                    "check_update" => {
                        show_main_window(app);
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.eval("window.openUpdateDialog && window.openUpdateDialog(true)");
                        }
                        let um = update_mgr_menu.clone();
                        tauri::async_runtime::spawn(async move {
                            let _ = um.check().await;
                        });
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;

            // Periodically update tray tooltip while syncing, downloading, or waiting for retry
            let sync_mgr_tip = sync_mgr;
            let dl_mgr_tip = download_mgr;
            let sess_mgr_tip = session_mgr;
            tauri::async_runtime::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(3));
                let mut last_tip = String::new();
                loop {
                    ticker.tick().await;
                    let logged_in = sess_mgr_tip
                        .session
                        .read()
                        .await
                        .as_ref()
                        .map(|s| !s.sid.is_empty())
                        .unwrap_or(false);
                    let dl_active = dl_mgr_tip.active_count().await;
                    let tip = if sync_mgr_tip.is_any_running().await {
                        "NAS Drive — Синхронизация…".to_string()
                    } else if dl_active > 0 {
                        format!("NAS Drive — Загрузки ({dl_active})…")
                    } else if !logged_in {
                        "NAS Drive — требуется вход".to_string()
                    } else if sync_mgr_tip.has_retry_pending().await {
                        "NAS Drive — ошибка сети, ожидание повтора…".to_string()
                    } else {
                        "NAS Drive".to_string()
                    };
                    if tip != last_tip {
                        last_tip = tip.clone();
                        let _ = tray.set_tooltip(Some(tip.as_str()));
                    }
                }
            });

            // Check for GitHub release updates at startup and every 6 hours
            let update_mgr_bg = update_mgr;
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                loop {
                    let _ = update_mgr_bg.check().await;
                    tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
                }
            });

            let url: tauri::Url = format!("http://127.0.0.1:{port}/")
                .parse()
                .map_err(|e| format!("URL parse: {e}"))?;

            let win = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title("NAS Drive")
                .inner_size(1100.0, 760.0)
                .min_inner_size(720.0, 500.0)
                .visible(!start_minimized)
                .build()?;

            let win_clone = win.clone();
            win.on_window_event(move |event| match event {
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = win_clone.hide();
                }
                WindowEvent::DragDrop(ev) => match ev {
                    DragDropEvent::Enter { .. } | DragDropEvent::Over { .. } => {
                        let _ = win_clone
                            .eval("window.onNativeDragEnter && window.onNativeDragEnter()");
                    }
                    DragDropEvent::Leave => {
                        let _ = win_clone
                            .eval("window.onNativeDragLeave && window.onNativeDragLeave()");
                    }
                    DragDropEvent::Drop { paths, .. } => {
                        let strs: Vec<String> = paths
                            .iter()
                            .map(|p| p.to_string_lossy().to_string())
                            .collect();
                        if let Ok(json) = serde_json::to_string(&strs) {
                            let safe = json
                                .replace('\u{2028}', "\\u2028")
                                .replace('\u{2029}', "\\u2029");
                            let _ = win_clone.eval(&format!(
                                "window.onNativeDrop && window.onNativeDrop({safe})"
                            ));
                        }
                    }
                    _ => {}
                },
                _ => {}
            });

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } = event
            {
                show_main_window(app);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}
