//! The browser: owns the tabs and WebViews, reacts to UI and WebView2 events.
//!
//! Everything runs on the UI thread. UI callbacks and WebView2 event handlers only `post()` an
//! [`Event`]; the queue is drained from a zero-delay Slint timer, so `App::handle` is never
//! re-entered while it is already running.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Model, ModelExt, ModelRc, SharedString, VecModel};
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Controller, ICoreWebView2Environment};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

use crate::adblock::Blocklist;
use crate::config::{Config, DevtoolsDock};
use crate::favicon::{self, FaviconCache};
use crate::import::{self, Profile};
use crate::logging::{self, debug, log, trace, Level};
use crate::memory;
use crate::paths::Paths;
use crate::platform::{self, MenuItem};
use crate::shortcuts::{self, Shortcut};
use crate::storage::{
    self, Bookmarks, FolderEntry, History, Session, SessionTab, SuggestionKind, WindowState, ZoomLevels, OTHER_FOLDER,
};
use crate::tabs::{self, Action, MemoryState, Policy, Residency, TabId, TabSnapshot};
use crate::url_input;
use crate::webview::{self, DownloadState, EngineEvent, ExtensionChange, ExtensionInfo, NewWindowRequest, WebView};
use crate::{crx, devtools, mcp, update, win};

slint::include_modules!();

const WEBVIEW2_DOWNLOAD: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";

/// Internal pages are tabs whose URL names the page, so they open, switch and close like any other
/// tab (Chrome's chrome:// pages): page, URL, tab title.
const INTERNAL_PAGES: [(Page, &str, &str); 6] = [
    (Page::Bookmarks, "litebrowser://bookmarks", "書籤"),
    (Page::History, "litebrowser://history", "歷史紀錄"),
    (Page::Extensions, "litebrowser://extensions", "擴充功能"),
    (Page::Settings, "litebrowser://settings", "設定"),
    (Page::Import, "litebrowser://import", "從其他瀏覽器匯入"),
    (Page::Passwords, "litebrowser://passwords", "密碼"),
];

/// The config's dock side as the UI names it, and back.
fn dock_side(dock: DevtoolsDock) -> DockSide {
    match dock {
        DevtoolsDock::Bottom => DockSide::Bottom,
        DevtoolsDock::Left => DockSide::Left,
        DevtoolsDock::Right => DockSide::Right,
    }
}

fn devtools_dock(side: DockSide) -> DevtoolsDock {
    match side {
        DockSide::Bottom => DevtoolsDock::Bottom,
        DockSide::Left => DevtoolsDock::Left,
        DockSide::Right => DevtoolsDock::Right,
    }
}

/// What a tab with this URL shows.
fn page_of(url: &str) -> Page {
    if url.is_empty() {
        return Page::NewTab;
    }
    INTERNAL_PAGES.iter().find(|p| p.1 == url).map_or(Page::Web, |p| p.0)
}

const NO_EXTENSION_PROFILE: &str = "擴充功能還不能用：WebView2 尚未就緒，或 WebView2 Runtime 版本太舊。請稍候再試。";

// ---------------------------------------------------------------------------------------------
// Event queue

pub enum Event {
    Ui(UiEvent),
    Engine(TabId, EngineEvent),
    InitNative,
    EnvironmentReady(Result<ICoreWebView2Environment, String>),
    ViewCreated { tab: TabId, result: Result<ICoreWebView2Controller, String>, new_window: Option<NewWindowRequest> },
    ExtensionsListed(Result<Vec<ExtensionInfo>, String>),
    ExtensionInstalled { folder: String, result: Result<ExtensionInfo, String> },
    /// A store download finished; the payload is the unpacked folder name.
    ExtensionDownloaded(Result<String, String>),
    ExtensionChanged(Result<(), String>),
    /// The docked DevTools controller finished being created.
    DevtoolsViewCreated(Result<ICoreWebView2Controller, String>),
    /// The hidden WebView that gives the extensions page a profile finished being created.
    ExtensionHostCreated(Result<ICoreWebView2Controller, String>),
    /// Every WebView2 process, with the pages each renderer runs frames of.
    EngineProcesses(Vec<webview::EngineProcess>),
    /// A download started, finished, or moved between running and interrupted.
    Download { id: u64, state: DownloadState, path: String },
    /// The background update check moved on.
    Update(UpdateStep),
    /// Windows asked to paint a part of the window that something had covered.
    RepaintAll,
    Tick,
}

pub enum UpdateStep {
    /// A newer release was found and is being downloaded: its version.
    Downloading(String),
    /// That release is staged for the next start.
    Ready(String),
    UpToDate,
    /// What went wrong, as the settings page shows it.
    Failed(String),
}

#[derive(Debug)]
pub enum UiEvent {
    Command(Shortcut),
    SelectTab(usize),
    /// A tab was dragged from one slot to another.
    MoveTab(usize, usize),
    CloseTab(usize),
    Navigate(String),
    OpenUrl(String),
    /// The tab opens in front when the flag is set, here and in the two below.
    OpenUrlNewTab(String, bool),
    /// Every bookmark right inside a folder, each in a tab.
    OpenFolderTabs(String, bool),
    /// The page this many steps away in the tab's history; 0 is the page itself.
    OpenHistoryTab(i32, bool),
    /// An open tab was picked from the address bar's suggestions.
    SwitchToTab(TabId),
    Back,
    Forward,
    Reload,
    Stop,
    AddressEdited(String),
    AddressFocus(bool),
    CloseSuggestions,
    ShowPage(Page),
    RemoveBookmark(usize),
    SaveBookmark { index: usize, title: String, url: String, folder: String },
    TabListMenu(f32, f32),
    BookmarkMenu(usize),
    /// A bookmarks-bar folder: its path and the chip's bottom-left corner, logical pixels.
    BookmarkFolderMenu(String, f32, f32),
    /// The bookmarks bar's » button: the first chip that did not fit, and the button's
    /// bottom-right corner, logical pixels.
    BookmarkOverflowMenu(usize, f32, f32),
    /// Right-click on a bookmarks-bar folder: its path.
    BookmarkFolderContextMenu(String),
    /// A bookmarks-bar chip was dragged from its place to a gap between chips (0 = first).
    MoveBarItem(usize, usize),
    /// The bookmark editor window's buttons (its fields are read from the window).
    BookmarkEditor(EditorAction),
    HistorySearch(String),
    RemoveHistory(String),
    ClearHistory,
    InstallExtension(String),
    ToggleExtension(String, bool),
    RemoveExtension(String),
    OpenExtensionsFolder,
    ReloadExtensions,
    OpenDataFolder,
    OpenLogFile,
    EditBlocklist,
    MakeDefaultBrowser,
    /// The notice's or the settings page's 立即重新啟動 after an update was downloaded.
    RestartToUpdate,
    /// The settings page's 檢查更新.
    CheckUpdate,
    SaveSettings(SettingsData),
    DismissNotice,
    GeometryChanged,
    TabContextMenu(usize),
    /// The tab's speaker icon was clicked.
    ToggleMute(usize),
    /// The ⋮ button was clicked; its bottom-right corner in logical window coordinates.
    MainMenu(f32, f32),
    AddressMenu,
    ToggleDevtools,
    /// A dock button on the DevTools strip.
    DockDevtools(DockSide),
    MinimizeWindow,
    ToggleMaximizeWindow,
    CloseWindow,
    RefreshImport,
    ImportRun { bookmarks: bool, history: bool },
    ImportPasswordsCsv,
    PasswordSearch(String),
    /// A row's eye button on the passwords page, by index into the saved logins.
    TogglePassword(usize),
    CopyPassword(usize),
    /// A second launch asked this instance to open a URL.
    OpenUrlFromOtherInstance(String),
}

#[derive(Clone, Copy, Debug)]
pub enum EditorAction {
    Save,
    Cancel,
    Remove,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static QUEUE: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
    static SCHEDULED: Cell<bool> = const { Cell::new(false) };
}

pub fn post(event: Event) {
    QUEUE.with(|q| q.borrow_mut().push_back(event));
    schedule(Duration::ZERO);
}

fn schedule(delay: Duration) {
    if !SCHEDULED.with(|s| s.replace(true)) {
        slint::Timer::single_shot(delay, process_queue);
    }
}

fn process_queue() {
    SCHEDULED.with(|s| s.set(false));
    while let Some(event) = QUEUE.with(|q| q.borrow_mut().pop_front()) {
        let leftover = APP.with(move |cell| match cell.try_borrow_mut() {
            Ok(mut app) => {
                if let Some(app) = app.as_mut() {
                    app.handle(event);
                }
                None
            }
            Err(_) => Some(event),
        });
        if let Some(event) = leftover {
            QUEUE.with(|q| q.borrow_mut().push_front(event));
            schedule(Duration::from_millis(1));
            return;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Entry point

pub fn run() {
    let paths = Paths::detect();
    logging::init(&paths.log());
    log!("LiteBrowser {} starting; data dir {}", env!("CARGO_PKG_VERSION"), paths.root.display());
    log!(
        "pid {}, exe {}, {}",
        std::process::id(),
        std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
        platform::os_version()
    );

    // A URL passed on the command line (e.g. from "open with" or a second launch's forwarding).
    let launch_url = std::env::args().skip(1).find(|a| !a.starts_with('-'));

    // Single instance: a second launch forwards its URL to the first and exits.
    let instance = match platform::acquire_single_instance(launch_url.as_deref()) {
        Ok(guard) => Some(guard),
        Err(()) => {
            log!("another instance is running; forwarded URL and exiting");
            return;
        }
    };

    // Install a build downloaded last time, before any window or WebView2 exists.
    if let Ok(exe) = std::env::current_exe() {
        match update::apply_staged(&paths.root, &exe) {
            update::Applied::Replaced => {
                log!("installed a staged update; relaunching");
                // Let go of the single-instance mutex first: if the new build got there while we
                // still held it, it would take itself for a second launch and exit.
                drop(instance);
                let _ = std::process::Command::new(&exe).spawn();
                return;
            }
            update::Applied::Failed(e) => log!("update not installed: {e}"),
            update::Applied::Nothing => {}
        }
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    // Apply queued password imports before WebView2 locks its Login Data.
    apply_pending_password_imports(&paths);

    platform::create_singleton_window(|url| post(Event::Ui(UiEvent::OpenUrlFromOtherInstance(url))));

    if let Err(e) = win::select_backend() {
        log!("cannot start the UI backend: {e}");
        return;
    }
    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(e) => {
            log!("cannot create window: {e}");
            return;
        }
    };
    wire_callbacks(&ui);
    // Alt+F4, or "close window" from the taskbar or Task Manager. Our own ways out (the close
    // button, 結束, the last tab) log themselves in `App::quit`.
    ui.window().on_close_requested(|| {
        log!("quitting: the window was closed by the system (Alt+F4, taskbar or Task Manager)");
        slint::CloseRequestResponse::HideWindow
    });

    let app = App::new(ui.clone_strong(), paths, launch_url);
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    start_mcp_server();

    let tick = slint::Timer::default();
    tick.start(slint::TimerMode::Repeated, Duration::from_secs(2), || post(Event::Tick));
    slint::Timer::single_shot(Duration::from_millis(20), || post(Event::InitNative));

    if let Err(e) = ui.run() {
        log!("event loop error: {e}");
    }

    tick.stop();
    let mut restart = false;
    if let Some(mut app) = APP.with(|cell| cell.borrow_mut().take()) {
        app.shutdown();
        restart = app.restart;
    }
    platform::destroy_singleton_window();
    log!("LiteBrowser exited");
    if restart {
        // The new process installs the staged update. It must find the mutex free, as above.
        drop(instance);
        if let Err(e) = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).spawn()) {
            log!("cannot restart: {e}");
        }
    }
}

/// Starts the MCP endpoint when it is enabled, and records the URL an LLM client should use.
fn start_mcp_server() {
    let (enabled, host, port, paths) = APP.with(|cell| {
        let app = cell.borrow();
        let app = app.as_ref().expect("app exists before the event loop runs");
        (app.cfg.mcp_enabled, app.cfg.mcp_host.clone(), app.cfg.mcp_port, app.paths.clone())
    });
    if !enabled {
        return;
    }
    // Config::sanitized only lets IP addresses through.
    let host: std::net::IpAddr = host.parse().unwrap_or(std::net::Ipv4Addr::LOCALHOST.into());
    let token = mcp::generate_token();
    match mcp::serve((host, port).into(), token.clone(), std::sync::Arc::new(mcp_dispatch)) {
        Ok(mut bound) => {
            // 0.0.0.0 cannot be dialed; a client on this machine reaches it through loopback.
            if bound.ip().is_unspecified() {
                bound.set_ip(match bound.ip() {
                    std::net::IpAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                    std::net::IpAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
                });
            }
            let url = format!("http://{bound}/mcp/{token}");
            log!("MCP endpoint listening on {url}");
            // The token is new on every run, so write the current URL out for client config.
            let _ = crate::paths::write_atomic(&paths.mcp_url(), url.as_bytes());
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    app.mcp_url = url.clone();
                    app.ui.set_mcp_url(url.into());
                }
            });
        }
        Err(e) => log!("MCP endpoint failed to start: {e}"),
    }
}

/// Writes any CSV-exported passwords queued earlier into our own WebView2 store, before the
/// environment is created (WebView2 locks `Login Data` once it runs).
fn apply_pending_password_imports(paths: &Paths) {
    let pending_path = paths.root.join("pending-import.json");
    let pending = import::PendingImport::load(&pending_path);
    if pending.password_csvs.is_empty() {
        return;
    }
    let login_data = login_data_path(paths);
    let Some(key) = webview_password_key(paths) else {
        log!("pending password import deferred: WebView2 key not available yet");
        return;
    };
    let mut logins = Vec::new();
    for csv in &pending.password_csvs {
        match import::csv::read_logins_file(csv) {
            Ok(mut found) => logins.append(&mut found),
            Err(e) => log!("password CSV {}: {e}", csv.display()),
        }
    }
    match import::login_db::apply(&login_data, &key, &logins) {
        Ok(applied) => {
            log!("imported {} passwords ({} already present)", applied.added, applied.skipped_existing);
            let _ = import::PendingImport::default().save(&pending_path);
        }
        Err(e) => log!("password import deferred: {e}"),
    }
}

/// WebView2's own saved-passwords database.
fn login_data_path(paths: &Paths) -> PathBuf {
    paths.webview_data().join("EBWebView/Default/Login Data")
}

/// The AES key WebView2 encrypts our saved passwords with; `None` before WebView2's first run.
fn webview_password_key(paths: &Paths) -> Option<import::crypto::Key> {
    let local_state = paths.webview_data().join("EBWebView/Local State");
    import::crypto::key_from_local_state(&local_state, &platform::dpapi_unprotect)
}

/// More chips than fit on the widest screen (an icon-only one takes 34 px). The » menu lists the
/// rest from the bookmarks themselves.
const MAX_BAR_CHIPS: usize = 256;

// Icons.folder and Icons.globe in app.slint, for native menus.
const FOLDER_GLYPH: &str = "M 3.5 6.5 A 1.5 1.5 0 0 1 5 5 L 9.5 5 L 11.5 7 L 19 7 A 1.5 1.5 0 0 1 20.5 8.5 L 20.5 17.5 A 1.5 1.5 0 0 1 19 19 L 5 19 A 1.5 1.5 0 0 1 3.5 17.5 Z";
const GLOBE_GLYPH: &str = "M 3.5 12 A 8.5 8.5 0 1 0 20.5 12 A 8.5 8.5 0 1 0 3.5 12 M 3.5 12 L 20.5 12 M 12 3.5 A 5 8.5 0 0 0 12 20.5 A 5 8.5 0 0 0 12 3.5";

/// What a bookmark menu's icons are drawn with, at the menu's pixel size.
struct MenuIcons<'a> {
    favicons: &'a FaviconCache,
    px: u32,
    folder: Option<platform::MenuIcon>,
    globe: Option<platform::MenuIcon>,
}

/// Menu items for bookmark-folder entries, subfolders as submenus, each with its icon like on the
/// bookmarks bar. Item ids are bookmark index + 1; after the last bookmark come the subfolders, in
/// the order of their paths in `folders`.
fn bookmark_menu_items(
    bookmarks: &Bookmarks,
    icons: &mut MenuIcons,
    folders: &mut Vec<String>,
    entries: Vec<FolderEntry>,
) -> Vec<MenuItem> {
    entries
        .into_iter()
        .map(|entry| match entry {
            FolderEntry::Bookmark(i) => {
                let b = &bookmarks.items()[i];
                let icon = icons.favicons.get(&b.url).and_then(|img| favicon::menu_icon(&img, icons.px));
                MenuItem::entry(i as u32 + 1, b.title.replace('&', "&&")).with_icon(icon.or_else(|| icons.globe.clone()))
            }
            FolderEntry::Folder(sub, name) => {
                let entries = bookmarks.folder_entries(&sub);
                folders.push(sub);
                MenuItem::Submenu {
                    id: (bookmarks.items().len() + folders.len()) as u32,
                    label: name.replace('&', "&&"),
                    items: bookmark_menu_items(bookmarks, icons, folders, entries),
                    icon: icons.folder.clone(),
                }
            }
        })
        .collect()
}

/// A tab's line in a native menu: what its tab reads, cut short, since a menu grows as wide as its
/// longest line. There "&" marks a shortcut letter and a tab character starts a second column.
fn tab_menu_label(title: &str, url: &str, private: bool) -> String {
    const MAX_CHARS: usize = 60;
    let text = match (title.trim(), url.trim()) {
        ("", "") if private => "無痕分頁",
        ("", "") => "新分頁",
        ("", url) => url,
        (title, _) => title,
    };
    let mut label: String = text.chars().take(MAX_CHARS).map(|c| if c.is_control() { ' ' } else { c }).collect();
    if text.chars().nth(MAX_CHARS).is_some() {
        label.push('…');
    }
    label.replace('&', "&&")
}

