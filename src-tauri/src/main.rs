#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

// 桌宠外壳：一个无边框、不抢焦点的透明窗口 + 一个设置窗口。
//
// 前端用 Canvas 绘制画面。原生外壳管理桌宠窗口和设置，
// 采样全局键鼠以驱动按键音效，并把输入快照交给前端。

mod bundle_assets;
mod daily_key_count;
mod desktop_menu;
mod drag;
mod input;
mod input_permission;
mod interaction_log;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod keyboard_sound;
#[cfg(target_os = "macos")]
mod macos_cursor;
#[cfg(target_os = "macos")]
mod macos_quit;
mod pointer_passthrough;
mod settings;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod wheel;

use std::sync::Mutex;
use std::time::Instant;

use input::{InputMonitor, Snapshot};
use serde_json::json;
use settings::Settings;
use tauri::{Manager, State, WebviewWindow};

struct AppState {
    settings: Mutex<Settings>,
    monitor: InputMonitor,
    daily_key_storage: Mutex<daily_key_count::Storage>,
    #[cfg(target_os = "macos")]
    cursor_tracker: Mutex<macos_cursor::CursorTracker>,
    visual_log: Mutex<()>,
    drag: Mutex<Option<drag::Drag>>,
}

/// 前端每帧拉一次。返回的坐标已经换算成窗口内的 CSS 像素。
#[tauri::command]
fn pet_poll(state: State<'_, AppState>, window: WebviewWindow) -> Snapshot {
    let mut snapshot = state.monitor.drain();

    for transition in snapshot.system_privacy_transitions.drain(..) {
        interaction_log::log(
            window.app_handle(),
            if transition.active {
                "system-input-privacy-started"
            } else {
                "system-input-privacy-ended"
            },
            json!({
                "source": "input-sampler",
                "platform": std::env::consts::OS,
                "operationId": transition.episode,
                "result": if transition.active { "protected" } else { "restored" },
                "reason": transition.reason,
                "atMs": transition.at_ms,
            }),
        );
    }

    #[cfg(target_os = "macos")]
    if let Some(transition) = snapshot.keyboard_permission_transition {
        interaction_log::log(
            window.app_handle(),
            "input-monitoring-sampler-status-changed",
            json!({
                "source": "input-sampler",
                "previous": transition.was_granted.map(input_permission::status),
                "result": input_permission::status(transition.granted),
                "elapsedMs": snapshot.now,
            }),
        );
    }

    #[cfg(target_os = "windows")]
    if let Some(transition) = snapshot.windows_cursor_transition {
        interaction_log::log(
            window.app_handle(),
            "windows-input-cursor-availability",
            json!({
                "source": "input-sampler",
                "result": if transition.available { "available" } else { "unavailable" },
                "interruptions": transition.interruptions,
                "elapsedMs": snapshot.now,
            }),
        );
    }

    #[cfg(target_os = "macos")]
    {
        snapshot.cursor = macos_cursor::sample(&window, &state.cursor_tracker, snapshot.now);
    }

    #[cfg(not(target_os = "macos"))]
    if let (Ok(origin), Ok(scale)) = (window.outer_position(), window.scale_factor()) {
        if scale > 0.0 {
            snapshot.cursor.x = (snapshot.cursor.x - origin.x as f64) / scale;
            snapshot.cursor.y = (snapshot.cursor.y - origin.y as f64) / scale;
        }
    }

    snapshot
}

