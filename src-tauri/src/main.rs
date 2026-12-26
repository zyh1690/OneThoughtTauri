#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod store;

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};
use store::{
    AppConfig, ConfigStore, GroupedThoughts, QueryOptions, TagMetadata, Thought,
    ThoughtRepository,
};
use tauri::{Emitter, Manager};
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt as _, Shortcut, ShortcutEvent, ShortcutState};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_autostart::ManagerExt as _;

static APP_STATE_READY: AtomicBool = AtomicBool::new(false);

// ── Logging helpers ──────────────────────────────────────────────────────────

fn log_path() -> std::path::PathBuf {
    std::env::current_exe()
        .map(|p| p.parent().unwrap_or(std::path::Path::new(".")).join("onethought.log"))
        .unwrap_or_else(|_| std::path::PathBuf::from("onethought.log"))
}

fn app_log(msg: &str) {
    use std::fs::OpenOptions;
    let path = log_path();
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let _ = writeln!(f, "[{now}] {msg}");
    }
}

fn init_logging() {
    // Clear previous log on each launch
    let _ = std::fs::remove_file(log_path());
    app_log("=== OneThought 启动 ===");
    app_log(&format!("exe 路径: {:?}", std::env::current_exe().ok()));

    // Install panic hook so crashes are recorded
    std::panic::set_hook(Box::new(|info| {
        app_log(&format!("PANIC: {info}"));
    }));
}

/// Safely truncate a UTF-8 string to at most `max_chars` Unicode characters.
/// Unlike byte-slice `&s[..n]`, this never panics on multi-byte characters.
fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

struct AppState {
    config: ConfigStore,
    thoughts: RwLock<ThoughtRepository>,
    /// Currently registered global hotkey (empty string = none registered)
    active_hotkey: Mutex<String>,
}

fn ensure_dir(p: &std::path::Path) {
    if !p.exists() {
        match std::fs::create_dir_all(p) {
            Ok(_) => app_log(&format!("[ensure_dir] 创建目录成功: {:?}", p)),
            Err(e) => app_log(&format!("[ensure_dir] 创建目录失败: {:?} — {}", p, e)),
        }
    }
}

/// Windows: try to use `folder` for WebView2 user data; returns true if writable.
#[cfg(target_os = "windows")]
fn try_use_webview2_user_data_folder(folder: &std::path::Path, label: &str) -> bool {
    if std::fs::create_dir_all(folder).is_err() {
        app_log(&format!(
            "[WebView2] {} 无法创建 {:?}，跳过该路径",
            label, folder
        ));
        return false;
    }
    let test = folder.join(".onethought_write_test");
    match std::fs::File::create(&test) {
        Ok(_) => {
            let _ = std::fs::remove_file(&test);
            std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", folder);
            app_log(&format!(
                "[WebView2] {} 已设置 WEBVIEW2_USER_DATA_FOLDER = {:?}",
                label, folder
            ));
            true
        }
        Err(e) => {
            app_log(&format!(
                "[WebView2] {} 目录 {:?} 不可写: {}",
                label, folder, e
            ));
            false
        }
    }
}

/// Fallback when exe lives under Program Files (installed MSI/NSIS): user-writable AppData path.
#[cfg(target_os = "windows")]
fn webview2_user_data_fallback() -> std::path::PathBuf {
    std::env::var("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join("com.onethought.tauri")
        .join("WebView2Data")
}

#[tauri::command]
fn backend_ready() -> bool {
    APP_STATE_READY.load(Ordering::Acquire)
}

#[tauri::command]
fn config_get(state: tauri::State<AppState>) -> Result<AppConfig, String> {
    app_log("[config_get] 开始读取配置...");
    let cfg = state.config.get_config();
    app_log(&format!(
        "[config_get] 读取成功: hotkey={:?} llm_mode={:?} llm_enabled={}",
        cfg.hotkey, cfg.llm_mode, cfg.llm_enabled
    ));
    Ok(cfg)
}

#[tauri::command]
fn config_update(state: tauri::State<AppState>, patch: serde_json::Value) -> Result<AppConfig, String> {
    Ok(state.config.update_config(patch))
}

#[tauri::command]
fn thought_create(
    state: tauri::State<AppState>,
    app: tauri::AppHandle,
    payload: ThoughtCreatePayload,
) -> Result<Thought, String> {
    let device = std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string());
    let mut repo = state.thoughts.write().map_err(|e| e.to_string())?;
    let thought = repo.create(
        payload.content,
        payload.tags.unwrap_or_default(),
        payload.source.as_deref().unwrap_or("main_ui"),
        &device,
    );
    drop(repo);
    let _ = app.emit("thought_updated", ());
    Ok(thought)
}

