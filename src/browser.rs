use std::{cell::{Cell, RefCell}, error::Error, os::windows::process::CommandExt, path::PathBuf, rc::Rc, time::{Duration, Instant}};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tao::{event::{Event, WindowEvent}, event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget}, window::{Window, WindowBuilder}};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::platform::windows::WindowBuilderExtWindows;
use wry::{dpi::{LogicalPosition, LogicalSize}, MemoryUsageLevel, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows};
use crate::{native::{self, Downloads, PendingNewWindows}, policy};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const CREATE_NO_WINDOW: u32 = 0x08000000;
const TOOLBAR: f64 = 100.0;
const FOOTER: f64 = 28.0;
const DOWNLOAD_PANEL: f64 = 220.0;
const SLEEP_AFTER: Duration = Duration::from_secs(45);
const BROWSER_ARGS: &str = "--enable-gpu-rasterization --enable-features=PlatformHEVCDecoderSupport";
const FORCE_GPU_ARGS: &str = "--ignore-gpu-blocklist --enable-gpu-rasterization --enable-features=PlatformHEVCDecoderSupport";

#[derive(Debug, Deserialize)]
pub struct Command {
    pub action: String,
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
}
impl Command {
    pub fn simple(action: &str) -> Self { Self { action: action.into(), id: 0, text: String::new(), x: 0, y: 0 } }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub download_url: String,
    pub html_url: String,
}

#[derive(Debug)]
pub enum UserEvent {
    Command(Option<tao::window::WindowId>, Command),
    Title(u64, String),
    Source(u64, String),
    History(u64, bool, bool),
    Loading(u64, bool),
    NewWindowPending,
    CloseTab(u64),
    FullScreen(u64, bool),
    Suspended(u64, bool),
    DownloadStarted,
    Close,
    Favicon(u64, String),
    UpdateFound(UpdateInfo),
    ExtensionsLoaded(Vec<native::ExtensionInfo>),
    ExtensionActionDone(String, bool),
    InstallCrx { uri: String, ext_id: String },
    ExtensionReadyToInstall(PathBuf),
    ExternalProtocol(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedTab {
    url: String,
    #[serde(default)]
    title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedSession {
    tabs: Vec<SavedTab>,
    #[serde(default)]
    active: usize,
}

const MAX_SAVED_TABS: usize = 50;
const MAX_CLOSED_TABS: usize = 20;

fn load_session(path: &std::path::Path) -> Option<SavedSession> {
    let data = std::fs::read_to_string(path).ok()?;
    let parsed: SavedSession = serde_json::from_str(&data).ok()?;
    let mut tabs = Vec::new();
    for t in parsed.tabs.into_iter().take(MAX_SAVED_TABS) {
        let url = if t.url == policy::HOME {
            policy::HOME.to_string()
        } else if let Some(valid) = policy::web_url(&t.url) {
            valid
        } else {
            continue;
        };
        let title = if t.title.trim().is_empty() {
            if url == policy::HOME { "Nowa karta".into() } else { url.clone() }
        } else {
            t.title.chars().take(256).collect()
        };
        tabs.push(SavedTab { url, title });
    }
    if tabs.is_empty() {
        return None;
    }
    let active = parsed.active.min(tabs.len() - 1);
    Some(SavedSession { tabs, active })
}

struct Tab {
    id: u64,
    view: Option<WebView>,
    pending_url: Option<String>,
    title: String,
    url: String,
    favicon: String,
    back: bool,
    forward: bool,
    loading: bool,
    hidden_since: Option<Instant>,
    next_audio_check: Option<Instant>,
    last_bounds: Option<(i32, i32, i32, i32)>,
    suspended: bool,
    suspending: bool,
    keep_awake: bool,
    opener: Option<u64>,
}

impl Tab {
    fn is_home(&self) -> bool {
        self.view.is_none() && self.pending_url.is_none()
    }
}

struct TabSummary {
    id: u64,
    title: String,
    url: String,
    home: bool,
    back: bool,
    forward: bool,
    loading: bool,
    suspended: bool,
    keep_awake: bool,
    favicon: String,
}

struct DownloadSummary {
    id: u64,
    path: String,
    received: i64,
    total: i64,
    speed: i64,
    state: String,
    resumable: bool,
    reason: i32,
}

struct RenderSummary {
    tabs: Vec<TabSummary>,
    active: u64,
    blocking: bool,
    blocked: u64,
    downloads_open: bool,
    extensions_open: bool,
    downloads: Vec<DownloadSummary>,
    extensions: Vec<native::ExtensionInfo>,
    notice: String,
    update_version: Option<String>,
}

struct WindowState {
    id: tao::window::WindowId,
    window: Window,
    chrome: WebView,
    tabs: Vec<Tab>,
    active: u64,
    downloads_open: bool,
    extensions_open: bool,
    fullscreen: bool,
    was_maximized: bool,
    ready: bool,
    last_snapshot: String,
    last_summary: Option<RenderSummary>,
    last_render: Instant,
    pending_render: bool,
}

impl WindowState {
    fn clear_cache(&mut self) {
        self.last_snapshot.clear();
        self.last_summary = None;
        self.pending_render = true;
    }

    fn content_bounds_key(&self) -> (i32, i32, i32, i32) {
        if self.fullscreen {
            let size = self.window.inner_size();
            let (w, h) = if size.width > 0 && size.height > 0 {
                (size.width as i32, size.height as i32)
            } else if let Some(m) = self.window.current_monitor().or_else(|| self.window.primary_monitor()) {
                let ms = m.size();
                (ms.width as i32, ms.height as i32)
            } else {
                (1920, 1080)
            };
            // Negative sentinel y=-1 marks physical pixels so fullscreen never suffers DPI rounding.
            return (0, -1, w.max(1), h.max(1));
        }
        let size = self.window.inner_size().to_logical::<f64>(self.window.scale_factor());
        let bottom = FOOTER + if self.downloads_open || self.extensions_open { DOWNLOAD_PANEL } else { 0.0 };
        let w = size.width.max(1.0).round() as i32;
        let h = (size.height - TOOLBAR - bottom).max(1.0).round() as i32;
        (0, TOOLBAR.round() as i32, w, h)
    }

    fn content_bounds(&self) -> Rect {
        let (_, y, w, h) = self.content_bounds_key();
        if y < 0 {
            Rect {
                position: tao::dpi::PhysicalPosition::new(0i32, 0i32).into(),
                size: tao::dpi::PhysicalSize::new(w as u32, h as u32).into(),
            }
        } else {
            Rect {
                position: LogicalPosition::new(0.0, y as f64).into(),
                size: LogicalSize::new(w as f64, h as f64).into(),
            }
        }
    }

    fn set_fullscreen(&mut self, enable: bool) -> Result<()> {
        use tao::platform::windows::WindowExtWindows;
        use windows::Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{
                ShowWindow, SetWindowPos, HWND_TOP, SWP_FRAMECHANGED, SWP_SHOWWINDOW,
                SW_MAXIMIZE, SW_RESTORE,
            },
        };
        if enable == self.fullscreen {
            return Ok(());
        }
        let hwnd = HWND(self.window.hwnd() as _);
        if enable {
            self.was_maximized = self.window.is_maximized();
            self.fullscreen = true;
            self.chrome.set_visible(false)?;
            let monitor = self.window.current_monitor().or_else(|| self.window.primary_monitor());
            if self.was_maximized {
                // Drop WS_MAXIMIZE before borderless fullscreen so Windows doesn't clamp to the work area.
                unsafe { let _ = ShowWindow(hwnd, SW_RESTORE); }
            }
            self.window.set_fullscreen(Some(tao::window::Fullscreen::Borderless(monitor.clone())));
            if let Some(m) = monitor {
                let pos = m.position();
                let size = m.size();
                // Apply synchronously (tao uses SWP_ASYNCWINDOWPOS), eliminating the bottom gap stripe.
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOP,
                        pos.x,
                        pos.y,
                        size.width as i32,
                        size.height as i32,
                        SWP_SHOWWINDOW | SWP_FRAMECHANGED,
                    );
                }
            }
        } else {
            self.fullscreen = false;
            self.window.set_fullscreen(None);
            if self.was_maximized {
                self.window.set_maximized(true);
                unsafe { let _ = ShowWindow(hwnd, SW_MAXIMIZE); }
            }
            self.chrome.set_visible(true)?;
            self.clear_cache();
        }
        let active = self.active;
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == active) {
            tab.last_bounds = None;
        }
        self.resize()?;
        Ok(())
    }

    fn resize(&mut self) -> Result<()> {
        let size = self.window.inner_size().to_logical::<f64>(self.window.scale_factor());
        self.chrome.set_bounds(Rect {
            position: LogicalPosition::new(0.0, 0.0).into(),
            size: LogicalSize::new(size.width.max(1.0), size.height.max(1.0)).into(),
        })?;
        // Only resize the active tab's WebView; hidden tabs sync bounds lazily when activated.
        let bounds_key = self.content_bounds_key();
        let bounds = self.content_bounds();
        let active = self.active;
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == active) {
            if let Some(view) = &tab.view {
                if tab.last_bounds != Some(bounds_key) {
                    view.set_bounds(bounds)?;
                    tab.last_bounds = Some(bounds_key);
                }
            }
        }
        Ok(())
    }

    fn activate(&mut self, id: u64) -> Result<()> {
        if !self.tabs.iter().any(|t| t.id == id) { return Ok(()); }
        let bounds_key = self.content_bounds_key();
        let bounds = self.content_bounds();
        for tab in &mut self.tabs {
            if tab.id == id {
                if let Some(view) = &tab.view {
                    if tab.suspended || tab.suspending {
                        native::resume(view)?;
                    }
                    view.set_memory_usage_level(MemoryUsageLevel::Normal)?;
                    if tab.last_bounds != Some(bounds_key) {
                        view.set_bounds(bounds)?;
                        tab.last_bounds = Some(bounds_key);
                    }
                    view.set_visible(true)?;
                    view.focus()?;
                } else {
                    self.chrome.focus()?;
                }
                tab.hidden_since = None;
                tab.next_audio_check = None;
                tab.suspended = false;
            } else if tab.hidden_since.is_none() {
                if let Some(view) = &tab.view {
                    view.set_visible(false)?;
                    view.set_memory_usage_level(MemoryUsageLevel::Low)?;
                }
                tab.hidden_since = Some(Instant::now());
            }
        }
        self.active = id;
        Ok(())
    }

    fn focus_address(&self) -> Result<()> {
        self.chrome.focus()?;
        self.chrome.evaluate_script("window.focusAddress()")?;
        Ok(())
    }

    /// Returns: None = clean, Some(true) = immediate structural render, Some(false) = coalesceable update.
    fn dirty_kind(
        &self,
        prev: &RenderSummary,
        notice: &str,
        update: &Option<UpdateInfo>,
        downloads: &[crate::native::Download],
        extensions: &[native::ExtensionInfo],
        blocking: bool,
        blocked: u64,
    ) -> Option<bool> {
        if self.active != prev.active
            || self.downloads_open != prev.downloads_open
            || self.extensions_open != prev.extensions_open
            || blocking != prev.blocking
            || notice != prev.notice
            || update.as_ref().map(|u| u.version.as_str()) != prev.update_version.as_deref()
            || self.tabs.len() != prev.tabs.len()
            || downloads.len() != prev.downloads.len()
            || extensions != prev.extensions.as_slice()
        {
            return Some(true);
        }

        for (t, pt) in self.tabs.iter().zip(prev.tabs.iter()) {
            if t.id != pt.id
                || t.is_home() != pt.home
                || t.back != pt.back
                || t.forward != pt.forward
                || t.suspended != pt.suspended
                || t.keep_awake != pt.keep_awake
                || t.url != pt.url
            {
                return Some(true);
            }
        }

        if blocked != prev.blocked {
            return Some(false);
        }

        for (t, pt) in self.tabs.iter().zip(prev.tabs.iter()) {
            if t.title != pt.title || t.loading != pt.loading || t.favicon != pt.favicon {
                return Some(false);
            }
        }

        for (d, pd) in downloads.iter().zip(prev.downloads.iter()) {
            if d.state != pd.state {
                return Some(true);
            }
            if d.id != pd.id
                || d.received != pd.received
                || d.total != pd.total
                || d.speed != pd.speed
                || d.resumable != pd.resumable
                || d.reason != pd.reason
                || d.path != pd.path
            {
                return Some(false);
            }
        }

        None
    }

    fn render(
        &mut self,
        notice: &str,
        update: &Option<UpdateInfo>,
        downloads: &Downloads,
        extensions: &[native::ExtensionInfo],
        blocking: bool,
        blocked: u64,
        force: bool,
    ) -> Result<()> {
        if !self.ready { return Ok(()); }
        let dls = downloads.borrow();
        if let Some(prev) = &self.last_summary {
            match self.dirty_kind(prev, notice, update, &dls, extensions, blocking, blocked) {
                None => {
                    self.pending_render = false;
                    return Ok(());
                }
                Some(false) if !force && self.last_render.elapsed() < Duration::from_millis(120) => {
                    self.pending_render = true;
                    return Ok(());
                }
                _ => {}
            }
        }

        let tabs: Vec<_> = self.tabs.iter().map(|t| json!({
            "id": t.id, "title": t.title, "url": t.url, "home": t.is_home(),
            "back": t.back, "forward": t.forward, "loading": t.loading,
            "sleeping": t.suspended, "awake": t.keep_awake,
            "favicon": t.favicon,
        })).collect();
        let snapshot = json!({
            "tabs": tabs,
            "active": self.active,
            "blocking": blocking,
            "blocked": blocked,
            "downloadsOpen": self.downloads_open,
            "downloads": *dls,
            "extensionsOpen": self.extensions_open,
            "extensions": extensions,
            "notice": notice,
            "update": update,
            "version": env!("CARGO_PKG_VERSION"),
        }).to_string();
        if snapshot != self.last_snapshot {
            self.chrome.evaluate_script(&format!("window.render({snapshot})"))?;
            self.last_snapshot = snapshot;
        }
        self.last_render = Instant::now();
        self.pending_render = false;
        self.last_summary = Some(RenderSummary {
            tabs: self.tabs.iter().map(|t| TabSummary {
                id: t.id,
                title: t.title.clone(),
                url: t.url.clone(),
                home: t.is_home(),
                back: t.back,
                forward: t.forward,
                loading: t.loading,
                suspended: t.suspended,
                keep_awake: t.keep_awake,
                favicon: t.favicon.clone(),
            }).collect(),
            active: self.active,
            blocking,
            blocked,
            downloads_open: self.downloads_open,
            extensions_open: self.extensions_open,
            downloads: dls.iter().map(|d| DownloadSummary {
                id: d.id,
                path: d.path.clone(),
                received: d.received,
                total: d.total,
                speed: d.speed,
                state: d.state.clone(),
                resumable: d.resumable,
                reason: d.reason,
            }).collect(),
            extensions: extensions.to_vec(),
            notice: notice.to_string(),
            update_version: update.as_ref().map(|u| u.version.clone()),
        });
        Ok(())
    }
}