fn apply_desktop_settings(
    window: &WebviewWindow,
    previous: &Settings,
    next: &Settings,
    source: &str,
) -> Result<(), String> {
    let click_through_changed = next.click_through != previous.click_through;
    if click_through_changed && !next.click_through {
        pointer_passthrough::set_full(window, false, source)?;
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    if next.show_menu_bar_icon != previous.show_menu_bar_icon
        || (click_through_changed && next.click_through)
    {
        desktop_menu::set_status_icon(window.app_handle(), next.show_menu_bar_icon, source)
            .map_err(|error| error.to_string())?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = source;

    if click_through_changed && next.click_through {
        pointer_passthrough::set_full(window, true, source)?;
    }
    Ok(())
}

fn update_settings(app: &tauri::AppHandle, mut next: Settings) -> Result<Settings, String> {
    next.normalize_desktop_controls();
    let state = app.state::<AppState>();
    let previous = state
        .settings
        .lock()
        .map_err(|error| error.to_string())?
        .clone();
    if next == previous {
        return Ok(previous);
    }

    let window = app
        .get_webview_window("pet")
        .ok_or("Pet window is unavailable")?;
    let started = Instant::now();
    let desktop_change = next.show_menu_bar_icon != previous.show_menu_bar_icon
        || next.click_through != previous.click_through;
    let result =
        apply_desktop_settings(&window, &previous, &next, "settings").and_then(|_| next.save());
    let rollback = match &result {
        Err(_) if desktop_change => {
            apply_desktop_settings(&window, &next, &previous, "rollback").err()
        }
        _ => None,
    };
    if desktop_change || result.is_err() {
        interaction_log::log(
            app,
            "desktop-settings-finished",
            json!({
                "source": "settings",
                "showMenuBarIcon": next.show_menu_bar_icon,
                "clickThrough": next.click_through,
                "result": if result.is_ok() { "saved" } else { "failed" },
                "error": result.as_ref().err(),
                "rollbackError": rollback,
                "elapsedMs": started.elapsed().as_millis(),
            }),
        );
    }
    result?;
    if next.click_through && !previous.click_through {
        drag::cancel(&window, &state, "click-through");
    }
    *state.settings.lock().map_err(|error| error.to_string())? = next.clone();
    state.monitor.update_settings(&next);
    if next.paused != previous.paused || next.privacy_mode != previous.privacy_mode {
        interaction_log::log(
            app,
            "daily-key-count-policy-changed",
            json!({
                "source": "settings", "paused": next.paused, "privacyMode": next.privacy_mode,
                "result": if next.paused || next.privacy_mode { "paused" } else { "enabled" },
            }),
        );
    }
    Ok(next)
}

#[tauri::command]
async fn pet_update_settings(app: tauri::AppHandle, payload: Settings) -> Result<Settings, String> {
    // 在桌面事件线程依次更新窗口、状态图标和磁盘。
    let (send, mut receive) = tauri::async_runtime::channel(1);
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = send.try_send(update_settings(&handle, payload));
    })
    .map_err(|error| error.to_string())?;
    receive
        .recv()
        .await
        .ok_or_else(|| "Settings update was interrupted".to_owned())?
}