#[derive(serde::Deserialize)]
struct ThoughtCreatePayload {
    content: String,
    tags: Option<Vec<String>>,
    source: Option<String>,
}

#[tauri::command]
fn thought_update(
    state: tauri::State<AppState>,
    app: tauri::AppHandle,
    id: String,
    patch: serde_json::Value,
) -> Result<Option<Thought>, String> {
    let mut repo = state.thoughts.write().map_err(|e| e.to_string())?;
    let out = repo.update(&id, patch);
    drop(repo);
    if out.is_some() {
        let _ = app.emit("thought_updated", ());
    }
    Ok(out)
}

#[tauri::command]
fn thought_archive(
    state: tauri::State<AppState>,
    app: tauri::AppHandle,
    id: String,
    archived: bool,
) -> Result<Option<Thought>, String> {
    let patch = serde_json::json!({ "archived": archived });
    thought_update(state, app, id, patch)
}

#[tauri::command]
fn thought_list(state: tauri::State<AppState>, options: QueryOptions) -> Result<Vec<GroupedThoughts>, String> {
    let repo = state.thoughts.read().map_err(|e| e.to_string())?;
    Ok(repo.query_grouped(&options))
}

#[tauri::command]
fn thought_list_all(state: tauri::State<AppState>) -> Result<Vec<Thought>, String> {
    let repo = state.thoughts.read().map_err(|e| e.to_string())?;
    Ok(repo.get_all())
}

// Quick capture requests tags on focus. Keep sorting and serialization off the window thread.
#[tauri::command(async)]
fn tag_metadata(state: tauri::State<AppState>) -> Result<Vec<TagMetadata>, String> {
    let repo = state.thoughts.read().map_err(|e| e.to_string())?;
    Ok(repo.tag_metadata())
}

