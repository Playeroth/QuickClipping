pub mod capture;
pub mod clipboard;
pub mod commands;
pub mod config;
pub mod media;
pub mod sys;

use capture::CaptureEngine;
use commands::AppState;
use config::{AppSettings, WindowState, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, Size};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

struct SavedWindowState {
    state: Mutex<WindowState>,
    save_gen: AtomicU64,
    saver_running: AtomicBool,
    tray_available: AtomicBool,
}

fn shutdown_app_cleanup(app_handle: &AppHandle) {
    let win_st = app_handle.state::<Arc<SavedWindowState>>();
    let snapshot = *win_st.state.lock().unwrap();
    let _ = snapshot.save_default();
    let st = app_handle.state::<AppState>();
    st.export_cancel.store(true, Ordering::SeqCst);
    st.prebake.lock().unwrap().clear();
    st.capture.lock().unwrap().stop();
    commands::finish_saves_on_exit(app_handle);
    commands::drain_pending_remuxes_on_exit();
}

pub fn register_hotkeys(app: &AppHandle, settings: &AppSettings) -> Result<(), String> {
    // Two overlapping registrations would report each other's hotkeys as already taken
    static REGISTER_LOCK: Mutex<()> = Mutex::new(());
    let _serialized = REGISTER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    let mut failures: Vec<String> = Vec::new();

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
            failures.push(format!("Save Clip ({clip_key}) {}", describe_hotkey_error(&e.to_string())));
        }
    }

    let edit_key = settings.quick_edit_hotkey.clone();
    if !edit_key.trim().is_empty() {
        if let Err(e) = gs.on_shortcut(edit_key.as_str(), |app_handle, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                let state = app_handle.state::<AppState>();
                commands::open_editor_for_latest_or_pending(app_handle, &state);
            }
        }) {
            failures.push(format!("Quick Edit ({edit_key}) {}", describe_hotkey_error(&e.to_string())));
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
            failures.push(format!("Manual Record ({rec_key}) {}", describe_hotkey_error(&e.to_string())));
        }
    }

    if failures.is_empty() {
        commands::set_app_notice(app, None);
        return Ok(());
    }
    let notice = format!(
        "{}. Pick another hotkey in Settings.",
        failures.join("; ")
    );
    eprintln!("[QuickClipping] {notice}");
    commands::set_app_notice(app, Some(notice.clone()));
    Err(notice)
}

