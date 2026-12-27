//! 知识悬浮搜索 —— uTools 风格的本地知识库常驻置顶检索窗（逻辑主体）
//!
//! 形态：折叠时仅一条搜索框高度，检索时向下展开结果面板；
//! 全局快捷键唤起/隐藏，失焦自动隐藏（钉住模式除外）。
//! 检索：Tantivy BM25 + jieba 分词 + 持久化索引 + 同义词改写（纯离线）。

pub mod ai;
pub mod apps;
pub mod http_api;
pub mod logging;
pub mod config;
pub mod matching;
pub mod scope;
pub mod engine;
pub mod gitsync;
pub mod indexer;
pub mod selection;
pub mod safe_path;
pub mod webdav;

#[cfg(test)]
mod search_tests;

use config::Config;
use engine::{Engine, SearchResponse, StatsDetail};
use indexer::Stats;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, SystemTime};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

/// 折叠（仅搜索框）/ 展开（含结果面板）的窗口逻辑高度
const COLLAPSED_H: f64 = 76.0;

struct AppState {
    engine: Arc<Engine>,
    cfg: Mutex<Config>,
    /// 原生目录选择对话框打开期间禁止失焦隐藏
    dialog_open: AtomicBool,
    /// 文件监听句柄与泵线程：替换或零根时释放句柄并等待旧线程退出
    watcher: Mutex<Option<WatcherSession>>,
    /// 串行化索引同步与监听会话替换，零根必须先停旧监听再清索引
    sync_lock: Mutex<()>,
    /// 监听回调与 reconcile 竞争时保留事件，当前扫描结束后必须补扫
    watcher_resync: AtomicBool,
    /// 配置读取失败时默认空 roots 不是权威零根状态，禁止据此清索引
    config_loaded: AtomicBool,
    /// git 操作互斥（克隆/拉取串行，防定时与手动并发冲突）
    git_lock: Mutex<()>,
    /// WebDAV 同步互斥
    webdav_lock: Mutex<()>,
    /// 开始菜单应用列表缓存（首次搜索时惰性构建）
    apps_cache: Mutex<Option<Vec<apps::AppHit>>>,
    /// 划词采集互斥：慢速 COM/剪贴板操作不阻塞快捷键线程；忙碌期间记录最新重试请求
    selection_control: Mutex<SelectionControl>,
    /// WebView 监听器就绪前到达的划词结果或失败提示（按到达顺序派发）
    pending_selection: Mutex<VecDeque<SelectionOutcome>>,
    /// 注册失败等启动警告，待前端就绪后展示
    startup_warning: Mutex<Option<String>>,
    /// 托盘「钉住模式」勾选项：配置在别处改变钉住时回写勾选态（None = 托盘尚未创建）。
    /// `tauri::menu` 的默认运行时泛型只作用于内部包装类型，字段上必须显式写 `<Wry>`。
    tray_pin: Mutex<Option<CheckMenuItem<tauri::Wry>>>,
}

enum SelectionOutcome {
    Captured(selection::CaptureResult),
    Failed(String),
}

#[derive(Default)]
struct SelectionControl {
    busy: bool,
    latest_id: u64,
}

/// 拖动节流：窗口移动事件的保存间隔
static LAST_SAVE_MS: AtomicU64 = AtomicU64::new(0);
/// 最新窗口位置（物理像素），供退出时兜底保存
static LAST_X: AtomicI64 = AtomicI64::new(i64::MIN);
static LAST_Y: AtomicI64 = AtomicI64::new(i64::MIN);
/// 前端就绪信号：窗口默认隐藏，前端加载完成后调用 frontend_ready 再显示；
/// 防止 webview 未渲染完成的黑屏/空窗闪烁
static FRONTEND_SHOWN: AtomicBool = AtomicBool::new(false);
/// 仅前端监听器注册完成后为 true；3 秒兜底显窗不得提前放行划词事件。
static FRONTEND_READY: AtomicBool = AtomicBool::new(false);
/// 划词事件单调递增请求号；忙碌期间的新触发会要求丢弃旧结果并重采集。
static NEXT_SELECTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize)]
struct PickResult {
    dir: Option<String>,
    /// 追加后的完整目录列表
    dirs: Vec<String>,
    stats: Option<Stats>,
    error: Option<String>,
}

#[derive(Serialize)]
struct ContextResult {
    content: String,
    start_line: usize,
    end_line: usize,
    match_line: usize,
}

/// 后台执行一次多根同步并推送统计
/// 开机自启：HKCU Run 注册表项（零依赖，指向当前 exe）
const AUTOSTART_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_NAME: &str = "KnowledgeDock";

fn autostart_enabled() -> bool {
    std::process::Command::new("reg")
        .args(["query", AUTOSTART_RUN_KEY, "/v", AUTOSTART_NAME])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn set_autostart(enable: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("取 exe 路径失败: {e}"))?;
    let quoted = format!("\"{}\"", exe.to_string_lossy());
    // reg 以非零退出码表示失败；调用方依赖这里的结果回退托盘勾选态
    let output = if enable {
        std::process::Command::new("reg")
            .args(["add", AUTOSTART_RUN_KEY, "/v", AUTOSTART_NAME, "/t", "REG_SZ", "/d", &quoted, "/f"])
            .output()
            .map_err(|e| format!("写入注册表失败: {e}"))?
    } else {
        std::process::Command::new("reg")
            .args(["delete", AUTOSTART_RUN_KEY, "/v", AUTOSTART_NAME, "/f"])
            .output()
            .map_err(|e| format!("删除注册表项失败: {e}"))?
    };
    if output.status.success() {
        Ok(())
    } else {
        let action = if enable { "写入注册表" } else { "删除注册表项" };
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!("{action}失败: {detail}"))
    }
}

fn sync_roots_snapshot(app: &AppHandle) -> Result<Stats, String> {
    let state: State<AppState> = app.state();
    let (roots, scope) = {
        let cfg = state.cfg.lock().expect("cfg lock");
        (cfg.root_specs(), cfg.scope.clone())
    };
    state.engine.sync_roots(&roots, &scope)
}

fn sync_until_quiet<F>(pending: &AtomicBool, mut sync: F) -> Result<Stats, String>
where
    F: FnMut() -> Result<Stats, String>,
{
    loop {
        let stats = sync()?;
        if !pending.swap(false, Ordering::SeqCst) {
            return Ok(stats);
        }
    }
}

/// 所有同步入口共用的完成日志：启动、托盘菜单、watcher 与手动重新扫描都不得缺席（基线 §7）
fn log_sync_done(stats: &Stats) {
    kdlog!(info, "engine", "同步完成 docs={} blocks={} updated={} removed={} {}ms", stats.docs, stats.chunks, stats.updated, stats.removed, stats.duration_ms);
}

/// watcher 回调只同步索引，不能替换自身所在的泵线程。
fn sync_and_emit(app: &AppHandle) {
    let state: State<AppState> = app.state();
    let Ok(_sync_guard) = state.sync_lock.try_lock() else {
        state.watcher_resync.store(true, Ordering::SeqCst);
        return;
    };
    state.watcher_resync.store(false, Ordering::SeqCst);
    let roots = state.cfg.lock().expect("cfg lock").root_specs().len();
    kdlog!(info, "engine", "重新扫描开始（{} 根）", roots);
    match sync_until_quiet(&state.watcher_resync, || sync_roots_snapshot(app)) {
        Ok(stats) => {
            log_sync_done(&stats);
            let _ = app.emit("index-updated", &stats);
        }
        Err(e) => {
            let _ = app.emit("index-error", e);
        }
    }
}

/// 根配置变更统一走此入口：先停旧监听，非空根先建新监听再扫描，零根直接清空。
fn sync_and_reconcile(app: &AppHandle) -> Result<Stats, String> {
    let state: State<AppState> = app.state();
    loop {
        let stats = {
            let _sync_guard = state.sync_lock.lock().expect("sync lock");
            let (roots, scope) = {
                let cfg = state.cfg.lock().expect("cfg lock");
                (cfg.root_specs(), cfg.scope.clone())
            };
            if roots.is_empty() && !state.config_loaded.load(Ordering::SeqCst) {
                return Err("配置未成功加载，拒绝按零根清空索引".into());
            }
            if !roots.is_empty() {
                state.config_loaded.store(true, Ordering::SeqCst);
            }
            stop_watchers(app);
            state.watcher_resync.store(false, Ordering::SeqCst);
            if !roots.is_empty() {
                start_watchers(app, &roots);
            }
            sync_until_quiet(&state.watcher_resync, || {
                state.engine.sync_roots(&roots, &scope)
            })?
        };
        if !state.watcher_resync.swap(false, Ordering::SeqCst) {
            return Ok(stats);
        }
    }
}

fn sync_and_reconcile_emit(app: &AppHandle) {
    match sync_and_reconcile(app) {
        Ok(stats) => {
            log_sync_done(&stats);
            let _ = app.emit("index-updated", &stats);
        }
        Err(e) => {
            let _ = app.emit("index-error", e);
        }
    }
}

struct WatcherSession {
    watcher: RecommendedWatcher,
    pump: std::thread::JoinHandle<()>,
}

impl WatcherSession {
    fn stop(self) -> bool {
        drop(self.watcher);
        self.pump.join().is_ok()
    }
}

fn stop_watchers(app: &AppHandle) {
    let previous = app.state::<AppState>().watcher.lock().expect("watcher lock").take();
    if let Some(previous) = previous {
        if !previous.stop() {
            kdlog!(warn, "watcher", "旧监听泵线程异常退出");
        }
    }
}

fn spawn_watcher_pump<F>(
    rx: std::sync::mpsc::Receiver<Result<notify::Event, notify::Error>>,
    mut on_debounce: F,
) -> std::thread::JoinHandle<()>
where
    F: FnMut() + Send + 'static,
{
    std::thread::spawn(move || {
        loop {
            match rx.recv() {
                Ok(Ok(_)) => {}
                Ok(Err(_)) => continue,
                Err(_) => return,
            }
            loop {
                match rx.recv_timeout(Duration::from_millis(900)) {
                    Ok(Ok(_)) => continue,
                    Ok(Err(_)) => continue,
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            on_debounce();
        }
    })
}

/// 启动/替换文件监听：一个 watcher 监听全部知识库根；零根释放旧句柄并等待泵线程退出。
fn start_watchers(app: &AppHandle, roots: &[crate::scope::RootSpec]) {
    let state: State<AppState> = app.state();
    if roots.is_empty() {
        stop_watchers(app);
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let mut watcher = match notify::recommended_watcher(tx) {
        Ok(w) => w,
        Err(e) => {
            kdlog!(warn, "watcher", "创建文件监听失败: {e}");
            stop_watchers(app);
            return;
        }
    };
    // 单根失败容错：某根不可监听只跳过该根，不能放弃其余根
    let mut watched_any = false;
    for spec in roots {
        if watcher.watch(&spec.path, RecursiveMode::Recursive).is_ok() {
            watched_any = true;
        } else {
            kdlog!(warn, "watcher", "跳过不可监听的知识库根: {}", spec.path.display());
        }
    }
    if !watched_any {
        drop(watcher);
        stop_watchers(app);
        return;
    }

    let handle = app.clone();
    let session = WatcherSession {
        watcher,
        pump: spawn_watcher_pump(rx, move || sync_and_emit(&handle)),
    };
    let previous = state.watcher.lock().expect("watcher lock").replace(session);
    if let Some(previous) = previous {
        if !previous.stop() {
            kdlog!(warn, "watcher", "旧监听泵线程异常退出");
        }
    }
}

/// 显示窗口当前的前端形态并聚焦；窗口高度统一由前端 `update_view()` 驱动。
fn show_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.set_focus();
    }
}

fn reveal(app: &AppHandle) {
    show_main_window(app);
    // 普通显隐才复位；划词事件必须先于任何 ui-reset 到达。
    let _ = app.emit("ui-reset", ());
}

fn reveal_selection(app: &AppHandle) {
    show_main_window(app);
}

fn toggle_visible(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        let focused = win.is_focused().unwrap_or(false);
        // uTools 语义：可见且聚焦 → 隐藏；可见但未聚焦 → 拉到前台；隐藏 → 唤起
        if visible && focused {
            let _ = win.hide();
        } else {
            reveal(app);
        }
    }
}

fn shortcut_or_default(value: &str, default: &str) -> String {
    let value = value.trim();
    if value.is_empty() { default.to_string() } else { value.to_string() }
}

fn normalize_shortcut_config(cfg: &mut Config) {
    cfg.shortcut = shortcut_or_default(&cfg.shortcut, config::DEFAULT_SHORTCUT);
    cfg.selection_shortcut = shortcut_or_default(
        &cfg.selection_shortcut,
        config::DEFAULT_SELECTION_SHORTCUT,
    );
}

fn shortcuts_conflict(cfg: &Config) -> bool {
    let main = shortcut_or_default(&cfg.shortcut, config::DEFAULT_SHORTCUT);
    let selection = shortcut_or_default(
        &cfg.selection_shortcut,
        config::DEFAULT_SELECTION_SHORTCUT,
    );
    cfg.selection_search_enabled && main.eq_ignore_ascii_case(&selection)
}

/// 注册完整快捷键集合；任一步失败都不保留半套绑定。
fn register_shortcuts(app: &AppHandle, cfg: &Config) -> Result<(), String> {
    if shortcuts_conflict(cfg) {
        return Err("划词搜索快捷键不能与窗口显隐快捷键相同".into());
    }
    let main = shortcut_or_default(&cfg.shortcut, config::DEFAULT_SHORTCUT);
    let selection = shortcut_or_default(
        &cfg.selection_shortcut,
        config::DEFAULT_SELECTION_SHORTCUT,
    );
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    gs.on_shortcut(main.to_lowercase().as_str(), |app, _sc, event| {
        if event.state == ShortcutState::Pressed {
            toggle_visible(app);
        }
    })
    .map_err(|e| format!("窗口快捷键「{main}」注册失败: {e}"))?;
    if cfg.selection_search_enabled {
        gs.on_shortcut(selection.to_lowercase().as_str(), |app, _sc, event| {
            if event.state == ShortcutState::Pressed {
                begin_selection_capture(app);
            }
        })
        .map_err(|e| format!("划词快捷键「{selection}」注册失败: {e}"))?;
    }
    Ok(())
}

/// 换绑失败时恢复旧配置，避免设置保存失败却丢掉原有快捷键。
fn apply_shortcuts(app: &AppHandle, cfg: &Config) -> Result<(), String> {
    let previous = {
        let state: State<AppState> = app.state();
        let cfg = state.cfg.lock().expect("cfg lock");
        cfg.clone()
    };
    if let Err(e) = register_shortcuts(app, cfg) {
        let rollback = register_shortcuts(app, &previous).or_else(|_| {
            // 旧配置本身损坏时也至少恢复默认显隐键，不留下半套绑定。
            let mut fallback = previous;
            fallback.selection_search_enabled = false;
            fallback.shortcut = config::DEFAULT_SHORTCUT.to_string();
            register_shortcuts(app, &fallback)
        });
        kdlog!(warn, "shortcut", "快捷键换绑失败: {e}; 回滚={rollback:?}");
        return Err(e);
    }
    Ok(())
}