struct Browser {
    windows: Vec<WindowState>,
    context: WebContext,
    chrome_context: WebContext,
    proxy: EventLoopProxy<UserEvent>,
    downloads: Downloads,
    next_download: Rc<Cell<u64>>,
    pending_new_windows: PendingNewWindows,
    extensions: Vec<native::ExtensionInfo>,
    extension_host: Option<WebView>,
    blocking: Rc<Cell<bool>>,
    blocked: Rc<Cell<u64>>,
    next_tab: u64,
    notice: String,
    update: Option<UpdateInfo>,
    next_tick: Instant,
    browser_args: &'static str,
    session_path: PathBuf,
    last_saved_session: String,
    session_dirty: bool,
    closed_tabs: Vec<SavedTab>,
    last_protocol_prompt: Option<(String, Instant)>,
}

impl Browser {
    fn new(
        target: &EventLoopWindowTarget<UserEvent>,
        initial_pos: Option<(i32, i32)>,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Result<Self> {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
            .ok_or("Nie znaleziono folderu LOCALAPPDATA.")?.join("Fastium");
        std::fs::create_dir_all(&base)?;
        let force_gpu = std::env::args().any(|arg| arg == "--force-gpu");
        let browser_args = if force_gpu { FORCE_GPU_ARGS } else { BROWSER_ARGS };
        let base = if force_gpu { base.join("ForceGpu") } else { base };
        std::fs::create_dir_all(&base)?;
        let chrome_context = WebContext::new(Some(base.join("Interface")));
        let context = WebContext::new(Some(base.join("Profile")));

        let session_path = base.join("session.json");
        let restored = load_session(&session_path);

        let mut browser = Self {
            windows: Vec::new(),
            context,
            chrome_context,
            proxy: proxy.clone(),
            downloads: Rc::new(RefCell::new(Vec::new())),
            next_download: Rc::new(Cell::new(1)),
            pending_new_windows: Rc::new(RefCell::new(std::collections::VecDeque::new())),
            extensions: Vec::new(),
            extension_host: None,
            blocking: Rc::new(Cell::new(true)),
            blocked: Rc::new(Cell::new(0)),
            next_tab: 1,
            notice: String::new(),
            update: None,
            next_tick: Instant::now() + Duration::from_secs(2),
            browser_args,
            session_path,
            last_saved_session: String::new(),
            session_dirty: false,
            closed_tabs: Vec::new(),
            last_protocol_prompt: None,
        };

        let mut initial_tabs = Vec::new();
        let mut initial_active = 0u64;
        if let Some(session) = restored {
            for (idx, saved) in session.tabs.into_iter().enumerate() {
                let id = browser.next_tab;
                browser.next_tab += 1;
                if idx == session.active {
                    initial_active = id;
                }
                let is_home = saved.url == policy::HOME;
                initial_tabs.push(Tab {
                    id,
                    view: None,
                    pending_url: if is_home { None } else { Some(saved.url.clone()) },
                    title: saved.title,
                    url: saved.url,
                    favicon: String::new(),
                    back: false,
                    forward: false,
                    loading: false,
                    hidden_since: None,
                    next_audio_check: None,
                    last_bounds: None,
                    suspended: false,
                    suspending: false,
                    keep_awake: false,
                    opener: None,
                });
            }
        } else {
            let id = browser.next_tab;
            browser.next_tab += 1;
            initial_active = id;
            initial_tabs.push(Tab {
                id,
                view: None,
                pending_url: None,
                title: "Nowa karta".into(),
                url: policy::HOME.into(),
                favicon: String::new(),
                back: false,
                forward: false,
                loading: false,
                hidden_since: None,
                next_audio_check: None,
                last_bounds: None,
                suspended: false,
                suspending: false,
                keep_awake: false,
                opener: None,
            });
        }

        let mut builder = WindowBuilder::new()
            .with_title("Fastium")
            .with_decorations(false)
            .with_undecorated_shadow(true)
            .with_visible(false)
            .with_inner_size(tao::dpi::LogicalSize::new(1180.0, 780.0))
            .with_min_inner_size(tao::dpi::LogicalSize::new(640.0, 480.0));
        if let Some((x, y)) = initial_pos {
            builder = builder.with_position(tao::dpi::PhysicalPosition::new(x, y));
        }
        if let Some(icon) = native::app_icon() {
            builder = builder.with_window_icon(Some(icon));
        }
        let window = builder.build(target)?;
        native::setup_window(&window);

        let win_id = window.id();
        let ipc_proxy = proxy.clone();
        let chrome = WebViewBuilder::with_web_context(&mut browser.chrome_context)
            .with_additional_browser_args(browser_args)
            .with_html(include_str!("../assets/shell.html"))
            .with_background_color((14, 17, 22, 255))
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(|url| url == "about:blank" || url.starts_with("data:text/html"))
            .with_new_window_req_handler(|_| false)
            .with_ipc_handler(move |request| {
                let uri = request.uri().to_string();
                if (uri != "about:blank" && !uri.starts_with("data:text/html")) || request.body().len() > 16384 { return; }
                if let Ok(cmd) = serde_json::from_str::<Command>(request.body()) {
                    let _ = ipc_proxy.send_event(UserEvent::Command(Some(win_id), cmd));
                }
            })
            .build_as_child(&window)?;

        native::shortcuts(&chrome, proxy.clone())?;
        unsafe {
            let settings = native::core(&chrome)?.Settings()?;
            settings.SetIsZoomControlEnabled(false)?;
            settings.SetAreDefaultContextMenusEnabled(false)?;
        }

        let mut win_state = WindowState {
            id: win_id,
            window,
            chrome,
            tabs: initial_tabs,
            active: initial_active,
            downloads_open: false,
            extensions_open: false,
            fullscreen: false,
            was_maximized: false,
            ready: false,
            last_snapshot: String::new(),
            last_summary: None,
            last_render: Instant::now() - Duration::from_secs(1),
            pending_render: true,
        };
        win_state.activate(initial_active)?;
        let size = win_state.window.inner_size();
        win_state.window.set_inner_size(tao::dpi::PhysicalSize::new(size.width + 1, size.height));
        win_state.window.set_inner_size(size);
        win_state.resize()?;
        browser.windows.push(win_state);

        check_github_update(proxy);

        let initial_url = std::env::args()
            .skip(1)
            .find(|arg| !arg.starts_with("--"))
            .unwrap_or_else(|| policy::HOME.to_string());
        if initial_url != policy::HOME {
            if browser.windows[0].tabs.len() == 1 && browser.windows[0].tabs[0].is_home() {
                browser.navigate(0, &initial_url)?;
            } else {
                browser.new_tab(0, &initial_url)?;
            }
        } else {
            // Only load the active restored tab immediately; inactive tabs stay lazy until clicked.
            browser.activate_tab(0, initial_active)?;
        }

        Ok(browser)
    }

    fn create_tab_view(&mut self, win_idx: usize, tab_id: u64) -> Result<WebView> {
        let title_proxy = self.proxy.clone();
        let load_proxy = self.proxy.clone();
        let ext_proxy = self.proxy.clone();
        let window = &self.windows[win_idx].window;
        let view = WebViewBuilder::with_web_context(&mut self.context)
            .with_additional_browser_args(self.browser_args)
            .with_browser_extensions_enabled(true)
            .with_visible(false)
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(move |url| {
                if url == "about:blank" || policy::web_url(&url).is_some() {
                    return true;
                }
                if let Some(ext_url) = policy::external_app_url(&url) {
                    let _ = ext_proxy.send_event(UserEvent::ExternalProtocol(ext_url));
                }
                false
            })
            .with_document_title_changed_handler(move |title| {
                let _ = title_proxy.send_event(UserEvent::Title(tab_id, title));
            })
            .with_on_page_load_handler(move |event, _| {
                let _ = load_proxy.send_event(UserEvent::Loading(tab_id, matches!(event, PageLoadEvent::Started)));
            })
            .build_as_child(window)?;
        self.extension_host = None;
        native::attach(&view, tab_id, self.proxy.clone(), self.blocking.clone(), self.blocked.clone(),
            self.downloads.clone(), self.next_download.clone(), self.pending_new_windows.clone())?;
        Ok(view)
    }

    fn first_tab_view_pos(&self) -> Option<(usize, usize)> {
        for (wi, w) in self.windows.iter().enumerate() {
            for (ti, t) in w.tabs.iter().enumerate() {
                if t.view.is_some() {
                    return Some((wi, ti));
                }
            }
        }
        None
    }

    fn ensure_extension_host(&mut self, win_idx: usize) -> Result<()> {
        if self.first_tab_view_pos().is_some() || self.extension_host.is_some() {
            return Ok(());
        }
        let window = &self.windows[win_idx].window;
        let host = WebViewBuilder::with_web_context(&mut self.context)
            .with_additional_browser_args(self.browser_args)
            .with_browser_extensions_enabled(true)
            .with_visible(false)
            .build_as_child(window)?;
        self.extension_host = Some(host);
        Ok(())
    }

    fn active_extension_view(&self) -> Option<&WebView> {
        if let Some((wi, ti)) = self.first_tab_view_pos() {
            return self.windows[wi].tabs[ti].view.as_ref();
        }
        self.extension_host.as_ref()
    }

    fn refresh_extensions(&mut self, win_idx: usize) {
        if let Err(err) = self.ensure_extension_host(win_idx) {
            self.notice = format!("Nie udało się uruchomić silnika rozszerzeń: {err}");
            return;
        }
        if let Some(view) = self.active_extension_view() {
            if let Err(err) = native::list_extensions(view, self.proxy.clone()) {
                self.notice = format!("Rozszerzenia niedostępne: {err}");
            }
        }
    }

    fn create_window(
        &mut self,
        target: &EventLoopWindowTarget<UserEvent>,
        x: i32,
        y: i32,
        tab: Tab,
    ) -> Result<WindowState> {
        let mut builder = WindowBuilder::new()
            .with_title("Fastium")
            .with_decorations(false)
            .with_undecorated_shadow(true)
            .with_visible(false)
            .with_inner_size(tao::dpi::LogicalSize::new(1180.0, 780.0))
            .with_min_inner_size(tao::dpi::LogicalSize::new(640.0, 480.0))
            .with_position(tao::dpi::PhysicalPosition::new(x, y))
            .with_maximized(true);
        if let Some(icon) = native::app_icon() {
            builder = builder.with_window_icon(Some(icon));
        }
        let window = builder.build(target)?;
        window.set_maximized(true);
        native::setup_window(&window);

        let win_id = window.id();
        let ipc_proxy = self.proxy.clone();
        let chrome = WebViewBuilder::with_web_context(&mut self.chrome_context)
            .with_additional_browser_args(self.browser_args)
            .with_html(include_str!("../assets/shell.html"))
            .with_background_color((14, 17, 22, 255))
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(|url| url == "about:blank" || url.starts_with("data:text/html"))
            .with_new_window_req_handler(|_| false)
            .with_ipc_handler(move |request| {
                let uri = request.uri().to_string();
                if (uri != "about:blank" && !uri.starts_with("data:text/html")) || request.body().len() > 16384 { return; }
                if let Ok(cmd) = serde_json::from_str::<Command>(request.body()) {
                    let _ = ipc_proxy.send_event(UserEvent::Command(Some(win_id), cmd));
                }
            })
            .build_as_child(&window)?;

        native::shortcuts(&chrome, self.proxy.clone())?;
        unsafe {
            let settings = native::core(&chrome)?.Settings()?;
            settings.SetIsZoomControlEnabled(false)?;
            settings.SetAreDefaultContextMenusEnabled(false)?;
        }

        if let Some(view) = &tab.view {
            native::reparent_view(view, &window)?;
        }

        let tab_id = tab.id;
        let mut win_state = WindowState {
            id: win_id,
            window,
            chrome,
            tabs: vec![tab],
            active: tab_id,
            downloads_open: false,
            extensions_open: false,
            fullscreen: false,
            was_maximized: false,
            ready: false,
            last_snapshot: String::new(),
            last_summary: None,
            last_render: Instant::now() - Duration::from_secs(1),
            pending_render: true,
        };
        win_state.activate(tab_id)?;
        win_state.window.set_visible(true);
        win_state.window.set_maximized(true);
        unsafe {
            use tao::platform::windows::WindowExtWindows;
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                windows::Win32::Foundation::HWND(win_state.window.hwnd() as _),
                windows::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE,
            );
        }
        win_state.resize()?;
        Ok(win_state)
    }

