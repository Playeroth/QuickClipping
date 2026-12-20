pub mod capture;
pub mod clipboard;
pub mod commands;
pub mod config;
pub mod media;
pub mod sys;

use capture::CaptureEngine;
use commands::AppState;
use config::{AppSettings, WindowState, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH};
use media::protocol::serve_media_request;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, LogicalSize, Manager, Size};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

struct SavedWindowState {
    state: Mutex<WindowState>,
    save_gen: AtomicU64,
}

pub fn register_hotkeys(app: &AppHandle, settings: &AppSettings) -> Result<(), String> {
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();

    let clip_key = settings.clip_hotkey.clone();
    if !clip_key.trim().is_empty() {
        if let Err(e) = gs.on_shortcut(clip_key.as_str(), |app_handle, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                let app_clone = app_handle.clone();
                std::thread::spawn(move || {
                    let state = app_clone.state::<AppState>();
                    if let Err(err) = commands::trigger_save_clip(&app_clone, &state) {
                        eprintln!("[QuickClipping] Save clip hotkey failed: {err}");
                    }
                });
            }
        }) {
            eprintln!("[QuickClipping] Failed to register clip hotkey '{clip_key}': {e}");
        }
    }

    let edit_key = settings.quick_edit_hotkey.clone();
    if !edit_key.trim().is_empty() {
        if let Err(e) = gs.on_shortcut(edit_key.as_str(), |app_handle, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                let app_clone = app_handle.clone();
                std::thread::spawn(move || {
                    commands::wait_for_in_flight_saves(std::time::Duration::from_secs(10));
                    let state = app_clone.state::<AppState>();
                    let latest = state
                        .latest_clip_path
                        .lock()
                        .unwrap()
                        .clone()
                        .filter(|p| std::path::Path::new(p).is_file())
                        .or_else(|| {
                            let folder = state.settings.lock().unwrap().clip_folder.clone();
                            commands::find_most_recent_clip_path(std::path::Path::new(&folder))
                        });
                    if let Some(path) = latest {
                        commands::wait_for_pending_remux(std::path::Path::new(&path));
                        commands::open_editor_for_clip(&app_clone, &path);
                    }
                });
            }
        }) {
            eprintln!("[QuickClipping] Failed to register edit hotkey '{edit_key}': {e}");
        }
    }

    let rec_key = settings.manual_record_hotkey.clone();
    if !rec_key.trim().is_empty() {
        if let Err(e) = gs.on_shortcut(rec_key.as_str(), |app_handle, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                let app_clone = app_handle.clone();
                std::thread::spawn(move || {
                    let state = app_clone.state::<AppState>();
                    let _ = commands::toggle_manual_recording_inner(&app_clone, &state);
                });
            }
        }) {
            eprintln!("[QuickClipping] Failed to register manual record hotkey '{rec_key}': {e}");
        }
    }

    Ok(())
}