fn wire_callbacks(ui: &AppWindow) {
    fn ui_post(event: UiEvent) {
        post(Event::Ui(event));
    }
    ui.on_command(|name| {
        if let Some(s) = shortcuts::from_name(&name) {
            ui_post(UiEvent::Command(s));
        }
    });
    ui.on_select_tab(|i| ui_post(UiEvent::SelectTab(i.max(0) as usize)));
    ui.on_move_tab(|from, to| ui_post(UiEvent::MoveTab(from.max(0) as usize, to.max(0) as usize)));
    ui.on_close_tab(|i| ui_post(UiEvent::CloseTab(i.max(0) as usize)));
    ui.on_tab_context_menu(|i| ui_post(UiEvent::TabContextMenu(i.max(0) as usize)));
    ui.on_toggle_tab_mute(|i| ui_post(UiEvent::ToggleMute(i.max(0) as usize)));
    ui.on_tab_list_menu(|x, y| ui_post(UiEvent::TabListMenu(x, y)));
    ui.on_main_menu(|x, y| ui_post(UiEvent::MainMenu(x, y)));
    ui.on_address_menu(|| ui_post(UiEvent::AddressMenu));
    ui.on_navigate(|text| ui_post(UiEvent::Navigate(text.into())));
    ui.on_open_url(|url| ui_post(UiEvent::OpenUrl(url.into())));
    ui.global::<Keys>().on_ctrl(win::ctrl_held);
    ui.global::<Keys>().on_shift(win::shift_held);
    ui.on_open_url_new_tab(|url, front| ui_post(UiEvent::OpenUrlNewTab(url.into(), front)));
    ui.on_open_folder_tabs(|path, front| ui_post(UiEvent::OpenFolderTabs(path.into(), front)));
    ui.on_open_history_tab(|offset, front| ui_post(UiEvent::OpenHistoryTab(offset, front)));
    ui.on_switch_to_tab(|id| ui_post(UiEvent::SwitchToTab(id.max(0) as TabId)));
    ui.on_go_back(|| ui_post(UiEvent::Back));
    ui.on_go_forward(|| ui_post(UiEvent::Forward));
    ui.on_reload(|| ui_post(UiEvent::Reload));
    ui.on_stop(|| ui_post(UiEvent::Stop));
    ui.on_address_edited(|text| ui_post(UiEvent::AddressEdited(text.into())));
    ui.on_address_focus_changed(|focused| ui_post(UiEvent::AddressFocus(focused)));
    ui.on_close_suggestions(|| ui_post(UiEvent::CloseSuggestions));
    ui.on_show_page(|page| ui_post(UiEvent::ShowPage(page)));
    ui.on_remove_bookmark(|i| ui_post(UiEvent::RemoveBookmark(i.max(0) as usize)));
    ui.on_save_bookmark(|i, title, url, folder| {
        ui_post(UiEvent::SaveBookmark { index: i.max(0) as usize, title: title.into(), url: url.into(), folder: folder.into() })
    });
    ui.on_bookmark_menu(|i| ui_post(UiEvent::BookmarkMenu(i.max(0) as usize)));
    ui.on_bookmark_folder_menu(|path, x, y| ui_post(UiEvent::BookmarkFolderMenu(path.into(), x, y)));
    ui.on_bookmark_overflow_menu(|first, x, y| ui_post(UiEvent::BookmarkOverflowMenu(first.max(0) as usize, x, y)));
    ui.on_bookmark_folder_context_menu(|path| ui_post(UiEvent::BookmarkFolderContextMenu(path.into())));
    ui.on_move_bar_item(|from, to| ui_post(UiEvent::MoveBarItem(from.max(0) as usize, to.max(0) as usize)));
    ui.on_history_search(|q| ui_post(UiEvent::HistorySearch(q.into())));
    ui.on_remove_history(|url| ui_post(UiEvent::RemoveHistory(url.into())));
    ui.on_clear_history(|| ui_post(UiEvent::ClearHistory));
    ui.on_install_extension(|url| ui_post(UiEvent::InstallExtension(url.into())));
    ui.on_toggle_extension(|id, enabled| ui_post(UiEvent::ToggleExtension(id.into(), enabled)));
    ui.on_remove_extension(|id| ui_post(UiEvent::RemoveExtension(id.into())));
    ui.on_open_extensions_folder(|| ui_post(UiEvent::OpenExtensionsFolder));
    ui.on_reload_extensions(|| ui_post(UiEvent::ReloadExtensions));
    ui.on_open_data_folder(|| ui_post(UiEvent::OpenDataFolder));
    ui.on_open_log_file(|| ui_post(UiEvent::OpenLogFile));
    ui.on_edit_blocklist(|| ui_post(UiEvent::EditBlocklist));
    ui.on_make_default_browser(|| ui_post(UiEvent::MakeDefaultBrowser));
    ui.on_restart_to_update(|| ui_post(UiEvent::RestartToUpdate));
    ui.on_check_update(|| ui_post(UiEvent::CheckUpdate));
    ui.on_save_settings(|s| ui_post(UiEvent::SaveSettings(s)));
    ui.on_dismiss_notice(|| ui_post(UiEvent::DismissNotice));
    ui.on_content_geometry_changed(|| ui_post(UiEvent::GeometryChanged));
    ui.on_toggle_devtools(|| ui_post(UiEvent::ToggleDevtools));
    ui.on_devtools_dock_to(|side| ui_post(UiEvent::DockDevtools(side)));
    ui.on_minimize_window(|| ui_post(UiEvent::MinimizeWindow));
    ui.on_toggle_maximize_window(|| ui_post(UiEvent::ToggleMaximizeWindow));
    ui.on_close_window(|| ui_post(UiEvent::CloseWindow));
    ui.on_refresh_import(|| ui_post(UiEvent::RefreshImport));
    ui.on_import_run(|bookmarks, history| ui_post(UiEvent::ImportRun { bookmarks, history }));
    ui.on_import_passwords_csv(|| ui_post(UiEvent::ImportPasswordsCsv));
    ui.on_password_search(|q| ui_post(UiEvent::PasswordSearch(q.into())));
    ui.on_toggle_password(|id| ui_post(UiEvent::TogglePassword(id.max(0) as usize)));
    ui.on_copy_password(|id| ui_post(UiEvent::CopyPassword(id.max(0) as usize)));
}

// ---------------------------------------------------------------------------------------------
// MCP bridge
//
// The MCP server runs on its own thread, but WebView2 may only be touched on the UI thread, so
// every call hops across with `invoke_from_event_loop` and waits for the answer on a channel.

type McpAnswer = std::sync::mpsc::Sender<Result<serde_json::Value, String>>;

fn mcp_dispatch(call: mcp::Call) -> Result<serde_json::Value, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    slint::invoke_from_event_loop(move || {
        let answered = APP.with(|cell| match cell.try_borrow_mut() {
            Ok(mut app) => match app.as_mut() {
                Some(app) => {
                    app.run_mcp_call(call, tx.clone());
                    true
                }
                None => false,
            },
            Err(_) => false,
        });
        if !answered {
            let _ = tx.send(Err("瀏覽器尚未就緒".into()));
        }
    })
    .map_err(|e| format!("無法送到瀏覽器：{e}"))?;
    // Long enough for a page to load and a script to run, short enough not to hang the model.
    rx.recv_timeout(Duration::from_secs(30)).map_err(|_| "瀏覽器沒有在時間內回應".to_string())?
}

/// An event as the log shows it: in full, or only its name when its fields are typed text or
/// URLs that should not be written down.
fn describe(event: &impl std::fmt::Debug, full: bool) -> String {
    let text = format!("{event:?}");
    if full {
        text.chars().take(300).collect()
    } else {
        text[..text.find([' ', '(', '{']).unwrap_or(text.len())].to_string()
    }
}

// ---------------------------------------------------------------------------------------------
// App state

struct Tab {
    id: TabId,
    url: String,
    title: String,
    pinned: bool,
    last_active_ms: u64,
    loading: bool,
    can_back: bool,
    can_forward: bool,
    view: Option<WebView>,
    /// A controller is being created for this tab.
    creating: bool,
    /// Frozen with TrySuspend (or asked to be).
    suspended: bool,
    /// The tab whose page opened this one (window.open / target=_blank).
    opener: Option<TabId>,
    /// Last URL written to history, so a reload or repeated event is not counted twice.
    recorded_url: String,
    /// The site icon, if known (empty image otherwise).
    favicon: Image,
    /// A private tab: in-memory profile, and nothing is written to history or the session.
    private: bool,
    /// Memory of the renderers running this tab, from the last measurement; 0 when unknown.
    bytes: u64,
    /// The page last reported, when it went to the background, that it holds text the user
    /// has not sent.
    unsaved: bool,
    /// The page plays sound (even while muted).
    audible: bool,
    /// The user muted the tab; outlives its WebView, like its URL.
    muted: bool,
}

impl Tab {
    fn new(id: TabId, url: String, title: String) -> Self {
        Self {
            id,
            url,
            title,
            pinned: false,
            last_active_ms: 0,
            loading: false,
            can_back: false,
            can_forward: false,
            view: None,
            creating: false,
            suspended: false,
            opener: None,
            recorded_url: String::new(),
            favicon: Image::default(),
            private: false,
            bytes: 0,
            unsaved: false,
            audible: false,
            muted: false,
        }
    }

    /// Lets go of the WebView and of everything that only lived in its page.
    fn drop_view(&mut self) {
        self.view = None;
        self.suspended = false;
        self.loading = false;
        self.bytes = 0;
        self.unsaved = false;
        self.audible = false;
    }

    /// Which site the tab shows, for the log: the host only, and nothing of a private tab's.
    fn site(&self) -> String {
        if self.private {
            "private".into()
        } else if self.url.is_empty() {
            "new tab".into()
        } else if page_of(&self.url) != Page::Web {
            self.url.clone()
        } else {
            url_input::host_of(&self.url).unwrap_or_else(|| self.url.split(':').next().unwrap_or("").to_string())
        }
    }

    fn residency(&self) -> Residency {
        if self.view.is_none() && !self.creating {
            Residency::Discarded
        } else if self.suspended {
            Residency::Suspended
        } else {
            Residency::Live
        }
    }
}

struct Models {
    tabs: Rc<VecModel<TabData>>,
    suggestions: Rc<VecModel<SuggestionData>>,
    bookmarks: Rc<VecModel<LinkData>>,
    bar: Rc<VecModel<BarItemData>>,
    history: Rc<VecModel<LinkData>>,
    top_sites: Rc<VecModel<LinkData>>,
    extensions: Rc<VecModel<ExtensionData>>,
    import_profiles: Rc<VecModel<ImportProfileData>>,
    passwords: Rc<VecModel<PasswordData>>,
}

struct App {
    ui: AppWindow,
    paths: Paths,
    cfg: Config,
    models: Models,
    hwnd: Option<HWND>,
    init_attempts: u32,
    env: Option<ICoreWebView2Environment>,
    blocklist: Rc<Blocklist>,
    tabs: Vec<Tab>,
    active: usize,
    next_id: TabId,
    closed: Vec<SessionTab>,
    bookmarks: Bookmarks,
    history: History,
    zoom: ZoomLevels,
    suggestions_open: bool,
    address_focused: bool,
    /// The user typed into the address bar since it last showed the tab's URL.
    address_edited: bool,
    history_query: String,
    usage: memory::Usage,
    started: Instant,
    last_save_ms: u64,
    session_dirty: bool,
    minimized: bool,
    /// The active page asked for full screen (a video player).
    page_fullscreen: bool,
    /// The user pressed F11.
    user_fullscreen: bool,
    /// Set when the browser is quitting because its last tab was closed: the next start is blank.
    forget_session: bool,
    /// Extension folder name → installed extension id.
    installed_extensions: BTreeMap<String, String>,
    extensions_synced: bool,
    /// A store download is in flight; the install button stays disabled until it lands.
    extension_installing: bool,
    status_message: String,
    status_message_ms: u64,
    window_state: Option<WindowState>,
    favicons: Rc<FaviconCache>,
    system_memory_free: u64,
    /// Detected browser profiles for the import page, in UI order.
    import_profiles: Vec<Profile>,
    /// The passwords page's logins and the key to decrypt them, held only while the page shows.
    saved_logins: Vec<import::login_db::SavedLogin>,
    password_key: Option<import::crypto::Key>,
    password_query: String,
    /// The docked DevTools WebView, once attached.
    devtools_view: Option<WebView>,
    devtools_creating: bool,
    pending_devtools_url: Option<String>,
    /// The tab the docked DevTools inspect.
    devtools_tab: TabId,
    /// Tabs whose DevTools the user left open. Like Chrome they come back with the tab, but only
    /// the tab in front has a DevTools WebView: one per tab would cost a renderer each.
    devtools_tabs: HashSet<TabId>,
    /// The bookmark editor window, made on first use and kept, hidden, for the next one.
    bookmark_editor: Option<BookmarkEditor>,
    /// The bookmark the editor shows: its index and URL as it opened, in case the list changed.
    editing_bookmark: Option<(usize, String)>,
    /// A hidden WebView for the extensions page while no tab has one: extensions live in the
    /// WebView2 profile, and only a WebView leads to it.
    extension_host: Option<WebView>,
    extension_host_creating: bool,
    launch_url: Option<String>,
    /// The MCP endpoint URL, when the server is running.
    mcp_url: String,
    last_tick_ms: u64,
    /// The main window's state as last logged; a new line goes out only when it changes.
    logged_window_state: String,
    /// Start again once the event loop ends, so a downloaded update gets installed.
    restart: bool,
    /// An update check (and download) is running in the background.
    update_checking: bool,
    /// Page downloads still running, by id.
    downloads_running: HashSet<u64>,
    /// Where the last finished download was saved.
    last_download: Option<PathBuf>,
}