    fn build_session_snapshot(&self) -> Option<SavedSession> {
        if self.windows.is_empty() {
            return None;
        }
        let mut tabs = Vec::new();
        let mut active = 0usize;
        let active_win = self.windows.len() - 1;
        for (wi, win) in self.windows.iter().enumerate() {
            for tab in &win.tabs {
                if tabs.len() >= MAX_SAVED_TABS {
                    break;
                }
                let url = if tab.url == policy::HOME {
                    policy::HOME.to_string()
                } else if let Some(valid) = policy::web_url(&tab.url) {
                    valid
                } else {
                    continue;
                };
                if wi == active_win && tab.id == win.active {
                    active = tabs.len();
                }
                let title = if tab.title.trim().is_empty() || tab.title == "Ładowanie…" {
                    if url == policy::HOME { "Nowa karta".into() } else { url.clone() }
                } else {
                    tab.title.chars().take(256).collect()
                };
                tabs.push(SavedTab { url, title });
            }
        }
        if tabs.is_empty() {
            return None;
        }
        Some(SavedSession { tabs, active })
    }

    fn save_session(&mut self, force: bool) {
        if !force && !self.session_dirty {
            return;
        }
        let Some(session) = self.build_session_snapshot() else { return };
        let Ok(json) = serde_json::to_string(&session) else { return };
        self.session_dirty = false;
        if json == self.last_saved_session {
            return;
        }
        let tmp_path = self.session_path.with_extension("json.tmp");
        if std::fs::write(&tmp_path, json.as_bytes()).is_ok() {
            if std::fs::rename(&tmp_path, &self.session_path).is_err() {
                let _ = std::fs::write(&self.session_path, json.as_bytes());
                let _ = std::fs::remove_file(&tmp_path);
            }
            self.last_saved_session = json;
        }
    }