fn emit_selection_outcome(app: &AppHandle, outcome: SelectionOutcome) {
    match outcome {
        SelectionOutcome::Captured(result) => {
            let _ = app.emit("selection-search", &result);
        }
        SelectionOutcome::Failed(message) => {
            let _ = app.emit("selection-search-error", &message);
        }
    }
}

fn dispatch_selection(app: &AppHandle, outcome: SelectionOutcome) {
    let state: State<AppState> = app.state();
    // 从 ready 判定到 emit 全程持锁，避免 frontend_ready 与迟到的旧选区交错。
    let mut pending = state.pending_selection.lock().expect("pending selection lock");
    if !FRONTEND_READY.load(Ordering::SeqCst) {
        pending.push_back(outcome);
        return;
    }
    // 失败也必须显窗，否则隐藏状态下的提示会无人看见。
    reveal_selection(app);
    emit_selection_outcome(app, outcome);
}

fn latest_selection_retry(control: &mut SelectionControl, current_id: u64) -> Option<u64> {
    (control.latest_id != current_id).then_some(control.latest_id)
}

fn begin_selection_capture(app: &AppHandle) {
    let (enabled, fallback) = {
        let state: State<AppState> = app.state();
        let cfg = state.cfg.lock().expect("cfg lock");
        (cfg.selection_search_enabled, cfg.selection_clipboard_fallback)
    };
    if !enabled {
        return;
    }
    let request_id = NEXT_SELECTION_ID.fetch_add(1, Ordering::SeqCst).max(1);
    {
        let state: State<AppState> = app.state();
        let mut control = state.selection_control.lock().expect("selection control lock");
        control.latest_id = request_id;
        if control.busy {
            // 不阻塞快捷键线程；当前采集完成后只重读最新选区，旧结果直接丢弃。
            return;
        }
        control.busy = true;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let mut current_id = request_id;
        loop {
            let result = selection::capture(fallback);
            let state: State<AppState> = app.state();
            let mut control = state.selection_control.lock().expect("selection control lock");
            if let Some(latest_id) = latest_selection_retry(&mut control, current_id) {
                current_id = latest_id;
                drop(control);
                continue;
            }
            let outcome = match result {
                Ok(mut result) => {
                    result.request_id = current_id;
                    SelectionOutcome::Captured(result)
                }
                Err(e) => SelectionOutcome::Failed(e),
            };
            // 持锁派发，确保后续触发不会在旧结果 emit 之前启动新采集。
            dispatch_selection(&app, outcome);
            control.busy = false;
            return;
        }
    });
}

#[derive(Clone, Copy, Debug)]
struct ScreenArea {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// 选择与窗口重叠最多的工作区，同时限制宽高并把完整窗口移入该工作区。
fn fit_window_to_area(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    areas: &[ScreenArea],
) -> Option<(i32, i32, u32, u32)> {
    if areas.is_empty() || width == 0 || height == 0 {
        return None;
    }
    let mut best = 0usize;
    let mut best_overlap = -1i64;
    for (index, area) in areas.iter().enumerate() {
        let left = (x as i64).max(area.x as i64);
        let top = (y as i64).max(area.y as i64);
        let right = (x as i64 + width as i64).min(area.x as i64 + area.width as i64);
        let bottom = (y as i64 + height as i64).min(area.y as i64 + area.height as i64);
        let overlap = (right - left).max(0) * (bottom - top).max(0);
        if overlap > best_overlap {
            best = index;
            best_overlap = overlap;
        }
    }
    let area = areas[best];
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let fitted_width = width.min(area.width).max(1);
    let fitted_height = height.min(area.height).max(1);
    let max_x = area.x as i64 + area.width as i64 - fitted_width as i64;
    let max_y = area.y as i64 + area.height as i64 - fitted_height as i64;
    let fitted_x = (x as i64).clamp(area.x as i64, max_x) as i32;
    let fitted_y = (y as i64).clamp(area.y as i64, max_y) as i32;
    Some((fitted_x, fitted_y, fitted_width, fitted_height))
}

/// 展开后按当前显示器工作区约束宽高与位置，避免底部或跨屏裁切。
fn clamp_into_monitor(app: &AppHandle) {
    let (Some(win), Ok(monitors)) = (
        app.get_webview_window("main"),
        app.available_monitors(),
    ) else { return };
    let (Ok(pos), Ok(size)) = (win.outer_position(), win.outer_size()) else { return };
    let areas: Vec<ScreenArea> = monitors
        .iter()
        .map(|monitor| {
            let position = monitor.work_area().position;
            let work_size = monitor.work_area().size;
            ScreenArea {
                x: position.x,
                y: position.y,
                width: work_size.width,
                height: work_size.height,
            }
        })
        .collect();
    let Some((x, y, width, height)) =
        fit_window_to_area(pos.x, pos.y, size.width, size.height, &areas)
    else { return };
    if width != size.width || height != size.height {
        let _ = win.set_size(tauri::PhysicalSize::new(width, height));
    }
    if x != pos.x || y != pos.y {
        let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
    }
}

// ---------------- Tauri 命令 ----------------

/// 整体替换运行时配置，并让托盘「钉住模式」勾选态跟随实际配置。
fn store_runtime_cfg(app: &AppHandle, cfg: Config) {
    let state: State<AppState> = app.state();
    let pinned = cfg.pin_mode;
    *state.cfg.lock().expect("cfg lock") = cfg;
    sync_tray_pin(app, pinned);
}

/// muda 在点击勾选项时自行翻转，但设置页保存、导入、一键修复等路径改变钉住后不会通知托盘，必须回写。
fn sync_tray_pin(app: &AppHandle, pinned: bool) {
    let item = app.state::<AppState>().tray_pin.lock().expect("tray pin lock").as_ref().cloned();
    if let Some(item) = item {
        if let Err(e) = item.set_checked(pinned) {
            kdlog!(warn, "tray", "更新「钉住模式」勾选态失败: {e}");
        }
    }
}

/// 本次保存是否会真正尝试换绑：主快捷键变化，或已启用的划词搜索开关/快捷键变化。
/// 当前值归一化后再比较；只有“有变化”时才允许注册失败拒绝保存。
fn shortcuts_changed(current: &Config, next: &Config) -> bool {
    let mut current = current.clone();
    normalize_shortcut_config(&mut current);
    let main_changed = current.shortcut != next.shortcut;
    let selection_relevant = next.selection_search_enabled
        && (current.selection_search_enabled != next.selection_search_enabled
            || current.selection_shortcut != next.selection_shortcut);
    main_changed || selection_relevant
}

/// 换绑快捷键。快捷键配置确有变化时，失败即返回错误并保持旧配置与旧键；
/// 未变化时容忍失败并提示——启动回退已接受「无可用键」（如 Alt+Space 被其它程序占用），
/// 保存无关设置不得因此被拒。
fn rebind_shortcuts(app: &AppHandle, next: &Config) -> Result<(), String> {
    let shortcut_change = {
        let state: State<AppState> = app.state();
        let current = state.cfg.lock().expect("cfg lock");
        shortcuts_changed(&current, next)
    };
    let Err(e) = apply_shortcuts(app, next) else {
        return Ok(());
    };
    if shortcut_change {
        return Err(format!("快捷键注册失败: {e}"));
    }
    kdlog!(warn, "shortcut", "快捷键配置未变化，本次注册失败但不阻塞保存: {e}");
    let _ = app.emit(
        "app-warning",
        format!("快捷键「{}」当前不可用：{e}。本次更改已保存；请更换快捷键，或关闭占用程序后重启", next.shortcut),
    );
    Ok(())
}

fn save_locked_runtime_config(app: &AppHandle, cfg: &mut Config) {
    if app.state::<AppState>().config_loaded.load(Ordering::SeqCst) {
        config::save(app, cfg);
    }
}

fn require_config_loaded(state: &State<'_, AppState>) -> Result<(), String> {
    if state.config_loaded.load(Ordering::SeqCst) {
        Ok(())
    } else {
        Err("配置加载失败，请先修复或重新导入 config.json".into())
    }
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Config {
    state.cfg.lock().expect("cfg lock").clone()
}

#[tauri::command]
fn save_config(app: AppHandle, cfg: Config, state: State<'_, AppState>) -> Result<Config, String> {
    let mut cfg = cfg;
    if !(320.0..=1600.0).contains(&cfg.width) {
        cfg.width = config::DEFAULT_WIDTH;
    }
    normalize_shortcut_config(&mut cfg);
    let config_was_loaded = state.config_loaded.load(Ordering::SeqCst);
    let roots_or_scope_changed = {
        let current = state.cfg.lock().expect("cfg lock");
        current.roots != cfg.roots || current.scope != cfg.scope
    };
    // 安全校验必须先于快捷键注册、AppState 更新与任何落盘副作用。
    cfg.validate()?;
    // 换绑快捷键；未变化时注册失败不拒绝保存（热键被其它程序占用的场景）
    rebind_shortcuts(&app, &cfg)?;
    store_runtime_cfg(&app, cfg.clone());
    config::save(&app, &cfg);
    state.config_loaded.store(true, Ordering::SeqCst);
    // 自动备份轮换
    let bdir = app.path().app_config_dir().unwrap_or_default().join("config-backups");
    let _ = std::fs::create_dir_all(&bdir);
    if let Ok(cur) = std::fs::read_to_string(app.path().app_config_dir().unwrap_or_default().join("config.json")) {
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = std::fs::write(bdir.join(format!("config-{ts}.json")), cur);
        let mut bs: Vec<String> = std::fs::read_dir(&bdir).map(|entries| entries.filter_map(|e| e.ok()).filter_map(|e| e.file_name().to_str().map(String::from)).collect()).unwrap_or_default();
        bs.sort();
        while bs.len() > 5 { let _ = std::fs::remove_file(bdir.join(&bs[0])); bs.remove(0); }
    }
    if roots_or_scope_changed || !config_was_loaded {
        sync_and_reconcile_emit(&app);
    }
    Ok(cfg)
}

/// 前端驱动窗口折叠/展开（WebView2 命中测试是窗口级的，
/// 采用动态调高代替固定大窗+局部穿透）
#[tauri::command]
fn ui_mode(app: AppHandle, mode: String, state: State<'_, AppState>) {
    let cfg = state.cfg.lock().expect("cfg lock").clone();
    let width = cfg.width;
    let height = if mode == "expanded" { cfg.expanded_h.clamp(200.0, 1400.0) } else { COLLAPSED_H };
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_size(tauri::LogicalSize::new(width, height));
        clamp_into_monitor(&app);
    }
}

#[tauri::command]
fn search(
    q: String,
    type_filter: Option<String>,
    root_filter: Option<String>,
    limit: Option<usize>,
    literal: Option<bool>,
    state: State<'_, AppState>,
) -> SearchResponse {
    let start = std::time::Instant::now();
    let limit = limit.unwrap_or_else(searchLimit);
    let mut resp = if literal.unwrap_or(false) {
        state.engine.search_literal(
            &q,
            limit,
            type_filter.as_deref(),
            root_filter.as_deref(),
        )
    } else {
        state.engine.search(
            &q,
            limit,
            type_filter.as_deref(),
            root_filter.as_deref(),
        )
    };
    resp.duration_ms = start.elapsed().as_millis() as u64;
    resp
}

fn searchLimit() -> usize { 50 }

/// 添加搜索记录到历史（去重、最新在前、最多 20 条），返回更新后的历史
#[tauri::command]
fn add_search_history(q: String, app: AppHandle, state: State<'_, AppState>) -> Vec<String> {
    let q = q.trim().to_string();
    let mut cfg = state.cfg.lock().expect("cfg lock");
    if !q.is_empty() {
        cfg.search_history.retain(|h| h != &q);
        cfg.search_history.insert(0, q);
        cfg.search_history.truncate(20);
    }
    let history = cfg.search_history.clone();
    save_locked_runtime_config(&app, &mut cfg);
    history
}

/// 获取搜索历史
#[tauri::command]
fn get_search_history(state: State<'_, AppState>) -> Vec<String> {
    state.cfg.lock().expect("cfg lock").search_history.clone()
}

/// 清空搜索历史
#[tauri::command]
fn clear_search_history(app: AppHandle, state: State<'_, AppState>) {
    let mut cfg = state.cfg.lock().expect("cfg lock");
    cfg.search_history.clear();
    save_locked_runtime_config(&app, &mut cfg);
}

/// 获取范围规则模板（内嵌 JSON）
#[tauri::command]
fn get_scope_templates() -> String {
    include_str!("../assets/scope-templates.json").to_string()
}

/// 应用范围规则模板
#[tauri::command]
fn apply_scope_template(name: String, app: AppHandle, state: State<'_, AppState>) -> Result<Config, String> {
    require_config_loaded(&state)?;
    let templates: Vec<serde_json::Value> = serde_json::from_str(include_str!("../assets/scope-templates.json")).map_err(|e| e.to_string())?;
    let tpl = templates.iter().find(|t| t["name"] == name).ok_or_else(|| format!("模板不存在: {name}"))?;
    let mut cfg = state.cfg.lock().expect("cfg lock").clone();
    if let Some(ex) = tpl["exclude_globs"].as_array() { cfg.scope.exclude_globs = ex.iter().filter_map(|v| v.as_str().map(String::from)).collect(); }
    if let Some(exts) = tpl["include_exts"].as_array() { cfg.scope.include_exts = exts.iter().filter_map(|v| v.as_str().map(String::from)).collect(); }
    config::save(&app, &cfg);
    store_runtime_cfg(&app, cfg.clone());
    let _ = sync_and_reconcile(&app);
    Ok(cfg)
}

/// Profile 名称与最终 JSON 路径都必须处于配置目录的 profiles 根内。
fn config_profile_path(app: &AppHandle, name: &str) -> Result<PathBuf, String> {
    crate::safe_path::safe_source_component(name)?;
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?.join("profiles");
    crate::safe_path::safe_join_under(&dir, &format!("{name}.json"))
}

/// 保存配置文件
#[tauri::command]
fn save_config_profile(app: AppHandle, name: String, state: State<'_, AppState>) -> Result<(), String> {
    let cfg = state.cfg.lock().expect("cfg lock").clone();
    cfg.validate()?;
    // 名称与路径先校验，避免非法 Profile 名产生目录或文件副作用。
    let mut path = config_profile_path(&app, &name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // 创建目录后复核边界，再写入真实内容。
    path = config_profile_path(&app, &name)?;
    let json = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| e.to_string())
}

/// 列出配置文件
#[tauri::command]
fn list_config_profiles(app: AppHandle) -> Vec<String> {
    let dir = app.path().app_config_dir().unwrap_or_default().join("profiles");
    std::fs::read_dir(&dir).map(|entries| entries.filter_map(|e| e.ok()).filter(|e| e.file_name().to_str().map(|s| s.ends_with(".json")).unwrap_or(false)).filter_map(|e| e.file_name().to_str().map(|s| s.trim_end_matches(".json").to_string())).collect()).unwrap_or_default()
}

/// 加载配置文件
#[tauri::command]
fn load_config_profile(app: AppHandle, name: String, state: State<'_, AppState>) -> Result<Config, String> {
    let path = config_profile_path(&app, &name)?;
    let json = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut cfg = Config::from_json(&json)?;
    normalize_shortcut_config(&mut cfg);
    rebind_shortcuts(&app, &cfg)?;
    store_runtime_cfg(&app, cfg.clone());
    config::save(&app, &cfg);
    state.config_loaded.store(true, Ordering::SeqCst);
    let _ = sync_and_reconcile(&app);
    Ok(cfg)
}

/// 导出范围规则 JSON
#[tauri::command]
fn export_scope_rules(state: State<'_, AppState>) -> Result<String, String> {
    let cfg = state.cfg.lock().expect("cfg lock");
    let data = serde_json::json!({
        "exclude_globs": cfg.scope.exclude_globs,
        "include_globs": cfg.scope.include_globs,
        "include_exts": cfg.scope.include_exts,
        "max_file_kb": cfg.scope.max_file_kb,
        "max_age_days": cfg.scope.max_age_days
    });
    Ok(serde_json::to_string_pretty(&data).unwrap_or_default())
}

/// 导入范围规则 JSON
#[tauri::command]
fn import_scope_rules(app: AppHandle, json: String, state: State<'_, AppState>) -> Result<Config, String> {
    require_config_loaded(&state)?;
    let data: serde_json::Value = serde_json::from_str(&json).map_err(|e| format!("JSON 格式错误: {e}"))?;
    let mut cfg = state.cfg.lock().expect("cfg lock").clone();
    if let Some(ex) = data["exclude_globs"].as_array() { cfg.scope.exclude_globs = ex.iter().filter_map(|v| v.as_str().map(String::from)).collect(); }
    if let Some(inc) = data["include_globs"].as_array() { cfg.scope.include_globs = inc.iter().filter_map(|v| v.as_str().map(String::from)).collect(); }
    if let Some(exts) = data["include_exts"].as_array() { cfg.scope.include_exts = exts.iter().filter_map(|v| v.as_str().map(String::from)).collect(); }
    if let Some(kb) = data["max_file_kb"].as_u64() { cfg.scope.max_file_kb = kb; }
    if let Some(days) = data["max_age_days"].as_u64() { cfg.scope.max_age_days = days; }
    config::save(&app, &cfg);
    store_runtime_cfg(&app, cfg.clone());
    let _ = sync_and_reconcile(&app);
    Ok(cfg)
}

/// 索引统计仪表盘：各类型/各库块数分布
#[tauri::command]
fn get_index_stats(state: State<'_, AppState>) -> StatsDetail {
    state.engine.stats_detail()
}

/// 范围诊断：判定某文件当前配置下是否会被索引，逐条给出判定链
#[derive(Serialize)]
struct ScopeCheckResult {
    exists: bool,
    /// 归属的知识库根（显示名）；不在任何启用根内则 None
    root: Option<String>,
    /// 相对根的路径
    rel: Option<String>,
    will_index: bool,
    /// 判定链（按扫描器实际顺序）
    reasons: Vec<String>,
}

#[tauri::command]
fn scope_check(path: String, state: State<'_, AppState>) -> ScopeCheckResult {
    use crate::matching::{glob_rule_matches, is_included_rel};
    let cfg = state.cfg.lock().expect("cfg lock").clone();
    let scope = &cfg.scope;
    let mut reasons: Vec<String> = Vec::new();
    let fail = |root: Option<String>, rel: Option<String>, mut reasons: Vec<String>| ScopeCheckResult {
        exists: true,
        root,
        rel,
        will_index: false,
        reasons: {
            reasons.push("结论: 不会被索引".into());
            reasons
        },
    };

    let p = std::path::PathBuf::from(path.trim());
    if !p.is_file() {
        return ScopeCheckResult {
            exists: false,
            root: None,
            rel: None,
            will_index: false,
            reasons: vec!["路径不存在或不是文件".into()],
        };
    }
    let pstr = p.to_string_lossy().to_string();
    // 归一化正反斜杠后比较（用户输入 C:/ 而根配置多为 C:\）
    let pnorm = pstr.replace('\\', "/");
    let pl = pnorm.to_lowercase();

    // 归属根：取前缀最长（最具体）的启用根
    let mut best: Option<(usize, config::KnowledgeRoot, String)> = None;
    for r in cfg.effective_roots() {
        let rp = r
            .path
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string();
        if rp.len() <= 2 || !pl.starts_with(&rp.to_lowercase()) {
            continue;
        }
        let rel = pnorm[rp.len()..].trim_start_matches('/').to_string();
        if best.as_ref().map_or(true, |(len, _, _)| rp.len() > *len) {
            best = Some((rp.len(), r, rel));
        }
    }
    let Some((_len, root, rel)) = best else {
        return ScopeCheckResult {
            exists: true,
            root: None,
            rel: None,
            will_index: false,
            reasons: vec!["不在任何启用的知识库根内", "结论: 不会被索引"]
                .into_iter()
                .map(String::from)
                .collect(),
        };
    };
    let label = if root.label.trim().is_empty() {
        scope::basename_of(&root.path)
    } else {
        root.label.clone()
    };
    reasons.push(format!("归属库: {label}（相对路径 {rel}）"));

    // 忽略目录（扫描层同款规则：. 开头或内置忽略名单）
    if indexer::is_ignored_rel(&rel) {
        reasons.push("忽略目录 ✗ 路径含 . 开头或内置忽略目录（node_modules/target 等）".into());
        return fail(Some(label), Some(rel), reasons);
    }
    reasons.push("忽略目录 ✓".into());

    // 扩展名（每库覆盖优先于全局）
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase());
    let (exts, ext_src) = if !root.root_exts.is_empty() {
        (root.root_exts.clone(), "每库覆盖")
    } else if scope.include_exts.is_empty() {
        (vec!["md".into(), "markdown".into(), "txt".into()], "默认")
    } else {
        (scope.include_exts.clone(), "全局")
    };
    let ext_ok = matches!(ext.as_deref(), Some(x) if exts.iter().any(|e| e == x));
    if ext_ok {
        reasons.push(format!("扩展名 ✓ ({:?} [{}])", ext.unwrap_or_default(), ext_src));
    } else {
        reasons.push(format!(
            "扩展名 ✗ {:?} 不在 [{}]（{}）",
            ext,
            exts.join(", "),
            ext_src
        ));
        return fail(Some(label), Some(rel), reasons);
    }