pub fn run() {
    let initial_settings = AppSettings::load_default();
    let _ = initial_settings.ensure_clip_folder();

    let app_state = AppState {
        settings: Mutex::new(initial_settings.clone()),
        capture: Mutex::new(CaptureEngine::new()),
        latest_clip_path: Mutex::new(None),
        export_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        hotkey_capture_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        prebake: std::sync::Arc::new(Mutex::new(commands::PrebakeSlot::default())),
    };

    let initial_window_state = Arc::new(SavedWindowState {
        state: Mutex::new(WindowState::load_default()),
        save_gen: AtomicU64::new(0),
    });

    tauri::Builder::default()
        .manage(app_state)
        .manage(Arc::clone(&initial_window_state))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .register_asynchronous_uri_scheme_protocol("media", |ctx, req, responder| {
            if req.method() == http::Method::OPTIONS {
                let resp = http::Response::builder()
                    .status(http::StatusCode::NO_CONTENT)
                    .header(http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .header(http::header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS")
                    .header(http::header::ACCESS_CONTROL_ALLOW_HEADERS, "Range, Content-Type")
                    .header(
                        http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
                        "Content-Range, Content-Length, Accept-Ranges",
                    )
                    .body(Vec::new())
                    .unwrap();
                responder.respond(resp);
                return;
            }
            let app = ctx.app_handle().clone();
            let uri_pq = req
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str().to_string())
                .unwrap_or_default();
            let range_header = req
                .headers()
                .get("range")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());

            std::thread::spawn(move || {
                let clip_folder = {
                    let state = app.state::<AppState>();
                    let folder = state.settings.lock().unwrap().clip_folder.clone();
                    PathBuf::from(folder)
                };
                let roots = vec![clip_folder.clone(), clip_folder.join(sys::CACHE_DIR_NAME)];
                let resp = serve_media_request(&uri_pq, range_header.as_deref(), &roots);
                responder.respond(resp);
            });
        })
        .setup(|app| {
            let handle = app.handle();
            let state = handle.state::<AppState>();
            let settings = state.settings.lock().unwrap().clone();

            // System tray setup
            let open_item = MenuItem::with_id(handle, "open", "Open QuickClipping", true, None::<&str>)?;
            let clip_item = MenuItem::with_id(handle, "clip", "Save Instant Clip", true, None::<&str>)?;
            let exit_item = MenuItem::with_id(handle, "exit", "Exit", true, None::<&str>)?;
            let menu = Menu::with_items(handle, &[&open_item, &clip_item, &exit_item])?;

            if let Some(icon) = app.default_window_icon().cloned() {
                let _ = TrayIconBuilder::new()
                    .icon(icon)
                    .menu(&menu)
                    .show_menu_on_left_click(false)
                    .tooltip("QuickClipping")
                    .on_menu_event(|app_handle, event| match event.id.as_ref() {
                        "open" => sys::focus_main_window(app_handle),
                        "clip" => {
                            let app_clone = app_handle.clone();
                            std::thread::spawn(move || {
                                let st = app_clone.state::<AppState>();
                                let _ = commands::trigger_save_clip(&app_clone, &st);
                            });
                        }
                        "exit" => {
                            let app_clone = app_handle.clone();
                            std::thread::spawn(move || {
                                let win_st = app_clone.state::<Arc<SavedWindowState>>();
                                let snapshot = *win_st.state.lock().unwrap();
                                let _ = snapshot.save_default();
                                let st = app_clone.state::<AppState>();
                                st.prebake.lock().unwrap().clear();
                                st.capture.lock().unwrap().stop();
                                commands::drain_pending_remuxes_on_exit();
                                app_clone.exit(0);
                            });
                        }
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            sys::focus_main_window(tray.app_handle());
                        }
                    })
                    .build(app);
            }

            let _ = register_hotkeys(handle, &settings);
            config::sync_windows_startup_entry(settings.launch_on_startup);

            let start_minimized = std::env::args().any(|a| a == "--minimized");
            if let Some(w) = handle.get_webview_window("main") {
                // Restore persisted window size (clamped to current monitor logical bounds)
                let saved = *handle.state::<Arc<SavedWindowState>>().state.lock().unwrap();
                let mut target_w = saved.width as f64;
                let mut target_h = saved.height as f64;
                if let Ok(Some(mon)) = w.current_monitor() {
                    let mon_scale = mon.scale_factor();
                    let mon_logical = mon.size().to_logical::<f64>(mon_scale);
                    if mon_logical.width >= MIN_WINDOW_WIDTH as f64 {
                        target_w = target_w.min(mon_logical.width);
                    }
                    if mon_logical.height >= MIN_WINDOW_HEIGHT as f64 {
                        target_h = target_h.min(mon_logical.height);
                    }
                }
                let _ = w.set_size(Size::Logical(LogicalSize::new(target_w, target_h)));
                if start_minimized {
                    // When auto-launched by Windows at login (`--minimized`), stay hidden in the System Tray
                    let _ = w.hide();
                } else if saved.maximized {
                    let _ = w.maximize();
                }
            }

            if settings.buffer_on_startup && settings.has_capture_bind() {
                let mut cap = state.capture.lock().unwrap();
                let _ = cap.start_buffering(&settings);
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Keep main window alive in the Windows System Tray when closed via the X button
            if window.label() == "main" {
                match event {
                    tauri::WindowEvent::Resized(physical_size) => {
                        if window.is_minimized().unwrap_or(false) {
                            return;
                        }
                        let is_max = window.is_maximized().unwrap_or(false);
                        let win_state = Arc::clone(window.state::<Arc<SavedWindowState>>().inner());
                        let mut changed = false;
                        {
                            let mut guard = win_state.state.lock().unwrap();
                            if is_max {
                                if !guard.maximized {
                                    guard.maximized = true;
                                    changed = true;
                                }
                            } else {
                                let scale = window.scale_factor().unwrap_or(1.0);
                                let logical = physical_size.to_logical::<f64>(scale);
                                let w = logical.width.round() as u32;
                                let h = logical.height.round() as u32;
                                if w >= MIN_WINDOW_WIDTH && h >= MIN_WINDOW_HEIGHT {
                                    let next = WindowState {
                                        width: w,
                                        height: h,
                                        maximized: false,
                                    };
                                    if *guard != next {
                                        *guard = next;
                                        changed = true;
                                    }
                                }
                            }
                        }
                        if changed {
                            let my_gen = win_state.save_gen.fetch_add(1, Ordering::SeqCst) + 1;
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(400));
                                if win_state.save_gen.load(Ordering::SeqCst) == my_gen {
                                    let snapshot = *win_state.state.lock().unwrap();
                                    let _ = snapshot.save_default();
                                }
                            });
                        }
                    }
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        let win_state = window.state::<Arc<SavedWindowState>>();
                        let snapshot = *win_state.state.lock().unwrap();
                        let _ = snapshot.save_default();
                        api.prevent_close();
                        let _ = window.hide();
                    }
                    _ => {}
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::save_settings,
            commands::set_hotkeys_paused,
            commands::start_hotkey_capture,
            commands::stop_hotkey_capture,
            commands::get_capture_status,
            commands::start_buffering,
            commands::stop_capture,
            commands::toggle_manual_recording,
            commands::save_instant_clip,
            commands::open_quick_editor_window,
            commands::list_clips,
            commands::prepare_audio_previews,
            commands::get_timeline_filmstrip,
            commands::preview_compression_plan,
            commands::prebake_export,
            commands::clear_prebake,
            commands::export_clip,
            commands::cancel_export,
            commands::copy_clip_to_clipboard,
            commands::delete_clip_file,
            commands::restore_clip_file,
            commands::reveal_clip_in_explorer,
            commands::list_audio_devices,
        ])
        .run(tauri::generate_context!())
        .expect("error while running QuickClipping");
}