    fn activate_tab(&mut self, win_idx: usize, id: u64) -> Result<()> {
        if win_idx >= self.windows.len() {
            return Ok(());
        }
        if self.windows[win_idx].fullscreen && self.windows[win_idx].active != id {
            let prev_id = self.windows[win_idx].active;
            if let Some(view) = self.windows[win_idx]
                .tabs
                .iter()
                .find(|t| t.id == prev_id)
                .and_then(|t| t.view.as_ref())
            {
                let _ = view.evaluate_script("if(document.fullscreenElement)document.exitFullscreen().catch(()=>{});");
            }
            let _ = self.windows[win_idx].set_fullscreen(false);
        }
        self.windows[win_idx].activate(id)?;
        let pending = self.windows[win_idx]
            .tabs
            .iter_mut()
            .find(|t| t.id == id)
            .and_then(|t| t.pending_url.take());
        if let Some(url) = pending {
            if let Err(err) = self.navigate(win_idx, &url) {
                self.notice = err.to_string();
            }
        }
        self.session_dirty = true;
        Ok(())
    }

    fn new_tab_at(&mut self, win_idx: usize, insert_at: usize, url: &str) -> Result<u64> {
        let id = self.next_tab;
        self.next_tab += 1;
        let idx = insert_at.min(self.windows[win_idx].tabs.len());
        self.windows[win_idx].tabs.insert(
            idx,
            Tab {
                id,
                view: None,
                pending_url: None,
                title: "Nowa karta".into(),
                url: policy::HOME.into(),
                favicon: String::new(),
                back: false,
                forward: false,
                loading: false,
                hidden_since: None,
                next_audio_check: None,
                last_bounds: None,
                suspended: false,
                suspending: false,
                keep_awake: false,
                opener: None,
            },
        );
        self.windows[win_idx].activate(id)?;
        if url != policy::HOME {
            self.navigate(win_idx, url)?;
        }
        self.windows[win_idx].clear_cache();
        self.session_dirty = true;
        Ok(id)
    }

    fn new_tab(&mut self, win_idx: usize, url: &str) -> Result<()> {
        let len = self.windows[win_idx].tabs.len();
        self.new_tab_at(win_idx, len, url)?;
        Ok(())
    }

    fn navigate(&mut self, win_idx: usize, input: &str) -> Result<()> {
        let url = policy::resolve(input)?;
        let active_id = self.windows[win_idx].active;
        let i = self.windows[win_idx].tabs.iter().position(|t| t.id == active_id).ok_or("Brak aktywnej karty")?;
        self.windows[win_idx].tabs[i].pending_url = None;
        if url == policy::HOME {
            if self.has_download(active_id) {
                return Err("Zakończ lub anuluj pobieranie tej karty przed przejściem na stronę startową.".into());
            }
            self.windows[win_idx].tabs[i].view = None;
            self.windows[win_idx].tabs[i].id = self.next_tab;
            self.windows[win_idx].active = self.next_tab;
            self.next_tab += 1;
            self.windows[win_idx].tabs[i].url = url;
            self.windows[win_idx].tabs[i].title = "Nowa karta".into();
            self.windows[win_idx].tabs[i].favicon.clear();
            self.windows[win_idx].tabs[i].back = false;
            self.windows[win_idx].tabs[i].forward = false;
            self.windows[win_idx].tabs[i].loading = false;
            self.windows[win_idx].tabs[i].suspended = false;
            self.windows[win_idx].tabs[i].suspending = false;
            self.windows[win_idx].chrome.focus()?;
            return Ok(());
        }
        if self.windows[win_idx].tabs[i].view.is_none() {
            let view = self.create_tab_view(win_idx, active_id)?;
            self.windows[win_idx].tabs[i].view = Some(view);
        }
        self.windows[win_idx].tabs[i].url = url.clone();
        self.windows[win_idx].tabs[i].loading = true;
        self.windows[win_idx].tabs[i].title = "Ładowanie…".into();
        let bounds_key = self.windows[win_idx].content_bounds_key();
        let bounds = self.windows[win_idx].content_bounds();
        let tab = &mut self.windows[win_idx].tabs[i];
        if let Some(view) = &tab.view {
            if tab.last_bounds != Some(bounds_key) {
                view.set_bounds(bounds)?;
                tab.last_bounds = Some(bounds_key);
            }
            if tab.suspended || tab.suspending {
                native::resume(view)?;
            }
            view.set_visible(true)?;
            view.load_url(&url)?;
            view.focus()?;
        }
        self.notice.clear();
        self.session_dirty = true;
        Ok(())
    }

    fn has_download(&self, tab: u64) -> bool {
        self.downloads.borrow().iter().any(|d| d.tab == tab && d.operation.is_some())
    }

    fn record_closed_tab(&mut self, tab: &Tab) {
        if let Some(url) = policy::web_url(&tab.url) {
            let title = if tab.title.trim().is_empty() || tab.title == "Ładowanie…" {
                url.clone()
            } else {
                tab.title.chars().take(256).collect()
            };
            self.closed_tabs.push(SavedTab { url, title });
            if self.closed_tabs.len() > MAX_CLOSED_TABS {
                let overflow = self.closed_tabs.len() - MAX_CLOSED_TABS;
                self.closed_tabs.drain(0..overflow);
            }
        }
    }