    // 大小上限（每库覆盖优先于全局）
    let max_kb = if root.root_max_file_kb > 0 {
        root.root_max_file_kb
    } else if scope.max_file_kb == 0 {
        4096
    } else {
        scope.max_file_kb
    };
    let kb_src = if root.root_max_file_kb > 0 { "每库覆盖" } else { "全局" };
    let max_bytes = max_kb * 1024;
    let (size_ok, size_kb) = std::fs::metadata(&p)
        .map(|m| (m.len() <= max_bytes, m.len() / 1024))
        .unwrap_or((false, 0));
    if size_ok {
        reasons.push(format!("大小 ✓ ({size_kb} KB ≤ {max_kb} KB [{kb_src}])"));
    } else {
        reasons.push(format!("大小 ✗ {size_kb} KB 超过上限 {max_kb} KB（{kb_src}）"));
        return fail(Some(label), Some(rel), reasons);
    }

    // 白名单（空 = 全收）
    if scope.include_globs.is_empty() {
        reasons.push("包含白名单 ✓ 未启用（全收）".into());
    } else if is_included_rel(&rel, &scope.include_globs) {
        let hit = scope
            .include_globs
            .iter()
            .find(|r| glob_rule_matches(&rel, r))
            .cloned()
            .unwrap_or_default();
        reasons.push(format!("包含白名单 ✓ 命中: {hit}"));
    } else {
        reasons.push(format!(
            "包含白名单 ✗ 未命中任何规则 [{}]",
            scope.include_globs.join(", ")
        ));
        return fail(Some(label), Some(rel), reasons);
    }

    // 排除规则（全局 + 每库独立）
    let all_ex: Vec<String> = scope
        .exclude_globs
        .iter()
        .chain(root.root_exclude_globs.iter())
        .cloned()
        .collect();
    if let Some(hit) = all_ex.iter().find(|r| glob_rule_matches(&rel, r)) {
        reasons.push(format!("排除规则 ✗ 命中: {hit}"));
        return fail(Some(label), Some(rel), reasons);
    }
    reasons.push("排除规则 ✓ 未命中".into());

    // 时间窗
    if scope.max_age_days == 0 {
        reasons.push("时间窗 ✓ 未启用".into());
    } else {
        let mtime = indexer::mtime_ms(&p);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let cutoff = now_ms.saturating_sub(scope.max_age_days.saturating_mul(86_400_000));
        if mtime >= cutoff {
            reasons.push(format!("时间窗 ✓ 最近 {} 天内有修改", scope.max_age_days));
        } else {
            reasons.push(format!("时间窗 ✗ 超过 {} 天未修改", scope.max_age_days));
            return fail(Some(label), Some(rel), reasons);
        }
    }

    reasons.push("结论: 会被索引".into());
    ScopeCheckResult {
        exists: true,
        root: Some(label),
        rel: Some(rel),
        will_index: true,
        reasons,
    }
}

// ---------------- 配置健康检查 ----------------

/// 健康问题条目
#[derive(Serialize)]
struct HealthIssue {
    /// duplicate_root | missing_path | bad_glob | git_source_broken | git_root_missing | bad_value | git_sync_failed | webdav_sync_failed | shortcut_conflict | clipboard_fallback_risk
    kind: String,
    /// error | warn
    severity: String,
    message: String,
    fixable: bool,
}

/// 规则归一化：反斜杠→正斜杠、去空白、去盘符/前导斜杠（相对规则误填绝对路径时）
fn normalize_rule(r: &str) -> String {
    let mut s = r.trim().replace('\\', "/").to_string();
    // 盘符前缀（C:/...）→ 相对化
    if s.len() >= 2 && s.as_bytes()[1] == b':' {
        s = s[2..].to_string();
    }
    s.trim_start_matches('/').to_string()
}

/// 收集当前配置的健康问题（与 fix_all 的修复逻辑一一对应）
fn collect_health_issues(cfg: &Config) -> Vec<HealthIssue> {
    let mut issues: Vec<HealthIssue> = Vec::new();

    let mut shortcut_cfg = cfg.clone();
    normalize_shortcut_config(&mut shortcut_cfg);
    if shortcuts_conflict(&shortcut_cfg) {
        issues.push(HealthIssue {
            kind: "shortcut_conflict".into(),
            severity: "error".into(),
            message: "划词搜索快捷键与窗口显隐快捷键相同，请修改其一".into(),
            fixable: false,
        });
    }
    if cfg.selection_search_enabled && cfg.selection_clipboard_fallback {
        issues.push(HealthIssue {
            kind: "clipboard_fallback_risk".into(),
            severity: "warn".into(),
            message: "划词搜索已启用 Ctrl+C 回退：仅操作纯文本剪贴板，遇到图片/文件/富文本会拒绝回退".into(),
            fixable: false,
        });
    }

    // 1. 重复知识库根（归一化后 path 相同）
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (i, r) in cfg.roots.iter().enumerate() {
        let key = r.path.replace('\\', "/").trim_end_matches('/').to_lowercase();
        if let Some(&first) = seen.get(&key) {
            issues.push(HealthIssue {
                kind: "duplicate_root".into(),
                severity: "error".into(),
                message: format!(
                    "重复知识库根: {}（与第 {} 条相同）",
                    r.path,
                    first + 1
                ),
                fixable: true,
            });
        } else {
            seen.insert(key, i);
        }
    }

    // 2. 根目录不存在
    for r in &cfg.roots {
        if !std::path::Path::new(&r.path).is_dir() {
            issues.push(HealthIssue {
                kind: "missing_path".into(),
                severity: "error".into(),
                message: format!("目录不存在: {}（{}）", r.path, r.label),
                fixable: true,
            });
        }
    }

    // 3. 无效/不规范 glob 规则（全局 + 每库独立）
    let check_rules = |name: &str, rules: &[String], out: &mut Vec<HealthIssue>| {
        let mut norm_seen: HashMap<String, usize> = HashMap::new();
        for (i, raw) in rules.iter().enumerate() {
            if raw.trim().is_empty() {
                out.push(HealthIssue {
                    kind: "bad_glob".into(),
                    severity: "warn".into(),
                    message: format!("{name} 第 {} 条为空规则", i + 1),
                    fixable: true,
                });
                continue;
            }
            let n = normalize_rule(raw);
            if *raw != n {
                out.push(HealthIssue {
                    kind: "bad_glob".into(),
                    severity: "warn".into(),
                    message: format!("{name} 第 {} 条「{raw}」含反斜杠/盘符/前导斜杠，将归一为「{n}」", i + 1),
                    fixable: true,
                });
            }
            let cnt = norm_seen.entry(n).or_insert(0);
            *cnt += 1;
            if *cnt == 2 {
                out.push(HealthIssue {
                    kind: "bad_glob".into(),
                    severity: "warn".into(),
                    message: format!("{name} 存在重复规则「{}」", raw.trim()),
                    fixable: true,
                });
            }
        }
    };
    check_rules("排除规则", &cfg.scope.exclude_globs, &mut issues);
    check_rules("包含白名单", &cfg.scope.include_globs, &mut issues);
    for r in &cfg.roots {
        check_rules(&format!("库「{}」独立排除", r.label), &r.root_exclude_globs, &mut issues);
    }

    // 4. git 源健康检查需要真实 repos 路径，在 health_check 命令层执行

    // 5. 值域异常
    if cfg.scope.max_file_kb == 0 {
        issues.push(HealthIssue {
            kind: "bad_value".into(),
            severity: "warn".into(),
            message: "单文件大小上限为 0（等于禁用所有文件）".into(),
            fixable: true,
        });
    }
    if cfg.scope.max_age_days > 36500 {
        issues.push(HealthIssue {
            kind: "bad_value".into(),
            severity: "warn".into(),
            message: format!("时间窗 {} 天异常（超过 100 年）", cfg.scope.max_age_days),
            fixable: true,
        });
    }
    let bad_exts: Vec<String> = cfg
        .scope
        .include_exts
        .iter()
        .filter(|e| e.trim().is_empty() || e.starts_with('.') || **e != e.to_lowercase())
        .cloned()
        .collect();
    if !bad_exts.is_empty() {
        issues.push(HealthIssue {
            kind: "bad_value".into(),
            severity: "warn".into(),
            message: format!("扩展名列表不规范: [{}]（含空项/点前缀/大写）", bad_exts.join(", ")),
            fixable: true,
        });
    }

    // 6. 每库覆盖值域
    for r in &cfg.roots {
        let bad: Vec<String> = r
            .root_exts
            .iter()
            .filter(|e| e.trim().is_empty() || e.starts_with('.') || **e != e.to_lowercase())
            .cloned()
            .collect();
        if !bad.is_empty() {
            issues.push(HealthIssue {
                kind: "bad_value".into(),
                severity: "warn".into(),
                message: format!(
                    "库「{}」扩展名覆盖不规范: [{}]（含空项/点前缀/大写）",
                    r.label,
                    bad.join(", ")
                ),
                fixable: true,
            });
        }
        if r.root_max_file_kb > 1_000_000_000 {
            issues.push(HealthIssue {
                kind: "bad_value".into(),
                severity: "warn".into(),
                message: format!(
                    "库「{}」大小上限覆盖异常: {} KB（超过 1TB）",
                    r.label, r.root_max_file_kb
                ),
                fixable: true,
            });
        }
    }

    // 7. WebDAV 源健康：镜像目录缺失（真实检查在命令层带路径重做）

    issues
}