#[tauri::command]
fn pet_settings(state: State<'_, AppState>) -> Settings {
    state
        .settings
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

#[tauri::command]
fn pet_today_key_count(state: State<'_, AppState>) -> Result<u64, String> {
    state.monitor.daily_key_count().map(|count| count.today())
}

#[tauri::command]
fn pet_open_settings(app: tauri::AppHandle) -> Result<(), String> {
    desktop_menu::open_settings(&app, "webview")
}

#[tauri::command]
fn pet_stop(state: State<'_, AppState>, window: WebviewWindow) {
    drag::cancel(&window, &state, "window-unloaded");
    state.monitor.stop();
    daily_key_count::flush(window.app_handle(), "window-unloaded");
    interaction_log::log(
        window.app_handle(),
        "input-monitor-stop-requested",
        json!({ "platform": std::env::consts::OS, "source": "window-unloaded" }),
    );
}

/// Keep a small local log available in release builds, even without WebView devtools.
#[tauri::command]
fn pet_visual_log(
    state: State<'_, AppState>,
    window: WebviewWindow,
    entry: String,
) -> Result<(), String> {
    if !matches!(window.label(), "pet" | "settings")
        || entry.len() > 2048
        || entry.contains(['\n', '\r'])
    {
        return Err("Invalid visual log entry".into());
    }
    interaction_log::append(window.app_handle(), &state, &entry)
}

fn main() {
    let mut context = tauri::generate_context!();
    let settings_entry = bundle_assets::version_settings_entry(&mut context);
    let builder = tauri::Builder::default();
    // Win32 每个进程只能为同类 Raw Input 设备指定一个接收窗口。
    #[cfg(target_os = "windows")]
    let builder = builder.device_event_filter(tauri::DeviceEventFilter::Always);
    builder
        .setup(move |app| {
            let loaded = Settings::load();
            let count_load_started = Instant::now();
            let (daily_key_storage, count_load) = daily_key_count::Storage::load(app.handle());
            let daily_key_count = daily_key_storage.initial_count();
            let count_load_elapsed = count_load_started.elapsed();
            app.manage(Mutex::new(pointer_passthrough::Routing::default()));
            let started = Instant::now();
            let monitor = InputMonitor::start(app.handle(), daily_key_count, &loaded);
            let running = monitor.is_running();
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            let wheel_input = monitor.wheel_input();
            app.manage(AppState {
                settings: Mutex::new(loaded.clone()),
                monitor,
                daily_key_storage: Mutex::new(daily_key_storage),
                #[cfg(target_os = "macos")]
                cursor_tracker: Mutex::new(macos_cursor::CursorTracker::default()),
                visual_log: Mutex::new(()),
                drag: Mutex::new(None),
            });
            interaction_log::log(app.handle(), "daily-key-count-load-finished", json!({
                "source": "startup", "result": count_load.as_ref().copied().unwrap_or("failed"),
                "error": count_load.err(), "elapsedMs": count_load_elapsed.as_millis(),
                "paused": loaded.paused, "privacyMode": loaded.privacy_mode,
            }));
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            app.state::<AppState>()
                .monitor
                .start_keyboard_sound(app.handle(), &loaded);
            interaction_log::log(
                app.handle(),
                "settings-bundle-entry",
                json!({
                    "source": "startup",
                    "version": app.package_info().version.to_string(),
                    "entryBuild": settings_entry.as_deref(),
                    "result": if settings_entry.is_some() { "versioned" } else { "default-entry" },
                }),
            );
            interaction_log::log(
                app.handle(),
                "input-monitor-start",
                json!({
                    "platform": std::env::consts::OS,
                    "source": "startup",
                    "result": if running { "running" } else { "failed" },
                    "elapsedMs": started.elapsed().as_millis(),
                }),
            );
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            wheel::setup(app.handle(), wheel_input);
            desktop_menu::setup(app.handle());

            // Dock 图标的「退出」只隐藏 Dock 图标，真正的退出留在菜单栏。
            #[cfg(target_os = "macos")]
            {
                let gate = macos_quit::install(app.handle());
                interaction_log::log(
                    app.handle(),
                    "quit-gate-setup",
                    json!({
                        "source": "dock",
                        "result": if gate.is_ok() { "armed" } else { "unavailable" },
                        "error": gate.as_ref().err(),
                    }),
                );
            }

            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if desktop_menu::set_status_icon(app.handle(), loaded.show_menu_bar_icon, "startup")
                .is_err() && loaded.click_through
            {
                app.state::<AppState>()
                    .settings.lock().map_err(|error| error.to_string())?
                    .click_through = false;
                interaction_log::log(app.handle(), "desktop-settings-fallback", json!({
                    "source": "startup", "reason": "status-icon-unavailable", "clickThrough": false,
                }));
            }

            // 桌宠窗口始终保持透明置顶且不可聚焦，
            // 这样点它不会把当前正在用的应用切走。
            if let Some(window) = app.get_webview_window("pet") {
                let _ = window.set_always_on_top(true);
                let click_through = app.state::<AppState>()
                    .settings.lock().map_err(|error| error.to_string())?
                    .click_through;
                let _ = pointer_passthrough::set_full(&window, click_through, "startup");
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            pet_poll,
            pet_settings,
            pet_today_key_count,
            pet_update_settings,
            pet_open_settings,
            pointer_passthrough::pet_update_hit_regions,
            input_permission::pet_input_permission,
            input_permission::pet_open_input_monitoring_settings,
            desktop_menu::pet_open_context_menu,
            drag::pet_start_drag,
            drag::pet_move_drag,
            drag::pet_end_drag,
            pet_stop,
            pet_visual_log
        ])
        .build(context)
        .expect("桌宠启动失败")
        .run(|_app, _event| {
            if matches!(_event, tauri::RunEvent::Exit) {
                _app.state::<AppState>().monitor.stop();
                daily_key_count::flush(_app, "exit");
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                wheel::shutdown(_app);
            }
        });
}