    fn close_tab(&mut self, win_idx: usize, id: u64) -> Result<()> {
        if self.has_download(id) {
            return Err("Ta karta pobiera plik. Zakończ lub anuluj pobieranie przed jej zamknięciem.".into());
        }
        if win_idx >= self.windows.len() { return Ok(()); }
        let Some(i) = self.windows[win_idx].tabs.iter().position(|t| t.id == id) else { return Ok(()) };
        if self.windows[win_idx].fullscreen && self.windows[win_idx].active == id {
            let _ = self.windows[win_idx].set_fullscreen(false);
        }
        let removed = self.windows[win_idx].tabs.remove(i);
        let opener = removed.opener;
        self.record_closed_tab(&removed);
        self.session_dirty = true;
        self.windows[win_idx].clear_cache();
        if self.windows[win_idx].tabs.is_empty() {
            if self.windows.len() > 1 {
                self.windows.remove(win_idx);
            } else {
                self.new_tab(win_idx, policy::HOME)?;
            }
        } else if self.windows[win_idx].active == id {
            let next_id = opener
                .filter(|oid| self.windows[win_idx].tabs.iter().any(|t| t.id == *oid))
                .unwrap_or_else(|| self.windows[win_idx].tabs[i.min(self.windows[win_idx].tabs.len() - 1)].id);
            self.activate_tab(win_idx, next_id)?;
        }
        Ok(())
    }

    fn close_tabs_matching(&mut self, win_idx: usize, ids_to_close: Vec<u64>, keep_id: u64) -> Result<()> {
        if win_idx >= self.windows.len() {
            return Ok(());
        }
        let mut closed = 0usize;
        let mut skipped = 0usize;
        for id in ids_to_close {
            if id == keep_id {
                continue;
            }
            if self.has_download(id) {
                skipped += 1;
                continue;
            }
            if let Some(pos) = self.windows[win_idx].tabs.iter().position(|t| t.id == id) {
                let removed = self.windows[win_idx].tabs.remove(pos);
                self.record_closed_tab(&removed);
                closed += 1;
            }
        }
        if self.windows[win_idx].tabs.iter().any(|t| t.id == keep_id) {
            self.activate_tab(win_idx, keep_id)?;
        }
        self.windows[win_idx].clear_cache();
        if closed > 0 {
            self.session_dirty = true;
        }
        if skipped > 0 {
            self.notice = format!("Zamknięto karty: {closed} (pominięto z pobieraniem: {skipped}).");
        } else if closed > 0 {
            self.notice = format!("Zamknięto karty: {closed}.");
        }
        Ok(())
    }

    fn close_window_idx(&mut self, pos: usize) {
        if pos >= self.windows.len() {
            return;
        }
        self.save_session(true);
        if self.windows[pos].fullscreen {
            self.windows[pos].window.set_fullscreen(None);
            self.windows[pos].fullscreen = false;
        }
        // Hide immediately so closing feels instant even while WebView2 controllers shut down.
        self.windows[pos].window.set_visible(false);
        self.windows.remove(pos);
        if self.windows.is_empty() {
            self.extension_host = None;
        }
    }

    fn close_window(&mut self, window_id: tao::window::WindowId) {
        if let Some(pos) = self.windows.iter().position(|w| w.id == window_id) {
            self.close_window_idx(pos);
        }
    }