/// 配置健康检查：返回问题清单（fixable 项可被 health_fix_all 修复）
#[tauri::command]
fn health_check(app: AppHandle, state: State<'_, AppState>) -> Vec<HealthIssue> {
    let cfg = state.cfg.lock().expect("cfg lock").clone();
    let mut issues = collect_health_issues(&cfg);
    if let Err(e) = cfg.validate() {
        issues.push(HealthIssue {
            kind: "invalid_source_name".into(),
            severity: "error".into(),
            message: format!("同步源名校验失败: {e}"),
            fixable: false,
        });
    }
    // git 源检查需要真实 repos 路径，在此补齐
    for s in &cfg.git_sources {
        let dir = match repo_source_dir(&app, &s.name) {
            Ok(dir) => dir,
            Err(e) => {
                issues.push(HealthIssue {
                    kind: "invalid_source_name".into(),
                    severity: "error".into(),
                    message: format!("git 源名「{}」不安全: {e}", s.name),
                    fixable: false,
                });
                continue;
            }
        };
        if !dir.join(".git").exists() {
            issues.push(HealthIssue {
                kind: "git_source_broken".into(),
                severity: "error".into(),
                message: format!("git 源「{}」的本地克隆缺失（{}）", s.name, dir.display()),
                fixable: true,
            });
        }
        let dir_str = dir.to_string_lossy().to_string();
        if !cfg.roots.iter().any(|r| r.path == dir_str) {
            issues.push(HealthIssue {
                kind: "git_root_missing".into(),
                severity: "warn".into(),
                message: format!("git 源「{}」未注册为知识根", s.name),
                fixable: true,
            });
        }
    }
    // WebDAV 源检查：镜像目录缺失
    for s in &cfg.webdav_sources {
        let dir = match webdav_source_dir(&app, &s.name) {
            Ok(dir) => dir,
            Err(e) => {
                issues.push(HealthIssue {
                    kind: "invalid_source_name".into(),
                    severity: "error".into(),
                    message: format!("WebDAV 源名「{}」不安全: {e}", s.name),
                    fixable: false,
                });
                continue;
            }
        };
        if !dir.is_dir() {
            issues.push(HealthIssue {
                kind: "webdav_source_broken".into(),
                severity: "error".into(),
                message: format!("WebDAV 源「{}」的本地镜像缺失（{}）", s.name, dir.display()),
                fixable: true,
            });
        }
        let dir_str = dir.to_string_lossy().to_string();
        if !cfg.roots.iter().any(|r| r.path == dir_str) {
            issues.push(HealthIssue {
                kind: "webdav_root_missing".into(),
                severity: "warn".into(),
                message: format!("WebDAV 源「{}」未注册为知识根", s.name),
                fixable: true,
            });
        }
    }
    // 8. 源同步失败巡检：最近一次同步出错（last_error 非空）→ warn（重新同步成功后自动消除）
    for s in &cfg.git_sources {
        if let Some(err) = &s.last_error {
            let brief: String = err.chars().take(80).collect();
            issues.push(HealthIssue {
                kind: "git_sync_failed".into(),
                severity: "warn".into(),
                message: format!("git 源「{}」最近同步失败：{}", s.name, brief),
                fixable: false,
            });
        }
    }
    for s in &cfg.webdav_sources {
        if let Some(err) = &s.last_error {
            let brief: String = err.chars().take(80).collect();
            issues.push(HealthIssue {
                kind: "webdav_sync_failed".into(),
                severity: "warn".into(),
                message: format!("WebDAV 源「{}」最近同步失败：{}", s.name, brief),
                fixable: false,
            });
        }
    }
    issues
}

/// 一键修复全部可修复项：去重根、移除失效根、清洗规则、补齐 git 根、回正值域
#[tauri::command]
fn health_fix_all(app: AppHandle, state: State<'_, AppState>) -> Result<(Vec<String>, Config), String> {
    require_config_loaded(&state)?;
    let mut cfg = state.cfg.lock().expect("cfg lock").clone();
    cfg.validate()?;
    let mut fixed: Vec<String> = Vec::new();

    // 1. 去重根（保留首条）
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let before = cfg.roots.len();
    cfg.roots.retain(|r| {
        seen.insert(r.path.replace('\\', "/").trim_end_matches('/').to_lowercase())
    });
    if cfg.roots.len() < before {
        fixed.push(format!("移除重复知识库根 {} 条", before - cfg.roots.len()));
    }

    // 2. 移除目录不存在的根
    let before = cfg.roots.len();
    cfg.roots.retain(|r| std::path::Path::new(&r.path).is_dir());
    if cfg.roots.len() < before {
        fixed.push(format!("移除目录不存在的知识库根 {} 条", before - cfg.roots.len()));
    }

    // 3. 清洗 glob 规则（去空、归一、去重）
    let clean = |rules: &Vec<String>| -> (Vec<String>, bool) {
        let mut out: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut changed = false;
        for raw in rules {
            let n = normalize_rule(raw);
            if n.is_empty() {
                changed = true;
                continue;
            }
            if &n != raw {
                changed = true;
            }
            if seen.insert(n.clone()) {
                out.push(n);
            } else {
                changed = true;
            }
        }
        (out, changed)
    };
    let (ex, ch) = clean(&cfg.scope.exclude_globs);
    if ch { fixed.push("清洗全局排除规则".into()); }
    cfg.scope.exclude_globs = ex;
    let (inc, ch) = clean(&cfg.scope.include_globs);
    if ch { fixed.push("清洗包含白名单规则".into()); }
    cfg.scope.include_globs = inc;
    for r in &mut cfg.roots {
        let (re, ch) = clean(&r.root_exclude_globs);
        if ch { fixed.push(format!("清洗库「{}」独立排除规则", r.label)); }
        r.root_exclude_globs = re;
        // 每库扩展名覆盖清洗
        let before = r.root_exts.clone();
        r.root_exts = r
            .root_exts
            .iter()
            .map(|e| e.trim().trim_start_matches('.').to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        if r.root_exts != before {
            fixed.push(format!("清洗库「{}」扩展名覆盖", r.label));
        }
        // 每库大小上限异常回正（0 = 用全局）
        if r.root_max_file_kb > 1_000_000_000 {
            r.root_max_file_kb = 0;
            fixed.push(format!("库「{}」大小上限覆盖异常回正为用全局", r.label));
        }
    }

    // 4. git 源：克隆缺失→移除源（根若存在一并移除）；根缺失→补注册
    let git_dirs: HashMap<String, PathBuf> = cfg
        .git_sources
        .iter()
        .map(|s| Ok((s.name.clone(), repo_source_dir(&app, &s.name)?)))
        .collect::<Result<_, String>>()?;
    let before = cfg.git_sources.len();
    cfg.git_sources.retain(|s| {
        git_dirs
            .get(&s.name)
            .map(|dir| dir.join(".git").exists())
            .unwrap_or(false)
    });
    if cfg.git_sources.len() < before {
        fixed.push(format!("移除克隆缺失的 git 源 {} 条", before - cfg.git_sources.len()));
    }
    let before = cfg.roots.len();
    cfg.roots.retain(|r| {
        // 孤儿根：指向 repos 目录但没有对应 git 源 → 移除
        let p = r.path.replace('\\', "/");
        if let Some(idx) = p.rfind("/repos/") {
            let name = p[idx + 7..].trim_end_matches('/').to_string();
            if cfg.git_sources.iter().any(|s| s.name == name) {
                true
            } else {
                fixed.push(format!("移除孤儿克隆根「{}」", r.label));
                false
            }
        } else {
            true
        }
    });
    let _ = before;
    for s in &cfg.git_sources {
        let dir_str = git_dirs
            .get(&s.name)
            .ok_or_else(|| format!("git 源目录校验失败: {}", s.name))?
            .to_string_lossy()
            .to_string();
        if !cfg.roots.iter().any(|r| r.path == dir_str) {
            cfg.roots.push(config::KnowledgeRoot {
                path: dir_str,
                label: s.name.clone(),
                enabled: true,
                root_exclude_globs: vec![".git/".into()],
                root_exts: Vec::new(),
                root_max_file_kb: 0,
            });
            fixed.push(format!("补注册 git 源「{}」为知识根", s.name));
        }
    }
    // WebDAV 源：镜像缺失→移除源；根缺失→补注册；孤儿镜像根→移除
    let dav_dirs: HashMap<String, PathBuf> = cfg
        .webdav_sources
        .iter()
        .map(|s| Ok((s.name.clone(), webdav_source_dir(&app, &s.name)?)))
        .collect::<Result<_, String>>()?;
    let before = cfg.webdav_sources.len();
    cfg.webdav_sources.retain(|s| {
        dav_dirs
            .get(&s.name)
            .map(|dir| dir.is_dir())
            .unwrap_or(false)
    });
    if cfg.webdav_sources.len() < before {
        fixed.push(format!("移除镜像缺失的 WebDAV 源 {} 条", before - cfg.webdav_sources.len()));
    }
    cfg.roots.retain(|r| {
        let p = r.path.replace('\\', "/");
        if let Some(idx) = p.rfind("/webdav/") {
            let name = p[idx + 8..].trim_end_matches('/').to_string();
            if cfg.webdav_sources.iter().any(|s| s.name == name) {
                true
            } else {
                fixed.push(format!("移除孤儿镜像根「{}」", r.label));
                false
            }
        } else {
            true
        }
    });
    for s in &cfg.webdav_sources {
        let dir_str = dav_dirs
            .get(&s.name)
            .ok_or_else(|| format!("WebDAV 源目录校验失败: {}", s.name))?
            .to_string_lossy()
            .to_string();
        if !cfg.roots.iter().any(|r| r.path == dir_str) {
            cfg.roots.push(config::KnowledgeRoot {
                path: dir_str,
                label: s.name.clone(),
                enabled: true,
                root_exclude_globs: Vec::new(),
                root_exts: Vec::new(),
                root_max_file_kb: 0,
            });
            fixed.push(format!("补注册 WebDAV 源「{}」为知识根", s.name));
        }
    }

    // 5. 值域回正
    if cfg.scope.max_file_kb == 0 {
        cfg.scope.max_file_kb = 4096;
        fixed.push("单文件大小上限回正为 4096 KB".into());
    }
    if cfg.scope.max_age_days > 36500 {
        cfg.scope.max_age_days = 0;
        fixed.push("时间窗异常值回正为不限".into());
    }
    let before = cfg.scope.include_exts.clone();
    cfg.scope.include_exts = cfg
        .scope
        .include_exts
        .iter()
        .map(|e| e.trim().trim_start_matches('.').to_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    if cfg.scope.include_exts != before {
        fixed.push("清洗扩展名列表".into());
    }

    // 有变更才落盘 + 重新同步
    if !fixed.is_empty() {
        store_runtime_cfg(&app, cfg.clone());
        config::save(&app, &cfg);
        let _ = sync_and_reconcile(&app);
    }
    Ok((fixed, cfg))
}

#[tauri::command]
fn rescan(app: AppHandle) -> Result<Stats, String> {
    // 设置页/工具栏的手动重新扫描：与启动、托盘、watcher 一样必须留下日志（基线 §7）
    let roots = app.state::<AppState>().cfg.lock().expect("cfg lock").root_specs().len();
    kdlog!(info, "engine", "手动重新扫描（{roots} 根）");
    match sync_and_reconcile(&app) {
        Ok(stats) => {
            log_sync_done(&stats);
            Ok(stats)
        }
        Err(e) => {
            kdlog!(warn, "engine", "手动重新扫描失败: {e}");
            Err(e)
        }
    }
}

/// 追加一个知识库目录（去重），保存配置、全量同步、重建监听
#[tauri::command]
fn pick_folder(app: AppHandle, state: State<'_, AppState>) -> Result<PickResult, String> {
    use tauri_plugin_dialog::DialogExt;

    // dialog 插件为回调式 API，用通道转同步；
    // 期间禁用"失焦隐藏"，避免父窗口隐藏连带对话框异常
    state.dialog_open.store(true, Ordering::SeqCst);
    let (tx, rx) = std::sync::mpsc::channel::<Option<tauri_plugin_dialog::FilePath>>();
    app.dialog().file().pick_folder(move |fp| {
        let _ = tx.send(fp);
    });
    let picked = rx.recv().map_err(|e| e.to_string());
    state.dialog_open.store(false, Ordering::SeqCst);
    let picked = picked?;

    let Some(fp) = picked else {
        // 用户取消
        return Ok(PickResult { dir: None, dirs: Vec::new(), stats: None, error: None });
    };
    let Some(path) = fp.as_path() else {
        return Ok(PickResult { dir: None, dirs: Vec::new(), stats: None, error: Some("路径无效".into()) });
    };
    let dir_str = path.to_string_lossy().to_string();

    {
        let mut cfg = state.cfg.lock().expect("cfg lock");
        if !cfg.roots.iter().any(|r| r.path == dir_str) {
            cfg.roots.push(config::KnowledgeRoot {
                path: dir_str.clone(),
                label: scope::basename_of(&dir_str),
                enabled: true,
                root_exclude_globs: Vec::new(),
                root_exts: Vec::new(),
                root_max_file_kb: 0,
            });
        }
        config::save(&app, &cfg);
    }

    let stats = sync_and_reconcile(&app).ok();
    let dirs = state
        .cfg
        .lock()
        .expect("cfg lock")
        .roots
        .iter()
        .map(|r| r.path.clone())
        .collect();
    Ok(PickResult { dir: Some(dir_str), dirs, stats, error: None })
}

/// 当前生效的同义词词典 JSON（默认 + 用户覆盖合并后）
#[tauri::command]
fn get_synonyms(state: State<'_, AppState>) -> String {
    let map = state.engine.synonyms_map();
    serde_json::to_string_pretty(&map).unwrap_or_else(|_| "{}".into())
}

/// 保存用户同义词词典：JSON 校验 → 写配置目录 → 引擎热重载
#[tauri::command]
fn save_synonyms(app: AppHandle, text: String) -> Result<(), String> {
    let map: HashMap<String, Vec<String>> = serde_json::from_str(&text)
        .map_err(|e| format!("JSON 格式错误: {e}"))?;
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("synonyms.json"), serde_json::to_string_pretty(&map).unwrap_or_default())
        .map_err(|e| e.to_string())?;
    // 热重载：用户文件覆盖默认词典（load_synonyms 会再做双向对称）
    let merged = engine::load_synonyms(Some(&dir));
    let state: State<AppState> = app.state();
    state.engine.reload_synonyms(merged);
    Ok(())
}


/// 当前生效的停用词列表 JSON
#[tauri::command]
fn get_stopwords(state: State<'_, AppState>) -> String {
    let set = state.engine.stopwords_set();
    let list: Vec<&String> = set.iter().collect();
    serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into())
}

/// 保存用户停用词列表（JSON 数组）→ 写配置目录 → 引擎热重载
#[tauri::command]
fn save_stopwords(app: AppHandle, text: String) -> Result<(), String> {
    let list: Vec<String> = serde_json::from_str(&text)
        .map_err(|e| format!("JSON 格式错误: {e}"))?;
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("stopwords.json"), serde_json::to_string_pretty(&list).unwrap_or_default())
        .map_err(|e| e.to_string())?;
    // 用户文件覆盖默认：直接用用户列表
    let set = list.iter().map(|w| w.trim().to_lowercase()).collect();
    let state: State<AppState> = app.state();
    state.engine.reload_stopwords(set);
    Ok(())
}