fn describe_hotkey_error(error: &str) -> String {
    if error.to_ascii_lowercase().contains("already registered") {
        "is already used by another app or action".to_string()
    } else {
        format!("failed: {error}")
    }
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
        app_notice: Mutex::new(None),
    };

    let initial_window_state = Arc::new(SavedWindowState {
        state: Mutex::new(WindowState::load_default()),
        save_gen: AtomicU64::new(0),
        saver_running: AtomicBool::new(false),
        tray_available: AtomicBool::new(false),
    });

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            sys::focus_main_window(app);
        }))
        .manage(app_state)
        .manage(Arc::clone(&initial_window_state))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .register_asynchronous_uri_scheme_protocol("media", |ctx, req, responder| {
            let origin_header = req
                .headers()
                .get(http::header::ORIGIN)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            if req.method() == http::Method::OPTIONS {
                let mut builder = http::Response::builder()
                    .header(http::header::VARY, "Origin");
                if let Some(origin) =
                    crate::media::protocol::allowed_cors_origin(origin_header.as_deref())
                {
                    builder = builder
                        .status(http::StatusCode::NO_CONTENT)
                        .header(http::header::ACCESS_CONTROL_ALLOW_ORIGIN, origin)
                        .header(http::header::ACCESS_CONTROL_ALLOW_METHODS, "GET, HEAD, OPTIONS")
                        .header(http::header::ACCESS_CONTROL_ALLOW_HEADERS, "Range, Content-Type")
                        .header(
                            http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
                            "Content-Range, Content-Length, Accept-Ranges",
                        );
                } else {
                    builder = builder.status(http::StatusCode::FORBIDDEN);
                }
                responder.respond(builder.body(Vec::new()).unwrap());
                return;
            }
            let app = ctx.app_handle().clone();
            let is_head = req.method() == http::Method::HEAD;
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

            tauri::async_runtime::spawn_blocking(move || {
                let clip_folder = {
                    let state = app.state::<AppState>();
                    let folder = state.settings.lock().unwrap().clip_folder.clone();
                    PathBuf::from(folder)
                };
                let roots = vec![clip_folder];
                let resp = crate::media::protocol::serve_media_request_full(
                    is_head,
                    &uri_pq,
                    range_header.as_deref(),
                    origin_header.as_deref(),
                    &roots,
                );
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

            // When no custom icon is bundled, fall back to Windows' built-in generic app icon
            // so close-to-tray keeps working without any generated artwork.
            #[cfg(has_app_icon)]
            let tray_icon = app
                .default_window_icon()
                .cloned()
                .or_else(sys::load_windows_default_app_icon);
            #[cfg(not(has_app_icon))]
            let tray_icon = sys::load_windows_default_app_icon();

            if let Some(icon) = tray_icon.clone() {
                let tray_res = TrayIconBuilder::new()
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
                                shutdown_app_cleanup(&app_clone);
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
                let ok = tray_res.is_ok();
                if !ok {
                    eprintln!("[QuickClipping] System tray unavailable; closing window will exit");
                }
                handle
                    .state::<Arc<SavedWindowState>>()
                    .tray_available
                    .store(ok, Ordering::SeqCst);
            } else {
                eprintln!("[QuickClipping] No icon available for system tray; closing window will exit");
            }

            let _ = register_hotkeys(handle, &settings);
            config::sync_windows_startup_entry(settings.launch_on_startup);

            let start_minimized = std::env::args().any(|a| a == "--minimized");
            let tray_available = handle
                .state::<Arc<SavedWindowState>>()
                .tray_available
                .load(Ordering::SeqCst);
            if let Some(w) = handle.get_webview_window("main") {
                // Ensure the window/taskbar always displays Windows' built-in generic app icon
                // when no custom icon is bundled (avoiding any transparent placeholder in dev).
                #[cfg(not(has_app_icon))]
                if let Some(icon) = tray_icon {
                    let _ = w.set_icon(icon);
                }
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
                if start_minimized && tray_available {
                    // When auto-launched by Windows at login (`--minimized`), stay hidden in the System Tray
                    let _ = w.hide();
                    sys::set_webview_background(&w, true, false);
                } else if saved.maximized {
                    let _ = w.maximize();
                }
            }

            if settings.buffer_on_startup && settings.has_capture_bind() {
                let app_handle = handle.clone();
                let settings = settings.clone();
                std::thread::spawn(move || {
                    let state = app_handle.state::<AppState>();
                    let started = state.capture.lock().unwrap().start_buffering(&settings);
                    if let Err(e) = started {
                        let notice = format!("Could not start the buffer: {e}");
                        commands::set_app_notice(&app_handle, Some(notice));
                    }
                });
            }

            let clip_folder = PathBuf::from(&settings.clip_folder);
            std::thread::spawn(move || {
                media::library::remove_stale_clip_temps(&clip_folder, std::time::SystemTime::now());
                media::library::remove_old_shares(&clip_folder, std::time::SystemTime::now());
                // The first FFmpeg launch is slow (disk load + antivirus scan). Pay for it now
                // instead of on the first saved clip.
                std::thread::sleep(std::time::Duration::from_secs(3));
                let _ = sys::status_managed(
                    sys::hidden_command_with_priority(sys::ffmpeg_exe(), false).args([
                        "-hide_banner", "-loglevel", "quiet", "-f", "lavfi", "-i",
                        "anullsrc=r=48000:cl=stereo", "-t", "0.05", "-c:a", "aac", "-f", "null",
                        "NUL",
                    ]),
                );
            });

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
                            win_state.save_gen.fetch_add(1, Ordering::SeqCst);
                            if !win_state.saver_running.swap(true, Ordering::SeqCst) {
                                std::thread::spawn(move || loop {
                                    let target_gen = win_state.save_gen.load(Ordering::SeqCst);
                                    std::thread::sleep(std::time::Duration::from_millis(400));
                                    if win_state.save_gen.load(Ordering::SeqCst) == target_gen {
                                        let snapshot = *win_state.state.lock().unwrap();
                                        let _ = snapshot.save_default();
                                        win_state.saver_running.store(false, Ordering::SeqCst);
                                        if win_state.save_gen.load(Ordering::SeqCst) != target_gen
                                            && !win_state.saver_running.swap(true, Ordering::SeqCst)
                                        {
                                            continue;
                                        }
                                        break;
                                    }
                                });
                            }
                        }
                    }
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        let win_state = window.state::<Arc<SavedWindowState>>();
                        if win_state.tray_available.load(Ordering::SeqCst) {
                            let snapshot = *win_state.state.lock().unwrap();
                            let _ = snapshot.save_default();
                            let _ = window.emit("window-hidden-to-tray", ());
                            api.prevent_close();
                            let _ = window.hide();
                            if let Some(w) = window.app_handle().get_webview_window("main") {
                                sys::set_webview_background(&w, true, false);
                            }
                        } else {
                            shutdown_app_cleanup(window.app_handle());
                        }
                    }
                    _ => {}
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::get_app_notice,
            commands::get_total_ram_mb,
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
            commands::get_timeline_waveform,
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
            commands::list_monitors,
        ])
        .run(tauri::generate_context!())
        .expect("error while running QuickClipping");
}