    fn command(
        &mut self,
        win_id: Option<tao::window::WindowId>,
        cmd: Command,
        target: &EventLoopWindowTarget<UserEvent>,
    ) -> Result<()> {
        if self.windows.is_empty() { return Ok(()); }

        let win_idx = if let Some(wid) = win_id {
            self.windows.iter().position(|w| w.id == wid).unwrap_or(0)
        } else if cmd.id != 0 {
            self.windows.iter().position(|w| w.tabs.iter().any(|t| t.id == cmd.id)).unwrap_or(0)
        } else {
            use tao::platform::windows::WindowExtWindows;
            let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
            self.windows.iter().position(|w| windows::Win32::Foundation::HWND(w.window.hwnd() as _) == fg).unwrap_or(0)
        };
        let target_win_idx = if cmd.id != 0 {
            self.windows.iter().position(|w| w.tabs.iter().any(|t| t.id == cmd.id)).unwrap_or(win_idx)
        } else {
            win_idx
        };

        match cmd.action.as_str() {
            "ready" => {
                let win = &mut self.windows[win_idx];
                win.ready = true;
                if !win.window.is_maximized() {
                    let size = win.window.inner_size();
                    win.window.set_inner_size(tao::dpi::PhysicalSize::new(size.width + 1, size.height));
                    win.window.set_inner_size(size);
                }
                win.window.set_visible(true);
                win.resize()?;
                win.clear_cache();
            }
            "new" => {
                self.new_tab(win_idx, policy::HOME)?;
                self.windows[win_idx].focus_address()?;
            }
            "navigate" => self.navigate(win_idx, &cmd.text)?,
            "home" => self.navigate(win_idx, policy::HOME)?,
            "switch" => self.activate_tab(target_win_idx, cmd.id)?,
            "close" => self.close_tab(target_win_idx, cmd.id)?,
            "close_active" => {
                let active = self.windows[win_idx].active;
                self.close_tab(win_idx, active)?;
            }
            "tab_context_menu" => {
                let Some(pos) = self.windows[target_win_idx].tabs.iter().position(|t| t.id == cmd.id) else {
                    return Ok(());
                };
                let tab_url = self.windows[target_win_idx].tabs[pos].url.clone();
                let total = self.windows[target_win_idx].tabs.len();
                let has_duplicates = {
                    let mut seen = std::collections::HashSet::new();
                    self.windows[target_win_idx].tabs.iter().any(|t| t.url != policy::HOME && !seen.insert(t.url.as_str()))
                };
                let opts = native::TabMenuOptions {
                    has_others: total > 1,
                    has_right: pos + 1 < total,
                    has_duplicates,
                    can_reload: !self.windows[target_win_idx].tabs[pos].is_home() && tab_url != policy::HOME,
                    keep_awake: self.windows[target_win_idx].tabs[pos].keep_awake,
                    can_reopen: !self.closed_tabs.is_empty(),
                };
                if let Some(action) = native::show_tab_context_menu(&self.windows[target_win_idx].window, opts) {
                    let next_cmd = Command { action: action.into(), id: cmd.id, text: String::new(), x: 0, y: 0 };
                    self.command(Some(self.windows[target_win_idx].id), next_cmd, target)?;
                }
            }
            "new_tab_right" => {
                let insert_at = self.windows[target_win_idx]
                    .tabs
                    .iter()
                    .position(|t| t.id == cmd.id)
                    .map(|p| p + 1)
                    .unwrap_or(self.windows[target_win_idx].tabs.len());
                self.new_tab_at(target_win_idx, insert_at, policy::HOME)?;
                self.windows[target_win_idx].focus_address()?;
            }
            "duplicate_tab" => {
                if let Some(pos) = self.windows[target_win_idx].tabs.iter().position(|t| t.id == cmd.id) {
                    let url = self.windows[target_win_idx].tabs[pos].url.clone();
                    self.new_tab_at(target_win_idx, pos + 1, &url)?;
                    if url == policy::HOME {
                        self.windows[target_win_idx].focus_address()?;
                    }
                }
            }
            "reload_tab" => {
                if let Some(tab) = self.windows[target_win_idx].tabs.iter().find(|t| t.id == cmd.id) {
                    if let Some(view) = &tab.view {
                        let core = native::core(view)?;
                        unsafe { core.Reload()?; }
                    } else if tab.pending_url.is_some() {
                        self.activate_tab(target_win_idx, cmd.id)?;
                    }
                }
            }
            "toggle_awake_tab" => {
                if let Some(tab) = self.windows[target_win_idx].tabs.iter_mut().find(|t| t.id == cmd.id) {
                    tab.keep_awake = !tab.keep_awake;
                }
            }
            "close_other_tabs" => {
                let ids: Vec<u64> = self.windows[target_win_idx]
                    .tabs
                    .iter()
                    .filter(|t| t.id != cmd.id)
                    .map(|t| t.id)
                    .collect();
                self.close_tabs_matching(target_win_idx, ids, cmd.id)?;
            }
            "close_tabs_right" => {
                if let Some(pos) = self.windows[target_win_idx].tabs.iter().position(|t| t.id == cmd.id) {
                    let ids: Vec<u64> = self.windows[target_win_idx].tabs[pos + 1..]
                        .iter()
                        .map(|t| t.id)
                        .collect();
                    self.close_tabs_matching(target_win_idx, ids, cmd.id)?;
                }
            }
            "close_duplicate_tabs" => {
                let mut seen = std::collections::HashSet::new();
                if let Some(tab) = self.windows[target_win_idx].tabs.iter().find(|t| t.id == cmd.id) {
                    if tab.url != policy::HOME {
                        seen.insert(tab.url.clone());
                    }
                }
                let mut ids = Vec::new();
                for tab in &self.windows[target_win_idx].tabs {
                    if tab.id == cmd.id || tab.url == policy::HOME {
                        continue;
                    }
                    if !seen.insert(tab.url.clone()) {
                        ids.push(tab.id);
                    }
                }
                self.close_tabs_matching(target_win_idx, ids, cmd.id)?;
            }
            "reopen_closed_tab" => {
                if let Some(saved) = self.closed_tabs.pop() {
                    let len = self.windows[win_idx].tabs.len();
                    let _ = self.new_tab_at(win_idx, len, &saved.url);
                }
            }
            "focus" => self.windows[win_idx].focus_address()?,
            "downloads" => {
                self.windows[win_idx].downloads_open = !self.windows[win_idx].downloads_open;
                if self.windows[win_idx].downloads_open {
                    self.windows[win_idx].extensions_open = false;
                }
                self.windows[win_idx].resize()?;
            }
            "extensions" => {
                let open = !self.windows[win_idx].extensions_open;
                self.windows[win_idx].extensions_open = open;
                if open {
                    self.windows[win_idx].downloads_open = false;
                    self.refresh_extensions(win_idx);
                }
                self.windows[win_idx].resize()?;
            }
            "extensions_refresh" => {
                self.refresh_extensions(win_idx);
            }
            "extension_open_folder" => {
                native::open_extensions_folder();
            }
            "extension_install_store" => {
                let raw = cmd.text.trim().to_string();
                if let Some(ext_id) = native::extract_extension_id(&raw) {
                    let url = native::chrome_webstore_crx_url(&ext_id);
                    native::install_crx_background(url, ext_id, self.proxy.clone());
                } else {
                    self.notice = "Wklej poprawny link z Chrome Web Store lub 32-znakowe ID rozszerzenia.".into();
                }
            }
            "extension_add" => {
                if let Some(folder) = native::pick_extension_folder(&self.windows[win_idx].window) {
                    if let Err(err) = self.ensure_extension_host(win_idx) {
                        self.notice = format!("Nie udało się uruchomić silnika rozszerzeń: {err}");
                    } else if let Some(view) = self.active_extension_view() {
                        if let Err(err) = native::add_extension(view, &folder, self.proxy.clone()) {
                            self.notice = err;
                        }
                    }
                }
            }
            "extension_toggle" => {
                if !cmd.text.is_empty() {
                    let enable = cmd.id != 0;
                    if let Err(err) = self.ensure_extension_host(win_idx) {
                        self.notice = format!("Nie udało się uruchomić silnika rozszerzeń: {err}");
                    } else if let Some(view) = self.active_extension_view() {
                        if let Err(err) = native::set_extension_enabled(view, cmd.text, enable, self.proxy.clone()) {
                            self.notice = format!("Błąd zmiany stanu rozszerzenia: {err}");
                        }
                    }
                }
            }
            "extension_remove" => {
                if !cmd.text.is_empty() {
                    let ext_id = cmd.text.clone();
                    if let Err(err) = self.ensure_extension_host(win_idx) {
                        self.notice = format!("Nie udało się uruchomić silnika rozszerzeń: {err}");
                    } else if let Some(view) = self.active_extension_view() {
                        if let Err(err) = native::remove_extension(view, ext_id, self.proxy.clone()) {
                            self.notice = format!("Błąd usuwania rozszerzenia: {err}");
                        }
                    }
                }
            }
            "block" => {
                self.blocking.set(!self.blocking.get());
                self.notice = "Zmieniono ochronę. Odśwież stronę, aby zastosować zmianę do już załadowanych zasobów.".into();
            }
            "awake" => {
                let active = self.windows[win_idx].active;
                if let Some(tab) = self.windows[win_idx].tabs.iter_mut().find(|t| t.id == active) {
                    tab.keep_awake = !tab.keep_awake;
                }
            }
            "next_tab" | "previous_tab" => {
                let active = self.windows[win_idx].active;
                if let Some(i) = self.windows[win_idx].tabs.iter().position(|t| t.id == active) {
                    let len = self.windows[win_idx].tabs.len();
                    let next = if cmd.action == "next_tab" { (i + 1) % len } else { (i + len - 1) % len };
                    let next_id = self.windows[win_idx].tabs[next].id;
                    self.activate_tab(win_idx, next_id)?;
                }
            }
            "back" | "forward" | "reload" | "stop" => {
                let active = self.windows[win_idx].active;
                if let Some(view) = self.windows[win_idx].tabs.iter().find(|t| t.id == active).and_then(|t| t.view.as_ref()) {
                    let core = native::core(view)?;
                    unsafe { match cmd.action.as_str() {
                        "back" => core.GoBack()?, "forward" => core.GoForward()?,
                        "reload" => core.Reload()?, _ => core.Stop()?,
                    } }
                }
            }
            "pause" | "resume" | "cancel" => {
                if let Some(download) = self.downloads.borrow_mut().iter_mut().find(|d| d.id == cmd.id) {
                    download.action(&cmd.action)?;
                }
            }
            "open_file" => {
                if let Some(download) = self.downloads.borrow().iter().find(|d| d.id == cmd.id) {
                    native::open_file(&download.path);
                }
            }
            "show_folder" => {
                if let Some(download) = self.downloads.borrow().iter().find(|d| d.id == cmd.id) {
                    native::show_in_folder(&download.path);
                }
            }
            "open_downloads_folder" => {
                native::open_downloads_folder();
            }
            "clear_download" => {
                let mut list = self.downloads.borrow_mut();
                if let Some(idx) = list.iter().position(|d| d.id == cmd.id && d.operation.is_none()) {
                    let d = list.remove(idx);
                    native::delete_file(&d.path);
                }
            }
            "clear_completed" => {
                let mut list = self.downloads.borrow_mut();
                list.retain(|d| d.operation.is_some());
            }
            "update_dismiss" => {
                self.update = None;
            }
            "update_now" => {
                if let Some(update) = self.update.take() {
                    self.notice = format!("Pobieranie instalatora Fastium v{}...", update.version);
                    let proxy = self.proxy.clone();
                    std::thread::spawn(move || {
                        let temp_dir = std::env::temp_dir();
                        let target_installer = temp_dir.join("FastiumSetup_Update.exe");
                        let status = std::process::Command::new("curl.exe")
                            .creation_flags(CREATE_NO_WINDOW)
                            .args(["-L", "-s", "-o", target_installer.to_str().unwrap_or(""), &update.download_url])
                            .status();

                        if let Ok(st) = status {
                            if st.success() && target_installer.exists() {
                                let _ = std::process::Command::new(&target_installer).spawn();
                                let _ = proxy.send_event(UserEvent::Close);
                                return;
                            }
                        }
                        let _ = std::process::Command::new("explorer.exe")
                            .arg(&update.html_url)
                            .spawn();
                    });
                }
            }
            "window_minimize" => { self.windows[win_idx].window.set_minimized(true); }
            "window_maximize" => {
                let is_max = self.windows[win_idx].window.is_maximized();
                self.windows[win_idx].window.set_maximized(!is_max);
            }
            "window_close" => {
                self.close_window_idx(win_idx);
            }
            "detach_tab" => {
                let Some(source_win_idx) = self.windows.iter().position(|w| w.tabs.iter().any(|t| t.id == cmd.id)) else { return Ok(()); };
                let tab_pos = self.windows[source_win_idx].tabs.iter().position(|t| t.id == cmd.id).unwrap();

                let mut cursor = windows::Win32::Foundation::POINT::default();
                let (target_x, target_y) = unsafe {
                    if windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut cursor).is_ok() {
                        (cursor.x, cursor.y)
                    } else {
                        (cmd.x, cmd.y)
                    }
                };

                // 1. Sprawdź najpierw czy karta została upuszczona na inne otwarte okno Fastium (łączenie kart)
                let mut dropped_on_other = None;
                for (i, w) in self.windows.iter().enumerate() {
                    if i == source_win_idx { continue; }
                    if let Ok(pos) = w.window.outer_position() {
                        let size = w.window.inner_size();
                        let rect_left = pos.x - 20;
                        let rect_right = pos.x + size.width as i32 + 20;
                        let rect_top = pos.y - 20;
                        let rect_bottom = pos.y + size.height as i32 + 20;
                        if target_x >= rect_left && target_x <= rect_right && target_y >= rect_top && target_y <= rect_bottom {
                            dropped_on_other = Some(i);
                            break;
                        }
                    }
                }

                if let Some(dest_idx) = dropped_on_other {
                    let mut tab = self.windows[source_win_idx].tabs.remove(tab_pos);
                    tab.last_bounds = None;
                    let should_close_source = self.windows[source_win_idx].tabs.is_empty();

                    let actual_dest_idx = if should_close_source && dest_idx > source_win_idx {
                        dest_idx - 1
                    } else {
                        dest_idx
                    };

                    if should_close_source {
                        self.windows.remove(source_win_idx);
                    } else {
                        if self.windows[source_win_idx].active == cmd.id {
                            let next_id = self.windows[source_win_idx].tabs[tab_pos.min(self.windows[source_win_idx].tabs.len() - 1)].id;
                            self.windows[source_win_idx].activate(next_id)?;
                        }
                        self.windows[source_win_idx].clear_cache();
                    }

                    if let Some(view) = &tab.view {
                        native::reparent_view(view, &self.windows[actual_dest_idx].window)?;
                    }
                    let tab_id = tab.id;
                    self.windows[actual_dest_idx].tabs.push(tab);
                    self.windows[actual_dest_idx].activate(tab_id)?;
                    self.windows[actual_dest_idx].clear_cache();
                    return Ok(());
                }

                // 2. Karta jest jedyna w oknie: przesuń okno na docelowy monitor i zmaksymalizuj (tak jak Opera GX)
                if self.windows[source_win_idx].tabs.len() <= 1 {
                    let win = &mut self.windows[source_win_idx];
                    let spawn_x = target_x - 120;
                    let spawn_y = (target_y - 18).max(0);
                    win.window.set_maximized(false);
                    win.window.set_outer_position(tao::dpi::PhysicalPosition::new(spawn_x, spawn_y));
                    win.window.set_maximized(true);
                    unsafe {
                        use tao::platform::windows::WindowExtWindows;
                        let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                            windows::Win32::Foundation::HWND(win.window.hwnd() as _),
                            windows::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE,
                        );
                    }
                    let _ = win.resize();
                    return Ok(());
                }

                // 3. W oknie jest więcej kart: odrywamy kartę do nowego okna, maksymalizujemy je i przepinamy widok na żywo
                let mut tab = self.windows[source_win_idx].tabs.remove(tab_pos);
                tab.last_bounds = None;
                if self.windows[source_win_idx].active == cmd.id {
                    let next_id = self.windows[source_win_idx].tabs[tab_pos.min(self.windows[source_win_idx].tabs.len() - 1)].id;
                    self.windows[source_win_idx].activate(next_id)?;
                }
                self.windows[source_win_idx].clear_cache();

                let spawn_x = target_x - 120;
                let spawn_y = (target_y - 18).max(0);

                let new_win = self.create_window(target, spawn_x, spawn_y, tab)?;
                self.windows.push(new_win);
            }
            "reorder_tabs" => {
                let ids: Vec<u64> = cmd.text.split(',').filter_map(|s| s.parse().ok()).collect();
                let win = &mut self.windows[win_idx];
                if ids.len() == win.tabs.len() {
                    win.tabs.sort_by_key(|t| ids.iter().position(|&id| id == t.id).unwrap_or(usize::MAX));
                    self.session_dirty = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn event(&mut self, event: UserEvent, target: &EventLoopWindowTarget<UserEvent>) -> Result<()> {
        match event {
            UserEvent::Command(win_id, cmd) => self.command(win_id, cmd, target)?,
            UserEvent::NewWindowPending => {
                let pending_items: Vec<_> = self.pending_new_windows.borrow_mut().drain(..).collect();
                for pending in pending_items {
                    if self.windows.is_empty() {
                        unsafe {
                            let _ = pending.args.SetHandled(true);
                            let _ = pending.deferral.Complete();
                        }
                        continue;
                    }
                    let win_idx = self
                        .windows
                        .iter()
                        .position(|w| w.tabs.iter().any(|t| t.id == pending.source_tab))
                        .unwrap_or(self.windows.len() - 1);
                    let id = self.next_tab;
                    self.next_tab += 1;
                    let result = self.create_tab_view(win_idx, id);
                    match result {
                        Ok(view) => {
                            let insert_at = self.windows[win_idx]
                                .tabs
                                .iter()
                                .position(|t| t.id == pending.source_tab)
                                .map(|p| p + 1)
                                .unwrap_or(self.windows[win_idx].tabs.len());
                            let wire_result = (|| -> windows::core::Result<()> {
                                let target_core = native::core(&view)?;
                                unsafe {
                                    pending.args.SetNewWindow(&target_core)?;
                                    pending.args.SetHandled(true)?;
                                }
                                Ok(())
                            })();
                            if wire_result.is_ok() {
                                self.windows[win_idx].tabs.insert(
                                    insert_at,
                                    Tab {
                                        id,
                                        view: Some(view),
                                        pending_url: None,
                                        title: "Ładowanie…".into(),
                                        url: pending.url,
                                        favicon: String::new(),
                                        back: false,
                                        forward: false,
                                        loading: true,
                                        hidden_since: None,
                                        next_audio_check: None,
                                        last_bounds: None,
                                        suspended: false,
                                        suspending: false,
                                        keep_awake: false,
                                        opener: Some(pending.source_tab),
                                    },
                                );
                                self.windows[win_idx].activate(id)?;
                                self.windows[win_idx].clear_cache();
                                self.session_dirty = true;
                            } else {
                                unsafe { let _ = pending.args.SetHandled(true); }
                            }
                        }
                        Err(_) => {
                            unsafe { let _ = pending.args.SetHandled(true); }
                        }
                    }
                    // Always complete deferral so WebView2 never leaks or hangs the opener.
                    unsafe { let _ = pending.deferral.Complete(); }
                }
            }
            UserEvent::CloseTab(tab_id) => {
                if let Some(win_idx) = self.windows.iter().position(|w| w.tabs.iter().any(|t| t.id == tab_id)) {
                    let _ = self.close_tab(win_idx, tab_id);
                }
            }
            UserEvent::FullScreen(tab_id, is_fs) => {
                if let Some(win_idx) = self.windows.iter().position(|w| w.tabs.iter().any(|t| t.id == tab_id)) {
                    let win = &mut self.windows[win_idx];
                    if is_fs && win.active == tab_id {
                        let _ = win.set_fullscreen(true);
                    } else if !is_fs && win.fullscreen && win.active == tab_id {
                        let _ = win.set_fullscreen(false);
                    }
                }
            }
            UserEvent::DownloadStarted => {
                for win in &mut self.windows {
                    win.downloads_open = true;
                    let _ = win.resize();
                }
                self.next_tick = Instant::now();
            }
            UserEvent::Title(id, title) => {
                for win in &mut self.windows {
                    if let Some(t) = win.tabs.iter_mut().find(|t| t.id == id && t.view.is_some()) {
                        let next: String = title.chars().take(256).collect();
                        if t.title != next {
                            t.title = next;
                            self.session_dirty = true;
                        }
                        break;
                    }
                }
            }
            UserEvent::Source(id, url) => {
                for win in &mut self.windows {
                    if let Some(t) = win.tabs.iter_mut().find(|t| t.id == id && t.view.is_some()) {
                        if policy::web_url(&url).is_some() && t.url != url {
                            t.url = url;
                            self.session_dirty = true;
                        }
                        break;
                    }
                }
            }
            UserEvent::History(id, back, forward) => {
                for win in &mut self.windows {
                    if let Some(t) = win.tabs.iter_mut().find(|t| t.id == id && t.view.is_some()) {
                        t.back = back; t.forward = forward;
                        break;
                    }
                }
            }
            UserEvent::Loading(id, loading) => {
                for win in &mut self.windows {
                    if let Some(t) = win.tabs.iter_mut().find(|t| t.id == id && t.view.is_some()) {
                        t.loading = loading;
                        break;
                    }
                }
            }
            UserEvent::Suspended(id, success) => {
                for win in &mut self.windows {
                    if let Some(t) = win.tabs.iter_mut().find(|t| t.id == id) {
                        t.suspending = false;
                        if id == win.active || t.keep_awake {
                            if let Some(view) = &t.view { native::resume(view)?; }
                            t.suspended = false;
                        } else {
                            t.suspended = success;
                        }
                        break;
                    }
                }
            }
            UserEvent::Close => {}
            UserEvent::Favicon(id, favicon) => {
                for win in &mut self.windows {
                    if let Some(t) = win.tabs.iter_mut().find(|t| t.id == id && t.view.is_some()) {
                        t.favicon = favicon;
                        break;
                    }
                }
            }
            UserEvent::UpdateFound(info) => {
                self.update = Some(info);
            }
            UserEvent::ExtensionsLoaded(list) => {
                self.extensions = list;
            }
            UserEvent::ExtensionActionDone(msg, ok) => {
                self.notice = msg;
                if ok && !self.windows.is_empty() {
                    self.refresh_extensions(0);
                }
            }
            UserEvent::InstallCrx { uri, ext_id } => {
                if !self.windows.is_empty() {
                    self.windows[0].extensions_open = true;
                    let _ = self.windows[0].resize();
                }
                native::install_crx_background(uri, ext_id, self.proxy.clone());
            }
            UserEvent::ExtensionReadyToInstall(folder) => {
                if !self.windows.is_empty() {
                    if let Err(err) = self.ensure_extension_host(0) {
                        self.notice = format!("Nie udało się uruchomić silnika rozszerzeń: {err}");
                    } else if let Some(view) = self.active_extension_view() {
                        if let Err(err) = native::add_extension(view, &folder, self.proxy.clone()) {
                            self.notice = err;
                        }
                    }
                }
            }
            UserEvent::ExternalProtocol(url) => {
                if self.windows.is_empty() {
                    return Ok(());
                }
                let now = Instant::now();
                if let Some((ref prev_url, prev_time)) = self.last_protocol_prompt {
                    if prev_url == &url && now.duration_since(prev_time) < Duration::from_secs(1) {
                        return Ok(());
                    }
                }
                self.last_protocol_prompt = Some((url.clone(), now));
                let win_idx = self.windows.len() - 1;
                match native::open_external_protocol(&self.windows[win_idx].window, &url) {
                    Ok(Some(scheme)) => {
                        self.notice = format!("Otwarto aplikację zewnętrzną ({scheme}:).");
                    }
                    Ok(None) => {}
                    Err(err) => {
                        self.notice = err;
                    }
                }
            }
        }
        Ok(())
    }

    fn tick(&mut self) -> Result<()> {
        for win in &mut self.windows {
            if !win.ready {
                win.ready = true;
                win.window.set_visible(true);
                let _ = win.resize();
                win.clear_cache();
            }
        }
        let active_download_tabs: std::collections::HashSet<u64> = {
            let mut downloads = self.downloads.borrow_mut();
            let mut active = std::collections::HashSet::new();
            for d in downloads.iter_mut() {
                if let Err(error) = d.refresh() { self.notice = format!("Odczyt pobierania: {error}"); }
                if d.operation.is_some() {
                    active.insert(d.tab);
                }
            }
            active
        };
        let has_operations = !active_download_tabs.is_empty();
        let any_pending_render = self.windows.iter().any(|w| w.pending_render);
        self.next_tick = Instant::now() + if any_pending_render {
            Duration::from_millis(120)
        } else if has_operations {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        let now = Instant::now();
        for win in &mut self.windows {
            for tab in &mut win.tabs {
                if tab.id == win.active || tab.keep_awake || tab.suspended || tab.suspending { continue; }
                if !tab.hidden_since.is_some_and(|t| t.elapsed() >= SLEEP_AFTER) { continue; }
                if active_download_tabs.contains(&tab.id) { continue; }
                if tab.next_audio_check.is_some_and(|t| now < t) { continue; }
                if let Some(view) = &tab.view {
                    if !native::playing_audio(view) {
                        native::suspend(view, tab.id, self.proxy.clone())?;
                        tab.suspending = true;
                        tab.next_audio_check = None;
                    } else {
                        // Throttle audio checks on playing tabs to avoid COM IPC spam every 2s.
                        tab.next_audio_check = Some(now + Duration::from_secs(15));
                    }
                }
            }
        }
        self.save_session(false);
        Ok(())
    }

    fn render(&mut self, force: bool) -> Result<()> {
        let mut any_pending = false;
        for win in &mut self.windows {
            win.render(&self.notice, &self.update, &self.downloads, &self.extensions, self.blocking.get(), self.blocked.get(), force)?;
            any_pending |= win.pending_render;
        }
        if any_pending {
            let soon = Instant::now() + Duration::from_millis(120);
            if soon < self.next_tick {
                self.next_tick = soon;
            }
        }
        Ok(())
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.save_session(true);
        for pending in self.pending_new_windows.borrow_mut().drain(..) {
            unsafe {
                let _ = pending.args.SetHandled(true);
                let _ = pending.deferral.Complete();
            }
        }
        for download in self.downloads.borrow_mut().iter_mut() { let _ = download.action("cancel"); }
        self.downloads.borrow_mut().clear();
    }
}

pub fn run() -> Result<()> {
    let mut initial_pos = None;
    for arg in std::env::args() {
        if let Some(pos) = arg.strip_prefix("--window-pos=") {
            let parts: Vec<&str> = pos.split(',').collect();
            if parts.len() == 2 {
                if let (Ok(x), Ok(y)) = (parts[0].parse::<i32>(), parts[1].parse::<i32>()) {
                    initial_pos = Some((x, y));
                }
            }
        }
    }

    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let mut browser = Browser::new(&event_loop, initial_pos, event_loop.create_proxy())?;

    event_loop.run_return(|event, target, control_flow| {
        let mut should_render = false;
        let mut force_render = false;
        let result = match event {
            Event::UserEvent(UserEvent::Close) => {
                browser.save_session(true);
                for w in &browser.windows {
                    if w.fullscreen {
                        w.window.set_fullscreen(None);
                    }
                    w.window.set_visible(false);
                }
                browser.windows.clear();
                browser.extension_host = None;
                *control_flow = ControlFlow::Exit;
                Ok(())
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } => {
                browser.close_window(window_id);
                if browser.windows.is_empty() {
                    *control_flow = ControlFlow::Exit;
                } else {
                    should_render = true;
                }
                Ok(())
            }
            Event::UserEvent(event) => {
                should_render = true;
                browser.event(event, target)
            }
            Event::WindowEvent { window_id, event: WindowEvent::Resized(_), .. }
            | Event::WindowEvent { window_id, event: WindowEvent::ScaleFactorChanged { .. }, .. } => {
                if let Some(win) = browser.windows.iter_mut().find(|w| w.id == window_id) {
                    win.resize()
                } else {
                    Ok(())
                }
            }
            Event::MainEventsCleared => {
                if Instant::now() >= browser.next_tick {
                    should_render = true;
                    force_render = true;
                    browser.tick()
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            browser.notice = error.to_string();
            should_render = true;
        }
        if browser.windows.is_empty() {
            *control_flow = ControlFlow::Exit;
        } else if *control_flow != ControlFlow::Exit {
            if should_render {
                if let Err(error) = browser.render(force_render) { eprintln!("Fastium UI: {error}"); }
            }
            *control_flow = ControlFlow::WaitUntil(browser.next_tick);
        }
    });
    Ok(())
}

fn is_newer_version(remote: &str, current: &str) -> bool {
    let clean = |s: &str| -> Vec<u32> {
        s.trim_start_matches(['v', 'V'])
            .split('.')
            .filter_map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok())
            .collect()
    };
    let r = clean(remote);
    let c = clean(current);
    for (rv, cv) in r.iter().zip(c.iter()) {
        if rv > cv { return true; }
        if rv < cv { return false; }
    }
    r.len() > c.len()
}

fn check_github_update(proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));

        loop {
            let output = std::process::Command::new("curl.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .args(["-s", "-H", "User-Agent: Fastium", "https://api.github.com/repos/Miko881/fastium/releases/latest"])
                .output();

            if let Ok(output) = output {
                if output.status.success() {
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                        if let Some(tag) = val.get("tag_name").and_then(|t| t.as_str()) {
                            let html_url = val.get("html_url").and_then(|u| u.as_str()).unwrap_or("https://github.com/Miko881/fastium/releases/latest").to_string();

                            let current_version = env!("CARGO_PKG_VERSION");
                            if is_newer_version(tag, current_version) {
                                let mut download_url = html_url.clone();
                                if let Some(assets) = val.get("assets").and_then(|a| a.as_array()) {
                                    for asset in assets {
                                        let name = asset.get("name").and_then(|n| n.as_str()).unwrap_or("");
                                        if name.eq_ignore_ascii_case("FastiumSetup.exe") {
                                            if let Some(url) = asset.get("browser_download_url").and_then(|u| u.as_str()) {
                                                download_url = url.to_string();
                                                break;
                                            }
                                        }
                                    }
                                }
                                let _ = proxy.send_event(UserEvent::UpdateFound(UpdateInfo {
                                    version: tag.trim_start_matches(['v', 'V']).to_string(),
                                    download_url,
                                    html_url,
                                }));
                                std::thread::sleep(Duration::from_secs(4 * 3600));
                                continue;
                            }
                        }
                    }
                }
            }

            std::thread::sleep(Duration::from_secs(3600));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_only_safe_urls_and_clamps_active_index() {
        let dir = std::env::temp_dir().join("fastium_session_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("session.json");
        let payload = json!({
            "tabs": [
                { "url": "https://example.org/", "title": "Example" },
                { "url": "javascript:alert(1)", "title": "Evil" },
                { "url": "file:///C:/secret.txt", "title": "Local" },
                { "url": "fastium://newtab", "title": "" }
            ],
            "active": 99
        });
        std::fs::write(&path, payload.to_string()).unwrap();
        let session = load_session(&path).expect("should parse");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(session.tabs.len(), 2);
        assert_eq!(session.tabs[0].url, "https://example.org/");
        assert_eq!(session.tabs[1].url, policy::HOME);
        assert_eq!(session.tabs[1].title, "Nowa karta");
        assert_eq!(session.active, 1);
    }
}