/// 保存当前配置为命名范围预设
#[tauri::command]
fn save_scope_preset(app: AppHandle, name: String, state: State<'_, AppState>) -> Result<(), String> {
    require_config_loaded(&state)?;
    let mut cfg = state.cfg.lock().expect("cfg lock");
    let name = name.trim().to_string();
    if name.is_empty() { return Err("预设名不能为空".into()); }
    let roots = cfg.roots.clone();
    let excludes = cfg.scope.exclude_globs.clone();
    let includes = cfg.scope.include_globs.clone();
    let exts = cfg.scope.include_exts.clone();
    let max_age = cfg.scope.max_age_days;
    cfg.presets.retain(|p| p.name != name);
    cfg.presets.push(config::ScopePreset { name, roots, exclude_globs: excludes, include_exts: exts, include_globs: includes, max_age_days: max_age });
    let cfg_clone = cfg.clone();
    drop(cfg);
    config::save(&app, &cfg_clone);
    Ok(())
}

/// 加载范围预设（覆盖当前 roots + scope）
#[tauri::command]
fn load_scope_preset(app: AppHandle, name: String, state: State<'_, AppState>) -> Result<Config, String> {
    let mut cfg = state.cfg.lock().expect("cfg lock").clone();
    let preset = cfg.presets.iter().find(|p| p.name == name)
        .ok_or_else(|| format!("预设不存在: {name}"))?;
    cfg.roots = preset.roots.clone();
    cfg.scope.exclude_globs = preset.exclude_globs.clone();
    cfg.scope.include_globs = preset.include_globs.clone();
    cfg.scope.include_exts = preset.include_exts.clone();
    cfg.scope.max_age_days = preset.max_age_days;
    // 记录使用次数
    *cfg.scope_usage.entry(name).or_insert(0) += 1;
    // 写回全局状态：后续 rescan/搜索/保存都以此为准（此前只改克隆，
    // 后端仍用旧范围，预设"应用"实际不生效——v0.6.1 起的存量缺陷）
    store_runtime_cfg(&app, cfg.clone());
    config::save(&app, &cfg);
    state.config_loaded.store(true, Ordering::SeqCst);
    let _ = sync_and_reconcile(&app);
    Ok(cfg)
}

/// 删除范围预设
#[tauri::command]
fn delete_scope_preset(app: AppHandle, name: String, state: State<'_, AppState>) -> Result<(), String> {
    require_config_loaded(&state)?;
    let mut cfg = state.cfg.lock().expect("cfg lock");
    cfg.presets.retain(|p| p.name != name);
    let cfg_clone = cfg.clone();
    drop(cfg);
    config::save(&app, &cfg_clone);
    Ok(())
}

/// 列出所有范围预设
#[tauri::command]
fn list_scope_presets(state: State<'_, AppState>) -> Vec<config::ScopePreset> {
    state.cfg.lock().expect("cfg lock").presets.clone()
}/// 导出配置到用户选择的 JSON 文件
#[tauri::command]
fn export_config(app: AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    use tauri_plugin_dialog::DialogExt;
    let cfg = state.cfg.lock().expect("cfg lock").clone();
    let json = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
    state.dialog_open.store(true, Ordering::SeqCst);
    let (tx, rx) = std::sync::mpsc::channel::<Option<tauri_plugin_dialog::FilePath>>();
    app.dialog().file().set_file_name("knowledge-dock-config.json").save_file(move |fp| {
        let _ = tx.send(fp);
    });
    let picked = rx.recv().map_err(|e| e.to_string());
    state.dialog_open.store(false, Ordering::SeqCst);
    let picked = picked?;
    let Some(fp) = picked else { return Err("已取消".into()) };
    let Some(path) = fp.as_path() else { return Err("路径无效".into()) };
    std::fs::write(path, &json).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().to_string())
}

/// 从用户选择的 JSON 文件导入配置（直接应用；前端 dry-run 走 preview/apply 两步）
#[tauri::command]
fn import_config(app: AppHandle, state: State<'_, AppState>) -> Result<Config, String> {
    let Some(path) = pick_config_file(&app, &state)? else {
        return Err("已取消".into());
    };
    apply_import_path(&app, &state, &path)
}

/// 配置导入 dry-run：选文件并计算与当前配置的差异，不应用
#[derive(Serialize)]
struct ImportPreview {
    /// 已选文件路径（确认导入时回传给 apply_import_config）
    path: String,
    summary: Vec<String>,
    warnings: Vec<String>,
}

#[tauri::command]
fn preview_import_config(app: AppHandle, state: State<'_, AppState>) -> Result<ImportPreview, String> {
    let Some(path) = pick_config_file(&app, &state)? else {
        return Err("已取消".into());
    };
    let incoming = read_config_file(&path)?;
    let current = state.cfg.lock().expect("cfg lock").clone();
    let (summary, warnings) = diff_configs(&current, &incoming);
    Ok(ImportPreview { path, summary, warnings })
}

/// 应用已预览过的配置（不重新弹对话框）
#[tauri::command]
fn apply_import_config(app: AppHandle, path: String, state: State<'_, AppState>) -> Result<Config, String> {
    apply_import_path(&app, &state, &path)
}

/// 弹出 JSON 选择对话框；返回 None 表示用户取消
fn pick_config_file(app: &AppHandle, state: &State<'_, AppState>) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    state.dialog_open.store(true, Ordering::SeqCst);
    let (tx, rx) = std::sync::mpsc::channel::<Option<tauri_plugin_dialog::FilePath>>();
    app.dialog().file().add_filter("JSON", &["json"]).pick_file(move |fp| {
        let _ = tx.send(fp);
    });
    let picked = rx.recv().map_err(|e| e.to_string());
    state.dialog_open.store(false, Ordering::SeqCst);
    let picked = picked?;
    let Some(fp) = picked else { return Ok(None) };
    let Some(path) = fp.as_path() else {
        return Err("路径无效".into());
    };
    Ok(Some(path.to_string_lossy().to_string()))
}

fn read_config_file(path: &str) -> Result<Config, String> {
    let json = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    Config::from_json(&json)
}

/// 应用导入：解析 → 快捷键换绑 → 落盘 → 同步索引/监听 → WebDAV 重建镜像
fn apply_import_path(app: &AppHandle, state: &State<'_, AppState>, path: &str) -> Result<Config, String> {
    let mut cfg = read_config_file(path)?;
    normalize_shortcut_config(&mut cfg);
    rebind_shortcuts(app, &cfg)?;
    store_runtime_cfg(&app, cfg.clone());
    config::save(app, &cfg);
    state.config_loaded.store(true, Ordering::SeqCst);
    let _ = sync_and_reconcile(app);
    // WebDAV 源：导入后立即验证凭据并重建镜像（跨机导入的密文
    // 解不开 → last_error 标记提示重新填写密码）
    for s in &cfg.webdav_sources {
        if let Err(e) = webdav_sync_one(app, &s.name) {
            webdav_record_error(app, &s.name, &e);
        }
    }
    let cfg_out = state.cfg.lock().expect("cfg lock").clone();
    Ok(cfg_out)
}

fn norm_path_key(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// 计算两份配置的差异摘要（dry-run 预览用）
pub fn diff_configs(cur: &Config, next: &Config) -> (Vec<String>, Vec<String>) {
    use std::collections::{HashMap, HashSet};
    let mut summary: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // 知识库根
    let cur_roots: HashMap<String, &scope::KnowledgeRoot> =
        cur.roots.iter().map(|r| (norm_path_key(&r.path), r)).collect();
    let next_roots: HashMap<String, &scope::KnowledgeRoot> =
        next.roots.iter().map(|r| (norm_path_key(&r.path), r)).collect();
    let mut added: Vec<String> = next_roots
        .iter()
        .filter(|(k, _)| !cur_roots.contains_key(*k))
        .map(|(_, r)| r.label.clone())
        .collect();
    let mut removed: Vec<String> = cur_roots
        .iter()
        .filter(|(k, _)| !next_roots.contains_key(*k))
        .map(|(_, r)| r.label.clone())
        .collect();
    added.sort();
    removed.sort();
    if !added.is_empty() {
        summary.push(format!("新增知识库根 {} 个：{}", added.len(), added.join("、")));
    }
    if !removed.is_empty() {
        summary.push(format!("移除知识库根 {} 个：{}", removed.len(), removed.join("、")));
    }
    let mut toggled = 0usize;
    for (k, r) in &next_roots {
        if let Some(c) = cur_roots.get(k) {
            if c.enabled != r.enabled {
                toggled += 1;
            }
        }
    }
    if toggled > 0 {
        summary.push(format!("{toggled} 个知识库根启用状态变化"));
    }

    // 范围规则
    let key_set = |v: &[String]| -> HashSet<String> {
        v.iter().map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty()).collect()
    };
    let join_set = |s: &HashSet<String>| -> String {
        let mut v: Vec<&String> = s.iter().collect();
        v.sort();
        v.iter().map(|x| x.as_str()).collect::<Vec<_>>().join(", ")
    };
    let cur_ext = key_set(&cur.scope.include_exts);
    let next_ext = key_set(&next.scope.include_exts);
    if cur_ext != next_ext {
        summary.push(format!("扩展名：[{}] → [{}]", join_set(&cur_ext), join_set(&next_ext)));
    }
    if cur.scope.exclude_globs != next.scope.exclude_globs {
        summary.push(format!(
            "排除规则：{} 条 → {} 条",
            cur.scope.exclude_globs.len(),
            next.scope.exclude_globs.len()
        ));
    }
    if cur.scope.include_globs != next.scope.include_globs {
        summary.push(format!(
            "包含白名单：{} 条 → {} 条",
            cur.scope.include_globs.len(),
            next.scope.include_globs.len()
        ));
    }
    if cur.scope.max_file_kb != next.scope.max_file_kb {
        summary.push(format!(
            "单文件上限：{} KB → {} KB",
            cur.scope.max_file_kb, next.scope.max_file_kb
        ));
    }
    if cur.scope.max_age_days != next.scope.max_age_days {
        let fmt = |d: u64| if d == 0 { "不限".to_string() } else { format!("{d} 天") };
        summary.push(format!(
            "时间窗：{} → {}",
            fmt(cur.scope.max_age_days),
            fmt(next.scope.max_age_days)
        ));
    }

    // 数据源
    let cur_git: HashSet<String> = cur.git_sources.iter().map(|s| s.name.clone()).collect();
    let next_git: HashSet<String> = next.git_sources.iter().map(|s| s.name.clone()).collect();
    if cur_git != next_git {
        summary.push(format!("Git 源：{} 个 → {} 个", cur_git.len(), next_git.len()));
    }
    let cur_dav: HashSet<String> = cur.webdav_sources.iter().map(|s| s.name.clone()).collect();
    let next_dav: HashSet<String> = next.webdav_sources.iter().map(|s| s.name.clone()).collect();
    if cur_dav != next_dav {
        summary.push(format!("WebDAV 源：{} 个 → {} 个", cur_dav.len(), next_dav.len()));
    }

    // 预设
    if cur.presets.len() != next.presets.len() {
        summary.push(format!(
            "范围预设：{} 个 → {} 个",
            cur.presets.len(),
            next.presets.len()
        ));
    }

    // 通用
    if cur.shortcut != next.shortcut {
        summary.push(format!("快捷键：{} → {}", cur.shortcut, next.shortcut));
    }
    if cur.selection_search_enabled != next.selection_search_enabled {
        summary.push(format!(
            "划词搜索：{} → {}",
            if cur.selection_search_enabled { "开" } else { "关" },
            if next.selection_search_enabled { "开" } else { "关" }
        ));
    }
    if cur.selection_shortcut != next.selection_shortcut {
        summary.push(format!("划词快捷键：{} → {}", cur.selection_shortcut, next.selection_shortcut));
    }
    if cur.selection_clipboard_fallback != next.selection_clipboard_fallback {
        summary.push(format!(
            "划词 Ctrl+C 回退：{} → {}",
            if cur.selection_clipboard_fallback { "开" } else { "关" },
            if next.selection_clipboard_fallback { "开" } else { "关" }
        ));
    }
    if (cur.width - next.width).abs() > 0.5 {
        summary.push(format!("窗口宽度：{} → {} px", cur.width, next.width));
    }
    if cur.pin_mode != next.pin_mode {
        summary.push(format!(
            "钉住模式：{} → {}",
            if cur.pin_mode { "开" } else { "关" },
            if next.pin_mode { "开" } else { "关" }
        ));
    }

    // 警告
    if next.selection_search_enabled && next.selection_clipboard_fallback {
        warnings.push("划词搜索将使用 Ctrl+C 回退；图片/文件/富文本/自定义剪贴板格式会阻止回退".into());
    }
    let dav_encrypted = next
        .webdav_sources
        .iter()
        .any(|s| s.password.starts_with(webdav::DPAPI_PREFIX));
    if dav_encrypted {
        warnings.push(
            "WebDAV 密码为 DPAPI 加密且绑定本机：跨机导入后可能需重新填写密码（同步页会以红标提示失败项）"
                .into(),
        );
    }
    if summary.is_empty() {
        summary.push("配置内容与当前一致（导入不会改变任何设置）".into());
    }
    (summary, warnings)
}

/// 就地展开上下文：读取源文件命中块前 N 行 + 后 M 行（不打开源文件）
/// 安全：仅允许读取任一知识库根目录内的文件
#[tauri::command]
fn expand_context(
    path: String,
    line: usize,
    before: usize,
    after: usize,
    state: State<'_, AppState>,
) -> Result<ContextResult, String> {
    let roots = state.cfg.lock().expect("cfg lock").root_specs();
    if roots.is_empty() {
        return Err("尚未设置知识库目录".into());
    }
    let canon_path = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
    let allowed = roots
        .iter()
        .filter_map(|spec| std::fs::canonicalize(&spec.path).ok())
        .any(|root| canon_path.starts_with(&root));
    if !allowed {
        return Err("路径不在知识库目录内".into());
    }

    let raw = std::fs::read(&canon_path).map_err(|e| e.to_string())?;
    let content = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Ok(ContextResult { content: String::new(), start_line: 0, end_line: 0, match_line: 0 });
    }
    let start = line.saturating_sub(before).max(1);
    let end = (line + after).min(lines.len());
    Ok(ContextResult {
        content: lines[start - 1..end].join("\n"),
        start_line: start,
        end_line: end,
        match_line: line,
    })
}

/// 应用搜索：开始菜单 .lnk 名称子串匹配（第一层结果）
#[tauri::command]
fn search_apps(q: String, limit: Option<usize>, state: State<'_, AppState>) -> Vec<apps::AppHit> {
    let lim = limit.unwrap_or(8).clamp(1, 30);
    let mut cache = state.apps_cache.lock().expect("apps cache lock");
    apps::search(&q, lim, &mut cache)
}