impl App {
    fn new(ui: AppWindow, paths: Paths, launch_url: Option<String>) -> Self {
        let (cfg, cfg_error) = match Config::load(&paths.config()) {
            Ok(cfg) => (cfg, None),
            Err(e) => (Config::default(), Some(e)),
        };
        logging::set_level(Level::from_name(&cfg.log_level));
        let models = Models {
            tabs: Rc::new(VecModel::default()),
            suggestions: Rc::new(VecModel::default()),
            bookmarks: Rc::new(VecModel::default()),
            bar: Rc::new(VecModel::default()),
            history: Rc::new(VecModel::default()),
            top_sites: Rc::new(VecModel::default()),
            extensions: Rc::new(VecModel::default()),
            import_profiles: Rc::new(VecModel::default()),
            passwords: Rc::new(VecModel::default()),
        };
        ui.set_tabs(ModelRc::from(models.tabs.clone()));
        ui.set_suggestions(ModelRc::from(models.suggestions.clone()));
        // Icons are read as rows come into view: one for every site at once would be thousands of files.
        let favicons = Rc::new(FaviconCache::new(paths.root.join("favicons")));
        let with_icons = |links: &Rc<VecModel<LinkData>>| {
            let favicons = favicons.clone();
            ModelRc::new(links.clone().map(move |link| LinkData { favicon: favicons.get(&link.url).unwrap_or_default(), ..link }))
        };
        ui.set_bookmark_items(with_icons(&models.bookmarks));
        ui.set_bar_items(ModelRc::from(models.bar.clone()));
        ui.set_history_items(with_icons(&models.history));
        ui.set_top_sites(ModelRc::from(models.top_sites.clone()));
        ui.set_extensions(ModelRc::from(models.extensions.clone()));
        ui.set_import_profiles(ModelRc::from(models.import_profiles.clone()));
        ui.set_password_items(ModelRc::from(models.passwords.clone()));
        ui.set_data_dir(paths.root.display().to_string().into());
        ui.set_app_version(env!("CARGO_PKG_VERSION").into());
        ui.set_search_hint(url_input::search_hint(&cfg.search_url).into());

        let installed_extensions = std::fs::read(paths.root.join("extensions.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();

        let mut app = Self {
            blocklist: Rc::new(Blocklist::load(&paths.blocklist())),
            bookmarks: Bookmarks::load(&paths.bookmarks()),
            history: History::load(&paths.history()),
            zoom: ZoomLevels::load(&paths.zoom()),
            favicons,
            ui,
            paths,
            cfg,
            models,
            hwnd: None,
            init_attempts: 0,
            env: None,
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            closed: Vec::new(),
            suggestions_open: false,
            address_focused: false,
            address_edited: false,
            history_query: String::new(),
            usage: memory::Usage::default(),
            started: Instant::now(),
            last_save_ms: 0,
            session_dirty: false,
            minimized: false,
            page_fullscreen: false,
            user_fullscreen: false,
            forget_session: false,
            installed_extensions,
            extensions_synced: false,
            extension_installing: false,
            status_message: String::new(),
            status_message_ms: 0,
            window_state: None,
            system_memory_free: 0,
            import_profiles: Vec::new(),
            saved_logins: Vec::new(),
            password_key: None,
            password_query: String::new(),
            devtools_view: None,
            devtools_creating: false,
            pending_devtools_url: None,
            devtools_tab: 0,
            devtools_tabs: HashSet::new(),
            bookmark_editor: None,
            editing_bookmark: None,
            extension_host: None,
            extension_host_creating: false,
            launch_url,
            mcp_url: String::new(),
            last_tick_ms: 0,
            logged_window_state: String::new(),
            restart: false,
            update_checking: false,
            downloads_running: HashSet::new(),
            last_download: None,
        };
        if let Some(e) = cfg_error {
            log!("{e}");
            app.ui.set_notice(e.into());
        }
        log!("{:?}; default browser: {}", app.cfg, platform::is_default_browser());

        let mut session = Session::load(&app.paths.session());
        app.window_state = session.window.take();
        app.restore_window();
        if !app.cfg.restore_session {
            session.tabs.clear();
        }
        for t in &session.tabs {
            let idx = app.push_tab(t.url.clone(), t.title.clone());
            app.tabs[idx].pinned = t.pinned;
        }
        // A URL from the command line opens in a fresh foreground tab.
        if let Some(url) = app.launch_url.take().and_then(|u| url_input::to_url(&u, &app.cfg.search_url)) {
            let at = app.tabs.len();
            app.insert_tab(at, url, String::new(), None);
            session.active = at;
        }
        if app.tabs.is_empty() {
            app.push_tab(String::new(), String::new());
        }
        app.reorder_pinned_first();
        let active = session.active.min(app.tabs.len() - 1);
        app.ui.set_settings(app.settings_data());
        app.ui.set_window_maximized(app.ui.window().is_maximized());
        app.refresh_bookmarks();
        app.activate(active);
        if app.cfg.auto_update {
            app.check_for_update();
        }
        app
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Ui(e) => self.handle_ui(e),
            Event::Engine(tab, e) => self.handle_engine(tab, e),
            Event::InitNative => self.init_native(),
            Event::EnvironmentReady(result) => self.on_environment(result),
            Event::ViewCreated { tab, result, new_window } => self.on_view_created(tab, result, new_window),
            Event::ExtensionsListed(result) => self.on_extensions_listed(result),
            Event::ExtensionInstalled { folder, result } => self.on_extension_installed(folder, result),
            Event::ExtensionDownloaded(result) => self.on_extension_downloaded(result),
            Event::ExtensionChanged(result) => {
                if let Err(e) = result {
                    self.ui.set_extensions_message(format!("操作失敗：{e}").into());
                }
                self.request_extension_list();
            }
            Event::DevtoolsViewCreated(result) => self.on_devtools_view_created(result),
            Event::ExtensionHostCreated(result) => self.on_extension_host_created(result),
            Event::EngineProcesses(processes) => self.on_engine_processes(processes),
            Event::Download { id, state, path } => self.on_download(id, state, path),
            Event::Update(step) => self.on_update(step),
            Event::RepaintAll => self.ui.set_repaint(!self.ui.get_repaint()),
            Event::Tick => self.tick(),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Startup / shutdown

    fn init_native(&mut self) {
        let Some(hwnd) = win::hwnd_of(self.ui.window()) else {
            // The native window appears after the first event loop iterations.
            self.init_attempts += 1;
            if self.init_attempts < 200 {
                slint::Timer::single_shot(Duration::from_millis(50), || post(Event::InitNative));
            } else {
                log!("no native window handle");
            }
            return;
        };
        self.hwnd = Some(hwnd);
        win::prepare_main_window(hwnd);
        win::own_later_windows(hwnd);
        platform::set_menu_owner(hwnd);
        self.create_environment();
    }

    fn create_environment(&mut self) {
        // Always enable the remote-debugging server so DevTools can attach on demand (localhost only).
        let args = format!("{} {}", self.cfg.browser_args(), devtools::browser_switches());
        log!("creating WebView2 environment with args: {args}");
        let result = webview::create_environment(&self.paths.webview_data(), args, |result| {
            post(Event::EnvironmentReady(result));
        });
        if let Err(e) = result {
            self.on_environment(Err(e));
        }
    }

    fn on_environment(&mut self, result: Result<ICoreWebView2Environment, String>) {
        match result {
            Ok(env) => {
                log!("WebView2 environment ready, runtime {}", webview::browser_version(&env));
                self.env = Some(env);
                let active = self.active;
                self.activate(active);
            }
            Err(e) => {
                log!("WebView2 environment failed: {e}");
                self.ui.set_notice(
                    format!(
                        "無法啟動 Microsoft Edge WebView2：{e}\n請確認已安裝 WebView2 Runtime（{WEBVIEW2_DOWNLOAD}），然後重新開啟 LiteBrowser。"
                    )
                    .into(),
                );
            }
        }
    }

    fn shutdown(&mut self) {
        self.save_all();
        // Dropping the WebViews closes their controllers.
        self.devtools_view = None;
        self.tabs.clear();
        win::set_active_controller(None);
    }

    fn save_all(&mut self) {
        self.bookmarks.save_if_dirty();
        self.history.save_if_dirty();
        self.zoom.save_if_dirty();
        self.save_session();
        self.last_save_ms = self.now_ms();
    }

    /// First start: maximized (VDI screens are small). Later: as the user left it.
    fn restore_window(&self) {
        let window = self.ui.window();
        let (size, maximized) = match &self.window_state {
            Some(s) if s.width >= 400.0 && s.height >= 300.0 => ((s.width, s.height), s.maximized),
            Some(s) => ((1280.0, 820.0), s.maximized),
            None => ((1280.0, 820.0), true),
        };
        // Always give an explicit size: without one Slint resizes the window to its preferred
        // size when it is first shown, and that resize takes it out of the maximized state.
        window.set_size(slint::LogicalSize::new(size.0, size.1));
        window.set_maximized(maximized);
    }

    fn capture_window_state(&mut self) {
        let window = self.ui.window();
        if window.is_minimized() {
            return;
        }
        let maximized = window.is_maximized();
        let (width, height) = match (&self.window_state, maximized) {
            (Some(old), true) => (old.width, old.height),
            (None, true) => (1280.0, 820.0),
            (_, false) => {
                let size = window.size().to_logical(window.scale_factor());
                (size.width, size.height)
            }
        };
        self.window_state = Some(WindowState { width, height, maximized });
    }

    fn save_session(&mut self) {
        self.capture_window_state();
        // New tab pages come back too, like Chrome's; private tabs never do.
        let tabs: Vec<SessionTab> = self
            .tabs
            .iter()
            .filter(|t| !t.private)
            .map(|t| SessionTab { url: t.url.clone(), title: t.title.clone(), pinned: t.pinned })
            .collect();
        let active = self.tabs.iter().take(self.active).filter(|t| !t.private).count();
        let (tabs, active) = if self.forget_session { (Vec::new(), 0) } else { (tabs, active) };
        Session { tabs, active, window: self.window_state.clone() }.save(&self.paths.session());
        self.session_dirty = false;
    }

    // -----------------------------------------------------------------------------------------
    // UI events

    fn log_ui_event(&self, event: &UiEvent) {
        if !logging::enabled(Level::Debug) {
            return;
        }
        // What the user typed or which page they asked for: only at trace, never in private.
        let personal = matches!(
            event,
            UiEvent::Navigate(_)
                | UiEvent::OpenUrl(_)
                | UiEvent::OpenUrlNewTab(..)
                | UiEvent::OpenFolderTabs(..)
                | UiEvent::AddressEdited(_)
                | UiEvent::HistorySearch(_)
                | UiEvent::PasswordSearch(_)
                | UiEvent::RemoveHistory(_)
                | UiEvent::SaveBookmark { .. }
                | UiEvent::OpenUrlFromOtherInstance(_)
        );
        let private = self.tabs.get(self.active).is_some_and(|t| t.private);
        let text = describe(event, !personal || (logging::enabled(Level::Trace) && !private));
        match event {
            // One per keystroke, one per resize step.
            UiEvent::AddressEdited(_) | UiEvent::GeometryChanged => trace!("ui {text}"),
            _ => debug!("ui {text}"),
        }
    }

    fn handle_ui(&mut self, event: UiEvent) {
        self.log_ui_event(&event);
        match event {
            UiEvent::Command(s) => self.run_shortcut(s),
            UiEvent::SelectTab(i) => self.activate(i),
            UiEvent::MoveTab(from, to) => {
                self.move_tab(from, to);
                // The strip kept the dragged look until the rows were in their new order.
                self.ui.invoke_end_tab_drag();
            }
            UiEvent::CloseTab(i) => self.close_tab(i),
            UiEvent::TabContextMenu(i) => self.tab_context_menu(i),
            UiEvent::ToggleMute(i) => self.toggle_mute(i),
            UiEvent::MainMenu(x, y) => self.main_menu(x, y),
            UiEvent::AddressMenu => self.address_menu(),
            UiEvent::Navigate(text) => {
                if let Some(url) = url_input::to_url(&text, &self.cfg.search_url) {
                    self.navigate_active(url);
                }
            }
            UiEvent::OpenUrl(url) => self.open_url(url),
            UiEvent::OpenUrlNewTab(url, front) => self.open_in_tabs(vec![url], front),
            UiEvent::OpenFolderTabs(path, front) => self.open_folder_in_tabs(&path, front),
            UiEvent::OpenHistoryTab(0, front) => self.duplicate_tab(self.active, front),
            UiEvent::OpenHistoryTab(offset, front) => self.with_active_view(|view| {
                view.history_url(offset, move |url| post(Event::Ui(UiEvent::OpenUrlNewTab(url, front))));
            }),
            UiEvent::SwitchToTab(id) => {
                if let Some(idx) = self.index_of(id) {
                    self.activate(idx);
                }
            }
            UiEvent::Back => self.with_active_view(WebView::go_back),
            UiEvent::Forward => self.with_active_view(WebView::go_forward),
            UiEvent::Reload => self.reload_active(),
            UiEvent::Stop => self.with_active_view(WebView::stop),
            UiEvent::AddressEdited(text) => self.on_address_edited(text),
            UiEvent::AddressFocus(focused) => {
                self.address_focused = focused;
                // No SetFocus here: clicks on the bar already take focus (win.rs), and when the
                // window is re-activated Slint re-focuses the bar on its own, so taking focus
                // here stole a click that had just landed in the page.
                if !focused && self.suggestions_open {
                    self.set_suggestions_open(false);
                }
            }
            UiEvent::CloseSuggestions => {
                self.address_edited = false;
                self.set_suggestions_open(false);
                self.sync_address();
                if self.page() == Page::Web {
                    self.with_active_view(WebView::focus);
                }
            }
            UiEvent::ShowPage(page) => self.show_page(page),
            UiEvent::RemoveBookmark(i) => {
                self.bookmarks.remove(i);
                self.bookmarks.save_if_dirty();
                self.refresh_bookmarks();
                self.refresh_toolbar();
            }
            UiEvent::SaveBookmark { index, title, url, folder } => {
                self.bookmarks.update(index, &title, &url, &folder);
                self.bookmarks.save_if_dirty();
                self.refresh_bookmarks();
                self.refresh_toolbar();
            }
            UiEvent::TabListMenu(x, y) => self.tab_list_menu(x, y),
            UiEvent::BookmarkMenu(i) => self.bookmark_menu(i),
            UiEvent::BookmarkFolderMenu(path, x, y) => self.bookmark_folder_menu(&path, x, y),
            UiEvent::BookmarkOverflowMenu(first, x, y) => self.bookmark_overflow_menu(first, x, y),
            UiEvent::BookmarkFolderContextMenu(path) => self.bookmark_folder_context_menu(&path),
            UiEvent::MoveBarItem(from, to) => self.move_bar_item(from, to),
            UiEvent::BookmarkEditor(action) => self.on_bookmark_editor(action),
            UiEvent::HistorySearch(q) => {
                self.history_query = q;
                self.refresh_history();
            }
            UiEvent::RemoveHistory(url) => {
                self.history.remove_url(&url);
                self.refresh_history();
                self.refresh_top_sites();
            }
            UiEvent::ClearHistory => {
                self.history.clear();
                self.history.save_if_dirty();
                self.refresh_history();
                self.refresh_top_sites();
            }
            UiEvent::InstallExtension(url) => self.install_from_store(&url),
            UiEvent::ToggleExtension(id, enabled) => self.change_extension(id, ExtensionChange::Enable(enabled)),
            UiEvent::RemoveExtension(id) => self.change_extension(id, ExtensionChange::Remove),
            UiEvent::OpenExtensionsFolder => win::shell_open(&self.paths.extensions_dir()),
            UiEvent::ReloadExtensions => self.sync_extensions(true),
            UiEvent::OpenDataFolder => win::shell_open(&self.paths.root),
            UiEvent::OpenLogFile => self.open_in_notepad(&self.paths.log()),
            UiEvent::EditBlocklist => self.open_in_notepad(&self.paths.blocklist()),
            UiEvent::MakeDefaultBrowser => {
                let result = std::env::current_exe()
                    .map_err(|e| e.to_string())
                    .and_then(|exe| platform::make_default_browser(&exe));
                match result {
                    Ok(()) => log!("registered as a browser; opened Windows' Default apps"),
                    Err(e) => {
                        log!("cannot register as a browser: {e}");
                        self.set_status("無法向 Windows 登記為瀏覽器");
                    }
                }
            }
            UiEvent::SaveSettings(s) => self.save_settings(s),
            UiEvent::RestartToUpdate => {
                self.restart = true;
                self.quit("restarting to install the downloaded update");
            }
            UiEvent::CheckUpdate => self.check_for_update(),
            UiEvent::DismissNotice => {
                self.ui.set_notice(SharedString::new());
                self.ui.set_update_ready(false);
            }
            UiEvent::GeometryChanged => self.layout_views(),
            UiEvent::ToggleDevtools => self.toggle_devtools(),
            UiEvent::DockDevtools(side) => self.set_devtools_side(devtools_dock(side)),
            UiEvent::MinimizeWindow => self.ui.window().set_minimized(true),
            UiEvent::ToggleMaximizeWindow => {
                let maximized = !self.ui.window().is_maximized();
                self.ui.window().set_maximized(maximized);
                self.ui.set_window_maximized(maximized);
            }
            UiEvent::CloseWindow => self.quit("the window's close button"),
            UiEvent::RefreshImport => self.refresh_import(),
            UiEvent::ImportRun { bookmarks, history } => self.run_import(bookmarks, history),
            UiEvent::ImportPasswordsCsv => self.import_passwords_csv(),
            UiEvent::PasswordSearch(q) => {
                self.password_query = q;
                self.refresh_passwords();
            }
            UiEvent::TogglePassword(id) => self.toggle_password(id),
            UiEvent::CopyPassword(id) => self.copy_password(id),
            UiEvent::OpenUrlFromOtherInstance(url) => {
                // A link clicked in another app: the window comes up front, like Chrome's.
                if let Some(hwnd) = self.hwnd {
                    // Users start LiteBrowser again when they cannot find its window, so this is
                    // where a "vanished" window shows what state it was really in.
                    let before = win::window_state(hwnd);
                    let foreground = win::bring_to_front(hwnd);
                    win::focus_main_window(hwnd);
                    log!(
                        "another launch{}: window was {before}; foreground {}; now {}",
                        if url.is_empty() { String::new() } else { " opened a URL".into() },
                        if foreground { "granted" } else { "refused" },
                        win::window_state(hwnd)
                    );
                }
                if let Some(url) = url_input::to_url(&url, &self.cfg.search_url) {
                    let at = self.active + 1;
                    let idx = self.insert_tab(at, url, String::new(), None);
                    self.activate(idx);
                }
            }
        }
    }

    fn run_shortcut(&mut self, shortcut: Shortcut) {
        let count = self.tabs.len();
        match shortcut {
            Shortcut::NewTab => {
                let idx = self.insert_tab(count, String::new(), String::new(), None);
                self.activate(idx);
            }
            Shortcut::NewPrivateTab => {
                let idx = self.insert_tab(count, String::new(), String::new(), None);
                self.tabs[idx].private = true;
                self.activate(idx);
                self.set_status("無痕分頁：不會留下 Cookie、歷史紀錄或快取");
            }
            Shortcut::CloseTab => self.close_tab(self.active),
            Shortcut::ReopenClosedTab => {
                if let Some(t) = self.closed.pop() {
                    let idx = self.insert_tab(self.active + 1, t.url, t.title, None);
                    self.tabs[idx].pinned = t.pinned;
                    self.activate(idx);
                }
            }
            Shortcut::NextTab => self.activate((self.active + 1) % count),
            Shortcut::PrevTab => self.activate((self.active + count - 1) % count),
            Shortcut::SelectTab(i) => {
                if i < count {
                    self.activate(i);
                }
            }
            Shortcut::LastTab => self.activate(count - 1),
            Shortcut::FocusAddress => self.focus_address(),
            Shortcut::ToggleBookmark => {
                let tab = &self.tabs[self.active];
                if storage::is_recordable(&tab.url) {
                    let added = self.bookmarks.toggle(&tab.url.clone(), &tab.title.clone());
                    self.bookmarks.save_if_dirty();
                    self.set_status(if added { "已加入書籤" } else { "已移除書籤" });
                    self.refresh_bookmarks();
                    self.refresh_toolbar();
                }
            }
            Shortcut::ShowBookmarks => self.show_page(Page::Bookmarks),
            Shortcut::ShowHistory => self.show_page(Page::History),
            Shortcut::ShowDownloads => {
                self.ui.set_download_done(false);
                let opened = self.tabs[self.active].view.as_ref().is_some_and(WebView::open_downloads);
                if !opened {
                    // WebView2's list lives inside a page; without one, the folder is the next best.
                    match self.last_download.as_deref().and_then(Path::parent) {
                        Some(dir) => {
                            win::shell_open(dir);
                            self.set_status("這個分頁不能顯示下載清單，已開啟下載資料夾");
                        }
                        None => self.set_status("下載清單要在網頁分頁中開啟"),
                    }
                }
            }
            Shortcut::Reload => self.reload_active(),
            Shortcut::ToggleFullScreen => {
                self.user_fullscreen = !self.user_fullscreen;
                self.apply_fullscreen();
            }
            Shortcut::ExitFullScreen => {
                if self.user_fullscreen {
                    self.user_fullscreen = false;
                    self.apply_fullscreen();
                }
            }
            Shortcut::ToggleDevtools => self.toggle_devtools(),
            Shortcut::ResetZoom => self.set_site_zoom(self.active, 1.0),
        }
    }

    fn reload_active(&mut self) {
        match self.page() {
            Page::Web => {
                let tab = &self.tabs[self.active];
                if tab.view.is_some() {
                    self.with_active_view(WebView::reload);
                } else if !tab.url.is_empty() {
                    self.ensure_view(self.active);
                }
            }
            Page::History => self.refresh_history(),
            Page::Extensions => self.request_extension_list(),
            Page::Passwords => self.load_passwords(),
            _ => {}
        }
    }

    fn with_active_view(&self, f: impl FnOnce(&WebView)) {
        if let Some(view) = self.tabs.get(self.active).and_then(|t| t.view.as_ref()) {
            f(view);
        }
    }

    fn open_in_notepad(&self, path: &Path) {
        // Windows 11 has no app for .log (it asks with "Open With"), and .txt may belong to an
        // app that cannot save; Notepad reads and writes both. Where Notepad was removed, the
        // folder still lets the user pick the file up.
        if std::process::Command::new("notepad.exe").arg(path).spawn().is_err() {
            win::shell_open(&self.paths.root);
        }
    }

    fn focus_address(&mut self) {
        if let Some(hwnd) = self.hwnd {
            win::focus_main_window(hwnd);
        }
        self.ui.invoke_focus_address();
    }

    fn set_status(&mut self, message: &str) {
        self.status_message = message.to_string();
        self.status_message_ms = self.now_ms();
        self.refresh_status();
    }

    // -----------------------------------------------------------------------------------------
    // Tabs

    fn push_tab(&mut self, url: String, title: String) -> usize {
        let at = self.tabs.len();
        self.insert_tab(at, url, title, None)
    }

    fn insert_tab(&mut self, at: usize, url: String, title: String, opener: Option<TabId>) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        let mut tab = Tab::new(id, url, title);
        tab.opener = opener;
        tab.last_active_ms = self.now_ms();
        tab.favicon = self.favicons.get(&tab.url).unwrap_or_default();
        let at = at.min(self.tabs.len());
        self.tabs.insert(at, tab);
        if at <= self.active && self.tabs.len() > 1 {
            self.active += 1;
        }
        self.session_dirty = true;
        at
    }

    /// Opens links picked in the active tab next to it, in order; those of a private tab stay
    /// private. They load when first shown, so a background tab costs no memory.
    fn open_in_tabs(&mut self, urls: Vec<String>, front: bool) {
        let private = self.tabs.get(self.active).is_some_and(|t| t.private);
        let first = self.active + 1;
        let count = urls.len();
        for (i, url) in urls.into_iter().enumerate() {
            let at = self.insert_tab(first + i, url, String::new(), None);
            self.tabs[at].private = private;
        }
        if front && count > 0 {
            self.activate(first);
        } else {
            self.refresh_tabs();
            self.refresh_status();
        }
    }

    fn open_folder_in_tabs(&mut self, path: &str, front: bool) {
        /// Chrome asks from this many on.
        const ASK_FROM: usize = 15;
        let urls: Vec<String> = self
            .bookmarks
            .folder_entries(path)
            .into_iter()
            .filter_map(|e| match e {
                FolderEntry::Bookmark(i) => Some(self.bookmarks.items()[i].url.clone()),
                FolderEntry::Folder(..) => None,
            })
            .collect();
        if urls.len() < ASK_FROM || platform::confirm(&format!("要開啟這個資料夾裡的 {} 個書籤嗎？", urls.len())) {
            self.open_in_tabs(urls, front);
        }
    }

    fn index_of(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// What the active tab shows.
    fn page(&self) -> Page {
        self.tabs.get(self.active).map_or(Page::NewTab, |t| page_of(&t.url))
    }

    fn activate(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        let now = self.now_ms();
        if idx != self.active {
            if let Some(old) = self.tabs.get_mut(self.active) {
                old.last_active_ms = now;
            }
            self.active = idx;
            log!("tab {}: switched to ({}, {} tabs)", self.tabs[idx].id, self.tabs[idx].site(), self.tabs.len());
            // A video that was playing full screen is no longer the tab on screen.
            if self.page_fullscreen {
                self.page_fullscreen = false;
                self.apply_fullscreen();
            }
        }
        let page = self.page();
        // Docked DevTools inspect one tab's page; left open they would show it over another tab.
        let inspected = self.tabs[idx].id == self.devtools_tab && page == Page::Web;
        if !inspected && (self.devtools_view.is_some() || self.devtools_creating) {
            self.close_devtools();
        }
        self.suggestions_open = false;
        self.address_edited = false;
        let tab = &mut self.tabs[idx];
        tab.last_active_ms = now;
        if let Some(view) = &tab.view {
            if tab.suspended {
                view.resume();
                tab.suspended = false;
            }
            view.set_low_memory(false);
        }
        if page == Page::Extensions {
            self.ensure_extension_host();
        } else {
            self.extension_host = None;
        }
        // An internal page loads its data as it comes on screen, when its fields start out empty.
        if page != self.ui.get_page() {
            if self.ui.get_page() == Page::Passwords {
                self.forget_passwords();
            }
            self.ui.set_page(page);
            match page {
                Page::Bookmarks => self.refresh_bookmarks(),
                Page::History => {
                    self.history_query.clear();
                    self.refresh_history();
                }
                Page::Extensions => {
                    self.ui.set_extensions_message(SharedString::new());
                    self.request_extension_list();
                }
                Page::Settings => {
                    self.ui.set_settings(self.settings_data());
                    self.ui.set_default_browser(platform::is_default_browser());
                }
                Page::Import => {
                    if self.import_profiles.is_empty() {
                        self.refresh_import();
                    }
                }
                Page::Passwords => self.load_passwords(),
                Page::NewTab | Page::Web => {}
            }
        }
        self.ensure_view(idx);
        self.layout_views();
        match page {
            Page::NewTab => {
                self.refresh_top_sites();
                self.focus_address();
            }
            Page::Web => self.with_active_view(WebView::focus),
            // Keys belong to the page on screen, not to a WebView hidden behind it.
            _ => {
                if let Some(hwnd) = self.hwnd {
                    win::focus_main_window(hwnd);
                }
                self.ui.invoke_focus_shortcuts();
            }
        }
        self.reopen_devtools();
        self.session_dirty = true;
        self.refresh_all();
        self.apply_policy(None);
    }

    fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        // Closing the last tab closes the browser (like Chrome). Quitting this way means the user
        // finished with those tabs, so the next start is blank; closing the window with X restores.
        if self.tabs.len() == 1 {
            self.forget_session = true;
            self.quit("the last tab was closed");
            return;
        }
        let opener = self.remove_tab(idx);
        if idx < self.active {
            self.active -= 1;
        } else if idx == self.active {
            // Back to the page that opened it (e.g. after a login popup), else the neighbour.
            self.active = opener.and_then(|id| self.index_of(id)).unwrap_or(idx.min(self.tabs.len() - 1));
        }
        let active = self.active;
        self.activate(active);
    }

    /// Takes a tab out of the strip, closing its WebView, and returns its opener. The caller puts
    /// `active` right.
    fn remove_tab(&mut self, idx: usize) -> Option<TabId> {
        let tab = self.tabs.remove(idx);
        log!("tab {}: closed ({})", tab.id, tab.site());
        if !tab.url.is_empty() && !tab.private {
            self.closed.push(SessionTab { url: tab.url.clone(), title: tab.title.clone(), pinned: tab.pinned });
            if self.closed.len() > 25 {
                self.closed.remove(0);
            }
        }
        self.session_dirty = true;
        tab.opener
    }

    fn navigate_active(&mut self, url: String) {
        let idx = self.active;
        self.load(idx, url);
        self.activate(idx);
    }

    /// Opens a URL from the bookmarks bar, a suggestion or an internal page, in the active tab like
    /// Chrome's history and bookmarks pages do.
    fn open_url(&mut self, url: String) {
        self.navigate_active(url);
    }

    /// Points a tab at `url`. A web page loads in the tab's WebView; an internal page lets go of it.
    fn load(&mut self, idx: usize, url: String) {
        let page = page_of(&url);
        let tab = &mut self.tabs[idx];
        // An internal page's title is not the web page's, which brings its own once it loads.
        if page_of(&tab.url) != Page::Web {
            tab.title.clear();
        }
        tab.url = url;
        self.session_dirty = true;
        if page != Page::Web {
            tab.title = INTERNAL_PAGES.iter().find(|p| p.0 == page).map_or("", |p| p.2).to_string();
            tab.favicon = Image::default();
            tab.drop_view();
            // A WebView still on its way is closed when it arrives (on_view_created).
            tab.creating = false;
            return;
        }
        tab.loading = true;
        match &tab.view {
            Some(view) => view.navigate(&tab.url),
            None => self.ensure_view(idx),
        }
    }

    /// Creates the WebView for a tab that shows a web page but has none yet.
    fn ensure_view(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get(idx) else { return };
        if tab.view.is_some() || tab.creating || page_of(&tab.url) != Page::Web {
            return;
        }
        let id = tab.id;
        self.start_create_view(id, None);
    }

    fn start_create_view(&mut self, id: TabId, new_window: Option<NewWindowRequest>) {
        let (Some(env), Some(hwnd), Some(idx)) = (self.env.clone(), self.hwnd, self.index_of(id)) else {
            if let Some(req) = new_window {
                req.complete_handled();
            }
            return;
        };
        self.tabs[idx].creating = true;
        self.tabs[idx].loading = true;
        let pending = Rc::new(RefCell::new(new_window));
        let pending_cb = pending.clone();
        let private = self.tabs[idx].private;
        let started = webview::create_controller(&env, hwnd, private, move |result| {
            let new_window = pending_cb.borrow_mut().take();
            post(Event::ViewCreated { tab: id, result, new_window });
        });
        if let Err(e) = started {
            log!("CreateCoreWebView2Controller failed: {e}");
            self.tabs[idx].creating = false;
            self.tabs[idx].loading = false;
            if let Some(req) = pending.borrow_mut().take() {
                req.complete_handled();
            }
            self.set_status(&format!("無法建立網頁：{e}"));
        }
    }

    fn on_view_created(
        &mut self,
        id: TabId,
        result: Result<ICoreWebView2Controller, String>,
        new_window: Option<NewWindowRequest>,
    ) {
        let Some(idx) = self.index_of(id).filter(|&i| page_of(&self.tabs[i].url) == Page::Web) else {
            // Tab closed, or turned into an internal page, while its WebView was being created.
            if let Ok(controller) = result {
                unsafe {
                    let _ = controller.Close();
                }
            }
            if let Some(req) = new_window {
                req.complete_handled();
            }
            return;
        };
        self.tabs[idx].creating = false;
        let env = self.env.clone();
        let attached = match (result, env) {
            (Ok(controller), Some(env)) => {
                let blocklist = self.cfg.adblock.then(|| self.blocklist.clone());
                WebView::attach(controller, &env, id, blocklist).map_err(|e| e.message().to_string())
            }
            (Err(e), _) => Err(e),
            (Ok(_), None) => Err("WebView2 環境已關閉".into()),
        };
        match attached {
            Ok(view) => {
                log!("tab {id}: page view created ({})", self.tabs[idx].site());
                if !self.tabs[idx].private {
                    view.watch_page_errors(id);
                    if logging::enabled(Level::Debug) {
                        view.set_page_log(true);
                    }
                }
                if self.tabs[idx].muted {
                    view.set_muted(true);
                }
                view.set_dark(self.cfg.dark_mode);
                match new_window {
                    // The page's window.open() gets this WebView, so window.opener keeps working.
                    Some(req) => unsafe {
                        let _ = req.args.SetNewWindow(&view.core);
                        let _ = req.deferral.Complete();
                    },
                    None => {
                        let url = self.tabs[idx].url.clone();
                        view.navigate(&url);
                    }
                }
                let tab = &mut self.tabs[idx];
                tab.view = Some(view);
                tab.suspended = false;
                self.apply_zoom(idx);
                self.layout_views();
                // Focus the page unless the user has started typing a new address meanwhile.
                if idx == self.active && !self.address_edited {
                    self.with_active_view(WebView::focus);
                }
                if !self.extensions_synced {
                    self.sync_extensions(false);
                }
            }
            Err(e) => {
                log!("tab {id}: cannot create WebView: {e}");
                self.tabs[idx].loading = false;
                if let Some(req) = new_window {
                    req.complete_handled();
                }
                self.set_status(&format!("無法建立網頁：{e}"));
            }
        }
        self.refresh_all();
        self.apply_policy(None);
    }

    fn web_shown(&self) -> bool {
        self.page() == Page::Web && !self.suggestions_open && !self.minimized
    }

    /// Shows the active tab's WebView over the page area (or hides it when a Slint page or the
    /// suggestion list needs that space), hides the others, and positions the DevTools view.
    fn layout_views(&mut self) {
        let show = self.web_shown();
        let bounds = self.web_view_bounds();
        let mut active_controller = None;
        for (i, tab) in self.tabs.iter().enumerate() {
            let Some(view) = &tab.view else { continue };
            if i == self.active {
                trace!("layout: tab {} at {:?}, shown={show}", tab.id, (bounds.left, bounds.top, bounds.right, bounds.bottom));
                view.set_bounds(bounds);
                view.set_visible(show);
                active_controller = Some(view.controller.clone());
            } else {
                view.set_visible(false);
            }
        }
        win::set_active_controller(active_controller);

        if let Some(view) = &self.devtools_view {
            view.set_bounds(self.devtools_bounds());
            view.set_visible(show);
        }
    }

    /// Hides every piece of chrome and gives the page the whole window, or puts it all back.
    fn apply_fullscreen(&mut self) {
        let on = self.page_fullscreen || self.user_fullscreen;
        if on == self.ui.get_fullscreen() {
            return;
        }
        self.ui.set_fullscreen(on);
        self.ui.window().set_fullscreen(on);
        // The omnibox is hidden now; if it had the focus, F11 would no longer reach us.
        if on {
            self.ui.invoke_focus_shortcuts();
        }
        // Esc is only taken from the page while *we* are the ones holding full screen; a page's
        // own full screen leaves on Esc by itself.
        webview::set_browser_fullscreen(self.user_fullscreen);
        // The chrome is gone, so `web-slot` has grown. Slint reports that through
        // `content-geometry-changed`, but move the native views now so there is no blank frame.
        self.layout_views();
        if let Some(hwnd) = self.hwnd {
            win::repaint_all(hwnd);
        }
    }

    fn rect_from(&self, x: f32, y: f32, w: f32, h: f32) -> RECT {
        let scale = self.ui.window().scale_factor();
        let (x, y, w, h) = (x * scale, y * scale, w * scale, h * scale);
        RECT { left: x.round() as i32, top: y.round() as i32, right: (x + w).round() as i32, bottom: (y + h).round() as i32 }
    }

    fn web_view_bounds(&self) -> RECT {
        self.rect_from(
            self.ui.get_web_view_x(),
            self.ui.get_web_view_y(),
            self.ui.get_web_view_width(),
            self.ui.get_web_view_height(),
        )
    }

    fn devtools_bounds(&self) -> RECT {
        self.rect_from(
            self.ui.get_devtools_x(),
            self.ui.get_devtools_y(),
            self.ui.get_devtools_width(),
            self.ui.get_devtools_height(),
        )
    }

    fn discard(&mut self, id: TabId) {
        let Some(idx) = self.index_of(id) else { return };
        let tab = &self.tabs[idx];
        if idx == self.active || tab.creating || tab.view.is_none() {
            return;
        }
        // Enough to tell which rule fired: idle time, the tab cap, the budget or low free memory.
        let idle_s = self.now_ms().saturating_sub(tab.last_active_ms) / 1000;
        let resident = self.tabs.iter().filter(|t| t.residency() != Residency::Discarded).count();
        let tab = &mut self.tabs[idx];
        log!(
            "tab {id}: discarded ({}, {} MB, idle {idle_s}s; {resident} tabs hold pages, browser {} MB, {} MB free)",
            tab.site(),
            tab.bytes >> 20,
            self.usage.bytes >> 20,
            self.system_memory_free >> 20
        );
        tab.drop_view();
    }

    fn suspend(&mut self, id: TabId) {
        let Some(idx) = self.index_of(id) else { return };
        let tab = &mut self.tabs[idx];
        if idx == self.active || tab.suspended {
            return;
        }
        if let Some(view) = &tab.view {
            log!("tab {id}: frozen ({})", tab.site());
            view.set_visible(false);
            view.try_suspend(id);
            tab.suspended = true;
        }
    }

    /// Puts the tab's page at the zoom its site was last left at.
    fn apply_zoom(&self, idx: usize) {
        let Some(view) = self.tabs.get(idx).and_then(|t| t.view.as_ref()) else { return };
        let target = url_input::host_of(&self.tabs[idx].url).map_or(1.0, |host| self.zoom.get(&host));
        if (view.zoom() - target).abs() > 0.001 {
            view.set_zoom(target);
        }
    }

    /// Makes `factor` the zoom of the tab's site: remembered, and the site's other tabs follow,
    /// like Chrome.
    fn set_site_zoom(&mut self, idx: usize, factor: f64) {
        let tab = &self.tabs[idx];
        // WebView2 keeps a zoom we set across the tab's navigations, but drops one made with
        // Ctrl+± or the wheel on the next page and reports that drop as a change, which would
        // forget the site's zoom. Setting it ourselves makes it stick. Our own sets raise no
        // ZoomFactorChanged, so this does not come back here.
        if let Some(view) = &tab.view {
            view.set_zoom(factor);
        }
        // A private tab follows the sites' zoom but leaves no record of its visits.
        let Some(host) = url_input::host_of(&tab.url).filter(|_| !tab.private) else { return };
        self.zoom.set(&host, factor);
        for i in 0..self.tabs.len() {
            if i != idx && url_input::host_of(&self.tabs[i].url).as_deref() == Some(host.as_str()) {
                self.apply_zoom(i);
            }
        }
    }

    fn on_engine_processes(&mut self, processes: Vec<webview::EngineProcess>) {
        let bytes: HashMap<u32, u64> = processes.iter().map(|p| (p.pid, memory::private_memory(p.pid))).collect();
        let frames: Vec<Option<u32>> = self.tabs.iter().map(|t| t.view.as_ref().and_then(WebView::frame_id)).collect();
        let renderers: Vec<(u32, Vec<u32>)> =
            processes.iter().filter(|p| p.kind == "renderer").map(|p| (p.pid, p.pages.clone())).collect();
        let size = |pid: u32| bytes.get(&pid).copied().unwrap_or(0);
        for (tab, bytes) in self.tabs.iter_mut().zip(memory::per_tab(&frames, &renderers, size)) {
            tab.bytes = bytes;
        }
        // What the browser holds besides its tabs, so a log can tell a leak (a renderer no tab
        // owns) from the shared processes every page needs.
        if logging::enabled(Level::Trace) {
            let rows: Vec<_> = processes.iter().map(|p| (p.kind, p.pages.as_slice(), size(p.pid))).collect();
            trace!(
                "memory by process: app {} MB, {}",
                memory::private_memory(std::process::id()) >> 20,
                memory::by_kind(&rows, &frames)
            );
        }
    }

    fn apply_policy(&mut self, memory: Option<MemoryState>) {
        let snapshots: Vec<TabSnapshot> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| TabSnapshot {
                id: t.id,
                residency: t.residency(),
                active: i == self.active,
                pinned: t.pinned,
                unsaved: t.unsaved,
                // Muting is how the user says the sound may go.
                audible: t.audible && !t.muted,
                last_active_ms: t.last_active_ms,
                bytes: t.bytes,
            })
            .collect();
        let actions = tabs::plan(&snapshots, self.now_ms(), memory, &Policy::from_config(&self.cfg));
        if actions.is_empty() {
            return;
        }
        for action in actions {
            match action {
                Action::Suspend(id) => self.suspend(id),
                Action::Discard(id) => self.discard(id),
            }
        }
        self.refresh_tabs();
        self.refresh_status();
    }

    // -----------------------------------------------------------------------------------------
    // WebView2 events

    fn handle_engine(&mut self, id: TabId, event: EngineEvent) {
        let Some(idx) = self.index_of(id) else {
            match event {
                EngineEvent::NewWindow(req) => req.complete_handled(),
                // The docked DevTools view is not a tab (id 0), but its keys still drive the
                // browser — F12 there must close it.
                EngineEvent::Shortcut(s) => self.run_shortcut(s),
                EngineEvent::ProcessFailed { detail, .. } => log!("view {id} (not a tab): WebView2 {detail}"),
                _ => {}
            }
            return;
        };
        let is_active = idx == self.active;
        match event {
            EngineEvent::TitleChanged(title) => {
                trace!("tab {id}: title changed");
                let tab = &mut self.tabs[idx];
                tab.title = title;
                if !tab.private {
                    self.history.update_title(&tab.url, &tab.title);
                }
                self.session_dirty = true;
                self.refresh_tabs();
                if is_active {
                    self.refresh_title();
                }
            }
            EngineEvent::SourceChanged(url) => {
                let tab = &mut self.tabs[idx];
                if tab.url != url {
                    tab.url = url;
                    debug!("tab {id}: now on {}", tab.site());
                    tab.favicon = Image::default();
                    self.session_dirty = true;
                    // Show a cached icon immediately; a fresh one may arrive via FaviconChanged.
                    self.set_tab_favicon_from_cache(idx);
                }
                // The page's zoom carries across navigations, so each site gets its own here. On
                // every change, not only when the URL differs: the omnibox and MCP set the tab's
                // URL before the page loads.
                self.apply_zoom(idx);
                let tab = &mut self.tabs[idx];
                if tab.recorded_url != tab.url && !tab.private {
                    tab.recorded_url = tab.url.clone();
                    self.history.record(&tab.url, &tab.title, storage::now_secs());
                }
                self.refresh_tabs();
                if is_active {
                    self.sync_address();
                    self.refresh_toolbar();
                }
            }
            EngineEvent::NavigationStarting => {
                debug!("tab {id}: navigation starting");
                self.tabs[idx].loading = true;
                // The new document starts without the old one's typing.
                self.tabs[idx].unsaved = false;
                self.refresh_tabs();
                if is_active {
                    self.refresh_toolbar();
                }
            }
            EngineEvent::NavigationCompleted(error) => {
                match error {
                    Some(error) => log!("tab {id}: page failed to load ({}): {error}", self.tabs[idx].site()),
                    None => debug!("tab {id}: page loaded ({})", self.tabs[idx].site()),
                }
                self.tabs[idx].loading = false;
                self.refresh_tabs();
                if is_active {
                    self.refresh_toolbar();
                    self.reopen_devtools();
                }
            }
            EngineEvent::HistoryChanged { can_back, can_forward } => {
                trace!("tab {id}: history back={can_back} forward={can_forward}");
                self.tabs[idx].can_back = can_back;
                self.tabs[idx].can_forward = can_forward;
                if is_active {
                    self.refresh_toolbar();
                }
            }
            EngineEvent::NewWindow(req) => {
                debug!("tab {id}: the page opens a window{}", if req.background { " (background tab)" } else { "" });
                self.on_new_window(idx, req)
            }
            EngineEvent::CloseRequested => {
                log!("tab {id}: the page closed itself (window.close)");
                self.close_tab(idx);
            }
            EngineEvent::ProcessFailed { detail, mut frame_hosts } => {
                let tab = &self.tabs[idx];
                let frames = if tab.private || frame_hosts.is_empty() {
                    String::new()
                } else {
                    // A page with ten diagrams has ten frames from one host.
                    frame_hosts.sort();
                    let hosts: Vec<String> = frame_hosts
                        .chunk_by(|a, b| a == b)
                        .map(|same| if same.len() > 1 { format!("{} ×{}", same[0], same.len()) } else { same[0].clone() })
                        .collect();
                    format!("; frames: {}", hosts.join(", "))
                };
                log!("tab {id} ({}): WebView2 {detail}{frames}", tab.site());
            }
            EngineEvent::RendererGone => {
                log!("tab {id}: page renderer gone; {}", if is_active { "reloading" } else { "discarded" });
                self.tabs[idx].drop_view();
                if is_active {
                    self.set_status("分頁的網頁程序結束了，已重新載入");
                    self.ensure_view(idx);
                }
                self.refresh_all();
            }
            EngineEvent::BrowserGone => self.on_browser_gone(),
            EngineEvent::Shortcut(s) => {
                debug!("tab {id}: shortcut {s:?}");
                self.run_shortcut(s)
            }
            EngineEvent::SuspendFinished(ok) => {
                debug!("tab {id}: {}", if ok { "frozen" } else { "refused to freeze; asked to trim memory" });
                if !ok {
                    // Could not freeze (e.g. audio playing); at least ask it to trim memory.
                    if let Some(view) = &self.tabs[idx].view {
                        view.set_low_memory(true);
                    }
                }
                self.refresh_tabs();
            }
            EngineEvent::UnsavedInput(unsaved) => {
                // Explains in the log why a tab stays loaded past its discard time.
                if self.tabs[idx].unsaved != unsaved {
                    log!("tab {id}: {}", if unsaved { "holds unsent input" } else { "unsent input gone" });
                }
                self.tabs[idx].unsaved = unsaved;
            }
            EngineEvent::Audible(playing) => {
                trace!("tab {id}: audible={playing}");
                self.tabs[idx].audible = playing;
                self.refresh_tabs();
            }
            EngineEvent::Zoom(factor) => {
                trace!("tab {id}: zoom {factor}");
                self.set_site_zoom(idx, factor);
            }
            EngineEvent::FullScreen(on) => {
                debug!("tab {id}: page full screen {on}");
                // A background tab's video must not take over the window.
                if idx == self.active {
                    self.page_fullscreen = on;
                    self.apply_fullscreen();
                }
            }
            EngineEvent::Favicon(bytes) => {
                trace!("tab {id}: favicon, {} bytes", bytes.len());
                // The new page has no icon: drop the previous page's from the tab, cache nothing.
                if bytes.is_empty() {
                    self.tabs[idx].favicon = Image::default();
                    self.refresh_tabs();
                    return;
                }
                let url = self.tabs[idx].url.clone();
                // The disk cache would record a private visit, so a private tab's icon lives
                // only on that tab.
                if self.tabs[idx].private {
                    if let Some(image) = favicon::decode_png(&bytes) {
                        self.tabs[idx].favicon = image;
                        self.refresh_tabs();
                    }
                    return;
                }
                if let Some(image) = self.favicons.store(&url, &bytes) {
                    // Apply to every tab on the same host.
                    let host = url_input::host_of(&url);
                    for tab in &mut self.tabs {
                        if url_input::host_of(&tab.url) == host {
                            tab.favicon = image.clone();
                        }
                    }
                    self.refresh_tabs();
                    // The bookmarks bar is always on screen, so it cannot wait for a page switch.
                    if self.bookmarks.items().iter().any(|b| url_input::host_of(&b.url) == host) {
                        self.refresh_bookmarks();
                    }
                    if matches!(self.page(), Page::History | Page::NewTab) {
                        self.refresh_history();
                        self.refresh_top_sites();
                    }
                }
            }
        }
    }

    fn on_new_window(&mut self, opener_idx: usize, req: NewWindowRequest) {
        let (opener, private) = (self.tabs[opener_idx].id, self.tabs[opener_idx].private);
        let lazy_url = !req.uri.is_empty() && req.uri != "about:blank";
        if req.background && lazy_url {
            // Ctrl/middle click: a discarded tab that loads when first opened. Costs no memory.
            req.complete_handled();
            let idx = self.insert_tab(opener_idx + 1, req.uri, String::new(), Some(opener));
            self.tabs[idx].private = private;
            self.refresh_all();
            return;
        }
        // window.open() without a URL: the opener fills the page in; show it as a web page anyway.
        let url = if req.uri.is_empty() { "about:blank".to_string() } else { req.uri.clone() };
        let idx = self.insert_tab(opener_idx + 1, url, String::new(), Some(opener));
        self.tabs[idx].private = private;
        let id = self.tabs[idx].id;
        self.start_create_view(id, Some(req));
        self.activate(idx);
    }

    fn on_download(&mut self, id: u64, state: DownloadState, path: String) {
        match state {
            DownloadState::InProgress => {
                if !self.downloads_running.insert(id) {
                    return;
                }
            }
            // StateChanged can repeat; only a running download can finish.
            DownloadState::Completed | DownloadState::Canceled | DownloadState::Interrupted => {
                if !self.downloads_running.remove(&id) {
                    return;
                }
            }
        }
        debug!("download {id}: {state:?} {path}");
        // The button's colour and dot are easy to miss; say it in words, with the file's name.
        let path = PathBuf::from(path);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match state {
            DownloadState::Completed => {
                self.set_status(&format!("已下載 {name}"));
                self.last_download = Some(path);
                self.ui.set_download_done(true);
            }
            DownloadState::Interrupted => self.set_status(&format!("下載失敗：{name}")),
            DownloadState::InProgress | DownloadState::Canceled => {}
        }
        self.ui.set_downloads_visible(true);
        self.ui.set_downloading(!self.downloads_running.is_empty());
    }

    fn on_browser_gone(&mut self) {
        if self.env.is_none() {
            return; // already restarting
        }
        log!("WebView2 browser process exited; restarting");
        for tab in &mut self.tabs {
            tab.drop_view();
            tab.creating = false;
        }
        win::set_active_controller(None);
        self.env = None;
        // The browser process took its downloads with it.
        self.downloads_running.clear();
        self.ui.set_downloading(false);
        self.extensions_synced = false;
        self.extension_host = None;
        self.extension_host_creating = false;
        self.set_status("WebView2 已重新啟動");
        self.create_environment();
    }

    // -----------------------------------------------------------------------------------------
    // Address bar and pages

    fn on_address_edited(&mut self, text: String) {
        self.address_edited = true;
        if text.trim().is_empty() {
            self.set_suggestions_open(false);
            return;
        }
        // Private tabs stay out, as in Chrome, where they live in a window of their own.
        let open: Vec<(TabId, &str, &str)> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, t)| *i != self.active && !t.private && !t.url.is_empty())
            .map(|(_, t)| (t.id, t.title.as_str(), t.url.as_str()))
            .collect();
        let items: Vec<SuggestionData> =
            storage::suggestions(&text, &open, &self.bookmarks, &self.history, &self.cfg.search_url, 8)
                .into_iter()
                .map(|s| SuggestionData {
                    title: s.title.into(),
                    url: s.url.into(),
                    kind: match s.kind {
                        SuggestionKind::Search => "search",
                        SuggestionKind::Url => "url",
                        SuggestionKind::Bookmark => "bookmark",
                        SuggestionKind::History => "history",
                        SuggestionKind::Tab(_) => "tab",
                    }
                    .into(),
                    tab_id: if let SuggestionKind::Tab(id) = s.kind { id as i32 } else { -1 },
                })
                .collect();
        self.models.suggestions.set_vec(items);
        self.ui.set_selected_suggestion(-1);
        self.set_suggestions_open(true);
    }

    fn set_suggestions_open(&mut self, open: bool) {
        if self.suggestions_open != open {
            self.suggestions_open = open;
            self.ui.set_suggestions_open(open);
            self.layout_views();
        }
    }

    fn sync_address(&mut self) {
        if self.address_focused && self.address_edited {
            return; // don't overwrite what the user is typing
        }
        self.address_edited = false;
        let url = self.tabs.get(self.active).map(|t| t.url.clone()).unwrap_or_default();
        let kind = if url.starts_with("https://") {
            "secure"
        } else if url.starts_with("http://") {
            "insecure"
        } else {
            ""
        };
        self.ui.set_site_kind(kind.into());
        self.ui.set_display_address(url_input::display(&url).into());
        self.ui.set_page_url(url.clone().into());
        self.ui.set_address(url.into());
    }

    /// Switches to the internal page's tab, opening one if there is none. A blank new tab is left
    /// as it is: the user opened it for something else.
    fn show_page(&mut self, page: Page) {
        let Some(&(_, url, _)) = INTERNAL_PAGES.iter().find(|p| p.0 == page) else { return };
        let idx = match self.tabs.iter().position(|t| t.url == url) {
            Some(idx) => idx,
            None => {
                let idx = self.push_tab(String::new(), String::new());
                self.load(idx, url.to_string());
                idx
            }
        };
        self.activate(idx);
    }

    fn settings_data(&self) -> SettingsData {
        SettingsData {
            max_live_tabs: self.cfg.max_live_tabs as i32,
            suspend_after_secs: self.cfg.suspend_after_secs as i32,
            discard_after_mins: self.cfg.discard_after_mins as i32,
            memory_budget_mb: self.cfg.memory_budget_mb as i32,
            adblock: self.cfg.adblock,
            disable_gpu: self.cfg.disable_gpu,
            restore_session: self.cfg.restore_session,
            show_bookmarks_bar: self.cfg.show_bookmarks_bar,
            search_url: self.cfg.search_url.clone().into(),
            devtools_dock: dock_side(self.cfg.devtools_dock),
            auto_update: self.cfg.auto_update,
            mcp_enabled: self.cfg.mcp_enabled,
            mcp_host: self.cfg.mcp_host.clone().into(),
            mcp_port: self.cfg.mcp_port as i32,
            dark_mode: self.cfg.dark_mode,
            log_level: Level::from_name(&self.cfg.log_level) as i32,
        }
    }

    fn save_settings(&mut self, s: SettingsData) {
        let old = self.cfg.clone();
        self.cfg = Config {
            max_live_tabs: s.max_live_tabs.max(1) as usize,
            suspend_after_secs: s.suspend_after_secs.max(0) as u64,
            discard_after_mins: s.discard_after_mins.max(0) as u64,
            memory_budget_mb: s.memory_budget_mb.max(0) as u64,
            adblock: s.adblock,
            disable_gpu: s.disable_gpu,
            restore_session: s.restore_session,
            show_bookmarks_bar: s.show_bookmarks_bar,
            search_url: s.search_url.to_string(),
            devtools_dock: devtools_dock(s.devtools_dock),
            auto_update: s.auto_update,
            mcp_enabled: s.mcp_enabled,
            mcp_host: s.mcp_host.to_string(),
            mcp_port: s.mcp_port.clamp(0, u16::MAX as i32) as u16,
            dark_mode: s.dark_mode,
            log_level: match s.log_level {
                1 => Level::Debug,
                2 => Level::Trace,
                _ => Level::Info,
            }
            .name()
            .into(),
            ..old.clone()
        }
        .sanitized();
        let saved = self.cfg.save(&self.paths.config());
        self.ui.set_settings(self.settings_data());
        self.ui.set_search_hint(url_input::search_hint(&self.cfg.search_url).into());
        if old.log_level != self.cfg.log_level {
            let was_debug = logging::enabled(Level::Debug);
            logging::set_level(Level::from_name(&self.cfg.log_level));
            log!("log level is now {}", self.cfg.log_level);
            let debug = logging::enabled(Level::Debug);
            if debug != was_debug {
                for view in self.tabs.iter().filter(|t| !t.private).filter_map(|t| t.view.as_ref()) {
                    view.set_page_log(debug);
                }
            }
        }
        self.layout_views();
        if old.dark_mode != self.cfg.dark_mode {
            for view in self.tabs.iter().filter_map(|t| t.view.as_ref()) {
                view.set_dark(self.cfg.dark_mode);
            }
            platform::set_dark_menus(self.dark_ui());
        }
        let needs_restart = old.disable_gpu != self.cfg.disable_gpu
            || old.adblock != self.cfg.adblock
            || old.mcp_enabled != self.cfg.mcp_enabled
            || old.mcp_host != self.cfg.mcp_host
            || old.mcp_port != self.cfg.mcp_port;
        self.set_status(match (saved.is_ok(), needs_restart) {
            (false, _) => "設定無法寫入檔案",
            (true, true) => "設定已儲存；GPU／廣告封鎖／MCP 的變更在重新啟動後生效",
            (true, false) => "設定已儲存",
        });
        self.apply_policy(None);
    }

    // -----------------------------------------------------------------------------------------
    // Extensions

    fn any_profile(&self) -> Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Profile7> {
        self.tabs.iter().filter_map(|t| t.view.as_ref()).chain(self.extension_host.as_ref()).find_map(WebView::profile)
    }

    /// Gives the extensions page a hidden WebView of its own when no tab has one (a fresh start,
    /// only the new tab page open), so extensions can be listed and installed right away.
    fn ensure_extension_host(&mut self) {
        if self.extension_host.is_some() || self.extension_host_creating || self.any_profile().is_some() {
            return;
        }
        let (Some(env), Some(hwnd)) = (self.env.clone(), self.hwnd) else { return };
        match webview::create_controller(&env, hwnd, false, |result| post(Event::ExtensionHostCreated(result))) {
            Ok(()) => self.extension_host_creating = true,
            Err(e) => log!("extension host WebView failed: {e}"),
        }
    }

    fn on_extension_host_created(&mut self, result: Result<ICoreWebView2Controller, String>) {
        self.extension_host_creating = false;
        let Some(env) = self.env.clone() else { return };
        // Tab id 0, like DevTools: no tab, so its events go nowhere. It stays hidden and blank.
        match result.and_then(|c| WebView::attach(c, &env, 0, None).map_err(|e| e.message().to_string())) {
            // Left the page meanwhile: dropping the view closes it.
            Ok(_) if self.page() != Page::Extensions => {}
            Ok(host) => {
                self.extension_host = Some(host);
                if !self.extensions_synced {
                    self.sync_extensions(false);
                }
                self.request_extension_list();
            }
            Err(e) => {
                log!("extension host WebView failed: {e}");
                self.ui.set_extensions_message(format!("無法讀取擴充功能：{e}").into());
            }
        }
    }

    /// Installs extension folders that were not installed yet (or all of them when `force`).
    fn sync_extensions(&mut self, force: bool) {
        let Some(profile) = self.any_profile() else {
            self.ui.set_extensions_message(NO_EXTENSION_PROFILE.into());
            return;
        };
        self.extensions_synced = true;
        let Ok(entries) = std::fs::read_dir(self.paths.extensions_dir()) else { return };
        let mut folders: Vec<(String, PathBuf)> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter_map(|p| Some((p.file_name()?.to_string_lossy().into_owned(), crx::manifest_dir(&p)?)))
            .collect();
        folders.sort();
        let mut started = 0;
        for (name, path) in folders {
            if !force && self.installed_extensions.contains_key(&name) {
                continue;
            }
            started += 1;
            webview::add_extension(&profile, &path, move |result| {
                post(Event::ExtensionInstalled { folder: name, result });
            });
        }
        if force {
            self.ui.set_extensions_message(
                if started == 0 { "擴充功能資料夾裡沒有可安裝的擴充功能（需要含 manifest.json 的資料夾）。" } else { "安裝中…" }.into(),
            );
            if started == 0 {
                self.request_extension_list();
            }
        }
    }

    fn on_extension_installed(&mut self, folder: String, result: Result<ExtensionInfo, String>) {
        match result {
            Ok(info) => {
                log!("extension installed: {} ({})", info.name, info.id);
                self.ui.set_extensions_message(format!("已安裝「{}」，重新整理網頁後生效。", info.name).into());
                self.installed_extensions.insert(folder, info.id);
            }
            Err(e) => {
                log!("extension {folder} failed: {e}");
                self.ui.set_extensions_message(format!("「{folder}」安裝失敗：{e}").into());
                // Remember the failure too so it is not retried on every start; "重新載入" retries.
                self.installed_extensions.insert(folder, String::new());
            }
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&self.installed_extensions) {
            let _ = crate::paths::write_atomic(&self.paths.root.join("extensions.json"), &bytes);
        }
        self.request_extension_list();
    }

    fn request_extension_list(&mut self) {
        if self.page() != Page::Extensions {
            return;
        }
        match self.any_profile() {
            Some(profile) => webview::list_extensions(&profile, |result| post(Event::ExtensionsListed(result))),
            // The extension host lists them once it is up.
            None if self.extension_host_creating => {}
            None => {
                self.models.extensions.set_vec(Vec::new());
                self.ui.set_extensions_message(NO_EXTENSION_PROFILE.into());
            }
        }
    }

    fn on_extensions_listed(&mut self, result: Result<Vec<ExtensionInfo>, String>) {
        match result {
            Ok(list) => {
                if list.is_empty() && self.ui.get_extensions_message().is_empty() {
                    self.ui.set_extensions_message("目前沒有安裝擴充功能。".into());
                }
                self.models.extensions.set_vec(
                    list.into_iter()
                        .map(|e| ExtensionData { id: e.id.into(), name: e.name.into(), enabled: e.enabled })
                        .collect::<Vec<_>>(),
                );
            }
            Err(e) => self.ui.set_extensions_message(format!("無法讀取擴充功能：{e}").into()),
        }
    }

    /// Downloads an extension from the Chrome or Edge store and installs what comes out of it.
    fn install_from_store(&mut self, input: &str) {
        if self.extension_installing {
            return;
        }
        let Some((id, stores)) = crx::parse_store_url(input) else {
            self.ui.set_extensions_message(
                "看不出擴充功能 ID。請貼上商店頁面的網址，例如 https://chromewebstore.google.com/detail/名稱/擴充功能ID \
                 或 https://microsoftedge.microsoft.com/addons/detail/名稱/擴充功能ID。"
                    .into(),
            );
            return;
        };
        if self.any_profile().is_none() {
            self.ui.set_extensions_message(NO_EXTENSION_PROFILE.into());
            return;
        }
        self.extension_installing = true;
        self.ui.set_extension_installing(true);
        self.ui.set_extensions_message(format!("正在下載 {id}…").into());

        let dir = self.paths.extensions_dir();
        std::thread::spawn(move || {
            let result = crx::install(&id, stores, &dir);
            // Events carry COM pointers, so one is only ever built on the UI thread.
            let _ = slint::invoke_from_event_loop(move || post(Event::ExtensionDownloaded(result)));
        });
    }

    fn on_extension_downloaded(&mut self, result: Result<String, String>) {
        self.extension_installing = false;
        self.ui.set_extension_installing(false);
        let folder = match result {
            Ok(folder) => folder,
            Err(e) => {
                log!("store install failed: {e}");
                self.ui.set_extensions_message(format!("下載失敗：{e}").into());
                return;
            }
        };
        let path = self.paths.extensions_dir().join(&folder);
        let name = crx::manifest_name(&path).unwrap_or_else(|| folder.clone());
        log!("downloaded extension {folder} ({name})");
        // Dropping the bookkeeping entry means a re-download reinstalls rather than being skipped,
        // here or, without a profile yet, at the next sync.
        self.installed_extensions.remove(&folder);
        let Some(profile) = self.any_profile() else {
            self.ui.set_extensions_message(format!("已下載「{name}」，但 WebView2 尚未就緒，請稍候按「重新載入」。").into());
            return;
        };
        self.ui.set_extensions_message(format!("已下載「{name}」，正在安裝…").into());
        webview::add_extension(&profile, &path, move |result| {
            post(Event::ExtensionInstalled { folder, result });
        });
    }

    fn change_extension(&mut self, id: String, change: ExtensionChange) {
        match self.any_profile() {
            Some(profile) => {
                webview::change_extension(&profile, id, change, |result| post(Event::ExtensionChanged(result)))
            }
            None => self.ui.set_extensions_message(NO_EXTENSION_PROFILE.into()),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Updates

    /// Looks for a newer release in the background and stages it for the next start: at startup
    /// when auto_update is on, and whenever the settings page asks.
    fn check_for_update(&mut self) {
        // One at a time; and once a build is staged, the next step is a restart, not another download.
        if self.update_checking || !self.ui.get_update_downloaded().is_empty() {
            return;
        }
        self.update_checking = true;
        self.ui.set_update_checking(true);
        self.ui.set_update_status("正在檢查…".into());
        let root = self.paths.root.clone();
        std::thread::spawn(move || {
            let report = |step: UpdateStep| {
                let _ = slint::invoke_from_event_loop(move || post(Event::Update(step)));
            };
            match update::check(env!("CARGO_PKG_VERSION")) {
                Ok(Some(release)) => {
                    log!("update available: {}", release.version);
                    report(UpdateStep::Downloading(release.version.clone()));
                    match update::download(&release, &root) {
                        Ok(()) => {
                            log!("update {} downloaded", release.version);
                            report(UpdateStep::Ready(release.version));
                        }
                        Err(e) => {
                            log!("update download failed: {e}");
                            report(UpdateStep::Failed(format!("下載失敗：{e}")));
                        }
                    }
                }
                Ok(None) => {
                    log!("no update available");
                    report(UpdateStep::UpToDate);
                }
                Err(e) => {
                    log!("update check failed: {e}");
                    report(UpdateStep::Failed(format!("檢查失敗：{e}")));
                }
            }
        });
    }

    fn on_update(&mut self, step: UpdateStep) {
        let status = match step {
            UpdateStep::Downloading(version) => {
                self.ui.set_update_status(format!("正在下載 {version}…").into());
                return;
            }
            UpdateStep::Ready(version) => {
                self.ui.set_notice(format!("已下載新版 {version}，重新啟動 LiteBrowser 即可更新。").into());
                self.ui.set_update_ready(true);
                self.ui.set_update_downloaded(version.clone().into());
                format!("已下載 {version}，重新啟動即可更新")
            }
            UpdateStep::UpToDate => "已是最新版本".to_string(),
            UpdateStep::Failed(e) => e,
        };
        self.ui.set_update_status(status.into());
        self.update_checking = false;
        self.ui.set_update_checking(false);
    }

    // -----------------------------------------------------------------------------------------
    // Periodic work

    fn tick(&mut self) {
        // Ticks come every 2 s; a long gap means the UI thread was stuck (or a menu was open, or
        // the PC slept). A stuck window is what Windows grays out or drops from its lists.
        let now = self.now_ms();
        if self.last_tick_ms > 0 && now - self.last_tick_ms > 10_000 {
            log!("no tick for {} s (UI thread busy, a menu open, or the PC asleep)", (now - self.last_tick_ms) / 1000);
        }
        self.last_tick_ms = now;
        if let Some(hwnd) = self.hwnd {
            let state = win::window_state(hwnd);
            if state != self.logged_window_state {
                log!("window: {state}");
                self.logged_window_state = state;
            }
        }

        let minimized = self.ui.window().is_minimized();
        if minimized != self.minimized {
            self.minimized = minimized;
            self.refresh_tabs();
            // A minimized browser lets the visible page trim its memory too.
            if let Some(view) = self.tabs.get(self.active).and_then(|t| t.view.as_ref()) {
                view.set_low_memory(minimized);
            }
            self.layout_views();
            if !minimized {
                // The software renderer can come back from minimize with stale chrome (the toolbar
                // area goes blank), so force a full repaint.
                self.ui.window().request_redraw();
                if let Some(hwnd) = self.hwnd {
                    win::repaint_all(hwnd);
                    win::restore_page_focus(hwnd);
                }
            }
        }

        let maximized = self.ui.window().is_maximized();
        if maximized != self.ui.get_window_maximized() {
            self.ui.set_window_maximized(maximized);
        }

        self.usage = memory::browser_usage();
        let sys = platform::system_memory();
        self.system_memory_free = sys.free_bytes;
        trace!(
            "memory: browser {} MB in {} processes, free {} MB; tabs {}",
            self.usage.bytes >> 20,
            self.usage.processes,
            sys.free_bytes >> 20,
            self.tabs.iter().map(|t| format!("{}:{:?}:{}MB", t.id, t.residency(), t.bytes >> 20)).collect::<Vec<_>>().join(" ")
        );
        self.apply_policy(Some(MemoryState { browser_bytes: self.usage.bytes, system_free_bytes: sys.free_bytes }));
        // Per-tab sizes for the next round's policy: the answer comes back asynchronously.
        if let Some(env) = &self.env {
            webview::engine_processes(env, |processes| post(Event::EngineProcesses(processes)));
        }
        // Every message is a one-off notice ("bookmark added", "private tab: …"); left up, it
        // goes on describing a tab or an action that is long gone.
        if !self.status_message.is_empty() && self.now_ms().saturating_sub(self.status_message_ms) > 8_000 {
            self.status_message.clear();
        }
        self.refresh_status();
        // The choice is made in Windows' Settings, so the page catches up when the user comes back.
        if self.page() == Page::Settings {
            self.ui.set_default_browser(platform::is_default_browser());
        }

        let now = self.now_ms();
        if now.saturating_sub(self.last_save_ms) > 30_000 {
            self.bookmarks.save_if_dirty();
            self.history.save_if_dirty();
            self.zoom.save_if_dirty();
            if self.session_dirty {
                self.save_session();
            }
            self.last_save_ms = now;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Pushing state to the UI

    /// The same rule as the UI's dark look (app.slint): the setting, or a private tab in front.
    fn dark_ui(&self) -> bool {
        self.cfg.dark_mode || self.tabs.get(self.active).is_some_and(|t| t.private)
    }

    fn refresh_all(&mut self) {
        platform::set_dark_menus(self.dark_ui());
        self.ui.set_suggestions_open(self.suggestions_open);
        self.refresh_tabs();
        self.refresh_toolbar();
        self.refresh_title();
        self.sync_address();
        self.refresh_status();
    }

    fn refresh_tabs(&self) {
        let data: Vec<TabData> = self
            .tabs
            .iter()
            .map(|t| TabData {
                title: t.title.clone().into(),
                url: t.url.clone().into(),
                // The spinner redraws 60 times a second: not for a frozen page, which gets no
                // further, nor while minimized.
                loading: t.loading && !t.suspended && !self.minimized && (t.view.is_some() || t.creating),
                discarded: t.residency() == Residency::Discarded && page_of(&t.url) == Page::Web,
                suspended: t.suspended,
                pinned: t.pinned,
                favicon: t.favicon.clone(),
                private: t.private,
                audible: t.audible,
                muted: t.muted,
                page: page_of(&t.url),
            })
            .collect();
        // Rows are updated in place: resetting the model rebuilds every tab item, and a tab being
        // dragged would be dropped mid-drag by any title or loading change.
        if self.models.tabs.row_count() == data.len() {
            for (i, row) in data.into_iter().enumerate() {
                if self.models.tabs.row_data(i).as_ref() != Some(&row) {
                    self.models.tabs.set_row_data(i, row);
                }
            }
        } else {
            self.models.tabs.set_vec(data);
            self.ui.invoke_end_tab_drag();
        }
        self.ui.set_active_tab(self.active as i32);
        self.ui.set_pinned_count(self.tabs.iter().filter(|t| t.pinned).count() as i32);
    }

    fn refresh_toolbar(&self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let web = self.page() == Page::Web;
        self.ui.set_can_go_back(web && tab.view.is_some() && tab.can_back);
        self.ui.set_can_go_forward(web && tab.view.is_some() && tab.can_forward);
        self.ui.set_loading(web && tab.loading);
        self.ui.set_bookmarked(web && self.bookmarks.contains(&tab.url));
    }

    fn refresh_title(&self) {
        let title = self.tabs.get(self.active).map(|t| t.title.as_str()).unwrap_or("");
        // App name first: with only our own process left (no WebView2 children), Win10's Task
        // Manager names the app after the window title, so it should still read "LiteBrowser".
        let title = if title.is_empty() { "LiteBrowser".to_string() } else { format!("LiteBrowser - {title}") };
        self.ui.set_window_title(title.into());
    }

    fn refresh_status(&self) {
        let resident = self.tabs.iter().filter(|t| t.residency() != Residency::Discarded).count();
        let mut status = format!("分頁 {}（保留網頁 {}）", self.tabs.len(), resident);
        let blocked = webview::blocked_requests();
        if blocked > 0 {
            status.push_str(&format!(" · 已封鎖 {blocked} 個請求"));
        }
        if !self.status_message.is_empty() {
            status.push_str(" · ");
            status.push_str(&self.status_message);
        }
        self.ui.set_status_text(status.into());

        if self.usage.bytes > 0 {
            let mb = self.usage.bytes / (1024 * 1024);
            let mut text = format!("記憶體 {mb} MB / {} MB（{} 個程序）", self.cfg.memory_budget_mb, self.usage.processes);
            if self.system_memory_free > 0 {
                text.push_str(&format!("　系統剩餘 {} MB", self.system_memory_free / (1024 * 1024)));
            }
            self.ui.set_memory_text(text.into());
            self.ui.set_memory_over(mb > self.cfg.memory_budget_mb);
        }
    }

    fn refresh_bookmarks(&mut self) {
        // The bookmarks page asks again when it comes on screen; until then only the bar shows.
        let listed = if self.page() == Page::Bookmarks { self.bookmarks.items() } else { &[] };
        let items: Vec<LinkData> = listed
            .iter()
            .map(|b| LinkData {
                title: b.title.as_str().into(),
                detail: b.folder.as_str().into(),
                url: b.url.as_str().into(),
                ..LinkData::default()
            })
            .collect();
        let bar: Vec<BarItemData> = self
            .bar_entries()
            .into_iter()
            .take(MAX_BAR_CHIPS)
            .map(|entry| match entry {
                FolderEntry::Bookmark(i) => {
                    let b = &self.bookmarks.items()[i];
                    BarItemData {
                        title: b.title.as_str().into(),
                        url: b.url.as_str().into(),
                        favicon: self.favicons.get(&b.url).unwrap_or_default(),
                        index: i as i32,
                        folder: false,
                    }
                }
                FolderEntry::Folder(path, name) => {
                    BarItemData { title: name.into(), url: path.into(), favicon: Image::default(), index: -1, folder: true }
                }
            })
            .collect();
        self.models.bookmarks.set_vec(items);
        self.models.bar.set_vec(bar);
        let other = self.bookmarks.folder_entries("").iter().any(|e| matches!(e, FolderEntry::Folder(p, _) if p == OTHER_FOLDER));
        self.ui.set_other_folder(if other { OTHER_FOLDER.into() } else { SharedString::new() });
    }

    /// The bookmarks bar's chips in order: the top level, minus 其他書籤, which has its own place
    /// at the bar's right end.
    fn bar_entries(&self) -> Vec<FolderEntry> {
        let mut entries = self.bookmarks.folder_entries("");
        entries.retain(|e| !matches!(e, FolderEntry::Folder(path, _) if path == OTHER_FOLDER));
        entries
    }

    fn refresh_history(&mut self) {
        let now = storage::now_secs();
        let entries: Vec<(String, String, u64)> = if self.history_query.trim().is_empty() {
            self.history.items().iter().take(300).map(|h| (h.url.clone(), h.title.clone(), h.last_visit)).collect()
        } else {
            self.history.search(&self.history_query, 300).iter().map(|h| (h.url.clone(), h.title.clone(), h.last_visit)).collect()
        };
        let items: Vec<LinkData> = entries
            .into_iter()
            .map(|(url, title, last_visit)| LinkData {
                title: if title.is_empty() { url.clone().into() } else { title.into() },
                detail: storage::relative_time(last_visit, now).into(),
                url: url.into(),
                ..LinkData::default()
            })
            .collect();
        self.models.history.set_vec(items);
    }

    fn refresh_top_sites(&mut self) {
        let mut top: Vec<(String, String)> =
            self.history.top_sites(8).into_iter().map(|h| (h.url.clone(), h.title.clone())).collect();
        // Until there is any history, the new tab page's tiles show the first bookmarks instead.
        if top.is_empty() {
            top = self.bookmarks.items().iter().take(8).map(|b| (b.url.clone(), b.title.clone())).collect();
        }
        let items: Vec<LinkData> = top
            .into_iter()
            .map(|(url, title)| LinkData {
                title: if title.is_empty() { url.clone().into() } else { title.into() },
                detail: SharedString::new(),
                favicon: self.favicons.get(&url).unwrap_or_default(),
                url: url.into(),
            })
            .collect();
        self.models.top_sites.set_vec(items);
    }

    // -----------------------------------------------------------------------------------------
    // Tab management: pinning, duplicate, context menu, reordering

    /// Keeps pinned tabs as the first entries (stable within each group), tracking the active tab.
    fn reorder_pinned_first(&mut self) {
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        self.tabs.sort_by_key(|t| !t.pinned); // false (pinned) sorts before true
        if let Some(id) = active_id {
            self.active = self.index_of(id).unwrap_or(0);
        }
    }

    fn set_tab_favicon_from_cache(&mut self, idx: usize) {
        if let Some(tab) = self.tabs.get(idx) {
            let url = tab.url.clone();
            if let Some(image) = self.favicons.get(&url) {
                self.tabs[idx].favicon = image;
            }
        }
    }

    fn tab_context_menu(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get(idx) else { return };
        let pinned = tab.pinned;
        let (id, releasable) = (tab.id, idx != self.active && tab.view.is_some() && !tab.creating);
        // The size the measurement put on this tab, so the user can see what releasing it buys.
        let release = match (tab.bytes >> 20, tab.unsaved) {
            (0, false) => "釋放分頁".to_string(),
            (0, true) => "釋放分頁（有未送出的輸入）".to_string(),
            (mb, false) => format!("釋放分頁（目前 {mb} MB）"),
            (mb, true) => format!("釋放分頁（目前 {mb} MB，有未送出的輸入）"),
        };
        let menu = vec![
            MenuItem::entry(1, if pinned { "取消釘選" } else { "釘選分頁" }),
            MenuItem::entry(2, "複製分頁"),
            MenuItem::entry(10, "開新無痕分頁"),
            MenuItem::entry(3, "重新載入"),
            MenuItem::entry(12, if tab.muted { "取消分頁靜音" } else { "將分頁靜音" }),
            if releasable { MenuItem::entry(11, release) } else { MenuItem::disabled(release) },
            MenuItem::Separator,
            MenuItem::entry(4, "往左移"),
            MenuItem::entry(5, "往右移"),
            MenuItem::Separator,
            MenuItem::entry(6, "關閉分頁"),
            if self.tabs.len() > 1 { MenuItem::entry(7, "關閉其他分頁") } else { MenuItem::disabled("關閉其他分頁") },
            MenuItem::entry(8, "關閉右側分頁"),
            if self.closed.is_empty() { MenuItem::disabled("重新開啟關閉的分頁") } else { MenuItem::entry(9, "重新開啟關閉的分頁") },
        ];
        match platform::popup_menu(&menu) {
            1 => self.toggle_pin(idx),
            2 => self.duplicate_tab(idx, true),
            3 => {
                if let Some(view) = self.tabs.get(idx).and_then(|t| t.view.as_ref()) {
                    view.reload();
                } else {
                    self.ensure_view(idx);
                }
            }
            4 => self.move_tab(idx, idx.wrapping_sub(1)),
            5 => self.move_tab(idx, idx + 1),
            6 => self.close_tab(idx),
            7 => self.close_other_tabs(idx),
            8 => self.close_tabs_to_right(idx),
            9 => self.run_shortcut(Shortcut::ReopenClosedTab),
            10 => self.run_shortcut(Shortcut::NewPrivateTab),
            11 => {
                self.discard(id);
                self.refresh_tabs();
                self.refresh_status();
            }
            12 => self.toggle_mute(idx),
            _ => {}
        }
    }

    fn toggle_mute(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        tab.muted = !tab.muted;
        if let Some(view) = &tab.view {
            view.set_muted(tab.muted);
        }
        self.refresh_tabs();
    }

    fn bookmark_menu(&mut self, idx: usize) {
        let Some(url) = self.bookmarks.items().get(idx).map(|b| b.url.clone()) else { return };
        let menu = vec![
            MenuItem::entry(1, "開啟"),
            MenuItem::entry(2, "在新分頁中開啟"),
            MenuItem::Separator,
            MenuItem::entry(3, "編輯…"),
            MenuItem::entry(4, "刪除"),
            MenuItem::Separator,
            MenuItem::entry(5, "書籤列依名稱排序"),
        ];
        match platform::popup_menu(&menu) {
            1 => self.open_url(url),
            2 => self.open_in_tabs(vec![url], false),
            3 => self.open_bookmark_editor(idx),
            4 => self.handle_ui(UiEvent::RemoveBookmark(idx)),
            5 => self.sort_bookmarks(""),
            _ => {}
        }
    }

    /// A bookmarks-bar folder's right-click menu.
    fn bookmark_folder_context_menu(&mut self, path: &str) {
        let name = path.rsplit('/').next().unwrap_or(path);
        let menu = vec![MenuItem::entry(1, format!("「{name}」依名稱排序")), MenuItem::entry(2, "書籤列依名稱排序")];
        match platform::popup_menu(&menu) {
            1 => self.sort_bookmarks(path),
            2 => self.sort_bookmarks(""),
            _ => {}
        }
    }

    fn sort_bookmarks(&mut self, folder: &str) {
        self.bookmarks.sort_by_name(folder);
        self.bookmarks.save_if_dirty();
        self.refresh_bookmarks();
    }

    /// Moves a bookmarks-bar chip into the gap `to` (0 = before the first chip). 其他書籤 is not
    /// on the bar's list but keeps its own place among the top-level entries.
    fn move_bar_item(&mut self, from: usize, to: usize) {
        let mut bar = self.bar_entries();
        if from >= bar.len() || to > bar.len() || to == from || to == from + 1 {
            return;
        }
        let entry = bar.remove(from);
        bar.insert(if to > from { to - 1 } else { to }, entry);
        let mut bar = bar.into_iter();
        let order: Vec<FolderEntry> = self
            .bookmarks
            .folder_entries("")
            .into_iter()
            .map(|e| match e {
                FolderEntry::Folder(ref path, _) if path == OTHER_FOLDER => e,
                _ => bar.next().unwrap_or(e),
            })
            .collect();
        self.bookmarks.reorder("", &order);
        self.bookmarks.save_if_dirty();
        self.refresh_bookmarks();
    }

    /// Edits a bookmark in a small window over the page, where the bookmarks bar asked for it,
    /// instead of leaving the page for the bookmarks page.
    fn open_bookmark_editor(&mut self, idx: usize) {
        let (Some(hwnd), Some(b)) = (self.hwnd, self.bookmarks.items().get(idx)) else { return };
        let (title, url, folder) = (b.title.clone(), b.url.clone(), b.folder.clone());
        if self.bookmark_editor.is_none() {
            let editor = match BookmarkEditor::new() {
                Ok(editor) => editor,
                Err(e) => {
                    log!("cannot create the bookmark editor: {e}");
                    return;
                }
            };
            let action = |a: EditorAction| move || post(Event::Ui(UiEvent::BookmarkEditor(a)));
            editor.on_save(action(EditorAction::Save));
            editor.on_cancel(action(EditorAction::Cancel));
            editor.on_remove(action(EditorAction::Remove));
            editor.window().on_close_requested(|| {
                post(Event::Ui(UiEvent::BookmarkEditor(EditorAction::Cancel)));
                slint::CloseRequestResponse::KeepWindowShown
            });
            self.bookmark_editor = Some(editor);
        }
        let Some(editor) = &self.bookmark_editor else { return };
        editor.set_dark(self.dark_ui());
        // A bookmark without a real name shows an empty field, as on the bookmarks page.
        editor.set_name_text(if title == url { SharedString::new() } else { title.into() });
        editor.set_url_text(url.clone().into());
        editor.set_folder_text(folder.into());

        // Hang it below the pointer, where the menu was, kept inside the browser window.
        let scale = self.ui.window().scale_factor();
        let ((px, py), frame) = win::cursor_and_window_rect(hwnd);
        let (w, h) = ((440.0 * scale) as i32, (250.0 * scale) as i32);
        let x = (px - (24.0 * scale) as i32).min(frame.right - w - 8).max(frame.left + 8);
        let y = (py + (12.0 * scale) as i32).min(frame.bottom - h - 8).max(frame.top + 8);
        editor.window().set_position(slint::PhysicalPosition::new(x, y));
        if let Err(e) = editor.show() {
            log!("cannot show the bookmark editor: {e}");
            return;
        }
        win::set_enabled(hwnd, false);
        editor.invoke_begin();
        self.editing_bookmark = Some((idx, url));
    }

    fn on_bookmark_editor(&mut self, action: EditorAction) {
        let (Some(editor), Some((idx, url))) = (&self.bookmark_editor, self.editing_bookmark.take()) else { return };
        // The list may have changed under the editor (an MCP call, a sync): find the bookmark again.
        let idx = if self.bookmarks.items().get(idx).is_some_and(|b| b.url == url) {
            Some(idx)
        } else {
            self.bookmarks.items().iter().position(|b| b.url == url)
        };
        match (action, idx) {
            (EditorAction::Save, Some(idx)) => {
                let (title, url, folder) = (editor.get_name_text(), editor.get_url_text(), editor.get_folder_text());
                self.bookmarks.update(idx, &title, &url, &folder);
            }
            (EditorAction::Remove, Some(idx)) => self.bookmarks.remove(idx),
            _ => {}
        }
        if let Some(hwnd) = self.hwnd {
            win::set_enabled(hwnd, true);
        }
        let _ = editor.hide();
        self.bookmarks.save_if_dirty();
        self.refresh_bookmarks();
        self.refresh_toolbar();
    }

    /// A bookmarks-bar folder drops down as a native menu (a Slint one would sink under the
    /// WebView), its subfolders as submenus.
    fn bookmark_folder_menu(&mut self, path: &str, x: f32, y: f32) {
        let entries = self.bookmarks.folder_entries(path);
        self.open_bookmark_menu(entries, x, y, false);
    }

    /// The » button lists the bar's chips from the first one that did not fit.
    fn bookmark_overflow_menu(&mut self, first: usize, x: f32, y: f32) {
        let entries = self.bar_entries().into_iter().skip(first).collect();
        self.open_bookmark_menu(entries, x, y, true);
    }

    /// Shows a menu of bookmark entries hanging from (x, y), logical pixels, and opens the pick.
    fn open_bookmark_menu(&mut self, entries: Vec<FolderEntry>, x: f32, y: f32, right_aligned: bool) {
        let scale = self.ui.window().scale_factor();
        // Menu icons are small icons: 16 px at 100 %.
        let px = (16.0 * scale).round() as u32;
        let mut icons = MenuIcons {
            favicons: &self.favicons,
            px,
            folder: favicon::menu_glyph(FOLDER_GLYPH, px),
            globe: favicon::menu_glyph(GLOBE_GLYPH, px),
        };
        let mut folders = Vec::new();
        let menu = bookmark_menu_items(&self.bookmarks, &mut icons, &mut folders, entries);
        let (chosen, tab) =
            platform::popup_links_below(&menu, (x * scale).round() as i32, (y * scale).round() as i32, right_aligned);
        let Some(chosen) = (chosen as usize).checked_sub(1) else { return };
        let Some(b) = self.bookmarks.items().get(chosen) else {
            if let (Some(path), Some(front)) = (folders.get(chosen - self.bookmarks.items().len()), tab) {
                self.open_folder_in_tabs(path, front);
            }
            return;
        };
        let url = b.url.clone();
        match tab {
            Some(front) => self.open_in_tabs(vec![url], front),
            None => self.open_url(url),
        }
    }

    /// The » button beside tabs that do not all fit lists every tab, the current one checked.
    fn tab_list_menu(&mut self, x: f32, y: f32) {
        let scale = self.ui.window().scale_factor();
        let px = (16.0 * scale).round() as u32;
        let globe = favicon::menu_glyph(GLOBE_GLYPH, px);
        let menu: Vec<MenuItem> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| MenuItem::Entry {
                id: i as u32 + 1,
                label: tab_menu_label(&tab.title, &tab.url, tab.private),
                checked: i == self.active,
                enabled: true,
                icon: if i == self.active { None } else { favicon::menu_icon(&tab.favicon, px).or_else(|| globe.clone()) },
            })
            .collect();
        let chosen = platform::popup_menu_below(&menu, (x * scale).round() as i32, (y * scale).round() as i32, true);
        if let Some(i) = (chosen as usize).checked_sub(1) {
            self.activate(i);
        }
    }

    fn toggle_pin(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        tab.pinned = !tab.pinned;
        self.reorder_pinned_first();
        self.session_dirty = true;
        let active = self.active;
        self.activate(active);
    }

    fn duplicate_tab(&mut self, idx: usize, front: bool) {
        let Some(tab) = self.tabs.get(idx) else { return };
        let (url, title) = (tab.url.clone(), tab.title.clone());
        if url.is_empty() {
            return;
        }
        let private = tab.private;
        let at = idx + 1;
        let new_idx = self.insert_tab(at, url, title, None);
        self.tabs[new_idx].private = private;
        if front {
            self.activate(new_idx);
        } else {
            self.refresh_tabs();
            self.refresh_status();
        }
    }

    fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        // Don't let a move cross the pinned/unpinned boundary.
        if self.tabs[from].pinned != self.tabs[to].pinned {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = self.index_of_active_after_move(from, to);
        self.session_dirty = true;
        self.refresh_tabs();
    }

    fn index_of_active_after_move(&self, from: usize, to: usize) -> usize {
        // Recompute the active index after moving an element from `from` to `to`.
        let a = self.active;
        if a == from {
            to
        } else if from < a && a <= to {
            a - 1
        } else if to <= a && a < from {
            a + 1
        } else {
            a
        }
    }

    fn close_other_tabs(&mut self, keep: usize) {
        let doomed = |i: usize, t: &Tab| i != keep && !t.pinned;
        self.close_tabs(keep, doomed);
    }

    fn close_tabs_to_right(&mut self, from: usize) {
        self.close_tabs(from, |i, t| i > from && !t.pinned);
    }

    /// Closes the tabs `doomed` picks, and ends on `keep` if the one in front is among them. All
    /// at once: closed one by one, each would bring the next doomed tab to the front and load it.
    fn close_tabs(&mut self, keep: usize, doomed: impl Fn(usize, &Tab) -> bool) {
        if keep >= self.tabs.len() {
            return;
        }
        let ids: Vec<TabId> = self.tabs.iter().enumerate().filter(|(i, t)| doomed(*i, t)).map(|(_, t)| t.id).collect();
        if ids.contains(&self.tabs[self.active].id) {
            self.activate(keep);
        }
        let front = self.tabs[self.active].id;
        for id in ids {
            if let Some(i) = self.index_of(id) {
                self.remove_tab(i);
            }
        }
        self.active = self.index_of(front).unwrap_or(0);
        self.activate(self.active);
    }

    // -----------------------------------------------------------------------------------------
    // Import

    fn refresh_import(&mut self) {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
        let roaming = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
        self.import_profiles = import::detect_profiles(&local, &roaming);
        let rows: Vec<ImportProfileData> = self
            .import_profiles
            .iter()
            .enumerate()
            .map(|(i, p)| ImportProfileData { id: i as i32, label: p.label().into(), selected: true })
            .collect();
        self.models.import_profiles.set_vec(rows);
        if self.import_profiles.is_empty() {
            self.ui.set_import_message("".into());
        }
    }

    fn run_import(&mut self, want_bookmarks: bool, want_history: bool) {
        let selected: Vec<usize> = self
            .models
            .import_profiles
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.id as usize)
            .filter(|&i| i < self.import_profiles.len())
            .collect();
        if selected.is_empty() {
            self.ui.set_import_message("請先勾選至少一個設定檔。".into());
            return;
        }
        let what = import::Selection { bookmarks: want_bookmarks, history: want_history };
        let scratch = self.paths.root.join("import-tmp");
        let (mut n_bm, mut n_hist, mut errors) = (0usize, 0usize, Vec::new());
        for &i in &selected {
            let data = import::read_profile(&self.import_profiles[i], what, &scratch);
            errors.extend(data.errors);
            n_bm += self.bookmarks.import(data.bookmarks);
            n_hist += data.history.len();
            self.history.import(data.history, storage::now_secs());
        }
        // Icons for what is on screen right after the import (bookmarks, new-tab tiles), so they
        // don't stay globes until each site is visited. The rest arrive as sites are visited.
        let hosts: HashSet<String> = self
            .bookmarks
            .items()
            .iter()
            .map(|b| b.url.as_str())
            .chain(self.history.top_sites(8).into_iter().map(|h| h.url.as_str()))
            .filter_map(url_input::host_of)
            .collect();
        if want_bookmarks || want_history {
            for i in selected {
                import::read_icons(&self.import_profiles[i], &scratch, hosts.clone(), |url, bytes| self.favicons.import(url, bytes));
            }
        }
        let _ = std::fs::remove_dir_all(&scratch);
        self.bookmarks.save_if_dirty();
        self.history.save_if_dirty();
        self.refresh_bookmarks();
        self.refresh_top_sites();
        let mut msg = format!("已匯入 {n_bm} 個書籤、{n_hist} 筆歷史紀錄。");
        if !errors.is_empty() {
            msg.push('\n');
            msg.push_str(&errors.join("\n"));
        }
        self.ui.set_import_message(msg.into());
    }

    fn import_passwords_csv(&mut self) {
        let Some(hwnd) = self.hwnd else { return };
        let Some(path) = platform::open_csv_dialog(hwnd) else { return };
        // Validate the CSV now so the user gets immediate feedback.
        match import::csv::read_logins_file(&path) {
            Ok(logins) => {
                let pending_path = self.paths.root.join("pending-import.json");
                let mut pending = import::PendingImport::load(&pending_path);
                pending.add_csv(path);
                let _ = pending.save(&pending_path);
                self.ui.set_import_message(
                    format!("已排入 {} 筆密碼，請重新啟動 LiteBrowser 以完成匯入。", logins.len()).into(),
                );
            }
            Err(e) => self.ui.set_import_message(format!("讀取 CSV 失敗：{e}").into()),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Passwords page

    /// Reads WebView2's saved logins from a copy of `Login Data` (WebView2 keeps the file locked
    /// while it runs, but copying it works). Passwords stay encrypted until one is revealed.
    fn load_passwords(&mut self) {
        self.password_query.clear();
        self.ui.set_passwords_message(SharedString::new());
        let login_data = login_data_path(&self.paths);
        self.saved_logins = if login_data.is_file() {
            let scratch = self.paths.root.join("passwords-tmp");
            let read = import::copy_db(&login_data, &scratch, "Login Data").and_then(|db| import::login_db::read(&db));
            // The copy holds every saved password, encrypted; don't leave it lying around.
            let _ = std::fs::remove_dir_all(&scratch);
            match read {
                Ok(logins) => logins,
                Err(e) => {
                    log!("cannot read saved passwords: {e}");
                    self.ui.set_passwords_message("無法讀取密碼資料庫，請稍後再試。".into());
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        self.password_key = if self.saved_logins.is_empty() { None } else { webview_password_key(&self.paths) };
        debug!("passwords page: {} saved logins, key {}", self.saved_logins.len(), self.password_key.is_some());
        self.refresh_passwords();
    }

    fn refresh_passwords(&mut self) {
        let query = self.password_query.trim().to_lowercase();
        let rows: Vec<PasswordData> = self
            .saved_logins
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                query.is_empty()
                    || import::login_db::site_of(&l.realm).to_lowercase().contains(&query)
                    || l.username.to_lowercase().contains(&query)
            })
            .map(|(i, l)| PasswordData {
                id: i as i32,
                site: import::login_db::site_of(&l.realm).into(),
                username: l.username.as_str().into(),
                password: SharedString::new(),
                revealed: false,
                favicon: self.favicons.get(&l.realm).unwrap_or_default(),
            })
            .collect();
        self.models.passwords.set_vec(rows);
    }

    /// Drops every saved login and the key once the passwords page is no longer showing.
    fn forget_passwords(&mut self) {
        self.saved_logins = Vec::new();
        self.password_key = None;
        self.models.passwords.set_vec(Vec::new());
    }

    fn decrypt_password(&self, id: usize) -> Option<String> {
        let login = self.saved_logins.get(id)?;
        let plain = import::crypto::decrypt_v10(self.password_key.as_ref()?, &login.password_value)?;
        String::from_utf8(plain).ok()
    }

    fn toggle_password(&mut self, id: usize) {
        let model = &self.models.passwords;
        let Some((row, mut data)) =
            (0..model.row_count()).filter_map(|r| model.row_data(r).map(|d| (r, d))).find(|(_, d)| d.id as usize == id)
        else {
            return;
        };
        if data.revealed {
            data.password = SharedString::new();
        } else {
            data.password = self.decrypt_password(id).unwrap_or_else(|| "（無法解密）".into()).into();
        }
        data.revealed = !data.revealed;
        self.models.passwords.set_row_data(row, data);
    }

    fn copy_password(&mut self, id: usize) {
        let Some(hwnd) = self.hwnd else { return };
        match self.decrypt_password(id) {
            Some(password) if platform::copy_secret_to_clipboard(hwnd, &password) => self.set_status("已複製密碼"),
            Some(_) => self.set_status("無法存取剪貼簿，請再試一次"),
            None => self.set_status("無法解密這個密碼"),
        }
    }

    // -----------------------------------------------------------------------------------------
    // MCP tool calls (run on the UI thread; see `mcp_dispatch`)

    /// Resolves an optional tab id to an index, defaulting to the active tab.
    fn mcp_tab_index(&self, tab: Option<TabId>) -> Result<usize, String> {
        match tab {
            Some(id) => self.index_of(id).ok_or_else(|| format!("找不到分頁 {id}")),
            None => (!self.tabs.is_empty()).then_some(self.active).ok_or_else(|| "沒有開啟的分頁".to_string()),
        }
    }

    /// Returns the tab's WebView, creating it first if the tab was discarded.
    fn mcp_live_view(&mut self, idx: usize) -> Result<&WebView, String> {
        if self.tabs[idx].view.is_none() {
            if page_of(&self.tabs[idx].url) != Page::Web {
                return Err("這個分頁沒有網頁".into());
            }
            self.ensure_view(idx);
            return Err("分頁正在重新載入，請稍候再試一次".into());
        }
        self.tabs[idx].view.as_ref().ok_or_else(|| "分頁沒有網頁".to_string())
    }

    fn run_mcp_call(&mut self, call: mcp::Call, answer: McpAnswer) {
        use mcp::Call;
        // URLs and scripts only at trace.
        debug!("mcp {}", describe(&call, logging::enabled(Level::Trace)));
        let reply = |answer: &McpAnswer, value: Result<serde_json::Value, String>| {
            let _ = answer.send(value);
        };
        match call {
            Call::ListTabs => {
                let tabs: Vec<serde_json::Value> = self
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        serde_json::json!({
                            "tab_id": t.id,
                            "title": t.title,
                            "url": t.url,
                            "active": i == self.active,
                            "pinned": t.pinned,
                            "loaded": t.view.is_some(),
                        })
                    })
                    .collect();
                reply(&answer, Ok(serde_json::json!({ "tabs": tabs })));
            }
            Call::NewTab { url, activate } => {
                let url = url
                    .and_then(|u| url_input::to_url(&u, &self.cfg.search_url))
                    .unwrap_or_default();
                let at = self.tabs.len();
                let idx = self.insert_tab(at, url, String::new(), None);
                let id = self.tabs[idx].id;
                if activate {
                    self.activate(idx);
                } else {
                    self.ensure_view(idx);
                    self.refresh_all();
                }
                reply(&answer, Ok(serde_json::json!({ "tab_id": id })));
            }
            Call::CloseTab { tab } => match self.index_of(tab) {
                Some(idx) => {
                    self.close_tab(idx);
                    reply(&answer, Ok(serde_json::json!({ "closed": tab })));
                }
                None => reply(&answer, Err(format!("找不到分頁 {tab}"))),
            },
            Call::ActivateTab { tab } => match self.index_of(tab) {
                Some(idx) => {
                    self.activate(idx);
                    reply(&answer, Ok(serde_json::json!({ "active": tab })));
                }
                None => reply(&answer, Err(format!("找不到分頁 {tab}"))),
            },
            Call::Navigate { tab, url } => {
                let Some(url) = url_input::to_url(&url, &self.cfg.search_url) else {
                    reply(&answer, Err("網址是空的".into()));
                    return;
                };
                match self.mcp_tab_index(tab) {
                    Ok(idx) => {
                        if idx == self.active {
                            self.navigate_active(url.clone());
                        } else {
                            self.load(idx, url.clone());
                            self.refresh_all();
                        }
                        reply(&answer, Ok(serde_json::json!({ "url": url })));
                    }
                    Err(e) => reply(&answer, Err(e)),
                }
            }
            Call::Back { tab } | Call::Forward { tab } | Call::Reload { tab } => {
                let is_back = matches!(call, Call::Back { .. });
                let is_forward = matches!(call, Call::Forward { .. });
                match self.mcp_tab_index(tab).and_then(|idx| self.mcp_live_view(idx)) {
                    Ok(view) => {
                        if is_back {
                            view.go_back();
                        } else if is_forward {
                            view.go_forward();
                        } else {
                            view.reload();
                        }
                        reply(&answer, Ok(serde_json::json!({ "ok": true })));
                    }
                    Err(e) => reply(&answer, Err(e)),
                }
            }
            Call::PageText { tab } => self.mcp_script(tab, "document.body ? document.body.innerText : ''", answer),
            Call::PageHtml { tab } => self.mcp_script(tab, "document.documentElement.outerHTML", answer),
            Call::ExecuteJs { tab, script } => self.mcp_script(tab, &script, answer),
            Call::Screenshot { tab } => {
                // CapturePreview never completes for a hidden WebView, which would leave the
                // caller hanging until the MCP timeout; say so up front instead.
                let shown = |idx: usize| {
                    if idx == self.active && self.web_shown() {
                        Ok(idx)
                    } else {
                        Err("只能截取畫面上正在顯示的分頁；請先用 activate_tab 切換過去".to_string())
                    }
                };
                match self.mcp_tab_index(tab).and_then(shown).and_then(|idx| self.mcp_live_view(idx)) {
                    Ok(view) => view.capture_png(move |result| {
                        let _ = answer.send(result.map(|png| {
                            use base64::Engine;
                            serde_json::json!({
                                "png_base64": base64::engine::general_purpose::STANDARD.encode(png)
                            })
                        }));
                    }),
                    Err(e) => reply(&answer, Err(e)),
                }
            }
        }
    }

    /// Runs a script in a tab and answers with its value. WebView2 hands back JSON, so a string
    /// result is unwrapped to plain text and anything else is passed through as-is.
    fn mcp_script(&mut self, tab: Option<TabId>, script: &str, answer: McpAnswer) {
        match self.mcp_tab_index(tab).and_then(|idx| self.mcp_live_view(idx)) {
            Ok(view) => view.execute_script(script, move |result| {
                let value = result.map(|json| {
                    serde_json::from_str::<serde_json::Value>(&json).unwrap_or(serde_json::Value::String(json))
                });
                let _ = answer.send(value);
            }),
            Err(e) => {
                let _ = answer.send(Err(e));
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Docked DevTools

    fn toggle_devtools(&mut self) {
        let Some(id) = self.tabs.get(self.active).map(|t| t.id) else { return };
        if self.devtools_view.is_some() || self.devtools_creating {
            self.devtools_tabs.remove(&id);
            self.close_devtools();
            return;
        }
        match self.page() {
            // The new-tab page is drawn by us, with nothing to inspect: give the tab a blank page
            // (as Chrome does for about:blank) and let it open once that page has loaded.
            Page::NewTab => {
                self.devtools_tabs.insert(id);
                self.navigate_active("about:blank".into());
            }
            Page::Web => {
                self.devtools_tabs.insert(id);
                // A page still being created opens it when it has loaded (reopen_devtools).
                if self.tabs[self.active].view.is_some() {
                    self.open_devtools();
                }
            }
            _ => self.set_status("請先開啟網頁再使用開發人員工具"),
        }
    }

    /// Brings back the DevTools the active tab had open, once its page is there to attach to (a
    /// released tab gets its page back only after it loads again).
    fn reopen_devtools(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let ready = tab.view.is_some() && !tab.loading && page_of(&tab.url) == Page::Web;
        if ready && self.devtools_tabs.contains(&tab.id) && self.devtools_view.is_none() && !self.devtools_creating {
            self.open_devtools();
        }
    }

    fn open_devtools(&mut self) {
        let (Some(env), Some(hwnd)) = (self.env.clone(), self.hwnd) else { return };
        let id = self.tabs[self.active].id;
        let page_url = self.tabs[self.active].url.clone();
        let frontend = match self.devtools_frontend_url(&page_url) {
            Ok(url) => url,
            Err(e) => {
                log!("docked devtools unavailable ({e}); opening a window instead");
                // A window of its own does not come and go with the tab.
                self.devtools_tabs.remove(&id);
                self.with_active_view(WebView::open_devtools_window);
                return;
            }
        };
        let started =
            webview::create_controller(&env, hwnd, false, |result| post(Event::DevtoolsViewCreated(result)));
        if let Err(e) = started {
            log!("devtools controller failed: {e}");
            self.devtools_tabs.remove(&id);
            self.with_active_view(WebView::open_devtools_window);
            return;
        }
        self.devtools_creating = true;
        self.devtools_tab = id;
        self.pending_devtools_url = Some(frontend);
        self.ui.set_devtools_open(true);
    }

    fn devtools_frontend_url(&self, page_url: &str) -> Result<String, String> {
        let port = devtools::read_active_port(&self.paths.webview_data().join("EBWebView"))
            .or_else(|| devtools::read_active_port(&self.paths.webview_data()))
            .ok_or("找不到 DevTools 連接埠")?;
        let targets = devtools::fetch_targets(port)?;
        let target = devtools::pick_target(&targets, page_url).ok_or("找不到可偵錯的網頁")?;
        devtools::frontend_url(port, target).ok_or_else(|| "無法組出 DevTools 網址".to_string())
    }

    fn on_devtools_view_created(&mut self, result: Result<ICoreWebView2Controller, String>) {
        self.devtools_creating = false;
        // The user may have toggled DevTools off while the controller was being created.
        if !self.ui.get_devtools_open() {
            if let Ok(controller) = result {
                unsafe {
                    let _ = controller.Close();
                }
            }
            return;
        }
        let Some(env) = self.env.clone() else { return };
        // DevTools gets a dummy tab id (0) — it never participates in the memory policy.
        match result.and_then(|c| WebView::attach(c, &env, 0, None).map_err(|e| e.message().to_string())) {
            Ok(view) => {
                view.add_startup_script(devtools::FRONTEND_DEFAULTS_SCRIPT);
                if let Some(url) = self.pending_devtools_url.take() {
                    view.navigate(&url);
                }
                self.devtools_view = Some(view);
                self.layout_views();
            }
            Err(e) => {
                log!("devtools attach failed: {e}");
                self.devtools_tabs.remove(&self.devtools_tab);
                self.ui.set_devtools_open(false);
                self.with_active_view(WebView::open_devtools_window);
            }
        }
    }

    /// Chrome's ⋮ menu, hung from the button's bottom-right corner.
    fn main_menu(&mut self, x: f32, y: f32) {
        let bar = self.cfg.show_bookmarks_bar;
        let menu = vec![
            MenuItem::entry(1, "新分頁\tCtrl+T"),
            MenuItem::entry(2, "新無痕分頁\tCtrl+Shift+N"),
            MenuItem::Separator,
            MenuItem::entry(3, "歷史紀錄\tCtrl+H"),
            MenuItem::entry(4, "下載\tCtrl+J"),
            MenuItem::entry(5, "書籤\tCtrl+Shift+O"),
            MenuItem::Entry { id: 6, label: "顯示書籤列".into(), checked: bar, enabled: true, icon: None },
            if self.closed.is_empty() {
                MenuItem::disabled("重新開啟關閉的分頁\tCtrl+Shift+T")
            } else {
                MenuItem::entry(7, "重新開啟關閉的分頁\tCtrl+Shift+T")
            },
            MenuItem::Separator,
            MenuItem::entry(8, "全螢幕\tF11"),
            MenuItem::entry(9, "開發人員工具\tF12"),
            MenuItem::Separator,
            MenuItem::entry(14, "密碼"),
            MenuItem::entry(10, "擴充功能"),
            MenuItem::entry(11, "從其他瀏覽器匯入…"),
            MenuItem::entry(12, "設定"),
            MenuItem::Separator,
            MenuItem::entry(13, "結束"),
        ];
        let scale = self.ui.window().scale_factor();
        match platform::popup_menu_below(&menu, (x * scale).round() as i32, (y * scale).round() as i32, true) {
            1 => self.run_shortcut(Shortcut::NewTab),
            2 => self.run_shortcut(Shortcut::NewPrivateTab),
            3 => self.run_shortcut(Shortcut::ShowHistory),
            4 => self.run_shortcut(Shortcut::ShowDownloads),
            5 => self.run_shortcut(Shortcut::ShowBookmarks),
            6 => {
                let mut s = self.settings_data();
                s.show_bookmarks_bar = !bar;
                self.save_settings(s);
            }
            7 => self.run_shortcut(Shortcut::ReopenClosedTab),
            8 => self.run_shortcut(Shortcut::ToggleFullScreen),
            9 => self.run_shortcut(Shortcut::ToggleDevtools),
            10 => self.show_page(Page::Extensions),
            11 => self.show_page(Page::Import),
            12 => self.show_page(Page::Settings),
            13 => self.quit("結束 in the menu"),
            14 => self.show_page(Page::Passwords),
            _ => {}
        }
    }

    /// The omnibox's edit menu, native so it is not hidden under the WebView like a Slint popup.
    fn address_menu(&mut self) {
        let menu = vec![
            MenuItem::entry(1, "復原"),
            MenuItem::Separator,
            MenuItem::entry(2, "剪下"),
            MenuItem::entry(3, "複製"),
            MenuItem::entry(4, "貼上"),
            MenuItem::Separator,
            MenuItem::entry(5, "全選"),
        ];
        // A right click no longer takes the focus from the page (win.rs), and pasting into the
        // bar must leave the keyboard there.
        if let Some(hwnd) = self.hwnd {
            win::focus_main_window(hwnd);
        }
        let action = match platform::popup_menu(&menu) {
            1 => "undo",
            2 => "cut",
            3 => "copy",
            4 => "paste",
            5 => "select-all",
            _ => return,
        };
        self.ui.invoke_address_action(action.into());
    }

    /// Ends the event loop. The session is kept for next time unless `forget_session` is set.
    /// The reason goes to the log, so a browser that seems to have vanished can be explained.
    fn quit(&mut self, reason: &str) {
        log!("quitting: {reason}");
        self.save_all();
        slint::quit_event_loop().ok();
    }

    fn set_devtools_side(&mut self, dock: DevtoolsDock) {
        if self.cfg.devtools_dock == dock {
            return;
        }
        self.cfg.devtools_dock = dock;
        let _ = self.cfg.save(&self.paths.config());
        self.ui.set_settings(self.settings_data());
        self.layout_views();
    }

    fn close_devtools(&mut self) {
        self.devtools_view = None; // dropping the WebView closes its controller
        self.devtools_creating = false;
        self.pending_devtools_url = None;
        self.ui.set_devtools_open(false);
        self.layout_views();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_reads_the_same_in_the_menu_as_in_the_strip() {
        assert_eq!(tab_menu_label("新聞", "https://a.example/", false), "新聞");
        assert_eq!(tab_menu_label("", "https://a.example/", false), "https://a.example/");
        assert_eq!(tab_menu_label("", "", false), "新分頁");
        assert_eq!(tab_menu_label("", "", true), "無痕分頁");
    }

    #[test]
    fn a_page_title_cannot_disturb_the_menu() {
        assert_eq!(tab_menu_label("Q&A\tCtrl+W", "", false), "Q&&A Ctrl+W");
        let long = tab_menu_label(&"字".repeat(5000), "", false);
        assert_eq!(long.chars().count(), 61);
        assert!(long.ends_with('…'));
    }
}