#[tauri::command]
fn thought_delete(state: tauri::State<AppState>, app: tauri::AppHandle, id: String) -> Result<bool, String> {
    let mut repo = state.thoughts.write().map_err(|e| e.to_string())?;
    let ok = repo.delete(&id);
    drop(repo);
    if ok {
        let _ = app.emit("thought_updated", ());
    }
    Ok(ok)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThoughtDeleteManyPayload {
    ids: Vec<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteManyResult {
    deleted: usize,
}

#[tauri::command]
fn thought_delete_many(
    state: tauri::State<AppState>,
    app: tauri::AppHandle,
    payload: ThoughtDeleteManyPayload,
) -> Result<DeleteManyResult, String> {
    let mut repo = state.thoughts.write().map_err(|e| e.to_string())?;
    let deleted = repo.delete_many(&payload.ids);
    drop(repo);
    if deleted > 0 {
        let _ = app.emit("thought_updated", ());
    }
    Ok(DeleteManyResult { deleted })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AiSummarizePayload {
    /// "internal" 或 "external"
    llm_mode: String,
    base_url: String,
    api_key: String,
    model: String,
    prompt: String,
    max_tokens: u32,
    timeout_ms: u64,
}

#[tauri::command]
async fn ai_summarize(app: tauri::AppHandle, payload: AiSummarizePayload) -> Result<(), String> {
    let is_internal = payload.llm_mode == "internal";

    // ── 构造请求 URL ─────────────────────────────────────────────────────────
    let url = if is_internal {
        // 行内: {baseUrl}{model}/v1/chat/completions
        // baseUrl 末尾保证有 /，model 两侧不重复 /
        let base = payload.base_url.trim_end_matches('/');
        let model = payload.model.trim_matches('/');
        format!("{}/{}/v1/chat/completions", base, model)
    } else {
        // 行外: 标准 OpenAI 兼容
        format!("{}/chat/completions", payload.base_url.trim_end_matches('/'))
    };

    let auth = format!("Bearer {}", payload.api_key);
    let timeout_ms = payload.timeout_ms;

    // ── 构造请求 Body ─────────────────────────────────────────────────────────
    // 行内: maxTokens 为字符串；行外: max_tokens 为数字。两者都开启 stream。
    let body = if is_internal {
        serde_json::json!({
            "model": payload.model,
            "maxTokens": payload.max_tokens.to_string(),
            "stream": true,
            "messages": [{ "role": "user", "content": payload.prompt }],
        })
    } else {
        serde_json::json!({
            "model": payload.model,
            "messages": [{ "role": "user", "content": payload.prompt }],
            "max_tokens": payload.max_tokens,
            "stream": true,
        })
    };

    app_log(&format!(
        "[AI] mode={} url={} model={} max_tokens={}",
        payload.llm_mode, url, payload.model, payload.max_tokens
    ));

    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_secs(15))
            .timeout_read(std::time::Duration::from_millis(timeout_ms.max(120_000)))
            .build();

        app_log(&format!("[AI] 发起请求: POST {}", url));

        let response = match agent
            .post(&url)
            .set("Authorization", &auth)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json")
            .send_json(body)
        {
            Ok(r) => {
                app_log(&format!("[AI] HTTP {} 响应成功", r.status()));
                r
            }
            Err(ureq::Error::Status(code, r)) => {
                let err_body = r.into_string().unwrap_or_default();
                app_log(&format!("[AI] HTTP {} 错误: {}", code, truncate_chars(&err_body, 500)));
                let _ = app.emit("ai_stream_error", format!("HTTP {}: {}", code, truncate_chars(&err_body, 400)));
                return Ok(());
            }
            Err(e) => {
                app_log(&format!("[AI] 请求失败: {}", e));
                let _ = app.emit("ai_stream_error", format!("请求失败: {}", e));
                return Ok(());
            }
        };

        // ── 行内 / 行外统一使用 SSE 流式处理（格式相同） ────────────────────
        {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(response.into_reader());
            let mut chunk_count = 0usize;
            let mode_label = if is_internal { "行内" } else { "行外" };
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if let Some(data) = line.strip_prefix("data: ") {
                            if data.trim() == "[DONE]" {
                                app_log(&format!("[AI] {}流式完成，共 {} 个 chunk", mode_label, chunk_count));
                                let _ = app.emit("ai_stream_done", ());
                                return Ok(());
                            }
                            if let Ok(json) = serde_json::from_str::<serde_json::Value>(data) {
                                if let Some(content) = json["choices"][0]["delta"]["content"].as_str() {
                                    if !content.is_empty() {
                                        chunk_count += 1;
                                        let _ = app.emit("ai_stream_chunk", content.to_string());
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        app_log(&format!("[AI] 流读取错误: {}", e));
                        let _ = app.emit("ai_stream_error", format!("流读取错误: {}", e));
                        return Ok(());
                    }
                }
            }
            app_log(&format!("[AI] {}流式结束（无 [DONE]），共 {} 个 chunk", mode_label, chunk_count));
            let _ = app.emit("ai_stream_done", ());
        }

        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn tag_remove(state: tauri::State<AppState>, app: tauri::AppHandle, tag_name: String) -> Result<bool, String> {
    let mut repo = state.thoughts.write().map_err(|e| e.to_string())?;
    let updated = repo.remove_tag(&tag_name);
    drop(repo);
    if updated {
        let _ = app.emit("thought_updated", ());
    }
    Ok(updated)
}

fn show_quick_capture(win: &tauri::WebviewWindow) -> tauri::Result<()> {
    if win.is_minimized()? {
        win.unminimize()?;
    }
    win.show()?;
    win.set_focus()?;
    // The foreground HWND and WebView2's keyboard focus are separate.
    #[cfg(windows)]
    win.as_ref().set_focus()?;
    // A repeated shortcut may not produce a new window focus event.
    win.emit_to(win.label(), "quick_capture_activated", ())
}

fn on_quick_capture_shortcut(app: &tauri::AppHandle, _: &Shortcut, event: ShortcutEvent) {
    if event.state() != ShortcutState::Pressed {
        return;
    }
    if let Some(win) = app.get_webview_window("quick_capture") {
        if let Err(error) = show_quick_capture(&win) {
            app_log(&format!("[quick_capture] 唤起失败: {error}"));
        }
    }
}

/// Re-register the global hotkey at runtime. Called after the user saves a new hotkey in Settings.
#[tauri::command]
fn update_hotkey(
    app: tauri::AppHandle,
    state: tauri::State<AppState>,
    new_hotkey: String,
) -> Result<(), String> {
    let mut active = state.active_hotkey.lock().map_err(|e| e.to_string())?;

    // Unregister previous shortcut (ignore errors — e.g. it was never registered)
    if !active.is_empty() {
        let _ = app.global_shortcut().unregister(active.as_str());
    }

    let result = app
        .global_shortcut()
        .on_shortcut(new_hotkey.as_str(), on_quick_capture_shortcut);

    match result {
        Ok(_) => {
            app_log(&format!("热键更新成功: {}", new_hotkey));
            *active = new_hotkey;
            Ok(())
        }
        Err(e) => {
            app_log(&format!("热键更新失败: {:?}", e));
            Err(format!("快捷键「{}」已被其他应用占用，请换一个", new_hotkey))
        }
    }
}

/// Enable or disable launch-at-login. Returns Err with a human-readable message on failure.
#[tauri::command]
fn set_autostart(app: tauri::AppHandle, enable: bool) -> Result<(), String> {
    let mgr = app.autolaunch();
    let result = if enable {
        mgr.enable()
    } else {
        mgr.disable()
    };
    result.map_err(|e| {
        app_log(&format!("开机启动设置失败 (enable={}): {:?}", enable, e));
        format!("开机启动设置失败: {}", e)
    })
}

fn main() {
    init_logging();

    // ── Windows: WebView2 Fixed Version + user data directory ────────────────
    // Never force WEBVIEW2_USER_DATA_FOLDER under Program Files — normal users cannot write there.
    // System WebView2: omit WEBVIEW2_USER_DATA_FOLDER (Edge uses default under %LOCALAPPDATA%).
    // Fixed-version / portable: prefer exe_dir/WebView2Data if writable; else %LOCALAPPDATA%\...\WebView2Data.
    #[cfg(target_os = "windows")]
    {
        let wv2_env = std::env::var("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER").unwrap_or_default();
        app_log(&format!("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER env = {:?}", wv2_env));

        let user_data_already = !std::env::var("WEBVIEW2_USER_DATA_FOLDER")
            .unwrap_or_default()
            .is_empty();
        if user_data_already {
            app_log(&format!(
                "[WebView2] 已存在 WEBVIEW2_USER_DATA_FOLDER = {:?}，沿用用户/脚本设置",
                std::env::var("WEBVIEW2_USER_DATA_FOLDER").ok()
            ));
        }

        let mut using_fixed_runtime = false;

        if wv2_env.is_empty() {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(exe_dir) = exe.parent() {
                    for candidate in &["webview2", "WebView2"] {
                        let p = exe_dir.join(candidate);
                        if p.join("msedgewebview2.exe").exists() {
                            app_log(&format!("[WebView2] 自动检测到固定版运行时: {:?}", p));
                            std::env::set_var("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER", &p);
                            using_fixed_runtime = true;
                            break;
                        }
                    }
                    if !using_fixed_runtime {
                        app_log("[WebView2] 未检测到固定版目录，使用系统已安装的 WebView2 Runtime");
                    }

                    // Only override user data when using fixed runtime (portable) — and only if writable.
                    if using_fixed_runtime && !user_data_already {
                        let portable_data = exe_dir.join("WebView2Data");
                        if !try_use_webview2_user_data_folder(&portable_data, "便携目录") {
                            let fb = webview2_user_data_fallback();
                            let _ = try_use_webview2_user_data_folder(&fb, "AppData 回退");
                        }
                    }
                }
            }
        } else {
            let msedge = std::path::Path::new(&wv2_env).join("msedgewebview2.exe");
            app_log(&format!("msedgewebview2.exe 是否存在: {}", msedge.exists()));
            if !msedge.exists() {
                app_log("警告: msedgewebview2.exe 不存在，请检查 WebView2 路径是否正确！");
                if let Ok(entries) = std::fs::read_dir(&wv2_env) {
                    let names: Vec<_> = entries
                        .filter_map(|e| e.ok().map(|e| e.file_name()))
                        .collect();
                    app_log(&format!("目录内容: {:?}", names));
                }
            } else {
                using_fixed_runtime = true;
                if !user_data_already {
                    let portable_data = std::path::Path::new(&wv2_env)
                        .parent()
                        .unwrap_or(std::path::Path::new("."))
                        .join("WebView2Data");
                    if !try_use_webview2_user_data_folder(&portable_data, "固定版旁目录") {
                        let fb = webview2_user_data_fallback();
                        let _ = try_use_webview2_user_data_folder(&fb, "AppData 回退");
                    }
                }
            }
        }
    }

    app_log("开始构建 Tauri app...");

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // A second instance was launched — focus the existing window instead
            app_log("检测到重复启动，聚焦已有窗口");
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.show();
                let _ = win.set_focus();
            }
        }))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec![])))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            app_log("Tauri setup 开始");

            let data_dir = app
                .path()
                .app_data_dir()
                .expect("app_data_dir");
            app_log(&format!("数据目录: {:?}", data_dir));
            ensure_dir(&data_dir);
            let config_path = data_dir.join("config.json");
            let thoughts_file = data_dir.join("thoughts.jsonl");
            app_log("加载 config 和 thoughts...");
            let config = ConfigStore::new(config_path);
            let repo = ThoughtRepository::load(thoughts_file);

            // Read hotkey before config is moved into AppState
            let hotkey = config.get_config().hotkey;
            app_log(&format!("热键: {:?}", hotkey));

            app.manage(AppState {
                config,
                thoughts: RwLock::new(repo),
                active_hotkey: Mutex::new(String::new()),
            });
            APP_STATE_READY.store(true, Ordering::Release);
            app_log("AppState 已注册，后端命令可用");

            app_log("注册全局快捷键...");
            let shortcut_result = app
                .global_shortcut()
                .on_shortcut(hotkey.as_str(), on_quick_capture_shortcut);
            match shortcut_result {
                Ok(_) => {
                    app_log(&format!("全局快捷键 {} 注册成功", hotkey));
                    // Record the successfully-registered hotkey so update_hotkey can unregister it later
                    if let Ok(mut active) = app.state::<AppState>().active_hotkey.lock() {
                        *active = hotkey.clone();
                    }
                }
                Err(e) => {
                    app_log(&format!(
                        "警告: 全局快捷键 {} 注册失败（已被其他应用占用）: {:?}",
                        hotkey, e
                    ));
                    app_log("提示: 请在「设置」中更改快捷键（例如改为 Alt+T 或 Control+Shift+T）");
                }
            }

            // Apply saved auto-launch preference on every startup
            {
                let cfg = app.state::<AppState>().config.get_config();
                if cfg.auto_launch {
                    let mgr = app.autolaunch();
                    match mgr.enable() {
                        Ok(_) => app_log("开机启动已启用"),
                        Err(e) => app_log(&format!("开机启动启用失败: {:?}", e)),
                    }
                }
            }

            // Hide quick_capture window instead of closing it
            if let Some(qc_win) = app.get_webview_window("quick_capture") {
                let qc_clone = qc_win.clone();
                qc_win.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = qc_clone.hide();
                    }
                });
            }

            // System tray: show/quit menu
            let show_item = MenuItemBuilder::new("显示窗口").id("show").build(app)?;
            let quit_item = MenuItemBuilder::new("退出 OneThought").id("quit").build(app)?;
            let tray_menu = MenuBuilder::new(app).items(&[&show_item, &quit_item]).build()?;

            app_log("构建系统托盘...");
            TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&tray_menu)
                .tooltip("OneThought")
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    // Left-click on tray icon: show/focus the window
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                })
                .build(app)?;

            // Intercept close button: hide to tray instead of quitting
            // Log all window events to diagnose first-run visibility issues
            let main_win = app.get_webview_window("main").unwrap();
            let main_win_clone = main_win.clone();
            main_win.on_window_event(move |event| {
                match event {
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        app_log("[main_win] CloseRequested → 拦截并隐藏到托盘");
                        api.prevent_close();
                        let _ = main_win_clone.hide();
                    }
                    tauri::WindowEvent::Focused(focused) => {
                        app_log(&format!("[main_win] Focused={}", focused));
                    }
                    tauri::WindowEvent::Destroyed => {
                        app_log("[main_win] Destroyed（窗口被销毁）");
                    }
                    tauri::WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                        app_log(&format!("[main_win] ScaleFactorChanged: {:.2}", scale_factor));
                    }
                    _ => {}
                }
            });

            // Explicitly show and focus the main window after all setup is done.
            // This handles cases where WebView2 initialization delays the first paint
            // or a CloseRequested was fired during startup on Windows.
            app_log("[main_win] setup 完成，调用 show() + set_focus()...");
            let _ = main_win.show();
            let _ = main_win.set_focus();
            app_log("[main_win] show() + set_focus() 调用完毕");

            app_log("Tauri setup 完成 ✓");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            backend_ready,
            config_get,
            config_update,
            thought_create,
            thought_update,
            thought_archive,
            thought_list,
            thought_list_all,
            tag_metadata,
            thought_delete,
            thought_delete_many,
            tag_remove,
            ai_summarize,
            update_hotkey,
            set_autostart,
        ])
        .run(tauri::generate_context!())
        .unwrap_or_else(|e| {
            app_log(&format!("Tauri 运行时错误: {:?}", e));
            std::process::exit(1);
        });
    app_log("App 正常退出");
}