/// AI 结果筛选：把候选段交给配置的 OpenAI 兼容模型，返回保留的编号子集
#[tauri::command]
async fn ai_rerank(
    state: State<'_, AppState>,
    q: String,
    items: Vec<AiItem>,
) -> Result<Vec<usize>, String> {
    let (ai, key) = {
        let cfg = state.cfg.lock().expect("cfg lock").clone();
        let a = cfg.ai.clone();
        if !a.enabled {
            return Err("AI 未启用（设置 → AI）".into());
        }
        let key = if a.api_key.starts_with("dpapi:") {
            webdav::dpapi_decrypt(&a.api_key)?
        } else {
            a.api_key.clone()
        };
        (a, key)
    };
    let pairs: Vec<(usize, String)> = items.into_iter().map(|it| (it.idx, it.text)).collect();
    tauri::async_runtime::spawn_blocking(move || {
        ai::rerank(&ai.base_url, &key, &ai.model, ai.timeout_ms, &q, &pairs)
    })
    .await
    .map_err(|e| format!("任务失败: {e}"))?
}

#[derive(serde::Deserialize)]
pub struct AiItem {
    pub idx: usize,
    pub text: String,
}

/// AI 连通性测试：优先用表单传入值（未保存也可测），缺省回落已存配置
#[tauri::command]
async fn ai_test(
    state: State<'_, AppState>,
    base_url: Option<String>,
    model: Option<String>,
    key_plain: Option<String>,
) -> Result<String, String> {
    let (ai, key) = {
        let cfg = state.cfg.lock().expect("cfg lock").clone();
        let a = cfg.ai.clone();
        let key = if a.api_key.starts_with("dpapi:") {
            webdav::dpapi_decrypt(&a.api_key)?
        } else {
            a.api_key.clone()
        };
        (a, key)
    };
    let base = base_url.filter(|s| !s.trim().is_empty()).unwrap_or(ai.base_url);
    let mdl = model.filter(|s| !s.trim().is_empty()).unwrap_or(ai.model);
    let key = key_plain.filter(|s| !s.trim().is_empty()).unwrap_or(key);
    tauri::async_runtime::spawn_blocking(move || {
        let reply = ai::chat(&base, &key, &mdl, 10_000, "你是一个连通性测试端点。", "只回复两个字：正常")?;
        Ok(reply.trim().chars().take(50).collect::<String>())
    })
    .await
    .map_err(|e| format!("任务失败: {e}"))?
}

/// 明文 → DPAPI 密文（AI API Key 保存前调用；同 webdav 凭据机制）
/// 打开日志目录（排查问题入口；托盘/设置共用）
#[tauri::command]
fn open_logs_dir(app: AppHandle) -> Result<(), String> {
    match logging::dir() {
        Some(d) => {
            let _ = std::fs::create_dir_all(&d);
            std::process::Command::new("explorer")
                .arg(d.to_string_lossy().to_string())
                .spawn()
                .map(|_| ())
                .map_err(|e| format!("打开失败: {e}"))
        }
        None => Err("日志未初始化".into()),
    }
}

#[tauri::command]
fn encrypt_secret(plain: String) -> Result<String, String> {
    if plain.trim().is_empty() {
        return Err("内容为空".into());
    }
    webdav::dpapi_encrypt(&plain)
}

/// 启动应用（仅接受开始菜单收集到的 .lnk，防任意路径执行）
#[tauri::command]
fn launch_app(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    let is_lnk = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("lnk"))
        .unwrap_or(false);
    if !is_lnk || !p.is_file() {
        return Err("仅支持启动开始菜单中的应用".into());
    }
    open::that(&path).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_file(path: String) -> Result<(), String> {
    open::that(&path).map_err(|e| e.to_string())
}

#[tauri::command]
fn reveal_file(path: String) -> Result<(), String> {
    std::process::Command::new("explorer")
        .arg(format!("/select,{}", path))
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn hide_window(app: AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    app.exit(0);
}

/// 前端初始化完成信号：此时 webview 已渲染，显示窗口（消除启动黑屏）
#[tauri::command]
fn frontend_ready(app: AppHandle) {
    let state: State<AppState> = app.state();
    let mut pending = state.pending_selection.lock().expect("pending selection lock");
    // 重复 ready 不得再次 ui-reset 清掉刚放行的划词结果。
    if FRONTEND_READY.swap(true, Ordering::SeqCst) {
        return;
    }
    FRONTEND_SHOWN.store(true, Ordering::SeqCst);
    if pending.is_empty() {
        reveal(&app);
    }
    for outcome in pending.drain(..) {
        // 每个结果（包括失败）都先显窗；排队事件保持原始顺序且不发送 ui-reset。
        reveal_selection(&app);
        emit_selection_outcome(&app, outcome);
    }
    drop(pending);
    let warning = state.startup_warning.lock().expect("startup warning lock").take();
    if let Some(warning) = warning {
        let _ = app.emit("app-warning", &warning);
    }
}

// ---------------- Git 仓库同步 ----------------

/// 克隆仓库的本地根目录
fn repos_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("knowledge-dock"))
        .join("repos")
}

/// 同步源目录的统一安全入口；非法名称在任何文件操作前返回错误。
fn repo_source_dir(app: &AppHandle, name: &str) -> Result<PathBuf, String> {
    crate::safe_path::safe_source_component(name)?;
    crate::safe_path::safe_join_under(&repos_dir(app), name)
}

/// 记录某 git 源的同步错误（保存配置供 UI 展示）
fn git_record_error(app: &AppHandle, name: &str, err: &str) {
    let state: State<AppState> = app.state();
    let mut cfg = state.cfg.lock().expect("cfg lock");
    if let Some(s) = cfg.git_sources.iter_mut().find(|s| s.name == name) {
        s.last_error = Some(err.to_string());
    }
    save_locked_runtime_config(app, &mut cfg);
}

/// 对单个 git 源执行浅拉取并同步索引（手动与定时共用）
/// 成功：更新 last_sync、清 last_error、保存配置、增量同步、emit index-updated
fn git_pull_one(app: &AppHandle, name: &str) -> Result<String, String> {
    let state: State<AppState> = app.state();
    // 先取同步锁再读配置，避免移除/同名新增后旧同步污染新目录。
    let _guard = state.git_lock.lock().expect("git lock");
    let (branch, url, dir) = {
        let cfg = state.cfg.lock().expect("cfg lock");
        let src = cfg
            .git_sources
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| format!("仓库不存在: {name}"))?;
        (src.branch.clone(), src.url.clone(), repo_source_dir(app, &src.name)?)
    };
    let msg = gitsync::pull_repo(&dir, &url, &branch)?;
    // 成功：更新时间戳并触发索引同步。
    {
        let mut cfg = state.cfg.lock().expect("cfg lock");
        if let Some(s) = cfg.git_sources.iter_mut().find(|s| s.name == name) {
            s.last_sync = Some(gitsync::now_secs());
            s.last_error = None;
        }
        save_locked_runtime_config(app, &mut cfg);
    };
    let stats = sync_and_reconcile(app).ok();
    if let Some(st) = stats {
        let _ = app.emit("index-updated", &st);
    }
    Ok(msg)
}

/// 定时调度线程：每 30s 检查到期的远程源（git + WebDAV）并同步
fn start_git_scheduler(app: &AppHandle) {
    let handle = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(30));
        sync_due_sources(&handle);
    });
}

/// 克隆仓库并注册为知识根（网络操作，异步防 UI 卡顿）
#[tauri::command]
async fn git_clone(
    app: AppHandle,
    url: String,
    branch: String,
    name: String,
    interval_min: u64,
) -> Result<Config, String> {
    tauri::async_runtime::spawn_blocking(move || git_clone_blocking(&app, url, branch, name, interval_min))
        .await
        .map_err(|e| format!("任务失败: {e}"))?
}

fn git_clone_blocking(
    app: &AppHandle,
    url: String,
    branch: String,
    name: String,
    interval_min: u64,
) -> Result<Config, String> {
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err("仓库 URL 不能为空".into());
    }
    // 显示名：留空则从 URL 推导
    let name = if name.trim().is_empty() {
        gitsync::name_from_url(&url)
    } else {
        name.trim().to_string()
    };
    let name = gitsync::sanitize_name(&name).ok_or("显示名只能包含字母/数字/-/_")?;

    let state: State<AppState> = app.state();
    // 锁必须覆盖并发新增和最终配置提交，避免两个请求在克隆后才发现同名。
    let _guard = state.git_lock.lock().expect("git lock");
    {
        let cfg = state.cfg.lock().expect("cfg lock");
        crate::safe_path::validate_source_names(
            cfg.git_sources
                .iter()
                .map(|source| source.name.as_str())
                .chain(std::iter::once(name.as_str())),
        )
        .map_err(|e| format!("同名仓库已存在或名称无效: {name} ({e})"))?;
    }

    let dir = repo_source_dir(app, &name)?;
    gitsync::clone_repo(&url, &branch, &dir)?;
    // 分支留空时回填远端默认分支
    let branch = if branch.trim().is_empty() {
        gitsync::current_branch(&dir)?
    } else {
        branch.trim().to_string()
    };

    {
        // 先在候选副本上完成完整校验；失败时绝不修改 AppState 或写盘。
        let mut cfg = state.cfg.lock().expect("cfg lock").clone();
        let dir_str = dir.to_string_lossy().to_string();
        cfg.git_sources.push(config::GitRepoSource {
            name: name.clone(),
            url: url.clone(),
            branch: branch.clone(),
            enabled: true,
            interval_min,
            last_sync: Some(gitsync::now_secs()),
            last_error: None,
        });
        cfg.validate()?;
        // 注册为知识根：.git 目录独立排除（扫描层另有 . 开头目录兜底）
        if !cfg.roots.iter().any(|r| r.path == dir_str) {
            cfg.roots.push(config::KnowledgeRoot {
                path: dir_str,
                label: name.clone(),
                enabled: true,
                root_exclude_globs: vec![".git/".into()],
                root_exts: Vec::new(),
                root_max_file_kb: 0,
            });
        }
        store_runtime_cfg(&app, cfg.clone());
        config::save(app, &cfg);
    };
    drop(_guard);

    let stats = sync_and_reconcile(app).ok();
    if let Some(st) = stats {
        let _ = app.emit("index-updated", &st);
    }
    let cfg_out = state.cfg.lock().expect("cfg lock").clone();
    Ok(cfg_out)
}

/// 手动拉取某仓库更新（返回 (提示消息, 配置)；消息可含"已切换分支"）
#[tauri::command]
async fn git_pull(app: AppHandle, name: String) -> Result<(String, Config), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let result = git_pull_one(&app, &name);
        let state: State<AppState> = app.state();
        match result {
            Ok(msg) => {
                let cfg_out = state.cfg.lock().expect("cfg lock").clone();
                Ok((msg, cfg_out))
            }
            Err(e) => {
                git_record_error(&app, &name, &e);
                Err(e)
            }
        }
    })
    .await
    .map_err(|e| format!("任务失败: {e}"))?
}

/// 移除 git 源（连带删除克隆目录与对应知识根，重新同步索引）
#[tauri::command]
async fn git_remove(app: AppHandle, name: String) -> Result<Config, String> {
    tauri::async_runtime::spawn_blocking(move || git_remove_blocking(&app, name))
        .await
        .map_err(|e| format!("任务失败: {e}"))?
}

fn git_remove_blocking(app: &AppHandle, name: String) -> Result<Config, String> {
    let state: State<AppState> = app.state();
    // 移除全程持同步锁，防止同名 add 在配置移除后重建目录又被本次删除。
    let _guard = state.git_lock.lock().expect("git lock");
    // 名称与目录边界必须先于配置变更和删除操作。
    let dir = repo_source_dir(app, &name)?;
    {
        let mut cfg = state.cfg.lock().expect("cfg lock");
        let before = cfg.git_sources.len();
        cfg.git_sources.retain(|s| s.name != name);
        if cfg.git_sources.len() == before {
            return Err(format!("仓库不存在: {name}"));
        }
        cfg.roots
            .retain(|r| r.path != dir.to_string_lossy().to_string());
        config::save(app, &cfg);
    }
    let _ = sync_and_reconcile(app);
    // 删除克隆目录（best-effort，失败不影响配置移除）
    let _ = gitsync::remove_repo_dir(&repos_dir(app), &name);
    let cfg_out = state.cfg.lock().expect("cfg lock").clone();
    Ok(cfg_out)
}

// ---------------- WebDAV 远程目录源 ----------------

/// WebDAV 镜像根目录
fn webdav_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("knowledge-dock"))
        .join("webdav")
}

/// WebDAV 源镜像目录的统一安全入口。
fn webdav_source_dir(app: &AppHandle, name: &str) -> Result<PathBuf, String> {
    crate::safe_path::safe_source_component(name)?;
    crate::safe_path::safe_join_under(&webdav_dir(app), name)
}

/// WebDAV 源镜像元数据文件；名称与最终路径都必须处于镜像根内。
fn webdav_meta(app: &AppHandle, name: &str) -> Result<PathBuf, String> {
    crate::safe_path::safe_source_component(name)?;
    crate::safe_path::safe_join_under(&webdav_dir(app), &format!("{name}.meta.json"))
}

fn load_mirror(app: &AppHandle, name: &str) -> Result<webdav::MirrorState, String> {
    let path = webdav_meta(app, name)?;
    let json = match std::fs::read_to_string(path) {
        Ok(json) => json,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(webdav::MirrorState::new()),
        Err(e) => return Err(format!("读取 WebDAV 镜像元数据失败: {e}")),
    };
    serde_json::from_str(&json)
        .map_err(|e| format!("解析 WebDAV 镜像元数据失败: {e}"))
}

fn save_mirror(app: &AppHandle, name: &str, state_map: &webdav::MirrorState) -> Result<(), String> {
    let mut path = webdav_meta(app, name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建 WebDAV 元数据目录失败: {e}"))?;
    }
    // 创建目录后再次校验，避免目录准备期间被替换为 junction。
    path = webdav_meta(app, name)?;
    let json = serde_json::to_string_pretty(state_map).map_err(|e| format!("序列化 WebDAV 镜像元数据失败: {e}"))?;
    std::fs::write(path, json).map_err(|e| format!("写入 WebDAV 镜像元数据失败: {e}"))
}

/// 读取源的明文凭据（兼容旧明文与新 DPAPI 密文）
fn webdav_credentials(src: &config::WebdavSource) -> Result<(String, String), String> {
    let password = webdav::dpapi_decrypt(&src.password)?;
    Ok((src.username.clone(), password))
}

fn webdav_record_error(app: &AppHandle, name: &str, err: &str) {
    let state: State<AppState> = app.state();
    let mut cfg = state.cfg.lock().expect("cfg lock");
    if let Some(s) = cfg.webdav_sources.iter_mut().find(|s| s.name == name) {
        s.last_error = Some(err.to_string());
    }
    save_locked_runtime_config(app, &mut cfg);
}

/// WebDAV 诊断日志（临时，写入系统临时目录）
fn dav_log(msg: &str) {
    if let Ok(mut log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("kd-webdav.log"))
    {
        use std::io::Write;
        let ts = gitsync::now_secs();
        let _ = writeln!(log, "[dav {ts}] {msg}");
    }
}

/// 对单个 WebDAV 源执行镜像同步（手动与定时共用）
fn webdav_sync_one(app: &AppHandle, name: &str) -> Result<String, String> {
    let state: State<AppState> = app.state();
    // 先取同步锁再读配置，避免移除/同名新增后旧同步覆盖新镜像。
    let _guard = state.webdav_lock.lock().expect("webdav lock");
    let (url, username, password) = {
        let cfg = state.cfg.lock().expect("cfg lock");
        let src = cfg
            .webdav_sources
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| format!("源不存在: {name}"))?;
        let (u, p) = webdav_credentials(src)?;
        (src.url.clone(), u, p)
    };

    let remote = webdav::list_remote(&url, &username, &password)?;
    let local_root = webdav_source_dir(app, name)?;
    std::fs::create_dir_all(&local_root).map_err(|e| e.to_string())?;
    let local_root = webdav_source_dir(app, name)?;
    let mut mirror = load_mirror(app, name)?;
    let max_kb = {
        let cfg = state.cfg.lock().expect("cfg lock");
        cfg.scope.max_file_kb
    };
    let (to_download, to_delete) = webdav::diff_mirror(&remote, &mirror, &local_root, max_kb)?;

    let mut downloaded = 0usize;
    let mut deleted = 0usize;
    let total = to_download.len();
    for (rf, _planned) in &to_download {
        // diff 后、实际写入前重新收敛，并在创建目录后再次复核。
        let local = webdav::local_path(&local_root, &rf.rel)?;
        if let Some(parent) = local.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建镜像目录失败: {e}"))?;
        }
        let local = webdav::local_path(&local_root, &rf.rel)?;
        let file_url = webdav::remote_file_url(&url, &rf.rel)?;
        webdav::download(&file_url, &username, &password, &local)?;
        downloaded += 1;
        // 同步进度实时反馈
        let _ = app.emit(
            "dav-progress",
            serde_json::json!({ "name": name, "done": downloaded, "total": total }),
        );
    }
    for rel in &to_delete {
        // 删除前再次收敛，避免 diff 之后文件系统状态发生变化。
        let local = webdav::local_path(&local_root, rel)?;
        if local.is_file() {
            let _ = std::fs::remove_file(&local);
            deleted += 1;
        }
    }
    // 更新镜像元数据
    mirror = remote
        .iter()
        .map(|r| (r.rel.clone(), r.clone()))
        .collect();
    save_mirror(app, name, &mirror)?;

    // 触发索引增量同步（镜像目录已是知识根）
    {
        let mut cfg = state.cfg.lock().expect("cfg lock");
        if let Some(s) = cfg.webdav_sources.iter_mut().find(|s| s.name == name) {
            s.last_sync = Some(gitsync::now_secs());
            s.last_error = None;
        }
        save_locked_runtime_config(app, &mut cfg);
    };
    let stats = sync_and_reconcile(app).ok();
    if let Some(st) = stats {
        let _ = app.emit("index-updated", &st);
    }
    Ok(format!("下载 {downloaded}，删除 {deleted}"))
}

/// 定时调度扩展：git 源 + WebDAV 源统一检查
fn sync_due_sources(app: &AppHandle) {
    let now = gitsync::now_secs();
    let git_due: Vec<String> = {
        let state: State<AppState> = app.state();
        let cfg = match state.cfg.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        cfg.git_sources
            .iter()
            .filter(|s| {
                s.enabled
                    && s.interval_min > 0
                    && (s.last_sync.unwrap_or(0) == 0 || now.saturating_sub(s.last_sync.unwrap_or(0)) >= s.interval_min * 60)
            })
            .map(|s| s.name.clone())
            .collect()
    };
    for name in git_due {
        if let Err(e) = git_pull_one(app, &name) {
            git_record_error(app, &name, &e);
            let _ = app.emit("git-sync-error", serde_json::json!({ "name": name, "error": e }));
        }
    }
    let dav_due: Vec<String> = {
        let state: State<AppState> = app.state();
        let cfg = match state.cfg.lock() {
            Ok(c) => c,
            Err(_) => return,
        };
        cfg.webdav_sources
            .iter()
            .filter(|s| {
                s.enabled
                    && s.interval_min > 0
                    && (s.last_sync.unwrap_or(0) == 0 || now.saturating_sub(s.last_sync.unwrap_or(0)) >= s.interval_min * 60)
            })
            .map(|s| s.name.clone())
            .collect()
    };
    for name in dav_due {
        if let Err(e) = webdav_sync_one(app, &name) {
            webdav_record_error(app, &name, &e);
        }
    }
}

/// 测试 WebDAV 连接（不落盘）
#[tauri::command]
async fn webdav_test(url: String, username: String, password: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || webdav::test_connection(&url, &username, &password))
        .await
        .map_err(|e| format!("任务失败: {e}"))?
}

/// 添加 WebDAV 源：测试连接 → 首次镜像同步 → 注册知识根
#[tauri::command]
async fn webdav_add(
    app: AppHandle,
    url: String,
    username: String,
    password: String,
    name: String,
    interval_min: u64,
) -> Result<Config, String> {
    dav_log("webdav_add command invoked");
    tauri::async_runtime::spawn_blocking(move || {
        webdav_add_blocking(&app, url, username, password, name, interval_min)
    })
    .await
    .map_err(|e| format!("任务失败: {e}"))?
}

fn webdav_add_blocking(
    app: &AppHandle,
    url: String,
    username: String,
    password: String,
    name: String,
    interval_min: u64,
) -> Result<Config, String> {
    dav_log(&format!("add entry url={url} name={name}"));
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err("WebDAV URL 不能为空".into());
    }
    let name = if name.trim().is_empty() {
        gitsync::name_from_url(&url)
    } else {
        name.trim().to_string()
    };
    let name = gitsync::sanitize_name(&name).ok_or("显示名只能包含字母/数字/-/_")?;

    let state: State<AppState> = app.state();
    // 锁覆盖并发新增和最终配置提交，并在网络/目录副作用前校验完整名称集合。
    let _guard = state.webdav_lock.lock().expect("webdav lock");
    {
        let cfg = state.cfg.lock().expect("cfg lock");
        crate::safe_path::validate_source_names(
            cfg.webdav_sources
                .iter()
                .map(|source| source.name.as_str())
                .chain(std::iter::once(name.as_str())),
        )
        .map_err(|e| format!("同名源已存在或名称无效: {name} ({e})"))?;
    }

    webdav::test_connection(&url, &username, &password)?;
    dav_log("test_connection ok");

    // 先做首次镜像同步，成功后才写入配置（失败不留残骸）
    let remote = webdav::list_remote(&url, &username, &password).map_err(|e| {
        dav_log(&format!("list_remote err: {e}"));
        format!("枚举远端失败: {e}")
    })?;
    dav_log(&format!("list_remote ok files={}", remote.len()));
    webdav_source_dir(app, &name)?;
    std::fs::create_dir_all(&webdav_dir(app))
        .map_err(|e| format!("创建镜像根目录失败: {e}"))?;
    let local_root = webdav_source_dir(app, &name)?;
    std::fs::create_dir_all(&local_root).map_err(|e| format!("创建镜像目录失败: {e}"))?;
    let local_root = webdav_source_dir(app, &name)?;
    let max_kb = {
        let cfg = state.cfg.lock().expect("cfg lock");
        cfg.scope.max_file_kb
    };
    let (to_download, _to_delete) = webdav::diff_mirror(&remote, &Default::default(), &local_root, max_kb)?;
    for (rf, _planned) in &to_download {
        // 首次同步也必须遵守与实际同步相同的写入前边界复核。
        let local = webdav::local_path(&local_root, &rf.rel)?;
        if let Some(parent) = local.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建镜像目录失败: {e}"))?;
        }
        let local = webdav::local_path(&local_root, &rf.rel)?;
        let file_url = webdav::remote_file_url(&url, &rf.rel)?;
        webdav::download(&file_url, &username, &password, &local)
            .map_err(|e| format!("下载 {} 失败: {e}", rf.rel))?;
    }
    let mirror: webdav::MirrorState = remote.iter().map(|r| (r.rel.clone(), r.clone())).collect();
    save_mirror(app, &name, &mirror)?;

    // 同步成功：先在候选副本上校验完整配置，再写入配置 + 注册知识根
    //（密码 DPAPI 加密后落盘）。
    let stored_password = webdav::dpapi_encrypt(&password)
        .map_err(|e| format!("凭据加密失败: {e}"))?;
    {
        let mut cfg = state.cfg.lock().expect("cfg lock").clone();
        cfg.webdav_sources.push(config::WebdavSource {
            name: name.clone(),
            url: url.clone(),
            username: username.trim().to_string(),
            password: stored_password,
            enabled: true,
            interval_min,
            last_sync: Some(gitsync::now_secs()),
            last_error: None,
        });
        cfg.validate()?;
        let dir_str = local_root.to_string_lossy().to_string();
        if !cfg.roots.iter().any(|r| r.path == dir_str) {
            cfg.roots.push(config::KnowledgeRoot {
                path: dir_str,
                label: name.clone(),
                enabled: true,
                root_exclude_globs: Vec::new(),
                root_exts: Vec::new(),
                root_max_file_kb: 0,
            });
        }
        store_runtime_cfg(&app, cfg.clone());
        config::save(app, &cfg);
    };
    drop(_guard);

    let _ = sync_and_reconcile(app);
    let cfg_out = state.cfg.lock().expect("cfg lock").clone();
    Ok(cfg_out)
}

/// 手动同步 WebDAV 源
#[tauri::command]
async fn webdav_pull(app: AppHandle, name: String) -> Result<Config, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let result = webdav_sync_one(&app, &name);
        let state: State<AppState> = app.state();
        match result {
            Ok(_msg) => {
                let cfg_out = state.cfg.lock().expect("cfg lock").clone();
                Ok(cfg_out)
            }
            Err(e) => {
                webdav_record_error(&app, &name, &e);
                Err(e)
            }
        }
    })
    .await
    .map_err(|e| format!("任务失败: {e}"))?
}

/// 移除 WebDAV 源（连带移除知识根与本地镜像）
#[tauri::command]
async fn webdav_remove(app: AppHandle, name: String) -> Result<Config, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<AppState> = app.state();
        // 移除全程持同步锁，防止同名 add 在配置移除后重建目录又被本次删除。
        let _guard = state.webdav_lock.lock().expect("webdav lock");
        // 名称、镜像目录与元数据路径必须先于配置变更和删除操作。
        let dir = webdav_source_dir(&app, &name)?;
        webdav_meta(&app, &name)?;
        {
            let mut cfg = state.cfg.lock().expect("cfg lock");
            let before = cfg.webdav_sources.len();
            cfg.webdav_sources.retain(|s| s.name != name);
            if cfg.webdav_sources.len() == before {
                return Err(format!("源不存在: {name}"));
            }
            cfg.roots
                .retain(|r| r.path != dir.to_string_lossy().to_string());
            config::save(&app, &cfg);
        }
        let _ = sync_and_reconcile(&app);
        // 配置保存与监听切换后再次校验，删除只允许落在本次源自己的边界内。
        let dir = webdav_source_dir(&app, &name)?;
        let meta = webdav_meta(&app, &name)?;
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_file(meta);
        let cfg_out = state.cfg.lock().expect("cfg lock").clone();
        Ok(cfg_out)
    })
    .await
    .map_err(|e| format!("任务失败: {e}"))?
}

// ---------------- 位置记忆 ----------------

fn save_position_throttled(app: &AppHandle, x: i32, y: i32) {
    LAST_X.store(x as i64, Ordering::Relaxed);
    LAST_Y.store(y as i64, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_SAVE_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 800 {
        return;
    }
    LAST_SAVE_MS.store(now, Ordering::Relaxed);
    let state: State<AppState> = app.state();
    let mut cfg = state.cfg.lock().expect("cfg lock");
    cfg.x = Some(x);
    cfg.y = Some(y);
    save_locked_runtime_config(app, &mut cfg);
}

fn save_position_final(app: &AppHandle) {
    let (x, y) = (LAST_X.load(Ordering::Relaxed), LAST_Y.load(Ordering::Relaxed));
    if x == i64::MIN {
        return;
    }
    let state: State<AppState> = app.state();
    let mut cfg = state.cfg.lock().expect("cfg lock");
    cfg.x = Some(x as i32);
    cfg.y = Some(y as i32);
    save_locked_runtime_config(app, &mut cfg);
}

/// 保存的位置是否落在某个显示器范围内
fn position_on_screen(app: &AppHandle, x: f64, y: f64) -> bool {
    if let Ok(monitors) = app.available_monitors() {
        for m in monitors {
            let mpx = m.position().x as f64;
            let mpy = m.position().y as f64;
            let mw = m.size().width as f64;
            let mh = m.size().height as f64;
            if x >= mpx && x < mpx + mw && y >= mpy && y < mpy + mh {
                return true;
            }
        }
    }
    false
}

// ---------------- 入口 ----------------

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            reveal(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            let handle = app.handle().clone();
            let (cfg, config_error) = match config::load(&handle) {
                Ok(cfg) => (cfg, None),
                Err(error) => (Config::default(), Some(error)),
            };
            let config_loaded = config_error.is_none();

            // 检索引擎：打开持久化索引（秒开），同义词 = 内嵌默认 + 用户覆盖
            let data_dir = handle
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("knowledge-dock"));
            let stopwords = engine::load_stopwords(
                handle.path().app_config_dir().ok().as_deref(),
            );
            let synonyms = engine::load_synonyms(
                handle.path().app_config_dir().ok().as_deref(),
            );
            let engine = Arc::new(Engine::open_or_create(&data_dir.join("index"), synonyms, stopwords)?);

            // 日志系统最早期初始化（config 解析失败等早期事件也要落盘）
            if let Ok(log_dir) = handle.path().app_config_dir().map(|d| d.join("logs")) {
                logging::init(log_dir);
            }
            kdlog!(info, "app", "知识悬浮搜索 v{} 启动", env!("CARGO_PKG_VERSION"));
            if let Some(error) = &config_error {
                kdlog!(warn, "config", "配置加载失败，保留现有索引且不启动同步: {error}");
            }

            // 先注册全局状态（后续 setup 内的所有 state() 访问都依赖它）
            let engine_for_api = engine.clone();
            app.manage(AppState {
                engine,
                cfg: Mutex::new(cfg.clone()),
                dialog_open: AtomicBool::new(false),
                watcher: Mutex::new(None),
                sync_lock: Mutex::new(()),
                watcher_resync: AtomicBool::new(false),
                config_loaded: AtomicBool::new(config_loaded),
                git_lock: Mutex::new(()),
                webdav_lock: Mutex::new(()),
                apps_cache: Mutex::new(None),
                selection_control: Mutex::new(SelectionControl::default()),
                pending_selection: Mutex::new(VecDeque::new()),
                startup_warning: Mutex::new(config_error.map(|error| format!("配置加载失败，已保留现有索引：{error}"))),
                tray_pin: Mutex::new(None),
            });

            // 先同步到配置层启用根；零根在 HTTP 接口暴露前完成清索引与停监听。
            if config_loaded {
                sync_and_reconcile_emit(&handle);
            }

            // 本地 HTTP 检索接口（供其它程序调用；端口/token 在 config.api，改动需重启）
            if cfg.api.enabled {
                http_api::spawn(handle.clone(), engine_for_api, cfg.api.port, cfg.api.token.clone());
            }

            // 恢复窗口位置与宽度（越界则保持默认居中）
            if let Some(win) = handle.get_webview_window("main") {
                let _ = win.set_size(tauri::LogicalSize::new(cfg.width, COLLAPSED_H));
            }
            if let (Some(x), Some(y)) = (cfg.x, cfg.y) {
                if position_on_screen(&handle, x as f64, y as f64) {
                    if let Some(win) = handle.get_webview_window("main") {
                        let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
                        LAST_X.store(x as i64, Ordering::Relaxed);
                        LAST_Y.store(y as i64, Ordering::Relaxed);
                    }
                }
            }

            // 系统托盘（右键菜单：窗口/钉住/重扫/自启/配置目录/日志目录/接口状态/退出）
            let show_hide = MenuItem::with_id(&handle, "show-hide", "显示/隐藏窗口", true, None::<&str>)?;
            let pin = CheckMenuItem::with_id(&handle, "pin", "钉住模式（常驻显示）", true, cfg.pin_mode, None::<&str>)?;
            // 勾选态跟随配置：设置页保存等路径改变钉住时回写（见 store_runtime_cfg）
            *handle.state::<AppState>().tray_pin.lock().expect("tray pin lock") = Some(pin.clone());
            let rescan = MenuItem::with_id(&handle, "rescan", "重新扫描索引", true, None::<&str>)?;
            let sep1 = PredefinedMenuItem::separator(&handle)?;
            let autostart = CheckMenuItem::with_id(&handle, "autostart", "开机自启", true, autostart_enabled(), None::<&str>)?;
            let autostart_item = autostart.clone();
            let open_cfg = MenuItem::with_id(&handle, "open-cfg", "打开配置目录", true, None::<&str>)?;
            let open_logs = MenuItem::with_id(&handle, "open-logs", "打开日志目录", true, None::<&str>)?;
            let api_state_text = if cfg.api.enabled {
                format!("HTTP 接口 :{}（重启后生效修改）", cfg.api.port)
            } else {
                "HTTP 接口已关闭".to_string()
            };
            let api_info = MenuItem::with_id(&handle, "api-info", &api_state_text, false, None::<&str>)?;
            let sep2 = PredefinedMenuItem::separator(&handle)?;
            let quit = MenuItem::with_id(&handle, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(&handle, &[&show_hide, &pin, &rescan, &sep1, &autostart, &open_cfg, &open_logs, &api_info, &sep2, &quit])?;
            TrayIconBuilder::with_id("kd-tray")
                .icon(handle.default_window_icon().expect("app icon").clone())
                .tooltip("知识悬浮搜索")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, ev| match ev.id.as_ref() {
                    "show-hide" => toggle_visible(app),
                    "pin" => {
                        let state: State<AppState> = app.state();
                        let new_pin = {
                            let mut cfg = state.cfg.lock().expect("cfg lock");
                            cfg.pin_mode = !cfg.pin_mode;
                            save_locked_runtime_config(app, &mut cfg);
                            cfg.pin_mode
                        };
                        // muda 点击时已自行翻转，这里显式回写保证勾选与配置一致
                        sync_tray_pin(app, new_pin);
                        let _ = app.emit("pin-mode-changed", new_pin);
                    }
                    "rescan" => {
                        sync_and_reconcile_emit(app);
                    }
                    "autostart" => {
                        // muda 点击时已自动翻转勾选；写注册表失败必须翻回去并提示
                        let enable = !autostart_enabled();
                        if let Err(e) = set_autostart(enable) {
                            kdlog!(warn, "app", "设置开机自启失败: {e}");
                            let _ = autostart_item.set_checked(!enable);
                            let _ = app.emit("app-warning", format!("设置开机自启失败：{e}"));
                        } else {
                            let _ = app.emit("autostart-changed", enable);
                        }
                    }
                    "open-cfg" => {
                        if let Ok(dir) = app.path().app_config_dir() {
                            let _ = std::process::Command::new("explorer").arg(dir.to_string_lossy().to_string()).spawn();
                        }
                    }
                    "open-logs" => {
                        if let Some(dir) = logging::dir() {
                            let _ = std::fs::create_dir_all(&dir);
                            let _ = std::process::Command::new("explorer").arg(dir.to_string_lossy().to_string()).spawn();
                        }
                    }
                    "quit" => {
                        save_position_final(app);
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(&handle)?;

            // 全局快捷键：划词注册失败时禁用该功能并保留可用显隐键，不保留半套绑定。
            let mut runtime_cfg = cfg.clone();
            if let Err(e) = apply_shortcuts(&handle, &runtime_cfg) {
                runtime_cfg.selection_search_enabled = false;
                if apply_shortcuts(&handle, &runtime_cfg).is_err() {
                    runtime_cfg.shortcut = config::DEFAULT_SHORTCUT.to_string();
                    runtime_cfg.selection_shortcut = config::DEFAULT_SELECTION_SHORTCUT.to_string();
                    if let Err(fallback_error) = apply_shortcuts(&handle, &runtime_cfg) {
                        kdlog!(error, "shortcut", "默认快捷键回退也失败: {fallback_error}");
                    }
                }
                kdlog!(warn, "shortcut", "启动快捷键回退：{e}；划词搜索已关闭");
                {
                    let state: State<AppState> = handle.state();
                    let mut cfg = state.cfg.lock().expect("cfg lock");
                    *cfg = runtime_cfg;
                    save_locked_runtime_config(&handle, &mut cfg);
                    *state.startup_warning.lock().expect("startup warning lock") = Some(format!(
                        "快捷键注册失败，已暂时关闭划词搜索并回退可用绑定：{e}"
                    ));
                }
            }

            // git 仓库定时更新调度（每 30s 检查到期源）
            start_git_scheduler(&handle);

            // 兜底：前端异常（如脚本崩溃）无法发出 frontend_ready 时，
            // 3 秒后强制显示窗口，避免应用永远不可见
            let bg = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                if !FRONTEND_SHOWN.swap(true, Ordering::SeqCst) {
                    reveal(&bg);
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            ui_mode,
            search,
            add_search_history,
            get_search_history,
            clear_search_history,
            get_index_stats,
            scope_check,
            health_check,
            health_fix_all,
            import_scope_rules,
            export_scope_rules,
            load_config_profile,
            list_config_profiles,
            save_config_profile,
            apply_scope_template,
            get_scope_templates,
            rescan,
            pick_folder,
            expand_context,
            get_synonyms,
            save_synonyms,
            get_stopwords,
            save_stopwords,
            save_scope_preset,
            load_scope_preset,
            delete_scope_preset,
            list_scope_presets,
            export_config,
            import_config,
            preview_import_config,
            apply_import_config,
            open_file,
            reveal_file,
            search_apps,
            launch_app,
            ai_rerank,
            ai_test,
            encrypt_secret,
            open_logs_dir,
            hide_window,
            frontend_ready,
            git_clone,
            git_pull,
            git_remove,
            webdav_test,
            webdav_add,
            webdav_pull,
            webdav_remove,
            quit_app
        ])
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                // 点关闭 = 隐藏
                api.prevent_close();
                let _ = window.hide();
            }
            WindowEvent::Focused(false) => {
                // 失焦自动隐藏（钉住模式与原生对话框打开期间除外）
                let state: State<AppState> = window.app_handle().state();
                let pinned = state.cfg.lock().expect("cfg lock").pin_mode;
                if !pinned && !state.dialog_open.load(Ordering::SeqCst) {
                    let _ = window.hide();
                }
            }
            WindowEvent::Moved(pos) => {
                save_position_throttled(window.app_handle(), pos.x, pos.y);
            }
            WindowEvent::Resized(size) => {
                // 拖拽调整窗口尺寸：展开态记忆宽/高（节流落盘），折叠态仅记忆宽
                let state: State<AppState> = window.app_handle().state();
                let expanded = size.height > (COLLAPSED_H + 50.0) as u32;
                {
                    let mut c = state.cfg.lock().expect("cfg lock");
                    c.width = (size.width as f64 / window.scale_factor().unwrap_or(1.0)).clamp(320.0, 1600.0);
                    if expanded {
                        c.expanded_h = (size.height as f64 / window.scale_factor().unwrap_or(1.0)).clamp(200.0, 1400.0);
                    }
                }
                let pos = window.outer_position().unwrap_or_default();
                save_position_throttled(window.app_handle(), pos.x, pos.y);
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                save_position_final(app);
            }
        });
}

#[cfg(test)]
mod selection_integration_tests {
    use super::*;

    #[test]
    fn empty_shortcuts_use_independent_defaults() {
        let mut cfg = Config::default();
        cfg.selection_search_enabled = true;
        cfg.shortcut.clear();
        cfg.selection_shortcut.clear();
        normalize_shortcut_config(&mut cfg);
        assert_eq!(cfg.shortcut, config::DEFAULT_SHORTCUT);
        assert_eq!(cfg.selection_shortcut, config::DEFAULT_SELECTION_SHORTCUT);
        assert!(!shortcuts_conflict(&cfg));
    }

    #[test]
    fn selection_shortcut_conflict_is_case_insensitive_and_optional() {
        let mut cfg = Config::default();
        cfg.selection_search_enabled = true;
        cfg.shortcut = "Alt+Space".into();
        cfg.selection_shortcut = "alt+space".into();
        assert!(shortcuts_conflict(&cfg));
        cfg.selection_search_enabled = false;
        assert!(!shortcuts_conflict(&cfg));
    }

    #[test]
    fn import_diff_reports_selection_changes_and_clipboard_risk() {
        let current = Config::default();
        let mut incoming = Config::default();
        incoming.selection_search_enabled = true;
        incoming.selection_shortcut = "Alt+Shift+S".into();
        incoming.selection_clipboard_fallback = true;
        let (summary, warnings) = diff_configs(&current, &incoming);
        assert!(summary.iter().any(|line| line.contains("划词搜索：关 → 开")));
        assert!(summary.iter().any(|line| line.contains("划词快捷键")));
        assert!(summary.iter().any(|line| line.contains("Ctrl+C 回退：关 → 开")));
        assert!(warnings.iter().any(|line| line.contains("图片/文件/富文本")));
    }

    #[test]
    fn busy_selection_coalesces_to_latest_request() {
        let mut control = SelectionControl { busy: true, latest_id: 4 };
        assert_eq!(latest_selection_retry(&mut control, 1), Some(4));
        assert_eq!(latest_selection_retry(&mut control, 4), None);
    }

    #[test]
    fn window_fit_shrinks_oversized_panel_to_work_area() {
        let areas = [ScreenArea { x: 0, y: 0, width: 1920, height: 1040 }];
        assert_eq!(
            fit_window_to_area(100, 900, 600, 1400, &areas),
            Some((100, 0, 600, 1040))
        );
        assert_eq!(
            fit_window_to_area(-50, -20, 2200, 1200, &areas),
            Some((0, 0, 1920, 1040))
        );
    }

    #[test]
    fn window_fit_uses_most_overlapping_monitor() {
        let areas = [
            ScreenArea { x: -1920, y: 0, width: 1920, height: 1080 },
            ScreenArea { x: 0, y: 0, width: 1920, height: 1040 },
        ];
        assert_eq!(
            fit_window_to_area(-100, 100, 300, 600, &areas),
            Some((0, 100, 300, 600))
        );
    }
}

#[cfg(test)]
mod zero_root_watcher_tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("kd-zero-watcher-{name}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn watcher_session<F>(root: &std::path::Path, on_debounce: F) -> WatcherSession
    where
        F: FnMut() + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = notify::recommended_watcher(tx).unwrap();
        watcher.watch(root, RecursiveMode::Recursive).unwrap();
        WatcherSession {
            watcher,
            pump: spawn_watcher_pump(rx, on_debounce),
        }
    }

    #[test]
    fn zero_root_watcher_pending_event_forces_followup_scan() {
        let pending = AtomicBool::new(false);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let stats = sync_until_quiet(&pending, || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                pending.store(true, Ordering::SeqCst);
            }
            Ok(Stats::default())
        })
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(stats.docs, 0);
        assert!(!pending.load(Ordering::SeqCst));
    }

    #[test]
    fn zero_root_watcher_session_stops_and_rebuilds() {
        let root = temp_dir("lifecycle");
        let source = root.join("watched.md");
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let stopped = watcher_session(&root, move || {
            let _ = stopped_tx.send(());
        });
        assert!(stopped.stop(), "零根释放 watcher 后泵线程必须退出");

        std::fs::write(&source, "after zero root").unwrap();
        assert!(
            stopped_rx.recv_timeout(Duration::from_millis(1200)).is_err(),
            "旧 watcher 停止后修改文件不得触发同步"
        );

        let (rebuilt_tx, rebuilt_rx) = std::sync::mpsc::channel();
        let rebuilt = watcher_session(&root, move || {
            let _ = rebuilt_tx.send(());
        });
        std::fs::write(&source, "after root restored").unwrap();
        assert!(
            rebuilt_rx.recv_timeout(Duration::from_secs(4)).is_ok(),
            "重新添加根后 watcher 必须恢复事件"
        );
        assert!(rebuilt.stop());
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// 快捷键被其它程序占用时：只有快捷键配置真正变化，注册失败才允许拒绝保存。
#[cfg(test)]
mod hotkey_conflict_tests {
    use super::*;

    fn cfg_with(shortcut: &str, selection: &str, selection_enabled: bool) -> Config {
        Config {
            shortcut: shortcut.to_string(),
            selection_shortcut: selection.to_string(),
            selection_search_enabled: selection_enabled,
            ..Config::default()
        }
    }

    #[test]
    fn hotkey_conflict_unchanged_binding_is_not_a_change() {
        // 旧值未归一化（空串）等价于默认键：热键被占用时保存无关设置不得被拒
        let current = cfg_with("", "", false);
        let mut next = cfg_with(config::DEFAULT_SHORTCUT, config::DEFAULT_SELECTION_SHORTCUT, false);
        normalize_shortcut_config(&mut next);
        assert!(!shortcuts_changed(&current, &next));
    }

    #[test]
    fn hotkey_conflict_rebinding_main_shortcut_is_a_change() {
        let current = cfg_with(config::DEFAULT_SHORTCUT, config::DEFAULT_SELECTION_SHORTCUT, false);
        assert!(shortcuts_changed(&current, &cfg_with("Alt+Q", config::DEFAULT_SELECTION_SHORTCUT, false)));
    }

    #[test]
    fn hotkey_conflict_selection_shortcut_only_matters_when_enabled() {
        let current = cfg_with(config::DEFAULT_SHORTCUT, config::DEFAULT_SELECTION_SHORTCUT, false);
        // 划词未启用：改划词快捷键不会触发注册，不算变化
        assert!(!shortcuts_changed(&current, &cfg_with(config::DEFAULT_SHORTCUT, "Alt+Shift+J", false)));
        // 启用划词需要注册新键：算变化
        assert!(shortcuts_changed(
            &current,
            &cfg_with(config::DEFAULT_SHORTCUT, config::DEFAULT_SELECTION_SHORTCUT, true)
        ));
        let enabled = cfg_with(config::DEFAULT_SHORTCUT, config::DEFAULT_SELECTION_SHORTCUT, true);
        // 已启用时改划词快捷键：算变化
        assert!(shortcuts_changed(&enabled, &cfg_with(config::DEFAULT_SHORTCUT, "Alt+Shift+J", true)));
        // 关闭划词后不再注册划词键：不算变化
        assert!(!shortcuts_changed(&enabled, &cfg_with(config::DEFAULT_SHORTCUT, "Alt+Shift+J", false)));
    }
}
